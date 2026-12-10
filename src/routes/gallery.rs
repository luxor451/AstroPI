use actix_web::{get, post, web, HttpResponse, Responder};
use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;
use std::time::UNIX_EPOCH;

use astro_pi_plate_solving::CoordinateEquatorial;

use crate::astrometry_solver::{find_raw_tools, solve_with_astrometry};
use crate::state::AppState;

// ── helpers ──────────────────────────────────────────────────────────────────

static CAPTURES_ROOT: LazyLock<PathBuf> = LazyLock::new(|| crate::sim::storage("astro_captures"));
static THUMB_CACHE: LazyLock<PathBuf> = LazyLock::new(|| crate::sim::storage(".thumbnails"));
static PREVIEW_DIR: LazyLock<PathBuf> = LazyLock::new(|| crate::sim::storage(".previews"));
static FITS_DIR: LazyLock<PathBuf> = LazyLock::new(|| crate::sim::storage("fits"));

fn raw_ext(ext: &str) -> bool {
    matches!(ext, "cr3" | "cr2" | "nef" | "arw" | "dng" | "raf" | "orf")
}

fn is_image(ext: &str) -> bool {
    raw_ext(ext) || matches!(ext, "fits" | "fit" | "tiff" | "tif")
}

/// Run `python3 scripts/raw_tools.py <args>` and return success/stderr.
/// Blocking: from a handler use [`run_raw_tool_async`].
fn run_raw_tool(args: &[&str]) -> Result<String, String> {
    run_raw_tool_env(args, &[])
}

fn run_raw_tool_env(args: &[&str], envs: &[(&str, &str)]) -> Result<String, String> {
    let out = Command::new("python3")
        .arg(find_raw_tools())
        .args(args)
        .envs(envs.iter().copied())
        .output()
        .map_err(|e| format!("Failed to spawn python3: {e}"))?;

    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).into_owned())
    }
}

const RAW_TOOL_JOBS: usize = 2;

/// [`run_raw_tool`] on the blocking pool. Python takes seconds per RAW/FITS on
/// the Radxa; run inline it would hold an actix worker, and a gallery page
/// loading a dozen thumbnails would stall every other request (/status, /ping).
///
/// At most [`RAW_TOOL_JOBS`] run at once: a folder's first visit would otherwise
/// start one python3 per thumbnail, each importing numpy/rawpy and debayering
/// a 24 MP frame, on a 4 GB board that may also be post-processing a sequence.
async fn run_raw_tool_async(args: Vec<String>) -> Result<String, String> {
    static JOBS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(RAW_TOOL_JOBS);
    let _permit = JOBS.acquire().await.map_err(|e| format!("raw_tools queue closed: {e}"))?;
    tokio::task::spawn_blocking(move || {
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        run_raw_tool(&refs)
    })
    .await
    .map_err(|e| format!("raw_tools task failed: {e}"))?
}

fn path_arg(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// Sanitize a client-supplied relative gallery path.
/// Rejects `..` (`ParentDir`), Windows prefixes, and backslash traversal;
/// strips leading `/` / `.` components so `Path::join` can never escape the root.
fn sanitize_rel_path(raw: &str) -> Option<String> {
    if raw.contains('\\') {
        return None;
    }
    let mut parts: Vec<String> = Vec::new();
    for comp in Path::new(raw).components() {
        match comp {
            Component::Normal(os) => {
                let s = os.to_string_lossy();
                if !s.is_empty() {
                    parts.push(s.into_owned());
                }
            }
            Component::CurDir | Component::RootDir => {}
            Component::ParentDir | Component::Prefix(_) => return None,
        }
    }
    Some(parts.join("/"))
}

/// Ensure parent directories exist.
fn ensure_dir(p: &Path) -> std::io::Result<()> {
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent)
    } else {
        Ok(())
    }
}

// ── data types ───────────────────────────────────────────────────────────────

