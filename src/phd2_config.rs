//! Headless PHD2 equipment profile (`~/.PHDGuidingV2`), INDI V4L2 configuration
//! (`~/.indi/V4L2 CCD_config.xml`), and `/dev/v4l` camera discovery.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

const NON_CAMERA_PATTERNS: &[&str] = &[
    "rkvdec",
    "rkvenc",
    "hantro",
    "rga",
    "video-dec",
    "video-enc",
    "rkisp",
];

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Phd2ProfileConfig {
    pub profile_name: String,
    pub indi_host: String,
    pub indi_port: u16,
    pub indi_camera: String,
    pub indi_mount: String,
    pub video_device: String,
    pub pixel_size_um: f64,
    pub focal_length_mm: u32,
}

impl Default for Phd2ProfileConfig {
    fn default() -> Self {
        Self {
            profile_name: "AstroPI".to_string(),
            indi_host: "localhost".to_string(),
            indi_port: 7624,
            indi_camera: "V4L2 CCD".to_string(),
            indi_mount: "EQMod Mount".to_string(),
            video_device: String::new(),
            pixel_size_um: 2.9,
            focal_length_mm: 182,
        }
    }
}

#[derive(Serialize, Clone, Debug)]
pub struct V4l2Device {
    pub path: String,
    pub by_id: Option<String>,
    pub name: String,
}

fn is_non_camera_device(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    NON_CAMERA_PATTERNS.iter().any(|pat| lower.contains(pat))
}

/// False when the node only exposes compressed streams INDI cannot decode (H.264/HEVC).
fn has_usable_pixel_format(path: &str) -> bool {
    let Ok(output) = std::process::Command::new("v4l2-ctl")
        .args([&format!("--device={path}"), "--list-formats"])
        .output()
    else {
        return true;
    };
    if !output.status.success() {
        return true;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let fourccs: Vec<String> = stdout
        .lines()
        .filter_map(|line| {
            let after = line.split_once("]: '")?.1;
            Some(after.split('\'').next()?.trim().to_ascii_uppercase())
        })
        .collect();
    if fourccs.is_empty() {
        return true;
    }
    fourccs
        .iter()
        .any(|f| !matches!(f.as_str(), "H264" | "HEVC" | "H265" | "VP80" | "VP90"))
}

fn is_video_capture_node(path: &str, by_id: Option<&str>) -> bool {
    if !has_usable_pixel_format(path) {
        return false;
    }
    if let Ok(output) = std::process::Command::new("v4l2-ctl")
        .args([&format!("--device={path}"), "--all"])
        .output()
    {
        if output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            if let Some(idx) = stdout.find("Device Caps") {
                return stdout[idx..].contains("Video Capture");
            }
            return stdout.contains("Video Capture");
        }
    }

    // Fallback when v4l2-ctl is unavailable: skip UVC metadata nodes (-video-index1..3).
    if let Some(link) = by_id {
        if link.contains("-video-index1")
            || link.contains("-video-index2")
            || link.contains("-video-index3")
        {
            return false;
        }
    }
    true
}

fn parse_v4l2_ctl_devices() -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Ok(output) = std::process::Command::new("v4l2-ctl")
        .arg("--list-devices")
        .output()
    else {
        return map;
    };

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut current_header: Option<String> = None;

    for raw_line in stdout.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            current_header = None;
            continue;
        }

        let is_indented = raw_line.starts_with('\t') || raw_line.starts_with(' ');
        if !is_indented {
            let header = trimmed.trim_end_matches(':').trim().to_string();
            current_header = if header.is_empty() {
                None
            } else {
                Some(header)
            };
        } else if let Some(ref header) = current_header {
            if trimmed.starts_with("/dev/video") {
                map.insert(trimmed.to_string(), header.clone());
            }
        }
    }

    map
}

fn device_sort_key(dev: &V4l2Device) -> (u8, String) {
    let name_l = dev.name.to_ascii_lowercase();
    let by_id_l = dev
        .by_id
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase();

    let tier = if name_l.contains("microdia") || by_id_l.contains("microdia") {
        0
    } else if name_l.contains("usb") || by_id_l.contains("usb") {
        1
    } else {
        2
    };

    (tier, dev.path.clone())
}

