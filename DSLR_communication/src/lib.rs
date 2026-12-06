//! Camera Control Library
//!
//! Simple library to control cameras via USB using gphoto2.
//! Designed for astrophotography - assumes camera is in Bulb (B) mode.

use gphoto2::camera::CameraEvent;
use gphoto2::widget::{RadioWidget, ToggleWidget};
use gphoto2::{Camera, Context, Error, Result};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::time::sleep;

mod test;
/// Camera controller for astrophotography
pub struct CameraController {
    camera: Camera,
    #[allow(dead_code)]
    context: Context,
}

impl CameraController {
    /// Connect to the camera
    ///
    /// Make sure:
    /// - Camera is connected via USB
    /// - Camera is in Manual (M) or Bulb (B) mode
    /// - No other software is using the camera
    pub async fn connect() -> Result<Self> {
        let context = Context::new()?;
        let camera = context.autodetect_camera().await?;
        Ok(Self { camera, context })
    }

    /// Get the camera model name
    pub async fn model(&self) -> String {
        self.camera.abilities().model().to_string()
    }

    /// Take a long exposure photo.
    ///
    /// Uses the camera's built-in shutter speed timer only when the requested
    /// exposure is available in the camera's shutterspeed choices.  Otherwise
    /// goes straight to software-timed bulb mode — no failed-attempt overhead,
    /// no spurious error messages.
    ///
    /// # Arguments
    /// * `iso` - ISO value (e.g., 100, 400, 800, 1600, 3200)
    /// * `aperture` - Optional aperture value (e.g., Some(2.8), Some(5.6)). None keeps current setting.
    /// * `exposure_seconds` - Exposure time in seconds (fractional values supported)
    /// * `save_path` - Directory to save the image
    /// * `cancel_flag` - Optional atomic bool to check for cancellation
    ///
    /// # Returns
    /// Full path to the saved image
    pub async fn take_photo(
        &self,
        iso: u64,
        aperture: Option<f64>,
        exposure_seconds: f64,
        save_path: &Path,
        cancel_flag: Option<&AtomicBool>,
    ) -> Result<std::path::PathBuf> {
        // Set ISO
        self.set_iso(iso).await?;

        // Set aperture if provided
        if let Some(ap) = aperture {
            self.set_aperture(ap).await?;
        }

        // Only attempt hardware-timed capture when the shutter speed is actually
        // listed in the camera's choices; otherwise go straight to bulb.
        let filename = if exposure_seconds <= 30.0
            && self.supports_shutter_speed(exposure_seconds).await
        {
            match self
                .camera_timed_capture(exposure_seconds, save_path, cancel_flag)
                .await
            {
                Ok(f) => f,
                Err(e) => {
                    eprintln!("Camera-timed capture failed ({}), falling back to bulb", e);
                    self.bulb_capture(
                        Duration::from_secs_f64(exposure_seconds),
                        save_path,
                        cancel_flag,
                    )
                    .await?
                }
            }
        } else {
            self.bulb_capture(
                Duration::from_secs_f64(exposure_seconds),
                save_path,
                cancel_flag,
            )
            .await?
        };

        Ok(save_path.join(filename))
    }

    /// Get available ISO values
    pub async fn get_iso_options(&self) -> Result<Vec<u64>> {
        let widget: RadioWidget = self.camera.config_key("iso").await?;
        Ok(widget
            .choices_iter()
            .filter_map(|s| s.parse::<u64>().ok())
            .collect())
    }

    /// Get available aperture values (f-stops)
    pub async fn get_aperture_options(&self) -> Result<Vec<f64>> {
        let widget: RadioWidget = self.camera.config_key("aperture").await?;
        Ok(widget
            .choices_iter()
            .filter_map(|s| s.parse::<f64>().ok())
            .collect())
    }

    /// Print full camera config (for debugging)
    pub async fn print_config(&self) -> Result<()> {
        let config = self.camera.config().await?;
        println!("{:#?}", config);
        Ok(())
    }

    // ===== Private methods =====

    /// Return true if the camera's shutterspeed widget has a speed for this
    /// exposure (see [`pick_shutter_choice`]).
    async fn supports_shutter_speed(&self, exposure_seconds: f64) -> bool {
        let Ok(widget): Result<RadioWidget> = self.camera.config_key("shutterspeed").await else {
            return false;
        };
        let choices: Vec<String> = widget.choices_iter().collect();
        pick_shutter_choice(&choices, exposure_seconds).is_some()
    }

    async fn set_iso(&self, iso: u64) -> Result<()> {
        let widget: RadioWidget = self.camera.config_key("iso").await?;
        let iso_str = iso.to_string();

        let choices: Vec<String> = widget.choices_iter().collect();
        if !choices.contains(&iso_str) {
            return Err(Error::from(format!(
                "ISO {} not available. Options: {:?}",
                iso,
                self.get_iso_options().await.unwrap_or_default()
            )));
        }

        widget.set_choice(&iso_str)?;
        self.camera.set_config(&widget).await?;
        Ok(())
    }

