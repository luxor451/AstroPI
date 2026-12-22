mod astrometry_solver;
mod camera;
mod capture_solve;
mod epoch;
mod goto_closed_loop;
mod indi_camera;
mod live_stack;
mod mount_config;
mod phd2_client;
mod phd2_config;
mod routes;
mod sim;
mod state;

use actix_cors::Cors;
use actix_web::{web, App, HttpServer};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use tokio::sync::{broadcast, Mutex, RwLock};

use camera::{connect_from_settings, load_camera_config, save_camera_config};
use indi_camera::{default_indi_fifo_path, is_protected_driver, spawn_indiserver};
use state::{
    AppState, BackendSequenceState, GuideSettings, Location, SequenceOptions,
};

use live_stack::{get_stack_preview, LiveStack};
use routes::camera::{
    get_camera_info, get_sequence_preview, get_snap_preview, handle_camera_cooler,
    handle_connect_camera, handle_disconnect_camera, handle_start_camera_driver,
    handle_update_camera_settings, list_camera_drivers, list_indi_camera_devices, start_livefeed,
    take_preview,
};
use routes::gallery::{
    gallery_convert_fits, gallery_delete, gallery_delete_folder, gallery_download, gallery_files,
    gallery_fits_header, gallery_platesolve, gallery_platesolve_snap, gallery_preview,
    gallery_thumbnail,
};
use routes::guider::{
    guider_clear_calibration, guider_connect, guider_dither, guider_exposure, guider_exposures,
    guider_find_star, guider_frame, guider_loop, guider_pause, guider_profile,
    guider_profile_save, guider_restart_phd2, guider_settings, guider_start, guider_status,
    guider_stop, guider_v4l2_devices,
};
use routes::mount::{
    handle_abort, handle_disconnect, handle_goto, handle_manual_move, handle_meridian_flip,
    handle_park, handle_restart_indi, handle_unpark, get_mount_config, list_mount_drivers,
    list_mount_devices, handle_mount_connect, handle_mount_disconnect,
};
use routes::polar_align::{polar_capture_solve, polar_rotate_ra};
use routes::saved_sequences::{delete_sequence, list_sequences, save_sequence};
use routes::sequence::{handle_pause, handle_start_sequence, handle_stop};
use routes::settings::{get_location, get_settings, update_location, update_settings};
use routes::sim::{sim_home, sim_page, sim_polar_error, sim_reset, sim_rotation, sim_state};
use routes::status::{handle_status, ping, receive_command, sse_events};
use routes::system::{handle_reboot, handle_shutdown, update_time};

