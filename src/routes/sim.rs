//! Simulation-mode controls (only active with `ASTROPI_SIM=1`).
//!
//! * `GET  /sim/state`        — true mount errors (index, polar) and site.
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

#[get("/sim/state")]
pub async fn sim_state() -> impl Responder {
    if !sim::enabled() {
        return disabled();
    }
    HttpResponse::Ok().json(sim::state())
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
