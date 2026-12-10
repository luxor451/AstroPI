use actix_web::{get, post, web, HttpResponse, Responder};
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, GrayImage};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::phd2_client::Phd2Status;
use crate::phd2_config::{
    list_v4l2_devices, prepare_guide_camera, read_phd2_profile, write_phd2_profile,
    Phd2ProfileConfig,
};
use crate::state::{AppState, GuideSettings};

#[derive(Serialize)]
struct GuiderStatusResponse {
    status: Phd2Status,
    settings: GuideSettings,
}

#[derive(Deserialize)]
pub struct ConnectPayload {
    pub connected: bool,
}

#[derive(Deserialize)]
pub struct StartGuidePayload {
    pub recalibrate: Option<bool>,
}

#[derive(Deserialize)]
pub struct PauseGuidePayload {
    pub paused: bool,
    pub full: Option<bool>,
}

#[derive(Deserialize)]
pub struct DitherPayload {
    pub pixels: Option<f64>,
    pub ra_only: Option<bool>,
}

#[derive(Deserialize)]
pub struct ExposurePayload {
    pub exposure_ms: u32,
}

#[get("/guider/status")]
pub async fn guider_status(data: web::Data<AppState>) -> impl Responder {
    let mut status = data.phd2.status().await;
    // PHD2 has no RPC for its (multi-)star list; its debug log records it.
    if matches!(status.app_state.as_str(), "Selected" | "Calibrating" | "Guiding" | "LostLock" | "Paused") {
        status.guide_stars = tokio::task::spawn_blocking(crate::phd2_config::read_guide_stars)
            .await
            .unwrap_or_default();
    }
    let settings = data.guide_settings.lock().await.clone();
    HttpResponse::Ok().json(GuiderStatusResponse { status, settings })
}

