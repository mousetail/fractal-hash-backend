use crate::common::validate_origin;
use actix_web::{HttpRequest, HttpResponse, Responder, web};
use chrono::Local;
use serde::{Deserialize, Serialize};
use std::fs::OpenOptions;
use std::path::Path;

const SCORES_FILE: &str = "scores.csv";

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct ScoreData {
    equation: String,
    colors: String,
    mode: String,
    rating: f64,
}

#[derive(Debug, Serialize)]
pub(crate) struct ScoreRecord {
    date: String,
    equation: String,
    colors: String,
    mode: String,
    rating: f64,
}

/// Submit an end-of-run score from the fractal hash game.
pub(crate) async fn submit_score(
    req: HttpRequest,
    score_data: web::Json<ScoreData>,
) -> impl Responder {
    if let Err(response) = validate_origin(&req) {
        return response;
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
    match append_to_csv(&record) {
        Ok(_) => HttpResponse::Ok().json(record),
        Err(e) => HttpResponse::InternalServerError().body(format!("Failed to save: {}", e)),
    }
}

fn append_to_csv(record: &ScoreRecord) -> Result<(), Box<dyn std::error::Error>> {
    let file_exists = Path::new(SCORES_FILE).exists();

    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(SCORES_FILE)?;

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
