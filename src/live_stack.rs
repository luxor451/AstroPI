//! Live stacking: aligns and adds up the Light frames of the running sequence, on demand.
//!
//! The sequence runner reports every Light it saves, whether stacking is on or not, so
//! turning it on in the middle of a target also picks up the frames already shot. Turned
//! on between two sequences, it waits for the next Light: the frames already shot join in
//! only if that Light continues their target. One task owns the stack and runs `scripts/live_stack.py` on the waiting frames, one batch
//! at a time and at low priority: capture never waits for it.
//!
//! A stack covers one target folder and one exposure time. When either changes, the
//! stack is saved under `<target>/stacks/` and a new one begins.
//!
//! Nothing here goes to the SSE stream: the app reads [`LiveStackStatus`] from
//! `GET /status` and the picture from `GET /stack_preview`.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use actix_web::{get, web, HttpResponse, Responder};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};

use crate::astrometry_solver::find_raw_tools;
use crate::state::AppState;

/// Frames per Python run while catching up; the preview refreshes after each run.
const BATCH: usize = 4;
/// A long target is also saved this often, against a power cut.
const SAVE_EVERY: Duration = Duration::from_secs(600);

#[derive(Clone, Default, Serialize)]
pub struct LiveStackStatus {
    pub enabled: bool,
    /// Frames are being added right now.
    pub busy: bool,
    pub target: String,
    pub exposure_s: f64,
    pub frames: u32,
    pub rejected: u32,
    /// Frames shot but not looked at yet.
    pub pending: u32,
    pub integration_s: f64,
    /// Why the last rejected frame was left out.
    pub last_rejection: Option<String>,
    pub error: Option<String>,
    /// Changes with every new picture (Unix ms); 0 = no picture.
    pub preview_rev: u64,
    /// Last file written, below the captures folder.
    pub saved_as: Option<String>,
}

/// A Light frame with its final name, ready to read.
pub struct LightFrame {
    /// `…/<target>/lights/<frame>.fits`
    pub path: PathBuf,
    pub target: String,
    pub date: String,
    pub exposure_s: f64,
}

enum Job {
    Light(LightFrame),
    /// Look at the enabled flag again.
    Wake,
    /// The sequence ended: finish what waits, save, then answer.
    Finish(Option<oneshot::Sender<()>>),
}

/// Handle to the stacking task.
#[derive(Clone)]
pub struct LiveStack {
    jobs: mpsc::UnboundedSender<Job>,
    enabled: Arc<AtomicBool>,
    status: Arc<Mutex<LiveStackStatus>>,
    dir: PathBuf,
}

impl LiveStack {
    /// Start the stacking task. `is_running` is the sequence flag.
    pub fn start(is_running: Arc<AtomicBool>) -> Self {
        let dir = work_dir();
        // The picture of an earlier run must not pass for tonight's.
        let _ = std::fs::remove_dir_all(&dir);
        let (jobs, rx) = mpsc::unbounded_channel();
        let handle = Self { jobs, enabled: Arc::default(), status: Arc::default(), dir };
        tokio::spawn(Worker { live: handle.clone(), is_running, stack: None }.run(rx));
        handle
    }

    pub fn set_enabled(&self, on: bool) {
        if self.enabled.swap(on, Ordering::Relaxed) != on {
            self.update(|s| {
                s.enabled = on;
                s.error = None;
            });
            let _ = self.jobs.send(Job::Wake);
        }
    }

    pub fn light_saved(&self, frame: LightFrame) {
        let _ = self.jobs.send(Job::Light(frame));
    }

    /// The sequence ended: save the stack once the last frames are in.
    pub fn finish(&self) {
        let _ = self.jobs.send(Job::Finish(None));
    }

    /// [`finish`](Self::finish), waiting for the file at most `limit` (before a shutdown).
    pub async fn finish_and_wait(&self, limit: Duration) {
        let (tx, rx) = oneshot::channel();
        if self.jobs.send(Job::Finish(Some(tx))).is_ok() {
            let _ = tokio::time::timeout(limit, rx).await;
        }
    }

