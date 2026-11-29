//! Unified camera abstraction supporting both USB DSLR/mirrorless (`gphoto2`)
//! and astronomical cameras via INDI (`IndiCamera`), plus persistent camera settings.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use tokio::sync::broadcast;

use camera_control::CameraController;

use crate::indi_camera::{
    fifo_start_driver, fifo_stop_driver, list_indi_ccd_devices, CameraCapabilities,
    CaptureRequest, IndiCamera, CORE_INDI_DRIVERS,
};
use crate::sim::{self, SimCamera};
use crate::state::CameraGlobalSettings;

pub enum AstroCamera {
    Dslr(CameraController),
    Indi(IndiCamera),
    /// Sky-survey simulator (`ASTROPI_SIM=1`); behaves like a DSLR writing raws.
    Sim(SimCamera),
}

impl AstroCamera {
    pub fn backend_name(&self) -> &'static str {
        match self {
            AstroCamera::Dslr(_) => "gphoto2",
            AstroCamera::Indi(_) => "indi",
            AstroCamera::Sim(_) => "sim",
        }
    }

    #[allow(dead_code)]
    pub async fn model(&self) -> String {
        match self {
            AstroCamera::Dslr(c) => c.model().await,
            AstroCamera::Indi(c) => c.device_name().to_string(),
            AstroCamera::Sim(c) => c.model(),
        }
    }

    pub async fn capabilities(&self) -> CameraCapabilities {
        match self {
            AstroCamera::Dslr(c) => {
                let model = c.model().await;
                let iso_options = c.get_iso_options().await.unwrap_or_default();
                CameraCapabilities {
                    connected: true,
                    backend: "gphoto2".to_string(),
                    model,
                    has_iso: true,
                    iso_options,
                    binning: 1,
                    max_binning: 1,
                    ..Default::default()
                }
            }
            AstroCamera::Indi(c) => c.capabilities().await,
            AstroCamera::Sim(c) => CameraCapabilities {
                connected: true,
                backend: "sim".to_string(),
                model: c.model(),
                sensor_width: Some(c.sensor().0),
                sensor_height: Some(c.sensor().1),
                pixel_size_um: Some(sim::pixel_size_um()),
                bit_depth: Some(14),
                is_color: Some(true),
                bayer_pattern: Some("RGGB".to_string()),
                has_iso: true,
                iso_options: vec![100, 200, 400, 800, 1600, 3200, 6400],
                binning: 1,
                max_binning: 1,
                ..Default::default()
            },
        }
    }

    pub async fn take_photo(
        &self,
        req: &CaptureRequest,
        save_path: &Path,
        cancel_flag: Option<&AtomicBool>,
    ) -> Result<PathBuf, String> {
        match self {
            AstroCamera::Dslr(c) => c
                .take_photo(
                    req.iso,
                    req.aperture,
                    req.exposure_seconds,
                    save_path,
                    cancel_flag,
                )
                .await
                .map_err(|e| e.to_string()),
            AstroCamera::Indi(c) => c.take_photo(req, save_path, cancel_flag).await,
            AstroCamera::Sim(c) => {
                c.take_photo(req.iso, req.aperture, req.exposure_seconds, save_path, cancel_flag)
                    .await
            }
        }
    }

    pub fn as_indi(&self) -> Option<&IndiCamera> {
        match self {
            AstroCamera::Indi(c) => Some(c),
            AstroCamera::Dslr(_) | AstroCamera::Sim(_) => None,
        }
    }

    pub async fn disconnect(self) {
        if let AstroCamera::Indi(c) = self {
            let _ = c.disconnect().await;
        }
    }
}

