use actix_web::{get, post, web, HttpResponse, Responder};
use serde::{Deserialize, Serialize};
use std::sync::atomic::Ordering;

use astro_pi_plate_solving::CoordinateEquatorial;
use crate::capture_solve::CaptureSettings;
use crate::goto_closed_loop::{disconnect_mount, goto_closed_loop};
use crate::indi_camera::{
    discover_indi_mount_drivers, fifo_start_driver, fifo_stop_driver_unchecked, list_indi_mount_devices,
    validate_driver_name,
};
use crate::mount_config::{self, connect_mount, MountSettings, SerialPort};
use crate::state::AppState;

#[derive(Deserialize)]
pub struct GoToPayload {
    pub ra: String,
    pub dec: String,
    pub closed_loop: Option<bool>,
}

#[derive(Deserialize)]
pub struct ManualMovePayload {
    /// One of "north", "south", "east", "west"
    pub direction: String,
    /// "start" to begin moving, "stop" to cease
    pub action: String,
    /// Slew-rate index 0-9 (optional, only applied on "start")
    pub rate: Option<u8>,
}

#[derive(Deserialize)]
pub struct MeridianFlipPayload {
    /// Target RA in "HH:MM:SS" format.
    pub ra: String,
    /// Target Dec in "DD:MM:SS" format.
    pub dec: String,
}

pub(crate) fn parse_hms(s: &str) -> Option<f64> {
    let p: Vec<&str> = s.trim().split(':').collect();
    if p.len() != 3 {
        return None;
    }
    let h: f64 = p[0].trim().parse().ok()?;
    let m: f64 = p[1].trim().parse().ok()?;
    let s_val: f64 = p[2].trim().parse().ok()?;
    if !h.is_finite() || !m.is_finite() || !s_val.is_finite() {
        return None;
    }
    if h < 0.0 || m < 0.0 || m >= 60.0 || s_val < 0.0 || s_val >= 60.0 || p[0].trim().starts_with('-') {
        return None;
    }
    let hours = h + m / 60.0 + s_val / 3600.0;
    if !(0.0..=24.0).contains(&hours) {
        return None;
    }
    Some(hours)
}

pub(crate) fn parse_dms(s: &str) -> Option<f64> {
    let p: Vec<&str> = s.trim().split(':').collect();
    if p.len() != 3 {
        return None;
    }
    let d_str = p[0].trim();
    let d: f64 = d_str.parse().ok()?;
    let m: f64 = p[1].trim().parse().ok()?;
    let s_val: f64 = p[2].trim().parse().ok()?;
    if !d.is_finite() || !m.is_finite() || !s_val.is_finite() {
        return None;
    }
    if m < 0.0 || m >= 60.0 || s_val < 0.0 || s_val >= 60.0 {
        return None;
    }
    let sign = if d_str.starts_with('-') || d.is_sign_negative() {
        -1.0
    } else {
        1.0
    };
    let deg = sign * (d.abs() + m / 60.0 + s_val / 3600.0);
    if !(-90.0..=90.0).contains(&deg) {
        return None;
    }
    Some(deg)
}

