//! Capture and Plate Solve module
//!
//! Provides functionality to capture an image from the camera and plate solve
//! it to determine the actual telescope pointing position.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::broadcast::Sender;
// Removed chrono import plan as discussed, using string injection from payload

use astro_pi_plate_solving::{
    Arcdegrees, CameraConfig, CoordinateEquatorial, PlateSolvingResult, RaHoursMinutesSeconds,
};

use crate::astrometry_solver::{find_raw_tools, raw_to_jpeg_fast, solve_with_astrometry};
use crate::camera::AstroCamera;
use crate::goto_closed_loop::goto_closed_loop;
use crate::indi_camera::{CaptureRequest, FrameType};
use crate::live_stack::{LightFrame, LiveStack};
use crate::phd2_client::Phd2Client;
use crate::state::GuideSettings;
use eqmod_communication::IndiClient;
use serde::Deserialize;

#[derive(Clone, Debug, Deserialize)]
pub enum SequenceType {
    Light,
    Dark,
    Bias,
    Flat,
}

#[derive(Clone, Debug, Deserialize)]
pub struct SequenceItem {
    #[serde(rename = "type")]
    pub item_type: SequenceType,
    pub exposure: f64,
    pub count: u32,
    #[serde(default)]
    pub auto_exposure: bool,
    #[serde(default)]
    pub target_adu_pct: Option<f64>,
    /// Plan step this belongs to: its frames are recorded in the saved sequence.
    #[serde(default)]
    pub id: Option<String>,
}

#[allow(dead_code)]
/// Result of a capture and solve operation
pub struct CaptureAndSolveResult {
    /// Path to the captured image
    pub image_path: PathBuf,
    /// The plate solving result
    pub solution: PlateSolvingResult,
    /// Time taken for capture (seconds)
    pub capture_time_secs: f64,
    /// Time taken for plate solving (seconds)
    pub solve_time_secs: f64,
}
#[allow(dead_code)]
/// Default capture settings for plate solving / sequences
pub struct CaptureSettings {
    /// ISO value (default: 1600)
    pub iso: u64,
    /// Aperture f-stop (None = use current setting)
    pub aperture: Option<f64>,
    /// Exposure time in seconds (fractional values supported)
    pub exposure_seconds: f64,
    /// Directory to save captured images
    pub save_directory: PathBuf,
    /// Optional INDI camera gain
    pub gain: Option<f64>,
    /// Optional INDI camera offset
    pub offset: Option<f64>,
    /// Binning factor (1 = 1x1, 2 = 2x2, ...)
    pub binning: u8,
}

