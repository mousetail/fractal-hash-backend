use actix_cors::Cors;
use actix_web::{App, HttpRequest, HttpResponse, HttpServer, Responder, web};
use chrono::Local;
use serde::{Deserialize, Serialize};
use std::fs::OpenOptions;

#[derive(Debug, Deserialize, Serialize)]
struct ScoreData {
    equation: String,
    colors: String,
    mode: String,
    rating: f64,
}

#[derive(Debug, Serialize)]
struct ScoreRecord {
    date: String,
    equation: String,
    colors: String,
    mode: String,
    rating: f64,
}

async fn ping() -> impl Responder {
    HttpResponse::Ok().body("pong")
}

async fn submit_score(req: HttpRequest, score_data: web::Json<ScoreData>) -> impl Responder {
    // Validate origin
    let origin = req.headers().get("origin").and_then(|h| h.to_str().ok());

    let valid_origins = ["https://mousetail.github.io", "http://localhost:5173"];

    if let Some(origin) = origin {
        if !valid_origins.contains(&origin) {
            return HttpResponse::Forbidden().body("Invalid origin");
        }
    } else {
        return HttpResponse::BadRequest().body("Missing origin header");
    }

    // Validate rating range
    if score_data.rating < 1.0 || score_data.rating > 5.0 {
        return HttpResponse::BadRequest().body("Rating must be between 1 and 5");
    }

    if score_data.equation.len() > 500 {
        return HttpResponse::BadRequest().body("Equation must be 500 characters or less");
    }
    if score_data.colors.len() > 40 {
        return HttpResponse::BadRequest().body("Colors must be 40 characters or less");
    }
    if score_data.mode.len() > 40 {
        return HttpResponse::BadRequest().body("Mode must be 40 characters or less");
    }

    // Create score record with current date
    let record = ScoreRecord {
        date: Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
        equation: score_data.equation.clone(),
        colors: score_data.colors.clone(),
        mode: score_data.mode.clone(),
        rating: score_data.rating,
    };

    // Append to CSV file
    let result = append_to_csv(&record);

    match result {
        Ok(_) => HttpResponse::Ok().json(record),
        Err(e) => HttpResponse::InternalServerError().body(format!("Failed to save: {}", e)),
    }
}

fn append_to_csv(record: &ScoreRecord) -> Result<(), Box<dyn std::error::Error>> {
    let file_exists = std::path::Path::new("scores.csv").exists();

    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open("scores.csv")?;

    let mut writer = csv::Writer::from_writer(file);

    // Write header if file is new
    if !file_exists {
        writer.write_record(["date", "equation", "colors", "mode", "rating"])?;
    }

    // Write the record
    writer.write_record(&[
        &record.date,
        &record.equation,
        &record.colors,
        &record.mode,
        &record.rating.to_string(),
    ])?;

    writer.flush()?;

    Ok(())
}

#[actix_web::main]
async fn main() -> std::io::Result<()> {
    println!("Starting server on http://localhost:8080");

    HttpServer::new(|| {
        let cors = Cors::default()
            .allow_any_header()
            .allow_any_method()
            .allowed_origin("https://mousetail.github.io")
            .allowed_origin("http://localhost:5173")
            .max_age(3600);

        App::new()
            .wrap(cors)
            .service(web::resource("/submit").route(web::post().to(submit_score)))
            .service(web::resource("/ping").route(web::get()).to(ping))
    })
    .bind("127.0.0.1:8080")?
    .run()
    .await
}