pub fn list_v4l2_devices() -> Vec<V4l2Device> {
    let ctl_names = parse_v4l2_ctl_devices();

    // Map canonical `/dev/videoX` -> chosen `/dev/v4l/by-id/...` symlink path.
    let mut by_id_map: BTreeMap<String, String> = BTreeMap::new();

    if let Ok(entries) = std::fs::read_dir("/dev/v4l/by-id") {
        let mut symlinks: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|entry| entry.path()))
            .collect();
        symlinks.sort();

        for link_path in symlinks {
            let Ok(canonical) = std::fs::canonicalize(&link_path) else {
                continue;
            };
            let canonical_str = canonical.to_string_lossy().into_owned();
            let link_str = link_path.to_string_lossy().into_owned();

            match by_id_map.get(&canonical_str) {
                None => {
                    by_id_map.insert(canonical_str, link_str);
                }
                Some(existing) => {
                    let new_is_idx0 = link_str.contains("-index0");
                    let old_is_idx0 = existing.contains("-index0");
                    if new_is_idx0 && !old_is_idx0 {
                        by_id_map.insert(canonical_str, link_str);
                    }
                }
            }
        }
    }

    let mut devices: Vec<V4l2Device> = Vec::new();
    let mut seen_paths: std::collections::HashSet<String> = std::collections::HashSet::new();

    for (canonical_path, by_id_path) in by_id_map {
        let fallback_name = Path::new(&by_id_path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&canonical_path)
            .to_string();
        let name = ctl_names
            .get(&canonical_path)
            .cloned()
            .unwrap_or(fallback_name);

        if is_non_camera_device(&canonical_path)
            || is_non_camera_device(&by_id_path)
            || is_non_camera_device(&name)
            || !is_video_capture_node(&canonical_path, Some(&by_id_path))
        {
            continue;
        }

        seen_paths.insert(canonical_path.clone());
        devices.push(V4l2Device {
            path: canonical_path,
            by_id: Some(by_id_path),
            name,
        });
    }

    if let Ok(entries) = std::fs::read_dir("/dev") {
        let mut video_nodes: Vec<String> = entries
            .filter_map(|e| e.ok())
            .filter_map(|entry| {
                let fname = entry.file_name();
                let s = fname.to_str()?;
                let suffix = s.strip_prefix("video")?;
                if !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()) {
                    Some(format!("/dev/{s}"))
                } else {
                    None
                }
            })
            .collect();
        video_nodes.sort();

        for path in video_nodes {
            if seen_paths.contains(&path) {
                continue;
            }
            let Some(name) = ctl_names.get(&path) else {
                continue;
            };
            if is_non_camera_device(&path)
                || is_non_camera_device(name)
                || !is_video_capture_node(&path, None)
            {
                continue;
            }
            seen_paths.insert(path.clone());
            devices.push(V4l2Device {
                path,
                by_id: None,
                name: name.clone(),
            });
        }
    }

    devices.sort_by_key(device_sort_key);
    devices
}

fn home_dir() -> Option<PathBuf> {
    if crate::sim::enabled() {
        return Some(crate::sim::phd2_home());
    }
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn phd2_ini_path() -> Option<PathBuf> {
    home_dir().map(|h| h.join(".PHDGuidingV2"))
}

fn indi_v4l2_config_path() -> Option<PathBuf> {
    home_dir().map(|h| h.join(".indi").join("V4L2 CCD_config.xml"))
}

/// Stable (by-id) guide camera selection. INDI only gets the short `/dev/videoN`
/// path, which can change when the camera re-enumerates.
fn guide_device_sidecar_path() -> Option<PathBuf> {
    home_dir().map(|h| h.join(".config").join("astropi").join("guide_video_device"))
}

#[derive(Clone, Debug)]
enum IniLine {
    KeyValue { key: String, value: String },
    Raw(String),
}

fn parse_ini(contents: &str) -> Vec<(String, Vec<IniLine>)> {
    let mut sections: Vec<(String, Vec<IniLine>)> = vec![(String::new(), Vec::new())];
    let mut current_idx: usize = 0;

    for raw_line in contents.lines() {
        let line = raw_line.trim_end_matches('\r');
        let trimmed = line.trim();

        if trimmed.starts_with('[') && trimmed.ends_with(']') && trimmed.len() >= 2 {
            let sec_name = trimmed[1..trimmed.len() - 1].to_string();
            if let Some(idx) = sections.iter().position(|(name, _)| name == &sec_name) {
                current_idx = idx;
            } else {
                sections.push((sec_name, Vec::new()));
                current_idx = sections.len() - 1;
            }
        } else if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            sections[current_idx].1.push(IniLine::Raw(line.to_string()));
        } else if let Some((k, v)) = line.split_once('=') {
            sections[current_idx].1.push(IniLine::KeyValue {
                key: k.trim().to_string(),
                value: v.to_string(),
            });
        } else {
            sections[current_idx].1.push(IniLine::Raw(line.to_string()));
        }
    }

    sections
}

fn upsert_ini_key(
    sections: &mut Vec<(String, Vec<IniLine>)>,
    section: &str,
    key: &str,
    value: String,
) {
    let sec_idx = match sections.iter().position(|(name, _)| name == section) {
        Some(idx) => idx,
        None => {
            sections.push((section.to_string(), Vec::new()));
            sections.len() - 1
        }
    };

    let lines = &mut sections[sec_idx].1;
    for item in lines.iter_mut() {
        if let IniLine::KeyValue {
            key: existing_key,
            value: existing_val,
        } = item
        {
            if existing_key == key {
                *existing_val = value;
                return;
            }
        }
    }

    // Insert before trailing blank lines so inter-section spacing stays tidy.
    let mut insert_pos = lines.len();
    while insert_pos > 0 {
        if let IniLine::Raw(ref s) = lines[insert_pos - 1] {
            if s.trim().is_empty() {
                insert_pos -= 1;
                continue;
            }
        }
        break;
    }

    lines.insert(
        insert_pos,
        IniLine::KeyValue {
            key: key.to_string(),
            value,
        },
    );
}

