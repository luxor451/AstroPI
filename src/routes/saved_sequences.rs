//! Saved sequences: a plan (targets, mosaic panels, calibration frames) kept on the box
//! so it can be continued another night.
//!
//! Every frame shot for a plan step is remembered by file, keyed by the step's id. The
//! progress is the number of those files still on disk, so a frame deleted from the
//! gallery is shot again.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use actix_web::{delete, get, post, web, HttpResponse, Responder};
use serde::{Deserialize, Serialize};

use crate::sim;
use crate::state::SequenceItemBackend;

#[derive(Serialize, Deserialize, Clone)]
pub struct SavedSequence {
    pub id: String,
    pub name: String,
    /// Saved by starting it, not by the user: dropped once finished.
    #[serde(default)]
    pub auto: bool,
    pub items: Vec<SequenceItemBackend>,
    /// Frames shot per item id: paths below the captures folder, without extension
    /// (a RAW is replaced by its FITS).
    #[serde(default)]
    pub frames: HashMap<String, Vec<String>>,
    /// Unix milliseconds.
    pub updated_at: u64,
}

/// What the app sees: frame counts instead of file lists.
#[derive(Serialize)]
struct SequenceView {
    id: String,
    name: String,
    auto: bool,
    items: Vec<SequenceItemBackend>,
    updated_at: u64,
    captured: HashMap<String, u32>,
}

#[derive(Deserialize)]
pub struct SavePayload {
    /// Empty or unknown: create.
    #[serde(default)]
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub auto: bool,
    pub items: Vec<SequenceItemBackend>,
}

/// Serialises read-modify-write of the file.
static FILE_LOCK: Mutex<()> = Mutex::new(());

