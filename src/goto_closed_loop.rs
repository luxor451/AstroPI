use core::f64;

use crate::camera::AstroCamera;
use crate::capture_solve::{capture_and_solve, CaptureSettings};
use crate::epoch::j2000_to_mount;
use astro_pi_plate_solving::{CameraConfig, CoordinateEquatorial};
use eqmod_communication::{IndiClient, IndiError};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use tokio::sync::broadcast::Sender;

const TARGET_TOLERANCE_ARCSEC: f64 = 100.0; // Tolerance for considering the goto successful
const MAX_ITERATIONS: usize = 5; // Max iterations for closed-loop correction

pub async fn goto_closed_loop(
    client: &IndiClient,
    camera: Option<&AstroCamera>,
    setting: CaptureSettings,
    target_pos: CoordinateEquatorial,
    close_loop: bool,
    sender: &Sender<String>,
    is_running: &Arc<AtomicBool>,
    cam_config: &CameraConfig,
    last_solve_rotation: Option<&tokio::sync::RwLock<Option<f64>>>,
) -> Result<(), Box<dyn std::error::Error>> {
    // `target_pos` is J2000, like the plate solver's answers. The mount works in
    // equator-of-date coordinates, so only what is sent to it is precessed.
    let _ = sender.send("Starting Goto sequence...".to_string());

    let target_ra = target_pos.ra.to_hours().rem_euclid(24.0);
    let target_dec = target_pos.dec.to_degrees();
    let (mount_ra, mount_dec) = j2000_to_mount(target_ra, target_dec);

    let msg = format!(
        "Slewing to J2000 RA={:.4}h Dec={:.4}° (mount JNow RA={:.4}h Dec={:.4}°)",
        target_ra, target_dec, mount_ra, mount_dec
    );
    println!("{}", msg);
    let _ = sender.send(msg);

    // Initial check
    if !is_running.load(std::sync::atomic::Ordering::Relaxed) {
        let _ = sender.send("Goto aborted by user.".to_string());
        return Ok(());
    }

    client.goto(mount_ra, mount_dec, Some(is_running)).await?;

    if !close_loop {
        let _ = sender.send("Closed loop disabled, goto finished.".to_string());
        return Ok(());
    }

    let camera = match camera {
        Some(c) => c,
        None => {
            println!("Closed loop requested but no camera available.");
            let _ = sender.send("Closed loop requested but no camera available.".to_string());
            return Ok(());
        }
    };

    let mut distance_arcsec = f64::INFINITY; // Start with an infinite error to ensure we enter the loop
    let mut i = 0;

    while distance_arcsec > TARGET_TOLERANCE_ARCSEC && i < MAX_ITERATIONS {
        if !is_running.load(std::sync::atomic::Ordering::Relaxed) {
            let _ = sender.send("Goto aborted by user.".to_string());
            return Ok(());
        }

        let msg = format!(
            "Correction iteration {}: Error {:.2} arcsec > tolerance {:.2}. Adjusting...",
            i, distance_arcsec, TARGET_TOLERANCE_ARCSEC
        );
        println!("{}", msg);
        let _ = sender.send(msg);

        let _ = sender.send("Waiting for mount to settle...".to_string());
        tokio::time::sleep(std::time::Duration::from_secs(1)).await; // Wait for the mount to stop moving

        if !is_running.load(std::sync::atomic::Ordering::Relaxed) {
            let _ = sender.send("Goto aborted by user.".to_string());
            return Ok(());
        }

        let _ = sender.send("Capturing and platesolving...".to_string());

        // Platesolving step
        let result_platesolve =
            capture_and_solve(camera, &target_pos, &setting, cam_config).await?;
        std::fs::remove_file(&result_platesolve.image_path).ok();

        // Skip correction entirely if plate solve returned no solution —
        // never sync to (0, 0) which would corrupt the mount's alignment model.
        if result_platesolve.solution.coeffs_x.is_none() {
            let msg = format!(
                "Iteration {}: plate solve failed — skipping correction, retrying capture.",
                i
            );
            eprintln!("{}", msg);
            let _ = sender.send(msg);
            i += 1;
            continue;
        }

        if let Some(slot) = last_solve_rotation {
            crate::state::record_solve_rotation(slot, sender, result_platesolve.solution.rotation_deg).await;
        }

        let solved_ra = result_platesolve.solution.optical_axis_ra.to_degrees().rem_euclid(360.0) / 15.0;
        let solved_dec = result_platesolve.solution.optical_axis_dec.to_degrees();

        // Great-circle separation: wrap RA delta into [-12h, +12h] across the 0h/24h seam
        // and apply cos(dec) so RA difference maps to true on-sky angle.
        let mut dra_h = (target_ra - solved_ra).rem_euclid(24.0);
        if dra_h > 12.0 {
            dra_h -= 24.0;
        }
        let dra_deg = dra_h * 15.0 * target_dec.to_radians().cos();
        let ddec_deg = target_dec - solved_dec;
        distance_arcsec = dra_deg.hypot(ddec_deg) * 3600.0;

        // Sync in the mount's own frame: a J2000 sync would shift its model by
        // the precession since 2000 (~22′ in 2026) for every later GoTo.
        let (sync_ra, sync_dec) = j2000_to_mount(solved_ra, solved_dec);
        let (before_ra, before_dec) = client.get_coordinates().await;
        if let Err(e) = client.sync(sync_ra, sync_dec).await {
            let msg = format!("Warning: sync failed: {}", e);
            eprintln!("{}", msg);
            let _ = sender.send(msg);
        } else {
            crate::sim::note_sync(before_ra, before_dec, sync_ra, sync_dec);
        }

        let msg = format!(
            "Iteration {} result: Position error is {:.2} arcsec.",
            i + 1,
            distance_arcsec
        );
        println!("{}", msg);
        let _ = sender.send(msg);

        tokio::time::sleep(std::time::Duration::from_millis(250)).await; // Wait for mount to process sync

        // Always re-slew after a sync, even when already within tolerance: the
        // sync has fixed the pointing model, so this short slew removes the
        // residual offset instead of leaving the scope up to TOLERANCE off.
        client.goto(mount_ra, mount_dec, Some(is_running)).await?;

        if distance_arcsec <= TARGET_TOLERANCE_ARCSEC {
            break;
        }

        i += 1;
    }

    let final_msg = if distance_arcsec <= TARGET_TOLERANCE_ARCSEC {
        "Target acquired within tolerance.".to_string()
    } else {
        "Max iterations reached, goto failed.".to_string()
    };
    let _ = sender.send(final_msg);

    Ok(())
}

pub async fn disconnect_mount(client: &IndiClient) -> Result<(), IndiError> {
    client.disconnect().await
}