#[derive(Serialize)]
pub struct GalleryFile {
    pub name: String,
    /// Path relative to CAPTURES_ROOT (or FITS_DIR for .fits files).
    pub rel_path: String,
    pub size_bytes: u64,
    pub modified_ms: u64,
    pub kind: String, // "raw" | "fits" | "jpeg"
    pub fits_exists: bool,
}

#[derive(Serialize)]
pub struct GalleryFolder {
    pub name: String,
    pub rel_path: String,
    pub files: Vec<GalleryFile>,
    pub folders: Vec<GalleryFolder>,
}

#[derive(Deserialize)]
pub struct PathQuery {
    pub path: String,
}

#[derive(Deserialize)]
pub struct PreviewQuery {
    pub path: String,
    /// Low percentile for stretch (default 0.1)
    pub lo: Option<f64>,
    /// High percentile for stretch (default 99.9)
    pub hi: Option<f64>,
}

#[derive(Deserialize)]
pub struct ConvertPayload {
    pub path: String,
}

#[derive(Serialize)]
pub struct ConvertResponse {
    pub fits_path: String,
    pub message: String,
}

// ── file listing ─────────────────────────────────────────────────────────────

fn build_folder(abs_path: &Path, base: &Path) -> GalleryFolder {
    let name = abs_path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let rel_path = abs_path
        .strip_prefix(base)
        .unwrap_or(abs_path)
        .to_string_lossy()
        .replace('\\', "/");

    let mut files = Vec::new();
    let mut folders = Vec::new();

    let Ok(entries) = std::fs::read_dir(abs_path) else {
        return GalleryFolder {
            name,
            rel_path,
            files,
            folders,
        };
    };

    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        let path = entry.path();
        let fname = entry.file_name().to_string_lossy().into_owned();

        // skip hidden / thumbnail cache
        if fname.starts_with('.') {
            continue;
        }

        if path.is_dir() {
            folders.push(build_folder(&path, base));
        } else if path.is_file() {
            let ext = path
                .extension()
                .unwrap_or_default()
                .to_string_lossy()
                .to_lowercase();
            if !is_image(&ext) {
                continue;
            }
            let meta = std::fs::metadata(&path).ok();
            let size_bytes = meta.as_ref().map(|m| m.len()).unwrap_or(0);
            let modified_ms = meta
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            let kind = if raw_ext(&ext) {
                "raw"
            } else if matches!(ext.as_str(), "fits" | "fit") {
                "fits"
            } else if matches!(ext.as_str(), "tiff" | "tif") {
                "tiff"
            } else {
                "jpeg"
            };

            // check if a .fits counterpart exists
            let fits_exists = if raw_ext(&ext) {
                let fits_name = path.file_stem().unwrap_or_default().to_string_lossy();
                FITS_DIR.clone()
                    .join(format!("{fits_name}.fits"))
                    .exists()
            } else {
                false
            };

            let file_rel = path
                .strip_prefix(base)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");

            files.push(GalleryFile {
                name: fname,
                rel_path: file_rel,
                size_bytes,
                modified_ms,
                kind: kind.to_owned(),
                fits_exists,
            });
        }
    }

    GalleryFolder {
        name,
        rel_path,
        files,
        folders,
    }
}

// ── routes ───────────────────────────────────────────────────────────────────

/// GET /gallery/files — returns the full folder tree under imgs/astro_captures/
#[get("/gallery/files")]
pub async fn gallery_files() -> impl Responder {
    let root = CAPTURES_ROOT.clone();
    if !root.exists() {
        return HttpResponse::Ok().json(GalleryFolder {
            name: "astro_captures".into(),
            rel_path: "".into(),
            files: vec![],
            folders: vec![],
        });
    }
    let tree = build_folder(&root, &root);
    HttpResponse::Ok().json(tree)
}

