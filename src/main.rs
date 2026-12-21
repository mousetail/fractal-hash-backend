use actix_cors::Cors;
use actix_web::{App, HttpRequest, HttpResponse, HttpServer, Responder, web};
use chrono::Local;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};

const VALID_ORIGINS: [&str; 2] = ["https://mousetail.github.io", "http://localhost:5173"];
const TRAVEL_CARD_GAME_STATS_FILE: &str = "travel-card-game-stats.jsonl";
const FACT_SUGGESTIONS_FILE: &str = "fact-suggestions.jsonl";
const FACT_SUGGESTIONS_DEFAULT_LIMIT: usize = 100;
const FACT_SUGGESTIONS_MAX_LIMIT: usize = 500;

#[derive(Debug, Deserialize, Serialize)]
struct ScoreData {
    equation: String,
    colors: String,
    mode: String,
    rating: f64,
}

#[derive(Debug, Serialize)]
struct ScoreRecord {
    date: String,
    equation: String,
    colors: String,
    mode: String,
    rating: f64,
}

/// A single end-of-run report from the travel card game.
///
/// The nested `scores`, `run` and `career` blobs are kept as raw JSON so the
/// backend does not have to track the game's evolving stats schema. Any
/// additional top-level fields the client sends are preserved via `extra`.
#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct TravelCardGameStats {
    commit: String,
    user_agent: String,
    origin: String,
    duration_ms: u64,
    seed: Value,
    anomalies: Vec<Value>,
    scores: Value,
    run: Value,
    career: Value,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

/// A fact suggestion submitted from the family-tree "suggest a fact" form.
///
/// All fields are optional at the deserialization layer so that validation is
/// handled by `validate_fact_suggestion` and always produces a consistent error
/// body, rather than actix-web's default extractor error.
#[derive(Debug, Deserialize)]
struct FactSuggestionRequest {
    #[serde(default)]
    kind: String,
    #[serde(default)]
    person: String,
    #[serde(default)]
    person_name: String,
    #[serde(default)]
    fact: String,
    #[serde(default)]
    original_fact: String,
    #[serde(default)]
    submitter: String,
}

/// A stored fact suggestion, one JSON object per line in the suggestions file.
#[derive(Debug, Serialize, Deserialize)]
struct FactSuggestionRecord {
    id: u64,
    #[serde(rename = "receivedAt")]
    received_at: String,
    kind: String,
    person: String,
    person_name: String,
    fact: String,
    original_fact: String,
    submitter: String,
    status: String,
}

/// Query parameters for the list endpoint. `cursor` is opaque to the client.
#[derive(Debug, Deserialize)]
struct ListFactSuggestionsQuery {
    cursor: Option<String>,
    limit: Option<usize>,
}

/// Paginated response for the list endpoint.
#[derive(Debug, Serialize)]
struct FactSuggestionsPage {
    submissions: Vec<Value>,
    next_cursor: Option<String>,
    has_more: bool,
}

struct AppState {
    travel_card_game_stats_file: String,
    fact_suggestions_file: String,
    fact_suggestions_token: String,
}

fn validate_origin(req: &HttpRequest) -> Result<(), HttpResponse> {
    match req.headers().get("origin").and_then(|h| h.to_str().ok()) {
        Some(origin) if VALID_ORIGINS.contains(&origin) => Ok(()),
        Some(_) => Err(HttpResponse::Forbidden().body("Invalid origin")),
        None => Err(HttpResponse::BadRequest().body("Missing origin header")),
    }
}

/// Shared-secret check for the review-only list endpoint.
///
/// The list endpoint is called by a script, not a browser, so there is no
/// `Origin` header to validate. If no token is configured the endpoint refuses
/// every request rather than exposing submissions publicly.
fn validate_token(req: &HttpRequest, expected: &str) -> Result<(), HttpResponse> {
    if expected.is_empty() {
        return Err(HttpResponse::Unauthorized().body("List endpoint is not configured"));
    }

    let provided = req
        .headers()
        .get("authorization")
        .and_then(|h| h.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "));

    match provided {
        Some(token) if token == expected => Ok(()),
        _ => Err(HttpResponse::Unauthorized().body("Missing or invalid token")),
    }
}

fn validate_fact_suggestion(suggestion: &FactSuggestionRequest) -> Result<(), &'static str> {
    if suggestion.kind != "new" && suggestion.kind != "edit" {
        return Err("Kind must be \"new\" or \"edit\"");
    }
    if suggestion.fact.trim().is_empty() {
        return Err("Fact must not be empty");
    }
    if suggestion.fact.len() > 2000 {
        return Err("Fact must be 2000 characters or less");
    }
    if suggestion.original_fact.len() > 2000 {
        return Err("Original fact must be 2000 characters or less");
    }
    if suggestion.person.len() > 200 {
        return Err("Person must be 200 characters or less");
    }
    if suggestion.person_name.len() > 200 {
        return Err("Person name must be 200 characters or less");
    }
    if suggestion.submitter.len() > 100 {
        return Err("Submitter must be 100 characters or less");
    }
    Ok(())
}

