//! The probe cache.
//!
//! Nothing in here is authoritative; it exists so that opening the dashboard
//! paints a full table immediately instead of an empty one, and so a restart
//! can skip working-tree scans for repos that haven't changed. A missing or
//! unreadable cache is a non-event.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use crate::model::RepoStatus;
use crate::paths;

/// Bump when the stored structs change shape in a way that makes old entries
/// misleading rather than merely incomplete.
const CACHE_VERSION: u32 = 1;

#[derive(Debug, Serialize, Deserialize)]
pub struct Cache {
    pub version: u32,
    pub saved_at: i64,
    pub repos: Vec<RepoStatus>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub jj_fetched: HashMap<PathBuf, i64>,
}

impl Default for Cache {
    fn default() -> Self {
        Self {
            version: CACHE_VERSION,
            saved_at: 0,
            repos: Vec::new(),
            jj_fetched: HashMap::new(),
        }
    }
}

fn jj_fetched_store() -> &'static Mutex<HashMap<PathBuf, i64>> {
    static STORE: OnceLock<Mutex<HashMap<PathBuf, i64>>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn load_cache_from(path: &Path) -> Option<Cache> {
    let body = std::fs::read_to_string(path).ok()?;
    match serde_json::from_str::<Cache>(&body) {
        Ok(cache) if cache.version == CACHE_VERSION => Some(cache),
        Ok(_) => {
            tracing::debug!("ignoring cache written by a different version");
            None
        }
        Err(err) => {
            tracing::debug!(%err, "ignoring unreadable cache");
            None
        }
    }
}