fn serialize_ini(sections: &[(String, Vec<IniLine>)]) -> String {
    let mut out = Vec::new();
    for (sec_idx, (sec_name, lines)) in sections.iter().enumerate() {
        if !sec_name.is_empty() {
            if sec_idx > 0 {
                let needs_blank = out
                    .last()
                    .map(|prev: &String| !prev.trim().is_empty())
                    .unwrap_or(false);
                if needs_blank {
                    out.push(String::new());
                }
            }
            out.push(format!("[{sec_name}]"));
        }

        for line in lines {
            match line {
                IniLine::KeyValue { key, value } => out.push(format!("{key}={value}")),
                IniLine::Raw(raw) => out.push(raw.clone()),
            }
        }
    }

    let mut result = out.join("\n");
    if !result.ends_with('\n') {
        result.push('\n');
    }
    result
}

fn get_ini_value<'a>(
    sections: &'a [(String, Vec<IniLine>)],
    section: &str,
    key: &str,
) -> Option<&'a str> {
    let (_, lines) = sections.iter().find(|(name, _)| name == section)?;
    lines.iter().rev().find_map(|line| match line {
        IniLine::KeyValue { key: k, value } if k == key => Some(value.as_str()),
        _ => None,
    })
}

fn xml_escape(input: &str) -> String {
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

fn xml_unescape(input: &str) -> String {
    input
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

fn extract_indi_port_from_xml(xml: &str) -> Option<String> {
    let marker = r#"name="PORT""#;
    let marker_single = "name='PORT'";
    let idx = xml.find(marker).or_else(|| xml.find(marker_single))?;
    let after_attr = &xml[idx..];
    let gt = after_attr.find('>')?;
    let rest = &after_attr[gt + 1..];
    let end = rest.find("</oneText>")?;
    let val = xml_unescape(rest[..end].trim());
    if val.is_empty() {
        None
    } else {
        Some(val)
    }
}

pub fn read_phd2_profile() -> Phd2ProfileConfig {
    let mut cfg = Phd2ProfileConfig::default();

    if let Some(ini_path) = phd2_ini_path() {
        if let Ok(contents) = std::fs::read_to_string(&ini_path) {
            let sections = parse_ini(&contents);

            if let Some(name) = get_ini_value(&sections, "profile/1", "name") {
                let trimmed = name.trim();
                if !trimmed.is_empty() {
                    cfg.profile_name = trimmed.to_string();
                }
            }
            if let Some(px) = get_ini_value(&sections, "profile/1/camera", "pixelsize") {
                if let Ok(val) = px.trim().parse::<f64>() {
                    if val > 0.0 {
                        cfg.pixel_size_um = val;
                    }
                }
            }
            if let Some(fl) = get_ini_value(&sections, "profile/1/frame", "focalLength") {
                if let Ok(val) = fl.trim().parse::<u32>() {
                    if val > 0 {
                        cfg.focal_length_mm = val;
                    }
                } else if let Ok(val_f) = fl.trim().parse::<f64>() {
                    if val_f > 0.0 {
                        cfg.focal_length_mm = val_f.round() as u32;
                    }
                }
            }
            if let Some(host) = get_ini_value(&sections, "profile/1/indi", "INDIhost") {
                let trimmed = host.trim();
                if !trimmed.is_empty() {
                    cfg.indi_host = trimmed.to_string();
                }
            }
            if let Some(port) = get_ini_value(&sections, "profile/1/indi", "INDIport") {
                if let Ok(val) = port.trim().parse::<u16>() {
                    if val > 0 {
                        cfg.indi_port = val;
                    }
                }
            }
            if let Some(cam) = get_ini_value(&sections, "profile/1/indi", "INDIcam") {
                let trimmed = cam.trim();
                if !trimmed.is_empty() {
                    cfg.indi_camera = trimmed.to_string();
                }
            }
            if let Some(mount) = get_ini_value(&sections, "profile/1/indi", "INDImount") {
                let trimmed = mount.trim();
                if !trimmed.is_empty() {
                    cfg.indi_mount = trimmed.to_string();
                }
            }
        }
    }

    let sidecar = guide_device_sidecar_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    if let Some(dev) = sidecar {
        cfg.video_device = dev;
    } else if let Some(xml_path) = indi_v4l2_config_path() {
        if let Ok(xml) = std::fs::read_to_string(&xml_path) {
            if let Some(port) = extract_indi_port_from_xml(&xml) {
                cfg.video_device = port;
            }
        }
    }

    cfg
}

/// PHD2 multi-star guiding flag (`[profile/1/guider/multistar] enabled`).
/// PHD2 enables it by default, so a missing key reads as on.
pub fn read_multistar() -> bool {
    phd2_ini_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|c| {
            get_ini_value(&parse_ini(&c), "profile/1/guider/multistar", "enabled")
                .map(|v| v.trim() == "1")
        })
        .unwrap_or(true)
}

/// Write the multi-star flag. PHD2 must not be running: it rewrites its
/// config on exit and has no JSON-RPC method for this setting.
pub fn write_multistar(enabled: bool) -> Result<(), String> {
    let ini_path = phd2_ini_path().ok_or_else(|| "HOME environment variable is not set".to_string())?;
    let existing = std::fs::read_to_string(&ini_path).unwrap_or_default();
    let mut sections = parse_ini(&existing);
    upsert_ini_key(
        &mut sections,
        "profile/1/guider/multistar",
        "enabled",
        if enabled { "1" } else { "0" }.to_string(),
    );
    atomic_write_file(&ini_path, &serialize_ini(&sections))
}

fn atomic_write_file(path: &Path, content: &str) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("Invalid target path: {}", path.display()))?;
    std::fs::create_dir_all(parent)
        .map_err(|e| format!("Failed to create directory {}: {e}", parent.display()))?;

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config");
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}", std::process::id()));

    std::fs::write(&tmp_path, content.as_bytes())
        .map_err(|e| format!("Failed to write {}: {e}", tmp_path.display()))?;
    std::fs::rename(&tmp_path, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp_path);
        format!("Failed to rename {} -> {}: {e}", tmp_path.display(), path.display())
    })
}