pub fn camera_config_path() -> PathBuf {
    if let Ok(p) = std::env::var("ASTROPI_CAMERA_CONFIG") {
        let trimmed = p.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    if sim::enabled() {
        // Keep the simulator's settings away from the real rig's config.
        return sim::storage("camera_config.json");
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join(".astropi_camera_config.json")
}

pub fn load_camera_config() -> CameraGlobalSettings {
    let path = camera_config_path();
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return CameraGlobalSettings::default();
    };
    serde_json::from_str::<CameraGlobalSettings>(&raw).unwrap_or_default()
}

pub fn save_camera_config(settings: &CameraGlobalSettings) {
    let path = camera_config_path();
    let Ok(json) = serde_json::to_string_pretty(settings) else {
        return;
    };
    let tmp = path.with_extension("json.tmp");
    if let Err(e) = std::fs::write(&tmp, json.as_bytes()) {
        eprintln!("Failed to write camera config {}: {e}", tmp.display());
        return;
    }
    if let Err(e) = std::fs::rename(&tmp, &path) {
        eprintln!("Failed to persist camera config {}: {e}", path.display());
        let _ = std::fs::remove_file(&tmp);
    }
}

fn is_local_host(host: &str) -> bool {
    let h = host.trim();
    h.is_empty() || h.eq_ignore_ascii_case("localhost") || h == "127.0.0.1" || h == "::1"
}

async fn connect_indi_from_settings(
    settings: &mut CameraGlobalSettings,
    fifo_path: &Path,
    active_driver_slot: &mut Option<String>,
    guide_camera_name: Option<&str>,
    sender: Option<broadcast::Sender<String>>,
) -> Result<AstroCamera, String> {
    let host = if settings.indi_host.trim().is_empty() {
        "localhost"
    } else {
        settings.indi_host.trim()
    };
    let port = if settings.indi_port == 0 {
        7624
    } else {
        settings.indi_port
    };
    let drv = settings.indi_driver.trim().to_string();

    if is_local_host(host) && !drv.is_empty() {
        let already_loaded = active_driver_slot.as_deref() == Some(drv.as_str());
        if !already_loaded {
            if let Some(prev_drv) = active_driver_slot.take() {
                if !CORE_INDI_DRIVERS.contains(&prev_drv.as_str()) {
                    let _ = fifo_stop_driver(fifo_path, &prev_drv).await;
                }
            }
            if let Err(e) = fifo_start_driver(fifo_path, &drv).await {
                eprintln!("[camera] FIFO start warning for '{drv}': {e}");
            } else {
                if !CORE_INDI_DRIVERS.contains(&drv.as_str()) {
                    *active_driver_slot = Some(drv.clone());
                }
                tokio::time::sleep(Duration::from_millis(1500)).await;
            }
        }
    }

    let preferred = if settings.indi_device.trim().is_empty() {
        None
    } else {
        Some(settings.indi_device.trim())
    };
    let drv_hint = if drv.is_empty() {
        None
    } else {
        Some(drv.as_str())
    };

    let indi_cam = IndiCamera::connect(
        host,
        port,
        preferred,
        guide_camera_name,
        drv_hint,
        sender,
    )
    .await?;

    let caps = indi_cam.capabilities().await;
    settings.camera_model = caps.model.replace(' ', "_");
    settings.indi_device = indi_cam.device_name().to_string();
    if settings.indi_driver.trim().is_empty() {
        if let Some(ref d) = caps.indi_driver {
            settings.indi_driver = d.clone();
        }
    }
    if let Some(px) = caps.pixel_size_um {
        if px > 0.0 {
            settings.pixel_size_micron = px;
        }
    }
    if let Some(bd) = caps.bit_depth {
        if bd > 0 {
            settings.bitdepth = bd;
        }
    }

    // Apply saved gain / offset / binning best-effort.
    if let Some(g) = settings.gain {
        let _ = indi_cam.set_gain(g).await;
    }
    if let Some(o) = settings.offset {
        let _ = indi_cam.set_offset(o).await;
    }
    if settings.binning > 1 {
        let _ = indi_cam.set_binning(settings.binning).await;
    }

    Ok(AstroCamera::Indi(indi_cam))
}

pub async fn connect_from_settings(
    settings: &mut CameraGlobalSettings,
    fifo_path: &Path,
    active_driver_slot: &mut Option<String>,
    guide_camera_name: Option<&str>,
    sender: Option<broadcast::Sender<String>>,
) -> Result<AstroCamera, String> {
    if sim::enabled() {
        let cam = SimCamera::new();
        settings.camera_model = cam.model().replace(' ', "_");
        sim::set_optics(settings.focal_length_mm, settings.pixel_size_micron);
        return Ok(AstroCamera::Sim(cam));
    }
    let mode = settings.backend.trim().to_ascii_lowercase();
    match mode.as_str() {
        "indi" => {
            connect_indi_from_settings(
                settings,
                fifo_path,
                active_driver_slot,
                guide_camera_name,
                sender,
            )
            .await
        }
        "gphoto2" | "dslr" => match CameraController::connect().await {
            Ok(c) => {
                settings.camera_model = c.model().await.replace(' ', "_");
                Ok(AstroCamera::Dslr(c))
            }
            Err(e) => Err(e.to_string()),
        },
        _ => {
            // Auto: prefer USB DSLR if present; otherwise fall back to INDI if configured/detected.
            match CameraController::connect().await {
                Ok(c) => {
                    settings.camera_model = c.model().await.replace(' ', "_");
                    Ok(AstroCamera::Dslr(c))
                }
                Err(dslr_err) => {
                    let has_saved_indi = !settings.indi_driver.trim().is_empty()
                        || !settings.indi_device.trim().is_empty();
                    if has_saved_indi {
                        connect_indi_from_settings(
                            settings,
                            fifo_path,
                            active_driver_slot,
                            guide_camera_name,
                            sender,
                        )
                        .await
                        .map_err(|indi_err| {
                            format!("No DSLR ({dslr_err}) and INDI failed ({indi_err})")
                        })
                    } else {
                        let host = if settings.indi_host.trim().is_empty() {
                            "localhost"
                        } else {
                            settings.indi_host.trim()
                        };
                        let port = if settings.indi_port == 0 {
                            7624
                        } else {
                            settings.indi_port
                        };
                        if let Ok(devs) = list_indi_ccd_devices(host, port, guide_camera_name).await
                        {
                            if devs.iter().any(|d| !d.is_guide_camera) {
                                return connect_indi_from_settings(
                                    settings,
                                    fifo_path,
                                    active_driver_slot,
                                    guide_camera_name,
                                    sender,
                                )
                                .await;
                            }
                        }
                        Err(dslr_err.to_string())
                    }
                }
            }
        }
    }
}
