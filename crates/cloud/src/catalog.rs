//! The saved Drive index for one account (only with Settings → Google Drive → Include
//! Google Drive in search index): `<id>.jsonl` from the last full crawl plus
//! `<id>.delta.jsonl`, an append-only list of changes since. Reads apply the delta in order;
//! the next full crawl writes a new base and empties the delta.
//!
//! Base lines are entries: `{"i": id, "p": parent id, "path": "Work/a.pdf", "d": false,
//! "s": size, "m": unix seconds, "t": mime, "h": md5}`. Delta lines add `"op"`: `put` (an
//! entry), `del` (`"i"`, or `"path"`; a folder takes everything under it), or `folder`
//! (`"path"` and `"entries"`: that folder's direct children are exactly these). Metadata
//! only — never contents.

use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use serde_json::{Value, json};

use crate::drive::Entry as DriveEntry;
use crate::paths;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub id: String,
    pub parent: String,
    /// `/`-separated path inside Drive.
    pub path: String,
    pub dir: bool,
    /// -1 when Drive has no size (Google Docs).
    pub size: i64,
    pub modified: i64,
    pub mime: String,
    pub md5: String,
}

impl Entry {
    pub fn name(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or(&self.path)
    }

    pub fn dirname(&self) -> &str {
        self.path.rsplit_once('/').map_or("", |(d, _)| d)
    }

    fn key(&self) -> &str {
        if self.id.is_empty() { &self.path } else { &self.id }
    }

    pub fn to_json(&self) -> Value {
        let mut v = json!({ "i": self.id, "p": self.parent, "path": self.path, "d": self.dir, "s": self.size, "m": self.modified });
        if !self.mime.is_empty() {
            v["t"] = json!(self.mime);
        }
        if !self.md5.is_empty() {
            v["h"] = json!(self.md5);
        }
        v
    }

    pub fn from_json(v: &Value) -> Option<Entry> {
        let path = v.get("path")?.as_str()?.trim_matches('/').to_string();
        if path.is_empty() || path.split('/').any(|s| s.is_empty() || s == "." || s == "..") {
            return None;
        }
        let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        Some(Entry {
            id: s("i"),
            parent: s("p"),
            dir: v.get("d").and_then(Value::as_bool).unwrap_or(false),
            size: v.get("s").and_then(Value::as_i64).unwrap_or(-1),
            modified: v.get("m").and_then(Value::as_i64).unwrap_or(0),
            mime: s("t"),
            md5: s("h"),
            path,
        })
    }

    /// From an `operations/list` / `lsjson` item (parent filled in later).
    pub fn from_drive(e: &DriveEntry, md5: String) -> Entry {
        Entry {
            id: e.id.clone(),
            parent: String::new(),
            path: e.path.trim_matches('/').to_string(),
            dir: e.dir,
            size: e.size,
            modified: e.modified,
            mime: e.mime.clone(),
            md5,
        }
    }
}

/// Entries by key with O(1) path and parent-children indexes.
#[derive(Debug, Default, Clone)]
pub struct Catalog {
    by_key: HashMap<String, Entry>,
    by_path: HashMap<String, String>,
    children: HashMap<String, HashSet<String>>,
}

impl Catalog {
    pub fn from_entries(entries: impl IntoIterator<Item = Entry>) -> Catalog {
        let mut c = Catalog::default();
        for e in entries {
            c.insert_indexed(e);
        }
        c
    }

    fn insert_indexed(&mut self, e: Entry) {
        let key = e.key().to_string();
        let path = e.path.clone();
        let dir = e.dirname().to_string();
        if let Some(old) = self.by_key.insert(key.clone(), e) {
            if old.path != path && self.by_path.get(&old.path).is_some_and(|k| k == &key) {
                self.by_path.remove(&old.path);
            }
            let old_dir = old.dirname();
            if old_dir != dir
                && let Some(set) = self.children.get_mut(old_dir)
            {
                set.remove(&key);
                if set.is_empty() {
                    self.children.remove(old_dir);
                }
            }
        }
        self.by_path.insert(path, key.clone());
        self.children.entry(dir).or_default().insert(key);
    }