pub fn write_phd2_profile(cfg: &Phd2ProfileConfig) -> Result<(), String> {
    let ini_path = phd2_ini_path().ok_or_else(|| "HOME environment variable is not set".to_string())?;
    let existing = std::fs::read_to_string(&ini_path).unwrap_or_default();
    let mut sections = parse_ini(&existing);

    // Root keys (before first [section])
    upsert_ini_key(&mut sections, "", "currentProfile", "1".to_string());
    upsert_ini_key(&mut sections, "", "ServerMode", "1".to_string());

    // [profile/1]
    upsert_ini_key(&mut sections, "profile/1", "name", cfg.profile_name.clone());

    // [profile/1/camera]
    upsert_ini_key(
        &mut sections,
        "profile/1/camera",
        "LastMenuChoice",
        "INDI Camera".to_string(),
    );
    upsert_ini_key(
        &mut sections,
        "profile/1/camera",
        "pixelsize",
        cfg.pixel_size_um.to_string(),
    );

    // [profile/1/scope]
    upsert_ini_key(
        &mut sections,
        "profile/1/scope",
        "LastMenuChoice",
        "INDI Mount".to_string(),
    );

    // [profile/1/frame]
    upsert_ini_key(
        &mut sections,
        "profile/1/frame",
        "focalLength",
        cfg.focal_length_mm.to_string(),
    );

    // [profile/1/indi]
    upsert_ini_key(
        &mut sections,
        "profile/1/indi",
        "INDIhost",
        cfg.indi_host.clone(),
    );
    upsert_ini_key(
        &mut sections,
        "profile/1/indi",
        "INDIport",
        cfg.indi_port.to_string(),
    );
    upsert_ini_key(
        &mut sections,
        "profile/1/indi",
        "INDIcam",
        cfg.indi_camera.clone(),
    );
    upsert_ini_key(
        &mut sections,
        "profile/1/indi",
        "INDIcam_ccd",
        "0".to_string(),
    );
    let force_video = if cfg.indi_camera.to_ascii_lowercase().contains("v4l2") {
        "1"
    } else {
        "0"
    };
    upsert_ini_key(
        &mut sections,
        "profile/1/indi",
        "INDIcam_forcevideo",
        force_video.to_string(),
    );
    upsert_ini_key(
        &mut sections,
        "profile/1/indi",
        "INDIcam_forceexposure",
        "0".to_string(),
    );
    upsert_ini_key(
        &mut sections,
        "profile/1/indi",
        "INDImount",
        cfg.indi_mount.clone(),
    );

    let serialized = serialize_ini(&sections);
    atomic_write_file(&ini_path, &serialized)?;

    let trimmed_video = cfg.video_device.trim();
    if !trimmed_video.is_empty() {
        let xml_path = indi_v4l2_config_path()
            .ok_or_else(|| "HOME environment variable is not set".to_string())?;
        let sidecar = guide_device_sidecar_path()
            .ok_or_else(|| "HOME environment variable is not set".to_string())?;
        atomic_write_file(&sidecar, &format!("{trimmed_video}\n"))?;

        // INDI truncates DEVICE_PORT to 64 chars: store the short /dev/videoN path.
        let indi_port = resolve_video_device(trimmed_video).unwrap_or_else(|| trimmed_video.to_string());
        let escaped_dev = xml_escape(&indi_port);
        let xml_content = format!(
            "<INDIDriver>\n  <newTextVector device=\"V4L2 CCD\" name=\"DEVICE_PORT\">\n    <oneText name=\"PORT\">{escaped_dev}</oneText>\n  </newTextVector>\n  <newSwitchVector device=\"V4L2 CCD\" name=\"CCD_CAPTURE_FORMAT\">\n    <oneSwitch name=\"INDI_MONO\">On</oneSwitch>\n    <oneSwitch name=\"INDI_RGB\">Off</oneSwitch>\n  </newSwitchVector>\n  <newSwitchVector device=\"V4L2 CCD\" name=\"V4L2_FORMAT\">\n    <oneSwitch name=\"YUYV 4:2:2\">On</oneSwitch>\n    <oneSwitch name=\"Motion-JPEG\">Off</oneSwitch>\n  </newSwitchVector>\n  <newSwitchVector device=\"V4L2 CCD\" name=\"CCD_STREAM_ENCODER\">\n    <oneSwitch name=\"RAW\">On</oneSwitch>\n    <oneSwitch name=\"MJPEG\">Off</oneSwitch>\n  </newSwitchVector>\n  <newSwitchVector device=\"V4L2 CCD\" name=\"Stack\">\n    <oneSwitch name=\"None\">On</oneSwitch>\n    <oneSwitch name=\"Mean\">Off</oneSwitch>\n    <oneSwitch name=\"Additive\">Off</oneSwitch>\n  </newSwitchVector>\n</INDIDriver>\n"
        );
        atomic_write_file(&xml_path, &xml_content)?;
    }

    Ok(())
}