#[actix_web::main]
async fn main() -> std::io::Result<()> {
    // raw_tools.py keeps its companion previews under the same storage root.
    if std::env::var_os("ASTROPI_STORAGE").is_none() {
        let root = sim::storage_root();
        let root = std::fs::canonicalize(&root).unwrap_or(root);
        std::env::set_var("ASTROPI_STORAGE", root);
    }
    if sim::enabled() {
        println!(
            "*** SIMULATION MODE: mount = INDI {}, camera = sky-survey simulator, storage = {} ***",
            sim::SIM_MOUNT_DEVICE,
            sim::storage_root().display()
        );
    }
    let mut saved_cam_settings = load_camera_config();
    let indi_fifo_path = default_indi_fifo_path();

    let is_local_indi = {
        let h = saved_cam_settings.indi_host.trim();
        h.is_empty() || h.eq_ignore_ascii_case("localhost") || h == "127.0.0.1" || h == "::1"
    };
    let initial_indi_driver = if is_local_indi
        && matches!(saved_cam_settings.backend.as_str(), "indi" | "auto")
        && !saved_cam_settings.indi_driver.trim().is_empty()
    {
        Some(saved_cam_settings.indi_driver.trim().to_string())
    } else {
        None
    };

    let mut mount_settings = mount_config::load_mount_config();
    mount_config::set_active_mount_driver(&mount_settings.indi_driver);

    println!("Starting INDI server (mount driver: {})...", mount_settings.indi_driver);
    let mut extra_drivers = vec![mount_settings.indi_driver.as_str()];
    extra_drivers.extend(initial_indi_driver.as_deref());
    let indi_process = spawn_indiserver(&indi_fifo_path, 7624, &extra_drivers)
        .expect("Failed to start INDI server");

    let mut active_indi_driver = initial_indi_driver.filter(|d| !is_protected_driver(d));

    tokio::time::sleep(std::time::Duration::from_secs(if active_indi_driver.is_some() {
        2
    } else {
        1
    }))
    .await;

    println!("Initializing hardware...");

    let (tx, _rx) = broadcast::channel(100);
    let phd2 = phd2_client::Phd2Client::new(tx.clone());

    // Point INDI's V4L2 driver at the selected guide camera in the background
    // (indiserver may still be loading its drivers).
    tokio::spawn(async {
        for attempt in 1..=6 {
            tokio::time::sleep(std::time::Duration::from_secs(if attempt == 1 { 2 } else { 5 }))
                .await;
            match phd2_config::prepare_guide_camera().await {
                Ok(Some(msg)) => {
                    println!("{msg}");
                    return;
                }
                Ok(None) => return,
                Err(e) => eprintln!("Guide camera setup (attempt {attempt}/6) failed: {e}"),
            }
        }
    });

    let guide_cam_name =
        tokio::task::spawn_blocking(|| phd2_config::read_phd2_profile().indi_camera)
            .await
            .ok();

    let camera = match connect_from_settings(
        &mut saved_cam_settings,
        &indi_fifo_path,
        &mut active_indi_driver,
        guide_cam_name.as_deref(),
        Some(tx.clone()),
    )
    .await
    {
        Ok(c) => {
            println!(
                "Camera connected successfully ({}: {}).",
                c.backend_name(),
                saved_cam_settings.camera_model
            );
            let _ = tx.send(format!(
                "Camera connected successfully ({}: {}).",
                c.backend_name(),
                saved_cam_settings.camera_model
            ));
            save_camera_config(&saved_cam_settings);
            Some(c)
        }
        Err(e) => {
            eprintln!(
                "Failed to connect to camera: {}. Continuing without camera.",
                e
            );
            None
        }
    };
    let active_indi_camera = camera.as_ref().and_then(|c| c.as_indi().cloned());

    let indi_client = match mount_config::connect_mount(&mut mount_settings, (0.0, 0.0, 0.0), tx.clone()).await {
        Ok(c) => {
            let msg = format!("Mount connected ({}).", c.device_name());
            println!("{msg}");
            let _ = tx.send(msg);
            mount_config::save_mount_config(&mount_settings);
            Some(c)
        }
        Err(e) => {
            eprintln!("Failed to connect to the mount: {e}. Continuing without a mount.");
            None
        }
    };

    let is_running = Arc::new(AtomicBool::new(false));
    let state = web::Data::new(AppState {
        indi_client: RwLock::new(indi_client),
        mount_settings: RwLock::new(mount_settings),
        camera: Mutex::new(camera),
        active_indi_camera: RwLock::new(active_indi_camera),
        active_indi_camera_driver: Mutex::new(active_indi_driver),
        indi_fifo_path,
        event_sender: tx,
        live_stack: LiveStack::start(is_running.clone()),
        is_running,
        location: Mutex::new(Location {
            latitude: 0.0,
            longitude: 0.0,
            elevation: 0.0,
        }),
        indi_server_process: Mutex::new(Some(indi_process)),
        camera_settings: Mutex::new(saved_cam_settings),
        closed_loop: Mutex::new(true),
        sequence_options: Mutex::new(SequenceOptions::default()),
        sequence_state: Mutex::new(BackendSequenceState::default()),
        should_pause: Arc::new(AtomicBool::new(false)),
        active_flip_config: Mutex::new(None),
        phd2,
        guide_settings: Mutex::new(GuideSettings {
            multistar: phd2_config::read_multistar(),
            ..GuideSettings::default()
        }),
        last_solve_rotation_deg: RwLock::new(None),
    });

    std::fs::create_dir_all("imgs/livefeed").expect("Failed to create imgs/ directory");

    let port: u16 = std::env::var("ASTROPI_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(8080);
    println!("Starting server at http://0.0.0.0:{port}");

    let server = HttpServer::new(move || {
        let cors = Cors::permissive();

        App::new()
            .wrap(cors)
            .app_data(state.clone())
            // Camera
            .service(take_preview)
            .service(start_livefeed)
            .service(handle_update_camera_settings)
            .service(handle_connect_camera)
            .service(handle_disconnect_camera)
            .service(get_sequence_preview)
            .service(get_stack_preview)
            .service(get_snap_preview)
            .service(list_camera_drivers)
            .service(list_indi_camera_devices)
            .service(handle_start_camera_driver)
            .service(get_camera_info)
            .service(handle_camera_cooler)
            // Mount
            .service(handle_goto)
            .service(handle_manual_move)
            .service(handle_abort)
            .service(handle_park)
            .service(handle_unpark)
            .service(handle_meridian_flip)
            .service(handle_disconnect)
            .service(handle_restart_indi)
            .service(get_mount_config)
            .service(list_mount_drivers)
            .service(list_mount_devices)
            .service(handle_mount_connect)
            .service(handle_mount_disconnect)
            // Sequence
            .service(handle_start_sequence)
            .service(handle_stop)
            .service(handle_pause)
            .service(list_sequences)
            .service(save_sequence)
            .service(delete_sequence)
            // Settings & location
            .service(get_location)
            .service(update_location)
            .service(get_settings)
            .service(update_settings)
            // System
            .service(update_time)
            .service(handle_shutdown)
            .service(handle_reboot)
            // Polar alignment
            .service(polar_capture_solve)
            .service(polar_rotate_ra)
            // Gallery
            .service(gallery_files)
            .service(gallery_thumbnail)
            .service(gallery_preview)
            .service(gallery_convert_fits)
            .service(gallery_fits_header)
            .service(gallery_download)
            .service(gallery_platesolve)
            .service(gallery_platesolve_snap)
            .service(gallery_delete)
            .service(gallery_delete_folder)
            // Status & events
            .service(handle_status)
            .service(sse_events)
            .service(ping)
            .service(receive_command)
            // Guider (PHD2)
            .service(guider_status)
            .service(guider_connect)
            .service(guider_loop)
            .service(guider_find_star)
            .service(guider_start)
            .service(guider_stop)
            .service(guider_pause)
            .service(guider_dither)
            .service(guider_clear_calibration)
            .service(guider_exposure)
            .service(guider_exposures)
            .service(guider_settings)
            .service(guider_restart_phd2)
            .service(guider_v4l2_devices)
            .service(guider_profile)
            .service(guider_profile_save)
            .service(guider_frame)
            // Simulation controls (404 unless ASTROPI_SIM=1)
            .service(sim_page)
            .service(sim_state)
            .service(sim_home)
            .service(sim_polar_error)
            .service(sim_rotation)
            .service(sim_reset)
    })
    .bind(("0.0.0.0", port))?
    .run()
    .await;
    sim::stop_phd2();
    server
}