/// GET /gallery/thumbnail?path=… — JPEG thumbnail (cached in imgs/.thumbnails/)
#[get("/gallery/thumbnail")]
pub async fn gallery_thumbnail(query: web::Query<PathQuery>) -> impl Responder {
    // Sanitise path: must stay within CAPTURES_ROOT
    let Some(rel) = sanitize_rel_path(&query.path) else {
        return HttpResponse::NotFound().body("File not found");
    };
    if rel.is_empty() {
        return HttpResponse::NotFound().body("File not found");
    }
    let abs = CAPTURES_ROOT.clone().join(&rel);

    if !abs.exists() {
        return HttpResponse::NotFound().body("File not found");
    }

    // Cache key: flat filename under .thumbnails/
    let cache_name = rel.replace(['/', '\\'], "_") + ".jpg";
    let cache_path = THUMB_CACHE.clone().join(&cache_name);

    // For FITS files: if a fresher companion JPEG exists in PREVIEW_DIR,
    // invalidate the thumbnail cache so the correct-colour version is regenerated.
    if cache_path.exists() {
        let preview_jpg =
            PREVIEW_DIR.clone().join(PathBuf::from(&rel).with_extension("jpg"));
        if preview_jpg.exists() {
            let cache_mt = cache_path.metadata().ok().and_then(|m| m.modified().ok());
            let preview_mt = preview_jpg.metadata().ok().and_then(|m| m.modified().ok());
            if let (Some(cc), Some(pp)) = (cache_mt, preview_mt) {
                if pp > cc {
                    let _ = std::fs::remove_file(&cache_path);
                }
            }
        }
    }

    if !cache_path.exists() {
        if let Err(e) = ensure_dir(&cache_path) {
            return HttpResponse::InternalServerError().body(e.to_string());
        }
        if let Err(e) = run_raw_tool_async(vec![
            "thumbnail".into(),
            path_arg(&abs),
            path_arg(&cache_path),
        ])
        .await
        {
            return HttpResponse::InternalServerError().body(format!("Thumbnail error: {e}"));
        }
    }

    match std::fs::read(&cache_path) {
        Ok(data) => HttpResponse::Ok().content_type("image/jpeg").body(data),
        Err(e) => HttpResponse::InternalServerError().body(e.to_string()),
    }
}

/// GET /gallery/preview?path=…&lo=0.1&hi=99.9 — full-res stretched JPEG
#[get("/gallery/preview")]
pub async fn gallery_preview(query: web::Query<PreviewQuery>) -> impl Responder {
    let Some(rel) = sanitize_rel_path(&query.path) else {
        return HttpResponse::NotFound().body("File not found");
    };
    if rel.is_empty() {
        return HttpResponse::NotFound().body("File not found");
    }
    let abs = CAPTURES_ROOT.clone().join(&rel);

    // Also allow fetching from FITS_DIR
    let abs = if abs.exists() {
        abs
    } else {
        let alt = FITS_DIR.clone().join(&rel);
        if alt.exists() {
            alt
        } else {
            return HttpResponse::NotFound().body("File not found");
        }
    };

    let lo = query.lo.unwrap_or(0.1).to_string();
    let hi = query.hi.unwrap_or(99.9).to_string();

    // Unique temp file: previews now run concurrently on the blocking pool.
    static PREVIEW_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let tmp = std::env::temp_dir().join(format!(
        "astropi_preview_{}_{}.jpg",
        std::process::id(),
        PREVIEW_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));

    if let Err(e) = run_raw_tool_async(vec![
        "preview".into(),
        path_arg(&abs),
        path_arg(&tmp),
        lo,
        hi,
    ])
    .await
    {
        return HttpResponse::InternalServerError().body(format!("Preview error: {e}"));
    }

    let read = std::fs::read(&tmp);
    let _ = std::fs::remove_file(&tmp);
    match read {
        Ok(data) => HttpResponse::Ok().content_type("image/jpeg").body(data),
        Err(e) => HttpResponse::InternalServerError().body(e.to_string()),
    }
}

