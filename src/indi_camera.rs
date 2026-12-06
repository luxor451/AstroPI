//! Universal INDI CCD camera client, driver discovery, and indiserver FIFO manager.
//!
//! Supports any INDI-compatible astro camera (ZWO ASI, QHY, ToupTek, SVBONY,
//! Player One, Atik, SBIG, FLI, Moravian, Altair, INDI DSLR drivers, CCD Simulator, etc.)
//! over the standard INDI XML/BLOB protocol on TCP port 7624.

use base64::Engine;
use flate2::read::ZlibDecoder;
use roxmltree::Document;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpStream;
use tokio::sync::{broadcast, Mutex, Notify, RwLock};
use tokio::task::AbortHandle;

/// Drivers the camera code must never stop: the V4L2 guide camera and
/// whichever mount driver is loaded (see `mount_config`).
pub fn is_protected_driver(driver: &str) -> bool {
    let d = driver.trim();
    d == "indi_v4l2_ccd" || d == crate::mount_config::active_mount_driver()
}
pub const DEFAULT_INDI_FIFO: &str = "/tmp/astropi_indi.fifo";

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum FrameType {
    #[default]
    Light,
    Dark,
    Bias,
    Flat,
}

impl FrameType {
    pub fn indi_element(self) -> &'static str {
        match self {
            FrameType::Light => "FRAME_LIGHT",
            FrameType::Dark => "FRAME_DARK",
            FrameType::Bias => "FRAME_BIAS",
            FrameType::Flat => "FRAME_FLAT",
        }
    }

    pub fn fits_imagetyp(self) -> &'static str {
        match self {
            FrameType::Light => "Light Frame",
            FrameType::Dark => "Dark Frame",
            FrameType::Bias => "Bias Frame",
            FrameType::Flat => "Flat Frame",
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct CaptureRequest {
    pub exposure_seconds: f64,
    pub iso: u64,
    pub aperture: Option<f64>,
    pub gain: Option<f64>,
    pub offset: Option<f64>,
    pub binning: u8,
    pub frame_type: FrameType,
}

impl Default for CaptureRequest {
    fn default() -> Self {
        Self {
            exposure_seconds: 5.0,
            iso: 1600,
            aperture: None,
            gain: None,
            offset: None,
            binning: 1,
            frame_type: FrameType::Light,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct NumericRange {
    pub value: f64,
    pub min: f64,
    pub max: f64,
    pub step: f64,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct CameraCapabilities {
    pub connected: bool,
    pub backend: String,
    pub model: String,
    pub indi_driver: Option<String>,
    pub indi_device: Option<String>,
    pub sensor_width: Option<u32>,
    pub sensor_height: Option<u32>,
    pub pixel_size_um: Option<f64>,
    pub bit_depth: Option<u16>,
    pub is_color: Option<bool>,
    pub bayer_pattern: Option<String>,
    pub has_iso: bool,
    pub iso_options: Vec<u64>,
    pub has_gain: bool,
    pub gain: Option<NumericRange>,
    pub has_offset: bool,
    pub offset: Option<NumericRange>,
    pub has_binning: bool,
    pub max_binning: u8,
    pub binning: u8,
    pub has_cooler: bool,
    pub cooler_on: Option<bool>,
    pub temperature_c: Option<f64>,
    pub target_temp_c: Option<f64>,
    pub cooler_power_pct: Option<f64>,
    pub exposure_min_s: Option<f64>,
    pub exposure_max_s: Option<f64>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct IndiCameraDriver {
    pub driver: String,
    pub label: String,
    pub manufacturer: String,
    pub installed: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct IndiCcdDevice {
    pub name: String,
    pub driver_exec: String,
    pub connected: bool,
    pub is_guide_camera: bool,
}

// -----------------------------------------------------------------------------
// FIFO & indiserver lifecycle helpers
// -----------------------------------------------------------------------------

pub fn default_indi_fifo_path() -> PathBuf {
    std::env::var("ASTROPI_INDI_FIFO")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(DEFAULT_INDI_FIFO))
}

pub fn validate_driver_name(driver: &str) -> Result<(), String> {
    let trimmed = driver.trim();
    if trimmed.is_empty() {
        return Err("Driver name cannot be empty".to_string());
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
    {
        return Err(format!("Invalid INDI driver name: {trimmed}"));
    }
    Ok(())
}

pub fn create_indi_fifo(fifo_path: &Path) -> std::io::Result<()> {
    if fifo_path.exists() {
        let _ = std::fs::remove_file(fifo_path);
    }
    if let Some(parent) = fifo_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let status = std::process::Command::new("mkfifo")
        .arg(fifo_path)
        .status()?;
    if !status.success() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Other,
            format!("mkfifo failed for {} with status {status}", fifo_path.display()),
        ));
    }
    Ok(())
}

/// Start `indiserver` with the fixed drivers plus `extra_drivers`
/// (the chosen mount driver, then the camera driver), skipping duplicates.
pub fn spawn_indiserver(
    fifo_path: &Path,
    port: u16,
    extra_drivers: &[&str],
) -> std::io::Result<std::process::Child> {
    create_indi_fifo(fifo_path)?;

    let mut args: Vec<String> = vec![
        "-p".to_string(),
        port.to_string(),
        "-f".to_string(),
        fifo_path.to_string_lossy().into_owned(),
    ];
    // Fixed drivers: the V4L2 guide camera (none in sim mode).
    let mut drivers: Vec<String> = crate::sim::indi_drivers().iter().map(|d| d.to_string()).collect();
    for drv in extra_drivers {
        let drv = drv.trim();
        if !drv.is_empty() && validate_driver_name(drv).is_ok() && !drivers.iter().any(|d| d == drv) {
            drivers.push(drv.to_string());
        }
    }
    args.extend(drivers);

    std::process::Command::new("indiserver").args(&args).spawn()
}

async fn write_fifo_command(fifo_path: &Path, cmd: String) -> Result<(), String> {
    if !fifo_path.exists() {
        return Err(format!(
            "INDI FIFO {} does not exist (is indiserver running with -f?)",
            fifo_path.display()
        ));
    }
    let path = fifo_path.to_path_buf();
    let fut = tokio::task::spawn_blocking(move || -> Result<(), String> {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .map_err(|e| format!("Failed to open INDI FIFO {}: {e}", path.display()))?;
        f.write_all(cmd.as_bytes())
            .and_then(|_| f.flush())
            .map_err(|e| format!("Failed to write to INDI FIFO {}: {e}", path.display()))?;
        Ok(())
    });

    match tokio::time::timeout(Duration::from_secs(2), fut).await {
        Ok(Ok(res)) => res,
        Ok(Err(e)) => Err(format!("FIFO writer task panicked: {e}")),
        Err(_) => Err(format!(
            "Timed out writing to INDI FIFO {} (indiserver may not be reading it)",
            fifo_path.display()
        )),
    }
}

pub async fn fifo_start_driver(fifo_path: &Path, driver: &str) -> Result<(), String> {
    validate_driver_name(driver)?;
    let cmd = format!("start {}\n", driver.trim());
    write_fifo_command(fifo_path, cmd).await
}

pub async fn fifo_stop_driver(fifo_path: &Path, driver: &str) -> Result<(), String> {
    validate_driver_name(driver)?;
    let trimmed = driver.trim();
    if is_protected_driver(trimmed) {
        return Err(format!(
            "Refusing to stop core INDI driver '{trimmed}'"
        ));
    }
    let cmd = format!("stop {}\n", trimmed);
    write_fifo_command(fifo_path, cmd).await
}

/// Stop a driver even if it is protected (used when swapping the mount driver).
pub async fn fifo_stop_driver_unchecked(fifo_path: &Path, driver: &str) -> Result<(), String> {
    validate_driver_name(driver)?;
    write_fifo_command(fifo_path, format!("stop {}\n", driver.trim())).await
}

// -----------------------------------------------------------------------------
// Driver Discovery
// -----------------------------------------------------------------------------

fn find_installed_binary(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    for dir in ["/usr/bin", "/usr/local/bin"] {
        let p = Path::new(dir).join(name);
        if p.is_file() {
            return true;
        }
    }
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            if dir.join(name).is_file() {
                return true;
            }
        }
    }
    false
}

fn parse_indi_xml_file(path: &Path, dev_group: &str, out: &mut Vec<IndiCameraDriver>) {
    let Ok(content) = std::fs::read_to_string(path) else {
        return;
    };
    let Ok(doc) = Document::parse(&content) else {
        return;
    };

    for group in doc
        .descendants()
        .filter(|n| n.is_element() && n.tag_name().name() == "devGroup")
    {
        if group.attribute("group") != Some(dev_group) {
            continue;
        }
        for dev in group
            .children()
            .filter(|n| n.is_element() && n.tag_name().name() == "device")
        {
            let label = dev.attribute("label").unwrap_or("").trim().to_string();
            let manufacturer = dev
                .attribute("manufacturer")
                .unwrap_or("Other")
                .trim()
                .to_string();
            let driver = dev
                .children()
                .find(|n| n.is_element() && n.tag_name().name() == "driver")
                .and_then(|n| n.text())
                .unwrap_or("")
                .trim()
                .to_string();

            if driver.is_empty() || label.is_empty() {
                continue;
            }
            if !find_installed_binary(&driver) {
                continue;
            }
            out.push(IndiCameraDriver {
                driver,
                label,
                manufacturer,
                installed: true,
            });
        }
    }
}

pub fn discover_indi_camera_drivers() -> Vec<IndiCameraDriver> {
    discover_indi_drivers("CCDs", "_ccd")
}

/// Installed INDI mount drivers (`<devGroup group="Telescopes">`), e.g. EQMod,
/// Celestron, iOptron, LX200 / OnStep, Sky-Watcher AZ-GTi, Telescope Simulator.
pub fn discover_indi_mount_drivers() -> Vec<IndiCameraDriver> {
    discover_indi_drivers("Telescopes", "_telescope")
}

/// Drivers listed under `dev_group` in `/usr/share/indi/*.xml` whose binary is
/// installed, plus any `indi_*<bin_suffix>` binary without an XML entry.
pub fn discover_indi_drivers(dev_group: &str, bin_suffix: &str) -> Vec<IndiCameraDriver> {
    let mut raw = Vec::new();
    let indi_dir = Path::new("/usr/share/indi");

    if indi_dir.is_dir() {
        let drivers_xml = indi_dir.join("drivers.xml");
        if drivers_xml.is_file() {
            parse_indi_xml_file(&drivers_xml, dev_group, &mut raw);
        }
        if let Ok(entries) = std::fs::read_dir(indi_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.extension().and_then(|e| e.to_str()) == Some("xml")
                    && p.file_name().and_then(|n| n.to_str()) != Some("drivers.xml")
                {
                    parse_indi_xml_file(&p, dev_group, &mut raw);
                }
            }
        }
    }

    // Deduplicate by (driver, label), keeping first (richer manufacturer info if duplicated).
    let mut seen: BTreeMap<(String, String), IndiCameraDriver> = BTreeMap::new();
    let mut known_drivers: std::collections::HashSet<String> = std::collections::HashSet::new();

    for item in raw {
        known_drivers.insert(item.driver.clone());
        seen.entry((item.driver.clone(), item.label.clone()))
            .or_insert(item);
    }

    // Fallback scan for any installed indi_*<suffix> binaries without an XML entry.
    for bin_dir in ["/usr/bin", "/usr/local/bin"] {
        if let Ok(entries) = std::fs::read_dir(bin_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with("indi_") && name.ends_with(bin_suffix) && entry.path().is_file() {
                    if !known_drivers.contains(&name) {
                        let label = name
                            .trim_start_matches("indi_")
                            .trim_end_matches(bin_suffix)
                            .replace('_', " ")
                            .to_uppercase();
                        seen.entry((name.clone(), label.clone())).or_insert(
                            IndiCameraDriver {
                                driver: name,
                                label,
                                manufacturer: "Other".to_string(),
                                installed: true,
                            },
                        );
                    }
                }
            }
        }
    }

    let mut list: Vec<IndiCameraDriver> = seen.into_values().collect();
    list.sort_by(|a, b| {
        let a_sim = a.driver.contains("simulator") || a.manufacturer.eq_ignore_ascii_case("Simulator");
        let b_sim = b.driver.contains("simulator") || b.manufacturer.eq_ignore_ascii_case("Simulator");
        a_sim
            .cmp(&b_sim)
            .then_with(|| a.manufacturer.to_lowercase().cmp(&b.manufacturer.to_lowercase()))
            .then_with(|| a.label.to_lowercase().cmp(&b.label.to_lowercase()))
    });
    list
}