    pub fn status(&self) -> LiveStackStatus {
        self.status.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn update(&self, f: impl FnOnce(&mut LiveStackStatus)) {
        f(&mut self.status.lock().unwrap_or_else(|e| e.into_inner()));
    }

    fn preview_path(&self) -> PathBuf {
        self.dir.join("preview.jpg")
    }
}

/// Working files live in RAM: they are rewritten for every frame (150 MB for a 24 MP
/// camera), which would wear out the SD card.
fn work_dir() -> PathBuf {
    let port = std::env::var("ASTROPI_PORT").unwrap_or_else(|_| "8080".into());
    let shm = Path::new("/dev/shm");
    let root = if shm.is_dir() { shm.to_path_buf() } else { std::env::temp_dir() };
    root.join(format!("astropi_live_stack_{port}"))
}

/// The stack being built.
struct Stack {
    folder: PathBuf,
    target: String,
    date: String,
    exposure_s: f64,
    /// Every Light reported for this target, and how many of them were handed to Python.
    frames: Vec<PathBuf>,
    done: usize,
    /// The sequence that shot them is over: whatever still waits stays out of the stack
    /// until another Light of this target arrives.
    ended: bool,
    /// Rejected before the stack had a first frame (Python keeps no count until then).
    rejected_early: u32,
    unsaved: bool,
    last_save: Instant,
    output: Option<PathBuf>,
}

impl Stack {
    fn new(f: &LightFrame) -> Option<Self> {
        Some(Self {
            folder: target_folder(&f.path)?,
            target: f.target.clone(),
            date: f.date.clone(),
            exposure_s: f.exposure_s,
            frames: Vec::new(),
            done: 0,
            ended: false,
            rejected_early: 0,
            unsaved: false,
            last_save: Instant::now(),
            output: None,
        })
    }

    fn takes(&self, f: &LightFrame) -> bool {
        target_folder(&f.path).as_deref() == Some(&self.folder) && (self.exposure_s - f.exposure_s).abs() < 1e-3
    }

    fn push(&mut self, frame: PathBuf) {
        self.frames.push(frame);
        self.ended = false;
    }

    /// Frames to stack now.
    fn pending(&self) -> usize {
        if self.ended { 0 } else { self.frames.len() - self.done }
    }

    /// Take the next waiting frames. They count as done at once: a batch that fails must
    /// not be tried for ever.
    fn next_batch(&mut self) -> Vec<PathBuf> {
        let n = self.pending().min(BATCH);
        self.done += n;
        self.frames[self.done - n..self.done].to_vec()
    }
}

/// `…/<target>/lights/<frame>` → `…/<target>`
fn target_folder(frame: &Path) -> Option<PathBuf> {
    Some(frame.parent()?.parent()?.to_path_buf())
}

/// A name no earlier stack uses: a stack is never overwritten by another one.
fn output_path(folder: &Path, target: &str, date: &str, exposure_s: f64) -> PathBuf {
    let base = format!("{target}_{date}_{exposure_s}s_stack");
    let dir = folder.join("stacks");
    std::iter::once(String::new())
        .chain((2..).map(|n| format!("_{n}")))
        .map(|n| dir.join(format!("{base}{n}.fits")))
        .find(|p| !p.exists())
        .expect("endless iterator")
}

#[derive(Deserialize)]
struct AddResult {
    frames: u32,
    integration_s: f64,
    rejected: u32,
    started: bool,
    last_rejection: Option<String>,
}

/// Run `live_stack.py` (next to raw_tools.py) and return its JSON line. Blocking.
fn run_script(args: Vec<PathBuf>) -> Result<String, String> {
    let out = Command::new("nice")
        .args(["-n", "10", "python3"])
        .arg(find_raw_tools().with_file_name("live_stack.py"))
        .args(args)
        .output()
        .map_err(|e| format!("Cannot run live_stack.py: {e}"))?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !stderr.trim().is_empty() {
        eprintln!("{}", stderr.trim());
    }
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        // The last line of a Python traceback says what happened.
        Err(stderr.trim().lines().last().unwrap_or("live_stack.py failed").to_string())
    }
}