impl Default for CaptureSettings {
    fn default() -> Self {
        Self {
            iso: 6400,
            aperture: None,
            exposure_seconds: 5.0,
            save_directory: crate::sim::storage("astro_captures"),
            gain: None,
            offset: None,
            binning: 1,
        }
    }
}
#[allow(dead_code)]
/// Capture an image and plate solve it to determine telescope position
///
/// # Arguments
/// * `camera` - Connected camera controller
/// * `initial_guess` - Initial guess for the telescope position (RA/Dec)
/// * `settings` - Capture settings (ISO, exposure, etc.)
///
/// # Returns
/// * `Ok(CaptureAndSolveResult)` - Contains the solved position and timing info
/// * `Err` - If capture or plate solving fails
///
/// # Example
/// ```no_run
/// use astro_pi_plate_solving::{CoordinateEquatorial, RaHoursMinutesSeconds, Arcdegrees};
/// use dslr_communication::CameraController;
/// use AstroPI::capture_solve::{capture_and_solve, CaptureSettings};
///
/// let camera = CameraController::connect().unwrap();
/// let initial_guess = CoordinateEquatorial::new(
///     RaHoursMinutesSeconds::new(14, 3, 26.0),  // M101 RA
///     Arcdegrees::new(54, 20, 57.0),             // M101 Dec
/// );
/// let settings = CaptureSettings::default();
///
/// let result = capture_and_solve(&camera, &initial_guess, &settings).unwrap();
/// println!("Actual position: RA={}, Dec={}", result.solution.optical_axis_ra, result.solution.optical_axis_dec);
/// ```
pub async fn capture_and_solve(
    camera: &AstroCamera,
    initial_guess: &CoordinateEquatorial,
    settings: &CaptureSettings,
    cam_config: &CameraConfig,
) -> Result<CaptureAndSolveResult, Box<dyn std::error::Error>> {
    // Ensure save directory exists
    std::fs::create_dir_all(&settings.save_directory)?;

    println!(
        "Capturing image ({}s exposure, ISO {}, gain={:?})...",
        settings.exposure_seconds, settings.iso, settings.gain
    );

    // Capture the image
    let capture_start = Instant::now();
    let req = CaptureRequest {
        exposure_seconds: settings.exposure_seconds,
        iso: settings.iso,
        aperture: settings.aperture,
        gain: settings.gain,
        offset: settings.offset,
        binning: settings.binning.max(1),
        frame_type: FrameType::Light,
    };
    let image_path = camera
        .take_photo(&req, &settings.save_directory, None)
        .await
        .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
    let capture_time = capture_start.elapsed();

    println!("Image captured: {}", image_path.display());
    println!("Capture time: {:.2}s", capture_time.as_secs_f64());

    // Plate solve the image
    println!(
        "\nPlate solving from initial guess: RA={}, Dec={}",
        initial_guess.ra, initial_guess.dec
    );

    let solve_start = Instant::now();
    // Offload the blocking Python subprocess to a dedicated OS thread so the
    // tokio runtime stays free to handle other requests while solving.
    // CoordinateEquatorial is not Clone/Copy, so extract primitive values.
    let solution = {
        let img = image_path.clone();
        let ra_h = initial_guess.ra.to_hours();
        let dec_d = initial_guess.dec.to_degrees();
        let cfg = cam_config.clone();
        match tokio::task::spawn_blocking(
            move || -> Result<PlateSolvingResult, Box<dyn std::error::Error + Send + Sync>> {
                let guess = CoordinateEquatorial::from_radians(
                    ra_h * std::f64::consts::PI / 12.0,
                    dec_d * std::f64::consts::PI / 180.0,
                );
                solve_with_astrometry(&img, &guess, &cfg).map_err(|e| format!("{e}").into())
            },
        )
        .await
        {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => return Err(format!("{e}").into()),
            Err(e) => return Err(format!("plate-solve task panicked: {e}").into()),
        }
    };
    let solve_time = solve_start.elapsed();

    if solution.coeffs_x.is_some() {
        println!("\nSolution found!");
        println!("  Actual RA:  {}", solution.optical_axis_ra);
        println!("  Actual Dec: {}", solution.optical_axis_dec);
        println!("  Position Angle: {:.2}°", solution.rotation_deg);
        println!(
            "  Scale: {:.4} arcsec/pixel",
            solution.scale_arcsec_per_pixel
        );
        println!("  Matched quads: {}", solution.matched_quads_count);
        println!("  Solve time: {:.2}s", solve_time.as_secs_f64());
    } else {
        println!("\nPlate solving failed - no solution found");
    }

    Ok(CaptureAndSolveResult {
        image_path,
        solution,
        capture_time_secs: capture_time.as_secs_f64(),
        solve_time_secs: solve_time.as_secs_f64(),
    })
}
#[allow(dead_code)]
/// Capture and solve with default settings
pub async fn capture_and_solve_quick(
    camera: &AstroCamera,
    initial_guess: &CoordinateEquatorial,
) -> Result<CaptureAndSolveResult, Box<dyn std::error::Error>> {
    capture_and_solve(
        camera,
        initial_guess,
        &CaptureSettings::default(),
        &CameraConfig::default(),
    )
    .await
}

/// Create initial guess from RA (hours, minutes, seconds) and Dec (degrees, arcmin, arcsec)
#[allow(dead_code)]
pub fn make_initial_guess(
    ra_h: i64,
    ra_m: i64,
    ra_s: f64,
    dec_d: i64,
    dec_m: i64,
    dec_s: f64,
) -> CoordinateEquatorial {
    CoordinateEquatorial::new(
        RaHoursMinutesSeconds::new(ra_h, ra_m, ra_s),
        Arcdegrees::new(dec_d, dec_m, dec_s),
    )
}

/// Configuration for automatic meridian-flip detection during sequences.
///
/// When provided to [`run_sequence`], the loop will check before each Light
/// frame whether the mount has crossed the meridian and, if so, re-issue a
/// GOTO to let EQMod pick the opposite pier side.
#[derive(Clone, Debug)]
pub struct MeridianFlipConfig {
    /// Observatory longitude in degrees (East-positive).
    pub longitude_deg: f64,
    /// Target RA in hours (0…24), equator of date (sent to the mount as is).
    pub target_ra_h: f64,
    /// Target Dec in degrees (-90…90), equator of date.
    pub target_dec_deg: f64,
    /// How many hours *past* the meridian the mount is allowed before
    /// triggering a flip (e.g. 0.1 h ≈ 6 min). Prevents flipping back and
    /// forth right at the meridian.
    pub post_meridian_limit_h: f64,
}

