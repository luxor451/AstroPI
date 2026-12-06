//! Plate solving via the `astrometry` Python package (astrometry.net).
//!
//! Delegates star extraction and solving to `scripts/raw_tools.py solve`,
//! which calls `astrometry.Solver` under the hood. This avoids shipping
//! the full astrometry.net C code in Rust and lets us reuse the existing
//! Python/rawpy star-extraction pipeline.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use astro_pi_plate_solving::{CameraConfig, CoordinateEquatorial, PlateSolvingResult};

/// Locate `scripts/raw_tools.py` robustly.
///
/// Checks (in order):
///  1. `$ASTROPI_SCRIPTS/raw_tools.py`  — explicit env-var override
///  2. `<binary_dir>/scripts/raw_tools.py` — production: binary next to scripts/
///  3. `<binary_dir>/../scripts/raw_tools.py` — dev: binary inside target/…/
///  4. `scripts/raw_tools.py` relative to CWD — fallback (matches the rest of
///     the codebase which also uses CWD-relative paths for imgs/, fits/, etc.)
/// Convert a RAW file (CR3 / DNG / NEF …) to JPEG using rawpy's embedded-thumbnail
/// fast path — bypasses dnglab entirely.  ~50–800 ms vs 10–30 s with dnglab.
/// Returns the original sensor width in pixels written by Python's snap_jpeg.
/// The caller should divide this by the final JPEG width (after any resize) to
/// get the true scale_factor = sensor_px / jpeg_px.
/// Returns 0 if the sidecar is missing (caller should treat as "unknown").
pub fn raw_to_jpeg_fast(
    raw_path: &std::path::Path,
    jpeg_path: &std::path::Path,
) -> Result<u32, String> {
    let script = find_raw_tools();
    let out = std::process::Command::new("python3")
        .args([
            script.to_str().unwrap_or("scripts/raw_tools.py"),
            "snap_jpeg",
            raw_path.to_str().unwrap_or(""),
            jpeg_path.to_str().unwrap_or(""),
        ])
        .output()
        .map_err(|e| format!("Failed to spawn snap_jpeg: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("snap_jpeg failed: {stderr}"));
    }
    // Read the sensor_width Python wrote, then remove the sidecar.
    let sidecar = format!("{}.scale_factor", jpeg_path.display());
    let sensor_width: u32 = std::fs::read_to_string(&sidecar)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or_else(|| {
            eprintln!("[raw_to_jpeg_fast] sensor_width sidecar not found at {sidecar}");
            0
        });
    let _ = std::fs::remove_file(&sidecar);
    Ok(sensor_width)
}

pub fn find_raw_tools() -> PathBuf {
    // 1. Explicit override via environment variable
    if let Ok(dir) = std::env::var("ASTROPI_SCRIPTS") {
        let p = PathBuf::from(dir).join("raw_tools.py");
        if p.exists() {
            return p;
        }
    }

    // 2 & 3. Search relative to the running binary
    if let Ok(exe) = std::env::current_exe() {
        for ancestor in exe.ancestors().skip(1).take(3) {
            let p = ancestor.join("scripts").join("raw_tools.py");
            if p.exists() {
                return p;
            }
        }
    }

    // 4. CWD fallback
    PathBuf::from("scripts").join("raw_tools.py")
}

/// Solve a RAW image using the astrometry.net Python package.
///
/// # Arguments
/// * `image_path`    - Path to the RAW image file (CR3 / DNG / FITS).
/// * `initial_guess` - Approximate RA/Dec as a starting hint.
/// * `cam_config`    - Camera parameters (pixel size, focal length) used to
///                     derive the expected pixel scale range.
///
/// # Returns
/// A `PlateSolvingResult`. Check `result.coeffs_x.is_some()` for success.
/// On success, `optical_axis_ra` and `optical_axis_dec` are in **radians**.
pub fn solve_with_astrometry(
    image_path: &Path,
    initial_guess: &CoordinateEquatorial,
    cam_config: &CameraConfig,
) -> Result<PlateSolvingResult, Box<dyn std::error::Error>> {
    let t0 = Instant::now();

    let ra_deg = initial_guess.ra.to_hours() * 15.0; // hours → degrees
    let dec_deg = initial_guess.dec.to_degrees();

    // Build a ±60 % pixel-scale search window around the expected scale.
    let expected_scale = cam_config.expected_pixel_scale(); // arcsec / pixel
    let scale_low = (expected_scale * 0.40).max(0.1);
    let scale_high = expected_scale * 1.60;

    // Search within 15° of the mount position (generous for a blind solve
    // from a known approximate position).
    let radius_deg = 15.0_f64;

    let image_str = image_path
        .to_str()
        .ok_or("image path contains non-UTF8 characters")?;

    println!(
        "[astrometry] Solving {image_str}  RA={ra_deg:.3}° Dec={dec_deg:.3}°  \
         scale={scale_low:.2}–{scale_high:.2} arcsec/pix  radius={radius_deg}°"
    );

    let script = find_raw_tools();
    let script_str = script.to_str().unwrap_or("scripts/raw_tools.py");
    println!("[astrometry] using script: {script_str}");

    let timeout_secs: u64 = std::env::var("ASTROPI_SOLVE_TIMEOUT_SECS")
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(25)
        .max(5);
    let timeout = Duration::from_secs(timeout_secs);

    let mut child = std::process::Command::new("python3")
        .args([
            script_str,
            "solve",
            image_str,
            &format!("{ra_deg:.6}"),
            &format!("{dec_deg:.6}"),
            &format!("{scale_low:.4}"),
            &format!("{scale_high:.4}"),
            &format!("{radius_deg:.1}"),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed to spawn raw_tools.py: {e}"))?;

    let mut stdout_pipe = child.stdout.take().ok_or("missing solver stdout pipe")?;
    let mut stderr_pipe = child.stderr.take().ok_or("missing solver stderr pipe")?;
    let stdout_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout_pipe.read_to_end(&mut buf);
        buf
    });
    let stderr_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr_pipe.read_to_end(&mut buf);
        buf
    });

    let status = loop {
        if let Some(st) = child
            .try_wait()
            .map_err(|e| format!("Failed waiting on raw_tools.py: {e}"))?
        {
            break st;
        }
        if t0.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            let _ = stdout_handle.join();
            let stderr_bytes = stderr_handle.join().unwrap_or_default();
            let elapsed = t0.elapsed().as_secs_f64();
            if !stderr_bytes.is_empty() {
                eprintln!("[astrometry] stderr (timed out): {}", String::from_utf8_lossy(&stderr_bytes));
            }
            println!("[astrometry] Timed out after {elapsed:.1}s — returning no solution");
            return Ok(PlateSolvingResult {
                matched_quads_count: 0,
                coeffs_x: None,
                coeffs_y: None,
                transform: None,
                optical_axis_ra: 0.0,
                optical_axis_dec: 0.0,
                spiral_iterations: 0,
                solution_ra_deg: ra_deg,
                solution_dec_deg: dec_deg,
                rotation_deg: 0.0,
                scale_arcsec_per_pixel: 0.0,
                is_mirrored: false,
            });
        }
        std::thread::sleep(Duration::from_millis(100));
    };

    let stdout_bytes = stdout_handle.join().unwrap_or_default();
    let stderr_bytes = stderr_handle.join().unwrap_or_default();

    let elapsed = t0.elapsed().as_secs_f64();

    if !stderr_bytes.is_empty() {
        let stderr = String::from_utf8_lossy(&stderr_bytes);
        // Print but don't treat as fatal – astrometry.net writes progress to stderr.
        eprintln!("[astrometry] stderr: {stderr}");
    }

    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr_bytes);
        return Err(format!(
            "raw_tools.py exited with status {}: {stderr}",
            status
        )
        .into());
    }

    let stdout = String::from_utf8_lossy(&stdout_bytes);
    let stdout = stdout.trim();

    let parsed: serde_json::Value = serde_json::from_str(stdout)
        .map_err(|e| format!("Failed to parse solver JSON output `{stdout}`: {e}"))?;

    if !parsed["success"].as_bool().unwrap_or(false) {
        let error = parsed["error"].as_str().unwrap_or("unknown error");
        println!("[astrometry] No solution: {error}  ({elapsed:.1}s)");
        // Return a failed (no match) result.
        return Ok(PlateSolvingResult {
            matched_quads_count: 0,
            coeffs_x: None,
            coeffs_y: None,
            transform: None,
            optical_axis_ra: 0.0,
            optical_axis_dec: 0.0,
            spiral_iterations: 0,
            solution_ra_deg: ra_deg,
            solution_dec_deg: dec_deg,
            rotation_deg: 0.0,
            scale_arcsec_per_pixel: 0.0,
            is_mirrored: false,
        });
    }

    let ra_solved_deg = parsed["ra_deg"]
        .as_f64()
        .ok_or("missing ra_deg in solver output")?;
    let dec_solved_deg = parsed["dec_deg"]
        .as_f64()
        .ok_or("missing dec_deg in solver output")?;
    let scale = parsed["scale_arcsec_per_pixel"]
        .as_f64()
        .unwrap_or(expected_scale);
    let rotation_deg = parsed["rotation_deg"].as_f64().unwrap_or(0.0);
    let logodds = parsed["logodds"].as_f64().unwrap_or(0.0);

    let ra_rad = ra_solved_deg.to_radians();
    let dec_rad = dec_solved_deg.to_radians();

    println!(
        "[astrometry] Solution: RA={ra_solved_deg:.4}° Dec={dec_solved_deg:.4}°  \
         scale={scale:.3} arcsec/pix  rot={rotation_deg:.1}°  logodds={logodds:.1}  ({elapsed:.1}s)"
    );

    // Use a non-None coeffs_x to signal success to callers.
    Ok(PlateSolvingResult {
        matched_quads_count: logodds as usize,
        coeffs_x: Some((1.0, 0.0, 0.0)),
        coeffs_y: Some((0.0, 1.0, 0.0)),
        transform: None,
        optical_axis_ra: ra_rad,
        optical_axis_dec: dec_rad,
        spiral_iterations: 0,
        solution_ra_deg: ra_solved_deg,
        solution_dec_deg: dec_solved_deg,
        rotation_deg,
        scale_arcsec_per_pixel: scale,
        is_mirrored: false,
    })
}
