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

fn deserialize_u32_or_string<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct U32OrString;

    impl<'de> serde::de::Visitor<'de> for U32OrString {
        type Value = u32;

        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a u32 integer or numeric string")
        }

        fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<u32, E> {
            u32::try_from(v).map_err(|_| E::custom(format!("recenter_every out of range: {v}")))
        }

        fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<u32, E> {
            u32::try_from(v).map_err(|_| E::custom(format!("recenter_every out of range: {v}")))
        }

        fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<u32, E> {
            let trimmed = v.trim();
            if trimmed.is_empty() {
                return Ok(0);
            }
            trimmed
                .parse::<u32>()
                .map_err(|e| E::custom(format!("invalid recenter_every '{v}': {e}")))
        }
    }

    deserializer.deserialize_any(U32OrString)
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(default)]
pub struct SequenceOptions {
    pub park_after: bool,
    pub shutdown_after: bool,
    pub meridian_flip: bool,
    pub post_meridian_limit_h: String,
    pub subfolder: String,
    /// Recenter every N light frames using closed-loop GoTo. 0 = disabled.
    #[serde(deserialize_with = "deserialize_u32_or_string")]
    pub recenter_every: u32,
    pub custom_suffix: String,
    /// Stack the Light frames as they come. Takes effect at once, also mid-sequence.
    pub live_stack: bool,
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
            live_stack: false,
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
    #[serde(default, rename = "autoExposure")]
    pub auto_exposure: bool,
    #[serde(default, rename = "targetAduPct")]
    pub target_adu_pct: Option<String>,
    /// Mosaic/project membership (see the app's mosaic planner).
    #[serde(default, rename = "projectId", skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, rename = "projectName", skip_serializing_if = "Option::is_none")]
    pub project_name: Option<String>,
    #[serde(default, rename = "panelIndex", skip_serializing_if = "Option::is_none")]
    pub panel_index: Option<u32>,
    #[serde(default, rename = "panelTotal", skip_serializing_if = "Option::is_none")]
    pub panel_total: Option<u32>,
    /// Camera angle the panels were laid out for, to set it again another night.
    #[serde(default, rename = "frameAngleDeg", skip_serializing_if = "Option::is_none")]
    pub frame_angle_deg: Option<f64>,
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
#[serde(default)]
pub struct GuideSettings {
    pub dither_enabled: bool,
    pub dither_every: u32,
    pub dither_pixels: f64,
    pub dither_ra_only: bool,
    pub settle_pixels: f64,
    pub settle_time_s: f64,
    pub settle_timeout_s: f64,
    pub auto_guide_sequence: bool,
    /// PHD2 RA guide algorithm aggressiveness, percent (PHD2's default is 70).
    pub ra_aggressiveness_pct: f64,
    /// PHD2 Dec guide algorithm aggressiveness, percent (PHD2's default is 100).
    pub dec_aggressiveness_pct: f64,
    /// PHD2 multi-star guiding. Lives in PHD2's profile, so changing it
    /// restarts PHD2; read from the profile at startup.
    pub multistar: bool,
}

impl Default for GuideSettings {
    fn default() -> Self {
        Self {
            dither_enabled: true,
            dither_every: 5,
            dither_pixels: 5.0,
            dither_ra_only: false,
            settle_pixels: 1.5,
            settle_time_s: 8.0,
            settle_timeout_s: 45.0,
            auto_guide_sequence: true,
            ra_aggressiveness_pct: 70.0,
            dec_aggressiveness_pct: 100.0,
            multistar: true,
        }
    }
}

pub struct AppState {
    pub indi_client: RwLock<Option<eqmod_communication::IndiClient>>,
    /// Chosen INDI mount driver, device and port (`mount_config`).
    pub mount_settings: RwLock<crate::mount_config::MountSettings>,
    pub camera: Mutex<Option<AstroCamera>>,
    pub active_indi_camera: RwLock<Option<IndiCamera>>,
    pub active_indi_camera_driver: Mutex<Option<String>>,
    pub indi_fifo_path: PathBuf,
    pub event_sender: broadcast::Sender<String>,
    pub is_running: Arc<AtomicBool>,
    pub live_stack: crate::live_stack::LiveStack,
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
    pub last_solve_rotation_deg: RwLock<Option<f64>>,
}

/// Record the latest successful plate-solve rotation (PA East of North, deg)
/// and broadcast a `SOLVE_ROTATION:<deg>` SSE sentinel for live frontend updates.
pub async fn record_solve_rotation(
    slot: &RwLock<Option<f64>>,
    sender: &broadcast::Sender<String>,
    deg: f64,
) {
    if deg.is_finite() {
        *slot.write().await = Some(deg);
        let _ = sender.send(format!("SOLVE_ROTATION:{deg:.4}"));
    }
}

#[cfg(test)]
mod tests {
    use super::{CameraGlobalSettings, SequenceItemBackend, SequenceOptions};

    #[test]
    fn sequence_options_accepts_int_and_string_recenter_every() {
        let from_int: SequenceOptions = serde_json::from_str(r#"{"recenter_every": 15}"#).unwrap();
        assert_eq!(from_int.recenter_every, 15);

        let from_str: SequenceOptions = serde_json::from_str(r#"{"recenter_every": "20"}"#).unwrap();
        assert_eq!(from_str.recenter_every, 20);

        let from_empty: SequenceOptions = serde_json::from_str(r#"{"recenter_every": "  "}"#).unwrap();
        assert_eq!(from_empty.recenter_every, 0);

        let bad = serde_json::from_str::<SequenceOptions>(r#"{"recenter_every": "abc"}"#);
        assert!(bad.is_err());

        let neg = serde_json::from_str::<SequenceOptions>(r#"{"recenter_every": -1}"#);
        assert!(neg.is_err());
    }

    #[test]
    fn camera_global_settings_allows_partial_payload_without_camera_model() {
        let s: CameraGlobalSettings = serde_json::from_str(
            r#"{"iso": 800, "platesolving_exposure": 3.5, "gain": 120.0, "target_temp_c": -10.0}"#,
        )
        .unwrap();
        assert_eq!(s.iso, 800);
        assert!((s.platesolving_exposure - 3.5).abs() < 1e-9);
        assert_eq!(s.camera_model, "");
        assert_eq!(s.gain, Some(120.0));
        assert_eq!(s.offset, None);
        assert_eq!(s.target_temp_c, Some(-10.0));
        assert_eq!(s.binning, 1);
    }

    #[test]
    fn sequence_item_backend_defaults_and_explicit_flat_autoexposure() {
        let minimal: SequenceItemBackend = serde_json::from_str(
            r#"{
                "id": "1",
                "type": "Light",
                "exposure": "60",
                "count": "10",
                "targetName": "M42",
                "targetRaDeg": 83.82,
                "targetDecDeg": -5.39,
                "skipGoto": false
            }"#,
        )
        .unwrap();
        assert!(!minimal.auto_exposure);
        assert_eq!(minimal.target_adu_pct, None);

        let flat: SequenceItemBackend = serde_json::from_str(
            r#"{
                "id": "2",
                "type": "Flat",
                "exposure": "1",
                "count": "5",
                "targetName": "Flats",
                "targetRaDeg": 0.0,
                "targetDecDeg": 0.0,
                "skipGoto": true,
                "autoExposure": true,
                "targetAduPct": "45"
            }"#,
        )
        .unwrap();
        assert!(flat.auto_exposure);
        assert_eq!(flat.target_adu_pct.as_deref(), Some("45"));
    }
}