#[post("/guider/connect")]
pub async fn guider_connect(
    payload: web::Json<ConnectPayload>,
    data: web::Data<AppState>,
) -> impl Responder {
    if !payload.connected {
        let st = data.phd2.status().await;
        if matches!(
            st.app_state.as_str(),
            "Looping" | "Guiding" | "Calibrating" | "Paused" | "LostLock" | "Selected"
        ) {
            let _ = data.phd2.stop_capture().await;
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    }

    match data.phd2.set_connected(payload.connected).await {
        Ok(()) => {
            if payload.connected {
                let gs = data.guide_settings.lock().await.clone();
                apply_aggressiveness(&data, &gs).await;
            }
            HttpResponse::Ok().body(if payload.connected {
            "PHD2 equipment connected"
        } else {
            "PHD2 equipment disconnected"
        })
        }
        Err(e) => HttpResponse::InternalServerError().body(e),
    }
}

/// Stop PHD2 and wait until it has exited (it saves its config on exit).
async fn stop_phd2_process() {
    if crate::sim::enabled() {
        let _ = tokio::task::spawn_blocking(crate::sim::stop_phd2).await;
        return;
    }
    let _ = tokio::task::spawn_blocking(|| {
        let _ = std::process::Command::new("sudo")
            .args(["-n", "systemctl", "stop", "phd2-headless"])
            .output();
        let _ = std::process::Command::new("pkill").args(["-f", "phd2"]).output();
        std::thread::sleep(std::time::Duration::from_millis(800));
    })
    .await;
}

/// Start PHD2: the sim's own instance, else the systemd service, else xvfb-run.
async fn start_phd2_process() -> Result<String, String> {
    if crate::sim::enabled() {
        return tokio::task::spawn_blocking(crate::sim::start_phd2)
            .await
            .map_err(|e| format!("PHD2 start task panicked: {e}"))?;
    }
    tokio::task::spawn_blocking(|| -> Result<String, String> {
        let sys_out = std::process::Command::new("sudo")
            .args(["-n", "systemctl", "start", "phd2-headless"])
            .output();
        if matches!(sys_out, Ok(ref o) if o.status.success()) {
            return Ok("Started phd2-headless".to_string());
        }
        std::process::Command::new("xvfb-run")
            .args(["--auto-servernum", "--server-args=-screen 0 1024x768x24", "phd2"])
            .spawn()
            .map(|c| format!("Spawned headless PHD2 via xvfb-run (PID {})", c.id()))
            .map_err(|e| format!("Failed to start headless PHD2: {e}"))
    })
    .await
    .map_err(|e| format!("PHD2 start task panicked: {e}"))?
}

/// Write the multi-star flag with PHD2 stopped, restart it, and reconnect the
/// equipment if it was connected (then re-apply the aggressiveness).
async fn set_multistar_and_restart(data: &web::Data<AppState>, enabled: bool) {
    let say = |m: String| {
        println!("{m}");
        let _ = data.event_sender.send(m);
    };
    let was_connected = data.phd2.status().await.equipment_connected;
    let _ = data.phd2.stop_if_active(&data.event_sender).await;
    stop_phd2_process().await;
    if let Err(e) = tokio::task::spawn_blocking(move || crate::phd2_config::write_multistar(enabled))
        .await
        .unwrap_or_else(|e| Err(e.to_string()))
    {
        say(format!("PHD2 multi-star not saved: {e}"));
        return;
    }
    if let Err(e) = start_phd2_process().await {
        say(format!("PHD2 multi-star saved, but PHD2 did not restart: {e}"));
        return;
    }
    say(format!(
        "PHD2 restarted with multi-star guiding {}.",
        if enabled { "on" } else { "off" }
    ));
    if !was_connected {
        return;
    }
    // The client reconnects to PHD2's server on its own; give it up to 30 s.
    for _ in 0..30 {
        tokio::time::sleep(Duration::from_secs(1)).await;
        if data.phd2.is_connected().await && data.phd2.set_connected(true).await.is_ok() {
            let gs = data.guide_settings.lock().await.clone();
            apply_aggressiveness(data, &gs).await;
            say("PHD2 equipment reconnected.".to_string());
            return;
        }
    }
    say("PHD2 restarted; connect the equipment again from the Guider tab.".to_string());
}

/// Push the RA/Dec aggressiveness to PHD2, reporting the outcome over SSE.
async fn apply_aggressiveness(data: &web::Data<AppState>, gs: &GuideSettings) {
    let msg = match data
        .phd2
        .set_aggressiveness(gs.ra_aggressiveness_pct, gs.dec_aggressiveness_pct)
        .await
    {
        Ok(m) => m,
        Err(e) => format!("PHD2 aggressiveness not applied: {e}"),
    };
    println!("{msg}");
    let _ = data.event_sender.send(msg);
}

#[post("/guider/loop")]
pub async fn guider_loop(data: web::Data<AppState>) -> impl Responder {
    match data.phd2.start_loop().await {
        Ok(()) => HttpResponse::Ok().body("PHD2 looping started"),
        Err(e) => HttpResponse::InternalServerError().body(e),
    }
}

#[post("/guider/find_star")]
pub async fn guider_find_star(data: web::Data<AppState>) -> impl Responder {
    match data.phd2.find_star().await {
        Ok(val) => HttpResponse::Ok().json(val),
        Err(e) => HttpResponse::InternalServerError().body(e),
    }
}

#[post("/guider/start")]
pub async fn guider_start(
    payload: Option<web::Json<StartGuidePayload>>,
    data: web::Data<AppState>,
) -> impl Responder {
    let recalibrate = payload.and_then(|p| p.recalibrate).unwrap_or(false);
    let gs = data.guide_settings.lock().await.clone();

    let st = data.phd2.status().await;
    if !st.equipment_connected {
        if let Err(e) = data.phd2.set_connected(true).await {
            return HttpResponse::InternalServerError()
                .body(format!("Failed to connect PHD2 equipment: {e}"));
        }
    }

    data.phd2.clear_settle_signal().await;
    match data
        .phd2
        .start_guiding(gs.settle_pixels, gs.settle_time_s, gs.settle_timeout_s, recalibrate)
        .await
    {
        Ok(()) => {
            let _ = data.event_sender.send("PHD2 guiding started.".to_string());
            HttpResponse::Ok().body("PHD2 guiding started")
        }
        Err(e) => HttpResponse::InternalServerError().body(e),
    }
}

#[post("/guider/stop")]
pub async fn guider_stop(data: web::Data<AppState>) -> impl Responder {
    match data.phd2.stop_capture().await {
        Ok(()) => {
            let _ = data.event_sender.send("PHD2 guiding stopped.".to_string());
            HttpResponse::Ok().body("PHD2 capture stopped")
        }
        Err(e) => HttpResponse::InternalServerError().body(e),
    }
}

#[post("/guider/pause")]
pub async fn guider_pause(
    payload: web::Json<PauseGuidePayload>,
    data: web::Data<AppState>,
) -> impl Responder {
    match data
        .phd2
        .set_paused(payload.paused, payload.full.unwrap_or(false))
        .await
    {
        Ok(()) => HttpResponse::Ok().body(if payload.paused {
            "PHD2 paused"
        } else {
            "PHD2 resumed"
        }),
        Err(e) => HttpResponse::InternalServerError().body(e),
    }
}

#[post("/guider/dither")]
pub async fn guider_dither(
    payload: Option<web::Json<DitherPayload>>,
    data: web::Data<AppState>,
) -> impl Responder {
    let gs = data.guide_settings.lock().await.clone();
    let pixels = payload
        .as_ref()
        .and_then(|p| p.pixels)
        .unwrap_or(gs.dither_pixels);
    let ra_only = payload
        .as_ref()
        .and_then(|p| p.ra_only)
        .unwrap_or(gs.dither_ra_only);

    data.phd2.clear_settle_signal().await;
    let params = serde_json::json!([
        pixels,
        ra_only,
        {
            "pixels": gs.settle_pixels,
            "time": gs.settle_time_s,
            "timeout": gs.settle_timeout_s
        }
    ]);

    match data.phd2.call("dither", params).await {
        Ok(_) => {
            let _ = data
                .event_sender
                .send(format!("PHD2 dither triggered ({pixels:.1} px)."));
            HttpResponse::Ok().body("PHD2 dither started")
        }
        Err(e) => HttpResponse::InternalServerError().body(e),
    }
}

#[post("/guider/clear_calibration")]
pub async fn guider_clear_calibration(data: web::Data<AppState>) -> impl Responder {
    match data.phd2.clear_calibration().await {
        Ok(()) => HttpResponse::Ok().body("PHD2 calibration cleared"),
        Err(e) => HttpResponse::InternalServerError().body(e),
    }
}

#[post("/guider/exposure")]
pub async fn guider_exposure(
    payload: web::Json<ExposurePayload>,
    data: web::Data<AppState>,
) -> impl Responder {
    match data.phd2.set_exposure_ms(payload.exposure_ms).await {
        Ok(()) => HttpResponse::Ok().body("PHD2 exposure updated"),
        Err(e) => HttpResponse::InternalServerError().body(e),
    }
}

#[get("/guider/exposures")]
pub async fn guider_exposures(data: web::Data<AppState>) -> impl Responder {
    let fallback = vec![500u32, 1000, 1500, 2000, 3000, 4000, 5000];
    match data.phd2.get_exposure_durations().await {
        Ok(list) if !list.is_empty() => HttpResponse::Ok().json(list),
        _ => HttpResponse::Ok().json(fallback),
    }
}

#[post("/guider/settings")]
pub async fn guider_settings(
    payload: web::Json<GuideSettings>,
    data: web::Data<AppState>,
) -> impl Responder {
    let gs = payload.into_inner();
    let previous = std::mem::replace(&mut *data.guide_settings.lock().await, gs.clone());
    let _ = data.event_sender.send("Guider settings updated.".to_string());
    if gs.multistar != previous.multistar || gs.multistar != crate::phd2_config::read_multistar() {
        // PHD2 has no RPC for this: stop it, edit its profile, start it again.
        // Runs in the background; progress arrives over SSE.
        let data = data.clone();
        tokio::spawn(async move { set_multistar_and_restart(&data, gs.multistar).await });
        return HttpResponse::Ok().body("Guider settings updated; restarting PHD2 for multi-star");
    }
    // PHD2 stores the aggressiveness in its profile; if it isn't running now,
    // the values are applied again on the next equipment connect.
    if data.phd2.is_connected().await {
        apply_aggressiveness(&data, &gs).await;
    }
    HttpResponse::Ok().body("Guider settings updated")
}

#[post("/guider/restart_phd2")]
pub async fn guider_restart_phd2(data: web::Data<AppState>) -> impl Responder {
    if crate::sim::enabled() {
        return match tokio::task::spawn_blocking(crate::sim::start_phd2).await {
            Ok(Ok(msg)) => {
                let _ = data.event_sender.send(msg.clone());
                HttpResponse::Ok().body(msg)
            }
            Ok(Err(e)) => HttpResponse::InternalServerError().body(e),
            Err(e) => HttpResponse::InternalServerError().body(format!("Restart task panicked: {e}")),
        };
    }
    let _ = data.event_sender.send("Restarting headless PHD2...".to_string());
    let res = tokio::task::spawn_blocking(|| -> Result<String, String> {
        let sys_out = std::process::Command::new("sudo")
            .args(["-n", "systemctl", "restart", "phd2-headless"])
            .output();
        if let Ok(out) = sys_out {
            if out.status.success() {
                return Ok("Restarted phd2-headless systemd service".to_string());
            }
        }

        let _ = std::process::Command::new("pkill")
            .args(["-f", "phd2"])
            .output();
        std::thread::sleep(std::time::Duration::from_millis(800));

        match std::process::Command::new("xvfb-run")
            .args([
                "--auto-servernum",
                "--server-args=-screen 0 1024x768x24",
                "phd2",
            ])
            .spawn()
        {
            Ok(child) => Ok(format!("Spawned headless PHD2 via xvfb-run (PID {})", child.id())),
            Err(e) => Err(format!("Failed to start headless PHD2: {e}")),
        }
    })
    .await;

    match res {
        Ok(Ok(msg)) => {
            let _ = data.event_sender.send(msg.clone());
            HttpResponse::Ok().body(msg)
        }
        Ok(Err(e)) => HttpResponse::InternalServerError().body(e),
        Err(e) => HttpResponse::InternalServerError().body(format!("Restart task panicked: {e}")),
    }
}

#[get("/guider/v4l2_devices")]
pub async fn guider_v4l2_devices() -> impl Responder {
    match tokio::task::spawn_blocking(list_v4l2_devices).await {
        Ok(devices) => HttpResponse::Ok().json(devices),
        Err(e) => HttpResponse::InternalServerError().body(format!("Failed to list V4L2 devices: {e}")),
    }
}

#[get("/guider/profile")]
pub async fn guider_profile() -> impl Responder {
    match tokio::task::spawn_blocking(read_phd2_profile).await {
        Ok(cfg) => HttpResponse::Ok().json(cfg),
        Err(e) => HttpResponse::InternalServerError().body(format!("Failed to read PHD2 profile: {e}")),
    }
}

#[post("/guider/profile")]
pub async fn guider_profile_save(
    payload: web::Json<Phd2ProfileConfig>,
    data: web::Data<AppState>,
) -> impl Responder {
    if crate::sim::enabled() {
        return HttpResponse::Conflict()
            .body("Sim mode uses PHD2's Simulator camera; the equipment profile is fixed.");
    }
    let cfg = payload.into_inner();

    // 1. Stop PHD2 cleanly BEFORE writing ~/.PHDGuidingV2 so PHD2 shutdown cannot overwrite it.
    let stop_res = tokio::task::spawn_blocking(|| {
        let _ = std::process::Command::new("sudo")
            .args(["-n", "systemctl", "stop", "phd2-headless"])
            .output();
        let _ = std::process::Command::new("pkill")
            .args(["-f", "phd2"])
            .output();
        std::thread::sleep(std::time::Duration::from_millis(800));
    })
    .await;

    if let Err(e) = stop_res {
        return HttpResponse::InternalServerError().body(format!("Failed to stop PHD2: {e}"));
    }

    // 2. Write ~/.PHDGuidingV2 and ~/.indi/V4L2 CCD_config.xml.
    let cfg_for_write = cfg.clone();
    let write_res = tokio::task::spawn_blocking(move || write_phd2_profile(&cfg_for_write)).await;
    match write_res {
        Ok(Ok(())) => {}
        Ok(Err(e)) => return HttpResponse::InternalServerError().body(e),
        Err(e) => {
            return HttpResponse::InternalServerError()
                .body(format!("Profile write task panicked: {e}"))
        }
    }

    // 3. Point INDI at the selected camera (short /dev/videoN path) and enforce
    //    its capture mode. Non-fatal: PHD2 reports camera errors on connect.
    match prepare_guide_camera().await {
        Ok(Some(msg)) => {
            println!("{msg}");
            let _ = data.event_sender.send(msg);
        }
        Ok(None) => {}
        Err(e) => {
            eprintln!("Guide camera setup failed: {e}");
            let _ = data
                .event_sender
                .send(format!("Guide camera setup failed: {e}"));
        }
    }

    // 4. Start PHD2 again (systemd service, falling back to detached xvfb-run).
    let start_res = tokio::task::spawn_blocking(|| -> Result<(), String> {
        let sys_out = std::process::Command::new("sudo")
            .args(["-n", "systemctl", "start", "phd2-headless"])
            .output();
        if let Ok(out) = sys_out {
            if out.status.success() {
                return Ok(());
            }
        }

        std::process::Command::new("xvfb-run")
            .args([
                "--auto-servernum",
                "--server-args=-screen 0 1024x768x24",
                "phd2",
            ])
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("Failed to start headless PHD2: {e}"))
    })
    .await;

    match start_res {
        Ok(Ok(())) => {}
        Ok(Err(e)) => return HttpResponse::InternalServerError().body(e),
        Err(e) => {
            return HttpResponse::InternalServerError()
                .body(format!("PHD2 start task panicked: {e}"))
        }
    }

    // 5. Broadcast SSE notification and return saved config.
    let _ = data
        .event_sender
        .send("PHD2 equipment profile saved and restarted.".to_string());
    HttpResponse::Ok().json(cfg)
}