/// Next monotonic id, derived from the highest id currently stored on disk.
///
/// This keeps ids increasing across restarts without extra shared state. The
/// review queue is low-traffic, so the cost of scanning the file is negligible.
fn next_suggestion_id(path: &str) -> u64 {
    let contents = match std::fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(_) => return 1,
    };

    let mut max_id = 0;
    for line in contents.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Ok(value) = serde_json::from_str::<Value>(line)
            && let Some(id) = value.get("id").and_then(Value::as_u64)
        {
            max_id = max_id.max(id);
        }
    }

    max_id + 1
}

/// Read up to `limit` records starting strictly after the byte `cursor`.
///
/// Returns the parsed records and, when more data remains, the byte offset just
/// after the last returned record (the cursor for the next page).
fn read_suggestion_page(
    path: &str,
    cursor: u64,
    limit: usize,
) -> std::io::Result<(Vec<Value>, Option<u64>)> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((Vec::new(), None)),
        Err(e) => return Err(e),
    };

    let mut reader = BufReader::new(file);
    reader.seek(SeekFrom::Start(cursor))?;

    let mut submissions = Vec::new();
    let mut offset = cursor;
    let mut line = String::new();

    loop {
        if submissions.len() >= limit {
            return if reader.fill_buf()?.is_empty() {
                Ok((submissions, None))
            } else {
                Ok((submissions, Some(offset)))
            };
        }

        line.clear();
        let bytes_read = reader.read_line(&mut line)?;
        if bytes_read == 0 {
            return Ok((submissions, None));
        }
        offset += bytes_read as u64;

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
            submissions.push(value);
        }
    }
}

async fn ping() -> impl Responder {
    HttpResponse::Ok().body("pong")
}

async fn submit_score(req: HttpRequest, score_data: web::Json<ScoreData>) -> impl Responder {
    if let Err(response) = validate_origin(&req) {
        return response;
    }

    // Validate rating range
    if score_data.rating < 1.0 || score_data.rating > 5.0 {
        return HttpResponse::BadRequest().body("Rating must be between 1 and 5");
    }

    if score_data.equation.len() > 500 {
        return HttpResponse::BadRequest().body("Equation must be 500 characters or less");
    }
    if score_data.colors.len() > 40 {
        return HttpResponse::BadRequest().body("Colors must be 40 characters or less");
    }
    if score_data.mode.len() > 40 {
        return HttpResponse::BadRequest().body("Mode must be 40 characters or less");
    }

    // Create score record with current date
    let record = ScoreRecord {
        date: Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
        equation: score_data.equation.clone(),
        colors: score_data.colors.clone(),
        mode: score_data.mode.clone(),
        rating: score_data.rating,
    };

    // Append to CSV file
    let result = append_to_csv(&record);

    match result {
        Ok(_) => HttpResponse::Ok().json(record),
        Err(e) => HttpResponse::InternalServerError().body(format!("Failed to save: {}", e)),
    }
}

async fn submit_travel_card_game_stats(
    req: HttpRequest,
    state: web::Data<AppState>,
    stats: web::Json<TravelCardGameStats>,
) -> impl Responder {
    if let Err(response) = validate_origin(&req) {
        return response;
    }

    if stats.commit.len() > 100 {
        return HttpResponse::BadRequest().body("Commit must be 100 characters or less");
    }
    if stats.user_agent.len() > 1000 {
        return HttpResponse::BadRequest().body("User agent must be 1000 characters or less");
    }
    if stats.origin.len() > 200 {
        return HttpResponse::BadRequest().body("Origin must be 200 characters or less");
    }

    // Re-serialize so unknown fields survive and we can stamp the arrival time.
    let mut report = match serde_json::to_value(&*stats) {
        Ok(value) => value,
        Err(e) => {
            return HttpResponse::InternalServerError()
                .body(format!("Failed to serialize report: {}", e));
        }
    };

    if let Value::Object(map) = &mut report {
        map.insert(
            "receivedAt".to_string(),
            Value::String(Local::now().to_rfc3339()),
        );
    }

    match append_json_line(&state.travel_card_game_stats_file, &report) {
        Ok(_) => HttpResponse::Ok().json(report),
        Err(e) => HttpResponse::InternalServerError().body(format!("Failed to save: {}", e)),
    }
}