// ---------------------------------------------------------------------------
// Guide camera preparation over the INDI wire protocol (TCP :7624).
//
// * `indi_v4l2_ccd` truncates DEVICE_PORT to 64 chars, so the stable
//   `/dev/v4l/by-id/...` path is resolved to its short `/dev/videoN` target.
// * The driver does not persist V4L2_FORMAT / V4L2_SIZE_DISCRETE: on connect it
//   adopts whatever mode the UVC device currently has (Motion-JPEG 1920x1080
//   after the camera re-enumerates), so the capture mode is enforced each time
//   PHD2 connects its equipment. Only properties that differ are changed,
//   which makes this safe to call while PHD2 is already looping.
// ---------------------------------------------------------------------------

/// Resolve a (possibly symlinked) video device path to the real `/dev/videoN` node.
pub fn resolve_video_device(path: &str) -> Option<String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return None;
    }
    std::fs::canonicalize(trimmed)
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
}

type IndiProps = HashMap<String, Vec<(String, String)>>;

fn xml_attr(open_tag: &str, key: &str) -> Option<String> {
    for quote in ['"', '\''] {
        let pat = format!("{key}={quote}");
        let mut search_from = 0;
        while let Some(rel) = open_tag[search_from..].find(&pat) {
            let idx = search_from + rel;
            let preceded_by_ws = idx > 0
                && open_tag[..idx]
                    .chars()
                    .last()
                    .is_some_and(|c| c.is_whitespace());
            let val_start = idx + pat.len();
            if preceded_by_ws {
                let end = open_tag[val_start..].find(quote)?;
                return Some(xml_unescape(&open_tag[val_start..val_start + end]));
            }
            search_from = val_start;
        }
    }
    None
}

/// Parse `<child name="X" ...>value</child>` entries of a vector element.
fn parse_vector_children(element: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let Some(open_end) = element.find('>') else {
        return out;
    };
    let mut rest = &element[open_end + 1..];
    while let Some(lt) = rest.find('<') {
        rest = &rest[lt..];
        if rest.starts_with("</") {
            break;
        }
        let Some(gt) = rest.find('>') else { break };
        let open_tag = &rest[..=gt];
        let tag: String = rest[1..]
            .chars()
            .take_while(|c| !c.is_whitespace() && *c != '>' && *c != '/')
            .collect();
        let name = xml_attr(open_tag, "name");
        if open_tag.ends_with("/>") {
            if let Some(n) = name {
                out.push((n, String::new()));
            }
            rest = &rest[gt + 1..];
            continue;
        }
        let close = format!("</{tag}>");
        let body_start = gt + 1;
        let Some(close_rel) = rest[body_start..].find(&close) else {
            break;
        };
        if let Some(n) = name {
            let value = xml_unescape(rest[body_start..body_start + close_rel].trim());
            out.push((n, value));
        }
        rest = &rest[body_start + close_rel + close.len()..];
    }
    out
}

struct IndiSession {
    stream: TcpStream,
    buf: String,
    device: String,
    props: IndiProps,
}

impl IndiSession {
    async fn open(host: &str, port: u16, device: &str) -> Result<Self, String> {
        let addr = format!("{host}:{port}");
        let stream = match tokio::time::timeout(Duration::from_secs(3), TcpStream::connect(&addr))
            .await
        {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => return Err(format!("INDI server {addr} unreachable: {e}")),
            Err(_) => return Err(format!("INDI server {addr} connection timed out")),
        };
        let mut session = Self {
            stream,
            buf: String::new(),
            device: device.to_string(),
            props: HashMap::new(),
        };
        let esc = xml_escape(device);
        session
            .send(&format!("<getProperties version=\"1.7\" device=\"{esc}\"/>\n"))
            .await?;
        Ok(session)
    }

    async fn send(&mut self, xml: &str) -> Result<(), String> {
        self.stream
            .write_all(xml.as_bytes())
            .await
            .map_err(|e| format!("INDI write failed: {e}"))?;
        self.stream
            .flush()
            .await
            .map_err(|e| format!("INDI write failed: {e}"))
    }

    /// Read from the socket for at most `max_wait`, parsing complete elements.
    /// Returns whether any data arrived.
    async fn pump(&mut self, max_wait: Duration) -> Result<bool, String> {
        use tokio::io::AsyncReadExt;
        let mut chunk = [0u8; 16384];
        match tokio::time::timeout(max_wait, self.stream.read(&mut chunk)).await {
            Err(_) => Ok(false),
            Ok(Ok(0)) => Err("INDI server closed the connection".to_string()),
            Ok(Ok(n)) => {
                self.buf.push_str(&String::from_utf8_lossy(&chunk[..n]));
                self.parse_buffer();
                Ok(true)
            }
            Ok(Err(e)) => Err(format!("INDI read failed: {e}")),
        }
    }

