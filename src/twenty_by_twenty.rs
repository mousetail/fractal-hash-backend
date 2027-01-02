use crate::category_config::ConfigCache;
use crate::common::{append_json_line, validate_origin, validate_token};
use actix_web::{HttpRequest, HttpResponse, Responder, web};
use chrono::Local;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::fs::File;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::sync::Arc;
use tokio::sync::Mutex;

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
const MAX_RECENT_MISTAKES: usize = 10;
const MAX_CATEGORY_NAMES: usize = 400;
const MAX_CATEGORY_NAME_BYTES: usize = 200;
const MAX_MERGE_DEPTH: usize = 20;
const MAX_MERGE_LEAVES: usize = 400;
const MAX_MERGE_WORD_BYTES: usize = 200;
/// Upper bound for a merge reference. A base ping with at most
/// `MAX_MERGE_LEAVES` leaves has at most that many top-level groups in practice.
const MAX_MERGE_REFERENCE: u64 = 400;
/// A `u64` byte offset is at most 20 digits, so 32 bytes is generous.
const MAX_MERGE_BASE_CURSOR_BYTES: usize = 32;

pub(crate) struct State {
    pub(crate) file: String,
    pub(crate) token: String,
    /// Category configs, keyed by git commit, used to validate the category ids
    /// in `recentMistakes`. Shared across workers so each commit is fetched at
    /// most once.
    pub(crate) configs: Arc<Mutex<ConfigCache>>,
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
    partial_searches: u64,
    custom_category_names: u64,
    center_uses: u64,
    shuffle_uses: u64,
    duckduckgo_lookups: u64,
    wikipedia_lookups: u64,
    color_changes: u64,
    /// Only categories whose custom names changed since the last ping, mapping
    /// `categoryId` to a string, an array of strings, or an empty array.
    category_names: Map<String, Value>,
    recent_searches: Vec<String>,
    recent_mistakes: Vec<MistakePair>,
    merges: Value,
    /// Present only when `merges` is compressed against a previous ping.
    #[serde(skip_serializing_if = "Option::is_none")]
    merge_base_cursor: Option<String>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

/// A rejected merge since the last ping, newest first.
#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MistakePair {
    dragged_category: String,
    target_category: String,
    dragged_words: Vec<String>,
    target_words: Vec<String>,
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
    /// Stored pings, oldest first. Each carries its own `cursor` (the start byte
    /// offset of its line), so the dashboard can resolve a `mergeBaseCursor` to
    /// the exact base ping rather than guessing "the latest ping by player id".
    pings: Vec<Value>,
    /// Opaque resume position: pass it back as `cursor` to continue. Always
    /// present (it is the byte offset after the last returned record), so a
    /// polling client never loses its place.
    next_cursor: String,
    /// `true` iff calling again immediately with `next_cursor` would return at
    /// least one more record. Loop on this, not on `next_cursor`.
    has_more: bool,
}

fn validate_stats(stats: &TwentyByTwentyStats, path: &str) -> Result<(), String> {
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

    let counters = [
        ("mistakes", stats.mistakes),
        ("dragsWithoutMerge", stats.drags_without_merge),
        ("searches", stats.searches),
        ("partialSearches", stats.partial_searches),
        ("customCategoryNames", stats.custom_category_names),
        ("centerUses", stats.center_uses),
        ("shuffleUses", stats.shuffle_uses),
        ("duckduckgoLookups", stats.duckduckgo_lookups),
        ("wikipediaLookups", stats.wikipedia_lookups),
        ("colorChanges", stats.color_changes),
    ];
    for (name, value) in counters {
        if value > MAX_COUNTER {
            return Err(format!("{} must be 1000000 or less", name));
        }
    }

    if stats.recent_searches.len() > MAX_RECENT_SEARCHES {
        return Err("recentSearches must have at most 3 entries".into());
    }
    for search in &stats.recent_searches {
        if search.len() > MAX_RECENT_SEARCH_BYTES {
            return Err("recentSearches entries must be 200 bytes or less".into());
        }
    }

    validate_category_names(&stats.category_names)?;
    validate_recent_mistakes(&stats.recent_mistakes)?;

    if let Some(cursor) = &stats.merge_base_cursor {
        if cursor.is_empty() {
            return Err("mergeBaseCursor must not be empty".into());
        }
        if cursor.len() > MAX_MERGE_BASE_CURSOR_BYTES {
            return Err("mergeBaseCursor must be 32 bytes or less".into());
        }
    }

    let merges = stats.merges.as_array().ok_or("merges must be an array")?;
    let mut leaves = 0usize;
    let mut references = Vec::new();
    for group in merges {
        validate_merges(group, 1, &mut leaves, &mut references)?;
    }

    // A compressed ping names the exact base ping it was built against. Resolve
    // the references against that ping's top-level groups, not the latest ping.
    if !references.is_empty() {
        let cursor = stats
            .merge_base_cursor
            .as_deref()
            .ok_or("mergeBaseCursor is required when merges contain references")?;
        let base = load_merge_base(path, cursor)?;
        for reference in references {
            if reference as usize >= base.len() {
                return Err("Merge reference is out of range for the base ping".into());
            }
        }
    }

    Ok(())
}

