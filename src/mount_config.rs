//! Which INDI mount driver the backend loads, how it reaches the mount, and the
//! connect sequence. Any INDI telescope driver works (EQMod, Celestron, iOptron,
//! LX200 / OnStep, Sky-Watcher AZ-GTi, the Telescope Simulator, …).
//!
//! Persisted in `~/.astropi_mount_config.json` (`ASTROPI_MOUNT_CONFIG` overrides,
//! sim mode keeps its own file in sim storage), separate from the camera config
//! because `POST /settings` overwrites the camera struct wholesale.

use std::path::PathBuf;
use std::sync::RwLock;
use std::time::{Duration, Instant};

use eqmod_communication::IndiClient;
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast::Sender;

use crate::indi_camera::list_indi_mount_devices;
use crate::sim;

pub const INDI_PORT: u16 = 7624;
pub const DEFAULT_MOUNT_DRIVER: &str = "indi_eqmod_telescope";
const SIM_MOUNT_DRIVER: &str = "indi_simulator_telescope";

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct MountSettings {
    /// INDI driver executable, e.g. `indi_eqmod_telescope`, `indi_celestron_aux`.
    pub indi_driver: String,
    /// Catalog entry picked in the app (one driver serves many mounts), display only.
    pub indi_label: String,
    /// INDI device name, e.g. `EQMod Mount`. Empty = the first mount the driver exposes.
    pub indi_device: String,
    /// `serial`, `tcp`, or empty to keep the driver's own setting.
    pub connection: String,
    /// Serial device, e.g. `/dev/ttyUSB0`. Empty = the driver's saved port.
    pub port: String,
    /// Baud rate. 0 = the driver's saved rate.
    pub baud_rate: u32,
    /// Host of a network mount (OnStep, Wi-Fi adapters) when `connection` is `tcp`.
    pub address: String,
    pub tcp_port: u16,
}

impl Default for MountSettings {
    fn default() -> Self {
        let sim = sim::enabled();
        Self {
            indi_driver: if sim { SIM_MOUNT_DRIVER } else { DEFAULT_MOUNT_DRIVER }.to_string(),
            indi_label: if sim { "Telescope Simulator" } else { "EQMod Mount" }.to_string(),
            indi_device: if sim { sim::SIM_MOUNT_DEVICE.to_string() } else { String::new() },
            connection: String::new(),
            port: String::new(),
            baud_rate: 0,
            address: String::new(),
            tcp_port: 9999,
        }
    }
}

// ── The loaded mount driver (the camera code must not stop it) ─────────────

static ACTIVE_MOUNT_DRIVER: RwLock<String> = RwLock::new(String::new());

pub fn active_mount_driver() -> String {
    ACTIVE_MOUNT_DRIVER.read().unwrap_or_else(|e| e.into_inner()).clone()
}

pub fn set_active_mount_driver(driver: &str) {
    *ACTIVE_MOUNT_DRIVER.write().unwrap_or_else(|e| e.into_inner()) = driver.trim().to_string();
}

// ── Persistence ─────────────────────────────────────────────────────────────

