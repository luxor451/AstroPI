use actix_web::{get, post, web, HttpResponse, Responder};
use serde::{Deserialize, Deserializer};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use crate::astrometry_solver::raw_to_jpeg_fast;
use crate::camera::{connect_from_settings, save_camera_config};
use crate::indi_camera::{
    discover_indi_camera_drivers, fifo_start_driver, fifo_stop_driver, list_indi_ccd_devices,
    validate_driver_name, CameraCapabilities, CaptureRequest, FrameType, CORE_INDI_DRIVERS,
};
use crate::phd2_config;
use crate::state::AppState;

const PREVIEW_MAX_PX: u32 = 1920;
const PREVIEW_JPEG_QUALITY: u8 = 82;

/// Resize a JPEG file in-place to fit within `max_side`×`max_side`, re-encoding at `quality`.
/// Silently no-ops on any error — it is a best-effort preview optimisation.
fn resize_jpeg_inplace(path: &Path, max_side: u32, quality: u8) {
    let img = match image::open(path) {
        Ok(i) => i,
        Err(_) => return,
    };
    if img.width() <= max_side && img.height() <= max_side {
        return;
    }
    let resized = img.resize(max_side, max_side, image::imageops::FilterType::Triangle);
    if let Ok(mut file) = std::fs::File::create(path) {
        let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut file, quality);
        let _ = resized.write_with_encoder(encoder);
    }
}

/// Deserialize an optional nullable field so omitted (`None`) preserves prior state
/// while explicit `null` (`Some(None)`) clears it.
fn deserialize_double_option<'de, T, D>(de: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Option::<T>::deserialize(de).map(Some)
}

#[derive(Deserialize)]
pub struct TakepreviewPayload {
    pub exposure: String,
    #[serde(default)]
    pub aperture: String,
    #[serde(default)]
    pub iso: String,
    pub gain: Option<f64>,
    pub offset: Option<f64>,
    pub binning: Option<u8>,
}

#[derive(Deserialize)]
pub struct StartLivefeedPayload {
    /// Exposure time in seconds. Defaults to `camera_settings.platesolving_exposure`.
    pub exposure: Option<f64>,
    /// ISO value. Defaults to `camera_settings.iso`.
    pub iso: Option<u64>,
    pub gain: Option<f64>,
    pub offset: Option<f64>,
    pub binning: Option<u8>,
}

