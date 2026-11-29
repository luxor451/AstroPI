//! Simulation mode: test the whole stack when the sky does not cooperate.
//!
//! Enabled with `ASTROPI_SIM=1`. The mount is INDI's `indi_simulator_telescope`
//! (slews, tracking, sync, park and pier side behave like a real INDI mount), and
//! the DSLR is replaced by [`SimCamera`], which asks the simulated mount where it
//! points and renders that patch of sky from survey data (CDS hips2fits, DSS2 by
//! default) via `scripts/sim_camera.py`. Frames are written as DNG raws, so the
//! rest of the backend (preview, plate solving, FITS/TIFF, gallery) runs unchanged.
//!
//! Environment (all optional):
//! * `ASTROPI_SIM=1` — turn simulation on.
//! * `ASTROPI_STORAGE` — storage root instead of `/media/mmcblk1p1` (any mode;
//!   defaults to `./sim_storage` in sim mode).
//! * `ASTROPI_SIM_POINTING_ERROR=<ra_arcmin>,<dec_arcmin>` — initial mount model
//!   error in coordinate arcminutes (default `30,-20`); a sync removes it, as on a
//!   real mount, so closed-loop GoTo has something to correct.
//! * `ASTROPI_SIM_SENSOR=<w>x<h>` — simulated sensor in pixels (default `3000x2000`).
//!   The plate scale follows the focal length and pixel size set in the app.
//! * `ASTROPI_SIM_ROTATION=<deg>` — camera angle (default 0; +180° on the other pier side).
//! * `ASTROPI_SIM_TIME_SCALE=<f>` — exposure wall-time multiplier (default 1; 0 = instant).
//! * `ASTROPI_SIM_HIPS=<id>` — HiPS survey (default `CDS/P/DSS2/color`).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use eqmod_communication::{IndiClient, PierSide};

pub const SIM_MOUNT_DEVICE: &str = "Telescope Simulator";
const REAL_MOUNT_DEVICE: &str = "EQMod Mount";
const INDI_PORT: u16 = 7624;
const SIDEREAL_ARCSEC_PER_S: f64 = 15.041;

fn env_flag(name: &str) -> bool {
    std::env::var(name)
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
        .unwrap_or(false)
}

fn env_f64(name: &str, default: f64) -> f64 {
    std::env::var(name).ok().and_then(|v| v.trim().parse().ok()).unwrap_or(default)
}

static ENABLED: LazyLock<bool> = LazyLock::new(|| env_flag("ASTROPI_SIM"));

/// True when the backend runs against the simulated mount and camera.
pub fn enabled() -> bool {
    *ENABLED
}

/// INDI device name of the mount the backend drives.
pub fn mount_device() -> &'static str {
    if enabled() { SIM_MOUNT_DEVICE } else { REAL_MOUNT_DEVICE }
}

/// Drivers `indiserver` is started with.
pub fn indi_drivers() -> &'static [&'static str] {
    if enabled() {
        &["indi_simulator_telescope"]
    } else {
        &["indi_eqmod_telescope", "indi_v4l2_ccd"]
    }
}

/// Root for captures, previews and FITS: `ASTROPI_STORAGE`, else `./sim_storage`
/// in sim mode, else the Radxa SD card.
pub fn storage_root() -> PathBuf {
    std::env::var("ASTROPI_STORAGE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(if enabled() { "sim_storage" } else { "/media/mmcblk1p1" })
        })
}

/// `storage_root()/<sub>`.
pub fn storage(sub: &str) -> PathBuf {
    storage_root().join(sub)
}

// ── Optics mirrored from the app settings ───────────────────────────────────

#[derive(Clone, Copy)]
struct Optics {
    focal_mm: f64,
    pixel_um: f64,
}

static OPTICS: LazyLock<Mutex<Optics>> = LazyLock::new(|| {
    let d = crate::state::CameraGlobalSettings::default();
    Mutex::new(Optics { focal_mm: d.focal_length_mm, pixel_um: d.pixel_size_micron })
});