    fn parse_buffer(&mut self) {
        loop {
            let Some(start) = self.buf.find('<') else {
                self.buf.clear();
                return;
            };
            if start > 0 {
                self.buf.drain(..start);
            }
            let Some(open_gt) = self.buf.find('>') else {
                return;
            };
            let tag: String = self.buf[1..]
                .chars()
                .take_while(|c| !c.is_whitespace() && *c != '>' && *c != '/')
                .collect();
            if tag.is_empty() || self.buf[..open_gt].ends_with('/') {
                let element = self.buf[..=open_gt].to_string();
                self.buf.drain(..=open_gt);
                self.handle_element(&tag, &element);
                continue;
            }
            let close = format!("</{tag}>");
            let Some(close_idx) = self.buf.find(&close) else {
                // Incomplete element; guard against unbounded growth (e.g. BLOBs).
                if self.buf.len() > 4 * 1024 * 1024 {
                    self.buf.clear();
                }
                return;
            };
            let end = close_idx + close.len();
            let element = self.buf[..end].to_string();
            self.buf.drain(..end);
            self.handle_element(&tag, &element);
        }
    }

    fn handle_element(&mut self, tag: &str, element: &str) {
        let open_tag = element.split('>').next().unwrap_or_default();
        if xml_attr(open_tag, "device").as_deref() != Some(self.device.as_str()) {
            return;
        }
        let name = xml_attr(open_tag, "name");
        if tag == "delProperty" {
            match name {
                Some(n) => {
                    self.props.remove(&n);
                }
                None => self.props.clear(),
            }
            return;
        }
        let Some(name) = name else { return };
        if tag.starts_with("def") && tag.ends_with("Vector") {
            self.props.insert(name, parse_vector_children(element));
        } else if tag.starts_with("set") && tag.ends_with("Vector") {
            let updates = parse_vector_children(element);
            let entry = self.props.entry(name).or_default();
            for (elem, val) in updates {
                match entry.iter_mut().find(|(e, _)| *e == elem) {
                    Some(slot) => slot.1 = val,
                    None => entry.push((elem, val)),
                }
            }
        }
    }

    fn value(&self, prop: &str, elem: &str) -> Option<&str> {
        self.props
            .get(prop)?
            .iter()
            .find(|(e, _)| e == elem)
            .map(|(_, v)| v.as_str())
    }

    fn is_on(&self, prop: &str, elem: &str) -> bool {
        self.value(prop, elem) == Some("On")
    }

    async fn wait_until(
        &mut self,
        timeout: Duration,
        pred: impl Fn(&Self) -> bool,
    ) -> Result<bool, String> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if pred(self) {
                return Ok(true);
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Ok(false);
            }
            self.pump((deadline - now).min(Duration::from_millis(250)))
                .await?;
        }
    }

    /// Drain messages until the server has been quiet for `idle` (at most `max`),
    /// so a whole property burst (getProperties reply, connect) is received.
    async fn drain_until_idle(&mut self, idle: Duration, max: Duration) -> Result<(), String> {
        let deadline = tokio::time::Instant::now() + max;
        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Ok(());
            }
            if !self.pump(idle.min(deadline - now)).await? {
                return Ok(());
            }
        }
    }

    /// Drain incoming messages for a fixed period (lets the driver redefine properties).
    async fn settle(&mut self, period: Duration) -> Result<(), String> {
        let deadline = tokio::time::Instant::now() + period;
        while tokio::time::Instant::now() < deadline {
            let left = deadline - tokio::time::Instant::now();
            self.pump(left.min(Duration::from_millis(250))).await?;
        }
        Ok(())
    }

    async fn set_switch_on(&mut self, prop: &str, elem: &str) -> Result<bool, String> {
        let xml = format!(
            "<newSwitchVector device=\"{}\" name=\"{}\"><oneSwitch name=\"{}\">On</oneSwitch></newSwitchVector>\n",
            xml_escape(&self.device),
            xml_escape(prop),
            xml_escape(elem)
        );
        self.send(&xml).await?;
        let (p, e) = (prop.to_string(), elem.to_string());
        self.wait_until(Duration::from_secs(5), move |s| s.is_on(&p, &e))
            .await
    }

    fn switch_elements(&self, prop: &str) -> Vec<String> {
        self.props
            .get(prop)
            .map(|v| v.iter().map(|(e, _)| e.clone()).collect())
            .unwrap_or_default()
    }

    fn on_element(&self, prop: &str) -> Option<String> {
        self.props
            .get(prop)?
            .iter()
            .find(|(_, v)| v == "On")
            .map(|(e, _)| e.clone())
    }
}

fn parse_size(label: &str) -> Option<u64> {
    let (w, h) = label.trim().split_once(['x', 'X'])?;
    Some(w.trim().parse::<u64>().ok()? * h.trim().parse::<u64>().ok()?)
}

