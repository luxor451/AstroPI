use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use tokio::sync::{broadcast, Mutex, RwLock};

use crate::camera::AstroCamera;
use crate::capture_solve::MeridianFlipConfig;
use crate::indi_camera::IndiCamera;
use crate::phd2_client::Phd2Client;
use astro_pi_plate_solving::CameraConfig;

#[derive(Serialize, Deserialize, Clone)]
pub struct Location {
    pub latitude: f64,
    pub longitude: f64,
    pub elevation: f64,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(default)]
pub struct CameraGlobalSettings {
    pub iso: u64,
    pub platesolving_exposure: f64,
    pub pixel_size_micron: f64,
    pub focal_length_mm: f64,
    pub bitdepth: u16,
    pub camera_model: String,
    pub backend: String,
    pub indi_driver: String,
    pub indi_device: String,
    pub indi_host: String,
    pub indi_port: u16,
    pub gain: Option<f64>,
    pub offset: Option<f64>,
    pub binning: u8,
    pub target_temp_c: Option<f64>,
}

impl Default for CameraGlobalSettings {
    fn default() -> Self {
        Self {
            iso: 1600,
            platesolving_exposure: 2.0,
            pixel_size_micron: 6.0,
            focal_length_mm: 714.0,
            bitdepth: 14,
            camera_model: String::new(),
            backend: "auto".to_string(),
            indi_driver: String::new(),
            indi_device: String::new(),
            indi_host: "localhost".to_string(),
            indi_port: 7624,
            gain: None,
            offset: None,
            binning: 1,
            target_temp_c: None,
        }
    }
}

impl CameraGlobalSettings {
    pub fn to_camera_config(&self) -> CameraConfig {
        CameraConfig {
            pixel_size_micron: self.pixel_size_micron,
            focal_length_mm: self.focal_length_mm,
            bitdepth: self.bitdepth,
        }
    }
}

#[derive(Serialize, Deserialize, Clone)]
pub struct SequenceOptions {
    pub park_after: bool,
    pub shutdown_after: bool,
    pub meridian_flip: bool,
    pub post_meridian_limit_h: String,
    pub subfolder: String,
    /// Recenter every N light frames using closed-loop GoTo. 0 = disabled.
    pub recenter_every: u32,
    pub custom_suffix: String,
}

impl Default for SequenceOptions {
    fn default() -> Self {
        Self {
            park_after: false,
            shutdown_after: false,
            meridian_flip: false,
            post_meridian_limit_h: "0.1".to_string(),
            subfolder: String::new(),
            recenter_every: 0,
            custom_suffix: String::new(),
        }
    }
}

#[derive(Serialize, Deserialize, Clone)]
pub struct SequenceItemBackend {
    pub id: String,
    #[serde(rename = "type")]
    pub item_type: String,
    pub exposure: String,
    pub count: String,
    #[serde(rename = "targetName")]
    pub target_name: String,
    #[serde(rename = "targetRaDeg")]
    pub target_ra_deg: f64,
    #[serde(rename = "targetDecDeg")]
    pub target_dec_deg: f64,
    #[serde(rename = "skipGoto")]
    pub skip_goto: bool,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct SequenceProgress {
    pub current: u32,
    pub total: u32,
    pub msg: String,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct BackendSequenceState {
    pub plan: Vec<SequenceItemBackend>,
    pub status: String,
    pub progress: Option<SequenceProgress>,
}

impl Default for BackendSequenceState {
    fn default() -> Self {
        Self {
            plan: vec![],
            status: "idle".to_string(),
            progress: None,
        }
    }
}

/// Partial update struct – only the fields the frontend sends.
#[derive(Deserialize)]
pub struct SequenceStateUpdate {
    pub plan: Option<Vec<SequenceItemBackend>>,
    pub status: Option<String>,
    pub progress: Option<SequenceProgress>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct GuideSettings {
    pub dither_enabled: bool,
    pub dither_every: u32,
    pub dither_pixels: f64,
    pub dither_ra_only: bool,
    pub settle_pixels: f64,
    pub settle_time_s: f64,
    pub settle_timeout_s: f64,
    pub auto_guide_sequence: bool,
}

impl Default for GuideSettings {
    fn default() -> Self {
        Self {
            dither_enabled: true,
            dither_every: 1,
            dither_pixels: 5.0,
            dither_ra_only: false,
            settle_pixels: 1.5,
            settle_time_s: 8.0,
            settle_timeout_s: 45.0,
            auto_guide_sequence: true,
        }
    }
}

pub struct AppState {
    pub indi_client: RwLock<Option<eqmod_communication::IndiClient>>,
    pub camera: Mutex<Option<AstroCamera>>,
    pub active_indi_camera: RwLock<Option<IndiCamera>>,
    pub active_indi_camera_driver: Mutex<Option<String>>,
    pub indi_fifo_path: PathBuf,
    pub event_sender: broadcast::Sender<String>,
    pub is_running: Arc<AtomicBool>,
    pub location: Mutex<Location>,
    pub indi_server_process: Mutex<Option<std::process::Child>>,
    pub camera_settings: Mutex<CameraGlobalSettings>,
    pub closed_loop: Mutex<bool>,
    pub sequence_options: Mutex<SequenceOptions>,
    pub sequence_state: Mutex<BackendSequenceState>,
    pub should_pause: Arc<AtomicBool>,
    /// Active meridian-flip configuration (set when a sequence with flip is running).
    pub active_flip_config: Mutex<Option<MeridianFlipConfig>>,
    pub phd2: Phd2Client,
    pub guide_settings: Mutex<GuideSettings>,
}