/// Keep the simulated optics in step with the app's camera settings, so the
/// solver's expected plate scale matches the rendered frames.
pub fn set_optics(focal_mm: f64, pixel_um: f64) {
    if focal_mm > 0.0 && pixel_um > 0.0 {
        if let Ok(mut o) = OPTICS.lock() {
            *o = Optics { focal_mm, pixel_um };
        }
    }
}

// ── Mount model: where the scope really points vs what the mount reports ──

/// `true (J2000) = to_j2000(reported EOD) + err`, in coordinate degrees.
struct MountModel {
    err_ra_deg: f64,
    err_dec_deg: f64,
}

static MODEL: LazyLock<Mutex<MountModel>> = LazyLock::new(|| {
    let (ra, dec) = std::env::var("ASTROPI_SIM_POINTING_ERROR")
        .ok()
        .and_then(|v| {
            let mut it = v.split(',').map(|s| s.trim().parse::<f64>());
            match (it.next(), it.next()) {
                (Some(Ok(a)), Some(Ok(b))) => Some((a, b)),
                _ => None,
            }
        })
        .unwrap_or((30.0, -20.0));
    Mutex::new(MountModel { err_ra_deg: ra / 60.0, err_dec_deg: dec / 60.0 })
});

/// Record a mount sync. Sync re-labels the mount's coordinates without moving
/// it, so the sky it sees must stay the same: fold the jump into the model error.
pub fn note_sync(before_ra_h: f64, before_dec: f64, synced_ra_h: f64, synced_dec: f64) {
    if !enabled() {
        return;
    }
    let (b_ra, b_dec) = eod_to_j2000(before_ra_h * 15.0, before_dec);
    let (s_ra, s_dec) = eod_to_j2000(synced_ra_h * 15.0, synced_dec);
    if let Ok(mut m) = MODEL.lock() {
        m.err_ra_deg = wrap180(m.err_ra_deg + b_ra - s_ra);
        m.err_dec_deg += b_dec - s_dec;
        println!(
            "[sim] sync: mount model error now RA {:+.2}′ Dec {:+.2}′",
            m.err_ra_deg * 60.0,
            m.err_dec_deg * 60.0
        );
    }
}

fn true_pointing_j2000(reported_ra_h: f64, reported_dec: f64) -> (f64, f64) {
    let (ra, dec) = eod_to_j2000(reported_ra_h * 15.0, reported_dec);
    let m = MODEL.lock().map(|m| (m.err_ra_deg, m.err_dec_deg)).unwrap_or((0.0, 0.0));
    let mut dec = dec + m.1;
    let mut ra = ra + m.0;
    if dec > 90.0 {
        dec = 180.0 - dec;
        ra += 180.0;
    } else if dec < -90.0 {
        dec = -180.0 - dec;
        ra += 180.0;
    }
    (ra.rem_euclid(360.0), dec)
}

fn wrap180(deg: f64) -> f64 {
    let w = deg.rem_euclid(360.0);
    if w > 180.0 { w - 360.0 } else { w }
}

/// Julian centuries since J2000.0 for the current system time.
fn centuries_since_j2000() -> f64 {
    let unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    (unix / 86400.0 + 2440587.5 - 2451545.0) / 36525.0
}

/// IAU 1976 precession angles (ζ, z, θ) in radians.
fn precession_angles(t: f64) -> (f64, f64, f64) {
    let a = (1.0_f64 / 3600.0).to_radians();
    let zeta = (2306.2181 * t + 0.30188 * t * t + 0.017998 * t * t * t) * a;
    let z = (2306.2181 * t + 1.09468 * t * t + 0.018203 * t * t * t) * a;
    let theta = (2004.3109 * t - 0.42665 * t * t - 0.041833 * t * t * t) * a;
    (zeta, z, theta)
}

/// Mean equator of date → J2000 (degrees). Inverse of the app's `j2000ToDate`.
fn eod_to_j2000(ra_deg: f64, dec_deg: f64) -> (f64, f64) {
    eod_to_j2000_at(ra_deg, dec_deg, centuries_since_j2000())
}