fn prep_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// Make the INDI V4L2 guide camera usable by PHD2:
/// short `/dev/videoN` DEVICE_PORT, connected, YUYV (lossless) at its largest
/// size, mono capture and RAW stream encoding. Returns a short summary.
///
/// `Ok(None)` means there is nothing to prepare (non-V4L2 camera or none selected).
pub async fn prepare_guide_camera() -> Result<Option<String>, String> {
    // Sim mode guides with PHD2's Simulator camera; there is no V4L2 device to set up.
    if crate::sim::enabled() {
        return Ok(None);
    }
    let _guard = prep_lock().lock().await;

    let cfg = tokio::task::spawn_blocking(read_phd2_profile)
        .await
        .map_err(|e| format!("Failed to read PHD2 profile: {e}"))?;
    if !cfg.indi_camera.to_ascii_lowercase().contains("v4l2") {
        return Ok(None);
    }
    let selected = cfg.video_device.trim().to_string();
    if selected.is_empty() {
        return Ok(None);
    }
    let resolved = resolve_video_device(&selected)
        .ok_or_else(|| format!("Guide camera {selected} is not plugged in"))?;

    let device = cfg.indi_camera.clone();
    let mut s = IndiSession::open(&cfg.indi_host, cfg.indi_port, &device).await?;

    let ready = s
        .wait_until(Duration::from_secs(10), |s| {
            s.props.contains_key("CONNECTION") && s.props.contains_key("DEVICE_PORT")
        })
        .await?;
    if !ready {
        return Err(format!("INDI device '{device}' is not loaded in indiserver"));
    }
    s.drain_until_idle(Duration::from_millis(500), Duration::from_secs(5))
        .await?;

    let mut changed = false;
    let mut connected = s.is_on("CONNECTION", "CONNECT");

    if s.value("DEVICE_PORT", "PORT") != Some(resolved.as_str()) {
        if connected {
            s.set_switch_on("CONNECTION", "DISCONNECT").await?;
            connected = false;
        }
        let xml = format!(
            "<newTextVector device=\"{}\" name=\"DEVICE_PORT\"><oneText name=\"PORT\">{}</oneText></newTextVector>\n",
            xml_escape(&device),
            xml_escape(&resolved)
        );
        s.send(&xml).await?;
        let want = resolved.clone();
        if !s
            .wait_until(Duration::from_secs(5), move |s| {
                s.value("DEVICE_PORT", "PORT") == Some(want.as_str())
            })
            .await?
        {
            return Err(format!("INDI did not accept DEVICE_PORT {resolved}"));
        }
        changed = true;
    }

    if !connected {
        let xml = format!(
            "<newSwitchVector device=\"{}\" name=\"CONNECTION\"><oneSwitch name=\"CONNECT\">On</oneSwitch></newSwitchVector>\n",
            xml_escape(&device)
        );
        s.send(&xml).await?;
        changed = true;
    }
    let ok = s
        .wait_until(Duration::from_secs(15), |s| {
            s.is_on("CONNECTION", "CONNECT") && s.props.contains_key("V4L2_FORMAT")
        })
        .await?;
    if !ok {
        return Err(format!("V4L2 camera on {resolved} failed to connect in INDI"));
    }
    // Let the driver finish defining its properties (V4L2_SIZE_DISCRETE etc.).
    s.drain_until_idle(Duration::from_millis(500), Duration::from_secs(5))
        .await?;

    // Pixel format: prefer lossless YUYV over Motion-JPEG.
    if let Some(yuyv) = s
        .switch_elements("V4L2_FORMAT")
        .into_iter()
        .find(|e| e.to_ascii_uppercase().contains("YUYV"))
    {
        if !s.is_on("V4L2_FORMAT", &yuyv) {
            if !s.set_switch_on("V4L2_FORMAT", &yuyv).await? {
                return Err(format!("Failed to select V4L2 format {yuyv}"));
            }
            // The driver redefines V4L2_SIZE_DISCRETE for the new format.
            s.settle(Duration::from_millis(1500)).await?;
            changed = true;
        }
    }

    // Frame size: largest available for the current format.
    if let Some(best) = s
        .switch_elements("V4L2_SIZE_DISCRETE")
        .into_iter()
        .filter_map(|e| parse_size(&e).map(|area| (area, e)))
        .max_by_key(|(area, _)| *area)
        .map(|(_, e)| e)
    {
        if !s.is_on("V4L2_SIZE_DISCRETE", &best) {
            if !s.set_switch_on("V4L2_SIZE_DISCRETE", &best).await? {
                return Err(format!("Failed to select V4L2 size {best}"));
            }
            changed = true;
        }
    }

    for (prop, elem) in [("CCD_CAPTURE_FORMAT", "INDI_MONO"), ("CCD_STREAM_ENCODER", "RAW")] {
        if s.switch_elements(prop).iter().any(|e| e == elem) && !s.is_on(prop, elem) {
            if !s.set_switch_on(prop, elem).await? {
                return Err(format!("Failed to set {prop}.{elem}"));
            }
            changed = true;
        }
    }

    if changed {
        let xml = format!(
            "<newSwitchVector device=\"{}\" name=\"CONFIG_PROCESS\"><oneSwitch name=\"CONFIG_SAVE\">On</oneSwitch></newSwitchVector>\n",
            xml_escape(&device)
        );
        s.send(&xml).await?;
        s.settle(Duration::from_millis(300)).await?;
    }
    let _ = s.stream.shutdown().await;

    let fmt = s.on_element("V4L2_FORMAT").unwrap_or_else(|| "?".into());
    let size = s.on_element("V4L2_SIZE_DISCRETE").unwrap_or_else(|| "?".into());
    let mono = if s.is_on("CCD_CAPTURE_FORMAT", "INDI_MONO") { " mono" } else { "" };
    Ok(Some(format!(
        "Guide camera ready on {resolved} ({fmt} {size}{mono})"
    )))
}

/// A star PHD2 is guiding on, as recorded in its debug log.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct GuideStar {
    /// Guide camera pixels. Secondary stars are shifted with the primary since selection.
    pub x: f64,
    pub y: f64,
    pub snr: f64,
    pub primary: bool,
    /// `used`, `lost` (not found in its search box) or `rejected` (moved too far this frame).
    pub state: String,
}