/// Validate the `categoryNames` map: each value is a string or an array of
/// strings, and keys/names are bounded.
fn validate_category_names(names: &Map<String, Value>) -> Result<(), String> {
    if names.len() > MAX_CATEGORY_NAMES {
        return Err("categoryNames must have at most 400 entries".into());
    }
    for (key, value) in names {
        if key.len() > MAX_CATEGORY_NAME_BYTES {
            return Err("categoryNames keys must be 200 bytes or less".into());
        }
        match value {
            Value::String(name) => {
                if name.len() > MAX_CATEGORY_NAME_BYTES {
                    return Err("categoryNames values must be 200 bytes or less".into());
                }
            }
            Value::Array(items) => {
                for item in items {
                    match item {
                        Value::String(name) if name.len() <= MAX_CATEGORY_NAME_BYTES => {}
                        _ => {
                            return Err(
                                "categoryNames values must be strings or arrays of strings".into(),
                            );
                        }
                    }
                }
            }
            _ => return Err("categoryNames values must be strings or arrays of strings".into()),
        }
    }
    Ok(())
}

/// Validate the `recentMistakes` list: bounded count, bounded strings, bounded
/// word lists.
fn validate_recent_mistakes(mistakes: &[MistakePair]) -> Result<(), String> {
    if mistakes.len() > MAX_RECENT_MISTAKES {
        return Err("recentMistakes must have at most 10 entries".into());
    }
    for mistake in mistakes {
        for category in [&mistake.dragged_category, &mistake.target_category] {
            if category.len() > MAX_CATEGORY_NAME_BYTES {
                return Err("recentMistakes category names must be 200 bytes or less".into());
            }
        }
        for words in [&mistake.dragged_words, &mistake.target_words] {
            if words.len() > MAX_MERGE_LEAVES {
                return Err("recentMistakes word lists must have at most 400 entries".into());
            }
            for word in words {
                if word.len() > MAX_MERGE_WORD_BYTES {
                    return Err("recentMistakes words must be 200 bytes or less".into());
                }
            }
        }
    }
    Ok(())
}

/// Recursively validate a merge group: strings, numbers (references), and
/// arrays, with bounded depth, bounded total word count, and bounded word
/// length. A reference does not count as a leaf; it stands for a whole group of
/// the base ping, whose leaves were validated when that ping was stored.
/// References are collected so they can be range-checked against the base ping.
fn validate_merges(
    value: &Value,
    depth: usize,
    leaves: &mut usize,
    references: &mut Vec<u64>,
) -> Result<(), String> {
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
        Value::Number(number) => match number.as_u64() {
            Some(reference) if reference < MAX_MERGE_REFERENCE => {
                references.push(reference);
                Ok(())
            }
            _ => Err("Merge references must be small non-negative integers".into()),
        },
        Value::Array(items) => {
            for item in items {
                validate_merges(item, depth + 1, leaves, references)?;
            }
            Ok(())
        }
        _ => Err("Merges must be strings, numbers, or nested arrays".into()),
    }
}

/// Load the `merges` array of the ping that starts at byte `cursor`.
///
/// The cursor is the start byte offset of the stored line, so we can seek
/// straight to it and read one line.
fn load_merge_base(path: &str, cursor: &str) -> Result<Vec<Value>, String> {
    let cursor: u64 = cursor
        .parse()
        .map_err(|_| "mergeBaseCursor must be a byte offset".to_string())?;

    let file = File::open(path).map_err(|e| format!("Cannot read merge base: {}", e))?;
    let mut reader = BufReader::new(file);
    reader
        .seek(SeekFrom::Start(cursor))
        .map_err(|e| format!("Cannot read merge base: {}", e))?;

    let mut line = String::new();
    let bytes_read = reader
        .read_line(&mut line)
        .map_err(|e| format!("Cannot read merge base: {}", e))?;
    if bytes_read == 0 {
        return Err("mergeBaseCursor does not point at a stored ping".into());
    }

    let value: Value = serde_json::from_str(line.trim())
        .map_err(|_| "mergeBaseCursor does not point at a stored ping".to_string())?;
    let merges = value
        .get("merges")
        .and_then(Value::as_array)
        .ok_or("The base ping has no merges")?;
    Ok(merges.clone())
}