fn eod_to_j2000_at(ra_deg: f64, dec_deg: f64, t: f64) -> (f64, f64) {
    let (zeta, z, theta) = precession_angles(t);
    let (ra, dec) = (ra_deg.to_radians() - z, dec_deg.to_radians());
    let a = dec.cos() * ra.sin();
    let b = theta.cos() * dec.cos() * ra.cos() + theta.sin() * dec.sin();
    let c = -theta.sin() * dec.cos() * ra.cos() + theta.cos() * dec.sin();
    let ra0 = a.atan2(b) - zeta;
    (ra0.to_degrees().rem_euclid(360.0), c.clamp(-1.0, 1.0).asin().to_degrees())
}

// ── Simulated camera ────────────────────────────────────────────────────────

static FRAME_COUNTER: AtomicU32 = AtomicU32::new(0);

pub struct SimCamera {
    width: u32,
    height: u32,
}

struct MountView {
    ra_h: f64,
    dec: f64,
    status: String,
    pier: PierSide,
}

impl SimCamera {
    pub fn new() -> Self {
        let (width, height) = std::env::var("ASTROPI_SIM_SENSOR")
            .ok()
            .and_then(|v| {
                let (w, h) = v.trim().split_once(['x', 'X'])?;
                Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
            })
            .unwrap_or((3000, 2000));
        Self { width, height }
    }

    pub fn model(&self) -> String {
        "AstroPI Simulated DSLR".to_string()
    }

