use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct NamespaceData {
    pub items: HashMap<String, String>,
    pub revision: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppSettings {
    pub background_color: String,
    pub zoom_level: f64,
    pub pinch_zoom: bool,
    pub spellcheck: bool,
    pub smooth_scrolling: bool,
    pub keep_service_running: bool,
    pub first_launch_complete: bool,
    pub window_width: u32,
    pub window_height: u32,
    pub window_x: Option<i32>,
    pub window_y: Option<i32>,
    pub window_maximized: bool,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            background_color: "#131010".to_string(),
            zoom_level: 1.0,
            pinch_zoom: true,
            spellcheck: true,
            smooth_scrolling: true,
            keep_service_running: true,
            first_launch_complete: false,
            window_width: 1280,
            window_height: 800,
            window_x: None,
            window_y: None,
            window_maximized: false,
        }
    }
}

pub struct AppStorage {
    root: PathBuf,
    namespaces: RwLock<HashMap<String, NamespaceData>>,
    drafts: RwLock<HashMap<String, String>>,
    settings: RwLock<AppSettings>,
}

impl AppStorage {
    pub fn open() -> Self {
        let base = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("USERPROFILE").map(|p| PathBuf::from(p).join("AppData").join("Roaming")))
            .unwrap_or_else(|| PathBuf::from("."));
        let root = base.join("RustCode");
        let _ = fs::create_dir_all(root.join("namespaces"));
        let _ = fs::create_dir_all(root.join("drafts"));
        let _ = fs::create_dir_all(root.join("blobs"));

        let settings = load_json::<AppSettings>(&root.join("settings.json")).unwrap_or_default();
        let drafts = load_json::<HashMap<String, String>>(&root.join("drafts").join("documents.json"))
            .unwrap_or_default();

        Self {
            root,
            namespaces: RwLock::new(HashMap::new()),
            drafts: RwLock::new(drafts),
            settings: RwLock::new(settings),
        }
    }

    pub fn data_dir(&self) -> &Path {
        &self.root
    }

    pub fn settings(&self) -> AppSettings {
        self.settings.read().unwrap().clone()
    }

    pub fn update_settings(&self, f: impl FnOnce(&mut AppSettings)) {
        let mut guard = self.settings.write().unwrap();
        f(&mut guard);
        let _ = write_atomic(&self.root.join("settings.json"), &*guard);
    }

    fn namespace_path(&self, name: &str) -> PathBuf {
        let safe: String = name
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' { c } else { '_' })
            .collect();
        self.root.join("namespaces").join(format!("{safe}.json"))
    }

    fn ensure_namespace_loaded(&self, name: &str) -> NamespaceData {
        {
            let guard = self.namespaces.read().unwrap();
            if let Some(ns) = guard.get(name) {
                return ns.clone();
            }
        }
        let loaded = load_json::<NamespaceData>(&self.namespace_path(name)).unwrap_or_default();
        let mut guard = self.namespaces.write().unwrap();
        let entry = guard.entry(name.to_string()).or_insert_with(|| loaded.clone());
        entry.clone()
    }

    pub fn storage_snapshot(&self, names: &[String]) -> HashMap<String, NamespaceData> {
        let mut out = HashMap::with_capacity(names.len());
        for name in names {
            out.insert(name.clone(), self.ensure_namespace_loaded(name));
        }
        out
    }

    pub fn store_items(&self, name: &str) -> NamespaceData {
        self.ensure_namespace_loaded(name)
    }

    pub fn store_update(&self, name: &str, insert: HashMap<String, String>, remove: Vec<String>) -> u64 {
        let _ = self.ensure_namespace_loaded(name);
        let path = self.namespace_path(name);
        let mut guard = self.namespaces.write().unwrap();
        let ns = guard.entry(name.to_string()).or_default();
        for k in remove {
            ns.items.remove(&k);
        }
        for (k, v) in insert {
            ns.items.insert(k, v);
        }
        ns.revision += 1;
        let rev = ns.revision;
        let _ = write_atomic(&path, ns);
        rev
    }

    pub fn store_clear(&self, name: &str) {
        let path = self.namespace_path(name);
        let mut guard = self.namespaces.write().unwrap();
        let ns = guard.entry(name.to_string()).or_default();
        ns.items.clear();
        ns.revision += 1;
        let _ = write_atomic(&path, ns);
    }

    pub fn draft_get(&self, key: &str) -> Option<String> {
        self.drafts.read().unwrap().get(key).cloned()
    }

    pub fn draft_set(&self, key: &str, value: &str, strict: bool) -> Vec<String> {
        let referenced = extract_referenced_blobs(value);
        let missing: Vec<String> = referenced
            .into_iter()
            .filter(|id| !self.blob_path(id).exists())
            .collect();

        if !strict || missing.is_empty() {
            let mut guard = self.drafts.write().unwrap();
            guard.insert(key.to_string(), value.to_string());
            let _ = write_atomic(&self.root.join("drafts").join("documents.json"), &*guard);
        }

        missing
    }

    pub fn draft_delete(&self, key: &str) {
        let mut guard = self.drafts.write().unwrap();
        if guard.remove(key).is_some() {
            let _ = write_atomic(&self.root.join("drafts").join("documents.json"), &*guard);
        }
    }

    fn blob_path(&self, id: &str) -> PathBuf {
        let safe: String = id.chars().filter(|c| c.is_ascii_hexdigit()).collect();
        self.root.join("blobs").join(if safe.is_empty() { "empty".to_string() } else { safe })
    }

    pub fn draft_put_blob(&self, data: &[u8]) -> String {
        let id = fnv128_hex(data);
        let path = self.blob_path(&id);
        if !path.exists() {
            let tmp = path.with_extension("tmp");
            if fs::write(&tmp, data).is_ok() {
                let _ = fs::rename(&tmp, &path);
            }
        }
        id
    }

    pub fn draft_get_blob(&self, id: &str) -> Option<Vec<u8>> {
        fs::read(self.blob_path(id)).ok()
    }
}

