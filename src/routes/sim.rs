//! Simulation-mode controls (only active with `ASTROPI_SIM=1`).
//!
//! * `GET  /sim`              — Simulator control page (truth + knobs), for the laptop.
//! * `GET  /sim/state`        — true mount errors (index, polar), site, what the mount
//!   reports and where the camera really points.
//! * `POST /sim/home`         — put the mount back in its home position (Dec 90,
//!   counterweight down) and forget syncs, ready for polar alignment.
//! * `POST /sim/polar_error`  — "turn the knobs": `{alt_arcmin?, az_arcmin?}` sets,
//!   `{d_alt_arcmin?, d_az_arcmin?}` adjusts. alt > 0 = RA axis above the pole,
//!   az > 0 = west of it, so the app's "lower" / "move east" means a negative delta.
//! * `POST /sim/reset`        — restore the start-up errors.

use actix_web::{get, post, web, HttpResponse, Responder};
use serde::Deserialize;

use crate::sim;
use crate::state::AppState;

#[derive(Deserialize)]
pub struct PolarErrorPayload {
    pub alt_arcmin: Option<f64>,
    pub az_arcmin: Option<f64>,
    pub d_alt_arcmin: Option<f64>,
    pub d_az_arcmin: Option<f64>,
}

fn disabled() -> HttpResponse {
    HttpResponse::NotFound().body("Simulation mode is off (start the backend with ASTROPI_SIM=1)")
}

#[get("/sim")]
pub async fn sim_page() -> impl Responder {
    if !sim::enabled() {
        return disabled();
    }
    HttpResponse::Ok()
        .content_type("text/html; charset=utf-8")
        .body(include_str!("sim_page.html"))
}

#[get("/sim/state")]
pub async fn sim_state() -> impl Responder {
    if !sim::enabled() {
        return disabled();
    }
    HttpResponse::Ok().json(sim::snapshot().await)
}

#[post("/sim/home")]
pub async fn sim_home(data: web::Data<AppState>) -> impl Responder {
    if !sim::enabled() {
        return disabled();
    }
    let client_opt = data.indi_client.read().await;
    let Some(client) = client_opt.as_ref() else {
        return HttpResponse::InternalServerError().body("Simulated mount not connected");
    };
    let _ = data.phd2.stop_if_active(&data.event_sender).await;
    // Dec 90 with the Dec axis horizontal (HA ±6 h): counterweight down, scope at the pole.
    let ra_h = (sim::lst_hours() + 6.0).rem_euclid(24.0);
    if let Err(e) = client.goto(ra_h, 90.0, None).await {
        return HttpResponse::InternalServerError().body(format!("Home slew failed: {e}"));
    }
    let s = sim::rehome();
    let msg = "[sim] Mount at home (Dec 90, counterweight down); syncs forgotten.".to_string();
    println!("{msg}");
    let _ = data.event_sender.send(msg);
    HttpResponse::Ok().json(s)
}

#[post("/sim/polar_error")]
pub async fn sim_polar_error(payload: web::Json<PolarErrorPayload>, data: web::Data<AppState>) -> impl Responder {
    if !sim::enabled() {
        return disabled();
    }
    let s = sim::set_polar_error(payload.alt_arcmin, payload.az_arcmin, payload.d_alt_arcmin, payload.d_az_arcmin);
    let msg = format!(
        "[sim] polar error now ALT {:+.1}′ AZ {:+.1}′ (total {:.1}′)",
        s.polar_alt_arcmin,
        s.polar_az_arcmin,
        s.polar_alt_arcmin.hypot(s.polar_az_arcmin)
    );
    println!("{msg}");
    let _ = data.event_sender.send(msg);
    HttpResponse::Ok().json(s)
}

#[post("/sim/reset")]
pub async fn sim_reset() -> impl Responder {
    if !sim::enabled() {
        return disabled();
    }
    HttpResponse::Ok().json(sim::reset())
}