async fn auto_expose_flat(
    camera: &AstroCamera,
    settings: &CaptureSettings,
    save_dir: &Path,
    initial_exposure: f64,
    target_adu_pct: f64,
    sender: &Sender<String>,
    is_running: &Arc<AtomicBool>,
    should_pause: &Arc<AtomicBool>,
) -> Result<f64, Box<dyn std::error::Error>> {
    let target_pct = target_adu_pct.clamp(15.0, 80.0);
    let mut exp = if initial_exposure > 0.0 {
        initial_exposure.clamp(0.001, 30.0)
    } else {
        0.5
    };
    let tmp_dir = save_dir.join(".flat_autoexp");
    std::fs::create_dir_all(&tmp_dir)?;

    let mut last_pct = 0.0;
    for attempt in 1..=6 {
        if !is_running.load(Ordering::Relaxed) || should_pause.load(Ordering::Relaxed) {
            break;
        }
        let msg = format!("Auto-exposing flat (try {attempt}/6, {exp:.3}s)...");
        println!("{msg}");
        let _ = sender.send(msg);

        let req = CaptureRequest {
            exposure_seconds: exp,
            iso: settings.iso,
            aperture: settings.aperture,
            gain: settings.gain,
            offset: settings.offset,
            binning: settings.binning.max(1),
            frame_type: FrameType::Flat,
        };
        let test_path = camera
            .take_photo(&req, &tmp_dir, Some(is_running))
            .await
            .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;

        let path_for_py = test_path.clone();
        let measure_res = tokio::task::spawn_blocking(move || -> Result<f64, String> {
            let script = find_raw_tools();
            let out = std::process::Command::new("python3")
                .arg(script.to_str().unwrap_or("scripts/raw_tools.py"))
                .args(["measure_adu", path_for_py.to_str().unwrap_or_default()])
                .output()
                .map_err(|e| format!("measure_adu spawn failed: {e}"))?;
            if !out.status.success() {
                return Err(format!(
                    "measure_adu failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ));
            }
            let stdout = String::from_utf8_lossy(&out.stdout);
            let parsed: serde_json::Value = serde_json::from_str(stdout.trim())
                .map_err(|e| format!("measure_adu JSON error: {e} ({stdout})"))?;
            parsed["pct"]
                .as_f64()
                .ok_or_else(|| format!("measure_adu missing pct: {stdout}"))
        })
        .await;

        let _ = std::fs::remove_file(&test_path);

        let pct = match measure_res {
            Ok(Ok(p)) => p,
            Ok(Err(e)) => {
                let _ = std::fs::remove_dir_all(&tmp_dir);
                return Err(e.into());
            }
            Err(e) => {
                let _ = std::fs::remove_dir_all(&tmp_dir);
                return Err(format!("measure_adu task panicked: {e}").into());
            }
        };
        last_pct = pct;

        if (pct - target_pct).abs() <= 5.0 {
            break;
        }

        let next_exp = if pct >= 95.0 {
            exp * 0.25
        } else if pct <= 2.0 {
            exp * 4.0
        } else {
            exp * (target_pct / pct)
        }
        .clamp(0.001, 30.0);

        if ((next_exp - exp) / exp).abs() < 0.05 {
            exp = next_exp;
            break;
        }
        exp = next_exp;
    }

    let _ = std::fs::remove_dir_all(&tmp_dir);
    let done_msg = format!("Flat auto-exposure locked at {exp:.3}s (median {last_pct:.1}%)");
    println!("{done_msg}");
    let _ = sender.send(done_msg);
    Ok(exp)
}

/// First frame number ≥ `start` with no `<prefix>_<number>.*` in `dir`. Numbers restart
/// with every run, so re-running or resuming a target on the same date would otherwise
/// overwrite the frames already there.
fn free_frame_number(dir: &std::path::Path, prefix: &str, start: u32) -> u32 {
    let taken: std::collections::HashSet<u32> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            let stem = path.file_stem()?.to_str()?;
            stem.strip_prefix(prefix)?.strip_prefix('_')?.parse().ok()
        })
        .collect();
    (start..).find(|n| !taken.contains(n)).unwrap_or(start)
}