    fn remove_key_only(&mut self, key: &str) -> Option<Entry> {
        let old = self.by_key.remove(key)?;
        if self.by_path.get(&old.path).is_some_and(|k| k == key) {
            self.by_path.remove(&old.path);
        }
        let dir = old.dirname();
        if let Some(set) = self.children.get_mut(dir) {
            set.remove(key);
            if set.is_empty() {
                self.children.remove(dir);
            }
        }
        Some(old)
    }

    pub fn len(&self) -> usize {
        self.by_key.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_key.is_empty()
    }

    pub fn entries(&self) -> impl Iterator<Item = &Entry> {
        self.by_key.values()
    }

    pub fn by_id(&self, id: &str) -> Option<&Entry> {
        self.by_key.get(id)
    }

    /// Folder ID → path, for live search results that only know their parent's ID.
    pub fn folder_paths(&self) -> HashMap<String, String> {
        self.by_key.values().filter(|e| e.dir && !e.id.is_empty()).map(|e| (e.id.clone(), e.path.clone())).collect()
    }

    fn id_of(&self, path: &str) -> String {
        if path.is_empty() {
            return String::new();
        }
        self.by_path.get(path).and_then(|k| self.by_key.get(k)).map(|e| e.id.clone()).unwrap_or_default()
    }

    pub fn put(&mut self, mut e: Entry) {
        if e.parent.is_empty() {
            e.parent = self.id_of(e.dirname());
        }
        // A rename keeps the ID; drop the old path's entry if it was keyed by path.
        if let Some(old_key) = self.by_path.get(&e.path).cloned()
            && old_key != e.key()
            && self.by_key.get(&old_key).is_some_and(|x| x.id.is_empty())
        {
            self.remove_key_only(&old_key);
        }
        self.insert_indexed(e);
    }

    /// Remove by ID or path; a folder takes everything under it in O(subtree) time.
    pub fn remove(&mut self, id: &str, path: &str) {
        let target_path = if !path.is_empty() {
            path.to_string()
        } else {
            self.by_key.get(id).map(|e| e.path.clone()).unwrap_or_default()
        };
        if !id.is_empty() {
            self.remove_key_only(id);
        }
        if target_path.is_empty() {
            return;
        }
        if let Some(k) = self.by_path.get(&target_path).cloned() {
            self.remove_key_only(&k);
        }
        // BFS over child directories using `self.children` (O(removed subtree), never O(N)).
        let mut stack = vec![target_path];
        while let Some(dir) = stack.pop() {
            let Some(kids) = self.children.remove(&dir) else { continue };
            for key in kids {
                if let Some(removed) = self.by_key.remove(&key) {
                    if self.by_path.get(&removed.path).is_some_and(|k| k == &key) {
                        self.by_path.remove(&removed.path);
                    }
                    if removed.dir {
                        stack.push(removed.path);
                    }
                }
            }
        }
    }

    /// `dir`'s direct children are exactly `entries` (a fresh listing of one folder).
    pub fn replace_folder(&mut self, dir: &str, entries: Vec<Entry>) {
        let dir = dir.trim_matches('/');
        let keep_keys: HashSet<&str> = entries.iter().map(|n| n.key()).collect();
        let keep_paths: HashSet<&str> = entries.iter().map(|n| n.path.as_str()).collect();
        let gone: Vec<(String, String)> = self
            .children
            .get(dir)
            .into_iter()
            .flat_map(|s| s.iter())
            .filter_map(|k| self.by_key.get(k))
            .filter(|e| !keep_keys.contains(e.key()) && !keep_paths.contains(e.path.as_str()))
            .map(|e| (e.id.clone(), e.path.clone()))
            .collect();
        for (id, path) in gone {
            self.remove(&id, &path);
        }
        let parent = self.id_of(dir);
        for mut e in entries {
            if e.parent.is_empty() {
                e.parent = parent.clone();
            }
            // Keep the hash a crawl found; a folder listing doesn't ask for it.
            if e.md5.is_empty()
                && let Some(old) = self.by_key.get(e.key())
            {
                e.md5 = old.md5.clone();
            }
            self.put(e);
        }
    }

