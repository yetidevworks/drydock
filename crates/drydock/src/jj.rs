//! Talking to Jujutsu (`jj`).
//!
//! A repo with `.jj` is read exclusively through `jj`, whether colocated or
//! not. If `jj` is missing, too old, or fails on a repo, callers get an error
//! and never fall back to `git`.

use anyhow::{anyhow, Context, Result};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::process::Command;
use tokio::sync::OnceCell;

use crate::config::{Config, JjSnapshotMode, StatusConfig};
use crate::git;
use crate::model::{
    ChangeKind, ChangedFile, CommitInfo, Head, JjAttention, JjInfo, JjWorkKey, RefsInfo, TagInfo,
    WorkInfo, WorkKey,
};

/// Cap on how long any single `jj` invocation may take.
const JJ_TIMEOUT: Duration = Duration::from_secs(30);

/// Minimum `jj` version supporting `WorkspaceRef.root()` returning `FsPath`
/// with `.absolute()` (0.44.0), `--no-integrate-operation` (0.41.0),
/// `remote_tags()` (0.38.0), and `divergent()` (0.38.0).
const MIN_JJ_VERSION: (u32, u32, u32) = (0, 44, 0);

const ROOT_SHORT_ID: &str = "000000000000";

const HEAD_TEMPLATE: &str = concat!(
    r#"if(self.contained_in("@"), "WC", "P") ++ "\x1f" ++ "#,
    r#"change_id.shortest(8) ++ "\x1f" ++ "#,
    r#"commit_id.short(12) ++ "\x1f" ++ "#,
    r#"committer.timestamp().utc().format("%s") ++ "\x1f" ++ "#,
    r#"author.name() ++ "\x1f" ++ "#,
    r#"description.first_line() ++ "\x1f" ++ "#,
    r#"local_bookmarks.map(|b| b.name()).join("\x1d") ++ "\x1f" ++ "#,
    r#"remote_bookmarks.map(|b| b.name() ++ "@" ++ b.remote()).join("\x1d") ++ "\x1f" ++ "#,
    r#"parents.map(|p| p.commit_id().short(12)).join("\x1d") ++ "\x1f" ++ "#,
    r#"empty ++ "\n""#,
);

const WORK_TEMPLATE: &str = concat!(
    r#"if(self.contained_in("::(remote_bookmarks() | remote_tags())"), "PUSHED", "LOCAL") "#,
    r#"++ "\x1e" ++ "#,
    r#"diff.files().map(|e| e.status_char() ++ "\x1f" ++ e.path().display() ++ "\x1e").join("")"#,
);

/// Published refs predicate for unpushed-commit accounting.
///
/// Colocated repos import Git's flat `refs/tags/*` namespace under `@git`, so
/// tags fetched via `git` or imported by `jj git init --colocate` appear as
/// `remote_tags(remote=exact:"git")`. Non-colocated repos only count real
/// remote bookmarks and remote tags so purely local `jj tag set` never hides
/// unpushed work.
fn published_revset(is_colocated: bool) -> &'static str {
    if is_colocated {
        r#"remote_bookmarks() | remote_tags() | remote_tags(remote=exact:"git")"#
    } else {
        "remote_bookmarks() | remote_tags()"
    }
}

/// Commits reachable from visible heads that no published ref covers,
/// excluding all workspace working copies (`working_copies()`) and empty
/// commits so another workspace's WIP `@` never marks a clean workspace ahead.
fn shared_unpushed_revset(is_colocated: bool) -> String {
    format!(
        "(({})..visible_heads()) ~ working_copies() ~ empty()",
        published_revset(is_colocated)
    )
}

/// Actionable mutable commits: excludes immutable history (such as historical
/// divergence merged into `trunk()` or stranded on untracked remote branches)
/// while using `present(immutable_heads())` so repos with a broken `trunk()`
/// alias do not error.
const ACTIONABLE_MUTABLE_REVSET: &str = "~::present(immutable_heads())";

#[cfg(test)]
#[derive(Clone)]
struct TestJjEnv {
    home: PathBuf,
    xdg_config_home: PathBuf,
    jj_config: PathBuf,
}

#[cfg(test)]
fn test_env_registry() -> &'static std::sync::Mutex<Vec<(PathBuf, TestJjEnv)>> {
    static REG: std::sync::OnceLock<std::sync::Mutex<Vec<(PathBuf, TestJjEnv)>>> =
        std::sync::OnceLock::new();
    REG.get_or_init(|| std::sync::Mutex::new(Vec::new()))
}

#[cfg(test)]
fn lookup_test_env(root: &Path) -> Option<TestJjEnv> {
    let canon = root.canonicalize().ok();
    let reg = test_env_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    reg.iter()
        .rev()
        .find(|(prefix, _)| {
            root.starts_with(prefix) || canon.as_deref().is_some_and(|c| c.starts_with(prefix))
        })
        .map(|(_, env)| env.clone())
}

#[cfg(test)]
fn shared_probe_counts() -> &'static std::sync::Mutex<std::collections::HashMap<PathBuf, usize>> {
    static COUNTS: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<PathBuf, usize>>,
    > = std::sync::OnceLock::new();
    COUNTS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

#[cfg(test)]
fn reset_shared_probe_count(repo_id: &Path) {
    let mut map = shared_probe_counts()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    map.remove(repo_id);
}

#[cfg(test)]
fn get_shared_probe_count(repo_id: &Path) -> usize {
    let map = shared_probe_counts()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    map.get(repo_id).copied().unwrap_or(0)
}

#[cfg(test)]
fn apply_test_env(cmd: &mut Command, root: &Path) {
    if let Some(env) = lookup_test_env(root) {
        cmd.env("HOME", &env.home)
            .env("XDG_CONFIG_HOME", &env.xdg_config_home)
            .env("JJ_CONFIG", &env.jj_config);
    }
}

/// Build a `jj` command with standard non-interactive flags.
///
/// User jj config is intentionally preserved so custom `revset-aliases."trunk()"`
/// definitions continue to work, while disabling settings that break machine
/// parsing, silence diagnostic stderr (`ui.quiet`), or trigger unexpected
/// working-copy updates (`ui.log-word-wrap`, `snapshot.auto-update-stale`, and
/// `templates.log_node` which otherwise evaluates `immutable()` even under
/// `--no-graph`).
fn jj_command_with_node(root: &Path, args: &[&str], log_node: Option<&str>) -> Command {
    let mut cmd = Command::new("jj");
    cmd.current_dir(root).args([
        "--no-pager",
        "--color=never",
        "--config",
        "ui.quiet=false",
        "--config",
        "ui.log-word-wrap=false",
        "--config",
        "snapshot.auto-update-stale=false",
    ]);
    if let Some(node) = log_node {
        cmd.arg("--config")
            .arg(format!("templates.log_node={node}"));
    }
    cmd.args(args)
        .env("LC_ALL", "C")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    #[cfg(test)]
    apply_test_env(&mut cmd, root);
    cmd
}

fn jj_command(root: &Path, args: &[&str]) -> Command {
    jj_command_with_node(root, args, Some(r#""""#))
}

/// Format a concise `jj` failure message with stderr leading so long template
/// arguments never bury the actual cause.
fn format_jj_error(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return "jj command failed with no output".into();
    }
    if let Some(err_line) = trimmed.lines().find(|l| l.starts_with("Error:")) {
        return err_line.to_string();
    }
    trimmed.to_string()
}

async fn run_jj_output(root: &Path, args: &[&str]) -> Result<std::process::Output> {
    let mut cmd = jj_command(root, args);
    tokio::time::timeout(JJ_TIMEOUT, cmd.output())
        .await
        .map_err(|_| anyhow!("jj command timed out"))?
        .context("Running jj")
}

async fn run_jj(root: &Path, args: &[&str]) -> Result<String> {
    let output = run_jj_output(root, args).await?;
    if !output.status.success() {
        return Err(anyhow!("{}", format_jj_error(&output.stderr)));
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

async fn try_jj(root: &Path, args: &[&str]) -> Option<String> {
    run_jj(root, args).await.ok()
}

/// Like [`run_jj`], but stops reading stdout after `cap` bytes and reports
/// whether output was truncated. Truncated output is trimmed back to the last
/// complete line.
async fn run_jj_capped(root: &Path, args: &[&str], cap: usize) -> Result<(String, bool)> {
    use tokio::io::AsyncReadExt;

    let mut cmd = jj_command(root, args);
    cmd.stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().context("Running jj")?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("jj gave no output"))?;

    let mut buf = Vec::new();
    tokio::time::timeout(
        JJ_TIMEOUT,
        (&mut stdout).take(cap as u64 + 1).read_to_end(&mut buf),
    )
    .await
    .map_err(|_| anyhow!("jj command timed out"))?
    .context("Reading jj output")?;

    if buf.len() > cap {
        let _ = child.kill().await;
        buf.truncate(cap);
        if let Some(end) = buf.iter().rposition(|b| *b == b'\n') {
            buf.truncate(end + 1);
        }
        return Ok((String::from_utf8_lossy(&buf).to_string(), true));
    }

    drop(stdout);
    let output = tokio::time::timeout(JJ_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| anyhow!("jj command timed out"))??;
    if !output.status.success() {
        return Err(anyhow!("{}", format_jj_error(&output.stderr)));
    }
    Ok((String::from_utf8_lossy(&buf).to_string(), false))
}

/// Quick remote URL lookup for a jj repository without spawning `jj`.
pub(crate) fn quick_remote_url(root: &Path) -> Option<String> {
    let repo_dir = resolve_repo_dir(root).ok()?;
    let git_dir = resolve_git_dir(&repo_dir)?;
    git::scan_git_config_file(&git_dir.join("config")).remote_url
}

/// Parse a `jj --version` string like `"jj 0.48.0"` or `"jj 0.48.0-dev+abc"`.
pub(crate) fn parse_jj_version(raw: &str) -> Result<(u32, u32, u32)> {
    let token = raw
        .split_whitespace()
        .find(|tok| tok.chars().next().is_some_and(|c| c.is_ascii_digit()))
        .ok_or_else(|| anyhow!("Could not parse jj version from {raw:?}"))?;
    let mut parts = token.split('.');
    let major = parts
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .ok_or_else(|| anyhow!("Invalid jj major version in {raw:?}"))?;
    let minor = parts
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .ok_or_else(|| anyhow!("Invalid jj minor version in {raw:?}"))?;
    let patch_raw = parts.next().unwrap_or("0");
    let patch_digits: String = patch_raw
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    let patch = if patch_digits.is_empty() {
        0
    } else {
        patch_digits
            .parse::<u32>()
            .map_err(|_| anyhow!("Invalid jj patch version in {raw:?}"))?
    };
    Ok((major, minor, patch))
}

/// Verify that `jj` is installed and meets `MIN_JJ_VERSION`.
///
/// Only successes are cached so transient failures or installing `jj` later do
/// not permanently poison the running dashboard.
async fn ensure_available() -> Result<()> {
    static CHECK: OnceCell<()> = OnceCell::const_new();
    CHECK
        .get_or_try_init(|| async {
            let mut cmd = Command::new("jj");
            cmd.arg("--version")
                .env("LC_ALL", "C")
                .stdin(std::process::Stdio::null())
                .kill_on_drop(true);
            let output = tokio::time::timeout(JJ_TIMEOUT, cmd.output())
                .await
                .map_err(|_| anyhow!("jj --version timed out"))?
                .map_err(|err| anyhow!("jj is not available: {err}"))?;
            if !output.status.success() {
                return Err(anyhow!(
                    "jj --version failed: {}",
                    format_jj_error(&output.stderr)
                ));
            }
            let stdout = String::from_utf8_lossy(&output.stdout);
            let ver = parse_jj_version(&stdout)?;
            if ver < MIN_JJ_VERSION {
                return Err(anyhow!(
                    "jj {}.{}.{} is too old (need >= {}.{}.{})",
                    ver.0,
                    ver.1,
                    ver.2,
                    MIN_JJ_VERSION.0,
                    MIN_JJ_VERSION.1,
                    MIN_JJ_VERSION.2
                ));
            }
            Ok(())
        })
        .await?;
    Ok(())
}

/// Whether `name` looks like a real jj operation-head ID file.
///
/// Upstream jj writes hex operation IDs into `.jj/repo/op_heads/heads/` and
/// uses the literal filename `lock` for locking (not `*.lock`).
pub(crate) fn is_op_head_filename(name: &str) -> bool {
    name.len() >= 16 && name.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Resolve the `.jj/repo` directory for a workspace, following the pointer file
/// used by secondary workspaces.
pub(crate) fn resolve_repo_dir(root: &Path) -> Result<PathBuf> {
    let entry = root.join(".jj").join("repo");
    let meta =
        std::fs::metadata(&entry).with_context(|| format!("No .jj/repo at {}", root.display()))?;
    let path = if meta.is_dir() {
        entry
    } else {
        let body = std::fs::read_to_string(&entry)
            .with_context(|| format!("Reading {}", entry.display()))?;
        let trimmed = body.trim();
        if trimmed.is_empty() {
            return Err(anyhow!("{} is empty", entry.display()));
        }
        let target = PathBuf::from(trimmed);
        if target.is_absolute() {
            target
        } else {
            root.join(".jj").join(target)
        }
    };
    Ok(path.canonicalize().unwrap_or(path))
}

/// Return the main workspace root for a secondary jj workspace, or `None` for
/// the primary workspace itself. Zero subprocesses.
pub(crate) fn workspace_origin(root: &Path) -> Option<PathBuf> {
    let entry = root.join(".jj").join("repo");
    let meta = std::fs::metadata(&entry).ok()?;
    if meta.is_dir() {
        return None;
    }
    let repo_dir = resolve_repo_dir(root).ok()?;
    if repo_dir.file_name().is_some_and(|n| n == "repo") {
        let dot_jj = repo_dir.parent()?;
        if dot_jj.file_name().is_some_and(|n| n == ".jj") {
            return dot_jj.parent().map(Path::to_path_buf);
        }
    }
    None
}

/// Convenience helper for checking current op heads without exposing `read_op_heads`.
pub(crate) fn current_op_heads(root: &Path) -> Vec<String> {
    resolve_repo_dir(root)
        .ok()
        .map(|d| read_op_heads(&d))
        .unwrap_or_default()
}

/// Discover a jj repository's workspace family (origin + all sibling workspaces
/// on disk sharing the same canonical `.jj/repo`).
///
/// Uses the async timed `jj` runner and returns `None` on any failure so
/// callers never infer sibling removals from an incomplete fallback list.
pub async fn workspace_family(root: &Path) -> Option<git::Family> {
    let _repo_dir = resolve_repo_dir(root).ok()?;
    ensure_available().await.ok()?;
    let origin = workspace_origin(root)
        .unwrap_or_else(|| root.canonicalize().unwrap_or_else(|_| root.to_path_buf()));

    let stdout = run_jj(
        root,
        &[
            "--ignore-working-copy",
            "workspace",
            "list",
            "-T",
            r#"if(root, root.absolute() ++ "\x1e")"#,
        ],
    )
    .await
    .ok()?;

    let mut members: Vec<PathBuf> = stdout
        .split('\x1e')
        .filter(|s| !s.is_empty())
        .filter_map(|s| {
            let p = PathBuf::from(s);
            p.join(".jj")
                .exists()
                .then(|| p.canonicalize().unwrap_or(p))
        })
        .collect();

    members.retain(|p| *p != origin);
    members.sort();
    members.dedup();
    let mut all = Vec::with_capacity(members.len() + 1);
    if origin.join(".jj").exists() {
        all.push(origin.clone());
    }
    all.extend(members);
    Some(git::Family {
        origin,
        members: all,
    })
}

/// Resolve the underlying git directory pointed to by `.jj/repo/store/git_target`.
pub(crate) fn resolve_git_dir(jj_repo_dir: &Path) -> Option<PathBuf> {
    let store = jj_repo_dir.join("store");
    let body = std::fs::read_to_string(store.join("git_target")).ok()?;
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return None;
    }
    let target = PathBuf::from(trimmed);
    let resolved = if target.is_absolute() {
        target
    } else {
        store.join(target)
    };
    let resolved = resolved.canonicalize().unwrap_or(resolved);
    resolved.is_dir().then_some(resolved)
}

/// Build the cache validity fingerprint for a jj workspace.
///
/// Captures snapshot mode, sorted op head filenames, working-copy checkout and
/// tree_state metadata, colocated `.git/HEAD`, `.git/index`, `.git/packed-refs`,
/// and `.git/refs/{heads,remotes,tags}` mtimes (when present), plus external
/// git exclude-file mtimes.
pub fn work_key(root: &Path, snapshot_mode: JjSnapshotMode) -> WorkKey {
    let repo_dir = resolve_repo_dir(root).ok();
    let op_heads = repo_dir.as_deref().map(read_op_heads).unwrap_or_default();

    let wc_dir = root.join(".jj").join("working_copy");
    let checkout = wc_dir.join("checkout");
    let tree_state = wc_dir.join("tree_state");

    let (
        git_head_mtime,
        git_head_size,
        git_index_mtime,
        git_index_size,
        git_packed_refs_mtime,
        git_packed_refs_size,
        git_refs_mtime,
    ) = if root.join(".git").exists() {
        let git_dir = git::resolve_git_dir(root).ok();
        let common_dir = git_dir.as_deref().map(git::common_git_dir);
        let head = git_dir.as_ref().map(|d| d.join("HEAD"));
        let index = git_dir.as_ref().map(|d| d.join("index"));
        let packed = common_dir.as_ref().map(|d| d.join("packed-refs"));
        let refs_mtime = common_dir
            .as_deref()
            .and_then(newest_git_ref_mtime)
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64);
        (
            head.as_deref().and_then(git::mtime_secs),
            head.as_deref().and_then(git::file_size),
            index.as_deref().and_then(git::mtime_secs),
            index.as_deref().and_then(git::file_size),
            packed.as_deref().and_then(git::mtime_secs),
            packed.as_deref().and_then(git::file_size),
            refs_mtime,
        )
    } else {
        (None, None, None, None, None, None, None)
    };

    let info_exclude_mtime = repo_dir
        .as_deref()
        .and_then(resolve_git_dir)
        .and_then(|git_dir| git::mtime_secs(&git_dir.join("info/exclude")));

    WorkKey {
        head_sha: None,
        index_mtime: None,
        index_size: None,
        info_exclude_mtime,
        global_excludes_mtime: git::global_excludes_file().and_then(git::mtime_secs),
        jj: Some(JjWorkKey {
            snapshot_mode,
            op_heads,
            checkout_mtime: git::mtime_secs(&checkout),
            checkout_size: git::file_size(&checkout),
            tree_state_mtime: git::mtime_secs(&tree_state),
            tree_state_size: git::file_size(&tree_state),
            git_head_mtime,
            git_head_size,
            git_index_mtime,
            git_index_size,
            git_packed_refs_mtime,
            git_packed_refs_size,
            git_refs_mtime,
        }),
    }
}

fn read_op_heads(jj_repo_dir: &Path) -> Vec<String> {
    let heads_dir = jj_repo_dir.join("op_heads").join("heads");
    let Ok(entries) = std::fs::read_dir(heads_dir) else {
        return Vec::new();
    };
    let mut heads: Vec<String> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            is_op_head_filename(&name).then_some(name)
        })
        .collect();
    heads.sort();
    heads
}

