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
