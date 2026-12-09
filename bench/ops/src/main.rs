//! `efbench` — times EchoFiles' engine the way the app drives it, one measurement per run.
//!
//! ```text
//! efbench mk flat|tree|samename|copies|phone DIR N [--empty]   make a fixture (untimed)
//! efbench op <name> ARGS…                                      run one timed operation
//! ```
//!
//! Every `op` prints one JSON object on stdout. Times are nanoseconds from `Instant`
//! (CLOCK_MONOTONIC). Fixture setup and any preparation an op needs (the copy before an
//! undo, say) happen before the clock starts and end with `sync()`, so earlier writes
//! aren't charged to the measured operation's own disk syncs.

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use ef_core::ops::{self, Kind, Progress, Resolution, Undo};

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

const WORDS: [&str; 16] = ["report", "invoice", "photo", "notes", "draft", "budget", "resume", "scan", "backup", "project", "summary", "letter", "plan", "data", "music", "video"];
const EXTS: [&str; 8] = ["pdf", "txt", "jpg", "md", "docx", "png", "csv", "mp3"];

fn name(i: usize) -> String {
    format!("{}_{i:07}.{}", WORDS[i % 16], EXTS[(i / 16) % 8])
}

fn body(i: usize, empty: bool) -> Vec<u8> {
    if empty { Vec::new() } else { format!("EchoFiles benchmark file {i}\n").into_bytes() }
}

/// Run `f(i)` for every i in 0..n on all cores.
fn parallel(n: usize, f: impl Fn(usize) + Sync) {
    let threads = std::thread::available_parallelism().map_or(8, |t| t.get()).min(16);
    std::thread::scope(|s| {
        for t in 0..threads {
            let f = &f;
            s.spawn(move || {
                let mut i = t;
                while i < n {
                    f(i);
                    i += threads;
                }
            });
        }
    });
}

