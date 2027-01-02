//! Public, read-only aggregate of how many merge attempts players needed to
//! complete each `20 by 20` category.
//!
//! The backend infers completion events from the `merges` snapshots stored by
//! `POST /20x20-stats`; it does not need a new ping field. Category definitions
//! are fetched from the client repository at the commit named by each ping's
//! `gitCommit`, so the word → category mapping always matches the client that
//! sent the ping.
//!
//! The analysis is incremental: a cache remembers the byte offset of the last
//! complete line it processed, so a request only reads newly appended pings.
//!
//! The reported median is selection-bias compensated: a player who completed
//! some category but not the one being measured counts as half a sample, and
//! only when they actually tried it (merged at least two of its words).

use actix_web::{HttpResponse, Responder, web};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use unicode_normalization::UnicodeNormalization;

const CONFIG_REPO: &str = "mousetail/connections-extreme";
const CONFIG_PATH: &str = "src/data/categories.yaml";
const CONFIG_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a failed config fetch is remembered before it may be retried.
const NEGATIVE_CACHE_TTL: Duration = Duration::from_secs(60);
/// Bound on the cursor → decompressed-merges cache. A miss falls back to
/// seeking to the cursor and reading that one line.
const MAX_DECOMPRESSED_CACHE: usize = 512;
const MAX_RESOLVE_DEPTH: usize = 100;

/// Cumulative counters used to detect a new game when any of them decreases.
const COUNTER_KEYS: [&str; 10] = [
    "mistakes",
    "dragsWithoutMerge",
    "searches",
    "partialSearches",
    "customCategoryNames",
    "centerUses",
    "shuffleUses",
    "duckduckgoLookups",
    "wikipediaLookups",
    "colorChanges",
];

/// Shared state for the category-medians endpoint.
pub(crate) struct MediansState {
    pub(crate) file: String,
    client: reqwest::Client,
    cache: Mutex<MediansCache>,
}

impl MediansState {
    pub(crate) fn new(file: String) -> Self {
        Self {
            file,
            client: reqwest::Client::new(),
            cache: Mutex::new(MediansCache::default()),
        }
    }
}

#[derive(Default)]
struct MediansCache {
    /// Byte offset just after the last complete, newline-terminated line
    /// processed. Only advanced past complete lines.
    processed_offset: u64,
    /// Per-player state needed for completion inference.
    players: HashMap<String, PlayerState>,
    /// Per category: player id → merge count of that player's most recent
    /// completion event (across games).
    latest: HashMap<String, HashMap<String, u64>>,
    /// Players with at least one completion event (`E`).
    eligible: HashSet<String>,
    /// Per category: players who merged at least two of its words (any game).
    /// A non-completer only counts toward a category's sample when it appears
    /// here, so players who never saw a category are not counted against it.
    engaged: HashMap<String, HashSet<String>>,
    /// Bounded cursor → decompressed top-level groups cache.
    decompressed: HashMap<u64, Vec<Value>>,
    decompressed_order: VecDeque<u64>,
    /// Parsed category configs, keyed by commit (immutable, cached forever).
    configs: HashMap<String, Arc<CategoryConfig>>,
    /// Failed config fetches, keyed by commit, with the time of the failure.
    failed_configs: HashMap<String, Instant>,
    /// Category ids seen in any fetched config.
    known_categories: HashSet<String>,
    cached_response: Option<MediansResponse>,
    dirty: bool,
}

impl MediansCache {
    fn reset(&mut self) {
        self.processed_offset = 0;
        self.players.clear();
        self.latest.clear();
        self.eligible.clear();
        self.engaged.clear();
        self.decompressed.clear();
        self.decompressed_order.clear();
        self.cached_response = None;
        self.dirty = true;
    }

    fn insert_decompressed(&mut self, cursor: u64, merges: Vec<Value>) {
        if self.decompressed.insert(cursor, merges).is_none() {
            self.decompressed_order.push_back(cursor);
            while self.decompressed_order.len() > MAX_DECOMPRESSED_CACHE {
                if let Some(oldest) = self.decompressed_order.pop_front() {
                    self.decompressed.remove(&oldest);
                }
            }
        }
    }
}

#[derive(Default)]
struct PlayerState {
    /// Top-level groups of the previous ping, as normalized word sets.
    prev_groups: Vec<HashSet<String>>,
    /// Categories completed in the current game.
    completed: HashSet<String>,
    /// Last seen cumulative counters (missing counters stay `None`).
    counters: [Option<u64>; 10],
}

struct CategoryConfig {
    categories: Vec<CategoryDef>,
    /// Normalized word → index into `categories`.
    word_to_category: HashMap<String, usize>,
}

struct CategoryDef {
    id: String,
    items: HashSet<String>,
}

#[derive(Deserialize)]
struct CategoriesFile {
    categories: Vec<CategoryEntry>,
}

#[derive(Deserialize)]
struct CategoryEntry {
    id: String,
    #[serde(default)]
    enabled: bool,
    #[serde(default)]
    items: Vec<String>,
}

