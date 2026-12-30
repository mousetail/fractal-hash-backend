use crate::common::{append_json_line, validate_origin, validate_token};
use actix_web::{HttpRequest, HttpResponse, Responder, web};
use chrono::Local;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{BufRead, BufReader, Seek, SeekFrom};

pub(crate) const DEFAULT_SUGGESTIONS_FILE: &str = "fact-suggestions.jsonl";

/// Env var holding the Discord webhook URL used to announce new suggestions.
///
/// The value is read once at startup (see `main`) and the server refuses to
/// start without it.
pub(crate) const DISCORD_WEBHOOK_ENV: &str = "FACT_SUGGESTIONS_DISCORD_WEBHOOK";

/// Shared secret for the client-side anti-spam hash.
///
/// This is deliberately hard-coded: it is not a security boundary, only a cheap
/// speed bump for naive form-spam bots. The family-tree client must send
/// `sha256(FACT_HASH_SECRET + fact)` (lowercase hex) in the `fact_hash` field.
pub(crate) const FACT_HASH_SECRET: &str = "ft-2026-9b1d7c4e5a6f8a2c";

/// Discord rejects messages longer than this many characters.
const DISCORD_CONTENT_LIMIT: usize = 2000;

const DEFAULT_LIMIT: usize = 100;
const MAX_LIMIT: usize = 500;

pub(crate) struct State {
    pub(crate) file: String,
    pub(crate) token: String,
    /// Discord webhook that receives a notification per new suggestion.
    pub(crate) discord_webhook: Option<String>,
}

/// A fact suggestion submitted from the family-tree "suggest a fact" form.
///
/// All fields are optional at the deserialization layer so that validation is
/// handled by `validate_fact_suggestion` and always produces a consistent error
/// body, rather than actix-web's default extractor error.
#[derive(Debug, Deserialize)]
pub(crate) struct FactSuggestionRequest {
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
    /// Anti-spam hash: `sha256(FACT_HASH_SECRET + fact)`, hex (any case).
    #[serde(default)]
    fact_hash: String,
}

/// A stored fact suggestion, one JSON object per line in the suggestions file.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct FactSuggestionRecord {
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
pub(crate) struct ListFactSuggestionsQuery {
    cursor: Option<String>,
    limit: Option<usize>,
}

/// Paginated response for the list endpoint.
#[derive(Debug, Serialize)]
pub(crate) struct FactSuggestionsPage {
    submissions: Vec<Value>,
    /// Opaque resume position: pass it back as `cursor` to continue. Always
    /// present (it is the byte offset after the last returned record), so a
    /// polling client never loses its place.
    next_cursor: String,
    /// `true` iff calling again immediately with `next_cursor` would return at
    /// least one more record. Loop on this, not on `next_cursor`.
    has_more: bool,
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
    // Accept any hex case and tolerate stray surrounding whitespace; the digest
    // itself is compared exactly.
    if suggestion.fact_hash.trim().to_ascii_lowercase() != fact_hash(&suggestion.fact) {
        return Err("Invalid or missing fact hash");
    }
    Ok(())
}

/// The anti-spam hash the client must send: `sha256(secret + fact)`, lowercase hex.
pub(crate) fn fact_hash(fact: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(FACT_HASH_SECRET.as_bytes());
    hasher.update(fact.as_bytes());
    to_hex(&hasher.finalize())
}