#[post("/goto")]
pub async fn handle_goto(
    payload: web::Json<GoToPayload>,
    data: web::Data<AppState>,
) -> impl Responder {
    println!(
        "Received GoTo request: RA={}, DEC={}",
        payload.ra, payload.dec
    );
    let _ = data.event_sender.send(format!(
        "Received GoTo request: RA={}, DEC={}",
        payload.ra, payload.dec
    ));

    let ra_h = match parse_hms(&payload.ra) {
        Some(v) => v,
        None => return HttpResponse::BadRequest().body("Invalid RA format. Expected HH:MM:SS"),
    };
    let dec_deg = match parse_dms(&payload.dec) {
        Some(v) => v,
        None => return HttpResponse::BadRequest().body("Invalid DEC format. Expected DD:MM:SS"),
    };

    let client = {
        let client_opt = data.indi_client.read().await;
        match client_opt.as_ref() {
            Some(c) => c.clone(),
            None => {
                return HttpResponse::InternalServerError().body("Mount not connected");
            }
        }
    };

    data.is_running.store(true, Ordering::Relaxed);

    let camera_opt = data.camera.lock().await;
    let camera = camera_opt.as_ref();
    if camera.is_none() {
        println!("Camera not connected. Proceeding without camera.");
    }

    let settings = data.camera_settings.lock().await;
    let platesolve_settings = CaptureSettings {
        iso: settings.iso,
        aperture: None,
        exposure_seconds: settings.platesolving_exposure,
        save_directory: crate::sim::storage("goto/captures"),
        gain: settings.gain,
        offset: settings.offset,
        binning: settings.binning.max(1),
    };
    let cam_config = settings.to_camera_config();
    drop(settings);

    let target = CoordinateEquatorial::from_degrees(ra_h * 15.0, dec_deg);
    let use_closed_loop = payload.closed_loop.unwrap_or(*data.closed_loop.lock().await);

    let _ = data.phd2.stop_if_active(&data.event_sender).await;

    let result = goto_closed_loop(
        &client,
        camera,
        platesolve_settings,
        target,
        use_closed_loop,
        &data.event_sender,
        &data.is_running,
        &cam_config,
        Some(&data.last_solve_rotation_deg),
    )
    .await;

    data.is_running.store(false, Ordering::Relaxed);

    match result {
        Ok(_) => HttpResponse::Ok().body("GoTo completed successfully"),
        Err(e) => {
            eprintln!("GoTo failed: {}", e);
            let _ = data.event_sender.send(format!("GoTo failed: {}", e));
            HttpResponse::InternalServerError().body(format!("GoTo failed: {}", e))
        }
    }
}

#[post("/manual_move")]
pub async fn handle_manual_move(
    payload: web::Json<ManualMovePayload>,
    data: web::Data<AppState>,
) -> impl Responder {
    let dir = payload.direction.to_lowercase();
    let start = payload.action.to_lowercase() == "start";

    let client_opt = data.indi_client.read().await;
    let client = match client_opt.as_ref() {
        Some(c) => c,
        None => return HttpResponse::InternalServerError().body("Mount not connected"),
    };

    if start {
        if let Some(rate) = payload.rate {
            if let Err(e) = client.set_slew_rate(rate.min(8)).await {
                eprintln!("Failed to set slew rate: {}", e);
            }
        }
    }

    match client.manual_move(&dir, start).await {
        Ok(_) => {
            let verb = if start { "started" } else { "stopped" };
            let msg = format!("Manual move {} {}", dir, verb);
            println!("{}", msg);
            let _ = data.event_sender.send(msg.clone());
            HttpResponse::Ok().body(msg)
        }
        Err(e) => {
            let msg = format!("Manual move failed: {}", e);
            eprintln!("{}", msg);
            let _ = data.event_sender.send(msg.clone());
            HttpResponse::InternalServerError().body(msg)
        }
    }
}

#[post("/abort")]
pub async fn handle_abort(data: web::Data<AppState>) -> impl Responder {
    println!("Received Abort request");
    let _ = data.event_sender.send("Received Abort request".to_string());

    data.is_running.store(false, Ordering::Relaxed);
    if let Some(cam) = data.active_indi_camera.read().await.as_ref() {
        let _ = cam.abort_exposure().await;
    }
    let _ = data.phd2.stop_if_active(&data.event_sender).await;

    let client_opt = data.indi_client.read().await;
    if let Some(client) = client_opt.as_ref() {
        println!("Aborting motion...");
        let _ = data.event_sender.send("Aborting motion...".to_string());
        if let Err(e) = client.abort_motion().await {
            eprintln!("Failed to abort motion: {}", e);
            let _ = data
                .event_sender
                .send(format!("Failed to abort motion: {}", e));
        } else {
            println!("Abort command sent.");
            let _ = data.event_sender.send("Abort command sent.".to_string());
        }
    }

    HttpResponse::Ok().body("Abort signal sent")
}