#[derive(Serialize, Clone)]
struct MediansResponse {
    categories: BTreeMap<String, CategoryMedian>,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct CategoryMedian {
    median_merges: u64,
    completed_players: usize,
    sample_size: usize,
}

/// Normalize item text the same way the client does: Unicode NFKC, trim,
/// collapse runs of whitespace to one space, lowercase.
fn normalize_word(text: &str) -> String {
    let normalized: String = text.nfkc().collect();
    let mut collapsed = String::with_capacity(normalized.len());
    let mut pending_space = false;
    for ch in normalized.trim().chars() {
        if ch.is_whitespace() {
            pending_space = true;
        } else {
            if pending_space && !collapsed.is_empty() {
                collapsed.push(' ');
            }
            pending_space = false;
            collapsed.push(ch);
        }
    }
    collapsed.to_lowercase()
}

/// A config can only be fetched for a full 40-character lowercase hex commit.
/// Local/dirty builds send `"unknown"` or `<hash>-dirty`; those are skipped.
fn is_valid_commit(commit: &str) -> bool {
    commit.len() == 40
        && commit
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn build_config(file: CategoriesFile) -> CategoryConfig {
    let mut categories = Vec::new();
    let mut word_to_category = HashMap::new();
    for entry in file.categories {
        if !entry.enabled {
            continue;
        }
        let items: HashSet<String> = entry
            .items
            .iter()
            .map(|item| normalize_word(item))
            .filter(|item| !item.is_empty())
            .collect();
        if items.is_empty() {
            continue;
        }
        let index = categories.len();
        for item in &items {
            word_to_category.insert(item.clone(), index);
        }
        categories.push(CategoryDef {
            id: entry.id,
            items,
        });
    }
    CategoryConfig {
        categories,
        word_to_category,
    }
}

async fn get_config(
    cache: &mut MediansCache,
    client: &reqwest::Client,
    commit: &str,
) -> Option<Arc<CategoryConfig>> {
    if let Some(config) = cache.configs.get(commit) {
        return Some(config.clone());
    }
    if !is_valid_commit(commit) {
        return None;
    }
    if let Some(failed_at) = cache.failed_configs.get(commit)
        && failed_at.elapsed() < NEGATIVE_CACHE_TTL
    {
        return None;
    }

    let url = format!(
        "https://raw.githubusercontent.com/{}/{}/{}",
        CONFIG_REPO, commit, CONFIG_PATH
    );
    let fetched = match client.get(&url).timeout(CONFIG_TIMEOUT).send().await {
        Ok(response) if response.status().is_success() => match response.bytes().await {
            Ok(bytes) => {
                let text = String::from_utf8_lossy(&bytes);
                serde_yaml::from_str::<CategoriesFile>(&text)
                    .ok()
                    .map(build_config)
            }
            Err(_) => None,
        },
        _ => None,
    };

    match fetched {
        Some(config) => {
            let config = Arc::new(config);
            cache.configs.insert(commit.to_string(), config.clone());
            cache.failed_configs.remove(commit);
            for category in &config.categories {
                cache.known_categories.insert(category.id.clone());
            }
            Some(config)
        }
        None => {
            cache
                .failed_configs
                .insert(commit.to_string(), Instant::now());
            None
        }
    }
}

/// Resolve the decompressed top-level groups of the ping that starts at byte
/// `cursor`, seeking to it if it is not in the bounded cache.
fn resolve_merges(
    cache: &mut MediansCache,
    path: &str,
    cursor: u64,
    depth: usize,
) -> Result<Vec<Value>, String> {
    if let Some(merges) = cache.decompressed.get(&cursor) {
        return Ok(merges.clone());
    }
    if depth > MAX_RESOLVE_DEPTH {
        return Err("merge base chain is too deep".into());
    }

    let file = File::open(path).map_err(|e| format!("cannot open stats file: {}", e))?;
    let mut reader = BufReader::new(file);
    reader
        .seek(SeekFrom::Start(cursor))
        .map_err(|e| format!("cannot seek to merge base: {}", e))?;
    let mut line = String::new();
    let read = reader
        .read_line(&mut line)
        .map_err(|e| format!("cannot read merge base: {}", e))?;
    if read == 0 {
        return Err("merge base cursor does not point at a stored ping".into());
    }

    let value: Value = serde_json::from_str(line.trim())
        .map_err(|_| "merge base is not valid JSON".to_string())?;
    let merges = value
        .get("merges")
        .and_then(Value::as_array)
        .ok_or("merge base has no merges")?;
    let base_merges = match value.get("mergeBaseCursor").and_then(Value::as_str) {
        Some(base) => {
            let base_offset = base
                .parse::<u64>()
                .map_err(|_| "merge base cursor is not a byte offset".to_string())?;
            resolve_merges(cache, path, base_offset, depth + 1)?
        }
        None => Vec::new(),
    };
    let decompressed = decompress_groups(merges, &base_merges)?;
    cache.insert_decompressed(cursor, decompressed.clone());
    Ok(decompressed)
}

fn decompress_groups(raw: &[Value], base: &[Value]) -> Result<Vec<Value>, String> {
    raw.iter()
        .map(|group| decompress_group(group, base))
        .collect()
}

/// Expand a group, splatting numbers that reference top-level groups of the
/// base ping. A number used as an element inserts the referenced group's
/// elements in place; a number used as a whole group becomes that group.
fn decompress_group(value: &Value, base: &[Value]) -> Result<Value, String> {
    match value {
        Value::Number(number) => {
            let index = number
                .as_u64()
                .ok_or("merge reference must be a non-negative integer")?;
            let group = base
                .get(index as usize)
                .ok_or("merge reference is out of range")?;
            Ok(group.clone())
        }
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Value::Number(number) => {
                        let index = number
                            .as_u64()
                            .ok_or("merge reference must be a non-negative integer")?;
                        let group = base
                            .get(index as usize)
                            .ok_or("merge reference is out of range")?;
                        match group {
                            Value::Array(elements) => out.extend(elements.iter().cloned()),
                            other => out.push(other.clone()),
                        }
                    }
                    Value::Array(_) => out.push(decompress_group(item, base)?),
                    Value::String(_) => out.push(item.clone()),
                    _ => return Err("merge value must be a string, number, or array".into()),
                }
            }
            Ok(Value::Array(out))
        }
        Value::String(_) => Ok(value.clone()),
        _ => Err("merge value must be a string, number, or array".into()),
    }
}

