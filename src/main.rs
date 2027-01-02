mod category_config;
mod category_medians;
mod common;
mod family_tree;
mod fractal_hash;
mod home;
#[cfg(test)]
mod test_support;
mod travel_card;
mod twenty_by_twenty;

use actix_cors::Cors;
use actix_web::{App, HttpServer, web};

#[actix_web::main]
async fn main() -> std::io::Result<()> {
    // Required: the server refuses to start without a Discord webhook to notify.
    // The value is expected in the environment (systemd provides it in
    // production); we never parse a `.env` file ourselves.
    let discord_webhook = std::env::var(family_tree::DISCORD_WEBHOOK_ENV)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| {
            panic!(
                "{} must be set to a Discord webhook URL",
                family_tree::DISCORD_WEBHOOK_ENV
            )
        });

    println!("Starting server on http://localhost:8080");

    // Share one analysis cache across workers so the JSONL file is scanned
    // incrementally rather than once per worker.
    let medians_state = web::Data::new(category_medians::MediansState::new(
        std::env::var("TWENTY_BY_TWENTY_STATS_FILE")
            .unwrap_or_else(|_| twenty_by_twenty::DEFAULT_STATS_FILE.to_string()),
    ));

    // Category configs are fetched from the client repository and cached per
    // commit; share one cache across workers so each commit is fetched once.
    let stats_configs =
        std::sync::Arc::new(tokio::sync::Mutex::new(category_config::ConfigCache::new()));

    HttpServer::new(move || {
        let mut cors = Cors::default()
            .allow_any_header()
            .allow_any_method()
            .max_age(3600);
        for origin in common::VALID_ORIGINS {
            cors = cors.allowed_origin(origin);
        }

        App::new()
            .app_data(web::Data::new(travel_card::State {
                file: std::env::var("TRAVEL_CARD_GAME_STATS_FILE")
                    .unwrap_or_else(|_| travel_card::DEFAULT_STATS_FILE.to_string()),
            }))
            .app_data(web::Data::new(family_tree::State {
                file: std::env::var("FACT_SUGGESTIONS_FILE")
                    .unwrap_or_else(|_| family_tree::DEFAULT_SUGGESTIONS_FILE.to_string()),
                token: std::env::var("FACT_SUGGESTIONS_TOKEN").unwrap_or_default(),
                discord_webhook: Some(discord_webhook.clone()),
            }))
            .app_data(web::Data::new(twenty_by_twenty::State {
                file: std::env::var("TWENTY_BY_TWENTY_STATS_FILE")
                    .unwrap_or_else(|_| twenty_by_twenty::DEFAULT_STATS_FILE.to_string()),
                token: std::env::var("TWENTY_BY_TWENTY_TOKEN").unwrap_or_default(),
                configs: stats_configs.clone(),
            }))
            .app_data(medians_state.clone())
            .wrap(cors)
            .service(web::resource("/").route(web::get().to(home::home)))
            .service(web::resource("/submit").route(web::post().to(fractal_hash::submit_score)))
            .service(
                web::resource("/travel-card-game-stats")
                    .route(web::post().to(travel_card::submit_travel_card_game_stats)),
            )
            .service(
                web::resource("/fact-suggestions")
                    .route(web::post().to(family_tree::submit_fact_suggestion))
                    .route(web::get().to(family_tree::list_fact_suggestions)),
            )
            .service(
                web::resource("/20x20-stats/category-medians")
                    .route(web::get().to(category_medians::category_medians)),
            )
            .service(
                web::resource("/20x20-stats")
                    .route(web::post().to(twenty_by_twenty::submit_stats))
                    .route(web::get().to(twenty_by_twenty::list_stats)),
            )
            .service(web::resource("/ping").route(web::get().to(home::ping)))
    })
    .bind("127.0.0.1:8080")?
    .run()
    .await
}
