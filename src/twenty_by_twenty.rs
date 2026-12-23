use crate::common::{append_json_line, validate_origin, validate_token};
use actix_web::{HttpRequest, HttpResponse, Responder, web};
use chrono::Local;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::fs::File;
use std::io::{BufRead, BufReader, Seek, SeekFrom};

pub(crate) const DEFAULT_STATS_FILE: &str = "20x20-stats.jsonl";

const DEFAULT_LIMIT: usize = 100;
const MAX_LIMIT: usize = 500;

/// Sanity cap for the gameplay counters. Anything larger is almost certainly a
/// bug or an attempt to bloat the log.
const MAX_COUNTER: u64 = 1_000_000;
const MAX_PLAYER_ID_BYTES: usize = 64;
const MAX_GIT_COMMIT_BYTES: usize = 100;
const MAX_RECENT_SEARCHES: usize = 3;
const MAX_RECENT_SEARCH_BYTES: usize = 200;
const MAX_MERGE_DEPTH: usize = 20;
const MAX_MERGE_LEAVES: usize = 400;
const MAX_MERGE_WORD_BYTES: usize = 200;

pub(crate) struct State {
    pub(crate) file: String,
    pub(crate) token: String,
}

/// A single anonymous gameplay ping from the `20 by 20` browser game.
///
/// The `merges` tree is kept as raw JSON so the backend does not have to track
/// the game's evolving merge schema. Any additional top-level fields the client
/// sends are preserved via `extra` so the client can add fields later without
/// breaking the server.
#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TwentyByTwentyStats {
    player_id: String,
    /// Git commit the client was built from, e.g. a full/short hash or
    /// `<commit>-dirty` for an uncommitted build. Required so a ping can be
    /// traced back to the exact category config.
    git_commit: String,
    mistakes: u64,
    drags_without_merge: u64,
    searches: u64,
    recent_searches: Vec<String>,
    merges: Value,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

/// Query parameters for the list endpoint. `cursor` is opaque to the client.
#[derive(Debug, Deserialize)]
pub(crate) struct ListStatsQuery {
    cursor: Option<String>,
    limit: Option<usize>,
}

/// Paginated response for the list endpoint.
#[derive(Debug, Serialize)]
pub(crate) struct StatsPage {
    pings: Vec<Value>,
    /// Opaque resume position: pass it back as `cursor` to continue. Always
    /// present (it is the byte offset after the last returned record), so a
    /// polling client never loses its place.
    next_cursor: String,
    /// `true` iff calling again immediately with `next_cursor` would return at
    /// least one more record. Loop on this, not on `next_cursor`.
    has_more: bool,
}

fn validate_stats(stats: &TwentyByTwentyStats) -> Result<(), String> {
    if stats.player_id.is_empty() {
        return Err("playerId must not be empty".into());
    }
    if stats.player_id.len() > MAX_PLAYER_ID_BYTES {
        return Err("playerId must be 64 bytes or less".into());
    }
    if stats.git_commit.is_empty() {
        return Err("gitCommit must not be empty".into());
    }
    if stats.git_commit.len() > MAX_GIT_COMMIT_BYTES {
        return Err("gitCommit must be 100 bytes or less".into());
    }
    if stats.mistakes > MAX_COUNTER {
        return Err("mistakes must be 1000000 or less".into());
    }
    if stats.drags_without_merge > MAX_COUNTER {
        return Err("dragsWithoutMerge must be 1000000 or less".into());
    }
    if stats.searches > MAX_COUNTER {
        return Err("searches must be 1000000 or less".into());
    }
    if stats.recent_searches.len() > MAX_RECENT_SEARCHES {
        return Err("recentSearches must have at most 3 entries".into());
    }
    for search in &stats.recent_searches {
        if search.len() > MAX_RECENT_SEARCH_BYTES {
            return Err("recentSearches entries must be 200 bytes or less".into());
        }
    }

    let merges = stats.merges.as_array().ok_or("merges must be an array")?;
    let mut leaves = 0usize;
    for group in merges {
        validate_merges(group, 1, &mut leaves)?;
    }
    Ok(())
}

/// Recursively validate a merge group: only strings and arrays, bounded depth,
/// bounded total word count, bounded word length.
fn validate_merges(value: &Value, depth: usize, leaves: &mut usize) -> Result<(), String> {
    if depth > MAX_MERGE_DEPTH {
        return Err("Merge nesting is too deep".into());
    }
    match value {
        Value::String(text) => {
            if text.len() > MAX_MERGE_WORD_BYTES {
                return Err("Merge word is too long".into());
            }
            *leaves += 1;
            if *leaves > MAX_MERGE_LEAVES {
                return Err("Too many merged words".into());
            }
            Ok(())
        }
        Value::Array(items) => {
            for item in items {
                validate_merges(item, depth + 1, leaves)?;
            }
            Ok(())
        }
        _ => Err("Merges must be strings or nested arrays".into()),
    }
}