fn collect_leaves(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(text) => out.push(normalize_word(text)),
        Value::Array(items) => {
            for item in items {
                collect_leaves(item, out);
            }
        }
        _ => {}
    }
}

/// Classify each top-level group against the category config. Returns the
/// categories that are complete (one group holds every item) and the
/// categories the player has engaged with (one group holds at least two of
/// their items, i.e. the player actually tried the category).
fn categorize(
    config: &CategoryConfig,
    groups: &[HashSet<String>],
) -> (HashSet<String>, HashSet<String>) {
    let mut completed = HashSet::new();
    let mut engaged = HashSet::new();
    for group in groups {
        let mut counts = vec![0usize; config.categories.len()];
        for word in group {
            if let Some(&index) = config.word_to_category.get(word) {
                counts[index] += 1;
            }
        }
        for (index, category) in config.categories.iter().enumerate() {
            if counts[index] == category.items.len() {
                completed.insert(category.id.clone());
            }
            if counts[index] >= 2 {
                engaged.insert(category.id.clone());
            }
        }
    }
    (completed, engaged)
}

fn extract_counters(value: &Value) -> [Option<u64>; 10] {
    let mut counters = [None; 10];
    for (index, key) in COUNTER_KEYS.iter().enumerate() {
        counters[index] = value.get(*key).and_then(Value::as_u64);
    }
    counters
}

fn is_new_game(
    previous: &PlayerState,
    groups: &[HashSet<String>],
    completed: &HashSet<String>,
    counters: &[Option<u64>; 10],
) -> bool {
    // A previously completed category is now incomplete.
    if !previous.completed.is_subset(completed) {
        return true;
    }
    // Any cumulative counter decreased.
    for (previous, current) in previous.counters.iter().zip(counters) {
        if let (Some(previous), Some(current)) = (previous, current)
            && current < previous
        {
            return true;
        }
    }
    // Groups only ever grow within one game, so a previous group that is not a
    // subset of any current group means the board was reset.
    for previous_group in &previous.prev_groups {
        if !groups.iter().any(|group| previous_group.is_subset(group)) {
            return true;
        }
    }
    false
}

fn apply_ping(
    cache: &mut MediansCache,
    player_id: &str,
    groups: Vec<HashSet<String>>,
    completed: HashSet<String>,
    engaged: HashSet<String>,
    counters: [Option<u64>; 10],
    total_merges: u64,
) {
    let (new_game, mut completed_set) = match cache.players.get(player_id) {
        Some(previous) => (
            is_new_game(previous, &groups, &completed, &counters),
            previous.completed.clone(),
        ),
        None => (true, HashSet::new()),
    };
    if new_game {
        completed_set.clear();
    }

    let mut changed = false;
    for category in &completed {
        if !completed_set.contains(category) {
            cache
                .latest
                .entry(category.clone())
                .or_default()
                .insert(player_id.to_string(), total_merges);
            cache.eligible.insert(player_id.to_string());
            completed_set.insert(category.clone());
            changed = true;
        }
    }

    // Engagement is cumulative across games: once a player has tried a
    // category they keep counting toward its sample.
    for category in &engaged {
        if cache
            .engaged
            .entry(category.clone())
            .or_default()
            .insert(player_id.to_string())
        {
            changed = true;
        }
    }

    let state = cache.players.entry(player_id.to_string()).or_default();
    state.prev_groups = groups;
    state.completed = completed_set;
    state.counters = counters;

    if changed {
        cache.dirty = true;
    }
}