// -----------------------------------------------------------------------------
// Internal INDI Property Store & XML / BLOB Streaming Parser
// -----------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
struct NumberElem {
    value: f64,
    min: f64,
    max: f64,
    step: f64,
    #[allow(dead_code)]
    label: String,
}

#[derive(Clone, Debug, Default)]
struct SwitchElem {
    name: String,
    #[allow(dead_code)]
    label: String,
    on: bool,
}

#[derive(Clone, Debug)]
enum PropKind {
    Number(HashMap<String, NumberElem>),
    Switch {
        items: Vec<SwitchElem>,
        #[allow(dead_code)]
        rule: String,
    },
    Text(HashMap<String, String>),
    Other,
}

#[derive(Clone, Debug)]
struct IndiProp {
    #[allow(dead_code)]
    name: String,
    state: String,
    perm: String,
    kind: PropKind,
}

#[derive(Default)]
struct IndiDeviceStore {
    devices: HashMap<String, HashMap<String, IndiProp>>,
}

#[derive(Default)]
struct BlobSlot {
    data: Vec<u8>,
    format: String,
    seq: u64,
}

pub fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn extract_attr<'a>(tag_header: &'a str, attr: &str) -> Option<&'a str> {
    // Match `attr='...'` or `attr="..."` on whitespace boundary
    let bytes = tag_header.as_bytes();
    let ab = attr.as_bytes();
    let mut idx = 0;
    while idx + ab.len() + 2 <= bytes.len() {
        if let Some(pos) = find_bytes(&bytes[idx..], ab) {
            let start = idx + pos;
            let before_ok = start == 0 || bytes[start - 1].is_ascii_whitespace();
            let eq_pos = start + ab.len();
            if before_ok && eq_pos + 1 < bytes.len() && bytes[eq_pos] == b'=' {
                let quote = bytes[eq_pos + 1];
                if quote == b'"' || quote == b'\'' {
                    let val_start = eq_pos + 2;
                    if let Some(rel_end) = bytes[val_start..].iter().position(|&b| b == quote) {
                        return Some(&tag_header[val_start..val_start + rel_end]);
                    }
                }
            }
            idx = start + 1;
        } else {
            break;
        }
    }
    None
}

struct XmlStreamScanner {
    active_tag: Option<(String, Vec<u8>, usize, usize)>,
    scan_pos: usize,
}

impl XmlStreamScanner {
    fn new() -> Self {
        Self {
            active_tag: None,
            scan_pos: 0,
        }
    }

    /// O(N) incremental XML frame extractor. Does not re-scan already scanned bytes
    /// inside multi-megabyte `<setBLOBVector>` payloads.
    fn next_message(&mut self, buffer: &mut Vec<u8>) -> Option<Vec<u8>> {
        loop {
            if let Some((_, ref close_token, start_idx, tag_end)) = self.active_tag {
                let search_from = self
                    .scan_pos
                    .max(tag_end)
                    .saturating_sub(close_token.len().saturating_sub(1))
                    .max(tag_end);
                if search_from < buffer.len() {
                    if let Some(rel_close) = find_bytes(&buffer[search_from..], close_token) {
                        let total_end = search_from + rel_close + close_token.len();
                        let msg = buffer[start_idx..total_end].to_vec();
                        buffer.drain(0..total_end);
                        self.active_tag = None;
                        self.scan_pos = 0;
                        return Some(msg);
                    }
                }
                self.scan_pos = buffer.len();
                return None;
            }

            let Some(start_idx) = buffer.iter().position(|&b| b == b'<') else {
                buffer.clear();
                self.scan_pos = 0;
                return None;
            };
            if start_idx > 0 {
                buffer.drain(0..start_idx);
            }

            // Skip XML comments <!-- ... -->
            if buffer.starts_with(b"<!--") {
                if let Some(end_rel) = find_bytes(&buffer[4..], b"-->") {
                    buffer.drain(0..4 + end_rel + 3);
                    continue;
                }
                return None;
            }
            // Skip processing instructions <? ... ?>
            if buffer.starts_with(b"<?") {
                if let Some(end_rel) = find_bytes(&buffer[2..], b"?>") {
                    buffer.drain(0..2 + end_rel + 2);
                    continue;
                }
                return None;
            }

            let Some(gt_idx) = buffer.iter().position(|&b| b == b'>') else {
                return None;
            };
            let tag_end = gt_idx + 1;

            // Self-closing tag `<tag ... />`
            if gt_idx > 1 && buffer[gt_idx - 1] == b'/' {
                let msg = buffer[..tag_end].to_vec();
                buffer.drain(0..tag_end);
                self.scan_pos = 0;
                return Some(msg);
            }

            let header = &buffer[1..gt_idx];
            let name_end = header
                .iter()
                .position(|b| b.is_ascii_whitespace())
                .unwrap_or(header.len());
            if name_end == 0 {
                // Malformed `< >`, drop `<` and resync
                buffer.drain(0..1);
                continue;
            }
            let tag_name = String::from_utf8_lossy(&header[..name_end]).into_owned();
            if tag_name.starts_with('/') {
                // Stray closing tag; drop and continue
                buffer.drain(0..tag_end);
                continue;
            }
            let close_token = format!("</{tag_name}>").into_bytes();
            self.active_tag = Some((tag_name, close_token, 0, tag_end));
            self.scan_pos = tag_end;
        }
    }
}

