use actix_web::test;
use serde_json::Value;

/// A unique temp file path for a test, namespaced by the test name and process.
pub(crate) fn temp_path(name: &str) -> String {
    let mut path = std::env::temp_dir();
    path.push(format!(
        "fractal-hash-scores-{}-{}.jsonl",
        name,
        std::process::id()
    ));
    path.to_string_lossy().into_owned()
}

/// Read a service response body and parse it as JSON.
pub(crate) async fn body_json(response: actix_web::dev::ServiceResponse) -> Value {
    let body = test::read_body(response).await;
    serde_json::from_slice(&body).expect("response body should be json")
}