fn mk(kind: &str, dir: &Path, n: usize, empty: bool) {
    fs::create_dir_all(dir).unwrap();
    match kind {
        // N files in one folder (a selection of N items).
        "flat" => parallel(n, |i| fs::write(dir.join(name(i)), body(i, empty)).unwrap()),
        // N files, 100 per folder, 100 folders per parent: dir/aNNN/bNNN/file.
        "tree" => {
            let folder = |i: usize| dir.join(format!("a{:03}", i / 10_000)).join(format!("b{:03}", (i / 100) % 100));
            for f in 0..n.div_ceil(100) { fs::create_dir_all(folder(f * 100)).unwrap(); }
            parallel(n, |i| fs::write(folder(i).join(name(i)), body(i, empty)).unwrap());
        }
        // N folders each holding a README.md (trashing many items with one name).
        "samename" => parallel(n, |i| {
            let d = dir.join(format!("p{i:07}"));
            fs::create_dir(&d).unwrap();
            fs::write(d.join("README.md"), body(i, empty)).unwrap();
        }),
        // photo.jpg and N earlier duplicates in EchoFiles' naming: "photo (copy).jpg",
        // "photo (copy 2).jpg", …
        "copies" => {
            fs::write(dir.join("photo.jpg"), b"jpeg").unwrap();
            parallel(n, |i| {
                let k = i + 1;
                let tag = if k == 1 { " (copy)".to_string() } else { format!(" (copy {k})") };
                fs::write(dir.join(format!("photo{tag}.jpg")), b"jpeg").unwrap();
            });
        }
        // Nautilus' duplicate naming: "photo (Copy).jpg", "photo (Copy 2).jpg", …
        "copies-nautilus" => {
            fs::write(dir.join("photo.jpg"), b"jpeg").unwrap();
            parallel(n, |i| {
                let k = i + 1;
                let tag = if k == 1 { " (Copy)".to_string() } else { format!(" (Copy {k})") };
                fs::write(dir.join(format!("photo{tag}.jpg")), b"jpeg").unwrap();
            });
        }
        // The offline phone index: N cached phone file names in one JSONL file.
        "phone" => {
            let mut f = std::io::BufWriter::new(fs::File::create(dir.join("benchphone.jsonl")).unwrap());
            for i in 0..n {
                writeln!(f, r#"{{"device":"benchphone","path":"DCIM/Camera/{}","directory":false,"size":{},"modified":{}}}"#, name(i), 1000 + i, 1_700_000_000_000u64 + i as u64).unwrap();
            }
        }
        _ => panic!("unknown fixture {kind}"),
    }
    sync();
}

fn sync() {
    unsafe { libc::sync() };
}

fn entries(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect();
    v.sort();
    v
}

/// Bytes this process has written to storage so far (`/proc/self/io`).
fn written() -> u64 {
    fs::read_to_string("/proc/self/io").ok().and_then(|s| s.lines().find_map(|l| l.strip_prefix("write_bytes: ").map(|v| v.trim().parse().unwrap_or(0)))).unwrap_or(0)
}

struct Report(Vec<(String, String)>);

impl Report {
    fn new() -> Report { Report(Vec::new()) }
    fn num(&mut self, k: &str, v: impl std::fmt::Display) -> &mut Self { self.0.push((k.into(), v.to_string())); self }
    fn text(&mut self, k: &str, v: &str) -> &mut Self { self.0.push((k.into(), format!("{v:?}"))); self }
    fn print(&self) {
        let body: Vec<String> = self.0.iter().map(|(k, v)| format!("{k:?}:{v}")).collect();
        println!("{{{}}}", body.join(","));
    }
}

fn ns(t: Instant) -> u128 { t.elapsed().as_nanos() }

/// plan + execute, the way the app runs a paste. Returns (plan ns, execute ns, outcome).
fn transfer(kind: Kind, sources: &[PathBuf], dest: &Path, default: Resolution) -> (u128, u128, ops::Outcome) {
    let p = Progress::default();
    let t = Instant::now();
    let plan = ops::plan(kind, sources, dest, &p).unwrap_or_else(|e| { eprintln!("plan: {e}"); std::process::exit(1) });
    let plan_ns = ns(t);
    let t = Instant::now();
    let out = ops::execute(&plan, &HashMap::new(), default, false, &p);
    (plan_ns, ns(t), out)
}

fn report_transfer(r: &mut Report, plan_ns: u128, exec_ns: u128, out: &ops::Outcome) {
    r.num("ns", plan_ns + exec_ns).num("plan_ns", plan_ns).num("execute_ns", exec_ns).num("errors", out.errors.len()).num("synced", out.synced).num("done", out.done.len());
    if let Some(e) = out.errors.first() { r.text("first_error", e); }
}

fn undo(journal: Vec<Undo>) -> (u128, Result<String, String>) {
    let u = Undo::Journal(Arc::new(Mutex::new(journal)));
    let t = Instant::now();
    let r = u.apply();
    (ns(t), r)
}

fn op(args: &[String]) {
    let a = |i: usize| PathBuf::from(&args[i]);
    let mut r = Report::new();
    match args[0].as_str() {
        // Copy or move every entry of a folder (a selection of N items) into DEST.
        "copy" | "move" => {
            let kind = if args[0] == "copy" { Kind::Copy } else { Kind::Move };
            let sources = entries(&a(1));
            let (p, e, out) = transfer(kind, &sources, &a(2), Resolution::Skip);
            report_transfer(&mut r, p, e, &out);
        }
        // Copy or move one item (a folder of N files) into DEST.
        "copy1" | "move1" => {
            let kind = if args[0] == "copy1" { Kind::Copy } else { Kind::Move };
            let (p, e, out) = transfer(kind, &[a(1)], &a(2), Resolution::Skip);
            report_transfer(&mut r, p, e, &out);
        }
        // Copy folder SRC onto DEST/<same name>, which holds the same N names: Replace all.
        "merge" => {
            let (p, e, out) = transfer(Kind::Copy, &[a(1)], &a(2), Resolution::Replace);
            report_transfer(&mut r, p, e, &out);
        }
        // Undo of a merge-replace (restores N replaced files, removes N copies).
        "undo_merge" => {
            let (_, _, out) = transfer(Kind::Copy, &[a(1)], &a(2), Resolution::Replace);
            sync();
            let (t, res) = undo(out.journal);
            r.num("ns", t).num("ok", res.is_ok());
            if let Err(e) = res { r.text("first_error", &e); }
        }
        // Undo of copying / moving the N entries of SRC into DEST.
        "undo_copy" | "undo_move" => {
            let kind = if args[0] == "undo_copy" { Kind::Copy } else { Kind::Move };
            let sources = entries(&a(1));
            let (_, _, out) = transfer(kind, &sources, &a(2), Resolution::Skip);
            assert!(out.errors.is_empty(), "{:?}", out.errors.first());
            sync();
            let (t, res) = undo(out.journal);
            r.num("ns", t).num("ok", res.is_ok());
            if let Err(e) = res { r.text("first_error", &e); }
        }
        // Move every entry of a folder to the Trash.
        "trash" => {
            let sources = entries(&a(1));
            let t = Instant::now();
            let (ok, failed) = ops::trash_all(&sources);
            r.num("ns", ns(t)).num("trashed", ok.len()).num("errors", failed.len());
        }
        // Trash ROOT/*/README.md (N items with the same name).
        "trash_samename" => {
            let sources: Vec<PathBuf> = entries(&a(1)).into_iter().map(|d| d.join("README.md")).collect();
            let t = Instant::now();
            let (ok, failed) = ops::trash_all(&sources);
            r.num("ns", ns(t)).num("trashed", ok.len()).num("errors", failed.len());
        }
        // Undo of trashing every entry of a folder (restore from the Trash).
        "restore" => {
            let sources = entries(&a(1));
            let (ok, failed) = ops::trash_all(&sources);
            assert!(failed.is_empty());
            sync();
            let u = Undo::Trash(ok);
            let t = Instant::now();
            let res = u.apply();
            r.num("ns", ns(t)).num("ok", res.is_ok());
            if let Err(e) = res { r.text("first_error", &e); }
        }
        // Paste DIR/photo.jpg into DIR, where N duplicates already exist.
        "duplicate" => {
            let dir = a(1);
            let (p, e, out) = transfer(Kind::Copy, &[dir.join("photo.jpg")], &dir, Resolution::Skip);
            report_transfer(&mut r, p, e, &out);
            if let Some((_, to)) = out.done.first() { r.text("made", &to.file_name().unwrap().to_string_lossy()); }
        }
        // Crawl ROOT and save its index to FILE, then do it again with nothing changed
        // (the periodic rebuild of an unchanged tree).
        "index" => {
            // FILE `auto`: where the app and `ef` look for ROOT's index.
            let root = a(1);
            let file = if args[2] == "auto" { ef_config::index_file_for(&root) } else { a(2) };
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            let opts = ef_index::Options::from_search(&ef_config::SearchConfig::default(), &root);
            let t = Instant::now();
            let idx = ef_index::Index::build_with(&root, &opts).unwrap();
            let crawl = ns(t);
            let w = written();
            let t = Instant::now();
            idx.save(&file).unwrap();
            let save = ns(t);
            let first_bytes = written() - w;
            drop(idx);
            let t = Instant::now();
            let idx = ef_index::Index::build_with(&root, &opts).unwrap();
            let crawl2 = ns(t);
            let w = written();
            let t = Instant::now();
            idx.save(&file).unwrap();
            let save2 = ns(t);
            r.num("ns", crawl + save).num("crawl_ns", crawl).num("save_ns", save).num("save_bytes", first_bytes)
                .num("rebuild_ns", crawl2 + save2).num("rebuild_crawl_ns", crawl2).num("rebuild_save_ns", save2).num("rebuild_save_bytes", written() - w)
                .num("entries", idx.len());
        }
        // "Everywhere" search answered from the index, as the app's search::from_index does:
        // QUERY timed REPS times, after one warm-up.
        "search" => {
            let (file, root, query, reps) = (a(1), a(2), args[3].as_str(), args[4].parse::<usize>().unwrap());
            let map = Arc::new(ef_index::MappedIndex::open(&file).unwrap());
            let roots = vec![(root, map)];
            let (total, shown) = from_index(&roots, query);
            let mut times = Vec::with_capacity(reps);
            for _ in 0..reps {
                let t = Instant::now();
                std::hint::black_box(from_index(&roots, query));
                times.push(ns(t));
            }
            r.num("ns", median(&mut times.clone())).num("total", total).num("shown", shown).text("times_ns", &format!("{times:?}"));
        }
        // Typing QUERY one letter at a time into Everywhere search with the offline phone
        // index on (XDG_STATE_HOME/echofiles/phone-index): each keystroke timed.
        "phone" => {
            let query = args[1].as_str();
            let mut times = Vec::new();
            let mut total = 0;
            for k in 1..=query.len() {
                let q = ef_index::Query { limit: Some(LIMIT), ..ef_index::Query::new(&query[..k]) };
                let t = Instant::now();
                let (n, hits) = ef_index::phone::results(&q);
                times.push(ns(t));
                std::hint::black_box(hits);
                total = n;
            }
            r.num("ns", times.iter().sum::<u128>()).num("first_ns", times[0]).num("later_mean_ns", times[1..].iter().sum::<u128>() / (times.len() as u128 - 1).max(1)).num("total", total).text("times_ns", &format!("{times:?}"));
        }
        other => panic!("unknown op {other}"),
    }
    r.print();
}

fn median(v: &mut [u128]) -> u128 {
    v.sort_unstable();
    v[v.len() / 2]
}

// ------------------------------------------------- the app's search::from_index, per version

const LIMIT: usize = 300;

struct Hit { path: PathBuf, #[allow(dead_code)] name: String, is_dir: bool, #[allow(dead_code)] location: String, size: u64, mtime: i64 }

fn hit(path: PathBuf, is_dir: bool) -> Hit {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let location = path.parent().map(ef_config::tilde).unwrap_or_default();
    Hit { path, name, is_dir, location, size: 0, mtime: 0 }
}

fn fill_details(hits: &mut [Hit]) {
    use std::os::unix::fs::MetadataExt;
    for h in hits.iter_mut() {
        if let Ok(m) = fs::symlink_metadata(&h.path) {
            h.size = if h.is_dir { 0 } else { m.len() };
            h.mtime = m.mtime();
        }
    }
}

/// crates/ui/src/search.rs `from_index` on main: every match becomes a hit, then the
/// hits are ranked and cut to LIMIT. Returns (total, shown).
#[cfg(not(feature = "branch"))]
fn from_index(roots: &[(PathBuf, Arc<ef_index::MappedIndex>)], text: &str) -> (usize, usize) {
    use ef_index::Query;
    let searched: Vec<PathBuf> = roots.iter().map(|r| r.0.clone()).collect();
    let mut hits = Vec::new();
    let mut total = 0;
    for (root, m) in roots {
        let q = Query { text, hidden: false, ..Query::new(text) };
        let all = m.search(&Query { limit: None, ..q.clone() });
        let nested = ef_config::nested_roots(&searched, root);
        if nested.is_empty() {
            total += all.len();
            for &id in all.iter() {
                hits.push(hit(m.path(id), m.kind(id) == ef_index::Kind::Dir));
            }
        } else {
            for &id in &all {
                let p = m.path(id);
                if nested.iter().any(|n| p.starts_with(n)) { continue; }
                total += 1;
                hits.push(hit(p, m.kind(id) == ef_index::Kind::Dir));
            }
        }
    }
    hits.sort_by_cached_key(|h| (ef_index::rank_name(text, h.path.file_name().unwrap_or_default().as_bytes()), h.path.clone()));
    hits.dedup_by(|a, b| a.path == b.path);
    hits.truncate(LIMIT);
    fill_details(&mut hits);
    (total, hits.len())
}

/// crates/ui/src/search.rs `from_index` on this branch: each root yields its best LIMIT
/// ids and a count.
#[cfg(feature = "branch")]
fn from_index(roots: &[(PathBuf, Arc<ef_index::MappedIndex>)], text: &str) -> (usize, usize) {
    use ef_index::Query;
    let searched: Vec<PathBuf> = roots.iter().map(|r| r.0.clone()).collect();
    let mut hits = Vec::new();
    let mut total = 0;
    let q = Query { text, hidden: false, ..Query::new(text) };
    for (root, m) in roots {
        let nested = ef_config::nested_roots(&searched, root);
        let skip: Vec<(u32, u32)> = nested.iter().filter_map(|n| m.lookup(n).map(|id| (id, id + m.descendants(id) as u32))).collect();
        let ids = if skip.is_empty() {
            let (n, ids) = m.search_counted(&Query { limit: Some(LIMIT), ..q.clone() });
            total += n;
            ids
        } else {
            let mut ids = m.search(&q);
            ids.retain(|id| !skip.iter().any(|&(a, b)| (a..=b).contains(id)));
            total += ids.len();
            ids.truncate(LIMIT);
            ids
        };
        hits.extend(ids.into_iter().map(|id| hit(m.path(id), m.kind(id) == ef_index::Kind::Dir)));
    }
    let ranker = ef_index::Ranker::new(text);
    hits.sort_by_cached_key(|h| (ranker.rank(h.path.file_name().unwrap_or_default().as_bytes()), h.path.clone()));
    hits.dedup_by(|a, b| a.path == b.path);
    hits.truncate(LIMIT);
    fill_details(&mut hits);
    (total, hits.len())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("mk") => mk(&args[1], Path::new(&args[2]), args[3].parse().unwrap(), args.iter().any(|a| a == "--empty")),
        Some("op") => op(&args[1..]),
        _ => { eprintln!("usage: efbench mk KIND DIR N [--empty] | efbench op NAME ARGS…"); std::process::exit(2) }
    }
}