/// Newest `PHD2_DebugLog_*.txt` under PHD2's log folders.
fn newest_phd2_debug_log() -> Option<PathBuf> {
    let home = home_dir()?;
    [home.join("PHD2"), home.join("Documents").join("PHD2")]
        .iter()
        .filter_map(|d| std::fs::read_dir(d).ok())
        .flatten()
        .filter_map(|e| e.ok())
        .filter(|e| {
            let n = e.file_name();
            let n = n.to_string_lossy();
            n.starts_with("PHD2_DebugLog_") && n.ends_with(".txt")
        })
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .max_by_key(|(t, _)| *t)
        .map(|(_, p)| p)
}

/// Stars PHD2 currently guides on (primary first), from the tail of its debug log.
/// Empty when the log has no star selection.
pub fn read_guide_stars() -> Vec<GuideStar> {
    use std::io::{Read, Seek, SeekFrom};
    const TAIL: u64 = 256 * 1024;
    let Some(path) = newest_phd2_debug_log() else { return Vec::new() };
    let Ok(mut f) = std::fs::File::open(&path) else { return Vec::new() };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let _ = f.seek(SeekFrom::Start(len.saturating_sub(TAIL)));
    let mut buf = Vec::new();
    if f.read_to_end(&mut buf).is_err() {
        return Vec::new();
    }
    parse_guide_stars(&String::from_utf8_lossy(&buf))
}

/// Parse PHD2 debug-log text (see `guider_multistar.cpp`): the last
/// `MultiStar: List (n): {x, y}(snr), ...` line gives the stars at selection,
/// the last per-frame `MultiStar: [#i dx,dy,w,FLAG] ...` line their state, and
/// `secondary guide stars cleared` drops the secondaries. The primary's current
/// position comes from the caller (lock position + offset), so secondaries are
/// returned at their selection position.
pub(crate) fn parse_guide_stars(log: &str) -> Vec<GuideStar> {
    let mut stars: Vec<GuideStar> = Vec::new();
    let mut flags: HashMap<usize, String> = HashMap::new();
    for line in log.lines() {
        if let Some(i) = line.find("MultiStar: List (") {
            stars.clear();
            flags.clear();
            let rest = &line[i..];
            let Some(colon) = rest.find("):") else { continue };
            for item in rest[colon + 2..].split("),") {
                let item = item.trim();
                let (Some(o), Some(c), Some(p)) = (item.find('{'), item.find('}'), item.find('(')) else { continue };
                let mut xy = item[o + 1..c].split(',').map(|v| v.trim().parse::<f64>());
                let (Some(Ok(x)), Some(Ok(y))) = (xy.next(), xy.next()) else { continue };
                let snr = item[p + 1..].trim_end_matches(')').trim().parse::<f64>().unwrap_or(0.0);
                stars.push(GuideStar { x, y, snr, primary: stars.is_empty(), state: "used".into() });
            }
        } else if line.contains("secondary guide stars cleared") {
            stars.truncate(1);
            flags.clear();
        } else if line.contains("MultiStar: [#") {
            flags.clear();
            for part in line.split('[').skip(1) {
                let Some(body) = part.strip_prefix('#') else { continue };
                let body = body.split(']').next().unwrap_or("");
                let mut it = body.splitn(2, ' ');
                let (Some(idx), Some(vals)) = (it.next(), it.next()) else { continue };
                let (Ok(idx), Some(flag)) = (idx.parse::<usize>(), vals.rsplit(',').next()) else { continue };
                flags.insert(idx, flag.trim().to_string());
            }
        }
    }
    // "DZ" stars were erased from PHD2's list, which shifts the later indices.
    let mut out = Vec::with_capacity(stars.len());
    let mut idx = 0usize;
    for (n, mut s) in stars.into_iter().enumerate() {
        if n == 0 {
            out.push(s);
            continue;
        }
        idx += 1;
        match flags.get(&idx).map(String::as_str) {
            Some("DZ") => continue,
            Some("L") => s.state = "lost".into(),
            Some(f) if f.starts_with('M') || f == "R" => s.state = "rejected".into(),
            _ => {}
        }
        out.push(s);
    }
    out
}

#[cfg(test)]
mod guide_star_tests {
    use super::parse_guide_stars;

    #[test]
    fn parses_list_flags_and_clear() {
        let log = "17:27:01.387 00.000 1 MultiStar: List (3): {640.81, 374.50}(74.2), {100.00, 200.50}(30.0), {300.25, 50.00}(12.5), \n\
                   17:27:05.000 00.000 1 MultiStar: [#1 0.10,0.20,0.40,U] [#2 0.00,0.00,0.00,L] \n";
        let s = parse_guide_stars(log);
        assert_eq!(s.len(), 3);
        assert!(s[0].primary && (s[0].x - 640.81).abs() < 1e-9 && (s[0].snr - 74.2).abs() < 1e-9);
        assert_eq!(s[1].state, "used");
        assert_eq!((s[2].x, s[2].y, s[2].state.as_str()), (300.25, 50.0, "lost"));

        let cleared = format!("{log}17:28:00 MultiStar: secondary guide stars cleared\n");
        assert_eq!(parse_guide_stars(&cleared).len(), 1);
        assert!(parse_guide_stars("nothing here").is_empty());
    }
}