fn parse_set_blob_vector(msg: &[u8]) -> Result<(String, String, Vec<u8>, String), String> {
    let open_end = msg
        .iter()
        .position(|&b| b == b'>')
        .ok_or_else(|| "Malformed setBLOBVector opening tag".to_string())?;
    let header_str = std::str::from_utf8(&msg[..=open_end])
        .map_err(|e| format!("Invalid UTF-8 in setBLOBVector header: {e}"))?;
    let device = extract_attr(header_str, "device")
        .unwrap_or("")
        .to_string();
    let vec_name = extract_attr(header_str, "name").unwrap_or("").to_string();

    let body = &msg[open_end + 1..];
    let one_blob_rel = find_bytes(body, b"<oneBLOB")
        .ok_or_else(|| "setBLOBVector contains no <oneBLOB>".to_string())?;
    let one_blob_slice = &body[one_blob_rel..];
    let one_blob_gt = one_blob_slice
        .iter()
        .position(|&b| b == b'>')
        .ok_or_else(|| "Malformed <oneBLOB> opening tag".to_string())?;
    let one_blob_hdr = std::str::from_utf8(&one_blob_slice[..=one_blob_gt])
        .map_err(|e| format!("Invalid UTF-8 in oneBLOB header: {e}"))?;
    let mut format = extract_attr(one_blob_hdr, "format")
        .unwrap_or(".fits")
        .to_string();

    let b64_region = &one_blob_slice[one_blob_gt + 1..];
    let close_rel = find_bytes(b64_region, b"</oneBLOB>")
        .ok_or_else(|| "Missing </oneBLOB> closing tag".to_string())?;
    let b64_raw = &b64_region[..close_rel];

    let b64_clean: Vec<u8> = b64_raw
        .iter()
        .copied()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(&b64_clean)
        .map_err(|e| format!("Base64 decode error: {e}"))?;

    if format.to_ascii_lowercase().ends_with(".z") {
        let mut decoder = ZlibDecoder::new(decoded.as_slice());
        let mut decompressed = Vec::new();
        decoder
            .read_to_end(&mut decompressed)
            .map_err(|e| format!("Zlib decompress error: {e}"))?;
        let trimmed_len = format.len().saturating_sub(2);
        format.truncate(trimmed_len);
        Ok((device, vec_name, decompressed, format))
    } else {
        Ok((device, vec_name, decoded, format))
    }
}

async fn process_xml_message(
    msg_bytes: &[u8],
    store: &Arc<RwLock<IndiDeviceStore>>,
    blob_slot: &Arc<Mutex<BlobSlot>>,
    blob_notify: &Arc<Notify>,
    target_device: &Arc<RwLock<Option<String>>>,
    sender: &Option<broadcast::Sender<String>>,
    latest_message: &Arc<Mutex<String>>,
) -> Result<(), String> {
    if msg_bytes.starts_with(b"<setBLOBVector") {
        let (device, _vec_name, data, format) = parse_set_blob_vector(msg_bytes)?;
        let expected_dev = target_device.read().await.clone();
        if let Some(ref exp) = expected_dev {
            if &device != exp {
                return Ok(());
            }
        }
        {
            let mut slot = blob_slot.lock().await;
            slot.data = data;
            slot.format = format;
            slot.seq = slot.seq.wrapping_add(1);
        }
        blob_notify.notify_waiters();
        return Ok(());
    }

    let xml_str = std::str::from_utf8(msg_bytes).map_err(|e| e.to_string())?;
    let doc = Document::parse(xml_str).map_err(|e| e.to_string())?;
    let root = doc.root_element();
    let tag_name = root.tag_name().name();

    if tag_name == "delProperty" {
        let device = root.attribute("device").unwrap_or("unknown").to_string();
        let name = root.attribute("name");
        let mut guard = store.write().await;
        if let Some(dev_props) = guard.devices.get_mut(&device) {
            if let Some(prop_name) = name {
                dev_props.remove(prop_name);
            } else {
                dev_props.clear();
            }
        }
        return Ok(());
    }

    if tag_name == "message" {
        let device = root.attribute("device").unwrap_or("unknown");
        let message = root.attribute("message").unwrap_or("").to_string();
        if !message.is_empty() {
            let expected_dev = target_device.read().await.clone();
            let relevant = expected_dev.as_deref().map_or(true, |d| d == device);
            if relevant {
                let log_msg = format!("INDI Camera [{device}]: {message}");
                println!("{log_msg}");
                {
                    let mut m = latest_message.lock().await;
                    *m = message;
                }
                if let Some(s) = sender {
                    let _ = s.send(log_msg);
                }
            }
        }
        return Ok(());
    }

    if tag_name.ends_with("Vector") {
        let device = root.attribute("device").unwrap_or("unknown").to_string();
        let name = root.attribute("name").unwrap_or("unknown").to_string();
        let prop_state = root.attribute("state").unwrap_or("Idle").to_string();
        let perm_attr = root.attribute("perm").map(|s| s.to_string());
        let rule_attr = root.attribute("rule").map(|s| s.to_string());

        let is_number = tag_name.contains("Number");
        let is_switch = tag_name.contains("Switch");
        let is_text = tag_name.contains("Text");

        let mut guard = store.write().await;
        let dev_map = guard.devices.entry(device).or_default();
        let prev = dev_map.get(&name).cloned();

        let perm = perm_attr.unwrap_or_else(|| {
            prev.as_ref()
                .map(|p| p.perm.clone())
                .unwrap_or_else(|| "rw".to_string())
        });

        let kind = if is_number {
            let mut map = match prev.as_ref().map(|p| &p.kind) {
                Some(PropKind::Number(m)) => m.clone(),
                _ => HashMap::new(),
            };
            for child in root.children().filter(|c| c.is_element()) {
                let elem_name = child.attribute("name").unwrap_or("").to_string();
                if elem_name.is_empty() {
                    continue;
                }
                let val = child
                    .text()
                    .and_then(|t| t.trim().parse::<f64>().ok())
                    .unwrap_or(0.0);
                let prev_elem = map.get(&elem_name).cloned();
                let min = child
                    .attribute("min")
                    .and_then(|s| s.parse::<f64>().ok())
                    .unwrap_or_else(|| prev_elem.as_ref().map_or(0.0, |e| e.min));
                let max = child
                    .attribute("max")
                    .and_then(|s| s.parse::<f64>().ok())
                    .unwrap_or_else(|| prev_elem.as_ref().map_or(0.0, |e| e.max));
                let step = child
                    .attribute("step")
                    .and_then(|s| s.parse::<f64>().ok())
                    .unwrap_or_else(|| prev_elem.as_ref().map_or(1.0, |e| e.step));
                let label = child
                    .attribute("label")
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| prev_elem.as_ref().map_or_else(String::new, |e| e.label.clone()));

                map.insert(
                    elem_name,
                    NumberElem {
                        value: val,
                        min,
                        max,
                        step,
                        label,
                    },
                );
            }
            PropKind::Number(map)
        } else if is_switch {
            let prev_items = match prev.as_ref().map(|p| &p.kind) {
                Some(PropKind::Switch { items, .. }) => items.clone(),
                _ => Vec::new(),
            };
            let prev_rule = match prev.as_ref().map(|p| &p.kind) {
                Some(PropKind::Switch { rule, .. }) => rule.clone(),
                _ => "OneOfMany".to_string(),
            };
            let rule = rule_attr.unwrap_or(prev_rule);

            let mut incoming: Vec<SwitchElem> = Vec::new();
            for child in root.children().filter(|c| c.is_element()) {
                let elem_name = child.attribute("name").unwrap_or("").to_string();
                if elem_name.is_empty() {
                    continue;
                }
                let on = child.text().map(|t| t.trim() == "On").unwrap_or(false);
                let label = child
                    .attribute("label")
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| {
                        prev_items
                            .iter()
                            .find(|i| i.name == elem_name)
                            .map(|i| i.label.clone())
                            .unwrap_or_default()
                    });
                incoming.push(SwitchElem {
                    name: elem_name,
                    label,
                    on,
                });
            }
            let items = if tag_name.starts_with("def") || prev_items.is_empty() {
                incoming
            } else {
                // Merge partial switch updates while preserving option order from defSwitchVector.
                let mut merged = prev_items;
                for inc in incoming {
                    if let Some(existing) = merged.iter_mut().find(|i| i.name == inc.name) {
                        existing.on = inc.on;
                    } else {
                        merged.push(inc);
                    }
                }
                merged
            };
            PropKind::Switch { items, rule }
        } else if is_text {
            let mut map = match prev.as_ref().map(|p| &p.kind) {
                Some(PropKind::Text(m)) => m.clone(),
                _ => HashMap::new(),
            };
            for child in root.children().filter(|c| c.is_element()) {
                let elem_name = child.attribute("name").unwrap_or("").to_string();
                if elem_name.is_empty() {
                    continue;
                }
                let txt = child.text().unwrap_or("").trim().to_string();
                map.insert(elem_name, txt);
            }
            PropKind::Text(map)
        } else {
            PropKind::Other
        };

        dev_map.insert(
            name.clone(),
            IndiProp {
                name,
                state: prop_state,
                perm,
                kind,
            },
        );
    }

    Ok(())
}