/// Store a new anonymous gameplay ping.
pub(crate) async fn submit_stats(
    req: HttpRequest,
    state: web::Data<State>,
    stats: web::Json<TwentyByTwentyStats>,
) -> impl Responder {
    if let Err(response) = validate_origin(&req) {
        return response;
    }

    if let Err(message) = validate_stats(&stats) {
        return HttpResponse::BadRequest().body(message);
    }

    // Re-serialize so unknown fields survive and we can stamp the arrival time.
    let mut record = match serde_json::to_value(&*stats) {
        Ok(value) => value,
        Err(e) => {
            return HttpResponse::InternalServerError()
                .body(format!("Failed to serialize report: {}", e));
        }
    };

    if let Value::Object(map) = &mut record {
        map.insert(
            "receivedAt".to_string(),
            Value::String(Local::now().to_rfc3339()),
        );
    }

    match append_json_line(&state.file, &record) {
        Ok(_) => HttpResponse::Ok().json(record),
        Err(e) => HttpResponse::InternalServerError().body(format!("Failed to save: {}", e)),
    }
}

/// Read up to `limit` records starting strictly after the byte `cursor`.
///
/// Returns the parsed records, the byte offset to resume from next time (just
/// after the last record read, which equals the file length once caught up),
/// and whether more records are available *right now*.
fn read_stats_page(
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

    let mut pings = Vec::new();
    let mut offset = cursor;
    let mut line = String::new();

    loop {
        if pings.len() >= limit {
            let has_more = !reader.fill_buf()?.is_empty();
            return Ok((pings, offset, has_more));
        }

        line.clear();
        let bytes_read = reader.read_line(&mut line)?;
        if bytes_read == 0 {
            return Ok((pings, offset, false));
        }
        offset += bytes_read as u64;

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
            pings.push(value);
        }
    }
}