/// Store a new fact suggestion (or an edit to an existing one).
async fn submit_fact_suggestion(
    req: HttpRequest,
    state: web::Data<AppState>,
    suggestion: web::Json<FactSuggestionRequest>,
) -> impl Responder {
    if let Err(response) = validate_origin(&req) {
        return response;
    }

    if let Err(message) = validate_fact_suggestion(&suggestion) {
        return HttpResponse::BadRequest().body(message);
    }

    let record = FactSuggestionRecord {
        id: next_suggestion_id(&state.fact_suggestions_file),
        received_at: Local::now().to_rfc3339(),
        kind: suggestion.kind.clone(),
        person: suggestion.person.clone(),
        person_name: suggestion.person_name.clone(),
        fact: suggestion.fact.clone(),
        original_fact: suggestion.original_fact.clone(),
        submitter: suggestion.submitter.clone(),
        status: "pending".to_string(),
    };

    let value = match serde_json::to_value(&record) {
        Ok(value) => value,
        Err(e) => {
            return HttpResponse::InternalServerError()
                .body(format!("Failed to serialize suggestion: {}", e));
        }
    };

    match append_json_line(&state.fact_suggestions_file, &value) {
        Ok(_) => HttpResponse::Ok().json(record),
        Err(e) => HttpResponse::InternalServerError().body(format!("Failed to save: {}", e)),
    }
}

/// List stored fact suggestions, oldest first, starting after an opaque cursor.
async fn list_fact_suggestions(
    req: HttpRequest,
    state: web::Data<AppState>,
    query: web::Query<ListFactSuggestionsQuery>,
) -> impl Responder {
    if let Err(response) = validate_token(&req, &state.fact_suggestions_token) {
        return response;
    }

    let cursor = match query.cursor.as_deref() {
        None | Some("") => 0,
        Some(raw) => match raw.parse::<u64>() {
            Ok(value) => value,
            Err(_) => return HttpResponse::BadRequest().body("Invalid cursor"),
        },
    };

    let limit = query
        .limit
        .unwrap_or(FACT_SUGGESTIONS_DEFAULT_LIMIT)
        .clamp(1, FACT_SUGGESTIONS_MAX_LIMIT);

    match read_suggestion_page(&state.fact_suggestions_file, cursor, limit) {
        Ok((submissions, next_offset)) => HttpResponse::Ok().json(FactSuggestionsPage {
            submissions,
            next_cursor: next_offset.map(|offset| offset.to_string()),
            has_more: next_offset.is_some(),
        }),
        Err(e) => HttpResponse::InternalServerError().body(format!("Failed to read: {}", e)),
    }
}

fn append_to_csv(record: &ScoreRecord) -> Result<(), Box<dyn std::error::Error>> {
    let file_exists = std::path::Path::new("scores.csv").exists();

    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open("scores.csv")?;

    let mut writer = csv::Writer::from_writer(file);

    // Write header if file is new
    if !file_exists {
        writer.write_record(["date", "equation", "colors", "mode", "rating"])?;
    }

    // Write the record
    writer.write_record(&[
        &record.date,
        &record.equation,
        &record.colors,
        &record.mode,
        &record.rating.to_string(),
    ])?;

    writer.flush()?;

    Ok(())
}

/// Append a single report as one JSON object per line (JSON Lines).
fn append_json_line(path: &str, value: &Value) -> Result<(), Box<dyn std::error::Error>> {
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    serde_json::to_writer(&mut file, value)?;
    file.write_all(b"\n")?;
    file.flush()?;
    Ok(())
}