    /// Fill parent IDs from paths (a crawl lists paths and IDs, not parents).
    pub fn link_parents(&mut self) {
        let ids: HashMap<String, String> = self.by_key.values().filter(|e| e.dir).map(|e| (e.path.clone(), e.id.clone())).collect();
        for e in self.by_key.values_mut() {
            if e.parent.is_empty() {
                e.parent = ids.get(e.dirname()).cloned().unwrap_or_default();
            }
        }
    }

    fn apply(&mut self, v: &Value) {
        match v.get("op").and_then(Value::as_str) {
            Some("put") => {
                if let Some(e) = Entry::from_json(v) {
                    self.put(e);
                }
            }
            Some("del") => {
                let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
                self.remove(&s("i"), &s("path"));
            }
            Some("folder") => {
                let dir = v.get("path").and_then(Value::as_str).unwrap_or("");
                let entries =
                    v.get("entries").and_then(Value::as_array).map(|a| a.iter().filter_map(Entry::from_json).collect()).unwrap_or_default();
                self.replace_folder(dir, entries);
            }
            _ => {}
        }
    }
}

fn lines(path: &Path) -> impl Iterator<Item = Value> {
    std::fs::File::open(path)
        .ok()
        .into_iter()
        .flat_map(|f| io::BufReader::new(f).lines().map_while(Result::ok))
        .filter_map(|l| serde_json::from_str::<Value>(&l).ok())
}

fn base_stamp(path: &Path) -> Option<[u8; 32]> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(path).ok()?;
    let mut out = [0u8; 32];
    out[0..8].copy_from_slice(&m.ino().to_le_bytes());
    out[8..16].copy_from_slice(&m.len().to_le_bytes());
    out[16..24].copy_from_slice(&m.mtime().to_le_bytes());
    out[24..32].copy_from_slice(&m.mtime_nsec().to_le_bytes());
    Some(out)
}

/// Read a catalog: prefer the binary `redb` store when its recorded `(ino, len, mtime)` stamp
/// matches `base`, else JSONL base + delta.
pub fn load_from(base: &Path, delta: &Path) -> Catalog {
    let redb_path = base.with_extension("redb");
    let mut c = if let Some(stamp) = base_stamp(base)
        && let Some(c) = load_redb(&redb_path, &stamp)
    {
        c
    } else {
        Catalog::from_entries(lines(base).filter_map(|v| Entry::from_json(&v)))
    };
    for v in lines(delta) {
        c.apply(&v);
    }
    c
}

const REDB_ENTRIES: redb::TableDefinition<&str, &[u8]> = redb::TableDefinition::new("entries");
const REDB_META: redb::TableDefinition<&str, &[u8]> = redb::TableDefinition::new("meta");

#[derive(serde::Serialize, serde::Deserialize)]
struct BinEntry {
    id: String,
    parent: String,
    path: String,
    dir: bool,
    size: i64,
    modified: i64,
    mime: String,
    md5: String,
}

fn load_redb(path: &Path, expected_stamp: &[u8; 32]) -> Option<Catalog> {
    use redb::{ReadableTable, ReadableTableMetadata};
    if !path.exists() {
        return None;
    }
    let db = redb::Database::open(path).ok()?;
    let rx = db.begin_read().ok()?;
    let meta = rx.open_table(REDB_META).ok()?;
    let stored = meta.get("base_stamp").ok()??;
    if stored.value() != expected_stamp.as_slice() {
        return None;
    }
    let table = rx.open_table(REDB_ENTRIES).ok()?;
    let mut entries = Vec::with_capacity(table.len().ok()? as usize);
    for row in table.iter().ok()? {
        let (_, val) = row.ok()?;
        if let Ok(b) = postcard::from_bytes::<BinEntry>(val.value()) {
            entries.push(Entry {
                id: b.id,
                parent: b.parent,
                path: b.path,
                dir: b.dir,
                size: b.size,
                modified: b.modified,
                mime: b.mime,
                md5: b.md5,
            });
        }
    }
    Some(Catalog::from_entries(entries))
}