/// POST /gallery/convert_fits  body: {"path":"lights/M1_0001.cr3"}
#[post("/gallery/convert_fits")]
pub async fn gallery_convert_fits(body: web::Json<ConvertPayload>) -> impl Responder {
    let Some(rel) = sanitize_rel_path(&body.path) else {
        return HttpResponse::NotFound().body("Source file not found");
    };
    if rel.is_empty() {
        return HttpResponse::NotFound().body("Source file not found");
    }
    let abs = CAPTURES_ROOT.clone().join(&rel);

    if !abs.exists() {
        return HttpResponse::NotFound().body("Source file not found");
    }

    let stem = abs
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let fits_path = FITS_DIR.clone().join(format!("{stem}.fits"));

    if let Err(e) = std::fs::create_dir_all(&*FITS_DIR) {
        return HttpResponse::InternalServerError().body(format!("Cannot create fits dir: {e}"));
    }

    if fits_path.exists() {
        return HttpResponse::Ok().json(ConvertResponse {
            fits_path: format!("{stem}.fits"),
            message: "Already converted".into(),
        });
    }

    match run_raw_tool_async(vec!["fits".into(), path_arg(&abs), path_arg(&fits_path)]).await {
        Ok(_) => HttpResponse::Ok().json(ConvertResponse {
            fits_path: format!("{stem}.fits"),
            message: "Converted successfully".into(),
        }),
        Err(e) => HttpResponse::InternalServerError().body(format!("Conversion failed: {e}")),
    }
}

/// Resolve a FITS path: look in CAPTURES_ROOT first (sequence output), then FITS_DIR (legacy).
fn resolve_fits_path(rel: &str) -> Option<PathBuf> {
    let p1 = CAPTURES_ROOT.clone().join(rel);
    if p1.exists() {
        return Some(p1);
    }
    let p2 = FITS_DIR.clone().join(rel);
    if p2.exists() {
        return Some(p2);
    }
    None
}

/// GET /gallery/fits_header?path=… — returns FITS header as JSON
#[get("/gallery/fits_header")]
pub async fn gallery_fits_header(query: web::Query<PathQuery>) -> impl Responder {
    let Some(rel) = sanitize_rel_path(&query.path) else {
        return HttpResponse::NotFound().body("FITS file not found");
    };
    if rel.is_empty() {
        return HttpResponse::NotFound().body("FITS file not found");
    }
    let abs = match resolve_fits_path(&rel) {
        Some(p) => p,
        None => return HttpResponse::NotFound().body("FITS file not found"),
    };

    match run_raw_tool_async(vec!["fitshdr".into(), path_arg(&abs)]).await {
        Ok(json_str) => HttpResponse::Ok()
            .content_type("application/json")
            .body(json_str),
        Err(e) => HttpResponse::InternalServerError().body(e),
    }
}

/// GET /gallery/download?path=… — stream a file (FITS or original RAW)
#[get("/gallery/download")]
pub async fn gallery_download(query: web::Query<PathQuery>) -> impl Responder {
    let Some(rel) = sanitize_rel_path(&query.path) else {
        return HttpResponse::NotFound().body("File not found");
    };
    if rel.is_empty() {
        return HttpResponse::NotFound().body("File not found");
    }
    let abs = if rel.ends_with(".fits") || rel.ends_with(".fit") {
        match resolve_fits_path(&rel) {
            Some(p) => p,
            None => return HttpResponse::NotFound().body("File not found"),
        }
    } else {
        CAPTURES_ROOT.clone().join(&rel)
    };

    if !abs.exists() {
        return HttpResponse::NotFound().body("File not found");
    }

    let fname = abs
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let content_type = if fname.ends_with(".fits") || fname.ends_with(".fit") {
        "application/fits"
    } else {
        "application/octet-stream"
    };

    match std::fs::read(&abs) {
        Ok(data) => HttpResponse::Ok()
            .content_type(content_type)
            .append_header((
                "Content-Disposition",
                format!("attachment; filename=\"{fname}\""),
            ))
            .body(data),
        Err(e) => HttpResponse::InternalServerError().body(e.to_string()),
    }
}