/// List stored gameplay pings, oldest first, starting after an opaque cursor.
pub(crate) async fn list_stats(
    req: HttpRequest,
    state: web::Data<State>,
    query: web::Query<ListStatsQuery>,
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

    match read_stats_page(&state.file, cursor, limit) {
        Ok((pings, next_offset, has_more)) => HttpResponse::Ok().json(StatsPage {
            pings,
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

    fn sample_ping() -> Value {
        serde_json::json!({
            "playerId": "9f2c1a7b4d8e0f3a6b9c2d5e8f1a4b7c",
            "gitCommit": "9edc2cbc94f5c3ff10f0cc8c8c1b6fd8197b33dd",
            "mistakes": 3,
            "dragsWithoutMerge": 12,
            "searches": 5,
            "recentSearches": ["savant", "permit", "visa"],
            "merges": [
                ["Permit", "Visa", ["Passport", "Diploma"]],
                ["Trees", "Bushes"]
            ]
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
                        web::resource("/20x20-stats")
                            .route(web::post().to(submit_stats))
                            .route(web::get().to(list_stats)),
                    ),
            )
            .await
        };
    }

    fn post_ping(origin: Option<&str>, ping: &Value) -> actix_http::Request {
        let mut builder = test::TestRequest::post()
            .uri("/20x20-stats")
            .insert_header(("content-type", "application/json"))
            .set_payload(serde_json::to_string(ping).unwrap());

        if let Some(origin) = origin {
            builder = builder.insert_header(("origin", origin));
        }

        builder.to_request()
    }

    fn get_stats(token: Option<&str>, query: &str) -> actix_http::Request {
        let uri = if query.is_empty() {
            "/20x20-stats".to_string()
        } else {
            format!("/20x20-stats?{}", query)
        };

        let mut builder = test::TestRequest::get().uri(&uri);
        if let Some(token) = token {
            builder = builder.insert_header(("authorization", format!("Bearer {}", token)));
        }

        builder.to_request()
    }

    #[actix_web::test]
    async fn accepts_valid_ping_and_appends_line() {
        let path = temp_path("20x20-valid");
        let app = test_app!(&path, "secret");

        let response = test::call_service(
            &app,
            post_ping(Some("http://localhost:5173"), &sample_ping()),
        )
        .await;
        assert!(response.status().is_success());

        let body = body_json(response).await;
        assert_eq!(body["playerId"], "9f2c1a7b4d8e0f3a6b9c2d5e8f1a4b7c");
        assert_eq!(
            body["gitCommit"],
            "9edc2cbc94f5c3ff10f0cc8c8c1b6fd8197b33dd"
        );
        assert_eq!(body["mistakes"], 3);
        assert_eq!(body["dragsWithoutMerge"], 12);
        assert_eq!(body["searches"], 5);
        assert_eq!(body["recentSearches"][0], "savant");
        assert_eq!(body["merges"][0][2][1], "Diploma");
        assert!(body["receivedAt"].is_string());

        let contents = std::fs::read_to_string(&path).expect("stats file should exist");
        let stored: Value = serde_json::from_str(contents.trim()).expect("valid json line");
        assert_eq!(stored["playerId"], "9f2c1a7b4d8e0f3a6b9c2d5e8f1a4b7c");
        assert_eq!(
            stored["gitCommit"],
            "9edc2cbc94f5c3ff10f0cc8c8c1b6fd8197b33dd"
        );
        assert_eq!(stored["merges"][1][0], "Trees");
        assert!(stored["receivedAt"].is_string());

        std::fs::remove_file(&path).ok();
    }

    #[actix_web::test]
    async fn preserves_unknown_top_level_fields() {
        let path = temp_path("20x20-extra-fields");
        let app = test_app!(&path, "secret");

        let mut ping = sample_ping();
        ping["futureField"] = Value::String("keep me".to_string());

        let response =
            test::call_service(&app, post_ping(Some("http://localhost:5173"), &ping)).await;
        assert!(response.status().is_success());

        let contents = std::fs::read_to_string(&path).expect("stats file should exist");
        let stored: Value = serde_json::from_str(contents.trim()).expect("valid json line");
        assert_eq!(stored["futureField"], "keep me");

        std::fs::remove_file(&path).ok();
    }

    #[actix_web::test]
    async fn rejects_unknown_origin() {
        let path = temp_path("20x20-unknown-origin");
        let app = test_app!(&path, "secret");

        let response = test::call_service(
            &app,
            post_ping(Some("https://evil.example"), &sample_ping()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert!(!std::path::Path::new(&path).exists());
    }

    #[actix_web::test]
    async fn rejects_missing_origin() {
        let path = temp_path("20x20-missing-origin");
        let app = test_app!(&path, "secret");

        let response = test::call_service(&app, post_ping(None, &sample_ping())).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!std::path::Path::new(&path).exists());
    }

    #[actix_web::test]
    async fn rejects_missing_git_commit() {
        let path = temp_path("20x20-missing-git-commit");
        let app = test_app!(&path, "secret");

        let mut ping = sample_ping();
        ping.as_object_mut().unwrap().remove("gitCommit");

        let response =
            test::call_service(&app, post_ping(Some("http://localhost:5173"), &ping)).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!std::path::Path::new(&path).exists());
    }

    #[actix_web::test]
    async fn rejects_empty_git_commit() {
        let path = temp_path("20x20-empty-git-commit");
        let app = test_app!(&path, "secret");

        let mut ping = sample_ping();
        ping["gitCommit"] = Value::String(String::new());

        let response =
            test::call_service(&app, post_ping(Some("http://localhost:5173"), &ping)).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!std::path::Path::new(&path).exists());
    }

    #[actix_web::test]
    async fn rejects_oversized_git_commit() {
        let path = temp_path("20x20-oversized-git-commit");
        let app = test_app!(&path, "secret");

        let mut ping = sample_ping();
        ping["gitCommit"] = Value::String("x".repeat(101));

        let response =
            test::call_service(&app, post_ping(Some("http://localhost:5173"), &ping)).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!std::path::Path::new(&path).exists());
    }

    #[actix_web::test]
    async fn rejects_negative_counter() {
        let path = temp_path("20x20-negative-counter");
        let app = test_app!(&path, "secret");

        let mut ping = sample_ping();
        ping["mistakes"] = serde_json::json!(-1);

        let response =
            test::call_service(&app, post_ping(Some("http://localhost:5173"), &ping)).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!std::path::Path::new(&path).exists());
    }

    #[actix_web::test]
    async fn rejects_oversized_counter() {
        let path = temp_path("20x20-oversized-counter");
        let app = test_app!(&path, "secret");

        let mut ping = sample_ping();
        ping["searches"] = serde_json::json!(1_000_001);

        let response =
            test::call_service(&app, post_ping(Some("http://localhost:5173"), &ping)).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!std::path::Path::new(&path).exists());
    }

    #[actix_web::test]
    async fn rejects_too_many_recent_searches() {
        let path = temp_path("20x20-too-many-searches");
        let app = test_app!(&path, "secret");

        let mut ping = sample_ping();
        ping["recentSearches"] = serde_json::json!(["a", "b", "c", "d"]);

        let response =
            test::call_service(&app, post_ping(Some("http://localhost:5173"), &ping)).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!std::path::Path::new(&path).exists());
    }

    #[actix_web::test]
    async fn rejects_non_string_merge_leaf() {
        let path = temp_path("20x20-bad-merge-leaf");
        let app = test_app!(&path, "secret");

        let mut ping = sample_ping();
        ping["merges"] = serde_json::json!([["Permit", 7]]);

        let response =
            test::call_service(&app, post_ping(Some("http://localhost:5173"), &ping)).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!std::path::Path::new(&path).exists());
    }

    #[actix_web::test]
    async fn rejects_merges_that_are_not_an_array() {
        let path = temp_path("20x20-merges-not-array");
        let app = test_app!(&path, "secret");

        let mut ping = sample_ping();
        ping["merges"] = serde_json::json!({ "not": "an array" });

        let response =
            test::call_service(&app, post_ping(Some("http://localhost:5173"), &ping)).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!std::path::Path::new(&path).exists());
    }

    #[actix_web::test]
    async fn rejects_merges_too_deep() {
        let path = temp_path("20x20-merge-depth");
        let app = test_app!(&path, "secret");

        // A group nested 20 arrays deep puts the leaf at depth 21.
        let mut group = Value::String("word".to_string());
        for _ in 0..20 {
            group = Value::Array(vec![group]);
        }

        let mut ping = sample_ping();
        ping["merges"] = Value::Array(vec![group]);

        let response =
            test::call_service(&app, post_ping(Some("http://localhost:5173"), &ping)).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!std::path::Path::new(&path).exists());
    }

    #[actix_web::test]
    async fn rejects_too_many_merge_leaves() {
        let path = temp_path("20x20-merge-leaves");
        let app = test_app!(&path, "secret");

        let words: Vec<Value> = (0..401)
            .map(|index| Value::String(format!("word{}", index)))
            .collect();
        let mut ping = sample_ping();
        ping["merges"] = Value::Array(vec![Value::Array(words)]);

        let response =
            test::call_service(&app, post_ping(Some("http://localhost:5173"), &ping)).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!std::path::Path::new(&path).exists());
    }

    #[actix_web::test]
    async fn list_requires_valid_token() {
        let path = temp_path("20x20-auth");
        let app = test_app!(&path, "secret");

        let missing = test::call_service(&app, get_stats(None, "")).await;
        assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);

        let wrong = test::call_service(&app, get_stats(Some("nope"), "")).await;
        assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);

        let ok = test::call_service(&app, get_stats(Some("secret"), "")).await;
        assert!(ok.status().is_success());
    }

    #[actix_web::test]
    async fn list_returns_empty_when_file_missing() {
        let path = temp_path("20x20-empty-list");
        let app = test_app!(&path, "secret");

        let response = test::call_service(&app, get_stats(Some("secret"), "")).await;
        assert!(response.status().is_success());

        let body = body_json(response).await;
        assert_eq!(body["pings"], serde_json::json!([]));
        assert_eq!(body["next_cursor"], "0");
        assert_eq!(body["has_more"], false);
    }

    #[actix_web::test]
    async fn list_paginates_with_opaque_cursor() {
        let path = temp_path("20x20-pagination");
        let app = test_app!(&path, "secret");

        for index in 0..3 {
            let mut ping = sample_ping();
            ping["playerId"] = Value::String(format!("player{}", index));
            let response =
                test::call_service(&app, post_ping(Some("http://localhost:5173"), &ping)).await;
            assert!(response.status().is_success());
        }

        let first = test::call_service(&app, get_stats(Some("secret"), "limit=2")).await;
        let first_body = body_json(first).await;
        assert_eq!(first_body["pings"].as_array().unwrap().len(), 2);
        assert_eq!(first_body["pings"][0]["playerId"], "player0");
        assert_eq!(first_body["pings"][1]["playerId"], "player1");
        assert_eq!(first_body["has_more"], true);
        let cursor = first_body["next_cursor"].as_str().expect("cursor string");
        assert!(!cursor.is_empty());

        let second = test::call_service(
            &app,
            get_stats(Some("secret"), &format!("limit=2&cursor={}", cursor)),
        )
        .await;
        let second_body = body_json(second).await;
        assert_eq!(second_body["pings"].as_array().unwrap().len(), 1);
        assert_eq!(second_body["pings"][0]["playerId"], "player2");
        assert_eq!(second_body["has_more"], false);

        std::fs::remove_file(&path).ok();
    }
}