// -----------------------------------------------------------------------------
// Live INDI CCD Device Enumeration
// -----------------------------------------------------------------------------

fn is_ccd_device(props: &HashMap<String, IndiProp>) -> bool {
    if props.contains_key("CCD_EXPOSURE")
        || props.contains_key("CCD_INFO")
        || props.contains_key("CCD1")
    {
        return true;
    }
    if let Some(IndiProp {
        kind: PropKind::Text(t),
        ..
    }) = props.get("DRIVER_INFO")
    {
        if let Some(iface_str) = t.get("DRIVER_INTERFACE") {
            if let Ok(iface) = iface_str.trim().parse::<u64>() {
                if (iface & 0x02) != 0 {
                    return true;
                }
            }
        }
        if let Some(exec) = t.get("DRIVER_EXEC") {
            if exec.trim().ends_with("_ccd") {
                return true;
            }
        }
    }
    false
}

fn collect_ccd_devices(
    store: &IndiDeviceStore,
    guide_camera_name: Option<&str>,
) -> Vec<IndiCcdDevice> {
    let mut out = Vec::new();
    for (dev_name, props) in &store.devices {
        if !is_ccd_device(props) {
            continue;
        }
        let driver_exec = match props.get("DRIVER_INFO") {
            Some(IndiProp {
                kind: PropKind::Text(t),
                ..
            }) => t.get("DRIVER_EXEC").cloned().unwrap_or_default(),
            _ => String::new(),
        };
        let connected = match props.get("CONNECTION") {
            Some(IndiProp {
                kind: PropKind::Switch { items, .. },
                ..
            }) => items.iter().any(|i| i.name == "CONNECT" && i.on),
            _ => false,
        };
        let is_guide_camera = guide_camera_name
            .map(|g| !g.trim().is_empty() && g.trim().eq_ignore_ascii_case(dev_name))
            .unwrap_or(false);

        out.push(IndiCcdDevice {
            name: dev_name.clone(),
            driver_exec,
            connected,
            is_guide_camera,
        });
    }
    out.sort_by(|a, b| a.is_guide_camera.cmp(&b.is_guide_camera).then(a.name.cmp(&b.name)));
    out
}

pub async fn list_indi_ccd_devices(
    host: &str,
    port: u16,
    guide_camera_name: Option<&str>,
) -> Result<Vec<IndiCcdDevice>, String> {
    let store = probe_indi_devices(host, port).await?;
    Ok(collect_ccd_devices(&store, guide_camera_name))
}

/// A mount the INDI server currently exposes.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct IndiMountDevice {
    pub name: String,
    pub driver_exec: String,
    pub connected: bool,
}

fn is_mount_device(props: &HashMap<String, IndiProp>) -> bool {
    if props.contains_key("EQUATORIAL_EOD_COORD") {
        return true;
    }
    if let Some(IndiProp { kind: PropKind::Text(t), .. }) = props.get("DRIVER_INFO") {
        if let Some(iface) = t.get("DRIVER_INTERFACE").and_then(|v| v.trim().parse::<u64>().ok()) {
            if iface & 0x01 != 0 {
                return true; // TELESCOPE_INTERFACE
            }
        }
    }
    false
}