fn newest_op_head_mtime(jj_repo_dir: &Path) -> Option<SystemTime> {
    let heads_dir = jj_repo_dir.join("op_heads").join("heads");
    let entries = std::fs::read_dir(heads_dir).ok()?;
    entries
        .flatten()
        .filter(|e| {
            let name = e.file_name();
            name.to_str().is_some_and(is_op_head_filename)
        })
        .filter_map(|e| e.metadata().ok()?.modified().ok())
        .max()
}

fn newest_dir_mtime(dir: &Path) -> Option<SystemTime> {
    let entries = std::fs::read_dir(dir).ok()?;
    let mut newest: Option<SystemTime> = None;
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        let path = entry.path();
        let candidate = if ft.is_dir() {
            newest_dir_mtime(&path)
        } else if ft.is_file() {
            entry.metadata().ok().and_then(|m| m.modified().ok())
        } else {
            None
        };
        if let Some(t) = candidate {
            newest = Some(newest.map_or(t, |cur| cur.max(t)));
        }
    }
    newest
}

fn newest_git_ref_mtime(git_dir: &Path) -> Option<SystemTime> {
    let mut newest: Option<SystemTime> = None;
    for rel in ["HEAD", "packed-refs"] {
        if let Ok(m) = std::fs::metadata(git_dir.join(rel)).and_then(|m| m.modified()) {
            newest = Some(newest.map_or(m, |cur| cur.max(m)));
        }
    }
    for sub in ["refs/heads", "refs/remotes", "refs/tags"] {
        if let Some(t) = newest_dir_mtime(&git_dir.join(sub)) {
            newest = Some(newest.map_or(t, |cur| cur.max(t)));
        }
    }
    newest
}

fn colocated_git_refs_newer_than_op_heads(jj_repo_dir: &Path, git_dir: &Path) -> bool {
    let Some(git_mtime) = newest_git_ref_mtime(git_dir) else {
        return false;
    };
    let Some(op_mtime) = newest_op_head_mtime(jj_repo_dir) else {
        return true;
    };
    git_mtime > op_mtime
}

fn parse_uncommitted_op_id(stderr: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(stderr);
    let mut last: Option<String> = None;
    for line in text.lines() {
        if let Some((_, tail)) = line.split_once("--no-integrate-operation was requested:") {
            let token = tail.trim();
            if !token.is_empty() && token.bytes().all(|b| b.is_ascii_hexdigit()) {
                last = Some(token.to_string());
            }
        }
    }
    last
}

fn escape_jj_string(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

pub(crate) fn tag_revset(pattern: &str) -> String {
    let p = pattern.trim();
    if p.is_empty() || p == "*" {
        "tags()".into()
    } else {
        format!("tags(glob:\"{}\")", escape_jj_string(p))
    }
}

#[derive(Debug, Default)]
struct ParsedCommitRow {
    is_wc: bool,
    change_id: String,
    commit_id: String,
    at: i64,
    author: String,
    subject: String,
    local_bookmarks: Vec<String>,
    remote_bookmarks: Vec<String>,
    parents: Vec<String>,
    empty: bool,
}

fn split_sep(raw: &str, sep: char) -> Vec<String> {
    raw.split(sep)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn parse_head_row(line: &str) -> Option<ParsedCommitRow> {
    let fields: Vec<&str> = line.split('\x1f').collect();
    if fields.len() < 10 {
        return None;
    }
    Some(ParsedCommitRow {
        is_wc: fields[0] == "WC",
        change_id: fields[1].to_string(),
        commit_id: fields[2].to_string(),
        at: fields[3].parse().unwrap_or(0),
        author: fields[4].to_string(),
        subject: fields[5].to_string(),
        local_bookmarks: split_sep(fields[6], '\x1d'),
        remote_bookmarks: split_sep(fields[7], '\x1d'),
        parents: split_sep(fields[8], '\x1d'),
        empty: fields[9].trim() == "true",
    })
}

fn collect_nearby_bookmarks(rows: &[&ParsedCommitRow]) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for row in rows {
        for bm in &row.local_bookmarks {
            if seen.insert(bm.clone()) {
                out.push(bm.clone());
            }
        }
        for rbm in &row.remote_bookmarks {
            if let Some((name, remote)) = rbm.rsplit_once('@') {
                if remote == "git" || name.is_empty() {
                    continue;
                }
                let name = name.to_string();
                if seen.insert(name.clone()) {
                    out.push(name);
                }
            }
        }
    }
    out
}

fn compute_hold_pin(wc: Option<&ParsedCommitRow>) -> Option<String> {
    let wc = wc?;
    let mut parents: Vec<&str> = wc
        .parents
        .iter()
        .map(String::as_str)
        .filter(|id| !id.is_empty() && *id != ROOT_SHORT_ID)
        .collect();
    if parents.is_empty() {
        return None;
    }
    parents.sort_unstable();
    parents.dedup();
    Some(parents.join(","))
}

// ---------------------------------------------------------------------------
// Tier 1: shared repo graph state + per-workspace refs
// ---------------------------------------------------------------------------

/// Summary of what `jj git fetch --all-remotes` changed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JjFetchSummary {
    pub bookmarks_updated: u32,
    pub commits_abandoned: u32,
    pub commits_rebased: u32,
    pub conflicts_introduced: u32,
    pub working_copy_updated: bool,
    pub nothing_changed: bool,
}

impl JjFetchSummary {
    pub fn format_note(&self, slug: &str) -> String {
        let mut parts = Vec::new();
        if self.bookmarks_updated > 0 {
            parts.push(format!(
                "{} bookmark{} updated",
                self.bookmarks_updated,
                if self.bookmarks_updated == 1 { "" } else { "s" }
            ));
        }
        if self.commits_abandoned > 0 {
            parts.push(format!("{} abandoned", self.commits_abandoned));
        }
        if self.commits_rebased > 0 {
            parts.push(format!("{} rebased", self.commits_rebased));
        }
        if self.conflicts_introduced > 0 {
            parts.push(format!(
                "{} new conflict{}",
                self.conflicts_introduced,
                if self.conflicts_introduced == 1 {
                    ""
                } else {
                    "s"
                }
            ));
        }
        if self.working_copy_updated {
            parts.push("working copy updated".to_string());
        }
        if !parts.is_empty() {
            format!("Fetched {slug}: {}", parts.join(", "))
        } else if self.nothing_changed {
            format!("Fetched {slug}: nothing changed")
        } else {
            format!("Fetched {slug}")
        }
    }
}

fn parse_leading_u32(text: &str) -> Option<u32> {
    text.split_whitespace().next()?.parse::<u32>().ok()
}

pub(crate) fn parse_fetch_summary(stdout: &str, stderr: &str) -> JjFetchSummary {
    let mut summary = JjFetchSummary::default();
    for line in stdout.lines().chain(stderr.lines()) {
        let trimmed = line.trim();
        if trimmed.starts_with("bookmark:") {
            summary.bookmarks_updated += 1;
        } else if let Some(rest) = trimmed.strip_prefix("Abandoned ") {
            if let Some(n) = parse_leading_u32(rest) {
                summary.commits_abandoned += n;
            }
        } else if let Some(rest) = trimmed.strip_prefix("Rebased ") {
            if let Some(n) = parse_leading_u32(rest) {
                summary.commits_rebased += n;
            }
        } else if let Some(rest) = trimmed.strip_prefix("New conflicts appeared in ") {
            if let Some(n) = parse_leading_u32(rest) {
                summary.conflicts_introduced += n;
            }
        } else if trimmed.starts_with("Working copy") && trimmed.contains("now at:") {
            summary.working_copy_updated = true;
        } else if trimmed == "Nothing changed." {
            summary.nothing_changed = true;
        }
    }
    summary
}

pub(crate) fn parse_op_log_fetched_at(raw: &str) -> Option<i64> {
    raw.lines()
        .filter_map(|line| {
            let (ts, desc) = line.split_once('\t')?;
            let at = ts.trim().parse::<i64>().ok()?;
            desc.trim()
                .to_ascii_lowercase()
                .starts_with("fetch from ")
                .then_some(at)
        })
        .max()
}

/// Fetch all remotes for a jj repository non-interactively and record the
/// fetch timestamp for lower-bound freshness tracking.
pub async fn fetch(root: &Path, timeout: Duration) -> Result<JjFetchSummary> {
    ensure_available().await?;

    let mut cmd = Command::new("jj");
    cmd.current_dir(root)
        .args([
            "--no-pager",
            "--color=never",
            "--config",
            "ui.quiet=false",
            "git",
            "fetch",
            "--all-remotes",
        ])
        .env("LC_ALL", "C")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "")
        .env("SSH_ASKPASS", "")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    #[cfg(test)]
    apply_test_env(&mut cmd, root);

    let output = tokio::time::timeout(timeout, cmd.output())
        .await
        .map_err(|_| anyhow!("jj git fetch timed out"))?
        .context("Running jj git fetch")?;
    if !output.status.success() {
        return Err(anyhow!("{}", format_jj_error(&output.stderr)));
    }

    if let Ok(repo_id) = resolve_repo_dir(root) {
        crate::cache::record_jj_fetched(repo_id, git::now_unix());
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    Ok(parse_fetch_summary(&stdout, &stderr))
}

/// Repo-wide commit graph state computed once per canonical `.jj/repo` and
/// shared across all sibling workspaces during a sweep.
#[derive(Clone, Debug)]
pub(crate) struct JjSharedRepo {
    pub(crate) repo_id: PathBuf,
    pub(crate) remote_url: Option<String>,
    pub(crate) fetched_at: Option<i64>,
    pub(crate) view_op_id: Option<String>,
    pub(crate) unpushed_commit_ids: HashSet<String>,
    pub(crate) conflicted_commits: u32,
    pub(crate) divergent_changes: u32,
    pub(crate) conflicted_bookmarks: u32,
    pub(crate) all_tags: Vec<TagInfo>,
    pub(crate) newest_tag: Option<TagInfo>,
    pub(crate) newest_tag_orphaned: bool,
}

/// For colocated repos whose git refs are newer than the last jj op head,
/// import them into a single uncommitted op and reuse `--at-op <id>` so
/// AHEAD/BEHIND and history match `FETCH_HEAD` immediately.
async fn resolve_colocated_view_op(
    root: &Path,
    repo_id: &Path,
    git_dir: Option<&Path>,
    snapshot_mode: JjSnapshotMode,
) -> Result<Option<String>> {
    let is_colocated = root.join(".git").exists();
    let should_import_git = is_colocated
        && snapshot_mode != JjSnapshotMode::Off
        && git_dir.is_some_and(|g| colocated_git_refs_newer_than_op_heads(repo_id, g));
    if !should_import_git {
        return Ok(None);
    }
    let output = run_jj_output(
        root,
        &[
            "--no-integrate-operation",
            "--config",
            "signing.behavior=drop",
            "log",
            "--no-graph",
            "-r",
            "@",
            "-T",
            r#""""#,
        ],
    )
    .await?;
    if output.status.success() {
        Ok(parse_uncommitted_op_id(&output.stderr))
    } else if is_stale_working_copy_error(&String::from_utf8_lossy(&output.stderr)) {
        Ok(None)
    } else {
        Err(anyhow!("{}", format_jj_error(&output.stderr)))
    }
}

/// Compute repo-wide state once for a canonical jj repository.
pub(crate) async fn probe_shared_repo(
    representative_root: &Path,
    cfg: &Config,
) -> Result<JjSharedRepo> {
    ensure_available().await?;

    let repo_id = resolve_repo_dir(representative_root)?;
    #[cfg(test)]
    {
        let mut map = shared_probe_counts()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *map.entry(repo_id.clone()).or_insert(0) += 1;
    }

    let is_colocated = representative_root.join(".git").exists();
    let git_dir = resolve_git_dir(&repo_id);
    let remote_url = git_dir
        .as_ref()
        .and_then(|d| git::scan_git_config_file(&d.join("config")).remote_url);
    let git_fetch_head_mtime = git_dir
        .as_ref()
        .and_then(|d| git::mtime_secs(&d.join("FETCH_HEAD")));

    let view_op_id = resolve_colocated_view_op(
        representative_root,
        &repo_id,
        git_dir.as_deref(),
        cfg.jj.snapshot,
    )
    .await?;

    let view_flag: Vec<String> = match &view_op_id {
        Some(op) => vec!["--at-op".into(), op.clone()],
        None => vec!["--ignore-working-copy".into()],
    };
    let with_view = |extra: &[&str]| -> Vec<String> {
        let mut args = view_flag.clone();
        args.extend(extra.iter().map(|s| (*s).to_string()));
        args
    };

    let has_remote = remote_url.is_some();
    let unpushed_revset = shared_unpushed_revset(is_colocated);
    let unpushed_revset_escaped = escape_jj_string(&unpushed_revset);
    let tag_rev = tag_revset(&cfg.release.tag_pattern);
    let tag_pattern = cfg.release.tag_pattern.clone();

    let (unpushed_attn_res, bm_conflict_res, tags_res, op_log_raw) = tokio::join!(
        async {
            if has_remote {
                let revset = format!(
                    "({unpushed_revset}) | (({ACTIONABLE_MUTABLE_REVSET}) & (conflicts() | divergent()))"
                );
                let tpl = format!(
                    r#"if(self.contained_in("{unpushed_revset_escaped}"), "U", "") ++ "\t" ++ if(conflict && self.contained_in("{ACTIONABLE_MUTABLE_REVSET}"), "C", "") ++ "\t" ++ if(divergent && self.contained_in("{ACTIONABLE_MUTABLE_REVSET}"), "D", "") ++ "\t" ++ change_id ++ "\t" ++ commit_id.short(12) ++ "\n""#
                );
                let args = with_view(&["log", "--no-graph", "-r", &revset, "-T", &tpl]);
                let refs: Vec<&str> = args.iter().map(String::as_str).collect();
                run_jj(representative_root, &refs).await
            } else {
                let revset = format!("({ACTIONABLE_MUTABLE_REVSET}) & (conflicts() | divergent())");
                let tpl = r#""\t" ++ if(conflict, "C", "") ++ "\t" ++ if(divergent, "D", "") ++ "\t" ++ change_id ++ "\t" ++ commit_id.short(12) ++ "\n""#;
                let args = with_view(&["log", "--no-graph", "-r", &revset, "-T", tpl]);
                let refs: Vec<&str> = args.iter().map(String::as_str).collect();
                run_jj(representative_root, &refs).await
            }
        },
        async {
            let args = with_view(&[
                "bookmark",
                "list",
                "-T",
                r#"if(conflict, name ++ "\t" ++ remote ++ "\n")"#,
            ]);
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            run_jj(representative_root, &refs).await
        },
        async {
            let tpl = r#"tags.map(|t| t.name() ++ "\t" ++ committer.timestamp().utc().format("%s")).join("\n") ++ "\n""#;
            let args = with_view(&["log", "--no-graph", "-r", &tag_rev, "-T", tpl]);
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            run_jj(representative_root, &refs).await
        },
        async {
            if !has_remote {
                return None;
            }
            try_jj(
                representative_root,
                &[
                    "op",
                    "log",
                    "--ignore-working-copy",
                    "--no-graph",
                    "-n",
                    "200",
                    "-T",
                    r#"time.end().utc().format("%s") ++ "\t" ++ description.first_line() ++ "\n""#,
                ],
            )
            .await
        }
    );

    let op_fetch_at = op_log_raw.as_deref().and_then(parse_op_log_fetched_at);
    let cached_fetch_at = crate::cache::jj_fetched_at(&repo_id);
    if let Some(at) = op_fetch_at {
        if cached_fetch_at.map_or(true, |prev| at > prev) {
            crate::cache::record_jj_fetched(repo_id.clone(), at);
        }
    }
    let fetched_at = [git_fetch_head_mtime, op_fetch_at, cached_fetch_at]
        .into_iter()
        .flatten()
        .max();

    let unpushed_attn_raw = unpushed_attn_res?;
    let bm_conflict_raw = bm_conflict_res?;
    let tags_raw = tags_res?;

    let (unpushed_commit_ids, conflicted_commits, divergent_changes) =
        parse_shared_unpushed_and_attention(&unpushed_attn_raw, has_remote);
    let conflicted_bookmarks = parse_conflicted_bookmarks(&bm_conflict_raw);
    let (all_tags, newest_tag) = parse_all_tags(&tags_raw, &tag_pattern);

    // Check whether the newest tag is orphaned once per canonical repo: no
    // bookmark, remote bookmark, working copy, or descendant commit reaches it.
    let newest_tag_orphaned = if let Some(newest) = &newest_tag {
        let tag_expr = format!("tags(exact:\"{}\")", escape_jj_string(&newest.name));
        let revset = format!(
            "({tag_expr}:: & (bookmarks() | remote_bookmarks() | working_copies())) | ({tag_expr}:: ~ {tag_expr})"
        );
        let args = with_view(&[
            "log",
            "--no-graph",
            "-r",
            &revset,
            "-T",
            r#"commit_id ++ "\n""#,
        ]);
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        match try_jj(representative_root, &refs).await {
            Some(out) => out.trim().is_empty(),
            None => false,
        }
    } else {
        false
    };

    Ok(JjSharedRepo {
        repo_id,
        remote_url,
        fetched_at,
        view_op_id,
        unpushed_commit_ids,
        conflicted_commits,
        divergent_changes,
        conflicted_bookmarks,
        all_tags,
        newest_tag,
        newest_tag_orphaned,
    })
}

