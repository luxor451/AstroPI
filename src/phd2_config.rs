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

fn is_video_capture_node(path: &str, by_id: Option<&str>) -> bool {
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

    if let Some(xml_path) = indi_v4l2_config_path() {
        if let Ok(xml) = std::fs::read_to_string(&xml_path) {
            if let Some(port) = extract_indi_port_from_xml(&xml) {
                cfg.video_device = port;
            }
        }
    }

    cfg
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
        let escaped_dev = xml_escape(trimmed_video);
        let xml_content = format!(
            "<INDIDriver>\n  <newTextVector device=\"V4L2 CCD\" name=\"DEVICE_PORT\">\n    <oneText name=\"PORT\">{escaped_dev}</oneText>\n  </newTextVector>\n  <newSwitchVector device=\"V4L2 CCD\" name=\"CCD_CAPTURE_FORMAT\">\n    <oneSwitch name=\"INDI_MONO\">On</oneSwitch>\n    <oneSwitch name=\"INDI_RGB\">Off</oneSwitch>\n  </newSwitchVector>\n  <newSwitchVector device=\"V4L2 CCD\" name=\"V4L2_FORMAT\">\n    <oneSwitch name=\"YUYV 4:2:2\">On</oneSwitch>\n    <oneSwitch name=\"Motion-JPEG\">Off</oneSwitch>\n  </newSwitchVector>\n  <newSwitchVector device=\"V4L2 CCD\" name=\"CCD_STREAM_ENCODER\">\n    <oneSwitch name=\"RAW\">On</oneSwitch>\n    <oneSwitch name=\"MJPEG\">Off</oneSwitch>\n  </newSwitchVector>\n  <newSwitchVector device=\"V4L2 CCD\" name=\"Stack\">\n    <oneSwitch name=\"None\">On</oneSwitch>\n    <oneSwitch name=\"Mean\">Off</oneSwitch>\n    <oneSwitch name=\"Additive\">Off</oneSwitch>\n  </newSwitchVector>\n</INDIDriver>\n"
        );
        atomic_write_file(&xml_path, &xml_content)?;
    }

    Ok(())
}

pub async fn apply_indi_v4l2_device(
    host: &str,
    port: u16,
    device_name: &str,
    video_device: &str,
) {
    let trimmed_video = video_device.trim();
    if trimmed_video.is_empty() {
        return;
    }

    let addr = format!("{host}:{port}");
    let Ok(Ok(mut stream)) =
        tokio::time::timeout(Duration::from_secs(2), TcpStream::connect(&addr)).await
    else {
        return;
    };

    let esc_device = xml_escape(device_name);
    let esc_video = xml_escape(trimmed_video);

    let disconnect_xml = format!(
        "<newSwitchVector device=\"{esc_device}\" name=\"CONNECTION\"><oneSwitch name=\"DISCONNECT\">On</oneSwitch></newSwitchVector>\n"
    );
    let _ = stream.write_all(disconnect_xml.as_bytes()).await;
    let _ = stream.flush().await;
    tokio::time::sleep(Duration::from_millis(300)).await;

    let port_xml = format!(
        "<newTextVector device=\"{esc_device}\" name=\"DEVICE_PORT\"><oneText name=\"PORT\">{esc_video}</oneText></newTextVector>\n"
    );
    let _ = stream.write_all(port_xml.as_bytes()).await;
    let _ = stream.flush().await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    let connect_xml = format!(
        "<newSwitchVector device=\"{esc_device}\" name=\"CONNECTION\"><oneSwitch name=\"CONNECT\">On</oneSwitch></newSwitchVector>\n"
    );
    let _ = stream.write_all(connect_xml.as_bytes()).await;
    let _ = stream.flush().await;
    tokio::time::sleep(Duration::from_millis(500)).await;

    let format_and_save_xml = format!(
        "<newSwitchVector device=\"{esc_device}\" name=\"CCD_CAPTURE_FORMAT\"><oneSwitch name=\"INDI_MONO\">On</oneSwitch><oneSwitch name=\"INDI_RGB\">Off</oneSwitch></newSwitchVector>\n\
         <newSwitchVector device=\"{esc_device}\" name=\"V4L2_FORMAT\"><oneSwitch name=\"YUYV 4:2:2\">On</oneSwitch><oneSwitch name=\"Motion-JPEG\">Off</oneSwitch></newSwitchVector>\n\
         <newSwitchVector device=\"{esc_device}\" name=\"CCD_STREAM_ENCODER\"><oneSwitch name=\"RAW\">On</oneSwitch><oneSwitch name=\"MJPEG\">Off</oneSwitch></newSwitchVector>\n\
         <newSwitchVector device=\"{esc_device}\" name=\"Stack\"><oneSwitch name=\"None\">On</oneSwitch><oneSwitch name=\"Mean\">Off</oneSwitch><oneSwitch name=\"Additive\">Off</oneSwitch></newSwitchVector>\n\
         <newSwitchVector device=\"{esc_device}\" name=\"CONFIG_PROCESS\"><oneSwitch name=\"CONFIG_SAVE\">On</oneSwitch></newSwitchVector>\n"
    );

    let _ = stream.write_all(format_and_save_xml.as_bytes()).await;
    let _ = stream.flush().await;
    let _ = stream.shutdown().await;
}