#[post("/park")]
pub async fn handle_park(data: web::Data<AppState>) -> impl Responder {
    println!("Received Park request");
    let _ = data.event_sender.send("Received Park request".to_string());

    let client_opt = data.indi_client.read().await;
    if let Some(client) = client_opt.as_ref() {
        let _ = data.phd2.stop_if_active(&data.event_sender).await;
        if let Err(e) = client.park().await {
            eprintln!("Failed to park: {}", e);
            let _ = data.event_sender.send(format!("Failed to park: {}", e));
            return HttpResponse::InternalServerError().body(format!("Failed to park: {}", e));
        } else {
            println!("Park command sent.");
            let _ = data.event_sender.send("Park command sent.".to_string());
        }
    } else {
        return HttpResponse::InternalServerError().body("Mount not connected");
    }

    HttpResponse::Ok().body("Park signal sent")
}

#[post("/unpark")]
pub async fn handle_unpark(data: web::Data<AppState>) -> impl Responder {
    println!("Received Unpark request");
    let _ = data
        .event_sender
        .send("Received Unpark request".to_string());

    let client_opt = data.indi_client.read().await;
    if let Some(client) = client_opt.as_ref() {
        if let Err(e) = client.unpark().await {
            eprintln!("Failed to unpark: {}", e);
            let _ = data.event_sender.send(format!("Failed to unpark: {}", e));
            return HttpResponse::InternalServerError().body(format!("Failed to unpark: {}", e));
        } else {
            println!("Unpark command sent.");
            let _ = data.event_sender.send("Unpark command sent.".to_string());
        }
    } else {
        return HttpResponse::InternalServerError().body("Mount not connected");
    }

    HttpResponse::Ok().body("Unpark signal sent")
}

#[post("/meridian_flip")]
pub async fn handle_meridian_flip(
    payload: web::Json<MeridianFlipPayload>,
    data: web::Data<AppState>,
) -> impl Responder {
    println!("Received Force Meridian Flip request");
    let _ = data
        .event_sender
        .send("Received Force Meridian Flip request".to_string());

    let ra_h = match parse_hms(&payload.ra) {
        Some(v) => v,
        None => return HttpResponse::BadRequest().body("Invalid RA format. Expected HH:MM:SS"),
    };
    let dec_deg = match parse_dms(&payload.dec) {
        Some(v) => v,
        None => return HttpResponse::BadRequest().body("Invalid DEC format. Expected DD:MM:SS"),
    };

    let client_opt = data.indi_client.read().await;
    let client = match client_opt.as_ref() {
        Some(c) => c,
        None => return HttpResponse::InternalServerError().body("Mount not connected"),
    };

    let _ = data.phd2.stop_if_active(&data.event_sender).await;

    let _ = data.event_sender.send(format!(
        "Force meridian flip to RA={:.4}h, Dec={:.4}°",
        ra_h, dec_deg
    ));

    match client.execute_meridian_flip(ra_h, dec_deg, None).await {
        Ok(new_side) => {
            let msg = format!("Meridian flip complete. New pier side: {}", new_side);
            println!("{}", msg);
            let _ = data.event_sender.send(msg);
            HttpResponse::Ok().body(format!("Flip complete. Pier side: {}", new_side))
        }
        Err(e) => {
            let msg = format!("Meridian flip failed: {}", e);
            eprintln!("{}", msg);
            let _ = data.event_sender.send(msg.clone());
            HttpResponse::InternalServerError().body(msg)
        }
    }
}

#[post("/disconnect")]
pub async fn handle_disconnect(data: web::Data<AppState>) -> impl Responder {
    println!("Received Disconnect request");
    let _ = data
        .event_sender
        .send("Received Disconnect request".to_string());

    let mut client_opt = data.indi_client.write().await;
    if let Some(client) = client_opt.take() {
        if let Err(e) = disconnect_mount(&client).await {
            eprintln!("Error disconnecting the mount: {}", e);
        } else {
            println!("Mount disconnected.");
            let _ = data.event_sender.send("Mount disconnected.".to_string());
        }
    } else {
        println!("Mount not connected.");
    }

    let mut camera_opt = data.camera.lock().await;
    if let Some(camera) = camera_opt.take() {
        camera.disconnect().await;
        println!("Camera disconnected.");
        let _ = data.event_sender.send("Camera disconnected.".to_string());
    } else {
        println!("Camera not connected.");
    }
    *data.active_indi_camera.write().await = None;
    if let Some(drv) = data.active_indi_camera_driver.lock().await.take() {
        let _ = crate::indi_camera::fifo_stop_driver(&data.indi_fifo_path, &drv).await;
    }

    HttpResponse::Ok().body("Disconnected successfully")
}