fn to_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;

    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{:02x}", byte);
    }
    out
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
/// Returns the parsed records, the byte offset to resume from next time (just
/// after the last record read, which equals the file length once caught up),
/// and whether more records are available *right now*.
///
/// The resume offset is always returned, even at end-of-file, so a caller that
/// polls for new submissions can `seek` straight to where it left off instead of
/// re-reading the whole file.
fn read_suggestion_page(
    path: &str,
    cursor: u64,
    limit: usize,
) -> std::io::Result<(Vec<Value>, u64, bool)> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok((Vec::new(), cursor, false));
        }
        Err(e) => return Err(e),
    };

    let mut reader = BufReader::new(file);
    reader.seek(SeekFrom::Start(cursor))?;

    let mut submissions = Vec::new();
    let mut offset = cursor;
    let mut line = String::new();

    loop {
        if submissions.len() >= limit {
            let has_more = !reader.fill_buf()?.is_empty();
            return Ok((submissions, offset, has_more));
        }

        line.clear();
        let bytes_read = reader.read_line(&mut line)?;
        if bytes_read == 0 {
            return Ok((submissions, offset, false));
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

/// Build the Discord message body for a stored suggestion (Formspree-style).
///
/// Truncated to Discord's per-message character limit so a maximum-length fact
/// cannot make the notification fail.
pub(crate) fn format_discord_message(record: &FactSuggestionRecord) -> String {
    let message = format!(
        "**New fact for {name}**\n\
         > kind: {kind}\n\
         > person: {person}\n\
         > person_name: {name}\n\
         > fact: {fact}\n\
         > original_fact: {original_fact}\n\
         > submitter: {submitter}",
        name = record.person_name,
        kind = record.kind,
        person = record.person,
        fact = record.fact,
        original_fact = record.original_fact,
        submitter = record.submitter,
    );

    message.chars().take(DISCORD_CONTENT_LIMIT).collect()
}

/// POST a message to a Discord webhook.
async fn notify_discord(webhook: &str, message: &str) -> Result<(), reqwest::Error> {
    let body = serde_json::json!({ "content": message }).to_string();

    reqwest::Client::new()
        .post(webhook)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body)
        .send()
        .await?
        .error_for_status()?;

    Ok(())
}

/// Store a new fact suggestion (or an edit to an existing one).
pub(crate) async fn submit_fact_suggestion(
    req: HttpRequest,
    state: web::Data<State>,
    suggestion: web::Json<FactSuggestionRequest>,
) -> impl Responder {
    if let Err(response) = validate_origin(&req) {
        return response;
    }

    if let Err(message) = validate_fact_suggestion(&suggestion) {
        return HttpResponse::BadRequest().body(message);
    }

    let record = FactSuggestionRecord {
        id: next_suggestion_id(&state.file),
        received_at: Local::now().to_rfc3339(),
        kind: suggestion.kind.clone(),
        person: suggestion.person.clone(),
        person_name: suggestion.person_name.clone(),
        fact: suggestion.fact.clone(),
        original_fact: suggestion.original_fact.clone(),
        submitter: suggestion.submitter.clone(),
        status: "pending".to_string(),
    };

    let mut value = match serde_json::to_value(&record) {
        Ok(value) => value,
        Err(e) => {
            return HttpResponse::InternalServerError()
                .body(format!("Failed to serialize suggestion: {}", e));
        }
    };

    match append_json_line(&state.file, &mut value) {
        Ok(_) => {
            if let Some(webhook) = state.discord_webhook.clone() {
                let message = format_discord_message(&record);
                // Fire-and-forget: a Discord outage must not fail the submission.
                actix_web::rt::spawn(async move {
                    if let Err(e) = notify_discord(&webhook, &message).await {
                        eprintln!("Failed to send Discord notification: {}", e);
                    }
                });
            }
            HttpResponse::Ok().json(record)
        }
        Err(e) => HttpResponse::InternalServerError().body(format!("Failed to save: {}", e)),
    }
}

/// List stored fact suggestions, oldest first, starting after an opaque cursor.
pub(crate) async fn list_fact_suggestions(
    req: HttpRequest,
    state: web::Data<State>,
    query: web::Query<ListFactSuggestionsQuery>,
) -> impl Responder {
    if let Err(response) = validate_token(&req, &state.token) {
        return response;
    }

    let cursor = match query.cursor.as_deref() {
        None | Some("") => 0,
        Some(raw) => match raw.parse::<u64>() {
            Ok(value) => value,
            Err(_) => return HttpResponse::BadRequest().body("Invalid cursor"),
        },
    };

    let limit = query.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);

    match read_suggestion_page(&state.file, cursor, limit) {
        Ok((submissions, next_offset, has_more)) => HttpResponse::Ok().json(FactSuggestionsPage {
            submissions,
            next_cursor: next_offset.to_string(),
            has_more,
        }),
        Err(e) => HttpResponse::InternalServerError().body(format!("Failed to read: {}", e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{body_json, temp_path};
    use actix_web::http::StatusCode;
    use actix_web::{App, test};

    fn sample_suggestion() -> Value {
        let fact = "Oscar once climbed the north spire.";
        serde_json::json!({
            "kind": "new",
            "person": "oscar-solanor",
            "person_name": "Oscar Solanor",
            "fact": fact,
            "original_fact": "",
            "submitter": "A reader",
            "fact_hash": fact_hash(fact),
        })
    }

    macro_rules! test_app {
        ($path:expr, $token:expr) => {
            test::init_service(
                App::new()
                    .app_data(web::Data::new(State {
                        file: $path.to_string(),
                        token: $token.to_string(),
                        discord_webhook: None,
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

    #[actix_web::test]
    async fn accepts_valid_suggestion_and_appends_line() {
        let path = temp_path("suggestion-valid");
        let app = test_app!(&path, "secret");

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
        let app = test_app!(&path, "secret");

        let fact = "Updated fact text.";
        let suggestion = serde_json::json!({
            "kind": "edit",
            "person": "oscar-solanor",
            "person_name": "Oscar Solanor",
            "fact": fact,
            "fact_hash": fact_hash(fact),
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
        let app = test_app!(&path, "secret");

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
        let app = test_app!(&path, "secret");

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
        let app = test_app!(&path, "secret");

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
        let app = test_app!(&path, "secret");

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
        let app = test_app!(&path, "secret");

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
        let app = test_app!(&path, "secret");

        let response = test::call_service(&app, get_suggestions(Some("secret"), "")).await;
        assert!(response.status().is_success());

        let body = body_json(response).await;
        assert_eq!(body["submissions"], serde_json::json!([]));
        assert_eq!(body["next_cursor"], "0");
        assert_eq!(body["has_more"], false);
    }

    #[actix_web::test]
    async fn list_paginates_with_opaque_cursor() {
        let path = temp_path("suggestion-pagination");
        let app = test_app!(&path, "secret");

        for index in 0..3 {
            let fact = format!("Fact number {}", index);
            let mut suggestion = sample_suggestion();
            suggestion["fact"] = Value::String(fact.clone());
            suggestion["fact_hash"] = Value::String(fact_hash(&fact));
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
        // The cursor is always present, even once caught up, so the caller can
        // resume from here later.
        assert!(second_body["next_cursor"].is_string());

        std::fs::remove_file(&path).ok();
    }

    #[actix_web::test]
    async fn cursor_resumes_after_catching_up() {
        let path = temp_path("suggestion-tail");
        let app = test_app!(&path, "secret");

        let response = test::call_service(
            &app,
            post_suggestion(Some("http://localhost:5173"), &sample_suggestion()),
        )
        .await;
        assert!(response.status().is_success());

        // First read returns the one record and a cursor to resume from.
        let first =
            body_json(test::call_service(&app, get_suggestions(Some("secret"), "")).await).await;
        assert_eq!(first["submissions"].as_array().unwrap().len(), 1);
        assert_eq!(first["has_more"], false);
        let cursor = first["next_cursor"].as_str().expect("cursor").to_string();
        assert!(!cursor.is_empty());

        // Polling again with the same cursor yields nothing new, and the cursor
        // stays put so the caller does not lose its place.
        let idle = body_json(
            test::call_service(
                &app,
                get_suggestions(Some("secret"), &format!("cursor={}", cursor)),
            )
            .await,
        )
        .await;
        assert_eq!(idle["submissions"].as_array().unwrap().len(), 0);
        assert_eq!(idle["has_more"], false);
        assert_eq!(idle["next_cursor"].as_str().unwrap(), cursor);

        // A new submission appended after the cursor is picked up on the next poll.
        let response = test::call_service(
            &app,
            post_suggestion(Some("http://localhost:5173"), &sample_suggestion()),
        )
        .await;
        assert!(response.status().is_success());

        let tail = body_json(
            test::call_service(
                &app,
                get_suggestions(Some("secret"), &format!("cursor={}", cursor)),
            )
            .await,
        )
        .await;
        assert_eq!(tail["submissions"].as_array().unwrap().len(), 1);
        assert_eq!(tail["submissions"][0]["id"], 2);
        assert_eq!(tail["has_more"], false);

        std::fs::remove_file(&path).ok();
    }

    #[actix_web::test]
    async fn list_rejects_invalid_cursor() {
        let path = temp_path("suggestion-invalid-cursor");
        let app = test_app!(&path, "secret");

        let response =
            test::call_service(&app, get_suggestions(Some("secret"), "cursor=not-a-number")).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[actix_web::test]
    async fn rejects_missing_fact_hash() {
        let path = temp_path("suggestion-missing-hash");
        let app = test_app!(&path, "secret");

        let mut suggestion = sample_suggestion();
        suggestion.as_object_mut().unwrap().remove("fact_hash");

        let response = test::call_service(
            &app,
            post_suggestion(Some("http://localhost:5173"), &suggestion),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!std::path::Path::new(&path).exists());
    }

    #[actix_web::test]
    async fn rejects_wrong_fact_hash() {
        let path = temp_path("suggestion-wrong-hash");
        let app = test_app!(&path, "secret");

        let mut suggestion = sample_suggestion();
        suggestion["fact_hash"] = Value::String("deadbeef".to_string());

        let response = test::call_service(
            &app,
            post_suggestion(Some("http://localhost:5173"), &suggestion),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!std::path::Path::new(&path).exists());
    }

    #[actix_web::test]
    async fn accepts_uppercase_fact_hash() {
        let path = temp_path("suggestion-uppercase-hash");
        let app = test_app!(&path, "secret");

        let mut suggestion = sample_suggestion();
        let hash = fact_hash("Oscar once climbed the north spire.").to_uppercase();
        suggestion["fact_hash"] = Value::String(hash);

        let response = test::call_service(
            &app,
            post_suggestion(Some("http://localhost:5173"), &suggestion),
        )
        .await;
        assert!(response.status().is_success());

        std::fs::remove_file(&path).ok();
    }

    #[actix_web::test]
    async fn fact_hash_pins_sha256_of_secret_plus_fact() {
        // Pins the exact algorithm so the family-tree client can be verified
        // against this vector: sha256("ft-2026-9b1d7c4e5a6f8a2c" + "hello").
        assert_eq!(
            fact_hash("hello"),
            "9bcc6a2244376ee9f3c6d80abe9038374f3679cce4ac798b678c3b008af72071"
        );
        assert_eq!(fact_hash("hello"), fact_hash("hello"));
        assert_ne!(fact_hash("hello"), fact_hash("hello "));
    }

    #[actix_web::test]
    async fn discord_message_matches_formspree_shape() {
        let record = FactSuggestionRecord {
            id: 1,
            received_at: "2026-01-01T00:00:00+00:00".to_string(),
            kind: "new".to_string(),
            person: "isabel-zuniga".to_string(),
            person_name: "Isabel Zúñiga".to_string(),
            fact: "Hernando states Isabela snuck her way onto the ship.".to_string(),
            original_fact: String::new(),
            submitter: String::new(),
            status: "pending".to_string(),
        };

        let expected = "**New fact for Isabel Zúñiga**\n\
             > kind: new\n\
             > person: isabel-zuniga\n\
             > person_name: Isabel Zúñiga\n\
             > fact: Hernando states Isabela snuck her way onto the ship.\n\
             > original_fact: \n\
             > submitter: ";

        assert_eq!(format_discord_message(&record), expected);
    }

    #[actix_web::test]
    async fn sends_discord_notification_on_success() {
        use std::sync::{Arc, Mutex};

        // Mock webhook receiver that records every body it receives.
        let received: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let captured = received.clone();

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind mock webhook");
        listener.set_nonblocking(true).expect("nonblocking");
        let addr = listener.local_addr().expect("mock webhook addr");

        let mock_server = actix_web::HttpServer::new(move || {
            let captured = captured.clone();
            App::new().route(
                "/hook",
                web::post().to(move |body: web::Bytes| {
                    let captured = captured.clone();
                    async move {
                        captured
                            .lock()
                            .unwrap()
                            .push(String::from_utf8_lossy(&body).into_owned());
                        HttpResponse::Ok().finish()
                    }
                }),
            )
        })
        .listen(listener)
        .expect("listen")
        .run();

        actix_web::rt::spawn(mock_server);

        let path = temp_path("suggestion-discord");
        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(State {
                    file: path.to_string(),
                    token: "secret".to_string(),
                    discord_webhook: Some(format!("http://{}/hook", addr)),
                }))
                .service(
                    web::resource("/fact-suggestions")
                        .route(web::post().to(submit_fact_suggestion))
                        .route(web::get().to(list_fact_suggestions)),
                ),
        )
        .await;

        let response = test::call_service(
            &app,
            post_suggestion(Some("http://localhost:5173"), &sample_suggestion()),
        )
        .await;
        assert!(response.status().is_success());

        // The notification is fire-and-forget; wait for the spawned task to land.
        let mut message = None;
        for _ in 0..100 {
            if let Some(value) = received.lock().unwrap().first().cloned() {
                message = Some(value);
                break;
            }
            actix_web::rt::time::sleep(std::time::Duration::from_millis(20)).await;
        }

        let message = message.expect("webhook should have been called");
        let payload: Value = serde_json::from_str(&message).expect("webhook payload is json");
        assert!(
            payload["content"]
                .as_str()
                .unwrap()
                .starts_with("**New fact for Oscar Solanor**")
        );

        std::fs::remove_file(&path).ok();
    }
}