async fn script(args: Vec<PathBuf>) -> Result<String, String> {
    tokio::task::spawn_blocking(move || run_script(args)).await.map_err(|e| e.to_string())?
}

struct Worker {
    live: LiveStack,
    is_running: Arc<AtomicBool>,
    stack: Option<Stack>,
}

impl Worker {
    async fn run(mut self, mut jobs: mpsc::UnboundedReceiver<Job>) {
        while let Some(job) = jobs.recv().await {
            self.handle(job).await;
            loop {
                // New frames and the on/off switch count between two batches.
                while let Ok(job) = jobs.try_recv() {
                    self.handle(job).await;
                }
                if !self.add_batch().await {
                    break;
                }
            }
            let running = self.is_running.load(Ordering::Relaxed);
            if !running {
                // Also after `Finish`: the last Light of a stopped sequence comes later.
                self.end();
            }
            if !running || !self.enabled() {
                self.save().await;
            }
        }
    }

    fn enabled(&self) -> bool {
        self.live.enabled.load(Ordering::Relaxed)
    }

    async fn handle(&mut self, job: Job) {
        match job {
            Job::Light(frame) => {
                if !self.stack.as_ref().is_some_and(|s| s.takes(&frame)) {
                    self.finish().await;
                    self.begin(&frame);
                }
                if let Some(s) = &mut self.stack {
                    s.push(frame.path);
                }
                self.show_pending();
            }
            Job::Wake => self.show_pending(),
            Job::Finish(done) => {
                self.finish().await;
                self.end();
                if let Some(done) = done {
                    let _ = done.send(());
                }
            }
        }
    }

    fn begin(&mut self, frame: &LightFrame) {
        let _ = std::fs::remove_dir_all(&self.live.dir);
        self.stack = Stack::new(frame);
        self.live.update(|s| {
            *s = LiveStackStatus {
                enabled: s.enabled,
                target: frame.target.clone(),
                exposure_s: frame.exposure_s,
                ..Default::default()
            }
        });
    }

    fn end(&mut self) {
        if let Some(s) = &mut self.stack {
            s.ended = true;
        }
        self.show_pending();
    }

    fn show_pending(&self) {
        let pending = if self.enabled() { self.stack.as_ref().map_or(0, Stack::pending) } else { 0 };
        self.live.update(|s| s.pending = pending as u32);
    }

    async fn finish(&mut self) {
        while self.add_batch().await {}
        self.save().await;
    }

    /// Stack the next waiting frames. False when there is nothing to do.
    async fn add_batch(&mut self) -> bool {
        if !self.enabled() {
            return false;
        }
        let Some(stack) = self.stack.as_mut().filter(|s| s.pending() > 0) else { return false };
        let batch = stack.next_batch();
        self.live.update(|s| s.busy = true);

        let args = ["add".into(), self.live.dir.clone()].into_iter().chain(batch).collect();
        let result = script(args)
            .await
            .and_then(|json| serde_json::from_str::<AddResult>(&json).map_err(|e| format!("live_stack.py: {e}")));
        let pending = stack.pending() as u32;
        match result {
            Ok(r) => {
                stack.unsaved |= r.started;
                let early = stack.rejected_early;
                if !r.started {
                    stack.rejected_early += r.rejected;
                }
                self.live.update(|s| {
                    if r.frames != s.frames || (r.started && s.preview_rev == 0) {
                        s.preview_rev = now_ms();
                    }
                    s.frames = r.frames;
                    s.integration_s = r.integration_s;
                    s.rejected = early + r.rejected;
                    if r.last_rejection.is_some() {
                        s.last_rejection = r.last_rejection;
                    }
                    s.error = None;
                });
            }
            Err(e) => {
                eprintln!("Live stack: {e}");
                self.live.update(|s| s.error = Some(e));
            }
        }
        self.live.update(|s| {
            s.busy = false;
            s.pending = pending;
        });
        // Here, not once everything is in: stacking may lag behind capture all night.
        if stack.last_save.elapsed() >= SAVE_EVERY {
            self.save().await;
        }
        true
    }