pub fn mount_config_path() -> PathBuf {
    if let Ok(p) = std::env::var("ASTROPI_MOUNT_CONFIG") {
        if !p.trim().is_empty() {
            return PathBuf::from(p.trim());
        }
    }
    if sim::enabled() {
        return sim::storage("mount_config.json");
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join(".astropi_mount_config.json")
}

pub fn load_mount_config() -> MountSettings {
    let mut s: MountSettings = std::fs::read_to_string(mount_config_path())
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();
    if s.indi_driver.trim().is_empty() {
        s.indi_driver = MountSettings::default().indi_driver;
    }
    s
}

pub fn save_mount_config(settings: &MountSettings) {
    let path = mount_config_path();
    let Ok(json) = serde_json::to_string_pretty(settings) else { return };
    let tmp = path.with_extension("json.tmp");
    if let Err(e) = std::fs::write(&tmp, json.as_bytes()) {
        eprintln!("Failed to write mount config {}: {e}", tmp.display());
        return;
    }
    if let Err(e) = std::fs::rename(&tmp, &path) {
        eprintln!("Failed to persist mount config {}: {e}", path.display());
        let _ = std::fs::remove_file(&tmp);
    }
}

// ── Serial ports ────────────────────────────────────────────────────────────

#[derive(Serialize, Clone, Debug)]
pub struct SerialPort {
    /// What to send the driver: the resolved `/dev/ttyX` (INDI truncates long paths).
    pub path: String,
    /// Human label: the `/dev/serial/by-id` name when there is one.
    pub label: String,
}

/// USB serial adapters and USB CDC mounts (`/dev/ttyUSB*`, `/dev/ttyACM*`).
pub fn list_serial_ports() -> Vec<SerialPort> {
    let mut by_id: std::collections::HashMap<String, String> = Default::default();
    if let Ok(entries) = std::fs::read_dir("/dev/serial/by-id") {
        for e in entries.flatten() {
            if let Ok(target) = std::fs::canonicalize(e.path()) {
                by_id.insert(target.to_string_lossy().into_owned(), e.file_name().to_string_lossy().into_owned());
            }
        }
    }
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir("/dev") {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with("ttyUSB") || name.starts_with("ttyACM") {
                let path = format!("/dev/{name}");
                let label = by_id.get(&path).cloned().unwrap_or_else(|| path.clone());
                out.push(SerialPort { path, label });
            }
        }
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

// ── Connect ─────────────────────────────────────────────────────────────────

/// Find the mount device the loaded driver exposes. Drivers define their
/// properties a moment after they start, so this polls for a few seconds.
pub async fn resolve_mount_device(settings: &MountSettings) -> Result<String, String> {
    let wanted = settings.indi_device.trim();
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let devices = list_indi_mount_devices("localhost", INDI_PORT).await.unwrap_or_default();
        if !wanted.is_empty() {
            if devices.iter().any(|d| d.name == wanted) {
                return Ok(wanted.to_string());
            }
        } else if let Some(d) = devices
            .iter()
            .find(|d| d.driver_exec == settings.indi_driver)
            .or_else(|| devices.first())
        {
            return Ok(d.name.clone());
        }
        if Instant::now() >= deadline {
            let found: Vec<&str> = devices.iter().map(|d| d.name.as_str()).collect();
            return Err(if wanted.is_empty() {
                format!("No mount found on INDI. Is the driver '{}' loaded?", settings.indi_driver)
            } else if found.is_empty() {
                format!("Mount '{wanted}' not found on INDI. Is the driver '{}' loaded?", settings.indi_driver)
            } else {
                format!("Mount '{wanted}' not found on INDI (found: {}).", found.join(", "))
            });
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// Resolve the device, point it at its port, connect, unpark, track, and push
/// time (and the site, when known). Writes the resolved device back into `settings`.
pub async fn connect_mount(
    settings: &mut MountSettings,
    location: (f64, f64, f64),
    sender: Sender<String>,
) -> Result<IndiClient, String> {
    let device = resolve_mount_device(settings).await?;
    let client = IndiClient::new("localhost", INDI_PORT, &device, Some(sender))
        .await
        .map_err(|e| e.to_string())?;
    let address = Some((settings.address.as_str(), settings.tcp_port));
    client
        .configure_connection(&settings.connection, &settings.port, settings.baud_rate, address)
        .await
        .map_err(|e| e.to_string())?;
    client.connect().await.map_err(|e| format!("{device}: {e}"))?;

    // Wait for initial properties after connecting.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let (lat, lon, elev) = location;
    // (0, 0) means the app has not sent the site yet; don't overwrite the
    // mount's own (hand controllers keep one).
    let valid = (-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lon) && (-500.0..=9000.0).contains(&elev);
    if valid && (lat != 0.0 || lon != 0.0) {
        client.set_location(lat, lon, elev).await.map_err(|e| e.to_string())?;
    }
    client.set_time_now().await.map_err(|e| e.to_string())?;

    settings.indi_device = device;
    Ok(client)
}