#[post("/restart_indi")]
pub async fn handle_restart_indi(data: web::Data<AppState>) -> impl Responder {
    println!("Received Restart INDI request");
    let _ = data
        .event_sender
        .send("Received Restart INDI request".to_string());

    let mut process_guard = data.indi_server_process.lock().await;

    if let Some(mut child) = process_guard.take() {
        println!("Killing existing INDI server process...");
        let _ = data
            .event_sender
            .send("Killing existing INDI server process...".to_string());
        if let Err(e) = child.kill() {
            eprintln!("Failed to kill process: {}", e);
            let _ = data
                .event_sender
                .send(format!("Failed to kill process: {}", e));
        }
        let _ = child.wait();
    } else {
        let _ = std::process::Command::new("pkill")
            .arg("indiserver")
            .output();
        let _ = data
            .event_sender
            .send("Sent pkill indiserver command as fallback".to_string());
    }

    tokio::time::sleep(std::time::Duration::from_secs(1)).await;

    println!("Starting new INDI server...");
    let _ = data
        .event_sender
        .send("Starting new INDI server...".to_string());
    let active_driver = data.active_indi_camera_driver.lock().await.clone();
    let mount_driver = data.mount_settings.read().await.indi_driver.clone();
    let mut extra_drivers = vec![mount_driver.as_str()];
    extra_drivers.extend(active_driver.as_deref());
    match crate::indi_camera::spawn_indiserver(&data.indi_fifo_path, 7624, &extra_drivers) {
        Ok(child) => {
            let pid = child.id();
            *process_guard = Some(child);
            println!("INDI server started with PID: {}", pid);
            let _ = data
                .event_sender
                .send(format!("INDI server started with PID: {}", pid));
        }
        Err(e) => {
            eprintln!("Failed to start INDI server: {}", e);
            let _ = data
                .event_sender
                .send(format!("Failed to start INDI server: {}", e));
            return HttpResponse::InternalServerError()
                .body(format!("Failed to start INDI server: {}", e));
        }
    }

    drop(process_guard);

    let _ = data
        .event_sender
        .send("Waiting 2s for INDI server initialization...".to_string());
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;

    let _ = data
        .event_sender
        .send("Reconnecting the mount...".to_string());
    let mut client_opt = data.indi_client.write().await;

    if let Some(client) = client_opt.take() {
        drop(client);
    }

    let location = site(&data).await;
    let mut retry_count = 0;
    while retry_count < 3 {
        let mut settings = data.mount_settings.read().await.clone();
        match connect_mount(&mut settings, location, data.event_sender.clone()).await {
            Ok(c) => {
                let msg = format!("Mount reconnected ({}).", c.device_name());
                println!("{msg}");
                let _ = data.event_sender.send(msg);
                *client_opt = Some(c);
                *data.mount_settings.write().await = settings;
                return HttpResponse::Ok().body("INDI server restarted and the mount reconnected.");
            }
            Err(e) => {
                let msg = format!(
                    "Failed to reconnect the mount (attempt {}): {}",
                    retry_count + 1,
                    e
                );
                eprintln!("{}", msg);
                let _ = data.event_sender.send(msg);
                retry_count += 1;
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            }
        }
    }

    let _ = data
        .event_sender
        .send("Failed to reconnect the mount after multiple attempts.".to_string());
    HttpResponse::InternalServerError()
        .body("INDI restarted but the mount did not reconnect after multiple attempts.")
}

/// Site the app last sent, as (lat, lon, elevation); (0, 0, 0) until then.
async fn site(data: &web::Data<AppState>) -> (f64, f64, f64) {
    let l = data.location.lock().await;
    (l.latitude, l.longitude, l.elevation)
}

