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
//! * `ASTROPI_SIM_POINTING_ERROR=<ra_arcmin>,<dec_arcmin>` — initial mount index
//!   error in coordinate arcminutes (default `30,-90`); a sync removes it, as on a
//!   real mount, so closed-loop GoTo has something to correct. The Dec part also puts
//!   the camera 1.5° off the RA axis at home, which polar alignment needs.
//! * `ASTROPI_SIM_POLAR_ERROR=<alt_arcmin>,<az_arcmin>` — RA-axis misalignment
//!   (default `25,-40`; alt > 0 = axis above the pole, az > 0 = west of it). Turn the
//!   "knobs" with `POST /sim/polar_error`, read the truth with `GET /sim/state`.
//! * `ASTROPI_SIM_SENSOR=<w>x<h>` — simulated sensor in pixels (default `3000x2000`).
//!   The plate scale follows the focal length and pixel size set in the app.
//! * `ASTROPI_SIM_ROTATION=<deg>` — initial camera rotation about the optical axis
//!   (default 0), as the solver reports it: position angle of image-up, east of north.
//!   +180° on pier West. Change it live with `POST /sim/rotation`.
//! * `ASTROPI_SIM_TIME_SCALE=<f>` — exposure wall-time multiplier (default 1; 0 = instant).
//! * `ASTROPI_SIM_HIPS=<id>` — HiPS survey (default `CDS/P/DSS2/color`).
//! * `ASTROPI_SIM_PHD2=<path>` — PHD2 executable (default `phd2`). When started
//!   on demand from the app, sim mode launches it with HOME=`<storage>/phd2-home`
//!   and its Simulator camera; the backend's PHD2 client connects on 127.0.0.1:4400.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use eqmod_communication::{IndiClient, PierSide};

pub const SIM_MOUNT_DEVICE: &str = "Telescope Simulator";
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