/// Mounts (telescope interface) on the INDI server at `host:port`.
pub async fn list_indi_mount_devices(host: &str, port: u16) -> Result<Vec<IndiMountDevice>, String> {
    let store = probe_indi_devices(host, port).await?;
    let mut out: Vec<IndiMountDevice> = store
        .devices
        .iter()
        .filter(|(_, props)| is_mount_device(props))
        .map(|(name, props)| IndiMountDevice {
            name: name.clone(),
            driver_exec: match props.get("DRIVER_INFO") {
                Some(IndiProp { kind: PropKind::Text(t), .. }) => t.get("DRIVER_EXEC").cloned().unwrap_or_default(),
                _ => String::new(),
            },
            connected: match props.get("CONNECTION") {
                Some(IndiProp { kind: PropKind::Switch { items, .. }, .. }) => items.iter().any(|i| i.name == "CONNECT" && i.on),
                _ => false,
            },
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// One `getProperties` round trip: every device and property the server defines.
async fn probe_indi_devices(host: &str, port: u16) -> Result<IndiDeviceStore, String> {
    let addr = format!("{host}:{port}");
    let stream = TcpStream::connect(&addr)
        .await
        .map_err(|e| format!("Failed to connect to INDI server at {addr}: {e}"))?;
    let (mut reader, mut writer) = stream.into_split();

    writer
        .write_all(b"<getProperties version=\"1.7\" />\n")
        .await
        .map_err(|e| format!("Failed to query INDI properties: {e}"))?;

    let store = Arc::new(RwLock::new(IndiDeviceStore::default()));
    let blob_slot = Arc::new(Mutex::new(BlobSlot::default()));
    let blob_notify = Arc::new(Notify::new());
    let target_device = Arc::new(RwLock::new(None));
    let latest_message = Arc::new(Mutex::new(String::new()));

    let mut scanner = XmlStreamScanner::new();
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 32768];
    let overall_deadline = Instant::now() + Duration::from_millis(800);
    let mut last_rx = Instant::now();
    let mut received_any = false;

    loop {
        let now = Instant::now();
        if now >= overall_deadline {
            break;
        }
        if received_any && now.duration_since(last_rx) >= Duration::from_millis(200) {
            break;
        }
        let wait_for = (overall_deadline - now).min(Duration::from_millis(100));
        match tokio::time::timeout(wait_for, reader.read(&mut chunk)).await {
            Ok(Ok(0)) => break,
            Ok(Ok(n)) => {
                received_any = true;
                last_rx = Instant::now();
                buffer.extend_from_slice(&chunk[..n]);
                while let Some(msg) = scanner.next_message(&mut buffer) {
                    let _ = process_xml_message(
                        &msg,
                        &store,
                        &blob_slot,
                        &blob_notify,
                        &target_device,
                        &None,
                        &latest_message,
                    )
                    .await;
                }
            }
            Ok(Err(_)) => break,
            Err(_) => {
                // timeout tick — check quiet window above
            }
        }
    }

    let store = std::mem::take(&mut *store.write().await);
    Ok(store)
}

// -----------------------------------------------------------------------------
// IndiCamera Client
// -----------------------------------------------------------------------------

struct IndiCameraInner {
    writer: Mutex<OwnedWriteHalf>,
    store: Arc<RwLock<IndiDeviceStore>>,
    device_name: String,
    driver_name: Option<String>,
    blob_slot: Arc<Mutex<BlobSlot>>,
    blob_notify: Arc<Notify>,
    latest_message: Arc<Mutex<String>>,
    reader_abort: Mutex<Option<AbortHandle>>,
}

impl Drop for IndiCameraInner {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.reader_abort.try_lock() {
            if let Some(handle) = guard.take() {
                handle.abort();
            }
        }
    }
}

#[derive(Clone)]
pub struct IndiCamera {
    inner: Arc<IndiCameraInner>,
}

impl IndiCamera {
    async fn send_xml(&self, xml: &str) -> Result<(), String> {
        let mut w = self.inner.writer.lock().await;
        w.write_all(xml.as_bytes())
            .await
            .map_err(|e| format!("INDI write failed: {e}"))?;
        w.write_all(b"\n")
            .await
            .map_err(|e| format!("INDI write newline failed: {e}"))?;
        w.flush()
            .await
            .map_err(|e| format!("INDI flush failed: {e}"))?;
        Ok(())
    }

    async fn send_switch(&self, prop_name: &str, switches: &[(&str, bool)]) -> Result<(), String> {
        let dev_esc = xml_escape(&self.inner.device_name);
        let prop_esc = xml_escape(prop_name);
        let mut xml = format!("<newSwitchVector device=\"{dev_esc}\" name=\"{prop_esc}\">");
        for (name, on) in switches {
            let elem_esc = xml_escape(name);
            let val = if *on { "On" } else { "Off" };
            xml.push_str(&format!("<oneSwitch name=\"{elem_esc}\">{val}</oneSwitch>"));
        }
        xml.push_str("</newSwitchVector>");
        self.send_xml(&xml).await
    }

    async fn send_numbers(&self, prop_name: &str, numbers: &[(&str, f64)]) -> Result<(), String> {
        let dev_esc = xml_escape(&self.inner.device_name);
        let prop_esc = xml_escape(prop_name);
        let mut xml = format!("<newNumberVector device=\"{dev_esc}\" name=\"{prop_esc}\">");
        for (name, val) in numbers {
            let elem_esc = xml_escape(name);
            xml.push_str(&format!("<oneNumber name=\"{elem_esc}\">{val}</oneNumber>"));
        }
        xml.push_str("</newNumberVector>");
        self.send_xml(&xml).await
    }

    async fn reader_loop(
        mut reader: OwnedReadHalf,
        store: Arc<RwLock<IndiDeviceStore>>,
        blob_slot: Arc<Mutex<BlobSlot>>,
        blob_notify: Arc<Notify>,
        target_device: Arc<RwLock<Option<String>>>,
        sender: Option<broadcast::Sender<String>>,
        latest_message: Arc<Mutex<String>>,
    ) {
        let mut scanner = XmlStreamScanner::new();
        let mut buffer = Vec::with_capacity(65536);
        let mut temp = [0u8; 65536];

        loop {
            match reader.read(&mut temp).await {
                Ok(0) => break,
                Ok(n) => {
                    buffer.extend_from_slice(&temp[..n]);
                    while let Some(msg) = scanner.next_message(&mut buffer) {
                        if let Err(e) = process_xml_message(
                            &msg,
                            &store,
                            &blob_slot,
                            &blob_notify,
                            &target_device,
                            &sender,
                            &latest_message,
                        )
                        .await
                        {
                            eprintln!("[IndiCamera] XML parse warning: {e}");
                        }
                    }
                }
                Err(e) => {
                    eprintln!("[IndiCamera] Socket read error: {e}");
                    break;
                }
            }
        }
    }

    pub async fn connect(
        host: &str,
        port: u16,
        preferred_device: Option<&str>,
        guide_camera_name: Option<&str>,
        driver_hint: Option<&str>,
        sender: Option<broadcast::Sender<String>>,
    ) -> Result<Self, String> {
        let addr = format!("{host}:{port}");
        let stream = TcpStream::connect(&addr)
            .await
            .map_err(|e| format!("Failed to connect to INDI server at {addr}: {e}"))?;
        let (reader, mut writer) = stream.into_split();

        let store = Arc::new(RwLock::new(IndiDeviceStore::default()));
        let blob_slot = Arc::new(Mutex::new(BlobSlot::default()));
        let blob_notify = Arc::new(Notify::new());
        let target_device = Arc::new(RwLock::new(None));
        let latest_message = Arc::new(Mutex::new(String::new()));

        let join = tokio::spawn(Self::reader_loop(
            reader,
            store.clone(),
            blob_slot.clone(),
            blob_notify.clone(),
            target_device.clone(),
            sender,
            latest_message.clone(),
        ));
        let abort_handle = join.abort_handle();

        if let Err(e) = writer.write_all(b"<getProperties version=\"1.7\" />\n").await {
            abort_handle.abort();
            return Err(format!("Failed to send getProperties: {e}"));
        }
        let _ = writer.flush().await;

        // Discover CCD device on this INDI server (wait up to 4s).
        let preferred = preferred_device.map(str::trim).filter(|s| !s.is_empty());
        let drv_hint = driver_hint.map(str::trim).filter(|s| !s.is_empty());

        let mut chosen: Option<IndiCcdDevice> = None;
        let discover_deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < discover_deadline {
            {
                let guard = store.read().await;
                let candidates = collect_ccd_devices(&guard, guide_camera_name);
                if let Some(pref) = preferred {
                    if let Some(hit) = candidates.iter().find(|d| d.name == pref) {
                        chosen = Some(hit.clone());
                        break;
                    }
                } else if let Some(hint) = drv_hint {
                    if let Some(hit) = candidates
                        .iter()
                        .find(|d| !d.is_guide_camera && d.driver_exec == hint)
                    {
                        chosen = Some(hit.clone());
                        break;
                    }
                    // Also allow matching any non-guide CCD if properties settled after 1.5s
                    if Instant::now() + Duration::from_millis(2500) < discover_deadline {
                        // keep waiting briefly for hinted driver
                    } else if let Some(hit) = candidates.iter().find(|d| !d.is_guide_camera) {
                        chosen = Some(hit.clone());
                        break;
                    }
                } else if let Some(hit) = candidates.iter().find(|d| !d.is_guide_camera) {
                    chosen = Some(hit.clone());
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }

        // Fallback: if nothing matched preferred/non-guide, take any CCD device.
        if chosen.is_none() {
            let guard = store.read().await;
            let candidates = collect_ccd_devices(&guard, guide_camera_name);
            if let Some(pref) = preferred {
                chosen = candidates.into_iter().find(|d| d.name == pref);
            } else {
                chosen = candidates
                    .iter()
                    .find(|d| !d.is_guide_camera)
                    .cloned()
                    .or_else(|| candidates.into_iter().next());
            }
        }

        let chosen = match chosen {
            Some(c) => c,
            None => {
                abort_handle.abort();
                return Err(match preferred {
                    Some(p) => format!("INDI CCD device '{p}' not found on {addr}"),
                    None => format!("No INDI CCD camera device found on {addr}"),
                });
            }
        };

        *target_device.write().await = Some(chosen.name.clone());

        let cam = IndiCamera {
            inner: Arc::new(IndiCameraInner {
                writer: Mutex::new(writer),
                store,
                device_name: chosen.name.clone(),
                driver_name: if chosen.driver_exec.is_empty() {
                    drv_hint.map(|s| s.to_string())
                } else {
                    Some(chosen.driver_exec.clone())
                },
                blob_slot,
                blob_notify,
                latest_message,
                reader_abort: Mutex::new(Some(abort_handle)),
            }),
        };

        // Connect device via CONNECTION switch if not already connected.
        if !chosen.connected {
            cam.send_switch("CONNECTION", &[("CONNECT", true), ("DISCONNECT", false)])
                .await?;
            let conn_deadline = Instant::now() + Duration::from_secs(10);
            let mut connected = false;
            while Instant::now() < conn_deadline {
                {
                    let guard = cam.inner.store.read().await;
                    if let Some(props) = guard.devices.get(&cam.inner.device_name) {
                        if let Some(IndiProp {
                            kind: PropKind::Switch { items, .. },
                            ..
                        }) = props.get("CONNECTION")
                        {
                            if items.iter().any(|i| i.name == "CONNECT" && i.on) {
                                connected = true;
                                break;
                            }
                        }
                    }
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            if !connected {
                let msg = cam.inner.latest_message.lock().await.clone();
                return Err(format!(
                    "Timed out connecting to INDI camera '{}'{}",
                    cam.inner.device_name,
                    if msg.is_empty() {
                        String::new()
                    } else {
                        format!(": {msg}")
                    }
                ));
            }
        }

        // Enable BLOB delivery on this socket (`Also` keeps normal properties flowing too).
        let dev_esc = xml_escape(&cam.inner.device_name);
        cam.send_xml(&format!("<enableBLOB device=\"{dev_esc}\">Also</enableBLOB>"))
            .await?;

        // Wait up to 2s for CCD_EXPOSURE and CCD_INFO to arrive.
        let prop_deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < prop_deadline {
            {
                let guard = cam.inner.store.read().await;
                if let Some(props) = guard.devices.get(&cam.inner.device_name) {
                    if props.contains_key("CCD_EXPOSURE") && props.contains_key("CCD_INFO") {
                        break;
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        // Prefer client upload & uncompressed FITS for fast local transfer (`.z` still decoded).
        let (has_upload, has_compression) = {
            let guard = cam.inner.store.read().await;
            let props = guard.devices.get(&cam.inner.device_name);
            (
                props.map_or(false, |p| p.contains_key("UPLOAD_MODE")),
                props.map_or(false, |p| p.contains_key("CCD_COMPRESSION")),
            )
        };
        if has_upload {
            let _ = cam
                .send_switch(
                    "UPLOAD_MODE",
                    &[
                        ("UPLOAD_CLIENT", true),
                        ("UPLOAD_LOCAL", false),
                        ("UPLOAD_BOTH", false),
                    ],
                )
                .await;
        }
        if has_compression {
            let _ = cam
                .send_switch(
                    "CCD_COMPRESSION",
                    &[("INDI_DISABLED", true), ("INDI_ENABLED", false)],
                )
                .await;
        }

        Ok(cam)
    }

    pub fn device_name(&self) -> &str {
        &self.inner.device_name
    }

    #[allow(dead_code)]
    pub fn driver_name(&self) -> Option<&str> {
        self.inner.driver_name.as_deref()
    }

    fn find_number_in_props<'a>(
        props: &'a HashMap<String, IndiProp>,
        candidates: &[(&'a str, &'a str)],
    ) -> Option<(&'a str, &'a str, &'a NumberElem, &'a str)> {
        for &(prop_name, elem_name) in candidates {
            if let Some(prop) = props.get(prop_name) {
                if let PropKind::Number(map) = &prop.kind {
                    if let Some(elem) = map.get(elem_name) {
                        return Some((prop_name, elem_name, elem, &prop.perm));
                    }
                }
            }
        }
        None
    }

    pub async fn capabilities(&self) -> CameraCapabilities {
        let guard = self.inner.store.read().await;
        let props = guard.devices.get(&self.inner.device_name);

        let mut caps = CameraCapabilities {
            connected: true,
            backend: "indi".to_string(),
            model: self.inner.device_name.clone(),
            indi_driver: self.inner.driver_name.clone(),
            indi_device: Some(self.inner.device_name.clone()),
            binning: 1,
            max_binning: 1,
            ..Default::default()
        };

        let Some(props) = props else {
            return caps;
        };

        if let Some(IndiProp {
            kind: PropKind::Switch { items, .. },
            ..
        }) = props.get("CONNECTION")
        {
            caps.connected = items.iter().any(|i| i.name == "CONNECT" && i.on);
        }

        // Sensor geometry & pixel size
        if let Some(IndiProp {
            kind: PropKind::Number(m),
            ..
        }) = props.get("CCD_INFO")
        {
            if let Some(e) = m.get("CCD_MAX_X") {
                if e.value > 0.0 {
                    caps.sensor_width = Some(e.value.round() as u32);
                }
            }
            if let Some(e) = m.get("CCD_MAX_Y") {
                if e.value > 0.0 {
                    caps.sensor_height = Some(e.value.round() as u32);
                }
            }
            if let Some(e) = m.get("CCD_PIXEL_SIZE").or_else(|| m.get("CCD_PIXEL_SIZE_X")) {
                if e.value > 0.0 {
                    caps.pixel_size_um = Some(e.value);
                }
            }
            if let Some(e) = m.get("CCD_BITSPERPIXEL") {
                if e.value > 0.0 {
                    caps.bit_depth = Some(e.value.round() as u16);
                }
            }
        }

        // CFA / color
        if let Some(IndiProp {
            kind: PropKind::Text(t),
            ..
        }) = props.get("CCD_CFA")
        {
            if let Some(pat) = t.get("CFA_TYPE") {
                let trimmed = pat.trim();
                if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("MONO") {
                    caps.is_color = Some(true);
                    caps.bayer_pattern = Some(trimmed.to_string());
                } else if !trimmed.is_empty() {
                    caps.is_color = Some(false);
                }
            }
        }
        if caps.is_color.is_none() {
            if let Some(IndiProp {
                kind: PropKind::Switch { items, .. },
                ..
            }) = props.get("CCD_CAPTURE_FORMAT")
            {
                let has_color = items
                    .iter()
                    .any(|i| i.name.contains("RGB") || i.name.contains("RAW") || i.label.contains("RGB"));
                if has_color {
                    caps.is_color = Some(true);
                }
            }
        }

        // Exposure bounds
        if let Some((_, _, exp, _)) = Self::find_number_in_props(props, &[("CCD_EXPOSURE", "CCD_EXPOSURE_VALUE")]) {
            caps.exposure_min_s = Some(exp.min);
            caps.exposure_max_s = Some(exp.max);
        }

        // Gain
        if let Some((_, _, g, _)) = Self::find_number_in_props(
            props,
            &[
                ("CCD_GAIN", "GAIN"),
                ("CCD_CONTROLS", "Gain"),
                ("CCD_CONTROLS", "GAIN"),
            ],
        ) {
            caps.has_gain = true;
            caps.gain = Some(NumericRange {
                value: g.value,
                min: g.min,
                max: g.max,
                step: g.step,
            });
        }

        // Offset
        if let Some((_, _, o, _)) = Self::find_number_in_props(
            props,
            &[
                ("CCD_OFFSET", "OFFSET"),
                ("CCD_CONTROLS", "Offset"),
                ("CCD_CONTROLS", "OFFSET"),
                ("CCD_CONTROLS", "Brightness"),
            ],
        ) {
            caps.has_offset = true;
            caps.offset = Some(NumericRange {
                value: o.value,
                min: o.min,
                max: o.max,
                step: o.step,
            });
        }

        // ISO (for INDI DSLR drivers)
        for iso_prop in ["CCD_ISO", "DSLR_ISO"] {
            if let Some(IndiProp {
                kind: PropKind::Switch { items, .. },
                ..
            }) = props.get(iso_prop)
            {
                let parsed: Vec<u64> = items
                    .iter()
                    .filter_map(|i| {
                        i.name
                            .trim_start_matches("ISO_")
                            .parse::<u64>()
                            .ok()
                            .or_else(|| i.label.trim().parse::<u64>().ok())
                    })
                    .collect();
                if !parsed.is_empty() {
                    caps.has_iso = true;
                    caps.iso_options = parsed;
                    break;
                }
            }
        }

        // Binning
        if let Some((_, _, bin, _)) = Self::find_number_in_props(props, &[("CCD_BINNING", "HOR_BIN")]) {
            caps.has_binning = true;
            caps.binning = bin.value.round().max(1.0) as u8;
            let max_b = if bin.max >= 1.0 { bin.max.round() as u8 } else { 4 };
            caps.max_binning = max_b.max(1);
        }

        // Cooler & temperature
        if let Some((_, _, temp, perm)) =
            Self::find_number_in_props(props, &[("CCD_TEMPERATURE", "CCD_TEMPERATURE_VALUE")])
        {
            caps.temperature_c = Some(temp.value);
            if perm.contains('w') || props.contains_key("CCD_COOLER") {
                caps.has_cooler = true;
            }
        }
        if let Some(IndiProp {
            kind: PropKind::Switch { items, .. },
            ..
        }) = props.get("CCD_COOLER")
        {
            caps.has_cooler = true;
            caps.cooler_on = Some(items.iter().any(|i| i.name == "COOLER_ON" && i.on));
        }
        if let Some((_, _, pwr, _)) =
            Self::find_number_in_props(props, &[("CCD_COOLER_POWER", "CCD_COOLER_POWER")])
        {
            caps.cooler_power_pct = Some(pwr.value);
        }

        caps
    }

    pub async fn set_gain(&self, val: f64) -> Result<(), String> {
        let target = {
            let guard = self.inner.store.read().await;
            let props = guard
                .devices
                .get(&self.inner.device_name)
                .ok_or_else(|| "INDI camera properties not loaded".to_string())?;
            Self::find_number_in_props(
                props,
                &[
                    ("CCD_GAIN", "GAIN"),
                    ("CCD_CONTROLS", "Gain"),
                    ("CCD_CONTROLS", "GAIN"),
                ],
            )
            .map(|(p, e, elem, _)| {
                let clamped = if elem.max > elem.min {
                    val.clamp(elem.min, elem.max)
                } else {
                    val
                };
                (p.to_string(), e.to_string(), clamped)
            })
        };

        if let Some((prop, elem, clamped)) = target {
            self.send_numbers(&prop, &[(&elem, clamped)]).await
        } else {
            Ok(()) // Driver has no gain property — ignore gracefully
        }
    }

    pub async fn set_offset(&self, val: f64) -> Result<(), String> {
        let target = {
            let guard = self.inner.store.read().await;
            let props = guard
                .devices
                .get(&self.inner.device_name)
                .ok_or_else(|| "INDI camera properties not loaded".to_string())?;
            Self::find_number_in_props(
                props,
                &[
                    ("CCD_OFFSET", "OFFSET"),
                    ("CCD_CONTROLS", "Offset"),
                    ("CCD_CONTROLS", "OFFSET"),
                    ("CCD_CONTROLS", "Brightness"),
                ],
            )
            .map(|(p, e, elem, _)| {
                let clamped = if elem.max > elem.min {
                    val.clamp(elem.min, elem.max)
                } else {
                    val
                };
                (p.to_string(), e.to_string(), clamped)
            })
        };

        if let Some((prop, elem, clamped)) = target {
            self.send_numbers(&prop, &[(&elem, clamped)]).await
        } else {
            Ok(())
        }
    }

    pub async fn set_iso(&self, iso: u64) -> Result<(), String> {
        let match_info = {
            let guard = self.inner.store.read().await;
            let Some(props) = guard.devices.get(&self.inner.device_name) else {
                return Ok(());
            };
            let mut found = None;
            for prop_name in ["CCD_ISO", "DSLR_ISO"] {
                if let Some(IndiProp {
                    kind: PropKind::Switch { items, .. },
                    ..
                }) = props.get(prop_name)
                {
                    if let Some(hit) = items.iter().find(|i| {
                        i.name.trim_start_matches("ISO_") == iso.to_string()
                            || i.label.trim() == iso.to_string()
                    }) {
                        found = Some((prop_name.to_string(), hit.name.clone()));
                        break;
                    }
                }
            }
            found
        };

        if let Some((prop_name, elem_name)) = match_info {
            self.send_switch(&prop_name, &[(&elem_name, true)]).await
        } else {
            Ok(())
        }
    }

    pub async fn set_binning(&self, bin: u8) -> Result<(), String> {
        let bin = bin.max(1);
        let has_bin = {
            let guard = self.inner.store.read().await;
            guard
                .devices
                .get(&self.inner.device_name)
                .map_or(false, |p| p.contains_key("CCD_BINNING"))
        };
        if !has_bin {
            return Ok(());
        }
        let b = bin as f64;
        self.send_numbers("CCD_BINNING", &[("HOR_BIN", b), ("VER_BIN", b)])
            .await
    }

    pub async fn set_frame_type(&self, ft: FrameType) -> Result<(), String> {
        let has_ft = {
            let guard = self.inner.store.read().await;
            guard
                .devices
                .get(&self.inner.device_name)
                .map_or(false, |p| p.contains_key("CCD_FRAME_TYPE"))
        };
        if !has_ft {
            return Ok(());
        }
        self.send_switch("CCD_FRAME_TYPE", &[(ft.indi_element(), true)])
            .await
    }

    pub async fn set_cooling(&self, enabled: bool, target_temp_c: Option<f64>) -> Result<(), String> {
        let (has_cooler_switch, has_temp_prop, temp_perm) = {
            let guard = self.inner.store.read().await;
            let props = guard
                .devices
                .get(&self.inner.device_name)
                .ok_or_else(|| "INDI camera properties not loaded".to_string())?;
            let cooler_sw = props.contains_key("CCD_COOLER");
            let temp_info = props.get("CCD_TEMPERATURE");
            (
                cooler_sw,
                temp_info.is_some(),
                temp_info.map(|p| p.perm.clone()).unwrap_or_default(),
            )
        };

        if !has_cooler_switch && !(has_temp_prop && temp_perm.contains('w')) {
            return Err("Camera does not support active cooling".to_string());
        }

        if has_cooler_switch {
            let sw = if enabled {
                [("COOLER_ON", true), ("COOLER_OFF", false)]
            } else {
                [("COOLER_ON", false), ("COOLER_OFF", true)]
            };
            self.send_switch("CCD_COOLER", &sw).await?;
        }

        if enabled {
            if let Some(temp) = target_temp_c {
                if has_temp_prop {
                    self.send_numbers("CCD_TEMPERATURE", &[("CCD_TEMPERATURE_VALUE", temp)])
                        .await?;
                }
            }
        }
        Ok(())
    }

    pub async fn abort_exposure(&self) -> Result<(), String> {
        let has_abort = {
            let guard = self.inner.store.read().await;
            guard
                .devices
                .get(&self.inner.device_name)
                .map_or(false, |p| p.contains_key("CCD_ABORT_EXPOSURE"))
        };
        if has_abort {
            self.send_switch("CCD_ABORT_EXPOSURE", &[("ABORT", true)])
                .await
        } else {
            Ok(())
        }
    }

    pub async fn disconnect(&self) -> Result<(), String> {
        let _ = self
            .send_switch("CONNECTION", &[("CONNECT", false), ("DISCONNECT", true)])
            .await;
        if let Some(handle) = self.inner.reader_abort.lock().await.take() {
            handle.abort();
        }
        Ok(())
    }

    pub async fn take_photo(
        &self,
        req: &CaptureRequest,
        save_path: &Path,
        cancel_flag: Option<&AtomicBool>,
    ) -> Result<PathBuf, String> {
        std::fs::create_dir_all(save_path)
            .map_err(|e| format!("Failed to create capture directory {}: {e}", save_path.display()))?;

        // Configure frame type, binning, gain/offset or ISO.
        self.set_frame_type(req.frame_type).await?;
        self.set_binning(req.binning).await?;
        if let Some(g) = req.gain {
            self.set_gain(g).await?;
        } else {
            // For INDI DSLR drivers when gain isn't explicitly set
            let _ = self.set_iso(req.iso).await;
        }
        if let Some(off) = req.offset {
            self.set_offset(off).await?;
        }

        // Clamp exposure against driver bounds.
        let exp_bounds = {
            let guard = self.inner.store.read().await;
            guard.devices.get(&self.inner.device_name).and_then(|props| {
                Self::find_number_in_props(props, &[("CCD_EXPOSURE", "CCD_EXPOSURE_VALUE")])
                    .map(|(_, _, e, _)| (e.min, e.max))
            })
        };

        let mut exp_s = if matches!(req.frame_type, FrameType::Bias) || req.exposure_seconds <= 0.0 {
            exp_bounds.map(|(min, _)| min).unwrap_or(0.0001).max(0.0001)
        } else {
            req.exposure_seconds
        };
        if let Some((min_e, max_e)) = exp_bounds {
            if max_e > min_e {
                exp_s = exp_s.clamp(min_e.max(0.0001), max_e);
            }
        }

        // Snapshot BLOB sequence before triggering exposure.
        let start_seq = self.inner.blob_slot.lock().await.seq;
        let notified = self.inner.blob_notify.notified();
        tokio::pin!(notified);

        self.send_numbers("CCD_EXPOSURE", &[("CCD_EXPOSURE_VALUE", exp_s)])
            .await?;

        let timeout_dur = Duration::from_secs_f64((exp_s + 60.0).max(65.0));
        let deadline = Instant::now() + timeout_dur;
        let mut tick = tokio::time::interval(Duration::from_millis(100));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            // Check if BLOB arrived
            {
                let mut slot = self.inner.blob_slot.lock().await;
                if slot.seq != start_seq {
                    let ext = normalize_blob_extension(&slot.format);
                    let ts_ms = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis();
                    let filename = format!("indi_{ts_ms}.{ext}");
                    let mut dest = save_path.join(&filename);
                    if dest.exists() {
                        dest = save_path.join(format!("indi_{ts_ms}_1.{ext}"));
                    }
                    std::fs::write(&dest, &slot.data).map_err(|e| {
                        format!("Failed to write captured image {}: {e}", dest.display())
                    })?;
                    // Free multi-megabyte buffer immediately after saving to disk.
                    slot.data.clear();
                    slot.data.shrink_to_fit();
                    return Ok(dest);
                }
            }

            // Check cancellation (inverted polarity: true = keep running, false = cancel)
            if let Some(flag) = cancel_flag {
                if !flag.load(Ordering::Relaxed) {
                    let _ = self.abort_exposure().await;
                    return Err("Exposure cancelled".to_string());
                }
            }

            // Check driver alert
            {
                let guard = self.inner.store.read().await;
                if let Some(props) = guard.devices.get(&self.inner.device_name) {
                    if let Some(exp_prop) = props.get("CCD_EXPOSURE") {
                        if exp_prop.state == "Alert" {
                            let msg = self.inner.latest_message.lock().await.clone();
                            return Err(format!(
                                "INDI exposure alert{}",
                                if msg.is_empty() {
                                    String::new()
                                } else {
                                    format!(": {msg}")
                                }
                            ));
                        }
                    }
                }
            }

            if Instant::now() >= deadline {
                let _ = self.abort_exposure().await;
                return Err("Timeout waiting for INDI CCD image".to_string());
            }

            tokio::select! {
                _ = &mut notified => {
                    notified.set(self.inner.blob_notify.notified());
                }
                _ = tick.tick() => {}
            }
        }
    }
}

fn normalize_blob_extension(format: &str) -> String {
    let trimmed = format.trim().trim_start_matches('.').to_ascii_lowercase();
    let base = trimmed.strip_suffix(".z").unwrap_or(&trimmed);
    match base {
        "fits" | "fit" | "cr2" | "cr3" | "nef" | "arw" | "dng" | "raf" | "orf" | "jpg"
        | "jpeg" | "png" | "tif" | "tiff" => base.to_string(),
        _ => "fits".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::ZlibEncoder;
    use flate2::Compression;
    use std::io::Write;

    #[test]
    fn test_xml_escape() {
        assert_eq!(
            xml_escape("QHYCCD & <Test> \"1\" '2'"),
            "QHYCCD &amp; &lt;Test&gt; &quot;1&quot; &apos;2&apos;"
        );
    }

    #[test]
    fn test_discover_finds_simulator() {
        let drivers = discover_indi_camera_drivers();
        assert!(
            drivers.iter().any(|d| d.driver == "indi_simulator_ccd"),
            "Expected indi_simulator_ccd in discovered drivers: {:?}",
            drivers
        );
    }

    #[test]
    fn test_blob_extraction_and_zlib_decompression() {
        let payload = b"SIMPLE  =                    T / test fits payload";
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(payload).unwrap();
        let compressed = encoder.finish().unwrap();
        let b64 = base64::engine::general_purpose::STANDARD.encode(&compressed);

        let xml = format!(
            "<setBLOBVector device='CCD Simulator' name='CCD1' state='Ok'>\
             <oneBLOB name='CCD1' size='{}' format='.fits.z'>\n{}\n</oneBLOB>\
             </setBLOBVector>",
            payload.len(),
            b64
        );

        let mut scanner = XmlStreamScanner::new();
        let mut buf = Vec::new();
        // Feed in small chunks to verify incremental framing across chunk boundaries.
        let mut extracted = None;
        for chunk in xml.as_bytes().chunks(17) {
            buf.extend_from_slice(chunk);
            if let Some(msg) = scanner.next_message(&mut buf) {
                extracted = Some(msg);
            }
        }
        let msg = extracted.expect("Expected complete setBLOBVector message");
        let (dev, name, data, format) = parse_set_blob_vector(&msg).unwrap();
        assert_eq!(dev, "CCD Simulator");
        assert_eq!(name, "CCD1");
        assert_eq!(format, ".fits");
        assert_eq!(data.as_slice(), payload);
    }

    struct ChildGuard(std::process::Child, PathBuf);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
            let _ = std::fs::remove_file(&self.1);
        }
    }

    #[tokio::test]
    async fn test_live_indi_simulator_end_to_end() {
        if !find_installed_binary("indiserver") || !find_installed_binary("indi_simulator_ccd") {
            eprintln!("Skipping live INDI simulator test (binaries missing)");
            return;
        }

        // Fail instead of hanging if the simulator stops answering.
        tokio::time::timeout(Duration::from_secs(120), live_indi_simulator_end_to_end())
            .await
            .expect("live INDI simulator test timed out after 120 s");
    }

    async fn live_indi_simulator_end_to_end() {
        // A free ephemeral port, not a fixed one: a leftover indiserver from an
        // interrupted run would otherwise own the port, ours would exit with
        // "bind: Address already in use", and the test would talk to the stale one.
        let port: u16 = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .expect("no free TCP port")
            .port();
        let fifo = PathBuf::from(format!("/tmp/astropi_test_indi_{}.fifo", std::process::id()));
        create_indi_fifo(&fifo).expect("mkfifo failed");

        let child = std::process::Command::new("indiserver")
            .args(["-p", &port.to_string(), "-f", fifo.to_str().unwrap()])
            .spawn()
            .expect("spawn indiserver failed");
        let mut guard = ChildGuard(child, fifo.clone());

        tokio::time::sleep(Duration::from_millis(500)).await;
        if let Ok(Some(status)) = guard.0.try_wait() {
            panic!("indiserver exited at startup on port {port} ({status})");
        }

        fifo_start_driver(&fifo, "indi_simulator_ccd")
            .await
            .expect("fifo_start_driver failed");
        tokio::time::sleep(Duration::from_millis(1200)).await;

        let devices = list_indi_ccd_devices("127.0.0.1", port, None)
            .await
            .expect("list_indi_ccd_devices failed");
        assert!(
            devices.iter().any(|d| d.name == "CCD Simulator"),
            "Expected CCD Simulator in devices: {:?}",
            devices
        );

        let cam = IndiCamera::connect(
            "127.0.0.1",
            port,
            Some("CCD Simulator"),
            None,
            Some("indi_simulator_ccd"),
            None,
        )
        .await
        .expect("IndiCamera::connect failed");

        let caps = cam.capabilities().await;
        assert!(caps.connected);
        assert_eq!(caps.backend, "indi");
        assert!(caps.sensor_width.unwrap_or(0) > 0);
        assert!(caps.sensor_height.unwrap_or(0) > 0);
        assert!(caps.pixel_size_um.unwrap_or(0.0) > 0.0);
        assert!(caps.has_gain);
        assert!(caps.has_binning);
        assert!(caps.has_cooler);

        cam.set_gain(50.0).await.unwrap();
        cam.set_offset(10.0).await.unwrap();
        cam.set_cooling(true, Some(-10.0)).await.unwrap();

        let tmp_dir = std::env::temp_dir().join(format!("astropi_indi_cap_{}", std::process::id()));
        let light_req = CaptureRequest {
            exposure_seconds: 0.5,
            binning: 2,
            gain: Some(50.0),
            offset: Some(10.0),
            frame_type: FrameType::Light,
            ..Default::default()
        };
        let light_path = cam
            .take_photo(&light_req, &tmp_dir, None)
            .await
            .expect("Light capture failed");
        let light_bytes = std::fs::read(&light_path).unwrap();
        assert!(light_bytes.starts_with(b"SIMPLE  ="), "Expected FITS header");

        let bias_req = CaptureRequest {
            exposure_seconds: 0.0,
            binning: 1,
            frame_type: FrameType::Bias,
            ..Default::default()
        };
        let bias_path = cam
            .take_photo(&bias_req, &tmp_dir, None)
            .await
            .expect("Bias capture failed");
        let bias_bytes = std::fs::read(&bias_path).unwrap();
        assert!(bias_bytes.starts_with(b"SIMPLE  ="), "Expected FITS header for bias");

        // Test mid-exposure abort (inverted polarity: false = cancel).
        let is_running = Arc::new(AtomicBool::new(true));
        let is_running_bg = is_running.clone();
        let cancel_handle = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            is_running_bg.store(false, Ordering::Relaxed);
        });
        let t0 = Instant::now();
        let long_req = CaptureRequest {
            exposure_seconds: 10.0,
            frame_type: FrameType::Light,
            ..Default::default()
        };
        let abort_res = cam
            .take_photo(&long_req, &tmp_dir, Some(is_running.as_ref()))
            .await;
        let _ = cancel_handle.await;
        assert!(abort_res.is_err(), "Expected aborted exposure to return Err");
        assert!(
            t0.elapsed() < Duration::from_secs(4),
            "Abort took too long: {:?}",
            t0.elapsed()
        );

        cam.disconnect().await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}