/// Verify that every `recentMistakes` category is a valid category id in the
/// config the ping's `gitCommit` names.
///
/// The config is fetched (and cached) from the client repository. When it cannot
/// be fetched — an invalid/dirty commit or a failed request — the ids cannot be
/// checked, so the ping is accepted rather than rejected.
async fn validate_mistake_categories(
    stats: &TwentyByTwentyStats,
    configs: &Mutex<ConfigCache>,
) -> Result<(), String> {
    if stats.recent_mistakes.is_empty() {
        return Ok(());
    }

    let config = {
        let mut cache = configs.lock().await;
        cache.get(&stats.git_commit).await
    };
    let Some(config) = config else {
        return Ok(());
    };

    for mistake in &stats.recent_mistakes {
        for category in [&mistake.dragged_category, &mistake.target_category] {
            if !config.has_category(category) {
                return Err(format!(
                    "recentMistakes category {:?} is not a valid category id",
                    category
                ));
            }
        }
    }
    Ok(())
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

    if let Err(message) = validate_stats(&stats, &state.file) {
        return HttpResponse::BadRequest().body(message);
    }

    if let Err(message) = validate_mistake_categories(&stats, &state.configs).await {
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

    // `append_json_line` stamps the record with its own start byte offset under
    // `cursor`, so the stored line and this response both carry it. The client
    // sends it back as `mergeBaseCursor` on its next, compressed ping.
    match append_json_line(&state.file, &mut record) {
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
    use crate::category_config::{CategoryConfig, CategoryDef};
    use crate::test_support::{body_json, temp_path};
    use actix_web::http::StatusCode;
    use actix_web::{App, test};
    use std::collections::HashMap;

    const TEST_COMMIT: &str = "9edc2cbc94f5c3ff10f0cc8c8c1b6fd8197b33dd";

    /// A minimal config whose category ids match `sample_ping`'s mistakes.
    fn test_config() -> CategoryConfig {
        let categories = vec![
            CategoryDef {
                id: "animals".to_string(),
                items: ["cat", "dog"].into_iter().map(str::to_string).collect(),
            },
            CategoryDef {
                id: "food".to_string(),
                items: ["apple"].into_iter().map(str::to_string).collect(),
            },
        ];
        let mut word_to_category = HashMap::new();
        for (index, category) in categories.iter().enumerate() {
            for item in &category.items {
                word_to_category.insert(item.clone(), index);
            }
        }
        CategoryConfig {
            categories,
            word_to_category,
        }
    }

    fn sample_ping() -> Value {
        serde_json::json!({
            "playerId": "9f2c1a7b4d8e0f3a6b9c2d5e8f1a4b7c",
            "gitCommit": TEST_COMMIT,
            "mistakes": 3,
            "dragsWithoutMerge": 12,
            "searches": 5,
            "partialSearches": 2,
            "customCategoryNames": 1,
            "centerUses": 0,
            "shuffleUses": 4,
            "duckduckgoLookups": 1,
            "wikipediaLookups": 0,
            "colorChanges": 2,
            "categoryNames": { "animals": "Pets", "food": ["Fruit", "Veg"] },
            "recentSearches": ["savant", "permit", "visa"],
            "recentMistakes": [
                {
                    "draggedCategory": "animals",
                    "targetCategory": "food",
                    "draggedWords": ["Cat", "Dog"],
                    "targetWords": ["Apple"]
                }
            ],
            "merges": [
                ["Permit", "Visa", ["Passport", "Diploma"]],
                ["Trees", "Bushes"]
            ]
        })
    }

    macro_rules! test_app {
        ($path:expr, $token:expr) => {{
            let mut configs = ConfigCache::new();
            configs.insert(TEST_COMMIT, test_config());
            test::init_service(
                App::new()
                    .app_data(web::Data::new(State {
                        file: $path.to_string(),
                        token: $token.to_string(),
                        configs: Arc::new(Mutex::new(configs)),
                    }))
                    .service(
                        web::resource("/20x20-stats")
                            .route(web::post().to(submit_stats))
                            .route(web::get().to(list_stats)),
                    ),
            )
            .await
        }};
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
        ping["merges"] = serde_json::json!([["Permit", true]]);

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

    #[actix_web::test]
    async fn submit_returns_cursor_at_line_start() {
        let path = temp_path("20x20-cursor");
        std::fs::remove_file(&path).ok();
        let app = test_app!(&path, "secret");

        let first = body_json(
            test::call_service(
                &app,
                post_ping(Some("http://localhost:5173"), &sample_ping()),
            )
            .await,
        )
        .await;
        // The first line starts at byte 0.
        assert_eq!(first["cursor"], "0");

        // The stored line carries the same cursor.
        let contents = std::fs::read_to_string(&path).expect("stats file");
        let stored: Value = serde_json::from_str(contents.trim()).expect("valid json line");
        assert_eq!(stored["cursor"], "0");

        let first_len = std::fs::metadata(&path).expect("stats file").len();
        let second = body_json(
            test::call_service(
                &app,
                post_ping(Some("http://localhost:5173"), &sample_ping()),
            )
            .await,
        )
        .await;
        // The second line starts right after the first.
        assert_eq!(
            second["cursor"].as_str().unwrap().parse::<u64>().unwrap(),
            first_len
        );

        std::fs::remove_file(&path).ok();
    }

    #[actix_web::test]
    async fn second_submit_returns_larger_cursor() {
        let path = temp_path("20x20-cursor-grows");
        let app = test_app!(&path, "secret");

        let first = body_json(
            test::call_service(
                &app,
                post_ping(Some("http://localhost:5173"), &sample_ping()),
            )
            .await,
        )
        .await;
        let second = body_json(
            test::call_service(
                &app,
                post_ping(Some("http://localhost:5173"), &sample_ping()),
            )
            .await,
        )
        .await;

        let first_cursor: u64 = first["cursor"].as_str().unwrap().parse().unwrap();
        let second_cursor: u64 = second["cursor"].as_str().unwrap().parse().unwrap();
        assert!(second_cursor > first_cursor);

        std::fs::remove_file(&path).ok();
    }

    #[actix_web::test]
    async fn accepts_compressed_merges_with_references() {
        let path = temp_path("20x20-compressed");
        let app = test_app!(&path, "secret");

        let base = body_json(
            test::call_service(
                &app,
                post_ping(Some("http://localhost:5173"), &sample_ping()),
            )
            .await,
        )
        .await;
        let cursor = base["cursor"].as_str().expect("cursor string").to_string();

        let mut ping = sample_ping();
        ping["merges"] = serde_json::json!([[0, "Beta"], ["Beta", [0]]]);
        ping["mergeBaseCursor"] = Value::String(cursor);

        let response =
            test::call_service(&app, post_ping(Some("http://localhost:5173"), &ping)).await;
        assert!(response.status().is_success());

        let contents = std::fs::read_to_string(&path).expect("stats file");
        let stored: Value = serde_json::from_str(contents.lines().nth(1).unwrap()).unwrap();
        assert_eq!(stored["merges"][0][0], 0);
        assert!(stored["mergeBaseCursor"].is_string());

        std::fs::remove_file(&path).ok();
    }

    #[actix_web::test]
    async fn rejects_reference_without_base_cursor() {
        let path = temp_path("20x20-reference-no-base");
        let app = test_app!(&path, "secret");

        let mut ping = sample_ping();
        ping["merges"] = serde_json::json!([[0, "Beta"]]);

        let response =
            test::call_service(&app, post_ping(Some("http://localhost:5173"), &ping)).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!std::path::Path::new(&path).exists());
    }

    #[actix_web::test]
    async fn rejects_negative_reference() {
        let path = temp_path("20x20-negative-reference");
        let app = test_app!(&path, "secret");

        let mut ping = sample_ping();
        ping["merges"] = serde_json::json!([[-1]]);

        let response =
            test::call_service(&app, post_ping(Some("http://localhost:5173"), &ping)).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!std::path::Path::new(&path).exists());
    }

    #[actix_web::test]
    async fn rejects_float_reference() {
        let path = temp_path("20x20-float-reference");
        let app = test_app!(&path, "secret");

        let mut ping = sample_ping();
        ping["merges"] = serde_json::json!([[1.5]]);

        let response =
            test::call_service(&app, post_ping(Some("http://localhost:5173"), &ping)).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!std::path::Path::new(&path).exists());
    }

    #[actix_web::test]
    async fn rejects_out_of_range_reference() {
        let path = temp_path("20x20-out-of-range-reference");
        let app = test_app!(&path, "secret");

        let base = body_json(
            test::call_service(
                &app,
                post_ping(Some("http://localhost:5173"), &sample_ping()),
            )
            .await,
        )
        .await;
        let cursor = base["cursor"].as_str().expect("cursor string").to_string();

        // The base ping has two top-level groups, so reference 2 is out of range.
        let mut ping = sample_ping();
        ping["merges"] = serde_json::json!([[2]]);
        ping["mergeBaseCursor"] = Value::String(cursor);

        let response =
            test::call_service(&app, post_ping(Some("http://localhost:5173"), &ping)).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        std::fs::remove_file(&path).ok();
    }

    #[actix_web::test]
    async fn rejects_missing_required_fields() {
        let path = temp_path("20x20-missing-fields");
        let app = test_app!(&path, "secret");

        for field in ["partialSearches", "categoryNames", "recentMistakes"] {
            let mut ping = sample_ping();
            ping.as_object_mut().unwrap().remove(field);

            let response =
                test::call_service(&app, post_ping(Some("http://localhost:5173"), &ping)).await;
            assert_eq!(
                response.status(),
                StatusCode::BAD_REQUEST,
                "missing {} should be rejected",
                field
            );
        }

        assert!(!std::path::Path::new(&path).exists());
    }

    #[actix_web::test]
    async fn rejects_bad_category_names_value() {
        let path = temp_path("20x20-bad-category-names");
        let app = test_app!(&path, "secret");

        let mut ping = sample_ping();
        ping["categoryNames"] = serde_json::json!({ "animals": 7 });

        let response =
            test::call_service(&app, post_ping(Some("http://localhost:5173"), &ping)).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!std::path::Path::new(&path).exists());
    }

    #[actix_web::test]
    async fn rejects_too_many_recent_mistakes() {
        let path = temp_path("20x20-too-many-mistakes");
        let app = test_app!(&path, "secret");

        let mistakes: Vec<Value> = (0..11)
            .map(|_| {
                serde_json::json!({
                    "draggedCategory": "Animals",
                    "targetCategory": "Food",
                    "draggedWords": ["Cat"],
                    "targetWords": ["Apple"]
                })
            })
            .collect();

        let mut ping = sample_ping();
        ping["recentMistakes"] = Value::Array(mistakes);

        let response =
            test::call_service(&app, post_ping(Some("http://localhost:5173"), &ping)).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!std::path::Path::new(&path).exists());
    }

    #[actix_web::test]
    async fn rejects_unknown_mistake_category_id() {
        let path = temp_path("20x20-unknown-mistake-category");
        let app = test_app!(&path, "secret");

        // The display name is not a valid id; only the id is accepted.
        let mut ping = sample_ping();
        ping["recentMistakes"][0]["draggedCategory"] = Value::String("Animals".to_string());

        let response =
            test::call_service(&app, post_ping(Some("http://localhost:5173"), &ping)).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!std::path::Path::new(&path).exists());
    }

    #[actix_web::test]
    async fn accepts_mistakes_when_commit_is_not_a_hash() {
        let path = temp_path("20x20-dirty-commit-mistakes");
        let app = test_app!(&path, "secret");

        // A dirty/unknown commit has no fetchable config, so the ids cannot be
        // checked and the ping is accepted.
        let mut ping = sample_ping();
        ping["gitCommit"] = Value::String("unknown".to_string());

        let response =
            test::call_service(&app, post_ping(Some("http://localhost:5173"), &ping)).await;
        assert!(response.status().is_success());

        std::fs::remove_file(&path).ok();
    }

    #[actix_web::test]
    async fn list_returns_cursor_inside_pings() {
        let path = temp_path("20x20-list-cursors");
        let app = test_app!(&path, "secret");

        let mut expected = Vec::new();
        for index in 0..3 {
            let mut ping = sample_ping();
            ping["playerId"] = Value::String(format!("player{}", index));
            let response =
                test::call_service(&app, post_ping(Some("http://localhost:5173"), &ping)).await;
            let body = body_json(response).await;
            expected.push(body["cursor"].as_str().unwrap().to_string());
        }

        let response = test::call_service(&app, get_stats(Some("secret"), "")).await;
        let body = body_json(response).await;
        let pings = body["pings"].as_array().expect("pings array");
        assert_eq!(pings.len(), 3);
        for (index, ping) in pings.iter().enumerate() {
            assert_eq!(ping["cursor"].as_str().unwrap(), expected[index]);
        }

        std::fs::remove_file(&path).ok();
    }
}