/// Drivers `indiserver` always starts with, besides the chosen mount and camera
/// drivers (`mount_config`): the V4L2 guide camera, none in sim mode.
pub fn indi_drivers() -> &'static [&'static str] {
    if enabled() {
        &[]
    } else {
        &["indi_v4l2_ccd"]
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

/// Pixel size the simulated sensor currently uses (follows the app settings).
pub fn pixel_size_um() -> f64 {
    OPTICS.lock().map(|o| o.pixel_um).unwrap_or(6.0)
}

// ── Mount model: where the scope really points vs what the mount reports ──
//
// Earth-fixed equatorial frame: e = vec(RA − LST, Dec), x = meridian, y = east,
// z = celestial pole. The INDI simulator reports (RA, Dec) in the mount's own axis
// frame. Two errors turn that into where the camera really points:
//  • index error (iRA, iDec): encoder offsets. A sync removes it, like a real mount.
//    It also leaves the camera off the RA axis at home (Dec 90), which the app's
//    polar alignment circle fit needs.
//  • polar misalignment: the whole mount is rotated by the knobs,
//    K = R_zenith(β)·R_eastwest(α) (the knob model of the app's polarMath.ts).
//  true = K · vec(RA + iRA − LST, Dec + iDec), then precessed to J2000.
// With a polar error the true pointing drifts while the mount "tracks", as it should.

/// Simulated mount errors and site, as served by `GET /sim/state`.
#[derive(Clone, Copy, serde::Serialize)]
pub struct SimState {
    /// Mount index error in coordinate arcmin; syncs change it.
    pub index_ra_arcmin: f64,
    pub index_dec_arcmin: f64,
    /// RA-axis misalignment in arcmin on the sky: alt > 0 = axis above the pole,
    /// az > 0 = axis west of the pole (the app then says "lower" / "move east").
    pub polar_alt_arcmin: f64,
    pub polar_az_arcmin: f64,
    /// Camera rotation about the optical axis, degrees [0, 360): the position angle
    /// of image-up east of north that the solver reports on pier East (+180° on West).
    pub rotation_deg: f64,
    /// Site, mirrored from the app's location (needed for LST and the az knob axis).
    pub latitude: f64,
    pub longitude: f64,
}

fn env_pair(name: &str, default: (f64, f64)) -> (f64, f64) {
    std::env::var(name)
        .ok()
        .and_then(|v| {
            let mut it = v.split(',').map(|s| s.trim().parse::<f64>());
            match (it.next(), it.next()) {
                (Some(Ok(a)), Some(Ok(b))) => Some((a, b)),
                _ => None,
            }
        })
        .unwrap_or(default)
}

fn initial_errors(site: (f64, f64)) -> SimState {
    let (index_ra_arcmin, index_dec_arcmin) = env_pair("ASTROPI_SIM_POINTING_ERROR", (30.0, -90.0));
    let (polar_alt_arcmin, polar_az_arcmin) = env_pair("ASTROPI_SIM_POLAR_ERROR", (25.0, -40.0));
    SimState {
        index_ra_arcmin,
        index_dec_arcmin,
        polar_alt_arcmin,
        polar_az_arcmin,
        rotation_deg: env_f64("ASTROPI_SIM_ROTATION", 0.0).rem_euclid(360.0),
        latitude: site.0,
        longitude: site.1,
    }
}

static MODEL: LazyLock<Mutex<SimState>> = LazyLock::new(|| Mutex::new(initial_errors((0.0, 0.0))));

fn model() -> SimState {
    *MODEL.lock().unwrap_or_else(|e| e.into_inner())
}

fn update_model(f: impl FnOnce(&mut SimState)) -> SimState {
    let mut m = MODEL.lock().unwrap_or_else(|e| e.into_inner());
    f(&mut m);
    *m
}

/// Restore the start-up errors (env defaults); keeps the site.
pub fn reset() -> SimState {
    update_model(|m| *m = initial_errors((m.latitude, m.longitude)))
}

pub fn set_location(latitude: f64, longitude: f64) {
    update_model(|m| {
        m.latitude = latitude;
        m.longitude = longitude;
    });
}

/// "Turn the knobs": set the polar error absolutely and/or adjust it by a delta.
pub fn set_polar_error(alt: Option<f64>, az: Option<f64>, d_alt: Option<f64>, d_az: Option<f64>) -> SimState {
    update_model(|m| {
        if let Some(v) = alt {
            m.polar_alt_arcmin = v;
        }
        if let Some(v) = az {
            m.polar_az_arcmin = v;
        }
        m.polar_alt_arcmin += d_alt.unwrap_or(0.0);
        m.polar_az_arcmin += d_az.unwrap_or(0.0);
    })
}

/// Turn the camera in its ring: set the rotation absolutely and/or adjust it by a delta.
pub fn set_rotation(deg: Option<f64>, d_deg: Option<f64>) -> SimState {
    update_model(|m| {
        if let Some(v) = deg.filter(|v| v.is_finite()) {
            m.rotation_deg = v;
        }
        m.rotation_deg = (m.rotation_deg + d_deg.filter(|v| v.is_finite()).unwrap_or(0.0)).rem_euclid(360.0);
    })
}

/// Rotation the plate solver should report for a frame taken on `pier`, in (−180, 180].
fn expected_solver_rotation(m: &SimState, pier: PierSide) -> f64 {
    let r = m.rotation_deg + if pier == PierSide::West { 180.0 } else { 0.0 };
    let w = wrap180(r);
    if w <= -180.0 { 180.0 } else { w }
}

type V3 = [f64; 3];

fn v3(ra_deg: f64, dec_deg: f64) -> V3 {
    let (r, d) = (ra_deg.to_radians(), dec_deg.to_radians());
    [d.cos() * r.cos(), d.cos() * r.sin(), d.sin()]
}

fn to_radec(v: V3) -> (f64, f64) {
    (v[1].atan2(v[0]).to_degrees().rem_euclid(360.0), v[2].clamp(-1.0, 1.0).asin().to_degrees())
}

/// Rodrigues: rotate `v` right-handed about unit axis `k` by `ang` radians.
fn rotate(v: V3, k: V3, ang: f64) -> V3 {
    let (c, s) = (ang.cos(), ang.sin());
    let d = k[0] * v[0] + k[1] * v[1] + k[2] * v[2];
    let x = [k[1] * v[2] - k[2] * v[1], k[2] * v[0] - k[0] * v[2], k[0] * v[1] - k[1] * v[0]];
    std::array::from_fn(|i| v[i] * c + x[i] * s + k[i] * d * (1.0 - c))
}

/// Apply the polar misalignment (rigid rotation of the mount) to a mount-frame vector.
fn apply_knobs(m: &SimState, v: V3) -> V3 {
    let zen = v3(0.0, m.latitude);
    let ew = [0.0, 1.0, 0.0]; // east, horizontal, ⟂ meridian
    let alpha = (m.polar_alt_arcmin / 60.0).to_radians(); // + raises the axis
    // + moves it west; the az knob turns about the zenith, so an on-sky offset
    // needs β scaled by the (already tilted) axis altitude.
    let axis_alt = (m.latitude.abs() + m.polar_alt_arcmin / 60.0).to_radians();
    let beta = (m.polar_az_arcmin / 60.0).to_radians() / axis_alt.cos().abs().max(0.05);
    rotate(rotate(v, ew, alpha), zen, beta)
}

/// Local sidereal time (degrees) from the system clock and east longitude.
fn lst_deg(longitude: f64) -> f64 {
    let unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let d = unix / 86400.0 + 2440587.5 - 2451545.0;
    let t = d / 36525.0;
    let gmst = 280.46061837 + 360.98564736629 * d + 0.000387933 * t * t - t * t * t / 38710000.0;
    (gmst + longitude).rem_euclid(360.0)
}

/// Mount-frame direction (Earth frame, before the knobs) for a reported position.
fn mount_vector(m: &SimState, lst: f64, ra_h: f64, dec: f64) -> V3 {
    v3(ra_h * 15.0 + m.index_ra_arcmin / 60.0 - lst, dec + m.index_dec_arcmin / 60.0)
}

/// Record a mount sync. A sync relabels the mount's coordinates without moving
/// it, so re-derive the index error that keeps the physical pointing unchanged.
pub fn note_sync(before_ra_h: f64, before_dec: f64, synced_ra_h: f64, synced_dec: f64) {
    if !enabled() {
        return;
    }
    let m = update_model(|m| {
        let lst = lst_deg(m.longitude);
        let (ra_m, dec_m) = to_radec(mount_vector(m, lst, before_ra_h, before_dec));
        m.index_dec_arcmin = (dec_m - synced_dec) * 60.0;
        m.index_ra_arcmin = wrap180(ra_m + lst - synced_ra_h * 15.0) * 60.0;
    });
    println!(
        "[sim] sync: mount index error now RA {:+.2}′ Dec {:+.2}′",
        m.index_ra_arcmin, m.index_dec_arcmin
    );
}

/// Where the camera really points (J2000 degrees) for the mount's reported position.
fn true_pointing_j2000(reported_ra_h: f64, reported_dec: f64) -> (f64, f64) {
    let m = model();
    let lst = lst_deg(m.longitude);
    let t = apply_knobs(&m, mount_vector(&m, lst, reported_ra_h, reported_dec));
    let (ra_e, dec) = to_radec(t);
    eod_to_j2000(ra_e + lst, dec)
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

// ── Guiding: real PHD2 with its built-in Simulator camera ──────────────────

static PHD2: LazyLock<Mutex<Option<std::process::Child>>> = LazyLock::new(|| Mutex::new(None));

/// PHD2's private HOME in sim mode, so its `.PHDGuidingV2` never touches the
/// user's real PHD2 configuration.
pub fn phd2_home() -> PathBuf {
    let p = storage_root().join("phd2-home");
    std::path::absolute(&p).unwrap_or(p)
}

/// Equipment profile: PHD2's Simulator camera guiding through "On-camera" (its
/// simulated ST4 port), JSON-RPC server on (port 4400).
/// `ConfigVersion` marks the config as existing, so PHD2 skips its first-light
/// profile wizard; `StarMinHFD` is lowered because the Simulator's star is small
/// at this plate scale and was otherwise dropped as "low HFD".
const PHD2_SIM_PROFILE: &str = "\
currentProfile=1
ServerMode=1
ConfigVersion=2001

[profile/1]
name=AstroPI Sim

[profile/1/camera]
LastMenuChoice=Simulator
pixelsize=2.9

[profile/1/scope]
LastMenuChoice=On-camera

[profile/1/frame]
focalLength=182

[profile/1/guider]
StarMinHFD=0.5
";

/// (Re)start PHD2 for sim mode. The executable is `phd2` on `$PATH` unless
/// `ASTROPI_SIM_PHD2` names another one; without a display it runs under xvfb-run.
pub fn start_phd2() -> Result<String, String> {
    stop_phd2();
    let home = phd2_home();
    std::fs::create_dir_all(&home).map_err(|e| format!("create {}: {e}", home.display()))?;
    let ini = home.join(".PHDGuidingV2");
    if !ini.exists() {
        std::fs::write(&ini, PHD2_SIM_PROFILE).map_err(|e| format!("write {}: {e}", ini.display()))?;
    }
    let exe = std::env::var("ASTROPI_SIM_PHD2").unwrap_or_else(|_| "phd2".into());
    let found = if exe.contains('/') {
        Path::new(&exe).is_file()
    } else {
        std::env::var_os("PATH")
            .is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(&exe).is_file()))
    };
    if !found {
        return Err(format!(
            "PHD2 not found ({exe}). Install it (e.g. `yay -S phd2`) or set ASTROPI_SIM_PHD2 to simulate guiding."
        ));
    }
    let headless = std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none();
    let mut cmd = if headless {
        let mut c = std::process::Command::new("xvfb-run");
        c.args(["--auto-servernum", "--server-args=-screen 0 1024x768x24", &exe]);
        c
    } else {
        std::process::Command::new(&exe)
    };
    cmd.env("HOME", &home)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let child = cmd.spawn().map_err(|e| format!("could not start PHD2 ({exe}): {e}"))?;
    let msg = format!(
        "[sim] PHD2 started (PID {}, Simulator camera, config {})",
        child.id(),
        ini.display()
    );
    *PHD2.lock().unwrap_or_else(|e| e.into_inner()) = Some(child);
    Ok(msg)
}

pub fn stop_phd2() {
    if let Some(mut child) = PHD2.lock().unwrap_or_else(|e| e.into_inner()).take() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

// ── Truth for the control page ───────────────────────────────────────────────

static SIM_INDI: LazyLock<tokio::sync::Mutex<Option<IndiClient>>> =
    LazyLock::new(|| tokio::sync::Mutex::new(None));

/// Ask the simulated mount where it thinks it points. Reuses a cached INDI
/// connection independent of `AppState`'s locks and reconnects on INDI restarts.
async fn read_sim_mount() -> Result<MountView, String> {
    let client = {
        let mut guard = SIM_INDI.lock().await;
        if let Some(existing) = guard.as_ref().filter(|c| c.is_connected()) {
            existing.clone()
        } else {
            let fresh = IndiClient::new("localhost", INDI_PORT, SIM_MOUNT_DEVICE, None)
                .await
                .map_err(|e| format!("simulated mount not reachable: {e}"))?;
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                let props = fresh.list_properties().await;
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
            *guard = Some(fresh.clone());
            fresh
        }
    };
    let (ra_h, dec) = client.get_coordinates().await;
    Ok(MountView {
        ra_h,
        dec,
        status: client.get_mount_status().await,
        pier: client.get_pier_side().await,
    })
}

/// Everything the control page shows: the model state, what the mount reports,
/// and where the camera really points.
pub async fn snapshot() -> serde_json::Value {
    let m = model();
    let mut v = serde_json::to_value(m).unwrap_or_default();
    let lst = lst_deg(m.longitude);
    v["lst_h"] = (lst / 15.0).into();
    match read_sim_mount().await {
        Ok(mount) => {
            let (t_ra, t_dec) = true_pointing_j2000(mount.ra_h, mount.dec);
            let (r_ra, r_dec) = eod_to_j2000(mount.ra_h * 15.0, mount.dec);
            let sep = {
                let (a, b) = (v3(t_ra, t_dec), v3(r_ra, r_dec));
                (a[0] * b[0] + a[1] * b[1] + a[2] * b[2]).clamp(-1.0, 1.0).acos().to_degrees() * 60.0
            };
            v["mount"] = serde_json::json!({
                "ra_h": mount.ra_h,
                "dec": mount.dec,
                "ha_h": wrap180(lst - mount.ra_h * 15.0) / 15.0,
                "status": mount.status,
                "pier": mount.pier.to_string(),
            });
            v["camera"] = serde_json::json!({
                "ra_deg": t_ra,
                "dec_deg": t_dec,
                "offset_from_reported_arcmin": sep,
                "solver_rotation_deg": expected_solver_rotation(&m, mount.pier),
            });
        }
        Err(e) => v["error"] = e.into(),
    }
    v
}

/// The mount was put back in its mechanical home position: syncs are forgotten,
/// so the camera is off the RA axis again by the start-up index error. Keeps the
/// polar error (the knobs did not move).
pub fn rehome() -> SimState {
    update_model(|m| {
        let init = initial_errors((m.latitude, m.longitude));
        m.index_ra_arcmin = init.index_ra_arcmin;
        m.index_dec_arcmin = init.index_dec_arcmin;
    })
}

/// LST in hours for the site the sim knows (for the home GoTo).
pub fn lst_hours() -> f64 {
    lst_deg(model().longitude) / 15.0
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

    /// Sensor size in pixels (width, height).
    pub fn sensor(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    async fn read_mount(&self) -> Result<MountView, String> {
        read_sim_mount().await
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
        let rotation = expected_solver_rotation(&model(), mount.pier);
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
            // hips2fits uses opposite sign for sky position angle; negating
            // makes the rendered image and solver report matching `rotation`.
            "--rotation".into(), format!("{:.3}", -rotation),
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

    fn site(lat: f64, alt: f64, az: f64) -> SimState {
        SimState { index_ra_arcmin: 0.0, index_dec_arcmin: 0.0, polar_alt_arcmin: alt,
                   polar_az_arcmin: az, rotation_deg: 0.0, latitude: lat, longitude: 0.0 }
    }

    /// The RA axis (mount-frame pole) must land `alt` above and `az` west of the
    /// true pole, in the horizon frame, matching the app's ALT/AZ convention.
    #[test]
    fn polar_error_signs_match_app_convention() {
        for &(lat, alt, az) in &[(43.0, 25.0, -40.0), (43.0, -12.0, 30.0), (60.0, 5.0, 5.0), (20.0, 90.0, 120.0)] {
            let m = site(lat, alt, az);
            let axis = apply_knobs(&m, v3(0.0, 90.0)); // northern hemisphere (NCP) only
            let zen = v3(0.0, lat);
            let alt_deg = (axis[0] * zen[0] + axis[1] * zen[1] + axis[2] * zen[2]).asin().to_degrees();
            let west_deg = (-axis[1]).asin().to_degrees(); // west = −y, horizontal
            assert!(((alt_deg - lat.abs()) * 60.0 - alt).abs() < 0.2, "alt {lat} {alt}: {}", (alt_deg - lat.abs()) * 60.0);
            assert!((west_deg * 60.0 - az).abs() < 0.2, "az {lat} {az}: {}", west_deg * 60.0);
        }
    }

    /// A sync must not move the sky: same true pointing before and after.
    #[test]
    fn sync_keeps_true_pointing() {
        let mut m = site(43.0, 25.0, -40.0);
        m.index_ra_arcmin = 30.0;
        m.index_dec_arcmin = -90.0;
        let lst = 123.0;
        let before = apply_knobs(&m, mount_vector(&m, lst, 16.69, 36.46));
        // Sync to some other label, re-derive the index error as note_sync does.
        let (ra_m, dec_m) = to_radec(mount_vector(&m, lst, 16.69, 36.46));
        let (s_ra_h, s_dec) = (16.72, 36.10);
        m.index_dec_arcmin = (dec_m - s_dec) * 60.0;
        m.index_ra_arcmin = wrap180(ra_m + lst - s_ra_h * 15.0) * 60.0;
        let after = apply_knobs(&m, mount_vector(&m, lst, s_ra_h, s_dec));
        let d = (0..3).map(|i| (before[i] - after[i]).powi(2)).sum::<f64>().sqrt();
        assert!(d.asin().to_degrees() * 3600.0 < 0.01);
    }

    #[test]
    fn solver_rotation_wraps_and_flips_on_pier_west() {
        let mut m = site(43.0, 0.0, 0.0);
        for &(rot, pier, want) in &[
            (0.0, PierSide::East, 0.0), (30.0, PierSide::East, 30.0), (200.0, PierSide::East, -160.0),
            (180.0, PierSide::East, 180.0), (30.0, PierSide::West, -150.0), (0.0, PierSide::West, 180.0),
        ] {
            m.rotation_deg = rot;
            assert_eq!(expected_solver_rotation(&m, pier), want, "rot {rot} pier {pier}");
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