    async fn set_aperture(&self, aperture: f64) -> Result<()> {
        let widget: RadioWidget = self.camera.config_key("aperture").await?;

        let choices: Vec<String> = widget.choices_iter().collect();

        // Try exact match first, then look for close match
        let choice = choices.iter().find(|c| {
            c.parse::<f64>().map(|v| (v - aperture).abs() < 0.01).unwrap_or(false)
        });

        match choice {
            Some(c) => {
                widget.set_choice(c)?;
                self.camera.set_config(&widget).await?;
                Ok(())
            }
            None => Err(Error::from(format!(
                "Aperture f/{} not available. Options: {:?}",
                aperture,
                self.get_aperture_options().await.unwrap_or_default()
            ))),
        }
    }

    /// Capture using the camera's built-in shutter speed timer (hardware-precise).
    async fn camera_timed_capture(
        &self,
        exposure_seconds: f64,
        save_path: &Path,
        _cancel_flag: Option<&AtomicBool>,
    ) -> Result<String> {
        let widget: RadioWidget = self.camera.config_key("shutterspeed").await?;
        let prev_choice = widget.choice();

        // Match against the camera's own list ("1/4000", "0.3", "30", "1/250s"…).
        let choices: Vec<String> = widget.choices_iter().collect();
        let matched = pick_shutter_choice(&choices, exposure_seconds);

        let choice = match matched {
            Some(c) => c,
            None => {
                return Err(Error::from(format!(
                    "Shutter speed {}s not available on camera. Options: {:?}",
                    exposure_seconds, choices
                )));
            }
        };

        widget.set_choice(&choice)?;
        self.camera.set_config(&widget).await?;

        // Trigger capture — the camera handles its own hardware timer.
        let result = self.camera.capture_image().await;

        // Restore previous shutter speed
        let widget: RadioWidget = self.camera.config_key("shutterspeed").await?;
        widget.set_choice(&prev_choice)?;
        self.camera.set_config(&widget).await?;

        let file = result?;
        let filename = file.name().to_string();
        let dest = save_path.join(&filename);

        let final_dest = if dest.exists() {
            let stem = dest.file_stem().unwrap_or_default().to_string_lossy();
            let ext = dest.extension().unwrap_or_default().to_string_lossy();
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs();
            let new_name = format!("{}_{}.{}", stem, ts, ext);
            save_path.join(&new_name)
        } else {
            dest
        };

        self.camera
            .fs()
            .download_to(&file.folder(), &file.name(), &final_dest)
            .await?;

        Ok(final_dest.file_name().unwrap().to_string_lossy().to_string())
    }

    async fn bulb_capture(&self, duration: Duration, save_path: &Path, cancel_flag: Option<&AtomicBool>) -> Result<String> {
        // Try the bulb toggle method first (works on Nikon and some Canon)
        if let Ok(()) = self.bulb_with_toggle(duration, cancel_flag).await {
            return self.download_image(save_path).await;
        }

        // Try Canon EOS remote release method
        if let Ok(()) = self.bulb_with_eos_release(duration, cancel_flag).await {
            return self.download_image(save_path).await;
        }

        Err(Error::from(
            "Bulb capture failed. Make sure camera is in Bulb (B) mode.",
        ))
    }

    async fn wait_for_duration(&self, duration: Duration, cancel_flag: Option<&AtomicBool>) -> bool {
        let start = std::time::Instant::now();
        let step = Duration::from_millis(100);

        while start.elapsed() < duration {
            if let Some(flag) = cancel_flag {
                if !flag.load(Ordering::Relaxed) {
                    return true; // Cancelled
                }
            }
            // Sleep for the lesser of one step or the remaining time
            let remaining = duration.saturating_sub(start.elapsed());
            sleep(remaining.min(step)).await;
        }
        false // Not cancelled
    }

    async fn bulb_with_toggle(&self, duration: Duration, cancel_flag: Option<&AtomicBool>) -> Result<()> {
        let bulb: ToggleWidget = self.camera.config_key("bulb").await?;

        // Record the moment we send the open command so we can compensate for
        // USB round-trip latency: the wait is shortened by the time it took to
        // open the shutter, so the close command fires at (t_open + duration).
        let t_open = std::time::Instant::now();
        bulb.set_toggled(true);
        self.camera.set_config(&bulb).await?;
        let open_overhead = t_open.elapsed();

        let adjusted = duration.saturating_sub(open_overhead);
        self.wait_for_duration(adjusted, cancel_flag).await;

        // Close shutter
        bulb.set_toggled(false);
        self.camera.set_config(&bulb).await?;

        Ok(())
    }

    async fn bulb_with_eos_release(&self, duration: Duration, cancel_flag: Option<&AtomicBool>) -> Result<()> {
        let release: RadioWidget = self.camera.config_key("eosremoterelease").await?;

        // Start timing before the first set_config so all USB overhead for
        // opening the shutter is subtracted from the wait duration.
        let t_open = std::time::Instant::now();
        release.set_choice("Immediate")?;
        self.camera.set_config(&release).await?;

        release.set_choice("Press Full")?;
        self.camera.set_config(&release).await?;
        let open_overhead = t_open.elapsed();

        let adjusted = duration.saturating_sub(open_overhead);
        self.wait_for_duration(adjusted, cancel_flag).await;

        // Release shutter
        release.set_choice("Release Full")?;
        self.camera.set_config(&release).await?;

        release.set_choice("None")?;
        self.camera.set_config(&release).await?;

        Ok(())
    }