async fn process_line(
    cache: &mut MediansCache,
    client: &reqwest::Client,
    path: &str,
    line_start: u64,
    value: &Value,
) {
    let merges = match value.get("merges").and_then(Value::as_array) {
        Some(merges) => merges,
        None => return,
    };

    // Decompress even when the ping is later skipped, so a future ping can use
    // it as a `mergeBaseCursor` base.
    let base_merges = match value.get("mergeBaseCursor").and_then(Value::as_str) {
        Some(base) => match base.parse::<u64>() {
            Ok(offset) => match resolve_merges(cache, path, offset, 0) {
                Ok(merges) => merges,
                Err(_) => return,
            },
            Err(_) => return,
        },
        None => Vec::new(),
    };
    let decompressed = match decompress_groups(merges, &base_merges) {
        Ok(decompressed) => decompressed,
        Err(_) => return,
    };
    cache.insert_decompressed(line_start, decompressed.clone());

    let player_id = match value.get("playerId").and_then(Value::as_str) {
        Some(player_id) if !player_id.is_empty() => player_id,
        _ => return,
    };
    let commit = match value.get("gitCommit").and_then(Value::as_str) {
        Some(commit) => commit,
        None => return,
    };
    let config = match get_config(cache, client, commit).await {
        Some(config) => config,
        None => return,
    };

    let counters = extract_counters(value);
    let mistakes = match counters[0] {
        Some(mistakes) => mistakes,
        None => return,
    };

    let mut groups = Vec::with_capacity(decompressed.len());
    let mut successful_merges: u64 = 0;
    for group in &decompressed {
        let mut leaves = Vec::new();
        collect_leaves(group, &mut leaves);
        let leaf_count = leaves.len() as u64;
        if leaf_count > 0 {
            successful_merges = successful_merges.saturating_add(leaf_count - 1);
        }
        groups.push(leaves.into_iter().collect::<HashSet<_>>());
    }

    let total_merges = successful_merges.saturating_add(mistakes);
    let (completed, engaged) = categorize(&config, &groups);
    apply_ping(
        cache,
        player_id,
        groups,
        completed,
        engaged,
        counters,
        total_merges,
    );
}