    async fn save(&mut self) {
        let Some(stack) = self.stack.as_mut().filter(|s| s.unsaved) else { return };
        let path = stack
            .output
            .get_or_insert_with(|| output_path(&stack.folder, &stack.target, &stack.date, stack.exposure_s))
            .clone();
        stack.last_save = Instant::now();
        match script(vec!["save".into(), self.live.dir.clone(), path.clone()]).await {
            Ok(_) => {
                stack.unsaved = false;
                println!("Live stack saved to {}", path.display());
                let root = crate::sim::storage("astro_captures");
                let rel = path.strip_prefix(&root).unwrap_or(&path).to_string_lossy().into_owned();
                self.live.update(|s| s.saved_as = Some(rel));
            }
            Err(e) => {
                eprintln!("Live stack not saved: {e}");
                self.live.update(|s| s.error = Some(format!("Stack not saved: {e}")));
            }
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(1)
}

/// GET /stack_preview — the live stack as an auto-stretched JPEG
#[get("/stack_preview")]
pub async fn get_stack_preview(data: web::Data<AppState>) -> impl Responder {
    match std::fs::read(data.live_stack.preview_path()) {
        Ok(bytes) => HttpResponse::Ok()
            .content_type("image/jpeg")
            .insert_header(("Cache-Control", "no-store"))
            .body(bytes),
        Err(_) => HttpResponse::NotFound().body("No live stack yet"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn light(path: &str, exposure_s: f64) -> LightFrame {
        LightFrame { path: path.into(), target: "M42".into(), date: "20261222".into(), exposure_s }
    }

    #[test]
    fn a_stack_is_one_target_folder_and_one_exposure() {
        let s = Stack::new(&light("/c/M42/lights/a.fits", 60.0)).unwrap();
        assert!(s.takes(&light("/c/M42/lights/b.fits", 60.0)));
        assert!(!s.takes(&light("/c/M42/lights/b.fits", 30.0)));
        // Same target name in another project folder (mosaic).
        assert!(!s.takes(&light("/c/Orion/M42/lights/b.fits", 60.0)));
    }

    #[test]
    fn frames_of_an_ended_sequence_wait_for_another_light() {
        let mut s = Stack::new(&light("/c/M42/lights/a.fits", 60.0)).unwrap();
        (0..5).for_each(|n| s.push(format!("{n}").into()));
        assert_eq!(s.next_batch().len(), BATCH);
        s.ended = true;
        assert_eq!((s.pending(), s.next_batch().len()), (0, 0));
        s.push("5".into());
        assert_eq!(s.next_batch(), [PathBuf::from("4"), PathBuf::from("5")]);
        assert_eq!(s.pending(), 0);
    }

    #[test]
    fn an_earlier_stack_is_never_overwritten() {
        let dir = std::env::temp_dir().join(format!("astropi_live_stack_test_{}", std::process::id()));
        std::fs::create_dir_all(dir.join("stacks")).unwrap();
        let name = |exp| output_path(&dir, "M42", "20261222", exp).file_name().unwrap().to_string_lossy().into_owned();
        assert_eq!(name(60.0), "M42_20261222_60s_stack.fits");
        std::fs::write(dir.join("stacks").join(name(60.0)), b"").unwrap();
        assert_eq!(name(60.0), "M42_20261222_60s_stack_2.fits");
        assert_eq!(name(0.5), "M42_20261222_0.5s_stack.fits");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
