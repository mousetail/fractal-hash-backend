use crate::common::{append_json_line, validate_origin};
use actix_web::{HttpRequest, HttpResponse, Responder, web};
use chrono::Local;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub(crate) const DEFAULT_STATS_FILE: &str = "travel-card-game-stats.jsonl";

pub(crate) struct State {
    pub(crate) file: String,
}

/// A single end-of-run report from the travel card game.
///
/// The nested `scores`, `run` and `career` blobs are kept as raw JSON so the
/// backend does not have to track the game's evolving stats schema. Any
/// additional top-level fields the client sends are preserved via `extra`.
#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TravelCardGameStats {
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

pub(crate) async fn submit_travel_card_game_stats(
    req: HttpRequest,
    state: web::Data<State>,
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

    match append_json_line(&state.file, &mut report) {
        Ok(_) => HttpResponse::Ok().json(report),
        Err(e) => HttpResponse::InternalServerError().body(format!("Failed to save: {}", e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::temp_path;
    use actix_web::http::StatusCode;
    use actix_web::{App, test};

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

    macro_rules! test_app {
        ($path:expr) => {
            test::init_service(
                App::new()
                    .app_data(web::Data::new(State {
                        file: $path.to_string(),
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