/// Stretch a guide FITS to a ≤640 px wide JPEG; also returns the full frame size.
fn fits_to_preview_jpeg(fits_path: &Path) -> Result<(Vec<u8>, u32, u32), String> {
    let bytes = std::fs::read(fits_path)
        .map_err(|e| format!("Failed to read FITS {}: {e}", fits_path.display()))?;
    if bytes.len() < 2880 {
        return Err("FITS file smaller than 2880-byte header".to_string());
    }

    let mut width: usize = 0;
    let mut height: usize = 0;
    let mut bitpix: i32 = 16;
    let mut bzero: f64 = 0.0;
    let mut bscale: f64 = 1.0;
    let mut data_offset: usize = 0;

    let num_blocks = bytes.len() / 2880;
    'blocks: for blk in 0..num_blocks {
        let start = blk * 2880;
        let block = &bytes[start..start + 2880];
        for card_idx in 0..36 {
            let card = &block[card_idx * 80..(card_idx + 1) * 80];
            let card_str = String::from_utf8_lossy(card);
            let trimmed = card_str.trim();
            if trimmed == "END" {
                data_offset = (blk + 1) * 2880;
                break 'blocks;
            }
            if let Some((k, rest)) = card_str.split_once('=') {
                let key = k.trim();
                let val_str = rest.split('/').next().unwrap_or("").trim();
                match key {
                    "NAXIS1" => width = val_str.parse::<usize>().unwrap_or(width),
                    "NAXIS2" => height = val_str.parse::<usize>().unwrap_or(height),
                    "BITPIX" => bitpix = val_str.parse::<i32>().unwrap_or(bitpix),
                    "BZERO" => bzero = val_str.parse::<f64>().unwrap_or(bzero),
                    "BSCALE" => bscale = val_str.parse::<f64>().unwrap_or(bscale),
                    _ => {}
                }
            }
        }
    }

    if data_offset == 0 || width == 0 || height == 0 {
        return Err("Invalid FITS header (missing NAXIS1/NAXIS2/END)".to_string());
    }

    let count = width
        .checked_mul(height)
        .ok_or_else(|| "FITS dimensions overflow".to_string())?;
    let bytes_per_pixel: usize = match bitpix {
        8 => 1,
        16 => 2,
        -32 => 4,
        other => return Err(format!("Unsupported FITS BITPIX: {other}")),
    };
    let needed = data_offset + count * bytes_per_pixel;
    if bytes.len() < needed {
        return Err("FITS file truncated before image data end".to_string());
    }

    let data = &bytes[data_offset..needed];
    let mut values = Vec::with_capacity(count);
    let bscale_f = bscale as f32;
    let bzero_f = bzero as f32;

    match bitpix {
        8 => {
            for &b in data {
                values.push((b as f32) * bscale_f + bzero_f);
            }
        }
        16 => {
            for chunk in data.chunks_exact(2) {
                let raw = i16::from_be_bytes([chunk[0], chunk[1]]) as f32;
                values.push(raw * bscale_f + bzero_f);
            }
        }
        -32 => {
            for chunk in data.chunks_exact(4) {
                let raw = f32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                values.push(raw * bscale_f + bzero_f);
            }
        }
        _ => unreachable!(),
    }

    let step = (count / 16384).max(1);
    let mut samples: Vec<f32> = values
        .iter()
        .step_by(step)
        .copied()
        .filter(|v| v.is_finite())
        .collect();
    if samples.is_empty() {
        return Err("No finite pixels in FITS image".to_string());
    }
    samples.sort_by(|a, b| a.total_cmp(b));
    let median = samples[samples.len() / 2];

    let mut devs: Vec<f32> = samples.iter().map(|&v| (v - median).abs()).collect();
    devs.sort_by(|a, b| a.total_cmp(b));
    let mad = devs[devs.len() / 2];
    let sigma = (mad * 1.4826).max(1.0);

    let max_val = values
        .iter()
        .copied()
        .filter(|v| v.is_finite())
        .fold(median, f32::max);

    let lo = median + 0.75 * sigma;
    let hi = max_val
        .min(median + 25.0 * sigma)
        .max(median + 8.0 * sigma)
        .max(lo + 1.0);
    let span = hi - lo;
    let k = 6.0_f32;
    let asinh_k = k.asinh();

    let gray_pixels: Vec<u8> = values
        .into_iter()
        .map(|v| {
            let norm = if v.is_finite() {
                ((v - lo) / span).clamp(0.0, 1.0)
            } else {
                0.0
            };
            ((k * norm).asinh() / asinh_k * 255.0)
                .round()
                .clamp(0.0, 255.0) as u8
        })
        .collect();

    let gray = GrayImage::from_raw(width as u32, height as u32, gray_pixels)
        .ok_or_else(|| "Failed to build GrayImage from FITS".to_string())?;

    let resized = if width > 640 {
        let new_h = ((height as u64 * 640) / width as u64).max(1) as u32;
        image::imageops::resize(&gray, 640, new_h, FilterType::Triangle)
    } else {
        gray
    };

    let mut jpeg_buf = Vec::new();
    let encoder = JpegEncoder::new_with_quality(&mut jpeg_buf, 80);
    DynamicImage::ImageLuma8(resized)
        .write_with_encoder(encoder)
        .map_err(|e| format!("JPEG encode error: {e}"))?;

    Ok((jpeg_buf, width as u32, height as u32))
}