/// Probe the per-workspace tier-1 state for a single workspace using shared
/// repo-wide state computed by [`probe_shared_repo`].
pub(crate) async fn probe_workspace_refs(
    root: &Path,
    shared: &JjSharedRepo,
    cfg: &Config,
) -> Result<RefsInfo> {
    let is_colocated = root.join(".git").exists();
    let worktree_of = workspace_origin(root);

    let view_flag: Vec<String> = match &shared.view_op_id {
        Some(op) => vec!["--at-op".into(), op.clone()],
        None => vec!["--ignore-working-copy".into()],
    };
    let with_view = |extra: &[&str]| -> Vec<String> {
        let mut args = view_flag.clone();
        args.extend(extra.iter().map(|s| (*s).to_string()));
        args
    };

    let behind_revset = cfg.jj.behind_revset.trim().to_string();
    let tag_rev = tag_revset(&cfg.release.tag_pattern);
    let tag_pattern = cfg.release.tag_pattern.clone();

    let head_args = with_view(&["log", "--no-graph", "-r", "@ | @-", "-T", HEAD_TEMPLATE]);
    let head_refs: Vec<&str> = head_args.iter().map(String::as_str).collect();
    let head_raw = run_jj(root, &head_refs).await?;

    let rows: Vec<ParsedCommitRow> = head_raw.lines().filter_map(parse_head_row).collect();
    let wc = rows.iter().find(|r| r.is_wc);
    let parents: Vec<&ParsedCommitRow> = rows.iter().filter(|r| !r.is_wc).collect();
    let wc_commit_id = wc.map(|r| r.commit_id.as_str()).unwrap_or("");

    let change_id = wc
        .map(|r| r.change_id.clone())
        .unwrap_or_else(|| "?".into());
    let bookmarks = {
        let wc_bm = wc
            .map(|r| collect_nearby_bookmarks(&[r]))
            .unwrap_or_default();
        if !wc_bm.is_empty() {
            wc_bm
        } else {
            collect_nearby_bookmarks(&parents)
        }
    };
    let head = Head::Jj {
        change_id,
        bookmarks,
    };
    let hold_pin = compute_hold_pin(wc);

    let best_parent = parents
        .iter()
        .copied()
        .filter(|p| p.commit_id != ROOT_SHORT_ID)
        .max_by_key(|p| p.at);

    let last_commit = match (wc, best_parent) {
        (Some(w), Some(p)) if w.empty && w.subject.is_empty() => Some(CommitInfo {
            sha: p.commit_id.clone(),
            at: p.at,
            subject: p.subject.clone(),
            author: p.author.clone(),
        }),
        (Some(w), _) => Some(CommitInfo {
            sha: w.commit_id.clone(),
            at: w.at,
            subject: w.subject.clone(),
            author: w.author.clone(),
        }),
        (None, Some(p)) => Some(CommitInfo {
            sha: p.commit_id.clone(),
            at: p.at,
            subject: p.subject.clone(),
            author: p.author.clone(),
        }),
        (None, None) => None,
    };

    let unpushed = shared
        .unpushed_commit_ids
        .iter()
        .filter(|id| id.as_str() != wc_commit_id)
        .count() as u32;

    let (behind_raw, described_raw) = tokio::join!(
        async {
            if behind_revset.is_empty() {
                return None;
            }
            let revset = format!("(({behind_revset}) ~ root()) | (@..({behind_revset}))");
            let escaped = escape_jj_string(&behind_revset);
            let tpl = format!(r#"if(self.contained_in("@..({escaped})"), "B", "T") ++ "\n""#);
            let args = with_view(&["log", "--no-graph", "-r", &revset, "-T", &tpl]);
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            try_jj(root, &refs).await
        },
        async {
            if shared.all_tags.is_empty() {
                return Ok(String::new());
            }
            let revset = format!("heads(::@ & {tag_rev})");
            let tpl = r#"tags.map(|t| t.name() ++ "\t" ++ committer.timestamp().utc().format("%s")).join("\n") ++ "\n""#;
            let args = with_view(&["log", "--no-graph", "-r", &revset, "-T", tpl]);
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            run_jj(root, &refs).await
        }
    );

    let behind = behind_raw.as_deref().and_then(parse_behind);
    let (_, described_tag) = parse_all_tags(&described_raw?, &tag_pattern);

    // Only evaluate `heads(::@ & <tag_rev>)..@` when a tag is actually reachable:
    // in jj, `empty_set..@` expands to `::@`.
    let (commits_since_tag, since_tag_subjects) = if let Some(tag) = &described_tag {
        let range = format!("(heads(::@ & {tag_rev})..@) ~ empty() ~ merges()");
        let args = with_view(&[
            "log",
            "--no-graph",
            "-r",
            &range,
            "-T",
            r#"description.first_line() ++ "\n""#,
        ]);
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let body = run_jj(root, &refs).await?;
        let lines: Vec<String> = body.lines().map(ToOwned::to_owned).collect();
        let mut count = lines.len() as u32;
        let subjects = lines.into_iter().take(cfg.release.max_subjects).collect();

        // Discounting merges is right for a git-flow back-merge, but a merge
        // that is the only commit after the tag and genuinely changes the tree
        // must still count as needing a release.
        if count == 0 {
            let merge_revset = format!("(heads(::@ & {tag_rev})..@) & merges()");
            let m_args = with_view(&[
                "log",
                "--no-graph",
                "-r",
                &merge_revset,
                "-T",
                r#"commit_id ++ "\n""#,
            ]);
            let m_refs: Vec<&str> = m_args.iter().map(String::as_str).collect();
            let merges_raw = run_jj(root, &m_refs).await?;
            if !merges_raw.trim().is_empty() {
                let tag_expr = format!("tags(exact:\"{}\")", escape_jj_string(&tag.name));
                let d_args = with_view(&["diff", "--from", &tag_expr, "--to", "@", "--summary"]);
                let d_refs: Vec<&str> = d_args.iter().map(String::as_str).collect();
                let diff_raw = run_jj(root, &d_refs).await?;
                if !diff_raw.trim().is_empty() {
                    // Omit `~ empty()` because jj considers a clean merge of
                    // two diverged lines empty even when the combined tree
                    // differs from either tagged parent.
                    let all_range = format!("heads(::@ & {tag_rev})..@");
                    let a_args = with_view(&[
                        "log",
                        "--no-graph",
                        "-r",
                        &all_range,
                        "-T",
                        r#"commit_id ++ "\n""#,
                    ]);
                    let a_refs: Vec<&str> = a_args.iter().map(String::as_str).collect();
                    let all_raw = run_jj(root, &a_refs).await?;
                    count =
                        (all_raw.lines().filter(|l| !l.trim().is_empty()).count() as u32).max(1);
                }
            }
        }
        (Some(count), subjects)
    } else {
        (None, Vec::new())
    };

    let tags_orphaned = described_tag.is_none() && shared.newest_tag_orphaned;

    let mut refs = RefsInfo {
        head,
        branches: Vec::new(),
        last_commit,
        stashes: 0,
        operation: None,
        newest_tag: shared.newest_tag.clone(),
        described_tag,
        commits_since_tag,
        since_tag_subjects,
        tags_orphaned,
        index_mtime: None,
        fetched_at: shared.fetched_at,
        remote_url: shared.remote_url.clone(),
        changelog: None,
        is_bare: false,
        is_shallow: false,
        worktree_of,
        jj: Some(JjInfo {
            hold_pin,
            unpushed,
            behind,
            attention: JjAttention {
                conflicted_commits: shared.conflicted_commits,
                divergent_changes: shared.divergent_changes,
                conflicted_bookmarks: shared.conflicted_bookmarks,
                stale_working_copy: false,
            },
            is_colocated,
            repo_id: shared.repo_id.clone(),
        }),
    };

    if cfg.release.read_changelog {
        refs.changelog = git::read_changelog(root, &refs, &cfg.release);
    }

    Ok(refs)
}

pub async fn probe_refs(root: &Path, cfg: &Config) -> Result<RefsInfo> {
    let shared = probe_shared_repo(root, cfg).await?;
    probe_workspace_refs(root, &shared, cfg).await
}

fn parse_shared_unpushed_and_attention(raw: &str, has_remote: bool) -> (HashSet<String>, u32, u32) {
    let mut unpushed = HashSet::new();
    let mut conflicted_commits = 0u32;
    let mut divergent_ids = HashSet::new();

    for line in raw.lines() {
        let mut fields = line.splitn(5, '\t');
        let u = fields.next().unwrap_or("");
        let c = fields.next().unwrap_or("");
        let d = fields.next().unwrap_or("");
        let change_id = fields.next().unwrap_or("");
        let commit_id = fields.next().unwrap_or("");
        if has_remote && u == "U" && !commit_id.is_empty() {
            unpushed.insert(commit_id.to_string());
        }
        if c == "C" {
            conflicted_commits += 1;
        }
        if d == "D" && !change_id.is_empty() {
            divergent_ids.insert(change_id);
        }
    }
    (unpushed, conflicted_commits, divergent_ids.len() as u32)
}

fn parse_all_tags(raw: &str, pattern: &str) -> (Vec<TagInfo>, Option<TagInfo>) {
    let matcher = git::compile_tag_pattern(pattern);
    let mut all_tags: Vec<TagInfo> = Vec::new();
    let mut seen = HashSet::new();

    for line in raw.lines() {
        let line = line.trim_end();
        if line.is_empty() {
            continue;
        }
        let mut fields = line.splitn(2, '\t');
        let name = fields.next().unwrap_or("");
        let at: i64 = fields.next().unwrap_or("0").parse().unwrap_or(0);
        if name.is_empty() {
            continue;
        }
        if let Some(m) = &matcher {
            if !m.is_match(name) {
                continue;
            }
        }
        if seen.insert(name.to_string()) {
            all_tags.push(TagInfo {
                name: name.to_string(),
                at,
            });
        }
    }

    let newest = all_tags
        .iter()
        .max_by(|a, b| a.at.cmp(&b.at).then_with(|| a.name.cmp(&b.name)))
        .cloned();
    (all_tags, newest)
}

fn parse_behind(raw: &str) -> Option<u32> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        // The behind revset evaluated to empty or only `root()`.
        return None;
    }
    let count = trimmed.lines().filter(|l| l.trim() == "B").count() as u32;
    Some(count)
}

fn parse_conflicted_bookmarks(raw: &str) -> u32 {
    let mut seen = HashSet::new();
    for line in raw.lines() {
        let Some((name, remote)) = line.split_once('\t') else {
            continue;
        };
        if !name.is_empty() {
            seen.insert((name, remote));
        }
    }
    seen.len() as u32
}

// ---------------------------------------------------------------------------
// History & diff quick view
// ---------------------------------------------------------------------------

const ROOT_FULL_ID: &str = "0000000000000000000000000000000000000000";

/// Safe graph node template for `jj log` that emits Unicode glyphs without
/// evaluating `immutable()` directly (so repos with a broken `trunk()` alias
/// still render cleanly).
const HISTORY_LOG_NODE: &str = r#"if(self && current_working_copy, "@", if(self && conflict, "×", if(self && self.contained_in("::present(immutable_heads())"), "◆", "○")))"#;

const HISTORY_LOG_TEMPLATE: &str = concat!(
    r#""\x02" ++ "#,
    r#"commit_id ++ "\x1f" ++ "#,
    r#"change_id.shortest(8) ++ "\x1f" ++ "#,
    r#"author.name() ++ "\x1f" ++ "#,
    r#"author.timestamp().utc().format("%s") ++ "\x1f" ++ "#,
    r#"parents.map(|p| p.commit_id()).join(" ") ++ "\x1f" ++ "#,
    r#"if(current_working_copy, "@", "") ++ "\x1f" ++ "#,
    r#"local_bookmarks.map(|b| b.name()).join("\x1d") ++ "\x1f" ++ "#,
    r#"remote_bookmarks.filter(|b| b.remote() != "git").map(|b| b.name() ++ "@" ++ b.remote()).join("\x1d") ++ "\x1f" ++ "#,
    r#"tags.map(|t| t.name()).join("\x1d") ++ "\x1f" ++ "#,
    r#"description.first_line() ++ "\n""#,
);

const COMMIT_DETAIL_TEMPLATE: &str = concat!(
    r#"commit_id ++ "\x1f" ++ "#,
    r#"change_id.shortest(8) ++ "\x1f" ++ "#,
    r#"parents.map(|p| p.commit_id()).join(" ") ++ "\x1f" ++ "#,
    r#"author.name() ++ "\x1f" ++ "#,
    r#"author.email() ++ "\x1f" ++ "#,
    r#"author.timestamp().local().format("%Y-%m-%d %H:%M") ++ "\x1f" ++ "#,
    r#"author.timestamp().utc().format("%s") ++ "\x1f" ++ "#,
    r#"committer.name() ++ "\x1f" ++ "#,
    r#"committer.email() ++ "\x1f" ++ "#,
    r#"committer.timestamp().local().format("%Y-%m-%d %H:%M") ++ "\x1f" ++ "#,
    r#"if(current_working_copy, "@", "") ++ "\x1f" ++ "#,
    r#"local_bookmarks.map(|b| b.name()).join("\x1d") ++ "\x1f" ++ "#,
    r#"remote_bookmarks.filter(|b| b.remote() != "git").map(|b| b.name() ++ "@" ++ b.remote()).join("\x1d") ++ "\x1f" ++ "#,
    r#"tags.map(|t| t.name()).join("\x1d") ++ "\x1f" ++ "#,
    r#"description ++ "\x1e" ++ "#,
    r#"diff.files().map(|e| e.status_char() ++ "\x1f" ++ e.source().path().display() ++ "\x1f" ++ e.target().path().display() ++ "\x1d").join("") ++ "\x1e" ++ "#,
    r#"diff.stat().files().map(|f| f.path().display() ++ "\x1f" ++ f.lines_added() ++ "\x1f" ++ f.lines_removed() ++ "\x1d").join("")"#,
);

const UNCOMMITTED_DETAIL_TEMPLATE: &str = concat!(
    r#"diff.files().map(|e| e.status_char() ++ "\x1f" ++ e.source().path().display() ++ "\x1f" ++ e.target().path().display() ++ "\x1d").join("") ++ "\x1e" ++ "#,
    r#"diff.stat().files().map(|f| f.path().display() ++ "\x1f" ++ f.lines_added() ++ "\x1f" ++ f.lines_removed() ++ "\x1d").join("")"#,
);

fn parse_jj_commit_refs(
    wc_flag: &str,
    local_bms: &str,
    remote_bms: &str,
    tags: &str,
) -> Vec<crate::commits::RefLabel> {
    use crate::commits::{RefKind, RefLabel};

    let mut out = Vec::new();
    if wc_flag == "@" {
        out.push(RefLabel {
            name: "@".into(),
            kind: RefKind::Head,
        });
    }
    for name in local_bms.split('\x1d').filter(|s| !s.is_empty()) {
        out.push(RefLabel {
            name: name.to_string(),
            kind: RefKind::Local,
        });
    }
    for name in remote_bms.split('\x1d').filter(|s| !s.is_empty()) {
        out.push(RefLabel {
            name: name.to_string(),
            kind: RefKind::Remote,
        });
    }
    for name in tags.split('\x1d').filter(|s| !s.is_empty()) {
        out.push(RefLabel {
            name: name.to_string(),
            kind: RefKind::Tag,
        });
    }
    out
}

fn is_root_id(id: &str) -> bool {
    id == ROOT_FULL_ID || id == ROOT_SHORT_ID || (!id.is_empty() && id.bytes().all(|b| b == b'0'))
}

fn parse_jj_log(raw: &str) -> crate::commits::Log {
    use crate::commits::{Commit, Flow, Log, LogRow, FS, LOG_LIMIT, START};

    let mut log = Log::default();
    for line in raw.lines() {
        let Some((graph, fields)) = line.split_once(START) else {
            let graph = line.trim_end();
            if !graph.is_empty() {
                log.rows.push(LogRow::Graph(graph.to_string()));
            }
            continue;
        };
        if log.commits.len() == LOG_LIMIT {
            log.truncated = true;
            break;
        }
        let f: Vec<&str> = fields.splitn(10, FS).collect();
        if f.len() < 10 {
            continue;
        }
        let non_root_parents = f[4].split_whitespace().filter(|p| !is_root_id(p)).count();
        let subject = if f[9].is_empty() {
            "(no description)".to_string()
        } else {
            f[9].to_string()
        };
        log.rows.push(LogRow::Commit {
            graph: graph.to_string(),
            index: log.commits.len(),
        });
        log.commits.push(Commit {
            sha: f[0].to_string(),
            short: f[1].to_string(),
            author: f[2].to_string(),
            at: f[3].parse().unwrap_or(0),
            merge: non_root_parents > 1,
            refs: parse_jj_commit_refs(f[5], f[6], f[7], f[8]),
            subject,
            flow: Flow::Shared,
        });
    }
    while matches!(log.rows.last(), Some(LogRow::Graph(_))) {
        log.rows.pop();
    }
    log
}

fn parse_jj_file_changes(
    files_raw: &str,
    stats_raw: &str,
    patch: &[crate::commits::PatchLine],
) -> Vec<crate::commits::FileChange> {
    use crate::commits::{FileChange, FileStatus, LineKind, FS};
    use std::collections::HashMap;

    let mut binary_paths: HashSet<&str> = HashSet::new();
    let mut current_file: Option<&str> = None;
    for line in patch {
        match line.kind {
            LineKind::File => current_file = Some(line.text.as_str()),
            LineKind::Note if line.text.starts_with("binary file") => {
                if let Some(p) = current_file {
                    binary_paths.insert(p);
                }
            }
            _ => {}
        }
    }

    let mut stats: HashMap<&str, (u32, u32)> = HashMap::new();
    for rec in stats_raw.split('\x1d') {
        if rec.is_empty() {
            continue;
        }
        let mut parts = rec.splitn(3, FS);
        let Some(path) = parts.next() else {
            continue;
        };
        let added = parts.next().and_then(|s| s.parse::<u32>().ok());
        let removed = parts.next().and_then(|s| s.parse::<u32>().ok());
        if let (Some(a), Some(r)) = (added, removed) {
            stats.insert(path, (a, r));
        }
    }

    let mut out = Vec::new();
    for rec in files_raw.split('\x1d') {
        if rec.is_empty() {
            continue;
        }
        let mut parts = rec.splitn(3, FS);
        let status_ch = parts.next().unwrap_or("M");
        let source = parts.next().unwrap_or("");
        let target = parts.next().unwrap_or("");
        let (status, path, from) = match status_ch {
            "A" => (FileStatus::Added, target.to_string(), None),
            "D" => (FileStatus::Deleted, source.to_string(), None),
            "R" => (
                FileStatus::Renamed,
                target.to_string(),
                Some(source.to_string()),
            ),
            "C" => (
                FileStatus::Copied,
                target.to_string(),
                Some(source.to_string()),
            ),
            _ => (FileStatus::Modified, target.to_string(), None),
        };
        let counts = stats.get(path.as_str()).copied();
        let lines = match counts {
            Some((0, 0)) if binary_paths.contains(path.as_str()) => None,
            other => other,
        };
        out.push(FileChange {
            path,
            from,
            status,
            lines,
        });
    }
    out
}

