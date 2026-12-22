use actix_web::{get, post, web, HttpResponse, Responder};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use std::sync::atomic::Ordering;
use tokio_stream::wrappers::BroadcastStream;

use crate::state::AppState;

#[derive(Deserialize)]
pub struct CommandCheck {
    pub action: String,
}

#[derive(Serialize)]
struct StatusResponse {
    camera_connected: bool,
    camera_backend: String,
    camera_model: String,
    camera_temp_c: Option<f64>,
    camera_cooler_on: Option<bool>,
    camera_cooler_power: Option<f64>,
    eqmod_connected: bool,
    is_running: bool,
    mount_status: String,
    /// Mount position as the driver reports it: equator of date (RA hours, Dec degrees).
    mount_ra: f64,
    mount_dec: f64,
    /// The same position in J2000, the frame of `/goto` and of the atlas.
    mount_ra_j2000: f64,
    mount_dec_j2000: f64,
    pier_side: String,
    hour_angle: Option<f64>,
    /// Estimated minutes until the meridian flip triggers (null when no flip is configured).
    time_to_flip_minutes: Option<f64>,
    phd2_connected: bool,
    guider_state: String,
    guide_rms_total: f64,
    guide_rms_ra: f64,
    guide_rms_dec: f64,
    last_solve_rotation_deg: Option<f64>,
    live_stack: crate::live_stack::LiveStackStatus,
}

#[get("/ping")]
pub async fn ping() -> impl Responder {
    HttpResponse::Ok().body("pong")
}

#[get("/events")]
pub async fn sse_events(data: web::Data<AppState>) -> impl Responder {
    let rx = data.event_sender.subscribe();
    let events = BroadcastStream::new(rx).filter_map(|item| async move {
        match item {
            Ok(msg) => Some(Ok::<_, actix_web::Error>(web::Bytes::from(format!(
                "data: {}\n\n",
                msg
            )))),
            Err(_e) => None,
        }
    });

    // Send a SSE comment every 15 s so the connection is not dropped during
    // long exposures where no real event is produced.
    let heartbeat = futures::stream::unfold((), |_| async {
        tokio::time::sleep(std::time::Duration::from_secs(15)).await;
        Some((
            Ok::<_, actix_web::Error>(web::Bytes::from_static(b": keepalive\n\n")),
            (),
        ))
    });

    let merged = futures::stream::select(Box::pin(events), Box::pin(heartbeat));

    HttpResponse::Ok()
        .insert_header(("Content-Type", "text/event-stream"))
        .insert_header(("Cache-Control", "no-cache"))
        .streaming(merged)
}

#[get("/status")]
pub async fn handle_status(data: web::Data<AppState>) -> impl Responder {
    let indi_cam_opt = data.active_indi_camera.read().await.clone();
    let (camera_connected, camera_backend) = if let Ok(guard) = data.camera.try_lock() {
        match guard.as_ref() {
            Some(c) => (true, c.backend_name().to_string()),
            None => (false, "none".to_string()),
        }
    } else {
        // Camera is busy (in use), assume connected
        let backend = if indi_cam_opt.is_some() {
            "indi"
        } else {
            "gphoto2"
        };
        (true, backend.to_string())
    };

    let camera_model = if let Ok(s) = data.camera_settings.try_lock() {
        s.camera_model.clone()
    } else {
        indi_cam_opt
            .as_ref()
            .map(|c| c.device_name().to_string())
            .unwrap_or_default()
    };

    let (camera_temp_c, camera_cooler_on, camera_cooler_power) = if let Some(ref icam) = indi_cam_opt {
        let caps = icam.capabilities().await;
        (caps.temperature_c, caps.cooler_on, caps.cooler_power_pct)
    } else {
        (None, None, None)
    };

    let (
        eqmod_connected,
        mount_status,
        mount_ra,
        mount_dec,
        pier_side,
        hour_angle,
        time_to_flip_minutes,
    ) = {
        let client_lock = data.indi_client.read().await;
        if let Some(client) = &*client_lock {
            let (ra, dec) = client.get_coordinates().await;
            let ps = client.get_pier_side().await;
            let longitude = {
                let loc = data.location.lock().await;
                loc.longitude
            };
            let ha = client.get_hour_angle(longitude).await;

            let ttf = {
                let afc = data.active_flip_config.lock().await;
                if let Some(fc) = afc.as_ref() {
                    client
                        .time_to_meridian_flip(fc.longitude_deg, fc.post_meridian_limit_h)
                        .await
                        .map(|h| h * 60.0)
                } else {
                    None
                }
            };
            (
                true,
                client.get_mount_status().await,
                ra,
                dec,
                ps.to_string(),
                ha,
                ttf,
            )
        } else {
            (
                false,
                "DISCONNECTED".to_string(),
                0.0,
                0.0,
                "UNKNOWN".to_string(),
                None,
                None,
            )
        }
    };
    let (mount_ra_j2000, mount_dec_j2000) = if eqmod_connected {
        crate::epoch::mount_to_j2000(mount_ra, mount_dec)
    } else {
        (0.0, 0.0)
    };
    let is_running = data.is_running.load(Ordering::Relaxed);
    let phd2_status = data.phd2.status().await;
    let last_solve_rotation_deg = *data.last_solve_rotation_deg.read().await;

    HttpResponse::Ok().json(StatusResponse {
        camera_connected,
        camera_backend,
        camera_model,
        camera_temp_c,
        camera_cooler_on,
        camera_cooler_power,
        eqmod_connected,
        is_running,
        mount_status,
        mount_ra,
        mount_dec,
        mount_ra_j2000,
        mount_dec_j2000,
        pier_side,
        hour_angle,
        time_to_flip_minutes,
        phd2_connected: phd2_status.connected,
        guider_state: phd2_status.app_state,
        guide_rms_total: phd2_status.rms_total_arcsec,
        guide_rms_ra: phd2_status.rms_ra_arcsec,
        guide_rms_dec: phd2_status.rms_dec_arcsec,
        last_solve_rotation_deg,
        live_stack: data.live_stack.status(),
    })
}

#[post("/command")]
pub async fn receive_command(info: web::Json<CommandCheck>) -> impl Responder {
    println!("Received command: {}", info.action);
    if info.action == "launch_function" {
        return HttpResponse::Ok().body("Function launched successfully");
    }
    HttpResponse::BadRequest().body("Unknown command")
}