fn file_path() -> PathBuf {
    if sim::enabled() {
        return sim::storage("saved_sequences.json");
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join(".astropi_sequences.json")
}

fn captures_root() -> PathBuf {
    sim::storage("astro_captures")
}

/// A missing file is an empty list; an unreadable one is an error, so that it is
/// never replaced by an empty list.
fn load(path: &Path) -> Result<Vec<SavedSequence>, String> {
    match std::fs::read_to_string(path) {
        Ok(raw) => serde_json::from_str(&raw).map_err(|e| format!("{} is damaged: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(format!("Cannot read {}: {e}", path.display())),
    }
}

fn store(path: &Path, list: &[SavedSequence]) -> Result<(), String> {
    let json = serde_json::to_string_pretty(list).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, json)
        .and_then(|_| std::fs::rename(&tmp, path))
        .map_err(|e| format!("Cannot write {}: {e}", path.display()))
}

/// Looks frames up on disk, listing each folder once.
struct Disk {
    root: PathBuf,
    folders: HashMap<PathBuf, HashSet<String>>,
}

impl Disk {
    fn new(root: PathBuf) -> Self {
        Self { root, folders: HashMap::new() }
    }

    fn has(&mut self, frame: &str) -> bool {
        let path = self.root.join(frame);
        let (Some(dir), Some(stem)) = (path.parent(), path.file_name().and_then(|n| n.to_str())) else { return false };
        self.folders
            .entry(dir.to_path_buf())
            .or_insert_with_key(|d| {
                std::fs::read_dir(d)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .filter_map(|e| Some(e.path().file_stem()?.to_str()?.to_string()))
                    .collect()
            })
            .contains(stem)
    }

    fn captured(&mut self, s: &SavedSequence) -> HashMap<String, u32> {
        s.frames
            .iter()
            .map(|(id, frames)| (id.clone(), frames.iter().filter(|f| self.has(f)).count() as u32))
            .collect()
    }

    fn finished(&mut self, s: &SavedSequence) -> bool {
        let captured = self.captured(s);
        s.items
            .iter()
            .filter(|i| i.target_name != "Park")
            .all(|i| captured.get(&i.id).copied().unwrap_or(0) >= i.count.parse().unwrap_or(0))
    }

    fn view(&mut self, s: SavedSequence) -> SequenceView {
        let captured = self.captured(&s);
        SequenceView { id: s.id, name: s.name, auto: s.auto, items: s.items, updated_at: s.updated_at, captured }
    }
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// Create or update, keeping the frames already shot for the steps that remain.
fn upsert(list: &mut Vec<SavedSequence>, new: SavePayload, disk: &mut Disk) -> SavedSequence {
    let updated_at = now_ms();
    let ids: HashSet<&String> = new.items.iter().map(|i| &i.id).collect();
    if let Some(old) = list.iter_mut().find(|s| !new.id.is_empty() && s.id == new.id) {
        old.frames.retain(|id, _| ids.contains(id));
        old.name = new.name;
        old.auto &= new.auto;
        old.items = new.items;
        old.updated_at = updated_at;
        return old.clone();
    }
    list.retain(|s| !(s.auto && disk.finished(s)));
    let mut id = updated_at;
    while list.iter().any(|s| s.id == id.to_string()) {
        id += 1;
    }
    let saved = SavedSequence { id: id.to_string(), name: new.name, auto: new.auto, items: new.items, frames: HashMap::new(), updated_at };
    list.push(saved.clone());
    saved
}

/// Note a frame shot for plan step `item_id`. Returns whether a saved sequence has it.
fn add_frame(list: &mut [SavedSequence], item_id: &str, frame: String) -> bool {
    let Some(s) = list.iter_mut().find(|s| s.items.iter().any(|i| i.id == item_id)) else { return false };
    s.frames.entry(item_id.to_string()).or_default().push(frame);
    s.updated_at = now_ms();
    true
}

/// Called by the sequence runner once a frame has its final name. Blocking.
pub fn record_frame(item_id: &str, file: &Path) {
    let Ok(rel) = file.strip_prefix(captures_root()) else { return };
    let frame = rel.with_extension("").to_string_lossy().into_owned();
    let _guard = FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = file_path();
    let res = load(&path).and_then(|mut list| if add_frame(&mut list, item_id, frame) { store(&path, &list) } else { Ok(()) });
    if let Err(e) = res {
        eprintln!("Saved sequences: {e}");
    }
}

/// Run file work off the async workers, under the file lock.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T, String> + Send + 'static) -> Result<T, HttpResponse> {
    tokio::task::spawn_blocking(move || {
        let _guard = FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        f()
    })
    .await
    .map_err(|e| e.to_string())
    .and_then(|r| r)
    .map_err(|e| {
        eprintln!("Saved sequences: {e}");
        HttpResponse::InternalServerError().body(e)
    })
}

#[get("/sequences")]
pub async fn list_sequences() -> impl Responder {
    let res = blocking(|| {
        let mut list = load(&file_path())?;
        list.sort_by_key(|s| std::cmp::Reverse(s.updated_at));
        let mut disk = Disk::new(captures_root());
        Ok(list.into_iter().map(|s| disk.view(s)).collect::<Vec<_>>())
    })
    .await;
    res.map_or_else(|e| e, |v| HttpResponse::Ok().json(v))
}

#[post("/sequences")]
pub async fn save_sequence(payload: web::Json<SavePayload>) -> impl Responder {
    let mut new = payload.into_inner();
    new.name = new.name.trim().to_string();
    if new.name.is_empty() || new.items.is_empty() {
        return HttpResponse::BadRequest().body("A saved sequence needs a name and at least one step.");
    }
    let res = blocking(move || {
        let path = file_path();
        let mut list = load(&path)?;
        let mut disk = Disk::new(captures_root());
        let saved = upsert(&mut list, new, &mut disk);
        store(&path, &list)?;
        Ok(disk.view(saved))
    })
    .await;
    res.map_or_else(|e| e, |v| HttpResponse::Ok().json(v))
}

/// Forget a saved sequence. Its frames stay in the gallery.
#[delete("/sequences/{id}")]
pub async fn delete_sequence(id: web::Path<String>) -> impl Responder {
    let res = blocking(move || {
        let path = file_path();
        let mut list = load(&path)?;
        list.retain(|s| s.id != *id);
        store(&path, &list)
    })
    .await;
    res.map_or_else(|e| e, |_| HttpResponse::Ok().body("Saved sequence deleted"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: &str, target: &str, count: u32) -> SequenceItemBackend {
        serde_json::from_value(serde_json::json!({
            "id": id, "type": "Light", "exposure": "120", "count": count.to_string(),
            "targetName": target, "targetRaDeg": 10.0, "targetDecDeg": 41.0, "skipGoto": false,
        }))
        .unwrap()
    }

    fn save(id: &str, auto: bool, items: Vec<SequenceItemBackend>) -> SavePayload {
        SavePayload { id: id.into(), name: "Night".into(), auto, items }
    }

    #[test]
    fn progress_follows_files_on_disk() {
        let root = std::env::temp_dir().join(format!("astropi_saved_seq_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let lights = root.join("M31/lights");
        std::fs::create_dir_all(&lights).unwrap();
        // An older frame of the same target must not count.
        for f in ["old_0001.fits", "a_v1.2_0001.fits", "a_v1.2_0002.cr3"] {
            std::fs::write(lights.join(f), b"").unwrap();
        }
        let disk = || Disk::new(root.clone());

        let mut list = Vec::new();
        let s = upsert(&mut list, save("", true, vec![item("1", "M31", 2), item("p", "Park", 1), item("2", "M42", 1)]), &mut disk());
        assert!(add_frame(&mut list, "1", "M31/lights/a_v1.2_0001".into()));
        assert!(add_frame(&mut list, "1", "M31/lights/a_v1.2_0002".into()));
        assert!(!add_frame(&mut list, "unknown", "M31/lights/x".into()));
        assert_eq!(disk().captured(&list[0])["1"], 2);
        assert!(!disk().finished(&list[0]));

        // Saving again by hand keeps the frames of the steps that stay, and the plan itself.
        let s = upsert(&mut list, save(&s.id, false, vec![item("1", "M31", 2), item("p", "Park", 1)]), &mut disk());
        assert_eq!((list.len(), s.auto, disk().captured(&s)["1"]), (1, false, 2));
        assert!(disk().finished(&s));

        // A deleted frame has to be shot again.
        std::fs::remove_file(lights.join("a_v1.2_0002.cr3")).unwrap();
        assert_eq!(disk().captured(&s)["1"], 1);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn only_finished_automatic_saves_are_dropped() {
        let mut disk = Disk::new(PathBuf::from("/nonexistent"));
        let mut list = Vec::new();
        upsert(&mut list, save("", true, vec![item("a", "M31", 0)]), &mut disk); // finished
        upsert(&mut list, save("", false, vec![item("b", "M31", 0)]), &mut disk); // finished, kept by hand
        upsert(&mut list, save("", true, vec![item("c", "M31", 5)]), &mut disk); // unfinished
        upsert(&mut list, save("", true, vec![item("d", "M31", 5)]), &mut disk);
        let ids: Vec<_> = list.iter().map(|s| s.items[0].id.as_str()).collect();
        assert_eq!(ids, ["b", "c", "d"]);
    }

    #[test]
    fn damaged_file_is_an_error_not_an_empty_list() {
        let path = std::env::temp_dir().join(format!("astropi_sequences_bad_{}.json", std::process::id()));
        assert!(load(&path).unwrap().is_empty());
        std::fs::write(&path, "{oops").unwrap();
        assert!(load(&path).is_err());
        std::fs::remove_file(&path).unwrap();
    }
}