pub(crate) async fn load_log(
    root: &Path,
    behind_revset: &str,
    snapshot_mode: JjSnapshotMode,
    scope: crate::commits::Scope,
) -> Result<crate::commits::Log> {
    use crate::commits::{Flow, Scope, LOG_LIMIT};

    ensure_available().await?;

    let is_colocated = root.join(".git").exists();
    let repo_id = resolve_repo_dir(root).ok();
    let git_dir = repo_id.as_deref().and_then(resolve_git_dir);
    let view_op_id = match repo_id.as_deref() {
        Some(id) => resolve_colocated_view_op(root, id, git_dir.as_deref(), snapshot_mode).await?,
        None => None,
    };
    let view_flag: Vec<String> = match &view_op_id {
        Some(op) => vec!["--at-op".into(), op.clone()],
        None => vec!["--ignore-working-copy".into()],
    };

    let behind_trimmed = behind_revset.trim();
    let limit = format!("{}", LOG_LIMIT + 1);
    let primary_revset = match scope {
        Scope::All => "all() ~ root()".to_string(),
        Scope::Branch => {
            if behind_trimmed.is_empty() {
                "(::@ | mutable()) ~ root()".to_string()
            } else {
                format!("(::@ | ::present({behind_trimmed}) | mutable()) ~ root()")
            }
        }
    };

    let run_graph = |revset: String| {
        let limit = limit.clone();
        let view_flag = view_flag.clone();
        async move {
            let mut args: Vec<String> = vec!["log".into()];
            args.extend(view_flag);
            args.extend([
                "-n".into(),
                limit,
                "-r".into(),
                revset,
                "-T".into(),
                HISTORY_LOG_TEMPLATE.into(),
            ]);
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            let mut cmd = jj_command_with_node(root, &refs, Some(HISTORY_LOG_NODE));
            let output = tokio::time::timeout(JJ_TIMEOUT, cmd.output())
                .await
                .map_err(|_| anyhow!("jj command timed out"))?
                .context("Running jj")?;
            if !output.status.success() {
                return Err(anyhow!("{}", format_jj_error(&output.stderr)));
            }
            Ok(String::from_utf8_lossy(&output.stdout).to_string())
        }
    };

    let has_remote = quick_remote_url(root).is_some();
    let flow_limit = (LOG_LIMIT + 1).to_string();
    let unpushed_revset = shared_unpushed_revset(is_colocated);

    let (raw_res, unpushed_raw, incoming_raw) = tokio::join!(
        async {
            match run_graph(primary_revset).await {
                Ok(out) => Ok(out),
                Err(err) if scope == Scope::Branch && !behind_trimmed.is_empty() => {
                    tracing::debug!(error = %err, "retrying jj history log without behind_revset");
                    run_graph("(::@ | mutable()) ~ root()".to_string()).await
                }
                Err(err) => Err(err),
            }
        },
        async {
            if !has_remote {
                return None;
            }
            let mut args = view_flag.clone();
            args.extend([
                "log".into(),
                "--no-graph".into(),
                "-n".into(),
                flow_limit.clone(),
                "-r".into(),
                unpushed_revset.clone(),
                "-T".into(),
                r#"commit_id ++ "\n""#.into(),
            ]);
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            try_jj(root, &refs).await
        },
        async {
            if behind_trimmed.is_empty() {
                return None;
            }
            let revset = format!("(@..present({behind_trimmed})) ~ root()");
            let mut args = view_flag.clone();
            args.extend([
                "log".into(),
                "--no-graph".into(),
                "-n".into(),
                flow_limit.clone(),
                "-r".into(),
                revset,
                "-T".into(),
                r#"commit_id ++ "\n""#.into(),
            ]);
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            try_jj(root, &refs).await
        }
    );

    let mut log = parse_jj_log(&raw_res?);
    let unpushed: HashSet<String> = unpushed_raw
        .map(|s| s.lines().map(|l| l.trim().to_string()).collect())
        .unwrap_or_default();
    let incoming: HashSet<String> = incoming_raw
        .map(|s| s.lines().map(|l| l.trim().to_string()).collect())
        .unwrap_or_default();

    for commit in &mut log.commits {
        commit.flow = if unpushed.contains(&commit.sha) {
            Flow::Unpushed
        } else if incoming.contains(&commit.sha) {
            Flow::Incoming
        } else {
            Flow::Shared
        };
    }

    Ok(log)
}

pub(crate) async fn load_commit(root: &Path, commit_id: &str) -> Result<crate::commits::Changes> {
    use crate::commits::{Changes, Header, DIFF_CAP, FS, RS};

    ensure_available().await?;

    let detail_args = [
        "--ignore-working-copy",
        "log",
        "--no-graph",
        "-r",
        commit_id,
        "-T",
        COMMIT_DETAIL_TEMPLATE,
    ];
    let patch_args = ["--ignore-working-copy", "diff", "-r", commit_id, "--git"];
    let (detail_res, patch_res) = tokio::join!(
        run_jj(root, &detail_args),
        run_jj_capped(root, &patch_args, DIFF_CAP),
    );

    let detail_raw = detail_res?;
    let (patch_raw, truncated) = patch_res?;
    let patch = crate::commits::parse_patch(&patch_raw);

    let mut sections = detail_raw.splitn(3, RS);
    let header_raw = sections.next().unwrap_or("");
    let files_raw = sections.next().unwrap_or("");
    let stats_raw = sections.next().unwrap_or("");

    let f: Vec<&str> = header_raw.splitn(15, FS).collect();
    let header = (f.len() >= 15).then(|| Header {
        sha: format!("{}  ·  change {}", f[0], f[1]),
        parents: f[2]
            .split_whitespace()
            .filter(|p| !is_root_id(p))
            .map(str::to_string)
            .collect(),
        author: f[3].to_string(),
        author_email: f[4].to_string(),
        author_date: f[5].to_string(),
        author_at: f[6].parse().unwrap_or(0),
        committer: f[7].to_string(),
        committer_email: f[8].to_string(),
        committer_date: f[9].to_string(),
        refs: parse_jj_commit_refs(f[10], f[11], f[12], f[13]),
        message: f[14].trim_end().to_string(),
    });

    let files = parse_jj_file_changes(files_raw, stats_raw, &patch);
    Ok(Changes {
        header,
        files,
        patch,
        truncated,
    })
}

pub(crate) async fn load_uncommitted(
    root: &Path,
    snapshot_mode: JjSnapshotMode,
) -> Result<crate::commits::Changes> {
    use crate::commits::{Changes, DIFF_CAP, RS};

    ensure_available().await?;

    let detail_args: Vec<&str> = match snapshot_mode {
        JjSnapshotMode::Unrecorded => vec![
            "--no-integrate-operation",
            "--config",
            "signing.behavior=drop",
            "log",
            "--no-graph",
            "-r",
            "@",
            "-T",
            UNCOMMITTED_DETAIL_TEMPLATE,
        ],
        JjSnapshotMode::Record => vec![
            "log",
            "--no-graph",
            "-r",
            "@",
            "-T",
            UNCOMMITTED_DETAIL_TEMPLATE,
        ],
        JjSnapshotMode::Off => vec![
            "--ignore-working-copy",
            "log",
            "--no-graph",
            "-r",
            "@",
            "-T",
            UNCOMMITTED_DETAIL_TEMPLATE,
        ],
    };

    let output = run_jj_output(root, &detail_args).await?;
    let (detail_raw, op_id) = if output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let op = (snapshot_mode == JjSnapshotMode::Unrecorded)
            .then(|| parse_uncommitted_op_id(&output.stderr))
            .flatten();
        (stdout, op)
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if snapshot_mode != JjSnapshotMode::Off && is_stale_working_copy_error(&stderr) {
            let fallback = run_jj(
                root,
                &[
                    "--ignore-working-copy",
                    "log",
                    "--no-graph",
                    "-r",
                    "@",
                    "-T",
                    UNCOMMITTED_DETAIL_TEMPLATE,
                ],
            )
            .await?;
            (fallback, None)
        } else {
            return Err(anyhow!("{}", format_jj_error(&output.stderr)));
        }
    };

    let diff_args: Vec<String> = match op_id {
        Some(op) => vec![
            "--at-op".into(),
            op,
            "diff".into(),
            "-r".into(),
            "@".into(),
            "--git".into(),
        ],
        None => vec![
            "--ignore-working-copy".into(),
            "diff".into(),
            "-r".into(),
            "@".into(),
            "--git".into(),
        ],
    };
    let diff_refs: Vec<&str> = diff_args.iter().map(String::as_str).collect();
    let (patch_raw, truncated) = run_jj_capped(root, &diff_refs, DIFF_CAP).await?;
    let patch = crate::commits::parse_patch(&patch_raw);

    let mut sections = detail_raw.splitn(2, RS);
    let files_raw = sections.next().unwrap_or("");
    let stats_raw = sections.next().unwrap_or("");
    let files = parse_jj_file_changes(files_raw, stats_raw, &patch);

    Ok(Changes {
        header: None,
        files,
        patch,
        truncated,
    })
}

// ---------------------------------------------------------------------------
// Tier 2: working-copy snapshot and structured diff.files() output
// ---------------------------------------------------------------------------

fn is_stale_working_copy_error(stderr: &str) -> bool {
    stderr
        .to_ascii_lowercase()
        .contains("working copy is stale")
}

/// Probe `@`'s working-copy state according to `snapshot_mode`.
///
/// Returns `(work, stale_working_copy)`.
pub async fn probe_work(
    root: &Path,
    status_cfg: &StatusConfig,
    snapshot_mode: JjSnapshotMode,
) -> Result<(WorkInfo, bool)> {
    ensure_available().await?;

    let args: Vec<&str> = match snapshot_mode {
        JjSnapshotMode::Unrecorded => vec![
            "--no-integrate-operation",
            "--config",
            "signing.behavior=drop",
            "log",
            "--no-graph",
            "-r",
            "@",
            "-T",
            WORK_TEMPLATE,
        ],
        JjSnapshotMode::Record => vec!["log", "--no-graph", "-r", "@", "-T", WORK_TEMPLATE],
        JjSnapshotMode::Off => vec![
            "--ignore-working-copy",
            "log",
            "--no-graph",
            "-r",
            "@",
            "-T",
            WORK_TEMPLATE,
        ],
    };

    let output = run_jj_output(root, &args).await?;
    let (stdout, stale) = if output.status.success() {
        (String::from_utf8_lossy(&output.stdout).to_string(), false)
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if snapshot_mode != JjSnapshotMode::Off && is_stale_working_copy_error(&stderr) {
            let fallback = run_jj(
                root,
                &[
                    "--ignore-working-copy",
                    "log",
                    "--no-graph",
                    "-r",
                    "@",
                    "-T",
                    WORK_TEMPLATE,
                ],
            )
            .await?;
            (fallback, true)
        } else {
            return Err(anyhow!("{}", format_jj_error(&output.stderr)));
        }
    };

    let mut work = parse_work_output(&stdout, status_cfg);
    stat_changed_files(root, &mut work);
    Ok((work, stale))
}

fn parse_work_output(raw: &str, status_cfg: &StatusConfig) -> WorkInfo {
    let mut info = WorkInfo {
        staged: 0,
        unstaged: 0,
        untracked: 0,
        conflicts: 0,
        newest_mtime: None,
        files: Vec::new(),
        truncated: false,
    };

    let mut records = raw.split('\x1e');
    let Some(first) = records.next() else {
        return info;
    };
    if first.trim() == "PUSHED" {
        return info;
    }

    for record in records {
        if record.is_empty() {
            continue;
        }
        let Some((code_str, path)) = record.split_once('\x1f') else {
            continue;
        };
        let Some(code) = code_str.chars().next() else {
            continue;
        };
        if path.is_empty() {
            continue;
        }
        let kind = match code {
            'A' => {
                info.staged += 1;
                ChangeKind::Staged
            }
            'M' | 'D' | 'R' | 'C' => {
                info.unstaged += 1;
                ChangeKind::Unstaged
            }
            _ => continue,
        };
        if info.files.len() < status_cfg.max_files {
            info.files.push(ChangedFile {
                path: path.to_string(),
                code: code.to_string(),
                kind,
                mtime: None,
            });
        } else {
            info.truncated = true;
        }
    }
    info
}