#[cfg(test)]
mod frame_number_tests {
    use super::free_frame_number;

    #[test]
    fn skips_numbers_already_on_disk() {
        let dir = std::env::temp_dir().join(format!("astropi_frame_number_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for f in ["M31 P01_20261210_Light_0001.fits", "M31 P01_20261210_Light_0002.cr3", "M31 P01_20261209_Light_0003.fits"] {
            std::fs::write(dir.join(f), b"").unwrap();
        }
        assert_eq!(free_frame_number(&dir, "M31 P01_20261210_Light", 1), 3);
        assert_eq!(free_frame_number(&dir, "M31 P01_20261210_Light", 5), 5);
        assert_eq!(free_frame_number(&dir, "M31 P02_20261210_Light", 1), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

pub async fn run_sequence(
    camera: &AstroCamera,
    settings: &CaptureSettings,
    sequence: &[SequenceItem],
    target: &str,
    date_str: &str,
    subfolder: Option<String>,
    resume_from_idx: u32,
    sender: &Sender<String>,
    is_running: &Arc<AtomicBool>,
    should_pause: &Arc<AtomicBool>,
    indi_client: Option<&IndiClient>,
    flip_config: Option<&MeridianFlipConfig>,
    focal_mm: f64,
    pixel_size_um: f64,
    recenter_every: u32,
    recenter_target: Option<(f64, f64)>, // (ra_hours, dec_deg)
    recenter_cam_config: Option<&CameraConfig>,
    recenter_platesolve_secs: f64,
    camera_model: &str,
    custom_suffix: &str,
    phd2: Option<&Phd2Client>,
    guide_settings: Option<&GuideSettings>,
    last_solve_rotation: Option<&tokio::sync::RwLock<Option<f64>>>,
    live_stack: Option<&LiveStack>,
) -> Result<(), Box<dyn std::error::Error>> {
    // Initial message handled by caller to ensure immediate feedback
    // println!("Starting sequence (resuming from {})...", resume_from_idx);
    // let _ = sender.send(format!("Starting sequence (resuming from {})...", resume_from_idx));

    let mut total_count: u32 = 0;
    for item in sequence {
        total_count += item.count;
    }
    let mut current_global_idx = 0;
    // Counts completed light frames in this run (resets on new run, not on resume)
    let mut light_counter: u32 = 0;

    // Handle for the previous frame's background rename/convert task so we
    // can await it before the sequence finishes (or on cancellation).
    let mut prev_post_task: Option<tokio::task::JoinHandle<()>> = None;

    for item in sequence {
        // Check if stopped
        if !is_running.load(Ordering::Relaxed) {
            let msg = "Plan cancelled manually.".to_string();
            println!("{}", msg);
            let _ = sender.send(msg);
            return Ok(());
        }

        // Check if paused (before starting new item type)
        if should_pause.load(Ordering::Relaxed) {
            let msg = "Plan paused manually.".to_string();
            println!("{}", msg);
            let _ = sender.send(msg);
            return Ok(());
        }

        let type_name = match item.item_type {
            SequenceType::Light => "lights",
            SequenceType::Dark => "darks",
            SequenceType::Bias => "biases",
            SequenceType::Flat => "flats",
        };

        let current_save_dir = if let Some(ref sub) = subfolder {
            settings
                .save_directory
                .join(sub)
                .join(target)
                .join(type_name)
        } else {
            settings.save_directory.join(target).join(type_name)
        };

        std::fs::create_dir_all(&current_save_dir)?;

        let exposure: f64 = if matches!(item.item_type, SequenceType::Bias) {
            0.0 // minimal exposure supported by camera lib for bias
        } else if matches!(item.item_type, SequenceType::Flat)
            && item.auto_exposure
            && current_global_idx + item.count > resume_from_idx
        {
            auto_expose_flat(
                camera,
                settings,
                &current_save_dir,
                item.exposure,
                item.target_adu_pct.unwrap_or(50.0),
                sender,
                is_running,
                should_pause,
            )
            .await?
        } else {
            item.exposure
        };

        for i in 0..item.count {
            current_global_idx += 1;

            if current_global_idx <= resume_from_idx {
                continue;
            }

            if !is_running.load(Ordering::Relaxed) {
                let msg = "Sequence cancelled manually.".to_string();
                println!("{}", msg);
                let _ = sender.send(msg);
                return Ok(());
            }

            // Check pause before starting capture
            if should_pause.load(Ordering::Relaxed) {
                let msg = "Sequence paused manually.".to_string();
                println!("{}", msg);
                let _ = sender.send(msg);
                return Ok(());
            }

            // --- Meridian flip check (Light frames only) ---
            if matches!(item.item_type, SequenceType::Light) {
                if let (Some(client), Some(fc)) = (indi_client, flip_config) {
                    if client
                        .needs_meridian_flip(fc.longitude_deg, fc.post_meridian_limit_h)
                        .await
                    {
                        let was_guiding = if let Some(p) = phd2 {
                            p.stop_if_active(sender).await
                        } else {
                            false
                        };

                        let pier_before = client.get_pier_side().await;
                        let ha = client
                            .get_hour_angle(fc.longitude_deg)
                            .await
                            .unwrap_or(f64::NAN);
                        let flip_msg = format!(
                            "Meridian flip triggered! Pier={}, HA={:.3}h. Flipping...",
                            pier_before, ha
                        );
                        println!("{}", flip_msg);
                        let _ = sender.send(flip_msg);

                        match client
                            .execute_meridian_flip(
                                fc.target_ra_h,
                                fc.target_dec_deg,
                                Some(is_running.as_ref()),
                            )
                            .await
                        {
                            Ok(new_side) => {
                                let msg =
                                    format!("Meridian flip complete. New pier side: {}", new_side);
                                println!("{}", msg);
                                let _ = sender.send(msg);

                                // Let the mount settle after the flip
                                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                            }
                            Err(e) => {
                                let msg =
                                    format!("Meridian flip failed: {}. Continuing anyway.", e);
                                eprintln!("{}", msg);
                                let _ = sender.send(msg);
                            }
                        }

                        // Re-check stop/pause after the flip slew
                        if !is_running.load(Ordering::Relaxed) {
                            let _ =
                                sender.send("Sequence cancelled during meridian flip.".to_string());
                            return Ok(());
                        }

                        if was_guiding {
                            if let (Some(p), Some(gs)) = (phd2, guide_settings) {
                                let _ = sender
                                    .send("Resuming PHD2 guiding after meridian flip...".to_string());
                                if let Err(e) = p
                                    .start_guiding_and_wait(gs, false, Some(is_running.as_ref()))
                                    .await
                                {
                                    let _ = sender.send(format!(
                                        "PHD2 resume after flip failed: {e}. Continuing unguided."
                                    ));
                                } else {
                                    let _ = sender
                                        .send("PHD2 guiding settled after flip.".to_string());
                                }
                            }
                        }
                    }
                }
            }

            // --- Auto-recenter (Light frames only) ---
            if matches!(item.item_type, SequenceType::Light)
                && recenter_every > 0
                && light_counter > 0
                && light_counter % recenter_every == 0
            {
                if let (Some(client), Some((rc_ra_h, rc_dec_deg)), Some(rc_cfg)) =
                    (indi_client, recenter_target, recenter_cam_config)
                {
                    let was_guiding = if let Some(p) = phd2 {
                        p.stop_if_active(sender).await
                    } else {
                        false
                    };

                    let msg = format!(
                        "Auto-recenter: {} light frames captured, recentering...",
                        light_counter
                    );
                    println!("{}", msg);
                    let _ = sender.send(msg);

                    let rc_settings = CaptureSettings {
                        iso: settings.iso,
                        aperture: None,
                        exposure_seconds: recenter_platesolve_secs,
                        save_directory: crate::sim::storage("goto/captures"),
                        gain: settings.gain,
                        offset: settings.offset,
                        binning: settings.binning,
                    };

                    let rc_coord = CoordinateEquatorial::from_radians(
                        rc_ra_h * std::f64::consts::PI / 12.0,
                        rc_dec_deg * std::f64::consts::PI / 180.0,
                    );

                    match goto_closed_loop(
                        client,
                        Some(camera),
                        rc_settings,
                        rc_coord,
                        true,
                        sender,
                        is_running,
                        rc_cfg,
                        last_solve_rotation,
                    )
                    .await
                    {
                        Ok(_) => {
                            let _ = sender.send("Auto-recenter complete.".to_string());
                        }
                        Err(e) => {
                            let msg = format!("Auto-recenter failed: {}. Continuing sequence.", e);
                            eprintln!("{}", msg);
                            let _ = sender.send(msg);
                        }
                    }

                    if !is_running.load(Ordering::Relaxed) {
                        let _ = sender.send("Sequence cancelled during recenter.".to_string());
                        return Ok(());
                    }

                    if was_guiding {
                        if let (Some(p), Some(gs)) = (phd2, guide_settings) {
                            let _ = sender
                                .send("Resuming PHD2 guiding after auto-recenter...".to_string());
                            if let Err(e) = p
                                .start_guiding_and_wait(gs, false, Some(is_running.as_ref()))
                                .await
                            {
                                let _ = sender.send(format!(
                                    "PHD2 resume after recenter failed: {e}. Continuing unguided."
                                ));
                            } else {
                                let _ = sender
                                    .send("PHD2 guiding settled after recenter.".to_string());
                            }
                        }
                    }
                }
            }

            // --- Ensure PHD2 is guiding before Light exposure ---
            if matches!(item.item_type, SequenceType::Light) {
                if let (Some(p), Some(gs)) = (phd2, guide_settings) {
                    if gs.auto_guide_sequence && p.is_connected().await {
                        let st = p.status().await;
                        if st.app_state == "Paused" {
                            let _ = p.set_paused(false, false).await;
                        } else if st.app_state != "Guiding" {
                            let _ = sender.send("Starting PHD2 guiding...".to_string());
                            match p
                                .start_guiding_and_wait(gs, false, Some(is_running.as_ref()))
                                .await
                            {
                                Ok(()) => {
                                    let _ = sender.send("PHD2 guiding settled.".to_string());
                                }
                                Err(e) => {
                                    let msg = format!(
                                        "PHD2 guide start failed: {e}. Continuing unguided."
                                    );
                                    eprintln!("{msg}");
                                    let _ = sender.send(msg);
                                }
                            }
                        }
                    }
                }
            }

            let msg = format!(
                "PROGRESS:{}/{}:Capturing {} frame {}/{} ({}s)...",
                current_global_idx,
                total_count,
                type_name,
                i + 1,
                item.count,
                exposure
            );
            println!("{}", msg);
            let _ = sender.send(msg);

            // Snapshot actual mount coordinates just before the shutter opens.
            let (mount_ra_deg, mount_dec_deg) = if let Some(client) = indi_client {
                // The FITS header (RA/DEC, OBJCTRA/OBJCTDEC) is J2000.
                let (ra_h, dec) = client.get_coordinates().await;
                let (ra_h, dec) = crate::epoch::mount_to_j2000(ra_h, dec);
                (Some(ra_h * 15.0), Some(dec))
            } else {
                let j2000 = flip_config.map(|c| crate::epoch::mount_to_j2000(c.target_ra_h, c.target_dec_deg));
                (j2000.map(|(ra_h, _)| ra_h * 15.0), j2000.map(|(_, dec)| dec))
            };

            let frame_type = match item.item_type {
                SequenceType::Light => FrameType::Light,
                SequenceType::Dark => FrameType::Dark,
                SequenceType::Flat => FrameType::Flat,
                SequenceType::Bias => FrameType::Bias,
            };
            let req = CaptureRequest {
                exposure_seconds: exposure,
                iso: settings.iso,
                aperture: settings.aperture,
                gain: settings.gain,
                offset: settings.offset,
                binning: settings.binning.max(1),
                frame_type,
            };
            let path = camera
                .take_photo(&req, &current_save_dir, Some(is_running))
                .await
                .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;

            // Check if cancelled during exposure
            if !is_running.load(Ordering::Relaxed) {
                let msg = "Sequence cancelled manually. Deleting last image.".to_string();
                println!("{}", msg);
                let _ = sender.send(msg);
                if path.exists() {
                    if let Err(e) = std::fs::remove_file(&path) {
                        eprintln!("Failed to delete cancelled image {}: {}", path.display(), e);
                    } else {
                        println!("Deleted cancelled image: {}", path.display());
                    }
                }
                return Ok(());
            }

            // Spawn the rename + JPEG-conversion in the background so that
            // the next exposure can start immediately (saves ~6 s per frame).
            {
                let sender_bg = sender.clone();
                let path_bg = path.clone();
                let save_dir_bg = current_save_dir.clone();
                let target_bg = target.to_string();
                let date_bg = date_str.to_string();
                let idx = current_global_idx;
                let total = total_count;
                let ra_bg = mount_ra_deg;
                let dec_bg = mount_dec_deg;
                let focal_bg = focal_mm;
                let pixel_bg = pixel_size_um;
                let exp_bg = exposure;
                let iso_bg = settings.iso;
                let gain_bg = settings.gain;
                let offset_bg = settings.offset;
                let camera_model_bg = camera_model.to_string();
                let custom_suffix_bg = custom_suffix.to_string();
                let item_id_bg = item.id.clone();
                let live_stack_bg = live_stack.filter(|_| matches!(item.item_type, SequenceType::Light)).cloned();
                let frame_type_bg = frame_type.fits_imagetyp().to_string();
                let item_type_bg = match item.item_type {
                    SequenceType::Light => "Light",
                    SequenceType::Dark => "Dark",
                    SequenceType::Flat => "Flat",
                    SequenceType::Bias => "Bias",
                };

                prev_post_task = Some(tokio::task::spawn_blocking(move || {
                    // Rename file to include target, date, type, camera model and custom suffix
                    if let Some(ext) = path_bg.extension() {
                        let ext_str = ext.to_string_lossy();
                        let ext_lower = ext_str.to_ascii_lowercase();
                        let model_part = if camera_model_bg.is_empty() {
                            String::new()
                        } else {
                            format!("_{}", camera_model_bg)
                        };
                        let suffix_part = if custom_suffix_bg.is_empty() {
                            String::new()
                        } else {
                            format!("_{}", custom_suffix_bg)
                        };
                        let prefix = format!(
                            "{}_{}_{}{}{}",
                            target_bg, date_bg, item_type_bg, model_part, suffix_part
                        );
                        let number = free_frame_number(&save_dir_bg, &prefix, idx);
                        let new_path = save_dir_bg.join(format!("{prefix}_{number:04}.{ext_str}"));
                        if let Err(e) = std::fs::rename(&path_bg, &new_path) {
                            eprintln!("Failed to rename file: {}", e);
                            let _ =
                                sender_bg.send(format!("Warning: Failed to rename file: {}", e));
                        } else {
                            println!("Saved to {}", new_path.display());
                            if let Some(id) = &item_id_bg {
                                crate::routes::saved_sequences::record_frame(id, &new_path);
                            }

                            // Convert captured image to JPEG for live preview
                            let seq_preview_path = PathBuf::from("imgs/sequence_latest.jpg");
                            match raw_to_jpeg_fast(&new_path, &seq_preview_path) {
                                Ok(_) => {
                                    let _ = sender_bg.send("SEQ_IMAGE_READY".to_string());
                                }
                                Err(e) => {
                                    eprintln!(
                                        "Failed to convert sequence image for preview: {}",
                                        e
                                    );
                                }
                            }

                            let stack_light = |path: &Path| {
                                if let Some(live) = &live_stack_bg {
                                    live.light_saved(LightFrame {
                                        path: path.to_path_buf(),
                                        target: target_bg.clone(),
                                        date: date_bg.clone(),
                                        exposure_s: exp_bg,
                                    });
                                }
                            };

                            let script_path = find_raw_tools();
                            let script_str = script_path.to_str().unwrap_or("scripts/raw_tools.py");
                            let ra_str = ra_bg.map(|v| format!("{v:.6}")).unwrap_or_default();
                            let dec_str = dec_bg.map(|v| format!("{v:.6}")).unwrap_or_default();

                            if ext_lower == "fits" || ext_lower == "fit" {
                                // Native INDI FITS: preserve pixel data bit-for-bit, enrich header in-place.
                                let gain_str = gain_bg
                                    .map(|g| format!("{g:.1}"))
                                    .unwrap_or_else(|| format!("{iso_bg}"));
                                let offset_str = offset_bg
                                    .map(|o| format!("{o:.1}"))
                                    .unwrap_or_default();
                                let out = std::process::Command::new("python3")
                                    .arg(script_str)
                                    .args([
                                        "enrich_fits",
                                        new_path.to_str().unwrap_or(""),
                                        &target_bg,
                                        &ra_str,
                                        &dec_str,
                                        &format!("{focal_bg:.3}"),
                                        &format!("{pixel_bg:.3}"),
                                        &format!("{exp_bg:.3}"),
                                        &gain_str,
                                        &offset_str,
                                        &camera_model_bg,
                                        &frame_type_bg,
                                    ])
                                    .output();
                                match out {
                                    Ok(o) if o.status.success() => {
                                        let stem = new_path
                                            .file_name()
                                            .unwrap_or_default()
                                            .to_string_lossy();
                                        let _ = sender_bg.send(format!("FITS saved: {stem}"));
                                    }
                                    Ok(o) => eprintln!(
                                        "FITS enrichment failed: {}",
                                        String::from_utf8_lossy(&o.stderr)
                                    ),
                                    Err(e) => eprintln!("raw_tools.py spawn error: {e}"),
                                }
                                // The pixels are good even if the header could not be completed.
                                stack_light(&new_path);
                            } else {
                                // Auto-convert DSLR RAW → 16-bit Bayer FITS with mount metadata for Siril
                                let fits_path = new_path.with_extension("fits");
                                if !fits_path.exists() {
                                    let out = std::process::Command::new("python3")
                                        .arg(script_str)
                                        .args([
                                            "tiff", // command still named "tiff", now outputs FITS
                                            new_path.to_str().unwrap_or(""),
                                            fits_path.to_str().unwrap_or(""),
                                            &target_bg,
                                            &ra_str,
                                            &dec_str,
                                            &format!("{focal_bg:.3}"),
                                            &format!("{pixel_bg:.3}"),
                                            &format!("{exp_bg:.3}"),
                                            &format!("{iso_bg}"),
                                        ])
                                        .output();
                                    match out {
                                        Ok(o) if o.status.success() => {
                                            let stem = fits_path
                                                .file_name()
                                                .unwrap_or_default()
                                                .to_string_lossy();
                                            let _ = sender_bg.send(format!("FITS saved: {stem}"));
                                            stack_light(&fits_path);
                                            // Delete the RAW — only the FITS is kept.
                                            if let Err(e) = std::fs::remove_file(&new_path) {
                                                eprintln!(
                                                    "Failed to delete RAW {}: {e}",
                                                    new_path.display()
                                                );
                                            }
                                        }
                                        Ok(o) => eprintln!(
                                            "FITS conversion failed: {}",
                                            String::from_utf8_lossy(&o.stderr)
                                        ),
                                        Err(e) => eprintln!("raw_tools.py spawn error: {e}"),
                                    }
                                }
                            }
                        }
                    }

                    let msg_done = format!("Captured frame {}/{}", idx, total);
                    println!("{}", msg_done);
                    let _ = sender_bg.send(msg_done);
                }));
            }

            // Track completed light frames for auto-recenter and dithering
            if matches!(item.item_type, SequenceType::Light) {
                light_counter += 1;

                if is_running.load(Ordering::Relaxed)
                    && !should_pause.load(Ordering::Relaxed)
                    && i + 1 < item.count
                {
                    if let (Some(p), Some(gs)) = (phd2, guide_settings) {
                        if gs.dither_enabled
                            && gs.dither_every > 0
                            && light_counter % gs.dither_every == 0
                            && p.is_connected().await
                            && p.status().await.app_state == "Guiding"
                        {
                            let _ = sender.send(format!(
                                "Dithering ({:.1} px)...",
                                gs.dither_pixels
                            ));
                            match p
                                .dither_and_wait(
                                    gs.dither_pixels,
                                    gs.dither_ra_only,
                                    gs,
                                    Some(is_running.as_ref()),
                                )
                                .await
                            {
                                Ok(()) => {
                                    let _ = sender.send("Dither settled.".to_string());
                                }
                                Err(e) => {
                                    let msg = format!(
                                        "Dither warning: {e}. Continuing sequence."
                                    );
                                    eprintln!("{msg}");
                                    let _ = sender.send(msg);
                                }
                            }
                        }
                    }
                }
            }

            // Check pause AFTER capture (so we can pause between frames)
            if should_pause.load(Ordering::Relaxed) {
                let msg = "Sequence paused manually.".to_string();
                println!("{}", msg);
                let _ = sender.send(msg);
                return Ok(());
            }
        }
    }

    // Wait for the last background rename/convert task to finish before
    // announcing completion.
    if let Some(task) = prev_post_task.take() {
        if let Err(e) = task.await {
            eprintln!("Background FITS task panicked: {}", e);
        }
    }

    // Not "Sequence complete": more targets may follow.
    let msg = format!("{target}: {total_count} frames captured.");
    println!("{}", msg);
    let _ = sender.send(msg);

    Ok(())
}