// ── delete ───────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct DeletePayload {
    pub path: String,
}

/// POST /gallery/delete_folder  body: {"path":"lights"}
#[post("/gallery/delete_folder")]
pub async fn gallery_delete_folder(body: web::Json<DeletePayload>) -> impl Responder {
    let Some(rel) = sanitize_rel_path(&body.path) else {
        return HttpResponse::BadRequest().body("Invalid folder path");
    };
    if rel.is_empty() {
        return HttpResponse::BadRequest().body("Cannot delete root captures directory");
    }
    let abs = CAPTURES_ROOT.clone().join(&rel);
    if !abs.exists() {
        return HttpResponse::NotFound().body("Folder not found");
    }
    if !abs.is_dir() {
        return HttpResponse::BadRequest().body("Path is not a folder");
    }
    match std::fs::remove_dir_all(&abs) {
        Ok(_) => HttpResponse::Ok().body("Deleted"),
        Err(e) => HttpResponse::InternalServerError().body(e.to_string()),
    }
}

/// POST /gallery/delete  body: {"path":"lights/M31_0001.tif"}
#[post("/gallery/delete")]
pub async fn gallery_delete(body: web::Json<DeletePayload>) -> impl Responder {
    let Some(rel) = sanitize_rel_path(&body.path) else {
        return HttpResponse::NotFound().body("File not found");
    };
    if rel.is_empty() {
        return HttpResponse::NotFound().body("File not found");
    }
    let abs = CAPTURES_ROOT.clone().join(&rel);

    if !abs.exists() {
        return HttpResponse::NotFound().body("File not found");
    }

    // Remove thumbnail cache and companion preview JPEG from PREVIEW_DIR.
    let cache_name = rel.replace(['/', '\\'], "_") + ".jpg";
    let _ = std::fs::remove_file(THUMB_CACHE.clone().join(cache_name));
    let _ = std::fs::remove_file(
        PREVIEW_DIR.clone().join(PathBuf::from(&rel).with_extension("jpg")),
    );

    match std::fs::remove_file(&abs) {
        Ok(_) => HttpResponse::Ok().body("Deleted"),
        Err(e) => HttpResponse::InternalServerError().body(e.to_string()),
    }
}

// ── plate-solve ───────────────────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct PlateSolvePayload {
    pub path: String,
}

#[derive(Serialize)]
pub struct PlateSolveResponse {
    pub success: bool,
    pub ra_deg: Option<f64>,
    pub dec_deg: Option<f64>,
    pub scale_arcsec_per_pixel: Option<f64>,
    pub rotation_deg: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview_scale_factor: Option<f64>,
    pub message: String,
}

/// Parse RA / DEC / FOCAL / XPIXSZ out of the JSON produced by `cmd_tiffhdr`.
fn parse_tiffhdr_meta(json_str: &str) -> (Option<f64>, Option<f64>, Option<f64>, Option<f64>) {
    let v: serde_json::Value = serde_json::from_str(json_str).unwrap_or_default();
    let ra = v["RA"].as_str().and_then(|s| s.trim().parse().ok());
    let dec = v["DEC"].as_str().and_then(|s| s.trim().parse().ok());
    let px = v["XPIXSZ"].as_str().and_then(|s| s.trim().parse().ok());
    let fo = v["FOCAL"].as_str().and_then(|s| s.trim().parse().ok());
    (ra, dec, px, fo)
}