#[actix_web::main]
async fn main() -> std::io::Result<()> {
    println!("Starting server on http://localhost:8080");

    HttpServer::new(|| {
        let cors = Cors::default()
            .allow_any_header()
            .allow_any_method()
            .allowed_origin("https://mousetail.github.io")
            .allowed_origin("http://localhost:5173")
            .max_age(3600);

        App::new()
            .app_data(web::Data::new(AppState {
                travel_card_game_stats_file: std::env::var("TRAVEL_CARD_GAME_STATS_FILE")
                    .unwrap_or_else(|_| TRAVEL_CARD_GAME_STATS_FILE.to_string()),
                fact_suggestions_file: std::env::var("FACT_SUGGESTIONS_FILE")
                    .unwrap_or_else(|_| FACT_SUGGESTIONS_FILE.to_string()),
                fact_suggestions_token: std::env::var("FACT_SUGGESTIONS_TOKEN").unwrap_or_default(),
            }))
            .wrap(cors)
            .service(web::resource("/submit").route(web::post().to(submit_score)))
            .service(
                web::resource("/travel-card-game-stats")
                    .route(web::post().to(submit_travel_card_game_stats)),
            )
            .service(
                web::resource("/fact-suggestions")
                    .route(web::post().to(submit_fact_suggestion))
                    .route(web::get().to(list_fact_suggestions)),
            )
            .service(web::resource("/ping").route(web::get()).to(ping))
    })
    .bind("127.0.0.1:8080")?
    .run()
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::http::StatusCode;
    use actix_web::test;

    fn sample_report() -> Value {
        serde_json::json!({
            "commit": "abc123",
            "userAgent": "test-agent",
            "origin": "http://localhost:5173",
            "durationMs": 1234,
            "seed": 42,
            "anomalies": [{ "type": "deathOutsideDangerZone" }],
            "scores": { "total": 10 },
            "run": { "cards": { "foo": { "played": 3 } } },
            "career": { "cards": { "foo": { "played": 5 } } }
        })
    }

    fn temp_path(name: &str) -> String {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "fractal-hash-scores-{}-{}.jsonl",
            name,
            std::process::id()
        ));
        path.to_string_lossy().into_owned()
    }

    macro_rules! test_app {
        ($path:expr) => {
            test::init_service(
                App::new()
                    .app_data(web::Data::new(AppState {
                        travel_card_game_stats_file: $path.to_string(),
                        fact_suggestions_file: temp_path("unused-suggestions"),
                        fact_suggestions_token: "test-token".to_string(),
                    }))
                    .service(
                        web::resource("/travel-card-game-stats")
                            .route(web::post().to(submit_travel_card_game_stats)),
                    ),
            )
            .await
        };
    }

    macro_rules! test_suggestions_app {
        ($path:expr, $token:expr) => {
            test::init_service(
                App::new()
                    .app_data(web::Data::new(AppState {
                        travel_card_game_stats_file: temp_path("unused-stats"),
                        fact_suggestions_file: $path.to_string(),
                        fact_suggestions_token: $token.to_string(),
                    }))
                    .service(
                        web::resource("/fact-suggestions")
                            .route(web::post().to(submit_fact_suggestion))
                            .route(web::get().to(list_fact_suggestions)),
                    ),
            )
            .await
        };
    }

    fn post_report(origin: Option<&str>, report: &Value) -> actix_http::Request {
        let mut builder = test::TestRequest::post()
            .uri("/travel-card-game-stats")
            .insert_header(("content-type", "application/json"))
            .set_payload(serde_json::to_string(report).unwrap());

        if let Some(origin) = origin {
            builder = builder.insert_header(("origin", origin));
        }

        builder.to_request()
    }

    #[actix_web::test]
    async fn accepts_valid_report_and_appends_line() {
        let path = temp_path("valid");
        let app = test_app!(&path);

        let response = test::call_service(
            &app,
            post_report(Some("http://localhost:5173"), &sample_report()),
        )
        .await;
        assert!(response.status().is_success());

        let contents = std::fs::read_to_string(&path).expect("report file should exist");
        let stored: Value = serde_json::from_str(contents.trim()).expect("valid json line");
        assert_eq!(stored["commit"], "abc123");
        assert_eq!(stored["run"]["cards"]["foo"]["played"], 3);
        assert!(stored["receivedAt"].is_string());

        std::fs::remove_file(&path).ok();
    }

    #[actix_web::test]
    async fn preserves_unknown_top_level_fields() {
        let path = temp_path("extra-fields");
        let app = test_app!(&path);

        let mut report = sample_report();
        report["futureField"] = Value::String("keep me".to_string());

        let response =
            test::call_service(&app, post_report(Some("http://localhost:5173"), &report)).await;
        assert!(response.status().is_success());

        let contents = std::fs::read_to_string(&path).expect("report file should exist");
        let stored: Value = serde_json::from_str(contents.trim()).expect("valid json line");
        assert_eq!(stored["futureField"], "keep me");

        std::fs::remove_file(&path).ok();
    }

    #[actix_web::test]
    async fn rejects_unknown_origin() {
        let path = temp_path("unknown-origin");
        let app = test_app!(&path);

        let response = test::call_service(
            &app,
            post_report(Some("https://evil.example"), &sample_report()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert!(!std::path::Path::new(&path).exists());
    }

    #[actix_web::test]
    async fn rejects_missing_origin() {
        let path = temp_path("missing-origin");
        let app = test_app!(&path);

        let response = test::call_service(&app, post_report(None, &sample_report())).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!std::path::Path::new(&path).exists());
    }

    #[actix_web::test]
    async fn rejects_oversized_commit() {
        let path = temp_path("oversized-commit");
        let app = test_app!(&path);

        let mut report = sample_report();
        report["commit"] = Value::String("x".repeat(101));

        let response =
            test::call_service(&app, post_report(Some("http://localhost:5173"), &report)).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!std::path::Path::new(&path).exists());
    }

    fn sample_suggestion() -> Value {
        serde_json::json!({
            "kind": "new",
            "person": "oscar-solanor",
            "person_name": "Oscar Solanor",
            "fact": "Oscar once climbed the north spire.",
            "original_fact": "",
            "submitter": "A reader"
        })
    }

    fn post_suggestion(origin: Option<&str>, suggestion: &Value) -> actix_http::Request {
        let mut builder = test::TestRequest::post()
            .uri("/fact-suggestions")
            .insert_header(("content-type", "application/json"))
            .set_payload(serde_json::to_string(suggestion).unwrap());

        if let Some(origin) = origin {
            builder = builder.insert_header(("origin", origin));
        }

        builder.to_request()
    }

    fn get_suggestions(token: Option<&str>, query: &str) -> actix_http::Request {
        let uri = if query.is_empty() {
            "/fact-suggestions".to_string()
        } else {
            format!("/fact-suggestions?{}", query)
        };

        let mut builder = test::TestRequest::get().uri(&uri);
        if let Some(token) = token {
            builder = builder.insert_header(("authorization", format!("Bearer {}", token)));
        }

        builder.to_request()
    }

    async fn body_json(response: actix_web::dev::ServiceResponse) -> Value {
        let body = test::read_body(response).await;
        serde_json::from_slice(&body).expect("response body should be json")
    }

    #[actix_web::test]
    async fn accepts_valid_suggestion_and_appends_line() {
        let path = temp_path("suggestion-valid");
        let app = test_suggestions_app!(&path, "secret");

        let response = test::call_service(
            &app,
            post_suggestion(Some("http://localhost:5173"), &sample_suggestion()),
        )
        .await;
        assert!(response.status().is_success());

        let body = body_json(response).await;
        assert_eq!(body["id"], 1);
        assert_eq!(body["kind"], "new");
        assert_eq!(body["person"], "oscar-solanor");
        assert_eq!(body["person_name"], "Oscar Solanor");
        assert_eq!(body["status"], "pending");
        assert!(body["receivedAt"].is_string());

        let contents = std::fs::read_to_string(&path).expect("suggestion file should exist");
        let stored: Value = serde_json::from_str(contents.trim()).expect("valid json line");
        assert_eq!(stored["id"], 1);
        assert_eq!(stored["fact"], "Oscar once climbed the north spire.");
        assert_eq!(stored["status"], "pending");

        std::fs::remove_file(&path).ok();
    }

    #[actix_web::test]
    async fn accepts_suggestion_without_optional_fields() {
        let path = temp_path("suggestion-minimal");
        let app = test_suggestions_app!(&path, "secret");

        let suggestion = serde_json::json!({
            "kind": "edit",
            "person": "oscar-solanor",
            "person_name": "Oscar Solanor",
            "fact": "Updated fact text."
        });

        let response = test::call_service(
            &app,
            post_suggestion(Some("http://localhost:5173"), &suggestion),
        )
        .await;
        assert!(response.status().is_success());

        let body = body_json(response).await;
        assert_eq!(body["original_fact"], "");
        assert_eq!(body["submitter"], "");

        std::fs::remove_file(&path).ok();
    }

    #[actix_web::test]
    async fn rejects_empty_fact() {
        let path = temp_path("suggestion-empty-fact");
        let app = test_suggestions_app!(&path, "secret");

        let mut suggestion = sample_suggestion();
        suggestion["fact"] = Value::String("   ".to_string());

        let response = test::call_service(
            &app,
            post_suggestion(Some("http://localhost:5173"), &suggestion),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!std::path::Path::new(&path).exists());
    }

    #[actix_web::test]
    async fn rejects_invalid_kind() {
        let path = temp_path("suggestion-invalid-kind");
        let app = test_suggestions_app!(&path, "secret");

        let mut suggestion = sample_suggestion();
        suggestion["kind"] = Value::String("delete".to_string());

        let response = test::call_service(
            &app,
            post_suggestion(Some("http://localhost:5173"), &suggestion),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!std::path::Path::new(&path).exists());
    }

    #[actix_web::test]
    async fn rejects_oversized_fact() {
        let path = temp_path("suggestion-oversized-fact");
        let app = test_suggestions_app!(&path, "secret");

        let mut suggestion = sample_suggestion();
        suggestion["fact"] = Value::String("x".repeat(2001));

        let response = test::call_service(
            &app,
            post_suggestion(Some("http://localhost:5173"), &suggestion),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!std::path::Path::new(&path).exists());
    }

    #[actix_web::test]
    async fn rejects_unknown_origin_for_suggestion() {
        let path = temp_path("suggestion-unknown-origin");
        let app = test_suggestions_app!(&path, "secret");

        let response = test::call_service(
            &app,
            post_suggestion(Some("https://evil.example"), &sample_suggestion()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert!(!std::path::Path::new(&path).exists());
    }

    #[actix_web::test]
    async fn list_requires_valid_token() {
        let path = temp_path("suggestion-auth");
        let app = test_suggestions_app!(&path, "secret");

        let missing = test::call_service(&app, get_suggestions(None, "")).await;
        assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);

        let wrong = test::call_service(&app, get_suggestions(Some("nope"), "")).await;
        assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);

        let ok = test::call_service(&app, get_suggestions(Some("secret"), "")).await;
        assert!(ok.status().is_success());
    }

    #[actix_web::test]
    async fn list_returns_empty_when_file_missing() {
        let path = temp_path("suggestion-empty-list");
        let app = test_suggestions_app!(&path, "secret");

        let response = test::call_service(&app, get_suggestions(Some("secret"), "")).await;
        assert!(response.status().is_success());

        let body = body_json(response).await;
        assert_eq!(body["submissions"], serde_json::json!([]));
        assert!(body["next_cursor"].is_null());
        assert_eq!(body["has_more"], false);
    }

    #[actix_web::test]
    async fn list_paginates_with_opaque_cursor() {
        let path = temp_path("suggestion-pagination");
        let app = test_suggestions_app!(&path, "secret");

        for index in 0..3 {
            let mut suggestion = sample_suggestion();
            suggestion["fact"] = Value::String(format!("Fact number {}", index));
            let response = test::call_service(
                &app,
                post_suggestion(Some("http://localhost:5173"), &suggestion),
            )
            .await;
            assert!(response.status().is_success());
        }

        let first = test::call_service(&app, get_suggestions(Some("secret"), "limit=2")).await;
        let first_body = body_json(first).await;
        assert_eq!(first_body["submissions"].as_array().unwrap().len(), 2);
        assert_eq!(first_body["submissions"][0]["id"], 1);
        assert_eq!(first_body["submissions"][1]["id"], 2);
        assert_eq!(first_body["has_more"], true);
        let cursor = first_body["next_cursor"].as_str().expect("cursor string");
        assert!(!cursor.is_empty());

        let second = test::call_service(
            &app,
            get_suggestions(Some("secret"), &format!("limit=2&cursor={}", cursor)),
        )
        .await;
        let second_body = body_json(second).await;
        assert_eq!(second_body["submissions"].as_array().unwrap().len(), 1);
        assert_eq!(second_body["submissions"][0]["id"], 3);
        assert_eq!(second_body["has_more"], false);
        assert!(second_body["next_cursor"].is_null());

        std::fs::remove_file(&path).ok();
    }

    #[actix_web::test]
    async fn list_rejects_invalid_cursor() {
        let path = temp_path("suggestion-invalid-cursor");
        let app = test_suggestions_app!(&path, "secret");

        let response =
            test::call_service(&app, get_suggestions(Some("secret"), "cursor=not-a-number")).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
}