fn stat_changed_files(root: &Path, info: &mut WorkInfo) {
    let mut newest: Option<i64> = None;
    for file in info.files.iter_mut() {
        let path = root.join(file.path.trim_end_matches('/'));
        if let Some(m) = git::mtime_secs(&path) {
            file.mtime = Some(m);
            newest = Some(newest.map_or(m, |n: i64| n.max(m)));
        }
    }
    info.newest_mtime = newest;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_env(dir: &Path, extra_config: &str) -> TestJjEnv {
        let home = dir.join("home");
        let xdg = dir.join("xdg");
        let jj_config = dir.join("jj-config.toml");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&xdg).unwrap();
        std::fs::write(&jj_config, extra_config).unwrap();
        TestJjEnv {
            home,
            xdg_config_home: xdg,
            jj_config,
        }
    }

    struct TestEnvGuard(PathBuf);
    impl Drop for TestEnvGuard {
        fn drop(&mut self) {
            let mut reg = test_env_registry()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = reg.iter().rposition(|(p, _)| p == &self.0) {
                reg.remove(pos);
            }
        }
    }

    async fn with_test_env<F, Fut, T>(env: &TestJjEnv, f: F) -> T
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = T>,
    {
        let root = env.home.parent().unwrap().to_path_buf();
        let prefix = root.canonicalize().unwrap_or(root);
        {
            let mut reg = test_env_registry()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            reg.push((prefix.clone(), env.clone()));
        }
        let _guard = TestEnvGuard(prefix);
        f().await
    }

    fn jj_cfg(root: &Path, snapshot: JjSnapshotMode) -> Config {
        let mut cfg = Config {
            roots: vec![root.to_string_lossy().to_string()],
            ..Config::default()
        };
        cfg.jj.enabled = true;
        cfg.jj.snapshot = snapshot;
        cfg
    }

    fn run_jj_test(cwd: &Path, env: &TestJjEnv, args: &[&str]) -> String {
        let out = std::process::Command::new("jj")
            .current_dir(cwd)
            .args(["--no-pager", "--color=never"])
            .args([
                "--config",
                "user.name=t",
                "--config",
                "user.email=t@e",
                "--config",
                "signing.behavior=drop",
            ])
            .args(args)
            .env("HOME", &env.home)
            .env("XDG_CONFIG_HOME", &env.xdg_config_home)
            .env("JJ_CONFIG", &env.jj_config)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "jj {args:?} failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).to_string()
    }

    fn run_git_test(cwd: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .current_dir(cwd)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@e")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@e")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn parses_jj_versions_against_min_floor() {
        assert_eq!(MIN_JJ_VERSION, (0, 44, 0));
        assert_eq!(parse_jj_version("jj 0.48.0\n").unwrap(), (0, 48, 0));
        assert_eq!(
            parse_jj_version("jj 0.44.0-dev+abc123").unwrap(),
            (0, 44, 0)
        );
        assert!(parse_jj_version("jj 0.43.9").unwrap() < MIN_JJ_VERSION);
        assert!(parse_jj_version("jj 0.44.0").unwrap() >= MIN_JJ_VERSION);
        assert!(parse_jj_version("not a version").is_err());
    }

    #[test]
    fn parse_uncommitted_op_id_picks_last_op_after_git_import() {
        let stderr = b"Snapshot operation left uncommitted because --no-integrate-operation was requested: ee05e5f4ffdf\n\
Operation left uncommitted because --no-integrate-operation was requested: 611287c7bf4b\n\
Done importing changes from the underlying Git repo.\n";
        assert_eq!(
            parse_uncommitted_op_id(stderr).as_deref(),
            Some("611287c7bf4b")
        );
    }

    #[test]
    fn op_head_filename_rejects_literal_lock_and_non_hex() {
        assert!(!is_op_head_filename("lock"));
        assert!(!is_op_head_filename("abc123.lock"));
        assert!(!is_op_head_filename(".hidden"));
        assert!(!is_op_head_filename("short"));
        assert!(is_op_head_filename("0123456789abcdef"));
        assert!(is_op_head_filename("c933636bfd6634664ba98caef5ef73d6"));
    }

    #[test]
    fn parse_work_output_handles_structured_special_paths() {
        let raw = "LOCAL\x1eA\x1f\"quoted\".txt\x1eA\x1fa {x => y} b.txt\x1eR\x1fsub/b2.txt\x1eM\x1fwith space.txt\x1e";
        let work = parse_work_output(raw, &StatusConfig::default());
        assert_eq!(work.staged, 2);
        assert_eq!(work.unstaged, 2);
        assert_eq!(
            work.files
                .iter()
                .map(|f| f.path.as_str())
                .collect::<Vec<_>>(),
            vec![
                "\"quoted\".txt",
                "a {x => y} b.txt",
                "sub/b2.txt",
                "with space.txt"
            ]
        );

        let pushed = parse_work_output("PUSHED\x1eM\x1fa.txt\x1e", &StatusConfig::default());
        assert!(!pushed.is_dirty());
    }

    #[test]
    fn tag_revset_handles_wildcards_and_escaping() {
        assert_eq!(tag_revset(""), "tags()");
        assert_eq!(tag_revset("*"), "tags()");
        assert_eq!(tag_revset("*[0-9]*"), "tags(glob:\"*[0-9]*\")");
        assert_eq!(tag_revset("v\"1\\2"), "tags(glob:\"v\\\"1\\\\2\")");
    }

    #[test]
    fn parse_tags_filters_non_matching_tags_on_same_commit() {
        let raw = "latest\t200\nv1.2.3\t200\nv1.0.0\t100\n";
        let (all, newest) = parse_all_tags(raw, "*[0-9]*");
        assert_eq!(all.len(), 2);
        assert_eq!(newest.as_ref().map(|t| t.name.as_str()), Some("v1.2.3"));
    }

    #[test]
    fn parse_unpushed_deduplicates_divergent_change_ids() {
        let raw = "U\t\tD\tabcd\tc1\nU\tC\tD\tabcd\tc2\n\t\tD\tefgh\tc3\n";
        let (unpushed, conflicted, divergent) = parse_shared_unpushed_and_attention(raw, true);
        assert_eq!(unpushed.len(), 2);
        assert!(unpushed.contains("c1"));
        assert!(unpushed.contains("c2"));
        assert_eq!(conflicted, 1);
        assert_eq!(divergent, 2);

        let (unpushed_no_remote, _, _) = parse_shared_unpushed_and_attention(raw, false);
        assert!(unpushed_no_remote.is_empty());
    }

    #[test]
    fn parse_behind_treats_empty_as_unknown() {
        assert_eq!(parse_behind(""), None);
        assert_eq!(parse_behind("   \n"), None);
        assert_eq!(parse_behind("T\n"), Some(0));
        assert_eq!(parse_behind("T\nB\nB\n"), Some(2));
    }

    #[test]
    fn resolves_colocated_and_non_colocated_git_targets() {
        let dir = tempfile::tempdir().unwrap();
        let env = test_env(dir.path(), "");

        let co = dir.path().join("co");
        std::fs::create_dir_all(&co).unwrap();
        run_jj_test(&co, &env, &["git", "init", "--colocate"]);
        let co_repo = resolve_repo_dir(&co).unwrap();
        assert_eq!(
            resolve_git_dir(&co_repo).unwrap(),
            co.join(".git").canonicalize().unwrap()
        );

        let nc = dir.path().join("nc");
        std::fs::create_dir_all(&nc).unwrap();
        run_jj_test(&nc, &env, &["git", "init", "--no-colocate"]);
        let nc_repo = resolve_repo_dir(&nc).unwrap();
        assert_eq!(
            resolve_git_dir(&nc_repo).unwrap(),
            nc_repo.join("store/git").canonicalize().unwrap()
        );
    }

    #[tokio::test]
    async fn flag_off_ignores_non_colocated_and_keeps_colocated_as_git() {
        let dir = tempfile::tempdir().unwrap();
        let env = test_env(dir.path(), "");
        let co = dir.path().join("g").join("co");
        let nc = dir.path().join("g").join("nc");
        std::fs::create_dir_all(&co).unwrap();
        std::fs::create_dir_all(&nc).unwrap();
        run_jj_test(&co, &env, &["git", "init", "--colocate"]);
        std::fs::write(co.join("a.txt"), "hi\n").unwrap();
        run_jj_test(&co, &env, &["describe", "-m", "init"]);
        run_jj_test(&nc, &env, &["git", "init", "--no-colocate"]);

        // Default config has jj.enabled = false.
        let cfg = Config {
            roots: vec![dir.path().to_string_lossy().to_string()],
            ..Config::default()
        };
        assert!(!cfg.jj.enabled);
        let (found, _) = crate::discover::discover(&cfg).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "co");
        assert_eq!(found[0].vcs, crate::model::VcsKind::Git);

        let status =
            crate::probe::probe_one(&found[0], &cfg, None, crate::probe::Tier::Full, true).await;
        assert_eq!(status.vcs, crate::model::VcsKind::Git);
        let json = crate::report::detail_json(&status, 1_000).unwrap();
        assert!(!json.contains("\"vcs\""), "{json}");
        assert!(!json.contains("\"jj\""), "{json}");

        // With jj.enabled = true, both are discovered as VcsKind::Jj.
        let enabled_cfg = jj_cfg(dir.path(), JjSnapshotMode::Unrecorded);
        let (found_on, _) = crate::discover::discover(&enabled_cfg).unwrap();
        assert_eq!(found_on.len(), 2);
        assert!(found_on.iter().all(|d| d.vcs == crate::model::VcsKind::Jj));
    }

    #[tokio::test]
    async fn probes_clean_dirty_rename_pushed_at_unpushed_behind_and_tags() {
        let dir = tempfile::tempdir().unwrap();
        let env = test_env(dir.path(), "");
        with_test_env(&env, || async {
            let remote = dir.path().join("remote.git");
            std::fs::create_dir_all(&remote).unwrap();
            run_git_test(&remote, &["init", "--bare", "-b", "main"]);

            // Colocated repo with remote.
            let co = dir.path().join("g").join("co");
            std::fs::create_dir_all(&co).unwrap();
            run_jj_test(&co, &env, &["git", "init", "--colocate"]);
            run_git_test(&co, &["remote", "add", "origin", remote.to_str().unwrap()]);
            std::fs::write(co.join("a.txt"), "v1\n").unwrap();
            std::fs::create_dir_all(co.join("sub")).unwrap();
            std::fs::write(co.join("sub/b.txt"), "line1\nline2\nline3\n").unwrap();
            run_jj_test(&co, &env, &["describe", "-m", "init"]);
            run_jj_test(&co, &env, &["bookmark", "create", "main", "-r", "@"]);
            run_jj_test(&co, &env, &["git", "push", "--bookmark", "main"]);
            run_jj_test(&co, &env, &["tag", "set", "v1.0.0", "-r", "main"]);
            run_jj_test(&co, &env, &["tag", "set", "latest", "-r", "main"]);

            let cfg = jj_cfg(dir.path(), JjSnapshotMode::Unrecorded);
            let (found, _) = crate::discover::discover(&cfg).unwrap();
            let co_disc = found.iter().find(|d| d.name == "co").unwrap();

            // Clean repo with pushed main -> clean, unpushed 0, behind Some(0), tag v1.0.0.
            let clean =
                crate::probe::probe_one(co_disc, &cfg, None, crate::probe::Tier::Full, true).await;
            assert!(clean.error.is_none(), "{:?}", clean.error);
            assert_eq!(clean.state_label(), "clean");
            assert_eq!(clean.unpushed_total(), 0);
            assert_eq!(
                clean.refs.as_ref().unwrap().jj.as_ref().unwrap().behind,
                Some(0)
            );
            assert_eq!(
                clean
                    .refs
                    .as_ref()
                    .unwrap()
                    .described_tag
                    .as_ref()
                    .map(|t| t.name.as_str()),
                Some("v1.0.0")
            );
            assert_eq!(clean.commits_since_tag(), 0);
            assert_eq!(crate::column::Column::Behind.cell(&clean, 0, false), "·");

            // Pushed @ on a mutable feature bookmark with file changes reads clean!
            run_jj_test(&co, &env, &["new", "main", "-m", "feat"]);
            std::fs::write(co.join("feat.txt"), "pushed\n").unwrap();
            run_jj_test(&co, &env, &["bookmark", "create", "feat", "-r", "@"]);
            run_jj_test(&co, &env, &["git", "push", "--bookmark", "feat"]);
            run_jj_test(&co, &env, &["edit", "feat"]);
            let pushed_wc =
                crate::probe::probe_one(co_disc, &cfg, None, crate::probe::Tier::Full, true).await;
            assert_eq!(pushed_wc.state_label(), "clean");
            assert_eq!(pushed_wc.dirty_total(), 0);
            assert_eq!(pushed_wc.commits_since_tag(), 1);

            // Editing @ makes it dirty; special filenames & renames keep exact paths.
            std::fs::write(co.join("feat.txt"), "edited\n").unwrap();
            std::fs::write(co.join("\"quoted\".txt"), "q\n").unwrap();
            std::fs::write(co.join("a {x => y} b.txt"), "br\n").unwrap();
            std::fs::rename(co.join("sub/b.txt"), co.join("sub/b2.txt")).unwrap();
            let dirty =
                crate::probe::probe_one(co_disc, &cfg, None, crate::probe::Tier::Full, true).await;
            assert_eq!(dirty.state_label(), "dirty");
            let work = dirty.work.as_ref().unwrap();
            assert!(work.is_dirty());
            assert!(work.newest_mtime.is_some());
            assert!(work.files.iter().any(|f| f.path == "sub/b2.txt"));
            assert!(work.files.iter().any(|f| f.path == "\"quoted\".txt"));
            assert!(work.files.iter().any(|f| f.path == "a {x => y} b.txt"));

            // Non-colocated repo with no remote -> behind is None (`?`).
            let nc = dir.path().join("g").join("nc");
            std::fs::create_dir_all(&nc).unwrap();
            run_jj_test(&nc, &env, &["git", "init", "--no-colocate"]);
            let (found2, _) = crate::discover::discover(&cfg).unwrap();
            let nc_disc = found2.iter().find(|d| d.name == "nc").unwrap();
            let nc_status =
                crate::probe::probe_one(nc_disc, &cfg, None, crate::probe::Tier::Full, true).await;
            assert_eq!(
                nc_status.refs.as_ref().unwrap().jj.as_ref().unwrap().behind,
                None
            );
            assert_eq!(
                crate::column::Column::Behind.cell(&nc_status, 0, false),
                "?"
            );

            // Second clone pushes via plain git -> plain `git fetch` in colocated repo
            // MUST be reflected immediately in probe_refs without running `jj st`!
            let other = dir.path().join("other");
            run_git_test(
                dir.path(),
                &["clone", remote.to_str().unwrap(), other.to_str().unwrap()],
            );
            std::fs::write(other.join("up.txt"), "up\n").unwrap();
            run_git_test(&other, &["add", "up.txt"]);
            run_git_test(&other, &["commit", "-m", "upstream commit"]);
            run_git_test(&other, &["push", "origin", "main"]);
            let key_before_fetch = work_key(&co, JjSnapshotMode::Unrecorded);
            std::thread::sleep(Duration::from_millis(20));
            run_git_test(&co, &["fetch", "origin"]);
            assert_ne!(
                newest_git_ref_mtime(&co.join(".git")),
                newest_op_head_mtime(&resolve_repo_dir(&co).unwrap())
            );
            let _ = key_before_fetch;

            let behind =
                crate::probe::probe_one(co_disc, &cfg, None, crate::probe::Tier::Full, true).await;
            assert_eq!(
                behind.refs.as_ref().unwrap().jj.as_ref().unwrap().behind,
                Some(1)
            );
            assert_eq!(crate::column::Column::Behind.cell(&behind, 0, false), "1");

            // Exact unpushed count: edited `feat` (rewritten after push) + `local work`,
            // excluding empty `@`.
            run_jj_test(&co, &env, &["new", "feat", "-m", "local work"]);
            std::fs::write(co.join("local.txt"), "x\n").unwrap();
            run_jj_test(&co, &env, &["new"]);
            let unpushed =
                crate::probe::probe_one(co_disc, &cfg, None, crate::probe::Tier::Full, true).await;
            assert_eq!(unpushed.unpushed_total(), 2);
            assert!(!unpushed.other_branches_unpushed());
            assert_eq!(crate::column::Column::Ahead.cell(&unpushed, 0, false), "2");

            // Hold pins to @- so editing @ keeps the hold active, and `jj new` lifts it.
            let pin_before = unpushed.hold_pin_sha().unwrap().to_string();
            let mut held = unpushed.clone();
            held.hold = Some(crate::hold::Hold {
                sha: pin_before.clone(),
                branch: None,
                tag: Some("v1.0.0".into()),
                at: 1_000,
                note: None,
            });
            std::fs::write(co.join("wc_edit.txt"), "edit in @\n").unwrap();
            let after_edit =
                crate::probe::probe_one(co_disc, &cfg, Some(&held), crate::probe::Tier::Full, true)
                    .await;
            let mut after_edit_held = after_edit.clone();
            after_edit_held.hold = held.hold.clone();
            assert!(after_edit_held.hold_active());

            run_jj_test(&co, &env, &["new"]);
            let after_new =
                crate::probe::probe_one(co_disc, &cfg, Some(&held), crate::probe::Tier::Full, true)
                    .await;
            let mut after_new_held = after_new.clone();
            after_new_held.hold = held.hold.clone();
            assert!(!after_new_held.hold_active());

            // Stage-1 fetch_all skips colocated jj repos.
            let report = crate::probe::fetch_all(std::sync::Arc::new(cfg), vec![co.clone()]).await;
            assert_eq!(report.attempted, 0);
        })
        .await;
    }

    #[tokio::test]
    async fn attention_states_stay_separate_from_work_counts() {
        let dir = tempfile::tempdir().unwrap();
        let env = test_env(dir.path(), "");
        with_test_env(&env, || async {
            let cfg = jj_cfg(dir.path(), JjSnapshotMode::Unrecorded);

            // 1. Conflicted commit (working copy clean).
            let conflict_repo = dir.path().join("g").join("conflict");
            std::fs::create_dir_all(&conflict_repo).unwrap();
            run_jj_test(&conflict_repo, &env, &["git", "init", "--no-colocate"]);
            std::fs::write(conflict_repo.join("f.txt"), "base\n").unwrap();
            run_jj_test(&conflict_repo, &env, &["describe", "-m", "base"]);
            run_jj_test(&conflict_repo, &env, &["new", "-m", "left"]);
            std::fs::write(conflict_repo.join("f.txt"), "left\n").unwrap();
            run_jj_test(&conflict_repo, &env, &["new", "@-", "-m", "right"]);
            std::fs::write(conflict_repo.join("f.txt"), "right\n").unwrap();
            run_jj_test(
                &conflict_repo,
                &env,
                &["rebase", "-s", "@", "-d", "description(substring:\"left\")"],
            );
            run_jj_test(&conflict_repo, &env, &["new"]);

            // 2. Divergent change via documented `--at-op`.
            let div_repo = dir.path().join("g").join("div");
            std::fs::create_dir_all(&div_repo).unwrap();
            run_jj_test(&div_repo, &env, &["git", "init", "--no-colocate"]);
            std::fs::write(div_repo.join("a.txt"), "1\n").unwrap();
            run_jj_test(&div_repo, &env, &["describe", "-m", "base"]);
            let op = run_jj_test(
                &div_repo,
                &env,
                &["op", "log", "--no-graph", "-n", "1", "-T", "id"],
            )
            .trim()
            .to_string();
            run_jj_test(&div_repo, &env, &["describe", "-m", "branch A"]);
            run_jj_test(
                &div_repo,
                &env,
                &["--at-op", &op, "describe", "-m", "branch B"],
            );
            run_jj_test(&div_repo, &env, &["new", "root()"]);

            // 3. Stale working copy via plain git commit in a colocated repo.
            let stale_repo = dir.path().join("g").join("stale");
            std::fs::create_dir_all(&stale_repo).unwrap();
            run_jj_test(&stale_repo, &env, &["git", "init", "--colocate"]);
            std::fs::write(stale_repo.join("a.txt"), "1\n").unwrap();
            run_jj_test(&stale_repo, &env, &["describe", "-m", "init"]);
            std::fs::write(stale_repo.join("b.txt"), "2\n").unwrap();
            run_git_test(&stale_repo, &["add", "b.txt"]);
            run_git_test(&stale_repo, &["commit", "-m", "git commit"]);

            // 4. Conflicted bookmark via concurrent remote push + local move.
            let remote = dir.path().join("bm_remote.git");
            std::fs::create_dir_all(&remote).unwrap();
            run_git_test(&remote, &["init", "--bare", "-b", "main"]);
            let bm_repo = dir.path().join("g").join("bm");
            std::fs::create_dir_all(&bm_repo).unwrap();
            run_jj_test(&bm_repo, &env, &["git", "init", "--colocate"]);
            run_git_test(
                &bm_repo,
                &["remote", "add", "origin", remote.to_str().unwrap()],
            );
            std::fs::write(bm_repo.join("a.txt"), "1\n").unwrap();
            run_jj_test(&bm_repo, &env, &["describe", "-m", "init"]);
            run_jj_test(&bm_repo, &env, &["bookmark", "create", "main", "-r", "@"]);
            run_jj_test(&bm_repo, &env, &["git", "push", "--bookmark", "main"]);
            let bm_other = dir.path().join("bm_other");
            run_jj_test(
                dir.path(),
                &env,
                &[
                    "git",
                    "clone",
                    remote.to_str().unwrap(),
                    bm_other.to_str().unwrap(),
                ],
            );
            run_jj_test(&bm_other, &env, &["new", "main@origin", "-m", "remote"]);
            std::fs::write(bm_other.join("r.txt"), "r\n").unwrap();
            run_jj_test(&bm_other, &env, &["bookmark", "set", "main", "-r", "@"]);
            run_jj_test(&bm_other, &env, &["git", "push", "--bookmark", "main"]);
            run_jj_test(&bm_repo, &env, &["new", "-m", "local"]);
            std::fs::write(bm_repo.join("l.txt"), "l\n").unwrap();
            run_jj_test(&bm_repo, &env, &["bookmark", "set", "main", "-r", "@"]);
            run_jj_test(&bm_repo, &env, &["git", "fetch", "--all-remotes"]);

            let (found, _) = crate::discover::discover(&cfg).unwrap();
            let find = |n: &str| found.iter().find(|d| d.name == n).unwrap();

            let c_status = crate::probe::probe_one(
                find("conflict"),
                &cfg,
                None,
                crate::probe::Tier::Full,
                true,
            )
            .await;
            assert!(
                c_status
                    .refs
                    .as_ref()
                    .unwrap()
                    .jj
                    .as_ref()
                    .unwrap()
                    .attention
                    .conflicted_commits
                    > 0
            );
            assert_eq!(c_status.state_label(), "conflict");
            assert_eq!(c_status.work.as_ref().unwrap().conflicts, 0);
            assert!(crate::filter::Filter::Conflicted.matches(&c_status));

            let d_status =
                crate::probe::probe_one(find("div"), &cfg, None, crate::probe::Tier::Full, true)
                    .await;
            assert_eq!(
                d_status
                    .refs
                    .as_ref()
                    .unwrap()
                    .jj
                    .as_ref()
                    .unwrap()
                    .attention
                    .divergent_changes,
                1
            );
            assert_eq!(d_status.state_label(), "divergent");
            assert_eq!(d_status.work.as_ref().unwrap().total(), 0);
            assert!(crate::filter::Filter::Conflicted.matches(&d_status));

            let s_status =
                crate::probe::probe_one(find("stale"), &cfg, None, crate::probe::Tier::Full, true)
                    .await;
            assert!(
                s_status
                    .refs
                    .as_ref()
                    .unwrap()
                    .jj
                    .as_ref()
                    .unwrap()
                    .attention
                    .stale_working_copy
            );
            assert_eq!(s_status.state_label(), "stale wc");
            assert!(crate::filter::Filter::Conflicted.matches(&s_status));
            assert!(crate::report::detail(&s_status, 1_000).contains("jj workspace update-stale"));

            // Fast probe (`Tier::Refs`) must preserve stale_working_copy even on key mismatch.
            let fast_stale = crate::probe::probe_one(
                find("stale"),
                &cfg,
                Some(&s_status),
                crate::probe::Tier::Refs,
                true,
            )
            .await;
            assert_eq!(fast_stale.state_label(), "stale wc");

            let bm_status =
                crate::probe::probe_one(find("bm"), &cfg, None, crate::probe::Tier::Full, true)
                    .await;
            assert!(
                bm_status
                    .refs
                    .as_ref()
                    .unwrap()
                    .jj
                    .as_ref()
                    .unwrap()
                    .attention
                    .conflicted_bookmarks
                    > 0
            );
            assert_eq!(bm_status.state_label(), "conflict");
            assert_eq!(bm_status.work.as_ref().unwrap().conflicts, 0);
        })
        .await;
    }

    #[tokio::test]
    async fn user_config_overrides_and_failed_secondary_queries() {
        let dir = tempfile::tempdir().unwrap();
        let hostile_cfg = r#"
[ui]
log-word-wrap = true
[snapshot]
auto-update-stale = true
[revset-aliases]
"trunk()" = "nonexistent@origin"
"#;
        let env = test_env(dir.path(), hostile_cfg);
        with_test_env(&env, || async {
            let repo = dir.path().join("g").join("merry_like");
            std::fs::create_dir_all(&repo).unwrap();
            run_jj_test(&repo, &env, &["git", "init", "--colocate"]);
            std::fs::write(repo.join("a.txt"), "1\n").unwrap();
            run_jj_test(&repo, &env, &["describe", "-m", "init"]);
            // Make working copy stale to test auto-update-stale override.
            std::fs::write(repo.join("b.txt"), "2\n").unwrap();
            run_git_test(&repo, &["add", "b.txt"]);
            run_git_test(&repo, &["commit", "-m", "git commit"]);

            let cfg = jj_cfg(dir.path(), JjSnapshotMode::Unrecorded);
            let (found, _) = crate::discover::discover(&cfg).unwrap();
            let status =
                crate::probe::probe_one(&found[0], &cfg, None, crate::probe::Tier::Full, true)
                    .await;
            assert!(status.error.is_none(), "{:?}", status.error);
            assert_eq!(status.state_label(), "stale wc");
            assert_ne!(status.branch_label(), "?");
            assert_eq!(
                status.refs.as_ref().unwrap().jj.as_ref().unwrap().behind,
                None
            );
        })
        .await;

        // A failing secondary query (broken `divergent()`) must error, never read `clean`.
        let bad_dir = tempfile::tempdir().unwrap();
        let bad_env = test_env(
            bad_dir.path(),
            "[revset-aliases]\n\"divergent()\" = \"nonexistent_rev_for_test\"\n",
        );
        with_test_env(&bad_env, || async {
            let repo = bad_dir.path().join("g").join("bad_query");
            std::fs::create_dir_all(&repo).unwrap();
            run_jj_test(&repo, &bad_env, &["git", "init", "--no-colocate"]);
            let cfg = jj_cfg(bad_dir.path(), JjSnapshotMode::Unrecorded);
            let (found, _) = crate::discover::discover(&cfg).unwrap();
            let status =
                crate::probe::probe_one(&found[0], &cfg, None, crate::probe::Tier::Full, true)
                    .await;
            assert_eq!(status.state_label(), "error");
            assert!(status.error.is_some());
        })
        .await;
    }

    #[tokio::test]
    async fn snapshot_modes_cache_key_and_no_git_fallback_on_error() {
        let dir = tempfile::tempdir().unwrap();
        let env = test_env(dir.path(), "");
        with_test_env(&env, || async {
            let repo = dir.path().join("g").join("r");
            std::fs::create_dir_all(&repo).unwrap();
            run_jj_test(&repo, &env, &["git", "init", "--colocate"]);
            std::fs::write(repo.join("a.txt"), "1\n").unwrap();

            let heads_before = read_op_heads(&resolve_repo_dir(&repo).unwrap());

            // Changing snapshot mode changes work_key.
            assert_ne!(
                work_key(&repo, JjSnapshotMode::Off),
                work_key(&repo, JjSnapshotMode::Unrecorded)
            );
            assert_ne!(
                work_key(&repo, JjSnapshotMode::Unrecorded),
                work_key(&repo, JjSnapshotMode::Record)
            );

            // Off mode does not snapshot unsaved edits.
            let off_cfg = jj_cfg(dir.path(), JjSnapshotMode::Off);
            let (off_work, off_stale) = probe_work(&repo, &off_cfg.status, JjSnapshotMode::Off)
                .await
                .unwrap();
            assert!(!off_stale);
            assert_eq!(off_work.total(), 0);
            assert_eq!(
                read_op_heads(&resolve_repo_dir(&repo).unwrap()),
                heads_before
            );

            // Unrecorded mode sees edits without changing op_heads.
            let (unrec_work, unrec_stale) =
                probe_work(&repo, &off_cfg.status, JjSnapshotMode::Unrecorded)
                    .await
                    .unwrap();
            assert!(!unrec_stale);
            assert_eq!(unrec_work.total(), 1);
            assert_eq!(
                read_op_heads(&resolve_repo_dir(&repo).unwrap()),
                heads_before
            );

            // Record mode snapshots and advances op_heads, changing work_key.
            let key_before = work_key(&repo, JjSnapshotMode::Record);
            let (rec_work, rec_stale) = probe_work(&repo, &off_cfg.status, JjSnapshotMode::Record)
                .await
                .unwrap();
            assert!(!rec_stale);
            assert_eq!(rec_work.total(), 1);
            assert_ne!(
                read_op_heads(&resolve_repo_dir(&repo).unwrap()),
                heads_before
            );
            assert_ne!(work_key(&repo, JjSnapshotMode::Record), key_before);

            // Corrupt `.jj/repo` in a colocated repo -> error row, never falls back to git.
            let broken = dir.path().join("g").join("broken");
            std::fs::create_dir_all(&broken).unwrap();
            run_jj_test(&broken, &env, &["git", "init", "--colocate"]);
            std::fs::remove_dir_all(broken.join(".jj/repo")).unwrap();
            let on_cfg = jj_cfg(dir.path(), JjSnapshotMode::Unrecorded);
            let (found, _) = crate::discover::discover(&on_cfg).unwrap();
            let broken_disc = found.iter().find(|d| d.name == "broken").unwrap();
            assert_eq!(broken_disc.vcs, crate::model::VcsKind::Jj);
            let broken_status =
                crate::probe::probe_one(broken_disc, &on_cfg, None, crate::probe::Tier::Full, true)
                    .await;
            assert_eq!(broken_status.state_label(), "error");
            assert!(broken_status.error.is_some());
        })
        .await;
    }

    #[tokio::test]
    async fn git_imported_tag_on_unmerged_branch_is_not_counted_unpushed() {
        let dir = tempfile::tempdir().unwrap();
        let env = test_env(dir.path(), "");
        with_test_env(&env, || async {
            let remote = dir.path().join("remote.git");
            std::fs::create_dir_all(&remote).unwrap();
            run_git_test(&remote, &["init", "--bare", "-b", "main"]);

            // Colocated repo with remote `main` and a Git-imported tag on an unmerged side branch.
            let co = dir.path().join("g").join("co");
            std::fs::create_dir_all(&co).unwrap();
            run_jj_test(&co, &env, &["git", "init", "--colocate"]);
            run_git_test(&co, &["remote", "add", "origin", remote.to_str().unwrap()]);
            std::fs::write(co.join("a.txt"), "v1\n").unwrap();
            run_jj_test(&co, &env, &["describe", "-m", "init"]);
            run_jj_test(&co, &env, &["bookmark", "create", "main", "-r", "@"]);
            run_jj_test(&co, &env, &["git", "push", "--bookmark", "main"]);

            // Create an unmerged commit and tag it via `git tag` (no `@origin` remote tag exists).
            run_jj_test(&co, &env, &["new", "main", "-m", "side work"]);
            std::fs::write(co.join("side.txt"), "tagged\n").unwrap();
            let side_sha = run_jj_test(
                &co,
                &env,
                &["log", "--no-graph", "-r", "@", "-T", "commit_id"],
            )
            .trim()
            .to_string();
            run_git_test(
                &co,
                &["tag", "-a", "build-1323", "-m", "ci build", &side_sha],
            );
            run_jj_test(&co, &env, &["git", "import"]);
            run_jj_test(&co, &env, &["new", "main"]);

            let cfg = jj_cfg(dir.path(), JjSnapshotMode::Unrecorded);
            let (found, _) = crate::discover::discover(&cfg).unwrap();
            let status =
                crate::probe::probe_one(&found[0], &cfg, None, crate::probe::Tier::Full, true)
                    .await;
            assert!(status.error.is_none(), "{:?}", status.error);
            assert_eq!(status.unpushed_total(), 0);
            assert_eq!(status.state_label(), "clean");
        })
        .await;
    }

    #[tokio::test]
    async fn immutable_historical_divergence_is_not_flagged() {
        let dir = tempfile::tempdir().unwrap();
        let env = test_env(dir.path(), "");
        with_test_env(&env, || async {
            let remote = dir.path().join("remote.git");
            std::fs::create_dir_all(&remote).unwrap();
            run_git_test(&remote, &["init", "--bare", "-b", "main"]);

            // Both divergent copies merged into pushed `main@origin` -> immutable, not flagged.
            let repo = dir.path().join("g").join("hist");
            std::fs::create_dir_all(&repo).unwrap();
            run_jj_test(&repo, &env, &["git", "init", "--colocate"]);
            run_git_test(
                &repo,
                &["remote", "add", "origin", remote.to_str().unwrap()],
            );
            std::fs::write(repo.join("a.txt"), "1\n").unwrap();
            run_jj_test(&repo, &env, &["describe", "-m", "base"]);
            let op = run_jj_test(
                &repo,
                &env,
                &["op", "log", "--no-graph", "-n", "1", "-T", "id"],
            )
            .trim()
            .to_string();
            run_jj_test(&repo, &env, &["describe", "-m", "branch A"]);
            run_jj_test(&repo, &env, &["--at-op", &op, "describe", "-m", "branch B"]);
            let div_ids: Vec<String> = run_jj_test(
                &repo,
                &env,
                &[
                    "log",
                    "--no-graph",
                    "-r",
                    "divergent()",
                    "-T",
                    r#"commit_id ++ "\n""#,
                ],
            )
            .lines()
            .map(ToOwned::to_owned)
            .collect();
            assert_eq!(div_ids.len(), 2);
            run_jj_test(
                &repo,
                &env,
                &["new", &div_ids[0], &div_ids[1], "-m", "merge"],
            );
            run_jj_test(&repo, &env, &["bookmark", "create", "main", "-r", "@"]);
            run_jj_test(&repo, &env, &["git", "push", "--bookmark", "main"]);

            let cfg = jj_cfg(dir.path(), JjSnapshotMode::Unrecorded);
            let (found, _) = crate::discover::discover(&cfg).unwrap();
            let hist_disc = found.iter().find(|d| d.name == "hist").unwrap();
            let clean =
                crate::probe::probe_one(hist_disc, &cfg, None, crate::probe::Tier::Full, true)
                    .await;
            assert!(clean.error.is_none(), "{:?}", clean.error);
            assert_eq!(
                clean
                    .refs
                    .as_ref()
                    .unwrap()
                    .jj
                    .as_ref()
                    .unwrap()
                    .attention
                    .divergent_changes,
                0
            );
            assert_eq!(clean.state_label(), "clean");

            // One immutable copy (`main@origin`) + one local mutable duplicate -> flagged.
            let mixed = dir.path().join("g").join("mixed");
            let mixed_remote = dir.path().join("mixed_remote.git");
            std::fs::create_dir_all(&mixed_remote).unwrap();
            run_git_test(&mixed_remote, &["init", "--bare", "-b", "main"]);
            std::fs::create_dir_all(&mixed).unwrap();
            run_jj_test(&mixed, &env, &["git", "init", "--colocate"]);
            run_git_test(
                &mixed,
                &["remote", "add", "origin", mixed_remote.to_str().unwrap()],
            );
            std::fs::write(mixed.join("a.txt"), "1\n").unwrap();
            run_jj_test(&mixed, &env, &["describe", "-m", "base"]);
            let mixed_op = run_jj_test(
                &mixed,
                &env,
                &["op", "log", "--no-graph", "-n", "1", "-T", "id"],
            )
            .trim()
            .to_string();
            run_jj_test(&mixed, &env, &["describe", "-m", "pushed copy"]);
            run_jj_test(&mixed, &env, &["bookmark", "create", "main", "-r", "@"]);
            run_jj_test(&mixed, &env, &["git", "push", "--bookmark", "main"]);
            run_jj_test(
                &mixed,
                &env,
                &[
                    "--at-op",
                    &mixed_op,
                    "describe",
                    "--ignore-immutable",
                    "-m",
                    "local copy",
                ],
            );

            let (found2, _) = crate::discover::discover(&cfg).unwrap();
            let mixed_disc = found2.iter().find(|d| d.name == "mixed").unwrap();
            let flagged =
                crate::probe::probe_one(mixed_disc, &cfg, None, crate::probe::Tier::Full, true)
                    .await;
            assert!(flagged.error.is_none(), "{:?}", flagged.error);
            assert_eq!(
                flagged
                    .refs
                    .as_ref()
                    .unwrap()
                    .jj
                    .as_ref()
                    .unwrap()
                    .attention
                    .divergent_changes,
                1
            );
            assert_eq!(flagged.state_label(), "divergent");
        })
        .await;
    }

    #[tokio::test]
    async fn multi_workspace_family_and_shared_graph_probing() {
        let dir = tempfile::tempdir().unwrap();
        let env = test_env(dir.path(), "");
        with_test_env(&env, || async {
            let remote = dir.path().join("remote.git");
            std::fs::create_dir_all(&remote).unwrap();
            run_git_test(&remote, &["init", "--bare", "-b", "main"]);

            let main = dir.path().join("g").join("main");
            let ws2 = dir.path().join("g").join("ws2");
            std::fs::create_dir_all(&main).unwrap();
            run_jj_test(&main, &env, &["git", "init", "--no-colocate"]);
            run_jj_test(
                &main,
                &env,
                &["git", "remote", "add", "origin", remote.to_str().unwrap()],
            );
            std::fs::write(main.join("a.txt"), "v1\n").unwrap();
            run_jj_test(&main, &env, &["describe", "-m", "init"]);
            run_jj_test(&main, &env, &["bookmark", "create", "main", "-r", "@"]);
            run_jj_test(&main, &env, &["git", "push", "--bookmark", "main"]);

            run_jj_test(&main, &env, &["workspace", "add", ws2.to_str().unwrap()]);
            // Give ws2 an unsaved edit while main stays clean.
            std::fs::write(ws2.join("ws2.txt"), "work\n").unwrap();

            let main_c = main.canonicalize().unwrap();
            let ws2_c = ws2.canonicalize().unwrap();
            let repo_id = resolve_repo_dir(&main_c).unwrap();
            reset_shared_probe_count(&repo_id);

            assert_eq!(workspace_origin(&main_c), None);
            assert_eq!(workspace_origin(&ws2_c), Some(main_c.clone()));

            let fam_from_main = workspace_family(&main_c).await.unwrap();
            let fam_from_ws2 = workspace_family(&ws2_c).await.unwrap();
            assert_eq!(fam_from_main, fam_from_ws2);
            assert_eq!(fam_from_main.origin, main_c);
            assert_eq!(fam_from_main.members, vec![main_c.clone(), ws2_c.clone()]);

            let cfg = std::sync::Arc::new(jj_cfg(dir.path(), JjSnapshotMode::Unrecorded));
            let (found, _) = crate::discover::discover(&cfg).unwrap();
            assert_eq!(found.len(), 2);

            let mut timings = crate::probe::Timings::default();
            let statuses = crate::probe::sweep_repos(
                cfg.clone(),
                found,
                std::collections::HashMap::new(),
                std::sync::Arc::new(crate::hold::Holds::default()),
                crate::probe::Tier::Full,
                &None,
                &mut timings,
            )
            .await;
            assert_eq!(statuses.len(), 2);
            // Actually verify sweep_repos ran probe_shared_repo once across both workspaces.
            assert_eq!(get_shared_probe_count(&repo_id), 1);

            let main_st = statuses.iter().find(|s| s.root == main_c).unwrap();
            let ws2_st = statuses.iter().find(|s| s.root == ws2_c).unwrap();
            assert_eq!(main_st.display_name(), "main");
            assert_eq!(ws2_st.display_name(), "main ↳ ws2");
            assert_eq!(main_st.state_label(), "clean");
            assert_eq!(ws2_st.state_label(), "dirty");
            // ws2's WIP @ must NOT count as main's AHEAD.
            assert_eq!(main_st.unpushed_total(), 0);
            assert_eq!(
                main_st.refs.as_ref().unwrap().jj.as_ref().unwrap().repo_id,
                ws2_st.refs.as_ref().unwrap().jj.as_ref().unwrap().repo_id
            );

            // Forgetting ws2 drops it from workspace_family.
            run_jj_test(&main, &env, &["workspace", "forget", "ws2"]);
            let after = workspace_family(&main_c).await.unwrap();
            assert_eq!(after.members, vec![main_c]);
        })
        .await;
    }

    #[tokio::test]
    async fn release_parity_back_merge_tree_diff_multi_tags_off_branch_orphaned_and_changelog() {
        let dir = tempfile::tempdir().unwrap();
        let env = test_env(dir.path(), "");
        with_test_env(&env, || async {
            let cfg = jj_cfg(dir.path(), JjSnapshotMode::Unrecorded);

            // 1. Git-flow back-merge (empty tree diff after tag) -> Released (0).
            let bm = dir.path().join("g").join("backmerge");
            std::fs::create_dir_all(&bm).unwrap();
            run_jj_test(&bm, &env, &["git", "init", "--no-colocate"]);
            std::fs::write(bm.join("a.txt"), "a\n").unwrap();
            run_jj_test(&bm, &env, &["describe", "-m", "initial"]);
            run_jj_test(&bm, &env, &["new", "-m", "the work"]);
            std::fs::write(bm.join("b.txt"), "b\n").unwrap();
            run_jj_test(&bm, &env, &["bookmark", "create", "develop", "-r", "@"]);
            // Merge into main-line and tag v1.0.0.
            run_jj_test(
                &bm,
                &env,
                &["new", "develop-", "develop", "-m", "release v1.0.0"],
            );
            run_jj_test(&bm, &env, &["tag", "set", "v1.0.0", "-r", "@"]);
            // Back-merge tag into develop with identical tree.
            run_jj_test(
                &bm,
                &env,
                &[
                    "new",
                    "develop",
                    "tags(exact:\"v1.0.0\")",
                    "-m",
                    "back-merge",
                ],
            );

            // 2. Merge changing the tree -> NeedsRelease (> 0).
            let mt = dir.path().join("g").join("mergetree");
            std::fs::create_dir_all(&mt).unwrap();
            run_jj_test(&mt, &env, &["git", "init", "--no-colocate"]);
            std::fs::write(mt.join("a.txt"), "a\n").unwrap();
            run_jj_test(&mt, &env, &["describe", "-m", "initial"]);
            run_jj_test(&mt, &env, &["tag", "set", "v1.0.0", "-r", "@"]);
            run_jj_test(
                &mt,
                &env,
                &["new", "tags(exact:\"v1.0.0\")", "-m", "hotfix"],
            );
            std::fs::write(mt.join("fix.txt"), "fix\n").unwrap();
            run_jj_test(&mt, &env, &["bookmark", "create", "hotfix", "-r", "@"]);
            // Merge commit itself carries the combined tree difference vs v1.0.0.
            run_jj_test(
                &mt,
                &env,
                &[
                    "new",
                    "tags(exact:\"v1.0.0\")",
                    "hotfix",
                    "-m",
                    "merge hotfix",
                ],
            );
            std::fs::write(mt.join("extra.txt"), "merge edit\n").unwrap();
            run_jj_test(&mt, &env, &["status"]);

            // 3. Commits after a back-merge still count with exact subject.
            let ab = dir.path().join("g").join("afterbm");
            std::fs::create_dir_all(&ab).unwrap();
            run_jj_test(&ab, &env, &["git", "init", "--no-colocate"]);
            std::fs::write(ab.join("a.txt"), "a\n").unwrap();
            run_jj_test(&ab, &env, &["describe", "-m", "initial"]);
            run_jj_test(&ab, &env, &["tag", "set", "v1.0.0", "-r", "@"]);
            run_jj_test(&ab, &env, &["new", "tags(exact:\"v1.0.0\")", "-m", "side"]);
            run_jj_test(
                &ab,
                &env,
                &[
                    "new",
                    "tags(exact:\"v1.0.0\")",
                    "description(substring:\"side\")",
                    "-m",
                    "back-merge",
                ],
            );
            run_jj_test(&ab, &env, &["new", "-m", "genuine fix after release"]);
            std::fs::write(ab.join("c.txt"), "c\n").unwrap();
            run_jj_test(&ab, &env, &["status"]);

            // 4. Multiple newest tags after a merge -> deterministic described_tag.
            let multi = dir.path().join("g").join("multi");
            std::fs::create_dir_all(&multi).unwrap();
            run_jj_test(&multi, &env, &["git", "init", "--no-colocate"]);
            std::fs::write(multi.join("a.txt"), "a\n").unwrap();
            run_jj_test(&multi, &env, &["describe", "-m", "base"]);
            run_jj_test(&multi, &env, &["new", "-m", "branch 1"]);
            std::fs::write(multi.join("1.txt"), "1\n").unwrap();
            run_jj_test(&multi, &env, &["tag", "set", "v1.0.0", "-r", "@"]);
            run_jj_test(
                &multi,
                &env,
                &["new", "description(substring:\"base\")", "-m", "branch 2"],
            );
            std::fs::write(multi.join("2.txt"), "2\n").unwrap();
            run_jj_test(&multi, &env, &["tag", "set", "v2.0.0", "-r", "@"]);
            run_jj_test(
                &multi,
                &env,
                &[
                    "new",
                    "tags(exact:\"v1.0.0\")",
                    "tags(exact:\"v2.0.0\")",
                    "-m",
                    "merge tags",
                ],
            );

            // 5. Off-branch tag on sibling branch.
            let off = dir.path().join("g").join("offbranch");
            std::fs::create_dir_all(&off).unwrap();
            run_jj_test(&off, &env, &["git", "init", "--no-colocate"]);
            std::fs::write(off.join("a.txt"), "a\n").unwrap();
            run_jj_test(&off, &env, &["describe", "-m", "base"]);
            run_jj_test(&off, &env, &["new", "-m", "released"]);
            std::fs::write(off.join("r.txt"), "r\n").unwrap();
            run_jj_test(&off, &env, &["bookmark", "create", "main", "-r", "@"]);
            run_jj_test(&off, &env, &["tag", "set", "v1.0.0", "-r", "@"]);
            run_jj_test(
                &off,
                &env,
                &[
                    "new",
                    "description(substring:\"base\")",
                    "-m",
                    "sibling work",
                ],
            );
            std::fs::write(off.join("s.txt"), "s\n").unwrap();
            run_jj_test(&off, &env, &["status"]);

            // 6. Orphaned tag from a previous life (no bookmark, working copy, or descendant).
            let orph = dir.path().join("g").join("orphaned");
            std::fs::create_dir_all(&orph).unwrap();
            run_jj_test(&orph, &env, &["git", "init", "--no-colocate"]);
            std::fs::write(orph.join("old.txt"), "old\n").unwrap();
            run_jj_test(&orph, &env, &["describe", "-m", "old life"]);
            run_jj_test(&orph, &env, &["tag", "set", "v0.1.0", "-r", "@"]);
            run_jj_test(
                &orph,
                &env,
                &["new", "root()", "-m", "rewritten from scratch"],
            );
            std::fs::write(orph.join("new.txt"), "new\n").unwrap();
            run_jj_test(&orph, &env, &["status"]);

            // 7. Changelog detection.
            let cl = dir.path().join("g").join("changelog");
            std::fs::create_dir_all(&cl).unwrap();
            run_jj_test(&cl, &env, &["git", "init", "--no-colocate"]);
            std::fs::write(
                cl.join("CHANGELOG.md"),
                "# 2.0.0\n- New\n\n# 1.0.0\n- Init\n",
            )
            .unwrap();
            run_jj_test(&cl, &env, &["describe", "-m", "init"]);
            run_jj_test(&cl, &env, &["tag", "set", "v1.0.0", "-r", "@"]);

            let (found, _) = crate::discover::discover(&cfg).unwrap();
            let probe = |name: &str| {
                let d = found.iter().find(|d| d.name == name).unwrap();
                crate::probe::probe_one(d, &cfg, None, crate::probe::Tier::Full, true)
            };

            let bm_st = probe("backmerge").await;
            assert_eq!(bm_st.commits_since_tag(), 0);
            assert_eq!(bm_st.release_state(), crate::model::ReleaseState::Released);
            assert!(crate::report::detail(&bm_st, 1_000).contains("commit date"));

            let mt_st = probe("mergetree").await;
            assert!(mt_st.commits_since_tag() > 0);
            assert_eq!(
                mt_st.release_state(),
                crate::model::ReleaseState::NeedsRelease
            );

            let ab_st = probe("afterbm").await;
            assert_eq!(ab_st.commits_since_tag(), 1);
            assert_eq!(
                ab_st.refs.as_ref().unwrap().since_tag_subjects,
                vec!["genuine fix after release".to_string()]
            );

            let multi_st = probe("multi").await;
            let multi_refs = multi_st.refs.as_ref().unwrap();
            assert_eq!(
                multi_refs.described_tag.as_ref().map(|t| t.name.as_str()),
                Some("v2.0.0")
            );
            assert_eq!(multi_refs.commits_since_tag, Some(1));
            assert_eq!(
                multi_st.release_state(),
                crate::model::ReleaseState::NeedsRelease
            );

            let off_st = probe("offbranch").await;
            let off_refs = off_st.refs.as_ref().unwrap();
            assert!(off_refs.described_tag.is_none());
            assert!(!off_refs.tags_orphaned);
            assert!(off_refs.tag_off_branch());
            assert_eq!(off_st.tag_label(), "(v1.0.0)");
            assert_eq!(
                off_st.release_state(),
                crate::model::ReleaseState::NeedsRelease
            );

            let orph_st = probe("orphaned").await;
            let orph_refs = orph_st.refs.as_ref().unwrap();
            assert!(orph_refs.described_tag.is_none());
            assert!(orph_refs.tags_orphaned);
            assert!(!orph_refs.tag_off_branch());
            assert_eq!(orph_st.tag_label(), "-");
            assert_eq!(
                orph_st.release_state(),
                crate::model::ReleaseState::Unreleased
            );

            let cl_st = probe("changelog").await;
            let changelog = cl_st.refs.as_ref().unwrap().changelog.as_ref().unwrap();
            assert_eq!(changelog.version, "2.0.0");
            assert!(!changelog.tagged);
        })
        .await;
    }

    #[tokio::test]
    async fn hold_pin_handles_root_merge_edits_new_and_rewritten_parent() {
        let dir = tempfile::tempdir().unwrap();
        let env = test_env(dir.path(), "");
        with_test_env(&env, || async {
            let repo = dir.path().join("g").join("hold");
            std::fs::create_dir_all(&repo).unwrap();
            run_jj_test(&repo, &env, &["git", "init", "--no-colocate"]);

            let cfg = jj_cfg(dir.path(), JjSnapshotMode::Unrecorded);
            let (found, _) = crate::discover::discover(&cfg).unwrap();
            let d = &found[0];

            // Root-only @ has no hold_pin.
            let root_only =
                crate::probe::probe_one(d, &cfg, None, crate::probe::Tier::Full, true).await;
            assert_eq!(root_only.hold_pin_sha(), None);

            // Single-parent @ pins to @-.
            std::fs::write(repo.join("a.txt"), "1\n").unwrap();
            run_jj_test(&repo, &env, &["describe", "-m", "parent"]);
            run_jj_test(&repo, &env, &["new", "-m", "child"]);
            let single =
                crate::probe::probe_one(d, &cfg, None, crate::probe::Tier::Full, true).await;
            let pin = single.hold_pin_sha().unwrap().to_string();
            assert!(!pin.contains(','));

            let hold = crate::hold::Hold {
                sha: pin.clone(),
                branch: None,
                tag: None,
                at: 1_000,
                note: None,
            };

            // Editing @ keeps the hold active.
            std::fs::write(repo.join("wc.txt"), "edit\n").unwrap();
            let mut edited =
                crate::probe::probe_one(d, &cfg, None, crate::probe::Tier::Full, true).await;
            edited.hold = Some(hold.clone());
            assert!(edited.hold_active());

            // Rewriting @- lifts the hold automatically.
            run_jj_test(&repo, &env, &["describe", "@-", "-m", "parent rewritten"]);
            let mut rewritten =
                crate::probe::probe_one(d, &cfg, None, crate::probe::Tier::Full, true).await;
            rewritten.hold = Some(hold);
            assert!(!rewritten.hold_active());

            // Merge @ pins to sorted comma-joined parent commit ids.
            run_jj_test(&repo, &env, &["new", "@-", "-m", "side"]);
            std::fs::write(repo.join("s.txt"), "s\n").unwrap();
            run_jj_test(
                &repo,
                &env,
                &[
                    "new",
                    "description(substring:\"parent rewritten\")",
                    "description(substring:\"side\")",
                    "-m",
                    "merge",
                ],
            );
            let merge =
                crate::probe::probe_one(d, &cfg, None, crate::probe::Tier::Full, true).await;
            let merge_pin = merge.hold_pin_sha().unwrap();
            let parts: Vec<&str> = merge_pin.split(',').collect();
            assert_eq!(parts.len(), 2, "{merge_pin}");
            assert!(parts[0] < parts[1], "{merge_pin}");
        })
        .await;
    }

    #[test]
    fn parse_jj_log_handles_unicode_graph_elision_and_truncation() {
        use crate::commits::{LogRow, RefKind, FS, LOG_LIMIT, START};

        let raw = format!(
            "@  {START}aaa{FS}a1234567{FS}Alice{FS}100{FS}bbb ccc{FS}@{FS}main{FS}main@origin{FS}v1.0{FS}\n\
             ├─╮\n\
             │ ○  {START}bbb{FS}b1234567{FS}Bob{FS}90{FS}{ROOT_FULL_ID}{FS}{FS}{FS}{FS}{FS}initial\n\
             │\n\
             ~\n"
        );
        let log = parse_jj_log(&raw);
        assert!(!log.truncated);
        assert_eq!(log.commits.len(), 2);
        assert_eq!(log.rows.len(), 3, "trailing │ and ~ should be trimmed");
        assert!(matches!(&log.rows[1], LogRow::Graph(g) if g == "├─╮"));
        assert!(log.commits[0].merge);
        assert!(!log.commits[1].merge);
        assert_eq!(log.commits[0].subject, "(no description)");
        assert_eq!(log.commits[0].refs.len(), 4);
        assert_eq!(log.commits[0].refs[0].kind, RefKind::Head);
        assert_eq!(log.commits[0].refs[1].kind, RefKind::Local);
        assert_eq!(log.commits[0].refs[2].kind, RefKind::Remote);
        assert_eq!(log.commits[0].refs[3].kind, RefKind::Tag);

        let mut many = String::new();
        for i in 0..=LOG_LIMIT {
            many.push_str(&format!(
                "○  {START}{i}{FS}{i}{FS}A{FS}1{FS}{FS}{FS}{FS}{FS}{FS}s{i}\n│\n"
            ));
        }
        let truncated = parse_jj_log(&many);
        assert_eq!(truncated.commits.len(), LOG_LIMIT);
        assert!(truncated.truncated);
        assert!(matches!(truncated.rows.last(), Some(LogRow::Commit { .. })));
    }

    #[test]
    fn parse_jj_file_changes_handles_all_statuses_and_binary() {
        use crate::commits::{FileStatus, LineKind, PatchLine};

        let files_raw = concat!(
            "A\x1fnew.txt\x1fnew.txt\x1d",
            "M\x1fmod.txt\x1fmod.txt\x1d",
            "D\x1fgone.txt\x1fgone.txt\x1d",
            "R\x1fold {name}.txt\x1fnew name.txt\x1d",
            "C\x1fsrc.txt\x1fcopy.txt\x1d",
            "A\x1fimg.bin\x1fimg.bin\x1d",
        );
        let stats_raw = concat!(
            "new.txt\x1f5\x1f0\x1d",
            "mod.txt\x1f2\x1f1\x1d",
            "gone.txt\x1f0\x1f3\x1d",
            "new name.txt\x1f0\x1f0\x1d",
            "copy.txt\x1f1\x1f0\x1d",
            "img.bin\x1f0\x1f0\x1d",
        );
        let patch = vec![
            PatchLine {
                kind: LineKind::File,
                text: "img.bin".into(),
                old: None,
                new: None,
            },
            PatchLine {
                kind: LineKind::Note,
                text: "binary file, not shown".into(),
                old: None,
                new: None,
            },
        ];
        let files = parse_jj_file_changes(files_raw, stats_raw, &patch);
        assert_eq!(files.len(), 6);
        assert_eq!(files[0].status, FileStatus::Added);
        assert_eq!(files[0].lines, Some((5, 0)));
        assert_eq!(files[1].status, FileStatus::Modified);
        assert_eq!(files[2].status, FileStatus::Deleted);
        assert_eq!(files[3].status, FileStatus::Renamed);
        assert_eq!(files[3].from.as_deref(), Some("old {name}.txt"));
        assert_eq!(files[3].path, "new name.txt");
        assert_eq!(files[3].lines, Some((0, 0)));
        assert_eq!(files[4].status, FileStatus::Copied);
        assert_eq!(files[4].from.as_deref(), Some("src.txt"));
        assert_eq!(files[5].status, FileStatus::Added);
        assert_eq!(
            files[5].lines, None,
            "binary file should have no line counts"
        );
    }

    #[tokio::test]
    async fn history_loads_log_commit_uncommitted_and_handles_broken_trunk() {
        use crate::commits::{FileStatus, Flow, Scope};

        let dir = tempfile::tempdir().unwrap();
        let env = test_env(dir.path(), "");
        with_test_env(&env, || async {
            let remote = dir.path().join("remote.git");
            run_git_test(
                dir.path(),
                &["init", "--bare", "-b", "main", remote.to_str().unwrap()],
            );
            let seed = dir.path().join("seed");
            std::fs::create_dir_all(&seed).unwrap();
            run_git_test(&seed, &["init", "-b", "main"]);
            std::fs::write(seed.join("a.txt"), "one\n").unwrap();
            run_git_test(&seed, &["add", "."]);
            run_git_test(&seed, &["commit", "-m", "initial"]);
            run_git_test(
                &seed,
                &["remote", "add", "origin", remote.to_str().unwrap()],
            );
            run_git_test(&seed, &["push", "-u", "origin", "main"]);

            let repo = dir.path().join("g").join("hist");
            std::fs::create_dir_all(repo.parent().unwrap()).unwrap();
            run_jj_test(
                dir.path(),
                &env,
                &[
                    "git",
                    "clone",
                    remote.to_str().unwrap(),
                    repo.to_str().unwrap(),
                ],
            );

            // Local unpushed commit with rename and binary file.
            std::fs::write(repo.join("b.txt"), "hello\n").unwrap();
            run_jj_test(&repo, &env, &["commit", "-m", "local unpushed"]);
            std::fs::rename(repo.join("b.txt"), repo.join("b_renamed.txt")).unwrap();
            std::fs::write(repo.join("pic.bin"), [0u8, 1, 2, 3]).unwrap();
            run_jj_test(&repo, &env, &["describe", "-m", "wip wc"]);

            // Push an incoming commit to origin/main and fetch it into jj.
            std::fs::write(seed.join("remote.txt"), "from remote\n").unwrap();
            run_git_test(&seed, &["add", "."]);
            run_git_test(&seed, &["commit", "-m", "incoming commit"]);
            run_git_test(&seed, &["push", "origin", "main"]);
            run_jj_test(&repo, &env, &["git", "fetch", "--all-remotes"]);

            let branch_log = load_log(&repo, "trunk()", JjSnapshotMode::Unrecorded, Scope::Branch)
                .await
                .unwrap();
            assert!(
                branch_log
                    .commits
                    .iter()
                    .any(|c| c.subject == "local unpushed" && c.flow == Flow::Unpushed),
                "{:?}",
                branch_log.commits
            );
            assert!(
                branch_log
                    .commits
                    .iter()
                    .any(|c| c.subject == "incoming commit" && c.flow == Flow::Incoming),
                "{:?}",
                branch_log.commits
            );

            let all_log = load_log(&repo, "trunk()", JjSnapshotMode::Unrecorded, Scope::All)
                .await
                .unwrap();
            assert!(all_log.commits.len() >= branch_log.commits.len());

            // Broken trunk() alias still loads history cleanly.
            run_jj_test(
                &repo,
                &env,
                &[
                    "config",
                    "set",
                    "--repo",
                    "revset-aliases.\"trunk()\"",
                    "missing@origin",
                ],
            );
            let resilient = load_log(&repo, "trunk()", JjSnapshotMode::Unrecorded, Scope::Branch)
                .await
                .unwrap();
            assert!(resilient
                .commits
                .iter()
                .any(|c| c.subject == "local unpushed"));

            // Commit detail view.
            let local_sha = branch_log
                .commits
                .iter()
                .find(|c| c.subject == "local unpushed")
                .unwrap()
                .sha
                .clone();
            let detail = load_commit(&repo, &local_sha).await.unwrap();
            assert!(detail.header.as_ref().unwrap().sha.contains("change "));
            assert_eq!(detail.files.len(), 1);
            assert_eq!(detail.files[0].status, FileStatus::Added);
            assert_eq!(detail.files[0].lines, Some((1, 0)));

            // Uncommitted changes (unrecorded) includes rename and binary file.
            std::fs::write(repo.join("extra.txt"), "unsaved\n").unwrap();
            let uncommitted = load_uncommitted(&repo, JjSnapshotMode::Unrecorded)
                .await
                .unwrap();
            assert!(uncommitted.header.is_none());
            assert!(uncommitted
                .files
                .iter()
                .any(|f| f.status == FileStatus::Renamed && f.path == "b_renamed.txt"));
            assert!(uncommitted
                .files
                .iter()
                .any(|f| f.path == "pic.bin" && f.lines.is_none()));
            assert!(uncommitted.files.iter().any(|f| f.path == "extra.txt"));
        })
        .await;
    }

    #[test]
    fn parse_fetch_summary_and_op_log_fetched_at() {
        let stderr = "\
Fetching from Git remotes: origin
bookmark: main@origin [updated] tracked
bookmark: feat@origin [updated] tracked
Abandoned 2 commits
Rebased 3 descendant commits.
Working copy  (@) now at: abcdef12 12345678 (conflict) child
New conflicts appeared in 1 commits:
";
        let summary = parse_fetch_summary("", stderr);
        assert_eq!(summary.bookmarks_updated, 2);
        assert_eq!(summary.commits_abandoned, 2);
        assert_eq!(summary.commits_rebased, 3);
        assert_eq!(summary.conflicts_introduced, 1);
        assert!(summary.working_copy_updated);
        assert!(!summary.nothing_changed);
        assert_eq!(
            summary.format_note("g/r"),
            "Fetched g/r: 2 bookmarks updated, 2 abandoned, 3 rebased, 1 new conflict, working copy updated"
        );

        let noop = parse_fetch_summary("", "Fetching from Git remotes: origin\nNothing changed.\n");
        assert!(noop.nothing_changed);
        assert_eq!(noop.format_note("g/r"), "Fetched g/r: nothing changed");

        let op_log = "\
1000\tsnapshot working copy
900\tfetch from git remote(s) origin
500\tfetch from git remote into empty repo
100\tadd workspace 'default'
";
        assert_eq!(parse_op_log_fetched_at(op_log), Some(900));
        assert_eq!(parse_op_log_fetched_at("100\tsnapshot\n"), None);
    }

    #[tokio::test]
    async fn fetch_updates_behind_parses_rebase_and_tracks_freshness() {
        let dir = tempfile::tempdir().unwrap();
        let env = test_env(dir.path(), "");
        with_test_env(&env, || async {
            let remote = dir.path().join("remote.git");
            run_git_test(
                dir.path(),
                &["init", "--bare", "-b", "main", remote.to_str().unwrap()],
            );
            let seed = dir.path().join("seed");
            std::fs::create_dir_all(&seed).unwrap();
            run_git_test(&seed, &["init", "-b", "main"]);
            std::fs::write(seed.join("a.txt"), "base\n").unwrap();
            run_git_test(&seed, &["add", "."]);
            run_git_test(&seed, &["commit", "-m", "initial"]);
            run_git_test(
                &seed,
                &["remote", "add", "origin", remote.to_str().unwrap()],
            );
            run_git_test(&seed, &["push", "-u", "origin", "main"]);

            let repo = dir.path().join("g").join("fetchrepo");
            std::fs::create_dir_all(repo.parent().unwrap()).unwrap();
            run_jj_test(
                dir.path(),
                &env,
                &[
                    "git",
                    "clone",
                    remote.to_str().unwrap(),
                    repo.to_str().unwrap(),
                ],
            );

            // Track a feat bookmark, push it, and build a local child on top.
            run_jj_test(&repo, &env, &["new", "main@origin", "-m", "feat"]);
            std::fs::write(repo.join("a.txt"), "feat change\n").unwrap();
            run_jj_test(&repo, &env, &["bookmark", "create", "feat", "-r", "@"]);
            run_jj_test(&repo, &env, &["git", "push", "--bookmark", "feat"]);
            run_jj_test(&repo, &env, &["new", "feat", "-m", "child"]);
            std::fs::write(repo.join("a.txt"), "child change\n").unwrap();
            run_jj_test(&repo, &env, &["status"]);

            // Force-push amended conflicting feat and advance main on the remote.
            run_git_test(&seed, &["fetch", "origin", "feat:feat"]);
            run_git_test(&seed, &["checkout", "feat"]);
            std::fs::write(seed.join("a.txt"), "remote amended conflict\n").unwrap();
            run_git_test(&seed, &["add", "."]);
            run_git_test(&seed, &["commit", "--amend", "-m", "amended feat"]);
            run_git_test(&seed, &["push", "--force", "origin", "feat"]);
            run_git_test(&seed, &["checkout", "main"]);
            std::fs::write(seed.join("m.txt"), "main advance\n").unwrap();
            run_git_test(&seed, &["add", "."]);
            run_git_test(&seed, &["commit", "-m", "main advance"]);
            run_git_test(&seed, &["push", "origin", "main"]);

            // Add a second workspace sharing the same .jj/repo.
            let ws2 = dir.path().join("g").join("fetchrepo-ws2");
            run_jj_test(&repo, &env, &["workspace", "add", ws2.to_str().unwrap()]);

            // fetch_all skips jj repos when fetch_fleet = false.
            let cfg_skip = std::sync::Arc::new(jj_cfg(dir.path(), JjSnapshotMode::Unrecorded));
            let skip_report =
                crate::probe::fetch_all(cfg_skip, vec![repo.clone(), ws2.clone()]).await;
            assert_eq!(skip_report.attempted, 0);
            assert_eq!(skip_report.skipped_jj, 1);

            // Direct single-repo fetch updates refs, parses rebase/conflict/wc, and records timestamp.
            let summary = fetch(&repo, Duration::from_secs(30)).await.unwrap();
            assert!(summary.bookmarks_updated >= 2, "{summary:?}");
            assert!(summary.commits_rebased >= 1, "{summary:?}");
            assert!(summary.conflicts_introduced >= 1, "{summary:?}");
            assert!(summary.working_copy_updated, "{summary:?}");

            let repo_id = resolve_repo_dir(&repo).unwrap();
            let first_fetched = crate::cache::jj_fetched_at(&repo_id);
            assert!(first_fetched.is_some());

            // Behind count reflects the newly fetched main@origin commit.
            let cfg = jj_cfg(dir.path(), JjSnapshotMode::Unrecorded);
            let refs = probe_refs(&repo, &cfg).await.unwrap();
            assert_eq!(refs.jj.as_ref().unwrap().behind, Some(1));
            assert!(refs.fetched_at.is_some());

            // No-op fetch still succeeds and keeps fetched_at populated.
            let noop = fetch(&repo, Duration::from_secs(30)).await.unwrap();
            assert!(noop.nothing_changed, "{noop:?}");
            assert!(crate::cache::jj_fetched_at(&repo_id).unwrap() >= first_fetched.unwrap());

            // fetch_all with fetch_fleet = true deduplicates both sibling workspaces.
            let mut cfg_opt_in = jj_cfg(dir.path(), JjSnapshotMode::Unrecorded);
            cfg_opt_in.jj.fetch_fleet = true;
            let opt_in_report =
                crate::probe::fetch_all(std::sync::Arc::new(cfg_opt_in), vec![repo.clone(), ws2])
                    .await;
            assert_eq!(opt_in_report.attempted, 1);
            assert_eq!(opt_in_report.failed, 0);
            assert_eq!(opt_in_report.skipped_jj, 0);
        })
        .await;
    }

    #[tokio::test]
    async fn local_unpublished_jj_tag_still_counts_as_unpushed() {
        let dir = tempfile::tempdir().unwrap();
        let env = test_env(dir.path(), "");
        with_test_env(&env, || async {
            let remote = dir.path().join("remote.git");
            std::fs::create_dir_all(&remote).unwrap();
            run_git_test(&remote, &["init", "--bare", "-b", "main"]);

            let repo = dir.path().join("g").join("localtag");
            std::fs::create_dir_all(&repo).unwrap();
            run_jj_test(&repo, &env, &["git", "init", "--no-colocate"]);
            run_jj_test(
                &repo,
                &env,
                &["git", "remote", "add", "origin", remote.to_str().unwrap()],
            );
            std::fs::write(repo.join("a.txt"), "v1\n").unwrap();
            run_jj_test(&repo, &env, &["describe", "-m", "init"]);
            run_jj_test(&repo, &env, &["bookmark", "create", "main", "-r", "@"]);
            run_jj_test(&repo, &env, &["git", "push", "--bookmark", "main"]);

            // Commit locally and place an unpushed jj tag on it.
            run_jj_test(&repo, &env, &["new", "main", "-m", "local tagged work"]);
            std::fs::write(repo.join("loc.txt"), "loc\n").unwrap();
            run_jj_test(&repo, &env, &["tag", "set", "v42", "-r", "@"]);
            run_jj_test(&repo, &env, &["new", "-m", "wc"]);

            let cfg = jj_cfg(dir.path(), JjSnapshotMode::Unrecorded);
            let (found, _) = crate::discover::discover(&cfg).unwrap();
            let status =
                crate::probe::probe_one(&found[0], &cfg, None, crate::probe::Tier::Full, true)
                    .await;
            assert!(status.error.is_none(), "{:?}", status.error);
            assert_eq!(status.unpushed_total(), 1);
            assert_eq!(status.state_label(), "unpushed");

            // Tagging a dirty @ directly (even with immutable_heads overridden
            // so jj keeps @ in place) must not make WORK_TEMPLATE report clean.
            std::fs::write(repo.join("wip.txt"), "wip\n").unwrap();
            run_jj_test(&repo, &env, &["status"]);
            run_jj_test(
                &repo,
                &env,
                &[
                    "--config",
                    r#"revset-aliases."immutable_heads()"="none()""#,
                    "tag",
                    "set",
                    "v43",
                    "-r",
                    "@",
                ],
            );
            let (work, _) = probe_work(&repo, &cfg.status, JjSnapshotMode::Unrecorded)
                .await
                .unwrap();
            assert!(
                !work.files.is_empty(),
                "dirty @ tagged locally must stay dirty"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn colocated_secondary_workspace_work_key_tracks_git_pointer_file() {
        let dir = tempfile::tempdir().unwrap();
        let env = test_env(dir.path(), "");
        with_test_env(&env, || async {
            let main = dir.path().join("g").join("co");
            let ws2 = dir.path().join("g").join("co-ws2");
            std::fs::create_dir_all(&main).unwrap();
            run_jj_test(&main, &env, &["git", "init", "--colocate"]);
            std::fs::write(main.join("a.txt"), "v1\n").unwrap();
            run_jj_test(&main, &env, &["describe", "-m", "init"]);
            run_jj_test(&main, &env, &["bookmark", "create", "main", "-r", "@"]);
            run_jj_test(&main, &env, &["workspace", "add", ws2.to_str().unwrap()]);
            if !ws2.join(".git").exists() {
                // Older jj versions only colocate secondary workspaces when created with git worktree.
                return;
            }
            assert!(
                ws2.join(".git").is_file(),
                "secondary colocated workspace uses a .git pointer file"
            );

            let before = work_key(&ws2, JjSnapshotMode::Unrecorded);
            assert!(before.jj.as_ref().unwrap().git_head_mtime.is_some());
            assert!(before.jj.as_ref().unwrap().git_index_mtime.is_some());

            std::fs::write(ws2.join("b.txt"), "git commit\n").unwrap();
            run_git_test(&ws2, &["add", "b.txt"]);
            run_git_test(&ws2, &["commit", "-m", "plain git commit"]);

            let after = work_key(&ws2, JjSnapshotMode::Unrecorded);
            assert_ne!(before, after);
        })
        .await;
    }

    #[tokio::test]
    async fn quiet_user_config_preserves_uncommitted_patch_and_fetch_summary() {
        let dir = tempfile::tempdir().unwrap();
        let env = test_env(dir.path(), "[ui]\nquiet = true\n");
        with_test_env(&env, || async {
            let remote = dir.path().join("remote.git");
            std::fs::create_dir_all(&remote).unwrap();
            run_git_test(&remote, &["init", "--bare", "-b", "main"]);
            let seed = dir.path().join("seed");
            std::fs::create_dir_all(&seed).unwrap();
            run_git_test(&seed, &["init", "-b", "main"]);
            std::fs::write(seed.join("a.txt"), "base\n").unwrap();
            run_git_test(&seed, &["add", "."]);
            run_git_test(&seed, &["commit", "-m", "initial"]);
            run_git_test(
                &seed,
                &["remote", "add", "origin", remote.to_str().unwrap()],
            );
            run_git_test(&seed, &["push", "-u", "origin", "main"]);

            let repo = dir.path().join("g").join("quiet");
            std::fs::create_dir_all(repo.parent().unwrap()).unwrap();
            run_jj_test(
                dir.path(),
                &env,
                &[
                    "git",
                    "clone",
                    remote.to_str().unwrap(),
                    repo.to_str().unwrap(),
                ],
            );

            // Unrecorded edit under ui.quiet=true must still return a non-empty patch.
            std::fs::write(repo.join("unsaved.txt"), "hello quiet\n").unwrap();
            let uncommitted = load_uncommitted(&repo, JjSnapshotMode::Unrecorded)
                .await
                .unwrap();
            assert!(
                !uncommitted.files.is_empty(),
                "expected unsaved file in list"
            );
            assert!(
                !uncommitted.patch.is_empty(),
                "ui.quiet=true must not suppress uncommitted op id for patch"
            );

            // Remote advance under ui.quiet=true must still report updated bookmark.
            std::fs::write(seed.join("r.txt"), "remote\n").unwrap();
            run_git_test(&seed, &["add", "."]);
            run_git_test(&seed, &["commit", "-m", "remote advance"]);
            run_git_test(&seed, &["push", "origin", "main"]);

            let summary = fetch(&repo, Duration::from_secs(30)).await.unwrap();
            assert!(summary.bookmarks_updated >= 1, "{summary:?}");
        })
        .await;
    }

    #[tokio::test]
    async fn colocated_git_fetch_shows_incoming_in_history_log() {
        use crate::commits::{Flow, Scope};

        let dir = tempfile::tempdir().unwrap();
        let env = test_env(dir.path(), "");
        with_test_env(&env, || async {
            let remote = dir.path().join("remote.git");
            std::fs::create_dir_all(&remote).unwrap();
            run_git_test(&remote, &["init", "--bare", "-b", "main"]);
            let seed = dir.path().join("seed");
            std::fs::create_dir_all(&seed).unwrap();
            run_git_test(&seed, &["init", "-b", "main"]);
            std::fs::write(seed.join("a.txt"), "v1\n").unwrap();
            run_git_test(&seed, &["add", "."]);
            run_git_test(&seed, &["commit", "-m", "initial"]);
            run_git_test(
                &seed,
                &["remote", "add", "origin", remote.to_str().unwrap()],
            );
            run_git_test(&seed, &["push", "-u", "origin", "main"]);

            let co = dir.path().join("g").join("co");
            std::fs::create_dir_all(co.parent().unwrap()).unwrap();
            run_git_test(
                dir.path(),
                &["clone", remote.to_str().unwrap(), co.to_str().unwrap()],
            );
            run_jj_test(&co, &env, &["git", "init", "--colocate"]);

            // Push upstream and run plain `git fetch` (not `jj git fetch`).
            std::fs::write(seed.join("up.txt"), "upstream\n").unwrap();
            run_git_test(&seed, &["add", "."]);
            run_git_test(&seed, &["commit", "-m", "upstream commit"]);
            run_git_test(&seed, &["push", "origin", "main"]);
            std::thread::sleep(Duration::from_millis(1100));
            run_git_test(&co, &["fetch", "origin"]);

            let log = load_log(&co, "trunk()", JjSnapshotMode::Unrecorded, Scope::Branch)
                .await
                .unwrap();
            assert!(
                log.commits
                    .iter()
                    .any(|c| c.subject == "upstream commit" && c.flow == Flow::Incoming),
                "{:?}",
                log.commits
            );
        })
        .await;
    }

    #[tokio::test]
    async fn mixed_git_worktree_and_jj_workspace_family_stays_intact() {
        let dir = tempfile::tempdir().unwrap();
        let env = test_env(dir.path(), "");
        with_test_env(&env, || async {
            let co = dir.path().join("g").join("co");
            let jj_ws = dir.path().join("g").join("co-jj");
            let git_wt = dir.path().join("g").join("co-gwt");
            std::fs::create_dir_all(&co).unwrap();
            run_git_test(&co, &["init", "-q", "-b", "main"]);
            std::fs::write(co.join("a.txt"), "v1\n").unwrap();
            run_git_test(&co, &["add", "a.txt"]);
            run_git_test(&co, &["commit", "-qm", "init"]);
            run_jj_test(&co, &env, &["git", "init", "--colocate"]);
            run_jj_test(
                &co,
                &env,
                &["workspace", "add", "--no-colocate", jj_ws.to_str().unwrap()],
            );
            run_git_test(
                &co,
                &[
                    "worktree",
                    "add",
                    "-q",
                    git_wt.to_str().unwrap(),
                    "-b",
                    "gwt",
                    "main",
                ],
            );

            let co_c = co.canonicalize().unwrap();
            let jj_ws_c = jj_ws.canonicalize().unwrap();
            let git_wt_c = git_wt.canonicalize().unwrap();

            for (root, vcs) in [
                (&co_c, crate::model::VcsKind::Jj),
                (&jj_ws_c, crate::model::VcsKind::Jj),
                (&git_wt_c, crate::model::VcsKind::Git),
            ] {
                let fam = crate::resolve_combined_family(root, vcs, true)
                    .await
                    .unwrap();
                assert_eq!(fam.origin, co_c);
                assert!(fam.members.contains(&co_c), "{fam:?}");
                assert!(fam.members.contains(&jj_ws_c), "{fam:?}");
                assert!(fam.members.contains(&git_wt_c), "{fam:?}");
            }

            // Malformed `.git` file must return an error on the pure git path.
            let bad = dir.path().join("g").join("bad");
            std::fs::create_dir_all(&bad).unwrap();
            std::fs::write(bad.join(".git"), "invalid").unwrap();
            assert!(
                crate::resolve_combined_family(&bad, crate::model::VcsKind::Git, false)
                    .await
                    .is_err()
            );
        })
        .await;
    }
}
