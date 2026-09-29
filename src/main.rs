use actix_cors::Cors;
use actix_web::{App, HttpRequest, HttpResponse, HttpServer, Responder, web};
use chrono::Local;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::fs::OpenOptions;
use std::io::Write;

const VALID_ORIGINS: [&str; 2] = ["https://mousetail.github.io", "http://localhost:5173"];
const TRAVEL_CARD_GAME_STATS_FILE: &str = "travel-card-game-stats.jsonl";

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

struct AppState {
    travel_card_game_stats_file: String,
}

fn validate_origin(req: &HttpRequest) -> Result<(), HttpResponse> {
    match req.headers().get("origin").and_then(|h| h.to_str().ok()) {
        Some(origin) if VALID_ORIGINS.contains(&origin) => Ok(()),
        Some(_) => Err(HttpResponse::Forbidden().body("Invalid origin")),
        None => Err(HttpResponse::BadRequest().body("Missing origin header")),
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
            }))
            .wrap(cors)
            .service(web::resource("/submit").route(web::post().to(submit_score)))
            .service(
                web::resource("/travel-card-game-stats")
                    .route(web::post().to(submit_travel_card_game_stats)),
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
                    }))
                    .service(
                        web::resource("/travel-card-game-stats")
                            .route(web::post().to(submit_travel_card_game_stats)),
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
}