#[derive(Deserialize)]
pub struct CameraSettingsPayload {
    pub iso: String,
    pub platesolving_exposure: String,
    pub pixel_size_micron: Option<String>,
    pub focal_length_mm: Option<String>,
    pub bitdepth: Option<String>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub gain: Option<Option<f64>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub offset: Option<Option<f64>>,
    pub binning: Option<u8>,
    pub backend: Option<String>,
    pub indi_driver: Option<String>,
    pub indi_device: Option<String>,
    pub indi_host: Option<String>,
    pub indi_port: Option<u16>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub target_temp_c: Option<Option<f64>>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct ConnectCameraPayload {
    pub backend: Option<String>,
    pub indi_driver: Option<String>,
    pub indi_device: Option<String>,
    pub indi_host: Option<String>,
    pub indi_port: Option<u16>,
}

#[derive(Deserialize)]
pub struct IndiDevicesQuery {
    pub host: Option<String>,
    pub port: Option<u16>,
}

#[derive(Deserialize)]
pub struct StartDriverPayload {
    pub driver: String,
}

#[derive(Deserialize)]
pub struct CoolerPayload {
    pub enabled: bool,
    pub target_temp_c: Option<f64>,
}

#[post("/take_preview")]
pub async fn take_preview(
    data: web::Data<AppState>,
    payload: web::Json<TakepreviewPayload>,
) -> impl Responder {
    println!("Received preview command");

    let saved = data.camera_settings.lock().await.clone();
    let iso = payload.iso.parse::<u64>().unwrap_or(saved.iso);
    let gain = payload.gain.or(saved.gain);
    let offset = payload.offset.or(saved.offset);
    let binning = payload.binning.unwrap_or(saved.binning).max(1);

    let camera_opt = data.camera.lock().await;
    let camera = match camera_opt.as_ref() {
        Some(c) => c,
        None => return HttpResponse::InternalServerError().body("Camera not connected"),
    };

    let exposure_seconds = payload.exposure.parse::<f64>().unwrap_or(5.0);
    let aperture_str = payload.aperture.trim().replace("f/", "");
    let aperture = if aperture_str.is_empty() {
        None
    } else {
        aperture_str.parse::<f64>().ok()
    };

    println!(
        "Preview params: ISO={}, gain={:?}, offset={:?}, bin={}x{}, exposure={}s, aperture={:?}",
        iso, gain, offset, binning, binning, exposure_seconds, aperture
    );
    let _ = data.event_sender.send(format!(
        "Preview params: exposure={}s{}",
        exposure_seconds,
        gain.map(|g| format!(", gain={g}"))
            .unwrap_or_else(|| format!(", ISO={iso}"))
    ));

    let preview_dir = crate::sim::storage("previews");
    if !preview_dir.exists() {
        if let Err(e) = std::fs::create_dir_all(&preview_dir) {
            eprintln!("Failed to create preview directory: {}", e);
            return HttpResponse::InternalServerError()
                .body(format!("Failed to create directory: {}", e));
        }
    }

    let req = CaptureRequest {
        exposure_seconds,
        iso,
        aperture,
        gain,
        offset,
        binning,
        frame_type: FrameType::Light,
    };

    match camera.take_photo(&req, &preview_dir, None).await {
        Ok(path) => {
            let jpg_path = path.with_extension("jpg");
            let path_for_conv = path.clone();
            let jpg_for_conv = jpg_path.clone();
            let conv_res = tokio::task::spawn_blocking(move || {
                let sensor_width = raw_to_jpeg_fast(&path_for_conv, &jpg_for_conv)?;
                resize_jpeg_inplace(&jpg_for_conv, PREVIEW_MAX_PX, PREVIEW_JPEG_QUALITY);
                let jpeg_w = image::image_dimensions(&jpg_for_conv)
                    .map(|(w, _)| w)
                    .unwrap_or(sensor_width);
                Ok::<(u32, u32), String>((sensor_width, jpeg_w))
            })
            .await;

            match conv_res {
                Err(e) => {
                    std::fs::remove_file(&path).ok();
                    HttpResponse::InternalServerError()
                        .body(format!("Conversion task failed: {}", e))
                }
                Ok(Err(e)) => {
                    eprintln!("Failed to convert preview: {}", e);
                    let _ = data
                        .event_sender
                        .send(format!("Failed to convert preview: {}", e));
                    std::fs::remove_file(&path).ok();
                    HttpResponse::InternalServerError().body(format!("Conversion failed: {}", e))
                }
                Ok(Ok((sensor_width, jpeg_w))) => {
                    let scale_factor = if sensor_width > 0 && jpeg_w > 0 {
                        sensor_width as f64 / jpeg_w as f64
                    } else {
                        1.0
                    };

                    println!(
                        "Preview saved at: {} (sensor_w={sensor_width}px → scale_factor={scale_factor:.2})",
                        jpg_path.display()
                    );
                    let _ = data
                        .event_sender
                        .send(format!("Preview saved at: {}", jpg_path.display()));

                    if let Err(e) = std::fs::copy(&jpg_path, "imgs/snap_latest.jpg") {
                        eprintln!("Failed to copy snap preview to imgs/: {}", e);
                    }
                    let _ = std::fs::write(
                        "imgs/snap_latest.jpg.scale_factor",
                        scale_factor.to_string(),
                    );
                    std::fs::remove_file(&jpg_path).ok();

                    // Keep the RAW/FITS for plate-solving. Delete any previous snap file first.
                    if let Ok(prev) = std::fs::read_to_string("imgs/snap_latest.raw_path") {
                        let prev = PathBuf::from(prev.trim());
                        if prev != path {
                            std::fs::remove_file(&prev).ok();
                        }
                    }
                    let _ = std::fs::write(
                        "imgs/snap_latest.raw_path",
                        path.to_string_lossy().as_ref(),
                    );

                    HttpResponse::Ok().body("preview_ready")
                }
            }
        }
        Err(e) => {
            eprintln!("Preview failed: {}", e);
            let _ = data.event_sender.send(format!("Preview failed: {}", e));
            HttpResponse::InternalServerError().body(format!("Preview failed: {}", e))
        }
    }
}

#[post("/start_livefeed")]
pub async fn start_livefeed(
    data: web::Data<AppState>,
    payload: web::Json<StartLivefeedPayload>,
) -> impl Responder {
    if data.is_running.load(Ordering::Relaxed) {
        return HttpResponse::Conflict().body("Already running (sequence or livefeed active)");
    }

    let cam_settings = data.camera_settings.lock().await.clone();
    let exposure = payload
        .exposure
        .unwrap_or(cam_settings.platesolving_exposure);
    let iso = payload.iso.unwrap_or(cam_settings.iso);
    let gain = payload.gain.or(cam_settings.gain);
    let offset = payload.offset.or(cam_settings.offset);
    let binning = payload.binning.unwrap_or(cam_settings.binning).max(1);

    {
        let guard = data.camera.lock().await;
        if guard.is_none() {
            return HttpResponse::BadRequest().body("Camera not connected");
        }
    }

    data.is_running.store(true, Ordering::Relaxed);
    let _ = data
        .event_sender
        .send(format!("Livefeed started ({:.1}s exposure)...", exposure));

    let data_clone = data.clone();
    tokio::spawn(async move {
        let livefeed_dir = PathBuf::from("imgs/livefeed");

        loop {
            if !data_clone.is_running.load(Ordering::Relaxed) {
                break;
            }

            let req = CaptureRequest {
                exposure_seconds: exposure,
                iso,
                aperture: None,
                gain,
                offset,
                binning,
                frame_type: FrameType::Light,
            };

            let result = {
                let guard = data_clone.camera.lock().await;
                match guard.as_ref() {
                    None => Err("Camera disconnected".to_string()),
                    Some(camera) => camera
                        .take_photo(&req, &livefeed_dir, Some(&data_clone.is_running))
                        .await,
                }
            };

            match result {
                Ok(path) => {
                    let path_bg = path.clone();
                    let ok = tokio::task::spawn_blocking(move || {
                        let preview = PathBuf::from("imgs/sequence_latest.jpg");
                        let res = raw_to_jpeg_fast(&path_bg, &preview).is_ok();
                        if res {
                            resize_jpeg_inplace(&preview, PREVIEW_MAX_PX, PREVIEW_JPEG_QUALITY);
                        }
                        std::fs::remove_file(&path_bg).ok();
                        res
                    })
                    .await
                    .unwrap_or(false);

                    if ok {
                        let _ = data_clone.event_sender.send("SEQ_IMAGE_READY".to_string());
                    }
                }
                Err(e) => {
                    if !e.to_lowercase().contains("cancel") && !e.to_lowercase().contains("abort") {
                        eprintln!("Livefeed error: {}", e);
                        let _ = data_clone
                            .event_sender
                            .send(format!("Livefeed error: {}", e));
                    }
                    break;
                }
            }
        }

        data_clone.is_running.store(false, Ordering::Relaxed);
        let _ = data_clone
            .event_sender
            .send("Livefeed stopped.".to_string());
    });

    HttpResponse::Ok().body("Livefeed started")
}

#[post("/update_camera_settings")]
pub async fn handle_update_camera_settings(
    payload: web::Json<CameraSettingsPayload>,
    data: web::Data<AppState>,
) -> impl Responder {
    let mut settings = data.camera_settings.lock().await;

    settings.iso = payload.iso.parse().unwrap_or(settings.iso);
    settings.platesolving_exposure = payload
        .platesolving_exposure
        .parse()
        .unwrap_or(settings.platesolving_exposure);

    if let Some(ref v) = payload.pixel_size_micron {
        settings.pixel_size_micron = v.parse().unwrap_or(settings.pixel_size_micron);
    }
    if let Some(ref v) = payload.focal_length_mm {
        settings.focal_length_mm = v.parse().unwrap_or(settings.focal_length_mm);
    }
    if let Some(ref v) = payload.bitdepth {
        settings.bitdepth = v.parse().unwrap_or(settings.bitdepth);
    }
    if let Some(g_opt) = payload.gain {
        settings.gain = g_opt;
    }
    if let Some(o_opt) = payload.offset {
        settings.offset = o_opt;
    }
    if let Some(b) = payload.binning {
        settings.binning = b.max(1);
    }
    if let Some(ref b) = payload.backend {
        settings.backend = b.clone();
    }
    if let Some(ref d) = payload.indi_driver {
        settings.indi_driver = d.clone();
    }
    if let Some(ref dev) = payload.indi_device {
        settings.indi_device = dev.clone();
    }
    if let Some(ref h) = payload.indi_host {
        settings.indi_host = h.clone();
    }
    if let Some(p) = payload.indi_port {
        settings.indi_port = p;
    }
    if let Some(t_opt) = payload.target_temp_c {
        settings.target_temp_c = t_opt;
    }

    crate::sim::set_optics(settings.focal_length_mm, settings.pixel_size_micron);

    let snapshot = settings.clone();
    save_camera_config(&snapshot);
    drop(settings);

    // Push live gain/offset/binning to INDI camera if connected.
    if let Some(icam) = data.active_indi_camera.read().await.as_ref() {
        if let Some(g) = snapshot.gain {
            let _ = icam.set_gain(g).await;
        }
        if let Some(o) = snapshot.offset {
            let _ = icam.set_offset(o).await;
        }
        let _ = icam.set_binning(snapshot.binning).await;
    }

    println!(
        "Updated settings: backend={}, ISO={}, gain={:?}, offset={:?}, bin={}x{}, Plate Expose={}, Pixel Size={}μm, Focal Length={}mm, Bitdepth={}",
        snapshot.backend,
        snapshot.iso,
        snapshot.gain,
        snapshot.offset,
        snapshot.binning,
        snapshot.binning,
        snapshot.platesolving_exposure,
        snapshot.pixel_size_micron,
        snapshot.focal_length_mm,
        snapshot.bitdepth
    );
    let _ = data.event_sender.send(format!(
        "Camera settings updated: ISO={}, Plate Expose={}, Pixel Size={}μm, Focal Length={}mm, Bitdepth={}",
        snapshot.iso, snapshot.platesolving_exposure,
        snapshot.pixel_size_micron, snapshot.focal_length_mm, snapshot.bitdepth
    ));

    HttpResponse::Ok().body("Settings updated successfully")
}

#[post("/connect_camera")]
pub async fn handle_connect_camera(
    data: web::Data<AppState>,
    payload: Option<web::Json<ConnectCameraPayload>>,
) -> impl Responder {
    println!("Received Connect Camera request");
    let _ = data
        .event_sender
        .send("Received Connect Camera request".to_string());

    let p = payload.map(|j| j.into_inner()).unwrap_or_default();
    let explicit_switch =
        p.backend.is_some() || p.indi_driver.is_some() || p.indi_device.is_some();

    let mut settings_snapshot = {
        let mut settings = data.camera_settings.lock().await;
        if let Some(ref b) = p.backend {
            settings.backend = b.trim().to_string();
        }
        if let Some(ref d) = p.indi_driver {
            settings.indi_driver = d.trim().to_string();
        }
        if let Some(ref dev) = p.indi_device {
            settings.indi_device = dev.trim().to_string();
        }
        if let Some(ref h) = p.indi_host {
            if !h.trim().is_empty() {
                settings.indi_host = h.trim().to_string();
            }
        }
        if let Some(port) = p.indi_port {
            if port > 0 {
                settings.indi_port = port;
            }
        }
        settings.clone()
    };

    let mut camera_opt = data.camera.lock().await;
    if camera_opt.is_some() {
        if !explicit_switch {
            let _ = data
                .event_sender
                .send("Camera already connected.".to_string());
            return HttpResponse::Ok().body("Camera already connected");
        }
        if let Some(old_cam) = camera_opt.take() {
            old_cam.disconnect().await;
        }
        *data.active_indi_camera.write().await = None;
        let mut drv_guard = data.active_indi_camera_driver.lock().await;
        if let Some(old_drv) = drv_guard.take() {
            if old_drv != settings_snapshot.indi_driver
                && !CORE_INDI_DRIVERS.contains(&old_drv.as_str())
            {
                let _ = fifo_stop_driver(&data.indi_fifo_path, &old_drv).await;
            } else if old_drv == settings_snapshot.indi_driver {
                *drv_guard = Some(old_drv);
            }
        }
    }

    let guide_cam = tokio::task::spawn_blocking(|| phd2_config::read_phd2_profile().indi_camera)
        .await
        .ok();
    let mut active_drv = data.active_indi_camera_driver.lock().await;

    match connect_from_settings(
        &mut settings_snapshot,
        &data.indi_fifo_path,
        &mut active_drv,
        guide_cam.as_deref(),
        Some(data.event_sender.clone()),
    )
    .await
    {
        Ok(cam) => {
            let backend = cam.backend_name().to_string();
            let model = settings_snapshot.camera_model.clone();
            *data.active_indi_camera.write().await = cam.as_indi().cloned();
            {
                let mut settings = data.camera_settings.lock().await;
                *settings = settings_snapshot.clone();
            }
            save_camera_config(&settings_snapshot);
            *camera_opt = Some(cam);
            println!(
                "Camera connected successfully (backend: {}, model: {}).",
                backend, model
            );
            let _ = data.event_sender.send(format!(
                "Camera connected successfully ({}: {}).",
                backend, model
            ));
            HttpResponse::Ok().body("Camera connected successfully")
        }
        Err(e) => {
            eprintln!("Failed to connect to camera: {}", e);
            let _ = data
                .event_sender
                .send(format!("Failed to connect to camera: {}", e));
            HttpResponse::InternalServerError().body(format!("Failed to connect to camera: {}", e))
        }
    }
}

#[post("/disconnect_camera")]
pub async fn handle_disconnect_camera(data: web::Data<AppState>) -> impl Responder {
    let mut cam_opt = data.camera.lock().await;
    if let Some(cam) = cam_opt.take() {
        cam.disconnect().await;
    }
    *data.active_indi_camera.write().await = None;
    if let Some(drv) = data.active_indi_camera_driver.lock().await.take() {
        if !CORE_INDI_DRIVERS.contains(&drv.as_str()) {
            let _ = fifo_stop_driver(&data.indi_fifo_path, &drv).await;
        }
    }
    let _ = data.event_sender.send("Camera disconnected.".to_string());
    println!("Camera disconnected.");
    HttpResponse::Ok().body("Camera disconnected")
}

#[get("/sequence_preview")]
pub async fn get_sequence_preview() -> impl Responder {
    let path = PathBuf::from("imgs/sequence_latest.jpg");
    match std::fs::read(&path) {
        Ok(bytes) => HttpResponse::Ok()
            .content_type("image/jpeg")
            .insert_header(("Cache-Control", "no-store"))
            .body(bytes),
        Err(_) => HttpResponse::NotFound().body("No sequence preview available"),
    }
}

#[get("/snap_preview")]
pub async fn get_snap_preview() -> impl Responder {
    let path = PathBuf::from("imgs/snap_latest.jpg");
    match std::fs::read(&path) {
        Ok(bytes) => HttpResponse::Ok()
            .content_type("image/jpeg")
            .insert_header(("Cache-Control", "no-store"))
            .body(bytes),
        Err(_) => HttpResponse::NotFound().body("No snap preview available"),
    }
}

#[get("/camera/drivers")]
pub async fn list_camera_drivers() -> impl Responder {
    match tokio::task::spawn_blocking(discover_indi_camera_drivers).await {
        Ok(list) => HttpResponse::Ok().json(list),
        Err(e) => HttpResponse::InternalServerError().body(format!("Driver scan failed: {e}")),
    }
}

#[get("/camera/indi_devices")]
pub async fn list_indi_camera_devices(
    data: web::Data<AppState>,
    query: web::Query<IndiDevicesQuery>,
) -> impl Responder {
    let (def_host, def_port) = {
        let s = data.camera_settings.lock().await;
        (s.indi_host.clone(), s.indi_port)
    };
    let host = query
        .host
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(if def_host.is_empty() { "localhost" } else { &def_host })
        .to_string();
    let port = query.port.filter(|&p| p > 0).unwrap_or(if def_port == 0 { 7624 } else { def_port });

    let guide_cam = tokio::task::spawn_blocking(|| phd2_config::read_phd2_profile().indi_camera)
        .await
        .ok();

    match list_indi_ccd_devices(&host, port, guide_cam.as_deref()).await {
        Ok(devs) => HttpResponse::Ok().json(devs),
        Err(e) => HttpResponse::InternalServerError().body(e),
    }
}

#[post("/camera/start_driver")]
pub async fn handle_start_camera_driver(
    data: web::Data<AppState>,
    payload: web::Json<StartDriverPayload>,
) -> impl Responder {
    let driver = payload.driver.trim().to_string();
    if let Err(e) = validate_driver_name(&driver) {
        return HttpResponse::BadRequest().body(e);
    }

    {
        let mut drv_guard = data.active_indi_camera_driver.lock().await;
        if let Some(prev) = drv_guard.take() {
            if prev != driver && !CORE_INDI_DRIVERS.contains(&prev.as_str()) {
                let _ = fifo_stop_driver(&data.indi_fifo_path, &prev).await;
            }
        }
        if let Err(e) = fifo_start_driver(&data.indi_fifo_path, &driver).await {
            return HttpResponse::InternalServerError().body(e);
        }
        if !CORE_INDI_DRIVERS.contains(&driver.as_str()) {
            *drv_guard = Some(driver.clone());
        }
    }

    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;

    let (host, port) = {
        let s = data.camera_settings.lock().await;
        (
            if s.indi_host.trim().is_empty() {
                "localhost".to_string()
            } else {
                s.indi_host.clone()
            },
            if s.indi_port == 0 { 7624 } else { s.indi_port },
        )
    };
    let guide_cam = tokio::task::spawn_blocking(|| phd2_config::read_phd2_profile().indi_camera)
        .await
        .ok();

    match list_indi_ccd_devices(&host, port, guide_cam.as_deref()).await {
        Ok(devs) => HttpResponse::Ok().json(devs),
        Err(e) => HttpResponse::InternalServerError().body(e),
    }
}

#[get("/camera/info")]
pub async fn get_camera_info(data: web::Data<AppState>) -> impl Responder {
    if let Some(icam) = data.active_indi_camera.read().await.as_ref() {
        let mut caps = icam.capabilities().await;
        let saved_target = data.camera_settings.lock().await.target_temp_c;
        caps.target_temp_c = saved_target;
        return HttpResponse::Ok().json(caps);
    }

    if let Ok(guard) = data.camera.try_lock() {
        if let Some(cam) = guard.as_ref() {
            let caps = cam.capabilities().await;
            return HttpResponse::Ok().json(caps);
        } else {
            return HttpResponse::Ok().json(CameraCapabilities {
                connected: false,
                backend: "none".to_string(),
                binning: 1,
                max_binning: 1,
                ..Default::default()
            });
        }
    }

    // DSLR busy during capture — avoid waiting on camera lock.
    let s = data.camera_settings.lock().await;
    HttpResponse::Ok().json(CameraCapabilities {
        connected: true,
        backend: "gphoto2".to_string(),
        model: s.camera_model.clone(),
        has_iso: true,
        binning: 1,
        max_binning: 1,
        ..Default::default()
    })
}

#[post("/camera/cooler")]
pub async fn handle_camera_cooler(
    data: web::Data<AppState>,
    payload: web::Json<CoolerPayload>,
) -> impl Responder {
    let Some(icam) = data.active_indi_camera.read().await.clone() else {
        return HttpResponse::BadRequest()
            .body("Cooling requires a connected INDI astro camera");
    };

    match icam.set_cooling(payload.enabled, payload.target_temp_c).await {
        Ok(()) => {
            if let Some(t) = payload.target_temp_c {
                let mut s = data.camera_settings.lock().await;
                s.target_temp_c = Some(t);
                save_camera_config(&s);
            }
            let msg = if payload.enabled {
                format!(
                    "Camera cooler ON{}",
                    payload
                        .target_temp_c
                        .map(|t| format!(" (target {t:.1}°C)"))
                        .unwrap_or_default()
                )
            } else {
                "Camera cooler OFF".to_string()
            };
            let _ = data.event_sender.send(msg.clone());
            HttpResponse::Ok().body(msg)
        }
        Err(e) => HttpResponse::InternalServerError().body(e),
    }
}