fn save_cache_to(path: &Path, cache: &Cache) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("Creating {}", dir.display()))?;
    }
    let body = serde_json::to_string(cache).context("Serializing cache")?;
    // Write via a temp file so an interrupted save can't leave a truncated
    // cache behind.
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, body).with_context(|| format!("Writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("Replacing {}", path.display()))?;
    Ok(())
}

fn merge_fetched(dst: &mut HashMap<PathBuf, i64>, src: &HashMap<PathBuf, i64>) {
    for (repo_id, &at) in src {
        dst.entry(repo_id.clone())
            .and_modify(|prev| *prev = (*prev).max(at))
            .or_insert(at);
    }
}

/// Return the newest recorded drydock fetch timestamp for a canonical jj repo.
pub fn jj_fetched_at(repo_id: &Path) -> Option<i64> {
    let mem = jj_fetched_store()
        .lock()
        .ok()
        .and_then(|m| m.get(repo_id).copied());
    #[cfg(not(test))]
    let disk = paths::cache_file()
        .ok()
        .and_then(|p| load_cache_from(&p))
        .and_then(|c| c.jj_fetched.get(repo_id).copied());
    #[cfg(test)]
    let disk = None;
    [mem, disk].into_iter().flatten().max()
}

/// Record a successful drydock-initiated fetch for a canonical jj repo.
pub fn record_jj_fetched(repo_id: PathBuf, at: i64) {
    if let Ok(mut map) = jj_fetched_store().lock() {
        map.entry(repo_id.clone())
            .and_modify(|prev| *prev = (*prev).max(at))
            .or_insert(at);
    }
    #[cfg(not(test))]
    if let Ok(path) = paths::cache_file() {
        let mut cache = load_cache_from(&path).unwrap_or_default();
        cache
            .jj_fetched
            .entry(repo_id)
            .and_modify(|prev| *prev = (*prev).max(at))
            .or_insert(at);
        let _ = save_cache_to(&path, &cache);
    }
}

/// Load the cache, keyed by repo root for quick lookup during a sweep.
pub fn load() -> HashMap<PathBuf, RepoStatus> {
    let Ok(path) = paths::cache_file() else {
        return HashMap::new();
    };
    let Some(cache) = load_cache_from(&path) else {
        return HashMap::new();
    };
    if !cache.jj_fetched.is_empty() {
        if let Ok(mut map) = jj_fetched_store().lock() {
            merge_fetched(&mut map, &cache.jj_fetched);
        }
    }
    cache
        .repos
        .into_iter()
        .map(|r| (r.root.clone(), r))
        .collect()
}

/// Load the cache, filtering out jj entries when `jj.enabled` is false so
/// toggling the feature flag off immediately restores zero-impact git behavior.
pub fn load_for(cfg: &crate::config::Config) -> HashMap<PathBuf, RepoStatus> {
    filter_compatible(load(), cfg.jj.enabled)
}

/// Drop cached rows incompatible with the current `jj.enabled` setting.
pub(crate) fn filter_compatible(
    mut repos: HashMap<PathBuf, RepoStatus>,
    jj_enabled: bool,
) -> HashMap<PathBuf, RepoStatus> {
    if !jj_enabled {
        repos.retain(|_, r| {
            r.vcs.is_git()
                && r.refs.as_ref().map_or(true, |refs| refs.jj.is_none())
                && r.work_key.as_ref().map_or(true, |k| k.jj.is_none())
        });
    }
    repos
}

pub fn save(repos: &[RepoStatus]) -> Result<()> {
    let path = paths::cache_file()?;
    let mut jj_fetched = HashMap::new();
    #[cfg(not(test))]
    if let Some(existing) = load_cache_from(&path) {
        merge_fetched(&mut jj_fetched, &existing.jj_fetched);
    }
    if let Ok(mem) = jj_fetched_store().lock() {
        merge_fetched(&mut jj_fetched, &mem);
    }
    let cache = Cache {
        version: CACHE_VERSION,
        saved_at: crate::git::now_unix(),
        repos: repos.to_vec(),
        jj_fetched,
    };
    save_cache_to(&path, &cache)
}

pub fn clear() -> Result<()> {
    if let Ok(mut map) = jj_fetched_store().lock() {
        map.clear();
    }
    let path = paths::cache_file()?;
    if path.exists() {
        std::fs::remove_file(&path).with_context(|| format!("Removing {}", path.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::VcsKind;

    #[test]
    fn filter_compatible_drops_jj_entries_when_flag_is_off() {
        let mut map = HashMap::new();
        let git_repo = RepoStatus::new(PathBuf::from("/p/g/git"), "g".into(), "git".into());
        let mut jj_repo = RepoStatus::new(PathBuf::from("/p/g/jj"), "g".into(), "jj".into());
        jj_repo.vcs = VcsKind::Jj;
        map.insert(git_repo.root.clone(), git_repo);
        map.insert(jj_repo.root.clone(), jj_repo);

        let off = filter_compatible(map.clone(), false);
        assert_eq!(off.len(), 1);
        assert!(off.contains_key(std::path::Path::new("/p/g/git")));

        let on = filter_compatible(map, true);
        assert_eq!(on.len(), 2);
    }

    #[test]
    fn jj_fetched_omitted_when_empty_round_trips_and_merges_monotonically() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");

        let empty = Cache::default();
        save_cache_to(&path, &empty).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("jj_fetched"), "{raw}");

        let repo_id = PathBuf::from("/p/g/jj/.jj/repo");
        let mut first = Cache::default();
        first.jj_fetched.insert(repo_id.clone(), 100);
        save_cache_to(&path, &first).unwrap();
        let loaded = load_cache_from(&path).unwrap();
        assert_eq!(loaded.jj_fetched.get(&repo_id), Some(&100));

        let mut older = HashMap::new();
        older.insert(repo_id.clone(), 50);
        let mut newer = HashMap::new();
        newer.insert(repo_id.clone(), 250);
        let mut merged = loaded.jj_fetched;
        merge_fetched(&mut merged, &older);
        assert_eq!(merged.get(&repo_id), Some(&100));
        merge_fetched(&mut merged, &newer);
        assert_eq!(merged.get(&repo_id), Some(&250));
    }
}
