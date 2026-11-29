//! The imaging camera the backend drives: the real DSLR over gphoto2, or the
//! sky-survey simulator in sim mode (`ASTROPI_SIM=1`). Both expose the same
//! three calls the routes use: `connect`, `model`, `take_photo`.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use camera_control::CameraController;

use crate::sim::{self, SimCamera};

#[derive(Debug)]
pub struct CameraError(pub String);

impl std::fmt::Display for CameraError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CameraError {}

pub enum Camera {
    Real(CameraController),
    Sim(SimCamera),
}

impl Camera {
    pub async fn connect() -> Result<Self, CameraError> {
        if sim::enabled() {
            return Ok(Camera::Sim(SimCamera::new()));
        }
        CameraController::connect()
            .await
            .map(Camera::Real)
            .map_err(|e| CameraError(e.to_string()))
    }

    pub async fn model(&self) -> String {
        match self {
            Camera::Real(c) => c.model().await,
            Camera::Sim(c) => c.model(),
        }
    }

    pub async fn take_photo(
        &self,
        iso: u64,
        aperture: Option<f64>,
        exposure_seconds: f64,
        save_path: &Path,
        cancel_flag: Option<&AtomicBool>,
    ) -> Result<PathBuf, CameraError> {
        match self {
            Camera::Real(c) => c
                .take_photo(iso, aperture, exposure_seconds, save_path, cancel_flag)
                .await
                .map_err(|e| CameraError(e.to_string())),
            Camera::Sim(c) => c
                .take_photo(iso, aperture, exposure_seconds, save_path, cancel_flag)
                .await
                .map_err(CameraError),
        }
    }
}
