use crate::common::{append_json_line, validate_origin, validate_token};
use actix_web::{HttpRequest, HttpResponse, Responder, web};
use chrono::Local;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs::File;
use std::io::{BufRead, BufReader, Seek, SeekFrom};

pub(crate) const DEFAULT_SUGGESTIONS_FILE: &str = "fact-suggestions.jsonl";
const DEFAULT_LIMIT: usize = 100;
const MAX_LIMIT: usize = 500;

pub(crate) struct State {
    pub(crate) file: String,
    pub(crate) token: String,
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
    next_cursor: Option<String>,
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

    let value = match serde_json::to_value(&record) {
        Ok(value) => value,
        Err(e) => {
            return HttpResponse::InternalServerError()
                .body(format!("Failed to serialize suggestion: {}", e));
        }
    };

    match append_json_line(&state.file, &value) {
        Ok(_) => HttpResponse::Ok().json(record),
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
        Ok((submissions, next_offset)) => HttpResponse::Ok().json(FactSuggestionsPage {
            submissions,
            next_cursor: next_offset.map(|offset| offset.to_string()),
            has_more: next_offset.is_some(),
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
        serde_json::json!({
            "kind": "new",
            "person": "oscar-solanor",
            "person_name": "Oscar Solanor",
            "fact": "Oscar once climbed the north spire.",
            "original_fact": "",
            "submitter": "A reader"
        })
    }

    macro_rules! test_app {
        ($path:expr, $token:expr) => {
            test::init_service(
                App::new()
                    .app_data(web::Data::new(State {
                        file: $path.to_string(),
                        token: $token.to_string(),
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
        assert!(body["next_cursor"].is_null());
        assert_eq!(body["has_more"], false);
    }

    #[actix_web::test]
    async fn list_paginates_with_opaque_cursor() {
        let path = temp_path("suggestion-pagination");
        let app = test_app!(&path, "secret");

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
        let app = test_app!(&path, "secret");

        let response =
            test::call_service(&app, get_suggestions(Some("secret"), "cursor=not-a-number")).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
}