async fn update_cache(
    cache: &mut MediansCache,
    client: &reqwest::Client,
    path: &str,
) -> Result<(), String> {
    let file_len = match std::fs::metadata(path) {
        Ok(metadata) => metadata.len(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
        Err(error) => return Err(format!("cannot stat stats file: {}", error)),
    };

    // Truncated or rotated: rebuild from the start.
    if file_len < cache.processed_offset {
        cache.reset();
    }
    if file_len == cache.processed_offset {
        return Ok(());
    }

    let file = File::open(path).map_err(|e| format!("cannot open stats file: {}", e))?;
    let mut reader = BufReader::new(file);
    reader
        .seek(SeekFrom::Start(cache.processed_offset))
        .map_err(|e| format!("cannot seek stats file: {}", e))?;

    let mut offset = cache.processed_offset;
    let mut line = String::new();
    loop {
        line.clear();
        let read = reader
            .read_line(&mut line)
            .map_err(|e| format!("cannot read stats file: {}", e))?;
        if read == 0 {
            break;
        }
        if !line.ends_with('\n') {
            // A partially written trailing line; leave it for the next request.
            break;
        }

        let line_start = offset;
        offset += read as u64;

        let trimmed = line.trim();
        if !trimmed.is_empty()
            && let Ok(value) = serde_json::from_str::<Value>(trimmed)
        {
            process_line(cache, client, path, line_start, &value).await;
        }

        cache.processed_offset = offset;
    }

    Ok(())
}

// Non-completers count 1/2 for the purposes of the median calculation, but only
// when they are eligible (completed some category) and actually tried the
// category (merged at least two of its words).
fn compute_response(cache: &MediansCache) -> MediansResponse {
    let mut categories = BTreeMap::new();

    for (category, completions) in &cache.latest {
        let completed_players = completions.len();
        if completed_players == 0 {
            continue;
        }

        let engaged_eligible = cache.engaged.get(category).map_or(0, |players| {
            players
                .iter()
                .filter(|player| cache.eligible.contains(*player))
                .count()
        });
        let non_completers = engaged_eligible.saturating_sub(completed_players);
        let effective_sample_size = completed_players + non_completers.div_ceil(2);

        let mut values: Vec<u64> = completions.values().copied().collect();
        values.sort_unstable();
        // Selection-bias compensation: half of non-completers rank above every
        // completer, but the median is always an actual completer's value.
        let index = std::cmp::min(effective_sample_size / 2, completed_players - 1);
        categories.insert(
            category.clone(),
            CategoryMedian {
                median_merges: values[index],
                completed_players,
                sample_size: effective_sample_size,
            },
        );
    }

    MediansResponse { categories }
}

/// `GET /20x20-stats/category-medians` — public, read-only aggregate.
pub(crate) async fn category_medians(state: web::Data<MediansState>) -> impl Responder {
    let mut cache = state.cache.lock().await;

    if let Err(error) = update_cache(&mut cache, &state.client, &state.file).await {
        return HttpResponse::InternalServerError().body(format!("Failed to read: {}", error));
    }

    if cache.dirty || cache.cached_response.is_none() {
        let response = compute_response(&cache);
        cache.cached_response = Some(response);
        cache.dirty = false;
    }

    let response = cache
        .cached_response
        .as_ref()
        .expect("response is computed above");
    match serde_json::to_string(response) {
        Ok(json) => HttpResponse::Ok()
            .content_type("application/json")
            .body(json),
        Err(error) => {
            HttpResponse::InternalServerError().body(format!("Failed to serialize: {}", error))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{body_json, temp_path};
    use actix_web::App;
    use serde_json::json;
    use std::fs::OpenOptions;
    use std::io::Write;

    const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

    fn test_config() -> CategoryConfig {
        let categories = vec![
            CategoryDef {
                id: "travel".to_string(),
                items: ["permit", "visa", "passport"]
                    .into_iter()
                    .map(str::to_string)
                    .collect(),
            },
            CategoryDef {
                id: "food".to_string(),
                items: ["apple", "banana", "cherry"]
                    .into_iter()
                    .map(str::to_string)
                    .collect(),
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

    async fn state_with_config(path: &str) -> web::Data<MediansState> {
        let state = MediansState::new(path.to_string());
        {
            let mut cache = state.cache.lock().await;
            cache
                .configs
                .insert(COMMIT.to_string(), Arc::new(test_config()));
        }
        web::Data::new(state)
    }

    fn ping(player: &str, mistakes: u64, merges: Value) -> Value {
        json!({
            "playerId": player,
            "gitCommit": COMMIT,
            "mistakes": mistakes,
            "dragsWithoutMerge": 0,
            "searches": 0,
            "partialSearches": 0,
            "customCategoryNames": 0,
            "centerUses": 0,
            "shuffleUses": 0,
            "duckduckgoLookups": 0,
            "wikipediaLookups": 0,
            "colorChanges": 0,
            "merges": merges,
        })
    }

    struct Writer {
        file: File,
        offset: u64,
    }

    impl Writer {
        fn new(path: &str) -> Self {
            std::fs::remove_file(path).ok();
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .expect("open stats file");
            Self { file, offset: 0 }
        }

        fn write(&mut self, ping: &Value) -> u64 {
            let start = self.offset;
            let line = serde_json::to_string(ping).expect("serialize ping");
            writeln!(self.file, "{}", line).expect("write ping");
            self.offset += line.len() as u64 + 1;
            start
        }

        fn write_raw(&mut self, line: &str) {
            writeln!(self.file, "{}", line).expect("write raw line");
            self.offset += line.len() as u64 + 1;
        }
    }

    macro_rules! test_app {
        ($data:expr) => {
            actix_web::test::init_service(
                App::new().app_data($data).service(
                    web::resource("/20x20-stats/category-medians")
                        .route(web::get().to(category_medians)),
                ),
            )
            .await
        };
    }

    fn get_request() -> actix_http::Request {
        actix_web::test::TestRequest::get()
            .uri("/20x20-stats/category-medians")
            .to_request()
    }

    #[actix_web::test]
    async fn empty_file_returns_empty_categories() {
        let path = temp_path("medians-empty");
        std::fs::remove_file(&path).ok();
        let data = state_with_config(&path).await;
        let app = test_app!(data);

        let body = body_json(actix_web::test::call_service(&app, get_request()).await).await;
        assert_eq!(body["categories"], json!({}));
    }

    #[actix_web::test]
    async fn completion_detection_with_nested_merges() {
        let path = temp_path("medians-nested");
        let data = state_with_config(&path).await;
        let app = test_app!(data);

        let mut writer = Writer::new(&path);
        writer.write(&ping("p1", 0, json!([["Permit", ["Visa", "Passport"]]])));

        let body = body_json(actix_web::test::call_service(&app, get_request()).await).await;
        assert_eq!(body["categories"]["travel"]["medianMerges"], 2);
        assert_eq!(body["categories"]["travel"]["completedPlayers"], 1);
        assert_eq!(body["categories"]["travel"]["sampleSize"], 1);
        assert!(body["categories"].get("food").is_none());

        std::fs::remove_file(&path).ok();
    }

    #[actix_web::test]
    async fn merge_count_includes_mistakes() {
        let path = temp_path("medians-mistakes");
        let data = state_with_config(&path).await;
        let app = test_app!(data);

        let mut writer = Writer::new(&path);
        writer.write(&ping("p1", 1, json!([["Permit", "Visa"]])));
        writer.write(&ping("p1", 1, json!([["Permit", "Visa", "Passport"]])));

        let body = body_json(actix_web::test::call_service(&app, get_request()).await).await;
        assert_eq!(body["categories"]["travel"]["medianMerges"], 3);

        std::fs::remove_file(&path).ok();
    }

    #[actix_web::test]
    async fn compressed_merge_resolution() {
        let path = temp_path("medians-compressed");
        let data = state_with_config(&path).await;
        let app = test_app!(data);

        let mut writer = Writer::new(&path);
        let base = writer.write(&ping("p1", 0, json!([["Permit", "Visa"]])));
        let mut compressed = ping("p1", 0, json!([[0, "Passport"]]));
        compressed["mergeBaseCursor"] = Value::String(base.to_string());
        writer.write(&compressed);

        let body = body_json(actix_web::test::call_service(&app, get_request()).await).await;
        assert_eq!(body["categories"]["travel"]["medianMerges"], 2);

        std::fs::remove_file(&path).ok();
    }

    #[actix_web::test]
    async fn resolves_base_by_seeking_when_cache_is_cleared() {
        let path = temp_path("medians-seek-base");
        let data = state_with_config(&path).await;
        let app = test_app!(data.clone());

        let mut writer = Writer::new(&path);
        let base = writer.write(&ping("p1", 0, json!([["Permit", "Visa"]])));
        let _ = body_json(actix_web::test::call_service(&app, get_request()).await).await;

        // Simulate a restart/eviction: the base is no longer in the cache.
        {
            let mut cache = data.cache.lock().await;
            cache.decompressed.clear();
            cache.decompressed_order.clear();
        }

        let mut compressed = ping("p1", 0, json!([[0, "Passport"]]));
        compressed["mergeBaseCursor"] = Value::String(base.to_string());
        writer.write(&compressed);

        let body = body_json(actix_web::test::call_service(&app, get_request()).await).await;
        assert_eq!(body["categories"]["travel"]["medianMerges"], 2);

        std::fs::remove_file(&path).ok();
    }

    #[actix_web::test]
    async fn new_game_resets_completed_categories() {
        let path = temp_path("medians-new-game");
        let data = state_with_config(&path).await;
        let app = test_app!(data);

        let mut writer = Writer::new(&path);
        // Game 1: travel completes at 2.
        writer.write(&ping("p1", 0, json!([["Permit", "Visa", "Passport"]])));
        // New game: travel is incomplete.
        writer.write(&ping("p1", 0, json!([["Permit", "Visa"]])));
        // Game 2: travel completes at 2 + 5 = 7.
        writer.write(&ping("p1", 5, json!([["Permit", "Visa", "Passport"]])));

        let body = body_json(actix_web::test::call_service(&app, get_request()).await).await;
        assert_eq!(body["categories"]["travel"]["medianMerges"], 7);

        std::fs::remove_file(&path).ok();
    }

    #[actix_web::test]
    async fn latest_completion_wins() {
        let path = temp_path("medians-latest");
        let data = state_with_config(&path).await;
        let app = test_app!(data);

        let mut writer = Writer::new(&path);
        // Game 1: travel completes at 2.
        writer.write(&ping("p1", 0, json!([["Permit", "Visa", "Passport"]])));
        // Still complete; no new event even though the count grew.
        writer.write(&ping("p1", 3, json!([["Permit", "Visa", "Passport"]])));
        // New game (mistakes decreased); travel incomplete.
        writer.write(&ping("p1", 0, json!([["Permit", "Visa"]])));
        // Game 2: travel completes at 2 + 8 = 10.
        writer.write(&ping("p1", 8, json!([["Permit", "Visa", "Passport"]])));

        let body = body_json(actix_web::test::call_service(&app, get_request()).await).await;
        assert_eq!(body["categories"]["travel"]["medianMerges"], 10);

        std::fs::remove_file(&path).ok();
    }

    #[actix_web::test]
    async fn median_uses_upper_value_for_even_sample() {
        let path = temp_path("medians-even");
        let data = state_with_config(&path).await;
        let app = test_app!(data);

        let mut writer = Writer::new(&path);
        for (player, mistakes) in [("p1", 8), ("p2", 18), ("p3", 28), ("p4", 38)] {
            writer.write(&ping(
                player,
                mistakes,
                json!([["Permit", "Visa", "Passport"]]),
            ));
        }

        let body = body_json(actix_web::test::call_service(&app, get_request()).await).await;
        // Totals are 10, 20, 30, 40; the upper median is 30, not 25.
        assert_eq!(body["categories"]["travel"]["medianMerges"], 30);
        assert_eq!(body["categories"]["travel"]["completedPlayers"], 4);
        assert_eq!(body["categories"]["travel"]["sampleSize"], 4);

        std::fs::remove_file(&path).ok();
    }

    #[actix_web::test]
    async fn median_uses_middle_value_for_odd_sample() {
        let path = temp_path("medians-odd");
        let data = state_with_config(&path).await;
        let app = test_app!(data);

        let mut writer = Writer::new(&path);
        for (player, mistakes) in [("p1", 8), ("p2", 18), ("p3", 28)] {
            writer.write(&ping(
                player,
                mistakes,
                json!([["Permit", "Visa", "Passport"]]),
            ));
        }

        let body = body_json(actix_web::test::call_service(&app, get_request()).await).await;
        assert_eq!(body["categories"]["travel"]["medianMerges"], 20);

        std::fs::remove_file(&path).ok();
    }

    #[actix_web::test]
    async fn high_mistake_outlier_does_not_drag_median() {
        let path = temp_path("medians-outlier");
        let data = state_with_config(&path).await;
        let app = test_app!(data);

        let mut writer = Writer::new(&path);
        for (player, mistakes) in [("p1", 8), ("p2", 18), ("p3", 998)] {
            writer.write(&ping(
                player,
                mistakes,
                json!([["Permit", "Visa", "Passport"]]),
            ));
        }

        let body = body_json(actix_web::test::call_service(&app, get_request()).await).await;
        assert_eq!(body["categories"]["travel"]["medianMerges"], 20);

        std::fs::remove_file(&path).ok();
    }

    #[actix_web::test]
    async fn selection_bias_clamps_to_largest_completer() {
        let path = temp_path("medians-bias");
        let data = state_with_config(&path).await;
        let app = test_app!(data);

        let mut writer = Writer::new(&path);
        // p1 completes travel at 50.
        writer.write(&ping("p1", 48, json!([["Permit", "Visa", "Passport"]])));
        // p2..p4 merge two travel words (so they count toward travel's sample)
        // but complete food only. k_travel = 1, so the clamped index picks the
        // only actual completer instead of a fictitious imputed player.
        for player in ["p2", "p3", "p4"] {
            writer.write(&ping(
                player,
                0,
                json!([["Permit", "Visa"], ["Apple", "Banana", "Cherry"]]),
            ));
        }

        let body = body_json(actix_web::test::call_service(&app, get_request()).await).await;
        assert_eq!(body["categories"]["travel"]["medianMerges"], 50);
        assert_eq!(body["categories"]["travel"]["completedPlayers"], 1);
        assert_eq!(body["categories"]["travel"]["sampleSize"], 3);
        assert_eq!(body["categories"]["food"]["medianMerges"], 3);
        assert_eq!(body["categories"]["food"]["completedPlayers"], 3);
        assert_eq!(body["categories"]["food"]["sampleSize"], 3);

        std::fs::remove_file(&path).ok();
    }

    #[actix_web::test]
    async fn non_completers_must_try_the_category() {
        let path = temp_path("medians-try");
        let data = state_with_config(&path).await;
        let app = test_app!(data);

        let mut writer = Writer::new(&path);
        // p1 completes travel at 50.
        writer.write(&ping("p1", 48, json!([["Permit", "Visa", "Passport"]])));
        // p2 completes food but never merges a travel word, so it does not
        // count toward travel's sample.
        writer.write(&ping("p2", 0, json!([["Apple", "Banana", "Cherry"]])));
        // p3 merges a single travel word with an unrelated word, so it also
        // does not count toward travel's sample.
        writer.write(&ping(
            "p3",
            0,
            json!([["Permit", "Zebra"], ["Apple", "Banana", "Cherry"]]),
        ));

        let body = body_json(actix_web::test::call_service(&app, get_request()).await).await;
        assert_eq!(body["categories"]["travel"]["completedPlayers"], 1);
        assert_eq!(body["categories"]["travel"]["sampleSize"], 1);
        assert_eq!(body["categories"]["food"]["completedPlayers"], 2);
        assert_eq!(body["categories"]["food"]["sampleSize"], 2);

        std::fs::remove_file(&path).ok();
    }

    #[actix_web::test]
    async fn omits_categories_with_no_completers() {
        let path = temp_path("medians-omit");
        let data = state_with_config(&path).await;
        let app = test_app!(data);

        let mut writer = Writer::new(&path);
        writer.write(&ping("p1", 0, json!([["Permit", "Visa", "Passport"]])));

        let body = body_json(actix_web::test::call_service(&app, get_request()).await).await;
        assert!(body["categories"].get("travel").is_some());
        assert!(body["categories"].get("food").is_none());

        std::fs::remove_file(&path).ok();
    }

    #[actix_web::test]
    async fn incremental_cache_catches_up() {
        let path = temp_path("medians-incremental");
        let data = state_with_config(&path).await;
        let app = test_app!(data);

        let mut writer = Writer::new(&path);
        writer.write(&ping("p1", 0, json!([["Permit", "Visa", "Passport"]])));

        let first = body_json(actix_web::test::call_service(&app, get_request()).await).await;
        assert_eq!(first["categories"]["travel"]["medianMerges"], 2);

        writer.write(&ping("p1", 0, json!([["Permit", "Visa"]])));
        writer.write(&ping("p1", 5, json!([["Permit", "Visa", "Passport"]])));

        let second = body_json(actix_web::test::call_service(&app, get_request()).await).await;
        assert_eq!(second["categories"]["travel"]["medianMerges"], 7);

        std::fs::remove_file(&path).ok();
    }

    #[actix_web::test]
    async fn skips_invalid_commit() {
        let path = temp_path("medians-invalid-commit");
        let data = state_with_config(&path).await;
        let app = test_app!(data);

        let mut writer = Writer::new(&path);
        let mut ping = ping("p1", 0, json!([["Permit", "Visa", "Passport"]]));
        ping["gitCommit"] = Value::String("unknown".to_string());
        writer.write(&ping);

        let body = body_json(actix_web::test::call_service(&app, get_request()).await).await;
        assert_eq!(body["categories"], json!({}));

        std::fs::remove_file(&path).ok();
    }

    #[actix_web::test]
    async fn skips_malformed_lines() {
        let path = temp_path("medians-malformed");
        let data = state_with_config(&path).await;
        let app = test_app!(data);

        let mut writer = Writer::new(&path);
        writer.write_raw("this is not json");
        writer.write(&ping("p1", 0, json!([["Permit", "Visa", "Passport"]])));

        let body = body_json(actix_web::test::call_service(&app, get_request()).await).await;
        assert_eq!(body["categories"]["travel"]["medianMerges"], 2);

        std::fs::remove_file(&path).ok();
    }

    #[actix_web::test]
    async fn rebuilds_after_truncation() {
        let path = temp_path("medians-truncate");
        let data = state_with_config(&path).await;
        let app = test_app!(data);

        let mut writer = Writer::new(&path);
        writer.write(&ping("p1", 0, json!([["Permit", "Visa", "Passport"]])));
        let first = body_json(actix_web::test::call_service(&app, get_request()).await).await;
        assert_eq!(first["categories"]["travel"]["medianMerges"], 2);
        drop(writer);

        std::fs::write(&path, "").expect("truncate stats file");
        let empty = body_json(actix_web::test::call_service(&app, get_request()).await).await;
        assert_eq!(empty["categories"], json!({}));

        let mut writer = Writer::new(&path);
        writer.write(&ping("p2", 8, json!([["Permit", "Visa", "Passport"]])));

        let second = body_json(actix_web::test::call_service(&app, get_request()).await).await;
        assert_eq!(second["categories"]["travel"]["medianMerges"], 10);
        assert_eq!(second["categories"]["travel"]["completedPlayers"], 1);
        assert_eq!(second["categories"]["travel"]["sampleSize"], 1);

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn normalizes_words_like_the_client() {
        assert_eq!(normalize_word("  ＰＥＲＭＩＴ  "), "permit");
        assert_eq!(normalize_word("New   York"), "new york");
        assert_eq!(normalize_word("Chichén Itzá"), "chichén itzá");
        assert_eq!(normalize_word("   "), "");
    }

    #[test]
    fn decompresses_reference_table() {
        let base = vec![json!(["Alpha"])];
        assert_eq!(
            decompress_groups(&[json!([0])], &base).unwrap(),
            vec![json!(["Alpha"])]
        );
        assert_eq!(
            decompress_groups(&[json!([0, "Beta"])], &base).unwrap(),
            vec![json!(["Alpha", "Beta"])]
        );

        let base = vec![json!(["Alpha", "Gamma"])];
        assert_eq!(
            decompress_groups(&[json!(["Beta", [0]])], &base).unwrap(),
            vec![json!(["Beta", ["Alpha", "Gamma"]])]
        );

        let base = vec![json!(["Alpha"]), json!(["Beta"])];
        assert_eq!(
            decompress_groups(&[json!([0, 1])], &base).unwrap(),
            vec![json!(["Alpha", "Beta"])]
        );
    }

    #[test]
    fn parses_only_enabled_categories() {
        let yaml = r#"
categories:
  - id: travel
    name: "Travel"
    enabled: true
    items:
      - "Permit"
      - "Visa"
  - id: disabled
    name: "Disabled"
    enabled: false
    items:
      - "Nope"
"#;
        let file: CategoriesFile = serde_yaml::from_str(yaml).unwrap();
        let config = build_config(file);
        assert_eq!(config.categories.len(), 1);
        assert_eq!(config.categories[0].id, "travel");
        assert!(config.categories[0].items.contains("permit"));
        assert!(config.categories[0].items.contains("visa"));
        assert_eq!(config.word_to_category.get("permit"), Some(&0));
        assert_eq!(config.word_to_category.get("visa"), Some(&0));
    }

    #[test]
    fn parses_realistic_category_ids_and_items() {
        let yaml = r#"
categories:
  - id: TF2 Weapons
    name: TF2 Weapons
    enabled: true
    items:
      - "FTL: Faster than Light"
      - Gary, the Cryptofacist
      - 3-headed expert
"#;
        let file: CategoriesFile = serde_yaml::from_str(yaml).unwrap();
        let config = build_config(file);
        assert_eq!(config.categories.len(), 1);
        assert_eq!(config.categories[0].id, "TF2 Weapons");
        assert!(
            config.categories[0]
                .items
                .contains("ftl: faster than light")
        );
        assert!(
            config.categories[0]
                .items
                .contains("gary, the cryptofacist")
        );
        assert!(config.categories[0].items.contains("3-headed expert"));
    }

    #[test]
    fn validates_commit_hashes() {
        assert!(is_valid_commit(COMMIT));
        assert!(!is_valid_commit("unknown"));
        assert!(!is_valid_commit(
            "9edc2cbc94f5c3ff10f0cc8c8c1b6fd8197b33dd-dirty"
        ));
        assert!(!is_valid_commit("9EDC2CBC94F5C3FF10F0CC8C8C1B6FD8197B33DD"));
        assert!(!is_valid_commit("9edc2cbc94f5c3ff10f0cc8c8c1b6fd8197b33d"));
    }
}
