use actix_web::{HttpRequest, HttpResponse};
use serde_json::Value;
use std::fs::OpenOptions;
use std::io::Write;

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

/// Append a single value as one JSON object per line (JSON Lines).
pub(crate) fn append_json_line(
    path: &str,
    value: &Value,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    serde_json::to_writer(&mut file, value)?;
    file.write_all(b"\n")?;
    file.flush()?;
    Ok(())
}
