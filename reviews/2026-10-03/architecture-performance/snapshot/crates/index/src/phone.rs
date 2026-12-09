use std::{collections::BTreeMap, io::BufRead, path::PathBuf};
use crate::{KindFilter, Query};

/// URI paths cannot be opened locally; the UI resolves them over the phone link.
pub fn search(q: &Query<'_>) -> Vec<PathBuf> {
    let mut entries = BTreeMap::new();
    let Ok(files) = std::fs::read_dir(ef_config::state_dir().join("phone-index")) else { return Vec::new() };
    for file in files.flatten() {
        if let Ok(file) = std::fs::File::open(file.path()) {
            for line in std::io::BufReader::new(file).lines().map_while(Result::ok) {
                let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) else { continue };
                let (Some(id), Some(path)) = (v["device"].as_str(), v["path"].as_str()) else { continue };
                entries.insert(format!("phone://{id}/{path}"), v["directory"].as_bool().unwrap_or(false));
            }
        }
    }
    let needle = q.text.to_lowercase();
    entries.into_iter().filter(|(path, dir)| {
        let kind = match q.kind { KindFilter::Any => true, KindFilter::Dirs => *dir, KindFilter::Files => !dir };
        kind && path.to_lowercase().contains(&needle) && (q.hidden || !path.split('/').any(|p| p.starts_with('.'))) && q.ext.is_none_or(|ext| path.rsplit('.').next().is_some_and(|e| e.eq_ignore_ascii_case(ext)))
    }).take(q.limit.unwrap_or(usize::MAX)).map(|(p,_)| p.into()).collect()
}