// ── Mount driver selection (any INDI telescope driver) ──────────────────────

#[derive(Serialize)]
struct MountConfigResponse {
    settings: MountSettings,
    connected: bool,
    /// INDI device of the connected mount.
    device: Option<String>,
    serial_ports: Vec<SerialPort>,
    /// Whether the driver can pin the pier side (EQMod). Without it, meridian
    /// flips and polar-alignment rotations rely on the driver's own choice.
    pier_side_control: Option<bool>,
    /// Mount device in PHD2's equipment profile (null in sim mode).
    phd2_mount: Option<String>,
}

/// GET /mount/config — chosen driver, port and connection state.
#[get("/mount/config")]
pub async fn get_mount_config(data: web::Data<AppState>) -> impl Responder {
    let settings = data.mount_settings.read().await.clone();
    let (connected, device, pier_side_control) = {
        let guard = data.indi_client.read().await;
        match guard.as_ref() {
            Some(c) => (true, Some(c.device_name().to_string()), Some(c.supports_target_pier_side().await)),
            None => (false, None, None),
        }
    };
    let serial_ports = tokio::task::spawn_blocking(mount_config::list_serial_ports).await.unwrap_or_default();
    let phd2_mount = if crate::sim::enabled() {
        None
    } else {
        tokio::task::spawn_blocking(|| crate::phd2_config::read_phd2_profile().indi_mount).await.ok()
    };
    HttpResponse::Ok().json(MountConfigResponse { settings, connected, device, serial_ports, pier_side_control, phd2_mount })
}

/// GET /mount/drivers — installed INDI telescope drivers.
#[get("/mount/drivers")]
pub async fn list_mount_drivers() -> impl Responder {
    match tokio::task::spawn_blocking(discover_indi_mount_drivers).await {
        Ok(list) => HttpResponse::Ok().json(list),
        Err(e) => HttpResponse::InternalServerError().body(format!("Failed to list mount drivers: {e}")),
    }
}

/// GET /mount/indi_devices — mounts the local INDI server exposes right now.
#[get("/mount/indi_devices")]
pub async fn list_mount_devices() -> impl Responder {
    match list_indi_mount_devices("localhost", mount_config::INDI_PORT).await {
        Ok(list) => HttpResponse::Ok().json(list),
        Err(e) => HttpResponse::ServiceUnavailable().body(e),
    }
}

/// POST /mount/connect — load the chosen driver (swapping out the previous
/// one), point it at its port and connect. The choice is saved even when the
/// connection fails, so the next start or "Restart INDI" uses it.
#[post("/mount/connect")]
pub async fn handle_mount_connect(
    payload: web::Json<MountSettings>,
    data: web::Data<AppState>,
) -> impl Responder {
    let mut wanted = payload.into_inner();
    wanted.indi_driver = wanted.indi_driver.trim().to_string();
    wanted.indi_device = wanted.indi_device.trim().to_string();
    if let Err(e) = validate_driver_name(&wanted.indi_driver) {
        return HttpResponse::BadRequest().body(e);
    }
    if data.is_running.load(Ordering::Relaxed) {
        return HttpResponse::Conflict().body("A slew or a sequence is running. Stop it first.");
    }

    // Hold the client slot for the whole swap so no command reaches a half-loaded driver.
    let mut client_slot = data.indi_client.write().await;
    if let Some(old) = client_slot.take() {
        let _ = disconnect_mount(&old).await;
    }

    let previous = data.mount_settings.read().await.indi_driver.clone();
    if previous != wanted.indi_driver {
        let camera_driver = data.active_indi_camera_driver.lock().await.clone();
        if !previous.is_empty() && camera_driver.as_deref() != Some(previous.as_str()) {
            let _ = fifo_stop_driver_unchecked(&data.indi_fifo_path, &previous).await;
        }
        if let Err(e) = fifo_start_driver(&data.indi_fifo_path, &wanted.indi_driver).await {
            return HttpResponse::InternalServerError().body(format!("Could not load {}: {e}", wanted.indi_driver));
        }
        mount_config::set_active_mount_driver(&wanted.indi_driver);
        let _ = data.event_sender.send(format!("Loaded mount driver {}.", wanted.indi_driver));
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    }

    let location = site(&data).await;
    let result = connect_mount(&mut wanted, location, data.event_sender.clone()).await;
    mount_config::save_mount_config(&wanted);
    *data.mount_settings.write().await = wanted;
    match result {
        Ok(client) => {
            let msg = format!("Mount connected ({}).", client.device_name());
            println!("{msg}");
            let _ = data.event_sender.send(msg.clone());
            *client_slot = Some(client);
            HttpResponse::Ok().body(msg)
        }
        Err(e) => {
            let msg = format!("Mount did not connect: {e}");
            eprintln!("{msg}");
            let _ = data.event_sender.send(msg.clone());
            HttpResponse::InternalServerError().body(msg)
        }
    }
}