#[get("/guider/frame")]
pub async fn guider_frame(data: web::Data<AppState>) -> impl Responder {
    let filename = match data.phd2.save_image().await {
        Ok(f) => f,
        Err(e) => return HttpResponse::NotFound().body(e),
    };

    let path = PathBuf::from(&filename);
    let res = tokio::task::spawn_blocking(move || {
        let out = fits_to_preview_jpeg(&path);
        let _ = std::fs::remove_file(&path);
        out
    })
    .await;

    match res {
        Ok(Ok((jpeg, w, h))) => {
            data.phd2.set_frame_size(w, h).await;
            HttpResponse::Ok()
            .insert_header(("Content-Type", "image/jpeg"))
            .insert_header(("Cache-Control", "no-store"))
            .body(jpeg)
        }
        Ok(Err(e)) => HttpResponse::InternalServerError().body(e),
        Err(e) => HttpResponse::InternalServerError().body(format!("Frame task panicked: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::fits_to_preview_jpeg;

    #[test]
    fn fits_stretch_keeps_background_dark_and_stars_bright() {
        let w = 64usize;
        let h = 64usize;
        let cards = [
            "SIMPLE  =                    T",
            "BITPIX  =                   16",
            "NAXIS   =                    2",
            "NAXIS1  =                   64",
            "NAXIS2  =                   64",
            "END",
        ];
        let mut buf = Vec::new();
        for card in cards {
            let mut rec = [b' '; 80];
            let b = card.as_bytes();
            rec[..b.len()].copy_from_slice(b);
            buf.extend_from_slice(&rec);
        }
        buf.resize(2880, b' ');

        for y in 0..h {
            for x in 0..w {
                let is_star = (31..=33).contains(&x) && (31..=33).contains(&y);
                let val: i16 = if is_star {
                    8000
                } else {
                    let noise = (((x * 37 + y * 17) % 31) as i16) - 15;
                    1000 + noise
                };
                buf.extend_from_slice(&val.to_be_bytes());
            }
        }
        let rem = buf.len() % 2880;
        if rem != 0 {
            buf.resize(buf.len() + (2880 - rem), 0);
        }

        let tmp_path = std::env::temp_dir().join(format!(
            "astropi_guider_stretch_test_{}.fits",
            std::process::id()
        ));
        std::fs::write(&tmp_path, &buf).expect("write temp fits");
        let (jpeg, fw, fh) = fits_to_preview_jpeg(&tmp_path).expect("fits_to_preview_jpeg");
        assert_eq!((fw, fh), (64, 64));
        let _ = std::fs::remove_file(&tmp_path);

        let img = image::load_from_memory_with_format(&jpeg, image::ImageFormat::Jpeg)
            .expect("decode jpeg")
            .to_luma8();
        let mut pixels: Vec<u8> = img.into_raw();
        pixels.sort_unstable();
        let median_px = pixels[pixels.len() / 2];
        let max_px = *pixels.last().unwrap();

        assert!(median_px < 25, "expected dark background, got median={median_px}");
        assert!(max_px > 200, "expected bright star, got max={max_px}");
    }
}
