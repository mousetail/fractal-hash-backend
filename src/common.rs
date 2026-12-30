use actix_web::{HttpRequest, HttpResponse};
use serde_json::Value;
use std::fs::OpenOptions;
use std::io::Write;
use std::sync::Mutex;

pub(crate) const VALID_ORIGINS: [&str; 3] = [
    "https://mousetail.github.io",
    "http://localhost:5173",
    "http://localhost:5174",
];

pub(crate) fn validate_origin(req: &HttpRequest) -> Result<(), HttpResponse> {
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
pub(crate) fn validate_token(req: &HttpRequest, expected: &str) -> Result<(), HttpResponse> {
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

/// Serializes appends so two concurrent requests cannot interleave their writes
/// or compute the same start offset.
static APPEND_LOCK: Mutex<()> = Mutex::new(());

/// Append a single value as one JSON object per line (JSON Lines).
///
/// Stamps the value with its own start byte offset under `cursor` (a string) and
/// returns that offset. Because the offset is where the line *begins*, a reader
/// can `seek(cursor)` straight to the record, or match records by `cursor`,
/// without tracking offsets itself.
pub(crate) fn append_json_line(
    path: &str,
    value: &mut Value,
) -> Result<u64, Box<dyn std::error::Error>> {
    let _guard = APPEND_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    let start = file.metadata()?.len();
    if let Value::Object(map) = value {
        map.insert("cursor".to_string(), Value::String(start.to_string()));
    }
    serde_json::to_writer(&mut file, value)?;
    file.write_all(b"\n")?;
    file.flush()?;
    Ok(start)
}