fn fnv128_hex(data: &[u8]) -> String {
    let mut h1: u64 = 0xcbf29ce484222325;
    let mut h2: u64 = 0x84222325cbf29ce4;
    for (i, &b) in data.iter().enumerate() {
        h1 ^= b as u64;
        h1 = h1.wrapping_mul(0x100000001b3);
        h2 ^= (b as u64).wrapping_add(i as u64);
        h2 = h2.wrapping_mul(0x100000001b3);
    }
    format!("{h1:016x}{h2:016x}{:08x}", data.len())
}

fn extract_referenced_blobs(value: &str) -> Vec<String> {
    if !value.starts_with('{') && !value.starts_with('[') {
        return Vec::new();
    }
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(value) else {
        return Vec::new();
    };
    let mut out = HashSet::new();
    collect_blobs(&parsed, &mut out);
    out.into_iter().collect()
}

fn collect_blobs(val: &serde_json::Value, out: &mut HashSet<String>) {
    match val {
        serde_json::Value::Array(arr) => {
            for item in arr {
                collect_blobs(item, out);
            }
        }
        serde_json::Value::Object(map) => {
            if let Some(serde_json::Value::Object(blob)) = map.get("blob") {
                if let Some(serde_json::Value::String(id)) = blob.get("id") {
                    out.insert(id.clone());
                }
                if let Some(serde_json::Value::Array(ids)) = blob.get("ids") {
                    for id in ids {
                        if let Some(s) = id.as_str() {
                            out.insert(s.to_string());
                        }
                    }
                }
            }
            for v in map.values() {
                collect_blobs(v, out);
            }
        }
        _ => {}
    }
}

fn load_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

fn write_atomic<T: Serialize>(path: &Path, value: &T) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    let data = serde_json::to_vec(value)?;
    fs::write(&tmp, data)?;
    if path.exists() {
        let _ = fs::remove_file(path);
    }
    fs::rename(&tmp, path)
}
