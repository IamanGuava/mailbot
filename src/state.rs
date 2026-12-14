//! Small persistent key/value stores for rules ("memory"), one JSON file per store under <config dir>/state/.
//! Writes are atomic (tmp + rename). Entries carry a timestamp and expire after their keep time.
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn now() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) }

/// Store names become file names: keep them simple.
pub fn valid_name(n: &str) -> bool {
    !n.is_empty() && n.len() <= 64 && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

#[derive(Clone)]
struct Entry { v: String, t: u64, exp: u64 }

/// All stores touched by one run. Reads see the file plus any writes made earlier in the run;
/// nothing reaches disk unless `commit` is called (dry runs never call it).
pub struct Stores {
    dir: PathBuf,
    loaded: HashMap<String, HashMap<String, Entry>>,
    dirty: std::collections::HashSet<String>,
}

impl Stores {
    pub fn new(config_path: &str) -> Stores {
        let dir = Path::new(config_path).parent().map(|p| p.join("state")).unwrap_or_else(|| PathBuf::from("state"));
        Stores { dir, loaded: HashMap::new(), dirty: Default::default() }
    }

    fn file(&self, store: &str) -> PathBuf { self.dir.join(format!("{store}.json")) }

    fn load(&mut self, store: &str) -> &mut HashMap<String, Entry> {
        if !self.loaded.contains_key(store) {
            let mut m = HashMap::new();
            if let Ok(s) = std::fs::read_to_string(self.file(store)) {
                if let Ok(Value::Object(o)) = serde_json::from_str::<Value>(&s) {
                    if let Some(Value::Object(es)) = o.get("entries") {
                        let n = now();
                        for (k, e) in es {
                            let exp = e["exp"].as_u64().unwrap_or(u64::MAX);
                            if exp > n {
                                m.insert(k.clone(), Entry { v: e["v"].as_str().unwrap_or("").to_string(), t: e["t"].as_u64().unwrap_or(0), exp });
                            }
                        }
                    }
                }
            }
            self.loaded.insert(store.to_string(), m);
        }
        self.loaded.get_mut(store).unwrap()
    }

    pub fn get(&mut self, store: &str, key: &str) -> Option<String> {
        self.load(store).get(key).map(|e| e.v.clone())
    }

    pub fn has(&mut self, store: &str, key: &str) -> bool { self.load(store).contains_key(key) }

    pub fn put(&mut self, store: &str, key: &str, val: &str, keep_secs: u64) {
        let n = now();
        self.load(store).insert(key.to_string(), Entry { v: val.to_string(), t: n, exp: n.saturating_add(keep_secs) });
        self.dirty.insert(store.to_string());
    }

    pub fn len(&mut self, store: &str) -> usize { self.load(store).len() }

    /// Writes every changed store. Returns the first error, if any.
    pub fn commit(&mut self) -> Result<(), String> {
        if self.dirty.is_empty() { return Ok(()); }
        std::fs::create_dir_all(&self.dir).map_err(|e| format!("state dir {}: {e}", self.dir.display()))?;
        let names: Vec<String> = self.dirty.drain().collect();
        for name in names {
            let mut es = Map::new();
            let mut list: Vec<(&String, &Entry)> = self.loaded[&name].iter().collect();
            list.sort_by(|a, b| a.0.cmp(b.0));
            for (k, e) in list { es.insert(k.clone(), json!({"v": e.v, "t": e.t, "exp": e.exp})); }
            let body = serde_json::to_string_pretty(&json!({"store": name, "entries": es})).unwrap_or_default();
            let f = self.file(&name);
            let tmp = f.with_extension("json.tmp");
            std::fs::write(&tmp, body).and_then(|_| std::fs::rename(&tmp, &f)).map_err(|e| format!("write {}: {e}", f.display()))?;
        }
        Ok(())
    }

    /// Read-only listing for the UI: (store, entries) for every *.json in the state dir.
    pub fn summary(&mut self) -> Vec<(String, usize)> {
        let mut out = vec![];
        if let Ok(rd) = std::fs::read_dir(&self.dir) {
            let mut names: Vec<String> = rd.filter_map(|e| e.ok()).filter_map(|e| {
                let p = e.path();
                if p.extension().and_then(|x| x.to_str()) == Some("json") { p.file_stem().and_then(|s| s.to_str()).map(String::from) } else { None }
            }).collect();
            names.sort();
            for n in names { let l = self.len(&n); out.push((n, l)); }
        }
        out
    }
}