    /// Ask the simulated mount where it points. A fresh INDI connection per frame
    /// keeps this independent of `AppState`'s locks and survives INDI restarts.
    async fn read_mount(&self) -> Result<MountView, String> {
        let client = IndiClient::new("localhost", INDI_PORT, SIM_MOUNT_DEVICE, None)
            .await
            .map_err(|e| format!("simulated mount not reachable: {e}"))?;
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let props = client.list_properties().await;
            if props.iter().any(|p| p == "EQUATORIAL_EOD_COORD")
                && props.iter().any(|p| p == "TELESCOPE_PIER_SIDE")
            {
                break;
            }
            if Instant::now() > deadline {
                return Err("simulated mount did not report its coordinates (is it connected?)".into());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let (ra_h, dec) = client.get_coordinates().await;
        Ok(MountView {
            ra_h,
            dec,
            status: client.get_mount_status().await,
            pier: client.get_pier_side().await,
        })
    }

    /// Same contract as `CameraController::take_photo`: expose, write the raw into
    /// `save_path`, return its path. `cancel_flag` is inverted like the real one
    /// (`false` = stop early); an early stop still yields a (shorter) frame.
    pub async fn take_photo(
        &self,
        iso: u64,
        _aperture: Option<f64>,
        exposure_seconds: f64,
        save_path: &Path,
        cancel_flag: Option<&AtomicBool>,
    ) -> Result<PathBuf, String> {
        let start = Instant::now();
        let mount = self.read_mount().await?;
        let optics = OPTICS.lock().map(|o| *o).unwrap_or(Optics { focal_mm: 714.0, pixel_um: 6.0 });
        let scale = 206.265 * optics.pixel_um / optics.focal_mm; // arcsec / px
        let (ra, dec) = true_pointing_j2000(mount.ra_h, mount.dec);
        let base_rot = env_f64("ASTROPI_SIM_ROTATION", 0.0);
        let rotation = if mount.pier == PierSide::West { base_rot + 180.0 } else { base_rot };
        // Not tracking (idle, parked, slewing) → stars trail along RA.
        let trail_px = if mount.status == "TRACKING" {
            0.0
        } else {
            (SIDEREAL_ARCSEC_PER_S * dec.to_radians().cos().abs() * exposure_seconds / scale).min(80.0)
        };

        std::fs::create_dir_all(save_path).map_err(|e| format!("create {}: {e}", save_path.display()))?;
        let n = FRAME_COUNTER.fetch_add(1, Ordering::Relaxed) + 1;
        let out = save_path.join(format!("SIM_{n:04}.DNG"));

        println!(
            "[sim] expose {exposure_seconds}s ISO {iso}: mount RA {:.4}h Dec {:.4}° ({}, {}) → sky J2000 RA {ra:.4}° Dec {dec:.4}°, \
             {scale:.3}″/px, rot {rotation:.0}°, trail {trail_px:.0}px",
            mount.ra_h, mount.dec, mount.status, mount.pier
        );

        let script = crate::astrometry_solver::find_raw_tools().with_file_name("sim_camera.py");
        let hips = std::env::var("ASTROPI_SIM_HIPS").unwrap_or_else(|_| "CDS/P/DSS2/color".into());
        let args: Vec<String> = vec![
            script.to_string_lossy().into_owned(),
            "--ra".into(), format!("{ra:.6}"),
            "--dec".into(), format!("{dec:.6}"),
            "--scale".into(), format!("{scale:.5}"),
            "--width".into(), self.width.to_string(),
            "--height".into(), self.height.to_string(),
            "--rotation".into(), format!("{rotation:.3}"),
            "--exposure".into(), format!("{exposure_seconds}"),
            "--iso".into(), iso.to_string(),
            "--trail-px".into(), format!("{trail_px:.1}"),
            "--hips".into(), hips,
            "--model".into(), self.model(),
            "--out".into(), out.to_string_lossy().into_owned(),
        ];
        // Render while the "shutter" is open.
        let render = tokio::task::spawn_blocking(move || std::process::Command::new("python3").args(&args).output());

        let wall = Duration::from_secs_f64((exposure_seconds * env_f64("ASTROPI_SIM_TIME_SCALE", 1.0)).max(0.0));
        while start.elapsed() < wall {
            if cancel_flag.is_some_and(|f| !f.load(Ordering::Relaxed)) {
                println!("[sim] exposure stopped early");
                break;
            }
            tokio::time::sleep(Duration::from_millis(100).min(wall.saturating_sub(start.elapsed()))).await;
        }

        let output = render
            .await
            .map_err(|e| format!("sim render task failed: {e}"))?
            .map_err(|e| format!("failed to run sim_camera.py: {e}"))?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let reply: serde_json::Value = serde_json::from_str(stdout.trim()).map_err(|_| {
            format!(
                "sim_camera.py failed: {}{}",
                stdout.trim(),
                String::from_utf8_lossy(&output.stderr).trim()
            )
        })?;
        if reply["success"].as_bool() != Some(true) {
            return Err(format!("sim_camera.py: {}", reply["error"].as_str().unwrap_or("unknown error")));
        }
        println!(
            "[sim] frame {} ready in {:.1}s (survey {})",
            out.display(),
            start.elapsed().as_secs_f64(),
            if reply["cache_hit"].as_bool() == Some(true) { "cached" } else { "downloaded" }
        );
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Forward J2000 → date, same formulas as the app's `j2000ToDate`.
    fn j2000_to_eod_at(ra_deg: f64, dec_deg: f64, t: f64) -> (f64, f64) {
        let (zeta, z, theta) = precession_angles(t);
        let (ra, dec) = (ra_deg.to_radians() + zeta, dec_deg.to_radians());
        let a = dec.cos() * ra.sin();
        let b = theta.cos() * dec.cos() * ra.cos() - theta.sin() * dec.sin();
        let c = theta.sin() * dec.cos() * ra.cos() + theta.cos() * dec.sin();
        ((a.atan2(b) + z).to_degrees().rem_euclid(360.0), c.asin().to_degrees())
    }

    #[test]
    fn precession_round_trip() {
        for &(ra, dec) in &[(0.0, 0.0), (250.42, 36.46), (37.95, 89.26), (180.0, -60.0), (359.9, 10.0)] {
            let (r1, d1) = j2000_to_eod_at(ra, dec, 0.269);
            let (r2, d2) = eod_to_j2000_at(r1, d1, 0.269);
            let sep = (wrap180(r2 - ra) * dec.to_radians().cos()).hypot(d2 - dec) * 3600.0;
            assert!(sep < 0.01, "round trip off by {sep}″ at ({ra}, {dec})");
        }
    }

    #[test]
    fn precession_magnitude_2026() {
        // Pole of date is ~9′ from the J2000 pole in 2026 (t ≈ 0.269).
        let (_, dec) = eod_to_j2000_at(0.0, 90.0, 0.269);
        let off = (90.0 - dec) * 60.0;
        assert!((off - 9.0).abs() < 0.3, "pole offset {off}′");
    }
}
