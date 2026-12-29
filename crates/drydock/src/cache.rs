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
use std::sync::atomic::{AtomicU64, Ordering};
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
}

impl Default for Cache {
    fn default() -> Self {
        Self {
            version: CACHE_VERSION,
            saved_at: 0,
            repos: Vec::new(),
        }
    }
}

struct JjFetchedState {
    loaded: bool,
    map: HashMap<PathBuf, i64>,
}

fn jj_fetched_store() -> &'static Mutex<JjFetchedState> {
    static STORE: OnceLock<Mutex<JjFetchedState>> = OnceLock::new();
    STORE.get_or_init(|| {
        Mutex::new(JjFetchedState {
            loaded: false,
            map: HashMap::new(),
        })
    })
}

fn jj_fetched_io_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn next_tmp_seq() -> u64 {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    SEQ.fetch_add(1, Ordering::Relaxed)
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
    let tmp = path.with_extension(format!(
        "json.{}.{}.tmp",
        std::process::id(),
        next_tmp_seq()
    ));
    std::fs::write(&tmp, body).with_context(|| format!("Writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("Replacing {}", path.display()))?;
    Ok(())
}

fn load_jj_fetched_from(path: &Path) -> HashMap<PathBuf, i64> {
    let Ok(body) = std::fs::read_to_string(path) else {
        return HashMap::new();
    };
    serde_json::from_str::<HashMap<PathBuf, i64>>(&body).unwrap_or_default()
}

fn record_jj_fetched_at(path: &Path, repo_id: PathBuf, at: i64) -> Result<()> {
    let _guard = jj_fetched_io_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut map = load_jj_fetched_from(path);
    map.entry(repo_id)
        .and_modify(|prev| *prev = (*prev).max(at))
        .or_insert(at);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("Creating {}", dir.display()))?;
    }
    let body = serde_json::to_string(&map).context("Serializing jj fetch timestamps")?;
    let tmp = path.with_extension(format!(
        "json.{}.{}.tmp",
        std::process::id(),
        next_tmp_seq()
    ));
    std::fs::write(&tmp, body).with_context(|| format!("Writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("Replacing {}", path.display()))?;
    Ok(())
}

#[cfg(not(test))]
fn merge_fetched(dst: &mut HashMap<PathBuf, i64>, src: &HashMap<PathBuf, i64>) {
    for (repo_id, &at) in src {
        dst.entry(repo_id.clone())
            .and_modify(|prev| *prev = (*prev).max(at))
            .or_insert(at);
    }
}

/// Return the newest recorded fetch timestamp for a canonical jj repo.
///
/// Loads `jj-fetched.json` once per process so fleet sweeps do O(1) lookups
/// instead of re-reading the cache file for every repo.
pub fn jj_fetched_at(repo_id: &Path) -> Option<i64> {
    let mut state = jj_fetched_store().lock().unwrap_or_else(|e| e.into_inner());
    #[cfg(not(test))]
    if !state.loaded {
        if let Ok(path) = paths::jj_fetched_file() {
            let disk = load_jj_fetched_from(&path);
            merge_fetched(&mut state.map, &disk);
        }
        state.loaded = true;
    }
    #[cfg(test)]
    {
        state.loaded = true;
    }
    state.map.get(repo_id).copied()
}

/// Record a successful fetch timestamp for a canonical jj repo.
pub fn record_jj_fetched(repo_id: PathBuf, at: i64) {
    {
        let mut state = jj_fetched_store().lock().unwrap_or_else(|e| e.into_inner());
        state
            .map
            .entry(repo_id.clone())
            .and_modify(|prev| *prev = (*prev).max(at))
            .or_insert(at);
    }
    #[cfg(not(test))]
    if let Ok(path) = paths::jj_fetched_file() {
        if let Err(err) = record_jj_fetched_at(&path, repo_id, at) {
            tracing::debug!(error = %format!("{err:#}"), "could not persist jj fetch timestamp");
        }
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
    let cache = Cache {
        version: CACHE_VERSION,
        saved_at: crate::git::now_unix(),
        repos: repos.to_vec(),
    };
    save_cache_to(&path, &cache)
}

pub fn clear() -> Result<()> {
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
    fn state_json_omits_jj_fetched_and_sidecar_handles_concurrent_writes() {
        let dir = tempfile::tempdir().unwrap();
        let state_path = dir.path().join("state.json");
        save_cache_to(&state_path, &Cache::default()).unwrap();
        let raw = std::fs::read_to_string(&state_path).unwrap();
        assert!(!raw.contains("jj_fetched"), "{raw}");

        let sidecar = dir.path().join("jj-fetched.json");
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let sidecar = sidecar.clone();
                std::thread::spawn(move || {
                    let repo_id = PathBuf::from(format!("/p/g/jj-{i}/.jj/repo"));
                    record_jj_fetched_at(&sidecar, repo_id.clone(), 100 + i).unwrap();
                    // Older timestamp must not regress the stored value.
                    record_jj_fetched_at(&sidecar, repo_id, 50).unwrap();
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }

        let loaded = load_jj_fetched_from(&sidecar);
        assert_eq!(loaded.len(), 8, "{loaded:?}");
        for i in 0..8 {
            let repo_id = PathBuf::from(format!("/p/g/jj-{i}/.jj/repo"));
            assert_eq!(loaded.get(&repo_id), Some(&(100 + i)));
        }
    }
}