/// POST /mount/disconnect — disconnect the mount only (the camera stays).
#[post("/mount/disconnect")]
pub async fn handle_mount_disconnect(data: web::Data<AppState>) -> impl Responder {
    if data.is_running.load(Ordering::Relaxed) {
        return HttpResponse::Conflict().body("A slew or a sequence is running. Stop it first.");
    }
    match data.indi_client.write().await.take() {
        Some(client) => {
            let _ = disconnect_mount(&client).await;
            let _ = data.event_sender.send("Mount disconnected.".to_string());
            HttpResponse::Ok().body("Mount disconnected.")
        }
        None => HttpResponse::Ok().body("Mount was not connected."),
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_dms, parse_hms};

    #[test]
    fn parse_hms_valid_and_bounds() {
        assert!((parse_hms("0:00:00").unwrap() - 0.0).abs() < 1e-12);
        assert!((parse_hms(" 12:30:00 ").unwrap() - 12.5).abs() < 1e-12);
        assert!((parse_hms("23:59:59.9").unwrap() - (23.0 + 59.0 / 60.0 + 59.9 / 3600.0)).abs() < 1e-9);
        assert!((parse_hms("24:00:00").unwrap() - 24.0).abs() < 1e-12);

        assert!(parse_hms("24:00:01").is_none());
        assert!(parse_hms("-1:00:00").is_none());
        assert!(parse_hms("-0:10:00").is_none());
        assert!(parse_hms("12:60:00").is_none());
        assert!(parse_hms("12:00:60").is_none());
        assert!(parse_hms("12:-5:00").is_none());
        assert!(parse_hms("12:34").is_none());
        assert!(parse_hms("12:30:00:00").is_none());
        assert!(parse_hms("abc:00:00").is_none());
        assert!(parse_hms("").is_none());
    }

    #[test]
    fn parse_dms_preserves_signs_and_bounds() {
        assert!((parse_dms("0:00:00").unwrap() - 0.0).abs() < 1e-12);
        assert!((parse_dms("+0:30:00").unwrap() - 0.5).abs() < 1e-12);
        assert!((parse_dms("-0:30:00").unwrap() - (-0.5)).abs() < 1e-12);
        assert!((parse_dms("-0:00:01").unwrap() - (-1.0 / 3600.0)).abs() < 1e-12);
        assert!((parse_dms("-5:20:24.78").unwrap() - (-5.340216666666667)).abs() < 1e-9);
        assert!((parse_dms("90:00:00").unwrap() - 90.0).abs() < 1e-12);
        assert!((parse_dms("-90:00:00").unwrap() - (-90.0)).abs() < 1e-12);

        assert!(parse_dms("90:00:01").is_none());
        assert!(parse_dms("-90:00:01").is_none());
        assert!(parse_dms("-91:00:00").is_none());
        assert!(parse_dms("10:60:00").is_none());
        assert!(parse_dms("10:00:60").is_none());
        assert!(parse_dms("10:-5:00").is_none());
        assert!(parse_dms("abc:0:0").is_none());
        assert!(parse_dms("12:34").is_none());
        assert!(parse_dms("").is_none());
    }
}