/// POST /gallery/platesolve  body: {"path":"lights/M31_0001.tif"}
///
/// Plate-solves the image using the embedded FITS metadata as a hint.
/// Returns the WCS centre in RA/Dec degrees and the pixel scale.
/// The solve runs in a blocking thread — expect 30–120 s on a Raspberry Pi.
#[post("/gallery/platesolve")]
pub async fn gallery_platesolve(
    body: web::Json<PlateSolvePayload>,
    data: web::Data<AppState>,
) -> impl Responder {
    let Some(rel) = sanitize_rel_path(&body.path) else {
        return HttpResponse::Ok().json(PlateSolveResponse {
            success: false,
            ra_deg: None,
            dec_deg: None,
            scale_arcsec_per_pixel: None,
            rotation_deg: None,
            preview_scale_factor: None,
            message: "File not found".into(),
        });
    };
    let abs = CAPTURES_ROOT.clone().join(&rel);

    if rel.is_empty() || !abs.exists() {
        return HttpResponse::Ok().json(PlateSolveResponse {
            success: false,
            ra_deg: None,
            dec_deg: None,
            scale_arcsec_per_pixel: None,
            rotation_deg: None,
            preview_scale_factor: None,
            message: "File not found".into(),
        });
    }

    // Camera settings — used as fallback when TIFF has no embedded metadata.
    let (pixel_size_um, focal_mm) = {
        let s = data.camera_settings.lock().await;
        (s.pixel_size_micron, s.focal_length_mm)
    };

    // Mount coordinates — used as position hint when TIFF has no RA/Dec.
    let (mount_ra_deg, mount_dec_deg) = {
        let c = data.indi_client.read().await;
        if let Some(client) = c.as_ref() {
            let (ra_h, dec) = client.get_coordinates().await;
            let (ra_h, dec) = crate::epoch::mount_to_j2000(ra_h, dec);
            (ra_h * 15.0, dec)
        } else {
            (0.0, 0.0)
        }
    };

    let abs_str = abs.to_str().unwrap_or("").to_string();
    let event_tx = data.event_sender.clone();

    let solve_out = tokio::task::spawn_blocking(move || {
        // For FITS files use fitshdr (astropy); for legacy TIFF use tiffhdr.
        let hdr_cmd = if abs_str.ends_with(".fits") || abs_str.ends_with(".fit") {
            "fitshdr"
        } else {
            "tiffhdr"
        };
        let (ra_hint, dec_hint, px_hint, fo_hint) = match run_raw_tool(&[hdr_cmd, &abs_str]) {
            Ok(ref js) => parse_tiffhdr_meta(js),
            Err(_) => (None, None, None, None),
        };

        let ra_deg = ra_hint.unwrap_or(mount_ra_deg);
        let dec_deg = dec_hint.unwrap_or(mount_dec_deg);
        let px = px_hint.unwrap_or(pixel_size_um);
        let fo = fo_hint.unwrap_or(focal_mm).max(1.0);

        let scale = (206.265 * px) / fo;
        let scale_lo = format!("{:.4}", scale * 0.7);
        let scale_hi = format!("{:.4}", scale * 1.3);
        let ra_s = format!("{}", ra_deg);
        let dec_s = format!("{}", dec_deg);

        let _ = event_tx.send(format!(
            "Plate solving {} (hint RA={:.2}° Dec={:.2}°, ~{:.2}\"/px)...",
            abs_str, ra_deg, dec_deg, scale,
        ));

        // Nobody is waiting on a slew here, and a full-size R8 FITS is far
        // slower to load on the Radxa than a GoTo snap: give it more time
        // than the 18 s default budget.
        run_raw_tool_env(
            &["solve", &abs_str, &ra_s, &dec_s, &scale_lo, &scale_hi],
            &[("ASTROPI_SOLVE_BUDGET_S", "60")],
        )
    })
    .await;

    // Helper to build a failure response — always JSON so the frontend can res.json() safely.
    let fail = |msg: String| {
        let _ = data
            .event_sender
            .send(format!("Plate solve failed: {}", msg));
        HttpResponse::Ok().json(PlateSolveResponse {
            success: false,
            ra_deg: None,
            dec_deg: None,
            scale_arcsec_per_pixel: None,
            rotation_deg: None,
            preview_scale_factor: None,
            message: msg,
        })
    };

    match solve_out {
        Ok(Ok(ref json_str)) if !json_str.trim().is_empty() => {
            match serde_json::from_str::<serde_json::Value>(json_str) {
                Ok(v) => {
                    let success = v["success"].as_bool().unwrap_or(false);
                    let ra_deg = v["ra_deg"].as_f64();
                    let dec_deg = v["dec_deg"].as_f64();
                    let scale = v["scale_arcsec_per_pixel"].as_f64();
                    let rotation = v["rotation_deg"].as_f64();
                    let message = if success {
                        if let Some(rot) = rotation {
                            crate::state::record_solve_rotation(
                                &data.last_solve_rotation_deg,
                                &data.event_sender,
                                rot,
                            )
                            .await;
                        }
                        let m = format!(
                            "Solved: RA {:.4}°  Dec {:.4}°  {:.3}\"/px  rot {:.1}°",
                            ra_deg.unwrap_or(0.0),
                            dec_deg.unwrap_or(0.0),
                            scale.unwrap_or(0.0),
                            rotation.unwrap_or(0.0),
                        );
                        let _ = data.event_sender.send(m.clone());
                        m
                    } else {
                        v["error"]
                            .as_str()
                            .unwrap_or("No solution found")
                            .to_string()
                    };
                    HttpResponse::Ok().json(PlateSolveResponse {
                        success,
                        ra_deg,
                        dec_deg,
                        scale_arcsec_per_pixel: scale,
                        rotation_deg: rotation,
                        preview_scale_factor: None,
                        message,
                    })
                }
                Err(e) => fail(format!(
                    "Bad solver output: {e} — raw: {}",
                    json_str.chars().take(200).collect::<String>()
                )),
            }
        }
        Ok(Ok(_empty)) => {
            fail("Solver produced no output (check Python / astrometry install)".into())
        }
        Ok(Err(e)) => fail(e),
        Err(e) => fail(format!("Spawning task failed: {e}")),
    }
}

