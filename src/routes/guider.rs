use actix_web::{get, post, web, HttpResponse, Responder};
use serde::{Deserialize, Serialize};

use crate::phd2_client::Phd2Status;
use crate::phd2_config::{
    apply_indi_v4l2_device, list_v4l2_devices, read_phd2_profile, write_phd2_profile,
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
    let status = data.phd2.status().await;
    let settings = data.guide_settings.lock().await.clone();
    HttpResponse::Ok().json(GuiderStatusResponse { status, settings })
}

#[post("/guider/connect")]
pub async fn guider_connect(
    payload: web::Json<ConnectPayload>,
    data: web::Data<AppState>,
) -> impl Responder {
    match data.phd2.set_connected(payload.connected).await {
        Ok(()) => HttpResponse::Ok().body(if payload.connected {
            "PHD2 equipment connected"
        } else {
            "PHD2 equipment disconnected"
        }),
        Err(e) => HttpResponse::InternalServerError().body(e),
    }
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
    {
        let mut gs = data.guide_settings.lock().await;
        *gs = payload.into_inner();
    }
    let _ = data.event_sender.send("Guider settings updated.".to_string());
    HttpResponse::Ok().body("Guider settings updated")
}

#[post("/guider/restart_phd2")]
pub async fn guider_restart_phd2(data: web::Data<AppState>) -> impl Responder {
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

    // 3. Best-effort live INDI DEVICE_PORT update if video_device is set.
    if !cfg.video_device.trim().is_empty() {
        apply_indi_v4l2_device(
            &cfg.indi_host,
            cfg.indi_port,
            &cfg.indi_camera,
            &cfg.video_device,
        )
        .await;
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
