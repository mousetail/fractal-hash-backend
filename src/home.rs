use actix_web::{HttpResponse, Responder};

const HOME_HTML: &str = include_str!("home.html");

pub(crate) async fn home() -> impl Responder {
    HttpResponse::Ok()
        .content_type("text/html; charset=utf-8")
        .body(HOME_HTML)
}

pub(crate) async fn ping() -> impl Responder {
    HttpResponse::Ok().body("pong")
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::{App, test, web};

    #[actix_web::test]
    async fn home_page_lists_projects() {
        let app =
            test::init_service(App::new().service(web::resource("/").route(web::get().to(home))))
                .await;

        let response =
            test::call_service(&app, test::TestRequest::get().uri("/").to_request()).await;
        assert!(response.status().is_success());

        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string();
        assert!(content_type.starts_with("text/html"));

        let body = test::read_body(response).await;
        let body = String::from_utf8(body.to_vec()).expect("html should be utf-8");
        assert!(body.contains("github.com/mousetail/fractal-hash"));
        assert!(body.contains("github.com/mousetail/travel-deckbuilder"));
        assert!(body.contains("github.com/mousetail/funeral-for-the-sun-interactive-map"));
        assert!(body.contains("github.com/mousetail/fractal-hash-backend"));
    }

    #[actix_web::test]
    async fn ping_returns_pong() {
        let app = test::init_service(
            App::new().service(web::resource("/ping").route(web::get().to(ping))),
        )
        .await;

        let response =
            test::call_service(&app, test::TestRequest::get().uri("/ping").to_request()).await;
        assert!(response.status().is_success());

        let body = test::read_body(response).await;
        assert_eq!(std::str::from_utf8(&body).unwrap(), "pong");
    }
}