/// POST /platesolve_snap
///
/// Plate-solves the RAW file kept from the last `take_preview` call.
/// No new capture — uses the saved full-resolution sensor file directly,
/// identical to the goto closed-loop solver path.
#[post("/platesolve_snap")]
pub async fn gallery_platesolve_snap(data: web::Data<AppState>) -> impl Responder {
    let raw_path = match std::fs::read_to_string("imgs/snap_latest.raw_path") {
        Ok(p) => PathBuf::from(p.trim().to_string()),
        Err(_) => {
            return HttpResponse::Ok().json(PlateSolveResponse {
                success: false,
                ra_deg: None,
                dec_deg: None,
                scale_arcsec_per_pixel: None,
                rotation_deg: None,
                preview_scale_factor: None,
                message: "No snap available — take a preview first.".into(),
            });
        }
    };

    if !raw_path.exists() {
        return HttpResponse::Ok().json(PlateSolveResponse {
            success: false,
            ra_deg: None,
            dec_deg: None,
            scale_arcsec_per_pixel: None,
            rotation_deg: None,
            preview_scale_factor: None,
            message: "Snap RAW file no longer exists — take a new preview.".into(),
        });
    }

    let cam_config = {
        let s = data.camera_settings.lock().await;
        s.to_camera_config()
    };

    let (mount_ra_h, mount_dec_deg) = {
        let c = data.indi_client.read().await;
        if let Some(client) = c.as_ref() {
            let (ra_h, dec) = client.get_coordinates().await;
            crate::epoch::mount_to_j2000(ra_h, dec)
        } else {
            (0.0, 0.0)
        }
    };

    let initial_guess = CoordinateEquatorial::from_radians(
        mount_ra_h * std::f64::consts::PI / 12.0,
        mount_dec_deg * std::f64::consts::PI / 180.0,
    );

    let _ = data.event_sender.send(format!(
        "Plate solving snap (hint RA={:.2}° Dec={:.2}°)...",
        mount_ra_h * 15.0,
        mount_dec_deg,
    ));

    let solve_out = tokio::task::spawn_blocking(move || {
        let t = std::time::Instant::now();
        let result = solve_with_astrometry(&raw_path, &initial_guess, &cam_config)
            .map_err(|e| e.to_string());
        println!("[platesolve_snap] solver returned in {:.1}s", t.elapsed().as_secs_f64());
        result
    })
    .await;

    let fail = |msg: String| {
        let _ = data.event_sender.send(format!("Snap plate solve failed: {}", msg));
        HttpResponse::Ok().json(PlateSolveResponse {
            success: false,
            ra_deg: None,
            dec_deg: None,
            scale_arcsec_per_pixel: None,
            rotation_deg: None,
            preview_scale_factor: None,
            message: msg,
        })
    };

    match solve_out {
        Ok(Ok(solution)) => {
            if solution.coeffs_x.is_some() {
                crate::state::record_solve_rotation(
                    &data.last_solve_rotation_deg,
                    &data.event_sender,
                    solution.rotation_deg,
                )
                .await;
                let preview_scale_factor = std::fs::read_to_string("imgs/snap_latest.jpg.scale_factor")
                    .ok()
                    .and_then(|s| s.trim().parse::<f64>().ok())
                    .filter(|v| v.is_finite() && *v > 0.0);
                let ra_deg = solution.solution_ra_deg;
                let dec_deg = solution.solution_dec_deg;
                let m = format!(
                    "Solved: RA {:.4}°  Dec {:.4}°  {:.3}\"/px  rot {:.1}°",
                    ra_deg, dec_deg,
                    solution.scale_arcsec_per_pixel,
                    solution.rotation_deg,
                );
                let _ = data.event_sender.send(m.clone());
                HttpResponse::Ok().json(PlateSolveResponse {
                    success: true,
                    ra_deg: Some(ra_deg),
                    dec_deg: Some(dec_deg),
                    scale_arcsec_per_pixel: Some(solution.scale_arcsec_per_pixel),
                    rotation_deg: Some(solution.rotation_deg),
                    preview_scale_factor,
                    message: m,
                })
            } else {
                fail("No solution found".into())
            }
        }
        Ok(Err(e)) => fail(e.to_string()),
        Err(e) => fail(format!("Task error: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_tiffhdr_meta, sanitize_rel_path};

    #[test]
    fn sanitize_rel_path_blocks_traversal_and_absolute_escapes() {
        assert_eq!(sanitize_rel_path("../../etc/passwd"), None);
        assert_eq!(sanitize_rel_path("../secret"), None);
        assert_eq!(sanitize_rel_path("a/../b"), None);
        assert_eq!(sanitize_rel_path("a\\b"), None);
        assert_eq!(sanitize_rel_path("/etc/passwd"), Some("etc/passwd".to_string()));
        assert_eq!(sanitize_rel_path("/lights/M42.fits"), Some("lights/M42.fits".to_string()));
        assert_eq!(sanitize_rel_path("lights/M42.fits"), Some("lights/M42.fits".to_string()));
        assert_eq!(sanitize_rel_path(""), Some("".to_string()));
        assert_eq!(sanitize_rel_path("."), Some("".to_string()));
    }

    #[test]
    fn parse_tiffhdr_meta_handles_valid_partial_and_malformed_json() {
        let (ra, dec, px, fo) = parse_tiffhdr_meta(
            r#"{"RA": " 83.82 ", "DEC": "-5.39", "XPIXSZ": "6.0", "FOCAL": "714"}"#,
        );
        assert_eq!(ra, Some(83.82));
        assert_eq!(dec, Some(-5.39));
        assert_eq!(px, Some(6.0));
        assert_eq!(fo, Some(714.0));

        let (ra2, dec2, px2, fo2) = parse_tiffhdr_meta(r#"{"RA": "120.5", "FOCAL": "bad"}"#);
        assert_eq!(ra2, Some(120.5));
        assert_eq!(dec2, None);
        assert_eq!(px2, None);
        assert_eq!(fo2, None);

        assert_eq!(parse_tiffhdr_meta("not json"), (None, None, None, None));
    }
}