    async fn download_image(&self, save_path: &Path) -> Result<String> {
        let timeout = Duration::from_secs(30);
        let start = std::time::Instant::now();

        while start.elapsed() < timeout {
            // Poll with a short timeout so we pick up the NewFile event quickly
            // after the camera finishes writing, rather than waiting up to 2s
            // per iteration.
            let event = self.camera.wait_event(Duration::from_millis(500)).await?;

            if let CameraEvent::NewFile(file) = event {
                let filename = file.name().to_string();
                let dest = save_path.join(&filename);

                // If file exists, add timestamp
                let final_dest = if dest.exists() {
                    let stem = dest.file_stem().unwrap_or_default().to_string_lossy();
                    let ext = dest.extension().unwrap_or_default().to_string_lossy();
                    let ts = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_secs();
                    let new_name = format!("{}_{}.{}", stem, ts, ext);
                    save_path.join(&new_name)
                } else {
                    dest
                };

                self.camera
                    .fs()
                    .download_to(&file.folder(), &file.name(), &final_dest)
                    .await?;

                return Ok(final_dest.file_name().unwrap().to_string_lossy().to_string());
            }
        }

        Err(Error::from("Timeout waiting for image from camera"))
    }
}

/// Parse a gphoto2 shutterspeed choice into seconds: "1/4000", "0.3", "30",
/// "1/250s", "2.5s". Returns None for "bulb", "time" and other non-speeds.
fn parse_shutter_choice(choice: &str) -> Option<f64> {
    let t = choice.trim().trim_end_matches('s').trim();
    let v = match t.split_once('/') {
        Some((num, den)) => num.trim().parse::<f64>().ok()? / den.trim().parse::<f64>().ok()?,
        None => t.parse::<f64>().ok()?,
    };
    (v.is_finite() && v > 0.0).then_some(v)
}

/// Pick the camera shutter speed for an exposure.
///
/// From 1 s up, only a listed speed equal to the request (within 2 %) is used;
/// anything else goes to bulb, which times long exposures exactly.
/// Below 1 s the nearest listed speed (in stops) is always used: bulb cannot
/// time a fraction of a second over USB, and a Moon or Sun frame at the
/// nearest 1/3-stop speed is what the user wants.
pub(crate) fn pick_shutter_choice(choices: &[String], exposure_seconds: f64) -> Option<String> {
    if !(exposure_seconds > 0.0) {
        return None;
    }
    let (best, stops) = choices
        .iter()
        .filter_map(|c| parse_shutter_choice(c).map(|v| (c, (v / exposure_seconds).log2().abs())))
        .min_by(|a, b| a.1.total_cmp(&b.1))?;
    (exposure_seconds < 1.0 || stops <= 0.03).then(|| best.clone())
}

#[cfg(test)]
mod shutter_tests {
    use super::*;

    fn canon() -> Vec<String> {
        ["bulb", "30", "15", "2", "1", "0.8", "0.5", "0.3", "1/4", "1/250", "1/1000", "1/4000"]
            .iter()
            .map(|s| s.to_string())
            .collect()
    }

    #[test]
    fn parses_gphoto2_speed_formats() {
        assert_eq!(parse_shutter_choice("1/4000"), Some(0.00025));
        assert_eq!(parse_shutter_choice("0.3"), Some(0.3));
        assert_eq!(parse_shutter_choice("30"), Some(30.0));
        assert_eq!(parse_shutter_choice("1/250s"), Some(0.004));
        assert_eq!(parse_shutter_choice("bulb"), None);
    }

    #[test]
    fn picks_listed_fractional_speeds() {
        assert_eq!(pick_shutter_choice(&canon(), 0.001).as_deref(), Some("1/1000"));
        assert_eq!(pick_shutter_choice(&canon(), 0.00025).as_deref(), Some("1/4000"));
        assert_eq!(pick_shutter_choice(&canon(), 0.5).as_deref(), Some("0.5"));
        assert_eq!(pick_shutter_choice(&canon(), 30.0).as_deref(), Some("30"));
    }

    #[test]
    fn sub_second_takes_nearest_long_falls_back_to_bulb() {
        // 1/320 is not listed: nearest is 1/250.
        assert_eq!(pick_shutter_choice(&canon(), 1.0 / 320.0).as_deref(), Some("1/250"));
        // 5 s and 25 s are not listed: None, so bulb times them exactly.
        assert_eq!(pick_shutter_choice(&canon(), 5.0), None);
        assert_eq!(pick_shutter_choice(&canon(), 25.0), None);
        assert_eq!(pick_shutter_choice(&canon(), 120.0), None);
    }
}
