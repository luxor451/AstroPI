//! Async PHD2 EventMonitoring JSON-RPC client (default `127.0.0.1:4400`).
//!
//! Maintains a persistent background TCP connection to a headless PHD2 instance,
//! tracks live guiding state and rolling RMS from `GuideStep` events, and exposes
//! RPC helpers for sequence coordination (start guiding, dither, settle, stop).

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::tcp::OwnedWriteHalf;
use tokio::net::TcpStream;
use tokio::sync::{broadcast, oneshot, Mutex, Notify, RwLock};

use crate::state::GuideSettings;

const MAX_GUIDE_HISTORY: usize = 60;
const RPC_TIMEOUT_SECS: u64 = 10;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct GuideSample {
    pub timestamp: f64,
    pub ra_arcsec: f64,
    pub dec_arcsec: f64,
    pub ra_dur_ms: f64,
    pub dec_dur_ms: f64,
    pub snr: f64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Phd2Status {
    pub connected: bool,
    pub equipment_connected: bool,
    pub app_state: String,
    pub calibrated: bool,
    pub pixel_scale: f64,
    pub exposure_ms: u32,
    pub rms_ra_arcsec: f64,
    pub rms_dec_arcsec: f64,
    pub rms_total_arcsec: f64,
    pub last_snr: f64,
    pub last_hfd: f64,
    pub last_star_mass: f64,
    pub settling: bool,
    pub last_error: Option<String>,
    pub history: Vec<GuideSample>,
    pub frame_count: u64,
    pub star_x: Option<f64>,
    pub star_y: Option<f64>,
    /// Live calibration progress (PHD2 `Calibrating` events), `None` when not calibrating.
    pub calibration: Option<CalibrationProgress>,
    /// PHD2 lock position (`LockPositionSet`), guide camera pixels.
    pub lock_x: Option<f64>,
    pub lock_y: Option<f64>,
    /// Full guide frame size in pixels, learned from the last `/guider/frame`.
    pub frame_width: u32,
    pub frame_height: u32,
    /// Stars PHD2 guides on (primary first), read from its debug log by `/guider/status`.
    #[serde(default)]
    pub guide_stars: Vec<crate::phd2_config::GuideStar>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct CalibrationProgress {
    pub direction: String,
    pub step: u32,
    pub dist_px: f64,
}

impl Default for Phd2Status {
    fn default() -> Self {
        Self {
            connected: false,
            equipment_connected: false,
            app_state: "Disconnected".to_string(),
            calibrated: false,
            pixel_scale: 0.0,
            exposure_ms: 2000,
            rms_ra_arcsec: 0.0,
            rms_dec_arcsec: 0.0,
            rms_total_arcsec: 0.0,
            last_snr: 0.0,
            last_hfd: 0.0,
            last_star_mass: 0.0,
            settling: false,
            last_error: None,
            history: Vec::new(),
            frame_count: 0,
            star_x: None,
            star_y: None,
            calibration: None,
            lock_x: None,
            lock_y: None,
            frame_width: 0,
            frame_height: 0,
            guide_stars: Vec::new(),
        }
    }
}

#[derive(Clone, Debug)]
struct SettleDoneEvent {
    status: i64,
    error: Option<String>,
}

struct Phd2Inner {
    status: RwLock<Phd2Status>,
    writer: Mutex<Option<OwnedWriteHalf>>,
    pending: Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>,
    next_id: AtomicU64,
    event_sender: broadcast::Sender<String>,
    last_settle: Mutex<Option<SettleDoneEvent>>,
    settle_notify: Notify,
}

/// Thread-safe, cheaply cloneable handle to the background PHD2 JSON-RPC client.
#[derive(Clone)]
pub struct Phd2Client {
    inner: Arc<Phd2Inner>,
}

impl Phd2Client {
    /// Create a new `Phd2Client` and spawn its non-fatal background reconnect loop.
    pub fn new(event_sender: broadcast::Sender<String>) -> Self {
        let client = Self {
            inner: Arc::new(Phd2Inner {
                status: RwLock::new(Phd2Status::default()),
                writer: Mutex::new(None),
                pending: Mutex::new(HashMap::new()),
                next_id: AtomicU64::new(1),
                event_sender,
                last_settle: Mutex::new(None),
                settle_notify: Notify::new(),
            }),
        };

        let bg = client.clone();
        tokio::spawn(async move {
            bg.connection_loop().await;
        });

        client
    }

    /// Return a snapshot of the current PHD2 status and guide error history.
    pub async fn status(&self) -> Phd2Status {
        self.inner.status.read().await.clone()
    }

    /// Remember the full guide frame size (for drawing star markers over the preview).
    pub async fn set_frame_size(&self, width: u32, height: u32) {
        let mut st = self.inner.status.write().await;
        st.frame_width = width;
        st.frame_height = height;
    }

    /// Whether the TCP connection to PHD2's JSON-RPC server is active.
    pub async fn is_connected(&self) -> bool {
        self.inner.status.read().await.connected
    }

    /// Send a JSON-RPC request to PHD2 and wait up to 10 s for its response.
    pub async fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let req = if params.is_null() {
            json!({ "method": method, "id": id })
        } else {
            json!({ "method": method, "params": params, "id": id })
        };
        let mut line = serde_json::to_string(&req).map_err(|e| format!("JSON serialize error: {e}"))?;
        line.push('\n');

        let (tx, rx) = oneshot::channel();
        {
            let mut pending = self.inner.pending.lock().await;
            pending.insert(id, tx);
        }

        let write_result = {
            let mut writer_guard = self.inner.writer.lock().await;
            match writer_guard.as_mut() {
                Some(writer) => {
                    let res = writer.write_all(line.as_bytes()).await;
                    if res.is_ok() {
                        writer.flush().await
                    } else {
                        res
                    }
                }
                None => {
                    self.inner.pending.lock().await.remove(&id);
                    return Err("PHD2 not connected".to_string());
                }
            }
        };

        if let Err(e) = write_result {
            self.inner.pending.lock().await.remove(&id);
            return Err(format!("PHD2 write failed: {e}"));
        }

        match tokio::time::timeout(Duration::from_secs(RPC_TIMEOUT_SECS), rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err("PHD2 RPC channel closed".to_string()),
            Err(_) => {
                self.inner.pending.lock().await.remove(&id);
                Err(format!("PHD2 RPC timeout calling {method}"))
            }
        }
    }

    pub async fn set_connected(&self, connected: bool) -> Result<(), String> {
        if connected {
            // The INDI V4L2 driver does not restore its capture mode on connect and
            // cannot open long /dev/v4l/by-id paths: fix both before PHD2 connects.
            match crate::phd2_config::prepare_guide_camera().await {
                Ok(Some(msg)) => println!("{msg}"),
                Ok(None) => {}
                Err(e) => {
                    eprintln!("Guide camera setup failed: {e}");
                    let _ = self
                        .inner
                        .event_sender
                        .send(format!("Guide camera setup failed: {e}"));
                }
            }
        }
        self.call("set_connected", json!([connected])).await?;
        let mut st = self.inner.status.write().await;
        st.equipment_connected = connected;
        Ok(())
    }

    /// Set the RA and Dec guide-algorithm aggressiveness (percent, 0–100).
    ///
    /// PHD2 names the parameter per algorithm (`aggression` for Hysteresis and
    /// ResistSwitch, which take a 0–1 fraction; percent-scaled names on others),
    /// so the name is looked up on each axis and the scale taken from its
    /// current value. Axes whose algorithm has no aggressiveness are skipped.
    /// PHD2 stores the new values in its profile.
    pub async fn set_aggressiveness(&self, ra_pct: f64, dec_pct: f64) -> Result<String, String> {
        let mut applied = Vec::new();
        for (axis, pct) in [("ra", ra_pct), ("dec", dec_pct)] {
            let pct = pct.clamp(0.0, 100.0);
            let names = self.call("get_algo_param_names", json!({ "axis": axis })).await?;
            let Some(name) = aggressiveness_param(&names) else {
                continue;
            };
            let current = self
                .call("get_algo_param", json!({ "axis": axis, "name": name }))
                .await?
                .as_f64()
                .unwrap_or(0.0);
            let value = aggressiveness_value(&name, current, pct);
            self.call("set_algo_param", json!({ "axis": axis, "name": name, "value": value }))
                .await?;
            applied.push(format!("{} {pct:.0}%", axis.to_uppercase()));
        }
        Ok(if applied.is_empty() {
            "PHD2 guide algorithms have no aggressiveness setting".to_string()
        } else {
            format!("PHD2 aggressiveness set: {}", applied.join(", "))
        })
    }

    pub async fn start_loop(&self) -> Result<(), String> {
        self.call("loop", Value::Null).await.map(|_| ())
    }

    pub async fn stop_capture(&self) -> Result<(), String> {
        self.call("stop_capture", Value::Null).await.map(|_| ())
    }

    pub async fn find_star(&self) -> Result<Value, String> {
        self.call("find_star", Value::Null).await
    }

    pub async fn save_image(&self) -> Result<String, String> {
        let val = self.call("save_image", Value::Null).await?;
        let filename = val
            .get("filename")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "PHD2 save_image did not return a filename".to_string())?;
        Ok(filename.to_string())
    }

    pub async fn start_guiding(
        &self,
        settle_pixels: f64,
        settle_time_s: f64,
        settle_timeout_s: f64,
        recalibrate: bool,
    ) -> Result<(), String> {
        let params = json!([
            {
                "pixels": settle_pixels,
                "time": settle_time_s,
                "timeout": settle_timeout_s
            },
            recalibrate
        ]);
        self.call("guide", params).await.map(|_| ())
    }

    pub async fn set_paused(&self, paused: bool, full: bool) -> Result<(), String> {
        let params = if paused && full {
            json!([true, "full"])
        } else {
            json!([paused])
        };
        self.call("set_paused", params).await.map(|_| ())
    }

    pub async fn clear_calibration(&self) -> Result<(), String> {
        self.call("clear_calibration", json!(["both"])).await?;
        let mut st = self.inner.status.write().await;
        st.calibrated = false;
        Ok(())
    }

    pub async fn set_exposure_ms(&self, ms: u32) -> Result<(), String> {
        self.call("set_exposure", json!([ms])).await?;
        let mut st = self.inner.status.write().await;
        st.exposure_ms = ms;
        Ok(())
    }

    pub async fn get_exposure_durations(&self) -> Result<Vec<u32>, String> {
        let val = self.call("get_exposure_durations", Value::Null).await?;
        let arr = val
            .as_array()
            .ok_or_else(|| "Invalid exposure durations response".to_string())?;
        Ok(arr
            .iter()
            .filter_map(|v| v.as_u64().map(|n| n as u32))
            .collect())
    }

    pub async fn clear_settle_signal(&self) {
        *self.inner.last_settle.lock().await = None;
    }

    /// Wait for the next `SettleDone` notification after a `guide` or `dither` call.
    pub async fn wait_for_settle(
        &self,
        timeout_s: f64,
        is_running: Option<&AtomicBool>,
    ) -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_secs_f64(timeout_s.max(5.0) + 10.0);

        loop {
            if let Some(flag) = is_running {
                if !flag.load(Ordering::Relaxed) {
                    return Err("Cancelled while waiting for PHD2 settle".to_string());
                }
            }
            if !self.is_connected().await {
                return Err("PHD2 disconnected while settling".to_string());
            }

            let notified = self.inner.settle_notify.notified();
            tokio::pin!(notified);

            if let Some(ev) = self.inner.last_settle.lock().await.take() {
                if ev.status == 0 {
                    return Ok(());
                }
                return Err(ev
                    .error
                    .unwrap_or_else(|| format!("PHD2 settle failed (status {})", ev.status)));
            }

            if Instant::now() >= deadline {
                return Err("Timed out waiting for PHD2 settle".to_string());
            }

            tokio::select! {
                _ = &mut notified => {}
                _ = tokio::time::sleep(Duration::from_millis(500)) => {}
            }
        }
    }

    /// Connect equipment if needed, start guiding, and block until settled.
    pub async fn start_guiding_and_wait(
        &self,
        settings: &GuideSettings,
        recalibrate: bool,
        is_running: Option<&AtomicBool>,
    ) -> Result<(), String> {
        let eq_conn = self.inner.status.read().await.equipment_connected;
        if !eq_conn {
            self.set_connected(true).await?;
        }
        self.clear_settle_signal().await;
        self.start_guiding(
            settings.settle_pixels,
            settings.settle_time_s,
            settings.settle_timeout_s,
            recalibrate,
        )
        .await?;
        self.wait_for_settle(settings.settle_timeout_s, is_running)
            .await
    }

    /// Trigger a dither in PHD2 and wait until settling completes.
    pub async fn dither_and_wait(
        &self,
        pixels: f64,
        ra_only: bool,
        settings: &GuideSettings,
        is_running: Option<&AtomicBool>,
    ) -> Result<(), String> {
        self.clear_settle_signal().await;
        let params = json!([
            pixels,
            ra_only,
            {
                "pixels": settings.settle_pixels,
                "time": settings.settle_time_s,
                "timeout": settings.settle_timeout_s
            }
        ]);
        self.call("dither", params).await?;
        self.wait_for_settle(settings.settle_timeout_s, is_running)
            .await
    }

    /// Stop PHD2 capture/guiding before a mount slew, returning whether it was actively guiding.
    pub async fn stop_if_active(&self, sender: &broadcast::Sender<String>) -> bool {
        let (connected, app_state) = {
            let st = self.inner.status.read().await;
            (st.connected, st.app_state.clone())
        };
        if !connected {
            return false;
        }
        let is_active = matches!(
            app_state.as_str(),
            "Guiding" | "Calibrating" | "Paused" | "LostLock" | "Looping" | "Selected"
        );
        if !is_active {
            return false;
        }
        let was_guiding = matches!(
            app_state.as_str(),
            "Guiding" | "Calibrating" | "Paused" | "LostLock"
        );
        if let Err(e) = self.stop_capture().await {
            eprintln!("Warning: failed to stop PHD2 capture before mount move: {e}");
        } else if was_guiding {
            let _ = sender.send("Stopped PHD2 guiding for mount slew.".to_string());
        }
        was_guiding
    }

    async fn refresh_initial_state(&self) {
        if let Ok(Value::String(state)) = self.call("get_app_state", Value::Null).await {
            self.inner.status.write().await.app_state = state;
        }
        if let Ok(Value::Bool(eq)) = self.call("get_connected", Value::Null).await {
            self.inner.status.write().await.equipment_connected = eq;
        }
        if let Ok(Value::Bool(cal)) = self.call("get_calibrated", Value::Null).await {
            self.inner.status.write().await.calibrated = cal;
        }
        if let Ok(val) = self.call("get_pixel_scale", Value::Null).await {
            if let Some(ps) = val.as_f64() {
                self.inner.status.write().await.pixel_scale = ps;
            }
        }
        if let Ok(val) = self.call("get_exposure", Value::Null).await {
            if let Some(exp) = val.as_u64() {
                self.inner.status.write().await.exposure_ms = exp as u32;
            }
        }
    }

    async fn connection_loop(self) {
        let host = std::env::var("PHD2_HOST").unwrap_or_else(|_| "127.0.0.1".to_string());
        let port = std::env::var("PHD2_PORT")
            .ok()
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(4400);
        let addr = format!("{host}:{port}");
        let mut was_connected_before = false;

        loop {
            match tokio::time::timeout(Duration::from_secs(3), TcpStream::connect(&addr)).await {
                Ok(Ok(stream)) => {
                    println!("PHD2 connected at {addr}");
                    let _ = self.inner.event_sender.send("PHD2 connected.".to_string());
                    was_connected_before = true;

                    let (read_half, write_half) = stream.into_split();
                    {
                        *self.inner.writer.lock().await = Some(write_half);
                        let mut st = self.inner.status.write().await;
                        st.connected = true;
                        st.last_error = None;
                    }

                    let bootstrap = self.clone();
                    tokio::spawn(async move {
                        bootstrap.refresh_initial_state().await;
                    });

                    let mut lines = BufReader::new(read_half).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        if line.trim().is_empty() {
                            continue;
                        }
                        if let Ok(val) = serde_json::from_str::<Value>(&line) {
                            self.handle_message(val).await;
                        }
                    }

                    // Connection closed or read error
                    *self.inner.writer.lock().await = None;
                    self.fail_all_pending("PHD2 disconnected").await;
                    {
                        let mut st = self.inner.status.write().await;
                        st.connected = false;
                        st.equipment_connected = false;
                        st.app_state = "Disconnected".to_string();
                        st.settling = false;
                    }
                    self.inner.settle_notify.notify_waiters();
                    println!("PHD2 disconnected.");
                    let _ = self.inner.event_sender.send("PHD2 disconnected.".to_string());
                }
                _ => {
                    if was_connected_before {
                        was_connected_before = false;
                    }
                }
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    }

    async fn fail_all_pending(&self, reason: &str) {
        let mut pending = self.inner.pending.lock().await;
        for (_, tx) in pending.drain() {
            let _ = tx.send(Err(reason.to_string()));
        }
    }

    async fn handle_message(&self, val: Value) {
        if let Some(id) = val.get("id").and_then(|v| v.as_u64()) {
            let tx = self.inner.pending.lock().await.remove(&id);
            if let Some(tx) = tx {
                if let Some(err) = val.get("error") {
                    let msg = err
                        .get("message")
                        .and_then(|m| m.as_str())
                        .unwrap_or("PHD2 RPC error")
                        .to_string();
                    let _ = tx.send(Err(msg));
                } else {
                    let result = val.get("result").cloned().unwrap_or(Value::Null);
                    let _ = tx.send(Ok(result));
                }
            }
            return;
        }

        let Some(event) = val.get("Event").and_then(|v| v.as_str()) else {
            return;
        };

        match event {
            "AppState" => {
                if let Some(s) = val.get("State").and_then(|v| v.as_str()) {
                    self.inner.status.write().await.app_state = s.to_string();
                }
            }
            "StartGuiding" => {
                let mut st = self.inner.status.write().await;
                st.app_state = "Guiding".to_string();
                st.calibration = None;
                st.history.clear();
                st.rms_ra_arcsec = 0.0;
                st.rms_dec_arcsec = 0.0;
                st.rms_total_arcsec = 0.0;
                st.last_error = None;
            }
            "GuidingStopped" | "LoopingExposuresStopped" => {
                let mut st = self.inner.status.write().await;
                st.app_state = "Stopped".to_string();
                st.settling = false;
                st.calibration = None;
            }
            "LoopingExposures" => {
                let mut st = self.inner.status.write().await;
                st.app_state = "Looping".to_string();
                if let Some(frame) = val.get("Frame").and_then(|v| v.as_u64()) {
                    st.frame_count = frame;
                }
                if let Some(star) = val.get("Star") {
                    if let Some(snr) = star.get("SNR").and_then(|v| v.as_f64()) {
                        st.last_snr = snr;
                    }
                    if let Some(hfd) = star.get("HFD").and_then(|v| v.as_f64()) {
                        st.last_hfd = hfd;
                    }
                    if let Some(mass) = star.get("StarMass").and_then(|v| v.as_f64()) {
                        st.last_star_mass = mass;
                    }
                }
                if let Some(snr) = val.get("SNR").and_then(|v| v.as_f64()) {
                    st.last_snr = snr;
                }
                if let Some(hfd) = val.get("HFD").and_then(|v| v.as_f64()) {
                    st.last_hfd = hfd;
                }
                if let Some(mass) = val.get("StarMass").and_then(|v| v.as_f64()) {
                    st.last_star_mass = mass;
                }
            }
            "Paused" => {
                self.inner.status.write().await.app_state = "Paused".to_string();
            }
            "Resumed" => {
                self.inner.status.write().await.app_state = "Guiding".to_string();
            }
            "StartCalibration" => {
                let mut st = self.inner.status.write().await;
                st.app_state = "Calibrating".to_string();
                st.calibration = None;
            }
            "Calibrating" => {
                let mut st = self.inner.status.write().await;
                st.app_state = "Calibrating".to_string();
                st.calibration = Some(CalibrationProgress {
                    direction: val
                        .get("dir")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    step: val.get("step").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
                    dist_px: val.get("dist").and_then(|v| v.as_f64()).unwrap_or(0.0),
                });
            }
            "CalibrationComplete" => {
                let mut st = self.inner.status.write().await;
                st.calibrated = true;
                st.calibration = None;
                st.last_error = None;
            }
            "CalibrationFailed" => {
                let reason = val
                    .get("Reason")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Unknown calibration error")
                    .to_string();
                {
                    let mut st = self.inner.status.write().await;
                    st.calibrated = false;
                    st.calibration = None;
                    st.last_error = Some(reason.clone());
                }
                let _ = self
                    .inner
                    .event_sender
                    .send(format!("PHD2 calibration failed: {reason}"));
            }
            "StarSelected" => {
                let mut st = self.inner.status.write().await;
                st.app_state = "Selected".to_string();
                st.last_error = None;
                st.star_x = val.get("X").and_then(|v| v.as_f64());
                st.star_y = val.get("Y").and_then(|v| v.as_f64());
            }
            "LockPositionSet" => {
                let mut st = self.inner.status.write().await;
                st.lock_x = val.get("X").and_then(|v| v.as_f64());
                st.lock_y = val.get("Y").and_then(|v| v.as_f64());
            }
            "LockPositionLost" => {
                let mut st = self.inner.status.write().await;
                st.lock_x = None;
                st.lock_y = None;
            }
            "StarLost" => {
                let reason = val
                    .get("Status")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Star lost")
                    .to_string();
                let mut st = self.inner.status.write().await;
                st.app_state = "LostLock".to_string();
                st.last_error = Some(reason);
            }
            "SettleBegin" => {
                self.inner.status.write().await.settling = true;
            }
            "SettleDone" => {
                let status_code = val.get("Status").and_then(|v| v.as_i64()).unwrap_or(-1);
                let error = val.get("Error").and_then(|v| v.as_str()).map(String::from);
                {
                    let mut st = self.inner.status.write().await;
                    st.settling = false;
                    if status_code != 0 {
                        st.last_error = error.clone();
                    }
                }
                *self.inner.last_settle.lock().await = Some(SettleDoneEvent {
                    status: status_code,
                    error,
                });
                self.inner.settle_notify.notify_waiters();
            }
            "GuideStep" => {
                let mut st = self.inner.status.write().await;
                let scale = if st.pixel_scale > 0.0 {
                    st.pixel_scale
                } else {
                    1.0
                };
                let ra_raw = val.get("RADistanceRaw").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let dec_raw = val.get("DECDistanceRaw").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let ra_dir = val.get("RADirection").and_then(|v| v.as_str()).unwrap_or("");
                let dec_dir = val.get("DECDirection").and_then(|v| v.as_str()).unwrap_or("");
                let ra_dur = val.get("RADuration").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let dec_dur = val.get("DECDuration").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let snr = val.get("SNR").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let hfd = val.get("HFD").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let star_mass = val.get("StarMass").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let timestamp = val.get("Timestamp").and_then(|v| v.as_f64()).unwrap_or(0.0);

                let signed_ra_dur = if ra_dir == "West" { -ra_dur } else { ra_dur };
                let signed_dec_dur = if dec_dir == "South" { -dec_dur } else { dec_dur };

                let sample = GuideSample {
                    timestamp,
                    ra_arcsec: ra_raw * scale,
                    dec_arcsec: dec_raw * scale,
                    ra_dur_ms: signed_ra_dur,
                    dec_dur_ms: signed_dec_dur,
                    snr,
                };

                if st.history.len() >= MAX_GUIDE_HISTORY {
                    st.history.remove(0);
                }
                st.history.push(sample);

                let n = st.history.len() as f64;
                let sum_ra2: f64 = st.history.iter().map(|s| s.ra_arcsec * s.ra_arcsec).sum();
                let sum_dec2: f64 = st.history.iter().map(|s| s.dec_arcsec * s.dec_arcsec).sum();
                st.rms_ra_arcsec = (sum_ra2 / n).sqrt();
                st.rms_dec_arcsec = (sum_dec2 / n).sqrt();
                st.rms_total_arcsec = (st.rms_ra_arcsec.powi(2) + st.rms_dec_arcsec.powi(2)).sqrt();
                st.last_snr = snr;
                st.last_hfd = hfd;
                st.last_star_mass = star_mass;
                // Current primary star position = lock position + camera offset.
                if let (Some(lx), Some(ly), Some(dx), Some(dy)) = (
                    st.lock_x,
                    st.lock_y,
                    val.get("dx").and_then(|v| v.as_f64()),
                    val.get("dy").and_then(|v| v.as_f64()),
                ) {
                    st.star_x = Some(lx + dx);
                    st.star_y = Some(ly + dy);
                }
                st.app_state = "Guiding".to_string();
                st.last_error = None;
            }
            "Alert" => {
                let msg = val
                    .get("Msg")
                    .and_then(|v| v.as_str())
                    .unwrap_or("PHD2 alert")
                    .to_string();
                self.inner.status.write().await.last_error = Some(msg.clone());
                let _ = self.inner.event_sender.send(format!("PHD2 Alert: {msg}"));
            }
            "ConfigurationChange" => {
                let refresher = self.clone();
                tokio::spawn(async move {
                    refresher.refresh_initial_state().await;
                });
            }
            _ => {}
        }
    }
}

/// The aggressiveness parameter in a `get_algo_param_names` reply, if any.
fn aggressiveness_param(names: &Value) -> Option<String> {
    names
        .as_array()?
        .iter()
        .filter_map(|n| n.as_str())
        .find(|n| n.to_ascii_lowercase().contains("aggress"))
        .map(str::to_string)
}

/// Value to send for `pct` percent: a 0–1 fraction for `aggression` (and any
/// parameter currently at or below 1), the percent itself otherwise.
fn aggressiveness_value(name: &str, current: f64, pct: f64) -> f64 {
    if name.eq_ignore_ascii_case("aggression") || current <= 1.0 {
        pct / 100.0
    } else {
        pct
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn aggressiveness_param_and_scale() {
        let names = serde_json::json!(["minMove", "hysteresis", "aggression"]);
        assert_eq!(super::aggressiveness_param(&names).as_deref(), Some("aggression"));
        assert_eq!(super::aggressiveness_param(&serde_json::json!(["minMove"])), None);
        assert!((super::aggressiveness_value("aggression", 0.7, 55.0) - 0.55).abs() < 1e-9);
        assert!((super::aggressiveness_value("AggressivenessFactor", 80.0, 55.0) - 55.0).abs() < 1e-9);
    }
}