fn write_redb(path: &Path, c: &Catalog, stamp: &[u8; 32]) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = path.with_extension(format!("redb.{}.{seq}.tmp", std::process::id()));
    let res = (|| -> io::Result<()> {
        let db = redb::Database::create(&tmp).map_err(|e| io::Error::other(e.to_string()))?;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        let wx = db.begin_write().map_err(|e| io::Error::other(e.to_string()))?;
        {
            let mut meta = wx.open_table(REDB_META).map_err(|e| io::Error::other(e.to_string()))?;
            meta.insert("base_stamp", stamp.as_slice()).map_err(|e| io::Error::other(e.to_string()))?;
            let mut table = wx.open_table(REDB_ENTRIES).map_err(|e| io::Error::other(e.to_string()))?;
            for e in c.entries() {
                let b = BinEntry {
                    id: e.id.clone(),
                    parent: e.parent.clone(),
                    path: e.path.clone(),
                    dir: e.dir,
                    size: e.size,
                    modified: e.modified,
                    mime: e.mime.clone(),
                    md5: e.md5.clone(),
                };
                if let Ok(bytes) = postcard::to_stdvec(&b) {
                    let _ = table.insert(e.key(), bytes.as_slice());
                }
            }
        }
        wx.commit().map_err(|e| io::Error::other(e.to_string()))?;
        drop(db);
        std::fs::rename(&tmp, path)
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

pub fn load(account: &str) -> Catalog {
    load_from(&paths::catalog(account), &paths::delta(account))
}

pub fn exists(account: &str) -> bool {
    paths::catalog(account).exists()
}

/// Write a fresh base (after a full crawl) and empty the delta. Atomic: a failed write
/// leaves the old catalog.
pub fn write_base(account: &str, c: &Catalog) -> io::Result<()> {
    let base = paths::catalog(account);
    write_base_to(&base, &paths::delta(account), c)
}

#[derive(serde::Serialize)]
struct WireEntry<'a> {
    i: &'a str,
    p: &'a str,
    path: &'a str,
    d: bool,
    s: i64,
    m: i64,
    #[serde(skip_serializing_if = "str::is_empty")]
    t: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    h: &'a str,
}

pub fn write_base_to(base: &Path, delta: &Path, c: &Catalog) -> io::Result<()> {
    if let Some(dir) = base.parent() {
        paths::private_dir(dir)?;
    }
    static BASE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = BASE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = base.with_extension(format!("jsonl.{}.{seq}.tmp", std::process::id()));
    let write_res = (|| -> io::Result<()> {
        let f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
        let mut w = io::BufWriter::with_capacity(64 * 1024, f);
        for e in c.entries() {
            let wire = WireEntry {
                i: &e.id,
                p: &e.parent,
                path: &e.path,
                d: e.dir,
                s: e.size,
                m: e.modified,
                t: &e.mime,
                h: &e.md5,
            };
            serde_json::to_writer(&mut w, &wire)?;
            w.write_all(b"\n")?;
        }
        w.flush()?;
        w.into_inner().map_err(|e| e.into_error())?.sync_all()?;
        std::fs::rename(&tmp, base)
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    let redb_path = base.with_extension("redb");
    if let Some(stamp) = base_stamp(base)
        && write_redb(&redb_path, c, &stamp).is_err()
    {
        let _ = std::fs::remove_file(&redb_path);
    }
    let _ = std::fs::remove_file(delta);
    Ok(())
}

/// One change, appended to the delta (only if the account has a catalog).
pub fn append(account: &str, change: &Value) -> io::Result<()> {
    append_to(&paths::catalog(account), &paths::delta(account), change)
}

pub fn append_to(base: &Path, delta: &Path, change: &Value) -> io::Result<()> {
    if !base.exists() {
        return Ok(());
    }
    let mut f = std::fs::OpenOptions::new().append(true).create(true).mode(0o600).open(delta)?;
    let mut line = serde_json::to_vec(change)?;
    line.push(b'\n');
    f.write_all(&line)
}

pub fn put_change(e: &Entry) -> Value {
    let mut v = e.to_json();
    v["op"] = json!("put");
    v
}

pub fn del_change(id: &str, path: &str) -> Value {
    json!({ "op": "del", "i": id, "path": path })
}

pub fn folder_change(dir: &str, entries: &[Entry]) -> Value {
    json!({ "op": "folder", "path": dir.trim_matches('/'), "entries": entries.iter().map(Entry::to_json).collect::<Vec<_>>() })
}

/// Delete an account's catalog (switch off, sign out).
pub fn remove(account: &str) {
    let base = paths::catalog(account);
    let _ = std::fs::remove_file(base.with_extension("redb"));
    let _ = std::fs::remove_file(&base);
    let _ = std::fs::remove_file(paths::delta(account));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(id: &str, path: &str, dir: bool) -> Entry {
        Entry {
            id: id.into(),
            parent: String::new(),
            path: path.into(),
            dir,
            size: 1,
            modified: 0,
            mime: String::new(),
            md5: String::new(),
        }
    }

    #[test]
    fn base_delta_and_folders() {
        let d = tempfile::tempdir().unwrap();
        let (base, delta) = (d.path().join("a.jsonl"), d.path().join("a.delta.jsonl"));
        let mut c = Catalog::from_entries([
            e("w", "Work", true),
            e("r", "Work/report.pdf", false),
            e("o", "Work/old.txt", false),
            e("x", "Work/Sub", true),
            e("y", "Work/Sub/deep.txt", false),
        ]);
        c.link_parents();
        assert_eq!(c.by_id("r").unwrap().parent, "w");
        write_base_to(&base, &delta, &c).unwrap();
        append_to(&base, &delta, &put_change(&e("n", "Work/new.pdf", false))).unwrap();
        append_to(&base, &delta, &del_change("x", "")).unwrap();
        append_to(
            &base,
            &delta,
            &folder_change("Work", &[e("r", "Work/report.pdf", false), e("n", "Work/new.pdf", false), e("z", "Work/zeta.md", false)]),
        )
        .unwrap();
        let c = load_from(&base, &delta);
        let mut paths: Vec<&str> = c.entries().map(|e| e.path.as_str()).collect();
        paths.sort();
        assert_eq!(
            paths,
            ["Work", "Work/new.pdf", "Work/report.pdf", "Work/zeta.md"],
            "old.txt gone by folder listing, Sub and its child gone by del"
        );
        assert_eq!(c.by_id("z").unwrap().parent, "w");
        assert_eq!(c.folder_paths().get("w").map(String::as_str), Some("Work"));
        // A full crawl empties the delta.
        write_base_to(&base, &delta, &c).unwrap();
        assert!(!delta.exists());
        // No catalog, no delta written (index off).
        let none = d.path().join("none.jsonl");
        append_to(&none, &d.path().join("none.delta.jsonl"), &del_change("a", "")).unwrap();
        assert!(!d.path().join("none.delta.jsonl").exists());
        // Bad lines and escapes are skipped.
        std::fs::write(&base, "{\"i\":\"a\",\"path\":\"../x\"}\nnot json\n{\"i\":\"b\",\"path\":\"ok.txt\"}\n").unwrap();
        assert_eq!(load_from(&base, &delta).len(), 1);
        use std::os::unix::fs::PermissionsExt;
        write_base_to(&base, &delta, &c).unwrap();
        assert_eq!(std::fs::metadata(&base).unwrap().permissions().mode() & 0o777, 0o600);
    }
}
