//! Talking to git.
//!
//! Two deliberate choices here.
//!
//! First, this shells out to `git` rather than linking a library. Git's own
//! status has the untracked cache, index v4 and fsmonitor support, and it
//! honours whatever per-repo config is in play, so the numbers match exactly
//! what you see on the command line and in a GUI client. Process startup is
//! about half a millisecond, which is noise next to the working-tree scan it
//! wraps.
//!
//! Second, every invocation passes `--no-optional-locks`. Without it, polling
//! hundreds of repos would take `index.lock` and rewrite indexes constantly,
//! fighting whatever else is open on the same repo and churning mtimes that
//! this tool then reads back as activity.
//!
//! Anything derivable by reading a file under `.git` directly is read directly:
//! stash count, index mtime, in-progress operations, shallowness, remote URL.
//! At 500-plus repos, a process spawn avoided is worth having.

use anyhow::{anyhow, Context, Result};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::process::Command;

use crate::config::{Config, ReleaseConfig, StatusConfig};
use crate::model::{
    BranchInfo, ChangeKind, ChangedFile, ChangelogInfo, CommitInfo, Head, Operation, RefsInfo,
    TagInfo, WorkInfo, WorkKey,
};

/// Cap on how long any single git invocation may take. A repo on a stalled
/// network mount shouldn't be able to hold up a sweep.
const GIT_TIMEOUT: Duration = Duration::from_secs(30);

/// How many tags to pull dates for. Only used to date the tag `describe`
/// picked, so the newest few hundred is plenty.
const TAG_LIMIT: usize = 400;

/// How many modified files with a clean filter to check per repo. Each check can
/// cost a filter process on every rescan, so past this the repo is left as git
/// reports it.
const FILTER_CHECK_LIMIT: usize = 20;

/// A `git` command against a repo with the safety rails applied, ready to run.
fn git_command(root: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("--no-optional-locks")
        .arg("-c")
        .arg("core.quotepath=false")
        .arg("-c")
        .arg("color.ui=false")
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "")
        .env("LC_ALL", "C")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    cmd
}

/// One `git` invocation against a repo, with the safety rails applied.
pub(crate) async fn run_git(root: &Path, args: &[&str]) -> Result<String> {
    let mut cmd = git_command(root, args);
    let output = tokio::time::timeout(GIT_TIMEOUT, cmd.output())
        .await
        .map_err(|_| anyhow!("git {} timed out", args.join(" ")))?
        .with_context(|| format!("Running git {}", args.join(" ")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(anyhow!(
            "git {} failed: {}",
            args.join(" "),
            if stderr.is_empty() {
                "no output".into()
            } else {
                stderr
            }
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

/// Like [`run_git`], but a non-zero exit is an expected outcome rather than an
/// error. `describe` on a repo with no tags is the motivating case.
async fn try_git(root: &Path, args: &[&str]) -> Option<String> {
    run_git(root, args).await.ok()
}

/// Like [`run_git`], but with `input` on stdin.
async fn run_git_with_input(root: &Path, args: &[&str], input: &str) -> Result<String> {
    use tokio::io::AsyncWriteExt;

    let mut cmd = git_command(root, args);
    cmd.stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    let mut child = cmd
        .spawn()
        .with_context(|| format!("Running git {}", args.join(" ")))?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow!("git {} took no input", args.join(" ")))?;

    // Written while the output is being read: git answers as it goes, and with
    // enough paths both pipes fill. A failed write means git has exited early,
    // which its exit status reports.
    let write = async move {
        let _ = stdin.write_all(input.as_bytes()).await;
    };
    let (_, output) = tokio::time::timeout(GIT_TIMEOUT, async {
        tokio::join!(write, child.wait_with_output())
    })
    .await
    .map_err(|_| anyhow!("git {} timed out", args.join(" ")))?;
    let output = output.with_context(|| format!("Running git {}", args.join(" ")))?;

    if !output.status.success() {
        return Err(anyhow!("git {} failed", args.join(" ")));
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

/// Like [`run_git`], but stops reading after `cap` bytes and says whether it
/// had to. For output with no natural bound -- a diff of a commit that vendored
/// a dependency can run to hundreds of megabytes -- where the first couple of
/// megabytes are all anyone is going to read on a screen anyway.
///
/// A cut output is trimmed back to the last whole line, so a parser never sees
/// half of one.
pub(crate) async fn run_git_capped(
    root: &Path,
    args: &[&str],
    cap: usize,
) -> Result<(String, bool)> {
    use tokio::io::AsyncReadExt;

    let mut cmd = git_command(root, args);
    cmd.stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd
        .spawn()
        .with_context(|| format!("Running git {}", args.join(" ")))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("git {} gave no output", args.join(" ")))?;

    let mut buf = Vec::new();
    tokio::time::timeout(
        GIT_TIMEOUT,
        (&mut stdout).take(cap as u64 + 1).read_to_end(&mut buf),
    )
    .await
    .map_err(|_| anyhow!("git {} timed out", args.join(" ")))?
    .with_context(|| format!("Reading git {}", args.join(" ")))?;

    if buf.len() > cap {
        // Git is still writing. Killing it is the whole point of the cap, and
        // what it would have said on the way out no longer matters.
        let _ = child.kill().await;
        buf.truncate(cap);
        if let Some(end) = buf.iter().rposition(|b| *b == b'\n') {
            buf.truncate(end + 1);
        }
        return Ok((String::from_utf8_lossy(&buf).to_string(), true));
    }

    drop(stdout);
    let output = tokio::time::timeout(GIT_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| anyhow!("git {} timed out", args.join(" ")))??;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(anyhow!(
            "git {} failed: {}",
            args.join(" "),
            if stderr.is_empty() {
                "no output".into()
            } else {
                stderr
            }
        ));
    }
    Ok((String::from_utf8_lossy(&buf).to_string(), false))
}

/// Resolve the real git directory for a checkout, following the `gitdir:`
/// pointer that worktrees and submodules leave in a `.git` file.
pub fn resolve_git_dir(root: &Path) -> Result<PathBuf> {
    let dot_git = root.join(".git");
    let meta =
        std::fs::metadata(&dot_git).with_context(|| format!("No .git at {}", root.display()))?;
    if meta.is_dir() {
        return Ok(dot_git);
    }
    let body = std::fs::read_to_string(&dot_git)
        .with_context(|| format!("Reading {}", dot_git.display()))?;
    let target = body
        .lines()
        .find_map(|l| l.strip_prefix("gitdir:"))
        .map(|s| s.trim())
        .ok_or_else(|| anyhow!("{} has no gitdir pointer", dot_git.display()))?;
    let target = PathBuf::from(target);
    Ok(if target.is_absolute() {
        target
    } else {
        root.join(target)
    })
}

/// Whether a checkout is a bare repository, read straight from its config.
///
/// Discovery needs this answer before any probing has happened, so it pays for
/// its own small read rather than waiting on [`RefsInfo::is_bare`]. That costs
/// one `config` read per repo found, and only where the answer changes what
/// discovery does next.
pub fn is_bare(root: &Path) -> bool {
    resolve_git_dir(root)
        .map(|git_dir| scan_git_config(&git_dir).bare)
        .unwrap_or(false)
}

fn mtime_secs(path: &Path) -> Option<i64> {
    std::fs::metadata(path)
        .ok()?
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs() as i64)
}

fn file_size(path: &Path) -> Option<u64> {
    std::fs::metadata(path).ok().map(|m| m.len())
}

pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// The cheap fingerprint that decides whether a cached working-tree scan is
/// still valid: if HEAD hasn't moved, the index hasn't been rewritten and no
/// ignore rule outside the working tree has changed, nothing git knows about
/// has changed.
///
/// The ignore rules matter because adding `.DS_Store` to the global excludes
/// file turns every repo holding one from dirty to clean while touching
/// neither HEAD nor any index. A `.gitignore` in the tree is a tracked file
/// and is left to the watcher like any other.
///
/// Note this deliberately doesn't try to capture unsaved working-tree edits;
/// those are caught by the filesystem watcher instead.
pub fn work_key(root: &Path, head_sha: Option<String>) -> WorkKey {
    let git_dir = resolve_git_dir(root).unwrap_or_else(|_| root.join(".git"));
    let index = git_dir.join("index");
    WorkKey {
        head_sha,
        index_mtime: mtime_secs(&index),
        index_size: file_size(&index),
        info_exclude_mtime: mtime_secs(&common_git_dir(&git_dir).join("info/exclude")),
        global_excludes_mtime: global_excludes_file().and_then(mtime_secs),
    }
}

/// Where git reads the user's global ignore rules from: `core.excludesFile`
/// when it's set, otherwise `$XDG_CONFIG_HOME/git/ignore` or
/// `~/.config/git/ignore`.
///
/// Resolved once per process, since `work_key` runs for every repo on every
/// sweep. Only the path is fixed; its mtime is read fresh each time, so edits
/// to the file are still seen.
fn global_excludes_file() -> Option<&'static Path> {
    static PATH: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    PATH.get_or_init(|| {
        let configured = std::process::Command::new("git")
            .args(["config", "--global", "--path", "--get", "core.excludesFile"])
            .stdin(std::process::Stdio::null())
            .output()
            .ok()
            .filter(|out| out.status.success())
            .and_then(|out| String::from_utf8(out.stdout).ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        configured.or_else(|| {
            default_excludes_file(
                std::env::var_os("XDG_CONFIG_HOME"),
                std::env::var_os("HOME"),
            )
        })
    })
    .as_deref()
}

/// Git's fallback for the global excludes file when `core.excludesFile` is
/// unset. An empty `XDG_CONFIG_HOME` counts as unset, as it does for git.
fn default_excludes_file(
    xdg_config_home: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    match xdg_config_home.filter(|v| !v.is_empty()) {
        Some(xdg) => Some(PathBuf::from(xdg).join("git/ignore")),
        None => home.map(|h| PathBuf::from(h).join(".config/git/ignore")),
    }
}

// ---------------------------------------------------------------------------
// Tier 1: refs, tags, and everything readable straight out of .git
// ---------------------------------------------------------------------------

/// Single format string covering both branches and tags, so one
/// `for-each-ref` call answers most of tier 1. The leading full refname says
/// which kind of ref each line describes.
const REF_FORMAT: &str = concat!(
    "%(refname)\t",
    "%(upstream:short)\t",
    "%(upstream:track)\t",
    "%(committerdate:unix)\t",
    "%(creatordate:unix)\t",
    "%(objectname:short)\t",
    "%(contents:subject)"
);

pub async fn probe_refs(root: &Path, cfg: &Config) -> Result<RefsInfo> {
    let git_dir = resolve_git_dir(root)?;

    let raw = run_git(
        root,
        &[
            "for-each-ref",
            &format!("--format={REF_FORMAT}"),
            "refs/heads",
            "refs/tags",
        ],
    )
    .await?;

    let mut branches: Vec<BranchInfo> = Vec::new();
    let mut tags: Vec<TagInfo> = Vec::new();
    for line in raw.lines() {
        let fields: Vec<&str> = line.splitn(7, '\t').collect();
        if fields.len() < 7 {
            continue;
        }
        let refname = fields[0];
        if let Some(name) = refname.strip_prefix("refs/heads/") {
            let (ahead, behind, gone) = parse_track(fields[2]);
            branches.push(BranchInfo {
                name: name.to_string(),
                upstream: (!fields[1].is_empty()).then(|| fields[1].to_string()),
                ahead,
                behind,
                gone,
                committed_at: fields[3].parse().unwrap_or(0),
                sha: fields[5].to_string(),
                subject: fields[6].to_string(),
            });
        } else if let Some(name) = refname.strip_prefix("refs/tags/") {
            tags.push(TagInfo {
                name: name.to_string(),
                at: fields[4].parse().unwrap_or(0),
            });
        }
    }

    // Only tags matching the release pattern count. Without this, a marker tag
    // like `latest` or `polar-live` gets treated as the last release and the
    // "commits since tag" number becomes meaningless.
    let tag_matcher = compile_tag_pattern(&cfg.release.tag_pattern);
    if let Some(matcher) = &tag_matcher {
        tags.retain(|t| matcher.is_match(t.name.as_str()));
    }
    tags.sort_by_key(|t| std::cmp::Reverse(t.at));
    tags.truncate(TAG_LIMIT);
    let newest_tag = tags.first().cloned();

    let head = read_head(&git_dir, &branches)?;
    let head_branch = head.branch().map(|s| s.to_string());
    let last_commit = match &head {
        Head::Unborn => None,
        Head::Branch(name) => branches
            .iter()
            .find(|b| &b.name == name)
            .map(|b| CommitInfo {
                sha: b.sha.clone(),
                at: b.committed_at,
                subject: b.subject.clone(),
                author: String::new(),
            }),
        Head::Detached { .. } => None,
    };
    // Detached HEAD isn't in refs/heads, so it needs its own lookup. Same for
    // a branch whose ref somehow didn't come back above.
    let last_commit = match last_commit {
        Some(c) => Some(c),
        None if !matches!(head, Head::Unborn) => head_commit(root).await,
        None => None,
    };

    let (described_tag, commits_since_tag, since_tag_subjects) = if matches!(head, Head::Unborn) {
        (None, None, Vec::new())
    } else {
        describe_since_tag(root, &tags, &cfg.release).await
    };

    let cfg_scan = scan_git_config(&git_dir);
    let is_shallow = git_dir.join("shallow").exists();

    // Only worth asking when HEAD couldn't describe: if it could, the tag is
    // reachable by definition. A shallow clone is excluded because its history
    // is truncated, so `--contains` reports nothing for tags that are really
    // there.
    let tags_orphaned = if described_tag.is_none() && !is_shallow {
        match &newest_tag {
            Some(tag) => tag_is_orphaned(root, &tag.name).await,
            None => false,
        }
    } else {
        false
    };

    let mut refs = RefsInfo {
        head,
        branches,
        last_commit,
        stashes: count_stashes(&git_dir),
        operation: detect_operation(&git_dir),
        newest_tag,
        described_tag,
        commits_since_tag,
        since_tag_subjects,
        tags_orphaned,
        index_mtime: mtime_secs(&git_dir.join("index")),
        fetched_at: last_fetch_at(&git_dir),
        remote_url: cfg_scan.remote_url,
        changelog: None,
        is_bare: cfg_scan.bare,
        is_shallow,
        worktree_of: worktree_origin(&git_dir),
    };

    if cfg.release.read_changelog {
        refs.changelog = read_changelog(root, &refs, &cfg.release);
    }
    let _ = head_branch;
    Ok(refs)
}

/// Parse `%(upstream:track)`, which looks like `[ahead 3, behind 1]`,
/// `[behind 2]`, `[gone]`, or is empty when in sync.
fn parse_track(raw: &str) -> (u32, u32, bool) {
    let inner = raw.trim().trim_start_matches('[').trim_end_matches(']');
    if inner.is_empty() {
        return (0, 0, false);
    }
    if inner == "gone" {
        return (0, 0, true);
    }
    let mut ahead = 0;
    let mut behind = 0;
    for part in inner.split(',') {
        let part = part.trim();
        if let Some(n) = part.strip_prefix("ahead ") {
            ahead = n.trim().parse().unwrap_or(0);
        } else if let Some(n) = part.strip_prefix("behind ") {
            behind = n.trim().parse().unwrap_or(0);
        }
    }
    (ahead, behind, false)
}

/// Read HEAD out of the git directory rather than asking git, which also gets
/// the unborn case right: a symref pointing at a branch that has no commits
/// yet.
fn read_head(git_dir: &Path, branches: &[BranchInfo]) -> Result<Head> {
    let raw = std::fs::read_to_string(git_dir.join("HEAD"))
        .with_context(|| format!("Reading {}", git_dir.join("HEAD").display()))?;
    let raw = raw.trim();
    if let Some(refname) = raw.strip_prefix("ref:") {
        let refname = refname.trim();
        let name = refname
            .strip_prefix("refs/heads/")
            .unwrap_or(refname)
            .to_string();
        if branches.iter().any(|b| b.name == name) {
            Ok(Head::Branch(name))
        } else {
            // Symref to a branch that doesn't exist: a repo with no commits.
            Ok(Head::Unborn)
        }
    } else if raw.len() >= 7 {
        Ok(Head::Detached {
            sha: raw[..7].to_string(),
        })
    } else {
        Ok(Head::Unborn)
    }
}

async fn head_commit(root: &Path) -> Option<CommitInfo> {
    let raw = try_git(
        root,
        &["log", "-1", "--format=%h%x09%ct%x09%an%x09%s", "HEAD"],
    )
    .await?;
    let line = raw.lines().next()?;
    let f: Vec<&str> = line.splitn(4, '\t').collect();
    if f.len() < 4 {
        return None;
    }
    Some(CommitInfo {
        sha: f[0].to_string(),
        at: f[1].parse().unwrap_or(0),
        author: f[2].to_string(),
        subject: f[3].to_string(),
    })
}

/// Work out the nearest tag reachable from HEAD and how far ahead of it we are.
///
/// `describe` is used rather than "newest tag by date" on purpose. With
/// git-flow, tags land on `master` while work carries on on `develop`, so the
/// newest tag by date is often not an ancestor of HEAD at all. Both values get
/// stored so the difference can be shown rather than silently papered over.
///
/// Merge commits are excluded from the count. Immediately after a git-flow
/// release, `develop` carries a "Merge tag 'x.y.z' into develop" commit that is
/// not reachable from the tag, so a raw count reports one commit to release
/// when there is nothing to release at all. Across a real tree of 558 repos
/// that accounted for 86 of 193 unreleased flags, and not one of them had a
/// tree that differed from its tag. A merge commit contributes no work of its
/// own; whatever it brought along is counted through its own commits.
/// True when no branch anywhere, local or remote, can reach this tag.
///
/// Repos get reused. A theme gets rewritten from scratch, a skeleton gets
/// rebuilt on a fresh history, and the old tags stay behind pointing at commits
/// nothing references any more. Treating those as releases of what is checked
/// out now reports work against a version that was never cut from this code.
///
/// One `for-each-ref`, and only for repos where HEAD already failed to
/// describe, so this costs nothing on the common path.
async fn tag_is_orphaned(root: &Path, tag: &str) -> bool {
    let contains = format!("--contains={tag}");
    match try_git(
        root,
        &[
            "for-each-ref",
            &contains,
            "--count=1",
            "--format=%(refname)",
            "refs/heads",
            "refs/remotes",
        ],
    )
    .await
    {
        Some(out) => out.trim().is_empty(),
        // A failed call means we don't know, and guessing "orphaned" would
        // silently downgrade a real release to never-released.
        None => false,
    }
}

async fn describe_since_tag(
    root: &Path,
    tags: &[TagInfo],
    cfg: &ReleaseConfig,
) -> (Option<TagInfo>, Option<u32>, Vec<String>) {
    let match_arg = format!("--match={}", cfg.tag_pattern);
    let mut describe_args = vec!["describe", "--tags", "--abbrev=0"];
    if cfg.tag_pattern != "*" && !cfg.tag_pattern.is_empty() {
        describe_args.push(&match_arg);
    }
    describe_args.push("HEAD");
    let name = match try_git(root, &describe_args).await {
        Some(out) => out.trim().to_string(),
        None => return (None, None, Vec::new()),
    };
    if name.is_empty() {
        return (None, None, Vec::new());
    }
    let at = tags
        .iter()
        .find(|t| t.name == name)
        .map(|t| t.at)
        .unwrap_or(0);
    let tag = TagInfo {
        name: name.clone(),
        at,
    };

    let range = format!("{name}..HEAD");
    let mut count = try_git(root, &["rev-list", "--count", "--no-merges", &range])
        .await
        .and_then(|s| s.trim().parse::<u32>().ok());

    // Discounting merges is right for the back-merge, but a merge can also be
    // the only commit that introduces a change, and reporting that as released
    // would hide work rather than merely nag about it. So when nothing but
    // merges follow the tag, compare the trees before believing it. The extra
    // call only happens for repos that look released, and the diff is against
    // an ancestor, so it is cheap.
    if count == Some(0) {
        let unchanged = run_git(root, &["diff", "--quiet", &name, "HEAD"])
            .await
            .is_ok();
        if !unchanged {
            count = try_git(root, &["rev-list", "--count", &range])
                .await
                .and_then(|s| s.trim().parse::<u32>().ok());
        }
    }

    let subjects = match count {
        Some(n) if n > 0 && cfg.max_subjects > 0 => {
            let limit = format!("--max-count={}", cfg.max_subjects);
            // Merge subjects are dropped here too: they are never the release
            // note. If a merge is the only thing there, the count above still
            // reports it, so nothing goes unnoticed.
            try_git(root, &["log", &limit, "--no-merges", "--format=%s", &range])
                .await
                .map(|s| s.lines().map(|l| l.to_string()).collect())
                .unwrap_or_default()
        }
        _ => Vec::new(),
    };

    (Some(tag), count, subjects)
}

/// Compile the release tag glob. `None` means "match everything", so an
/// unparseable pattern degrades to no filtering rather than to no tags.
fn compile_tag_pattern(pattern: &str) -> Option<globset::GlobMatcher> {
    if pattern.is_empty() || pattern == "*" {
        return None;
    }
    match globset::Glob::new(pattern) {
        Ok(glob) => Some(glob.compile_matcher()),
        Err(err) => {
            tracing::warn!(%pattern, %err, "ignoring invalid release.tag_pattern");
            None
        }
    }
}

/// Stash entries are reflog lines, so the count is just the line count of the
/// stash reflog. No process needed.
fn count_stashes(git_dir: &Path) -> u32 {
    let log = git_dir.join("logs/refs/stash");
    match std::fs::read_to_string(log) {
        Ok(body) => body.lines().filter(|l| !l.trim().is_empty()).count() as u32,
        Err(_) => 0,
    }
}

/// A half-finished operation shows up as a marker file or directory in the git
/// dir.
fn detect_operation(git_dir: &Path) -> Option<Operation> {
    let checks: [(&str, Operation); 7] = [
        ("rebase-merge", Operation::Rebase),
        ("rebase-apply", Operation::Rebase),
        ("MERGE_HEAD", Operation::Merge),
        ("CHERRY_PICK_HEAD", Operation::CherryPick),
        ("REVERT_HEAD", Operation::Revert),
        ("BISECT_LOG", Operation::Bisect),
        ("BISECT_START", Operation::Bisect),
    ];
    checks
        .iter()
        .find(|(name, _)| git_dir.join(name).exists())
        .map(|(_, op)| *op)
}

#[derive(Default)]
struct GitConfigScan {
    remote_url: Option<String>,
    bare: bool,
}

/// Whether this git directory belongs to a linked worktree rather than to the
/// repository itself. The `commondir` pointer beside HEAD is what git leaves
/// to say so.
fn is_linked_worktree(git_dir: &Path) -> bool {
    git_dir.join("commondir").is_file()
}

/// The git directory shared by every worktree of a repository, which is where
/// `config` actually lives.
///
/// A linked worktree's own git dir (`.git/worktrees/<name>`) holds its HEAD,
/// index and refs, but no `config` — that one file is shared, and reached
/// through the `commondir` pointer. Reading config from the worktree's own
/// directory finds nothing at all, which is why every linked worktree used to
/// report "no remote configured" no matter what its remote was.
fn common_git_dir(git_dir: &Path) -> PathBuf {
    let Ok(body) = std::fs::read_to_string(git_dir.join("commondir")) else {
        return git_dir.to_path_buf();
    };
    let target = PathBuf::from(body.trim());
    if target.is_absolute() {
        target
    } else {
        git_dir.join(target)
    }
}

/// For a linked worktree, the checkout it was added from.
///
/// The shared git dir is either `<main checkout>/.git`, in which case the
/// checkout is its parent, or a bare repo, which is its own answer. Either
/// way it's read off the `commondir` pointer, so it costs one small file.
fn worktree_origin(git_dir: &Path) -> Option<PathBuf> {
    if !is_linked_worktree(git_dir) {
        return None;
    }
    let common = common_git_dir(git_dir);
    // `commondir` is usually `../..`, so the joined path needs resolving
    // before its last segment means anything.
    let common = common.canonicalize().unwrap_or(common);
    if common.file_name().is_some_and(|n| n == ".git") {
        common.parent().map(Path::to_path_buf)
    } else {
        Some(common)
    }
}

/// Canonical repository origin for fetching: the main checkout (or bare
/// container) when the common git dir ends in `.git`, the canonical common git
/// dir itself for `.bare` / `--separate-git-dir` / standalone bare repos, and
/// the canonicalised checkout path as a fallback. Grouping fetches by this key
/// ensures linked worktrees share one `git fetch` and always update the shared
/// `FETCH_HEAD`.
pub fn fetch_origin(root: &Path) -> PathBuf {
    if let Ok(git_dir) = resolve_git_dir(root) {
        let common = common_git_dir(&git_dir);
        let common = common.canonicalize().unwrap_or(common);
        if common.file_name().is_some_and(|n| n == ".git") {
            if let Some(parent) = common.parent() {
                return parent.to_path_buf();
            }
        }
        return common;
    }
    root.canonicalize().unwrap_or_else(|_| root.to_path_buf())
}

/// A repository and every linked worktree it has right now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Family {
    /// The checkout the worktrees were added from: the main working tree, or
    /// the bare repo when there isn't one. The same path a member's
    /// `worktree_of` names.
    pub origin: PathBuf,
    /// The origin itself followed by each linked worktree still on disk,
    /// all canonical.
    pub members: Vec<PathBuf>,
}

/// Find the repository a checkout belongs to, and all of its worktrees.
///
/// Read straight from git's own bookkeeping rather than from a walk: every
/// linked worktree has a `worktrees/<name>/gitdir` file in the shared git dir
/// naming its `.git` file, so the list costs one small directory read. A
/// worktree whose directory has gone (removed by hand, not pruned yet) is
/// left out, the same as a walk would leave it out.
pub fn worktree_family(root: &Path) -> Option<Family> {
    let git_dir = resolve_git_dir(root).ok()?;
    let common = common_git_dir(&git_dir);
    let common = common.canonicalize().unwrap_or(common);
    let origin = if common.file_name().is_some_and(|n| n == ".git") {
        common.parent()?.to_path_buf()
    } else {
        common.clone()
    };

    let mut members = vec![origin.clone()];
    let mut linked: Vec<PathBuf> = std::fs::read_dir(common.join("worktrees"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let body = std::fs::read_to_string(entry.path().join("gitdir")).ok()?;
            // Relative under `worktree.useRelativePaths`, from this entry.
            let dot_git = entry.path().join(body.trim());
            let checkout = dot_git.parent()?;
            checkout.join(".git").exists().then_some(())?;
            Some(
                checkout
                    .canonicalize()
                    .unwrap_or_else(|_| checkout.to_path_buf()),
            )
        })
        .collect();
    linked.sort();
    linked.dedup();
    linked.retain(|p| *p != origin);
    members.extend(linked);
    Some(Family { origin, members })
}

/// Pull the bits of `.git/config` worth having without paying for a `git
/// config` process. `origin` wins if present, otherwise the first remote found.
fn scan_git_config(git_dir: &Path) -> GitConfigScan {
    let mut scan = GitConfigScan::default();
    // `core.bare` describes the repository, but a linked worktree of a bare
    // repo has a working tree of its own -- only the checkout that owns the
    // git directory can be the bare one. Settled before reading anything,
    // because the config below is the *shared* one and would say `true`.
    let linked = is_linked_worktree(git_dir);
    let body = match std::fs::read_to_string(common_git_dir(git_dir).join("config")) {
        Ok(b) => b,
        Err(_) => return scan,
    };

    let mut section = String::new();
    let mut subsection = String::new();
    let mut first_remote: Option<String> = None;

    for line in body.lines() {
        let line = line.trim();
        if line.starts_with('[') && line.ends_with(']') {
            let inner = &line[1..line.len() - 1];
            match inner.split_once(' ') {
                Some((s, sub)) => {
                    section = s.trim().to_ascii_lowercase();
                    subsection = sub.trim().trim_matches('"').to_string();
                }
                None => {
                    section = inner.trim().to_ascii_lowercase();
                    subsection.clear();
                }
            }
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let value = value.trim().to_string();

        if section == "core" && key == "bare" {
            scan.bare = value.eq_ignore_ascii_case("true");
        }
        if section == "remote" && key == "url" {
            if subsection == "origin" {
                scan.remote_url = Some(value.clone());
            } else if first_remote.is_none() {
                first_remote = Some(value);
            }
        }
    }
    if scan.remote_url.is_none() {
        scan.remote_url = first_remote;
    }
    if linked {
        scan.bare = false;
    }
    scan
}

/// When this repo last fetched, from `FETCH_HEAD`'s mtime, or `None` if it
/// never has.
///
/// Read off the filesystem rather than tracked by this tool, because the
/// question is "when did anything last talk to the remote", not "when did
/// drydock last talk to it". Git rewrites `FETCH_HEAD` on every fetch and
/// every pull, so a fetch you ran yourself in a terminal counts, which is the
/// honest answer and the one that stops this from nagging about a repo you
/// just pulled.
///
/// `None` is a real answer too: `git clone` doesn't write `FETCH_HEAD`, so a
/// fresh clone that's never fetched has none, and its "behind" count has
/// never been checked against anything.
fn last_fetch_at(git_dir: &Path) -> Option<i64> {
    mtime_secs(&common_git_dir(git_dir).join("FETCH_HEAD"))
}

/// The remote URL without probing the repo, for callers that only need to
/// know whether there's anything to fetch. One file read, no process: the
/// fetch phase runs before tier 1 has established anything, and spawning a
/// `git fetch` per remote-less repo to watch it no-op is a few hundred
/// processes to learn what `.git/config` already says.
pub fn quick_remote_url(root: &Path) -> Option<String> {
    scan_git_config(&resolve_git_dir(root).ok()?).remote_url
}

/// Compare the top version heading in the changelog against the tags that
/// exist. A changelog sitting above its newest tag is an in-flight release.
fn read_changelog(root: &Path, refs: &RefsInfo, cfg: &ReleaseConfig) -> Option<ChangelogInfo> {
    let path = cfg
        .changelog_files
        .iter()
        .map(|f| root.join(f))
        .find(|p| p.is_file())?;
    let body = std::fs::read_to_string(&path).ok()?;

    let mut versions: Vec<String> = Vec::new();
    for line in body.lines().take(400) {
        if let Some(v) = parse_changelog_version(line) {
            versions.push(v);
            if versions.len() >= 12 {
                break;
            }
        }
    }
    let top = versions.first()?.clone();

    let tag_matches = |v: &str| {
        refs.newest_tag.is_some()
            && (refs
                .described_tag
                .as_ref()
                .is_some_and(|t| tag_eq_version(&t.name, v))
                || refs
                    .newest_tag
                    .as_ref()
                    .is_some_and(|t| tag_eq_version(&t.name, v)))
    };

    let tagged = tag_matches(&top);
    // Count the leading run of versions that have no tag yet. More than one
    // means release blocks have stacked up instead of being consolidated.
    let unreleased_blocks = versions.iter().take_while(|v| !tag_matches(v)).count() as u32;

    Some(ChangelogInfo {
        version: top,
        tagged,
        unreleased_blocks,
    })
}

/// Recognise a changelog version heading. Covers `# 1.2.3`, `## [1.2.3]`,
/// `# v1.2.3 - date`, and the bare `1.2.3` headings Grav plugins use.
fn parse_changelog_version(line: &str) -> Option<String> {
    let t = line.trim();
    if t.is_empty() {
        return None;
    }
    let t = t.trim_start_matches('#').trim();
    let t = t.trim_start_matches('[');
    let token = t.split_whitespace().next()?;
    let token = token
        .trim_end_matches(']')
        .trim_end_matches(':')
        .trim_start_matches('v');
    let mut chars = token.chars();
    if !chars.next()?.is_ascii_digit() {
        return None;
    }
    if !token.contains('.') {
        return None;
    }
    if !token
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+' | '_'))
    {
        return None;
    }
    Some(token.to_string())
}

fn tag_eq_version(tag: &str, version: &str) -> bool {
    tag.trim_start_matches('v') == version.trim_start_matches('v')
}

// ---------------------------------------------------------------------------
// Remote freshness
// ---------------------------------------------------------------------------

/// Fetch, so "behind" counts mean something.
///
/// Everything else in this module is local and free. This is not: it hits the
/// network, and against a few hundred repos that is real traffic. So it only
/// ever happens on request or on a long timer, credential prompts are refused
/// rather than left to block, and a hung remote is capped by its own timeout
/// instead of the general one.
///
/// Tags come along, by git's ordinary auto-follow: a tag pointing at a commit
/// we just fetched is fetched with it. This used to pass `--no-tags`, which
/// made a fetch refresh the branch half of the table and quietly leave the
/// release half stale -- a tag pushed from another machine never arrived, so
/// a repo went on reporting `needs release` for work that had already been
/// released. Auto-follow costs nothing beyond the refs already coming down.
///
/// Not `--prune-tags`, though, which is the same argument in reverse: it
/// deletes local tags the remote doesn't have, and a tag you cut but haven't
/// pushed is exactly what `needs release` is built to find. Pruning branches
/// is safe because a remote-tracking branch is a copy of the remote's; a tag
/// is not.
pub async fn fetch(root: &Path, timeout: Duration) -> Result<()> {
    // Bare repositories and standalone common git dirs (e.g. `.bare` or
    // `--separate-git-dir`) must be addressed via `--git-dir` rather than
    // `-C`, or git refuses them when `safe.bareRepository=explicit` is set.
    let explicit_git_dir = match resolve_git_dir(root) {
        Ok(git_dir) if scan_git_config(&git_dir).bare => Some(git_dir),
        Ok(_) => None,
        Err(_) if root.join("HEAD").is_file() => Some(root.to_path_buf()),
        Err(_) => None,
    };
    let mut cmd = Command::new("git");
    cmd.arg("--no-optional-locks");
    match explicit_git_dir {
        Some(git_dir) => {
            cmd.arg("--git-dir").arg(git_dir);
        }
        None => {
            cmd.arg("-C").arg(root);
        }
    }
    cmd.args([
        "-c",
        "credential.interactive=false",
        "fetch",
        "--all",
        "--prune",
        "--quiet",
    ])
    .env("GIT_OPTIONAL_LOCKS", "0")
    .env("GIT_TERMINAL_PROMPT", "0")
    .env("GIT_ASKPASS", "")
    .env("SSH_ASKPASS", "")
    .env("LC_ALL", "C")
    .stdin(std::process::Stdio::null())
    .kill_on_drop(true);

    let output = tokio::time::timeout(timeout, cmd.output())
        .await
        .map_err(|_| anyhow!("fetch timed out after {}s", timeout.as_secs()))?
        .context("Running git fetch")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(anyhow!(
            "fetch failed: {}",
            if stderr.is_empty() {
                "no output".to_string()
            } else {
                stderr.lines().next().unwrap_or("").to_string()
            }
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Tier 2: the working tree
// ---------------------------------------------------------------------------

pub async fn probe_work(root: &Path, cfg: &StatusConfig) -> Result<WorkInfo> {
    // No `--branch`: that makes git compute ahead/behind with a revwalk, and
    // tier 1 already has those numbers from the tracking refs.
    let raw = run_git(
        root,
        &[
            "status",
            "--porcelain=v2",
            cfg.untracked.as_git_arg(),
            "--ignore-submodules=dirty",
        ],
    )
    .await?;

    let unchanged = unchanged_after_filter(root, &raw).await;

    let mut info = WorkInfo {
        staged: 0,
        unstaged: 0,
        untracked: 0,
        conflicts: 0,
        newest_mtime: None,
        files: Vec::new(),
        truncated: false,
    };

    for line in raw.lines() {
        let Some((tag, rest)) = line.split_once(' ') else {
            continue;
        };
        let (path, code, kind) = match tag {
            // 1 <XY> <sub> <mH> <mI> <mW> <hH> <hI> <path>
            // 2 <XY> <sub> <mH> <mI> <mW> <hH> <hI> <X><score> <path><tab><orig>
            "1" | "2" => {
                let leading = if tag == "2" { 9 } else { 8 };
                let path = field_tail(rest, leading);
                let xy = rest.get(..2).unwrap_or("..");
                let mut chars = xy.chars();
                let x = chars.next().unwrap_or('.');
                let mut y = chars.next().unwrap_or('.');
                if unchanged.contains(line) {
                    y = '.';
                    if x == '.' {
                        continue;
                    }
                }
                if x != '.' {
                    info.staged += 1;
                }
                if y != '.' {
                    info.unstaged += 1;
                }
                let kind = if y != '.' {
                    ChangeKind::Unstaged
                } else {
                    ChangeKind::Staged
                };
                (path, format!("{x}{y}"), kind)
            }
            // u <XY> <sub> <m1> <m2> <m3> <mW> <h1> <h2> <h3> <path>
            "u" => {
                info.conflicts += 1;
                let path = field_tail(rest, 10);
                let xy = rest.get(..2).unwrap_or("UU");
                (path, xy.to_string(), ChangeKind::Conflicted)
            }
            "?" => {
                info.untracked += 1;
                (rest.to_string(), "??".to_string(), ChangeKind::Untracked)
            }
            _ => continue,
        };

        if info.files.len() < cfg.max_files {
            info.files.push(ChangedFile {
                path,
                code,
                kind,
                mtime: None,
            });
        } else {
            info.truncated = true;
        }
    }

    stat_changed_files(root, &mut info);
    Ok(info)
}

/// The status records that name a file whose content, put through its clean
/// filter, is already what the index holds.
///
/// When a file's size differs from the one in the index, git calls it modified
/// without running the filter, and goes on doing so until something refreshes
/// the index. So a filter that strips lines leaves a file showing as modified
/// with an empty diff and nothing to commit. Hashing the file through the
/// filter is the same comparison `git add` would make.
///
/// `git diff` gets this right too, but it rewrites the index as it goes, even
/// with `--no-optional-locks`.
///
/// Anything that can't be checked stays reported as git had it.
async fn unchanged_after_filter<'a>(root: &Path, raw: &'a str) -> HashSet<&'a str> {
    let modified: Vec<Modified> = raw.lines().filter_map(Modified::parse).collect();
    let Some(attrs) = paths_through(root, &["check-attr", "--stdin", "filter"], &modified).await
    else {
        return HashSet::new();
    };

    let filtered: Vec<Modified> = modified
        .into_iter()
        .zip(&attrs)
        .filter(|(_, attr)| has_lossy_filter(attr))
        .map(|(file, _)| file)
        .collect();
    if filtered.len() > FILTER_CHECK_LIMIT {
        return HashSet::new();
    }
    let Some(hashes) = paths_through(root, &["hash-object", "--stdin-paths"], &filtered).await
    else {
        return HashSet::new();
    };

    filtered
        .iter()
        .zip(&hashes)
        .filter(|(file, hash)| file.index_hash == hash.as_str())
        .map(|(file, _)| file.line)
        .collect()
}

/// Whether a `check-attr` line, `<path>: filter: <value>`, names a filter that
/// could make a changed file come out the same.
///
/// Not Git LFS or git-annex: they store a copy of whatever they clean, so
/// hashing a file through them would write to the repo. They're also lossless,
/// so a file of a different size really has changed. Matched by the driver
/// names `git lfs track` and `git annex init` write.
fn has_lossy_filter(attr: &str) -> bool {
    let value = attr.rsplit(": ").next().unwrap_or("");
    !matches!(value, "unspecified" | "unset" | "set" | "lfs" | "annex")
}

/// Feed the files' paths to a git command that answers with one line each.
/// `None` when there is nothing to ask, or the answer doesn't line up.
///
/// Paths go in as status printed them: git quotes the awkward ones the same way
/// in both directions.
async fn paths_through(root: &Path, args: &[&str], files: &[Modified<'_>]) -> Option<Vec<String>> {
    if files.is_empty() {
        return None;
    }
    let input: String = files.iter().map(|f| format!("{}\n", f.path)).collect();
    let out = run_git_with_input(root, args, &input).await.ok()?;
    let lines: Vec<String> = out.lines().map(str::to_string).collect();
    (lines.len() == files.len()).then_some(lines)
}

/// A status record for a regular file whose unstaged change, if it has one, is
/// to its content alone.
struct Modified<'a> {
    line: &'a str,
    path: String,
    index_hash: &'a str,
}

impl<'a> Modified<'a> {
    fn parse(line: &'a str) -> Option<Self> {
        let (tag, rest) = line.split_once(' ')?;
        let leading = match tag {
            "1" => 8,
            "2" => 9,
            _ => return None,
        };
        // <XY> <sub> <mH> <mI> <mW> <hH> <hI> ...
        let fields: Vec<&str> = rest.splitn(8, ' ').collect();
        let [xy, _, _, index_mode, work_mode, _, index_hash, _] = fields[..] else {
            return None;
        };
        // Regular files only: `hash-object` would follow a symlink.
        if !xy.ends_with('M') || index_mode != work_mode || !work_mode.starts_with("100") {
            return None;
        }
        Some(Self {
            line,
            path: field_tail(rest, leading),
            index_hash,
        })
    }
}

/// Take the final field of a porcelain v2 record, given how many
/// space-separated fields precede the path. Paths can contain spaces, and for
/// rename records a tab separates the new path from the original.
fn field_tail(rest: &str, field_count: usize) -> String {
    rest.splitn(field_count, ' ')
        .last()
        .unwrap_or("")
        .split('\t')
        .next()
        .unwrap_or("")
        .to_string()
}

/// Timestamp the changed files.
///
/// This is what makes "modified in the last hour" work at all: a working-tree
/// edit touches nothing under `.git`, so a dirty repo's real activity time can
/// only come from the files themselves. Status already named them, so this is
/// a handful of stat calls on the repos that have changes and nothing at all
/// on the ones that don't.
fn stat_changed_files(root: &Path, info: &mut WorkInfo) {
    let mut newest: Option<i64> = None;
    for file in info.files.iter_mut() {
        let path = root.join(file.path.trim_end_matches('/'));
        if let Some(m) = mtime_secs(&path) {
            file.mtime = Some(m);
            newest = Some(newest.map_or(m, |n: i64| n.max(m)));
        }
    }
    info.newest_mtime = newest;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ReleaseState, RepoStatus};

    fn git(cwd: &Path, args: &[&str]) {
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
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }

    // Ignoring a file through `.git/info/exclude` changes what `git status`
    // reports without touching HEAD or the index, so the key has to move with
    // it or a cached scan keeps counting the file as untracked.
    #[test]
    fn editing_info_exclude_changes_the_work_key() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-q", "-b", "main", "."]);
        let exclude = root.join(".git/info/exclude");
        let set_mtime = |secs: u64| {
            std::fs::File::options()
                .write(true)
                .open(&exclude)
                .unwrap()
                .set_modified(UNIX_EPOCH + Duration::from_secs(secs))
                .unwrap();
        };

        set_mtime(1_000);
        let before = work_key(root, None);
        std::fs::write(&exclude, ".DS_Store\n").unwrap();
        set_mtime(2_000);
        let after = work_key(root, None);

        assert_ne!(before, after);
        assert_eq!(before.info_exclude_mtime, Some(1_000));
        assert_eq!(after.info_exclude_mtime, Some(2_000));
    }

    // Git calls a file modified when its size differs from the index, without
    // running its clean filter. A filter that strips lines then leaves it
    // modified with nothing to commit, which isn't work anyone can act on.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_file_its_clean_filter_makes_unchanged_is_not_dirty() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let write = |name: &str, text: &str| std::fs::write(root.join(name), text).unwrap();
        git(root, &["init", "-q", "-b", "main", "."]);
        git(root, &["config", "filter.strip.clean", "sed /noise/d"]);
        git(root, &["config", "filter.same.clean", "cat"]);
        write(".gitattributes", "*.txt filter=strip\n*.lnk filter=same\n");

        let names = [
            "plain.txt",
            "a space.txt",
            "colon: filter: x.txt",
            "q\"t.txt",
        ];
        for name in names {
            write(name, "keep\n");
        }
        for name in ["real.txt", "both.txt", "mode.txt", "none.md"] {
            write(name, "keep\n");
        }
        std::os::unix::fs::symlink("none.md", root.join("link.lnk")).unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-qm", "init"]);

        for name in names {
            write(name, "keep\nnoise\n");
        }
        let cfg = StatusConfig::default();
        let index = root.join(".git/index");
        let stamp = || std::fs::metadata(&index).unwrap().modified().unwrap();
        let before = stamp();
        let raw = run_git(root, &["status", "--porcelain=v2"]).await.unwrap();
        assert_eq!(raw.lines().count(), names.len(), "the premise: {raw}");

        let info = probe_work(root, &cfg).await.unwrap();
        assert_eq!((info.staged, info.unstaged), (0, 0), "{:?}", info.files);
        assert!(info.files.is_empty());
        assert_eq!(stamp(), before, "the index must not be rewritten");

        // Real changes still count, whatever else is going on with the file.
        write("real.txt", "keep\nmore\n");
        write("none.md", "keep\nnoise\n");
        write("mode.txt", "keep\nnoise\n");
        let exec = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(root.join("mode.txt"), exec).unwrap();
        // The new target holds what the old link's blob did, which is what
        // following the link would compare.
        write("target", "none.md");
        std::fs::remove_file(root.join("link.lnk")).unwrap();
        std::os::unix::fs::symlink("target", root.join("link.lnk")).unwrap();
        // Staged for real, then noise on top: only the staged half is left.
        write("both.txt", "keep\nstaged\n");
        git(root, &["add", "both.txt"]);
        write("both.txt", "keep\nstaged\nnoise\n");

        let info = probe_work(root, &cfg).await.unwrap();
        let mut got: Vec<_> = info
            .files
            .iter()
            .map(|f| (f.path.as_str(), f.code.as_str()))
            .collect();
        got.sort();
        assert_eq!(
            got,
            [
                ("both.txt", "M."),
                ("link.lnk", ".M"),
                ("mode.txt", ".M"),
                ("none.md", ".M"),
                ("real.txt", ".M"),
                ("target", "??"),
            ]
        );
        assert_eq!((info.staged, info.unstaged), (1, 4));

        // A filter that can't run proves nothing.
        git(root, &["config", "filter.strip.clean", "false"]);
        git(root, &["config", "filter.strip.required", "true"]);
        let info = probe_work(root, &cfg).await.unwrap();
        assert!(info.files.iter().any(|f| f.path == "plain.txt"));
    }

    // Past the limit nothing is hashed, and asking which of a great many files
    // have a filter must not fill one pipe while git waits on the other.
    #[tokio::test]
    async fn a_great_many_filtered_files_are_left_as_git_reports_them() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-q", "-b", "main", "."]);
        git(root, &["config", "filter.strip.clean", "sed /noise/d"]);
        // Committed before the filter applies, so setup doesn't run it.
        let names: Vec<String> = (0..2_000)
            .map(|i| format!("{}-{i}.txt", "long".repeat(25)))
            .collect();
        for name in &names {
            std::fs::write(root.join(name), "keep\n").unwrap();
        }
        git(root, &["add", "."]);
        git(root, &["commit", "-qm", "init"]);
        std::fs::write(root.join(".gitattributes"), "*.txt filter=strip\n").unwrap();
        for name in &names {
            std::fs::write(root.join(name), "keep\nnoise\n").unwrap();
        }

        let info = probe_work(root, &StatusConfig::default()).await.unwrap();
        assert_eq!(info.unstaged as usize, names.len());

        let input = names.join("\n") + "\n";
        let attrs = run_git_with_input(root, &["check-attr", "--stdin", "filter"], &input).await;
        assert_eq!(attrs.unwrap().lines().count(), names.len());
    }

    #[test]
    fn only_a_filter_that_can_drop_content_is_worth_running() {
        assert!(has_lossy_filter("a.ipynb: filter: nbstripout"));
        assert!(has_lossy_filter("x: filter: lfs: filter: strip"));
        assert!(!has_lossy_filter("a.bin: filter: lfs"));
        assert!(!has_lossy_filter("a.iso: filter: annex"));
        assert!(!has_lossy_filter("a.md: filter: unspecified"));
        assert!(!has_lossy_filter(
            "a: filter: strip.md: filter: unspecified"
        ));
    }

    #[test]
    fn the_default_excludes_file_follows_xdg_config_home() {
        assert_eq!(
            default_excludes_file(Some("/x".into()), Some("/h".into())),
            Some(PathBuf::from("/x/git/ignore"))
        );
        assert_eq!(
            default_excludes_file(Some("".into()), Some("/h".into())),
            Some(PathBuf::from("/h/.config/git/ignore"))
        );
        assert_eq!(
            default_excludes_file(None, Some("/h".into())),
            Some(PathBuf::from("/h/.config/git/ignore"))
        );
        assert_eq!(default_excludes_file(None, None), None);
    }

    // A linked worktree's git dir holds HEAD and refs but no `config` -- that
    // one file is shared, and reached through `commondir`. Reading it from the
    // worktree's own directory finds nothing, which made every linked
    // worktree report "no remote configured" whatever its remote actually was.
    #[test]
    fn a_linked_worktree_reads_the_remote_from_the_shared_config() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("main");
        std::fs::create_dir_all(&main).unwrap();
        git(&main, &["init", "-q", "-b", "main", "."]);
        git(
            &main,
            &["remote", "add", "origin", "git@github.com:owner/repo.git"],
        );
        git(&main, &["commit", "-qm", "init", "--allow-empty"]);
        git(&main, &["worktree", "add", "-q", "../side", "-b", "side"]);

        let side = dir.path().join("side");
        assert!(side.join(".git").is_file(), "expected a gitdir pointer");
        let git_dir = resolve_git_dir(&side).unwrap();
        assert!(
            !git_dir.join("config").exists(),
            "the premise: no config in the worktree's own git dir"
        );
        assert_eq!(
            scan_git_config(&git_dir).remote_url.as_deref(),
            Some("git@github.com:owner/repo.git")
        );
    }

    // Issue #15: refreshing one worktree has to reach the rest of its repo,
    // from whichever member the path names, and has to stop listing a
    // worktree the moment it's removed.
    #[test]
    fn a_worktree_family_is_the_same_from_any_member() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("main");
        std::fs::create_dir_all(&main).unwrap();
        git(&main, &["init", "-q", "-b", "main", "."]);
        git(&main, &["commit", "-qm", "init", "--allow-empty"]);
        git(&main, &["worktree", "add", "-q", "../a", "-b", "a"]);
        git(&main, &["worktree", "add", "-q", "../b", "-b", "b"]);

        let canon = |p: &str| dir.path().join(p).canonicalize().unwrap();
        let expected = Family {
            origin: canon("main"),
            members: vec![canon("main"), canon("a"), canon("b")],
        };
        assert_eq!(worktree_family(&main).as_ref(), Some(&expected));
        assert_eq!(worktree_family(&canon("b")).as_ref(), Some(&expected));

        git(&main, &["worktree", "remove", "../a"]);
        assert_eq!(
            worktree_family(&main).unwrap().members,
            vec![canon("main"), canon("b")]
        );

        // Deleted by hand and not pruned yet: git still has the entry, but
        // there's nothing on disk to report on.
        std::fs::remove_dir_all(canon("b")).unwrap();
        assert_eq!(worktree_family(&main).unwrap().members, vec![canon("main")]);
    }

    #[test]
    fn a_bare_repos_family_is_named_for_its_container() {
        let dir = tempfile::tempdir().unwrap();
        let upstream = dir.path().join("upstream");
        std::fs::create_dir_all(&upstream).unwrap();
        git(&upstream, &["init", "-q", "-b", "main", "."]);
        git(&upstream, &["commit", "-qm", "init", "--allow-empty"]);
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(
            &repo,
            &["clone", "-q", "--bare", upstream.to_str().unwrap(), ".git"],
        );
        git(
            &repo,
            &["--git-dir=.git", "worktree", "add", "-q", "trunk", "main"],
        );

        let family = worktree_family(&repo.join("trunk")).unwrap();
        let repo = repo.canonicalize().unwrap();
        assert_eq!(family.origin, repo);
        assert_eq!(family.members, vec![repo.clone(), repo.join("trunk")]);
    }

    // `core.bare` describes the repository, and a linked worktree of a bare
    // repo has a working tree of its own. Reading the shared config without
    // that caveat would call the worktree bare and skip its scan entirely.
    #[test]
    fn a_linked_worktree_of_a_bare_repo_is_not_itself_bare() {
        let dir = tempfile::tempdir().unwrap();
        let upstream = dir.path().join("upstream");
        std::fs::create_dir_all(&upstream).unwrap();
        git(&upstream, &["init", "-q", "-b", "main", "."]);
        git(&upstream, &["commit", "-qm", "init", "--allow-empty"]);

        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(
            &repo,
            &["clone", "-q", "--bare", upstream.to_str().unwrap(), ".git"],
        );
        git(
            &repo,
            &["--git-dir=.git", "worktree", "add", "-q", "trunk", "main"],
        );

        assert!(is_bare(&repo), "the bare repo itself");
        assert!(
            !is_bare(&repo.join("trunk")),
            "its worktree has a working tree"
        );
        // A bare repo kept as `.git` inside its container is named for the
        // container, which is the directory you'd recognise it by.
        assert_eq!(
            worktree_origin(&resolve_git_dir(&repo.join("trunk")).unwrap()),
            Some(repo.canonicalize().unwrap())
        );
        assert_eq!(worktree_origin(&resolve_git_dir(&repo).unwrap()), None);
    }

    // The case from the dashboard: worktrees collected in a `_worktrees`
    // folder, named for the feature rather than the repo, so nothing in the
    // path says which repo each one is a checkout of.
    #[test]
    fn a_linked_worktree_knows_the_checkout_it_came_from() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("grav-theme-kahuna");
        std::fs::create_dir_all(&main).unwrap();
        git(&main, &["init", "-q", "-b", "main", "."]);
        git(&main, &["commit", "-qm", "init", "--allow-empty"]);
        git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "../_worktrees/theme-blocks",
                "-b",
                "feature/theme-blocks",
            ],
        );

        let side = dir.path().join("_worktrees/theme-blocks");
        assert_eq!(
            worktree_origin(&resolve_git_dir(&side).unwrap()),
            Some(main.canonicalize().unwrap())
        );
        // The main checkout is not a worktree of anything.
        assert_eq!(worktree_origin(&resolve_git_dir(&main).unwrap()), None);

        let mut repo = RepoStatus::new(side, "g".into(), "_worktrees/theme-blocks".into());
        repo.refs = Some(RefsInfo {
            worktree_of: worktree_origin(&resolve_git_dir(&repo.root).unwrap()),
            ..sample_refs()
        });
        assert_eq!(repo.display_name(), "grav-theme-kahuna ↳ theme-blocks");
    }

    fn sample_refs() -> RefsInfo {
        RefsInfo {
            head: Head::Branch("main".into()),
            branches: Vec::new(),
            last_commit: None,
            stashes: 0,
            operation: None,
            newest_tag: None,
            described_tag: None,
            commits_since_tag: None,
            since_tag_subjects: Vec::new(),
            tags_orphaned: false,
            index_mtime: None,
            fetched_at: None,
            remote_url: None,
            changelog: None,
            is_bare: false,
            is_shallow: false,
            worktree_of: None,
        }
    }

    #[test]
    fn a_bare_repo_named_dot_git_drops_the_suffix_as_an_origin() {
        let mut repo = RepoStatus::new("/p/g/wt".into(), "g".into(), "wt".into());
        repo.refs = Some(RefsInfo {
            worktree_of: Some("/p/g/project.git".into()),
            ..sample_refs()
        });
        assert_eq!(repo.worktree_origin().as_deref(), Some("project"));
        assert_eq!(repo.name_parts(), ("project".into(), Some("wt".into())));
    }

    #[test]
    fn track_parsing() {
        assert_eq!(parse_track(""), (0, 0, false));
        assert_eq!(parse_track("[ahead 3]"), (3, 0, false));
        assert_eq!(parse_track("[behind 2]"), (0, 2, false));
        assert_eq!(parse_track("[ahead 3, behind 1]"), (3, 1, false));
        assert_eq!(parse_track("[gone]"), (0, 0, true));
    }

    #[test]
    fn changelog_headings() {
        assert_eq!(parse_changelog_version("# 1.2.3"), Some("1.2.3".into()));
        assert_eq!(parse_changelog_version("## [2.0.0]"), Some("2.0.0".into()));
        assert_eq!(
            parse_changelog_version("# v1.7.48 - 2026-01-01"),
            Some("1.7.48".into())
        );
        assert_eq!(
            parse_changelog_version("# 2.0.0-rc.3"),
            Some("2.0.0-rc.3".into())
        );
        assert_eq!(parse_changelog_version("## Unreleased"), None);
        assert_eq!(parse_changelog_version("Some prose line."), None);
        assert_eq!(parse_changelog_version("# 1"), None);
    }

    #[test]
    fn porcelain_paths() {
        // Ordinary change: 8 fields precede the path.
        let rest = "M. N... 100644 100644 100644 abc123 abc123 src/main.rs";
        assert_eq!(field_tail(rest, 8), "src/main.rs");
        // Path containing spaces.
        let rest = "?? some dir/a file.txt";
        assert_eq!(field_tail(rest, 1), "?? some dir/a file.txt");
        // Rename: 9 fields precede, and the original path follows a tab.
        let rest = "R. N... 100644 100644 100644 abc abc R100 new/name.rs\told/name.rs";
        assert_eq!(field_tail(rest, 9), "new/name.rs");
        // Unmerged: 10 fields precede the path.
        let rest = "UU N... 100644 100644 100644 100644 h1 h2 h3 conflicted.rs";
        assert_eq!(field_tail(rest, 10), "conflicted.rs");
    }

    /// Build a repo shaped like a git-flow release: work on `develop`, the
    /// release merged to `master` and tagged there, then the tag merged back
    /// into `develop`.
    fn git_flow_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(path)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.com")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.com")
                .output()
                .expect("git should run");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };

        git(&["init", "-q", "-b", "master"]);
        std::fs::write(path.join("a.txt"), "a").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-qm", "initial"]);

        git(&["checkout", "-q", "-b", "develop"]);
        std::fs::write(path.join("b.txt"), "b").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-qm", "the work being released"]);

        // Release: develop merges to master, tagged there.
        git(&["checkout", "-q", "master"]);
        git(&[
            "merge",
            "-q",
            "--no-ff",
            "develop",
            "-m",
            "Merge release/1.0.0",
        ]);
        git(&["tag", "1.0.0"]);

        // And the tag merges back into develop, which is the whole problem.
        git(&["checkout", "-q", "develop"]);
        git(&[
            "merge",
            "-q",
            "--no-ff",
            "1.0.0",
            "-m",
            "Merge tag '1.0.0' into develop",
        ]);
        dir
    }

    /// A repo rebuilt on a fresh history keeps its old tags, but they describe
    /// code that is no longer here. Those must read as never released, not as
    /// a release the current work has run past.
    #[tokio::test]
    async fn tags_left_over_from_a_previous_life_are_not_releases() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(path)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.com")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.com")
                .output()
                .expect("git should run");
            assert!(out.status.success(), "git {args:?} failed");
        };

        git(&["init", "-q", "-b", "main"]);
        std::fs::write(path.join("old.txt"), "old").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-qm", "the old theme"]);
        git(&["tag", "1.1.0"]);

        // Rewritten from scratch: a fresh root commit, and `main` moved onto it
        // so nothing references the tagged commit any more.
        git(&["checkout", "-q", "--orphan", "rewrite"]);
        git(&["rm", "-rqf", "."]);
        std::fs::write(path.join("new.txt"), "new").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-qm", "rewritten from scratch"]);
        git(&["branch", "-qM", "main"]);

        let refs = probe_refs(path, &Config::default()).await.unwrap();
        assert_eq!(
            refs.newest_tag.as_ref().map(|t| t.name.as_str()),
            Some("1.1.0")
        );
        assert!(refs.described_tag.is_none(), "the tag is unreachable");
        assert!(refs.tags_orphaned, "no branch can reach it either");
        assert!(!refs.tag_off_branch(), "an orphaned tag is not off-branch");

        let mut repo = RepoStatus::new(path.to_path_buf(), "g".into(), "r".into());
        repo.refs = Some(refs);
        assert_eq!(repo.release_state(), ReleaseState::Unreleased);
        assert_eq!(repo.tag_label(), "-");
    }

    /// The same unreachable tag, but still sitting on another branch, is a real
    /// release. Only the checked-out branch has moved off it.
    #[tokio::test]
    async fn a_tag_on_a_sibling_branch_is_still_a_release() {
        let dir = git_flow_repo();
        let path = dir.path();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(path)
                .output()
                .expect("git should run");
            assert!(out.status.success(), "git {args:?} failed");
        };
        // A branch that forked before the release ever happened.
        git(&["checkout", "-q", "-b", "side", "master~1"]);

        let refs = probe_refs(path, &Config::default()).await.unwrap();
        assert!(refs.described_tag.is_none(), "the tag is unreachable");
        assert!(!refs.tags_orphaned, "master still holds it");
    }

    /// A git-flow back-merge must not read as something to release.
    #[tokio::test]
    async fn back_merge_is_not_unreleased_work() {
        let dir = git_flow_repo();
        let cfg = Config::default();

        // The back-merge is genuinely a commit the tag cannot reach, so a raw
        // count sees one. It carries no work, so the reported count is zero.
        let raw = std::process::Command::new("git")
            .args(["rev-list", "--count", "1.0.0..HEAD"])
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&raw.stdout).trim(), "1");

        let refs = probe_refs(dir.path(), &cfg).await.unwrap();
        assert_eq!(refs.described_tag.map(|t| t.name), Some("1.0.0".into()));
        assert_eq!(refs.commits_since_tag, Some(0));
        assert!(refs.since_tag_subjects.is_empty());
    }

    /// A merge that is the only commit after the tag but genuinely changes the
    /// tree must still count. Discounting merges is about the back-merge, and
    /// must never hide real work.
    #[tokio::test]
    async fn a_merge_that_changes_the_tree_still_counts() {
        let dir = git_flow_repo();
        let path = dir.path();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(path)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.com")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.com")
                .output()
                .unwrap();
        };

        // A branch off the tagged commit, merged into develop. The merge is the
        // only thing develop gains that isn't already reachable another way.
        git(&["checkout", "-q", "-b", "hotfix", "1.0.0"]);
        std::fs::write(path.join("fix.txt"), "fix").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-qm", "the hotfix"]);
        git(&["checkout", "-q", "develop"]);
        git(&["merge", "-q", "--no-ff", "hotfix", "-m", "Merge hotfix"]);

        let refs = probe_refs(path, &Config::default()).await.unwrap();
        assert_eq!(
            refs.described_tag.as_ref().map(|t| t.name.as_str()),
            Some("1.0.0")
        );
        assert!(
            refs.commits_since_tag.unwrap_or(0) > 0,
            "a merge that changes the tree must not read as released"
        );
    }

    /// Real work after the tag still counts, back-merge or not.
    #[tokio::test]
    async fn commits_after_the_back_merge_still_count() {
        let dir = git_flow_repo();
        std::fs::write(dir.path().join("c.txt"), "c").unwrap();
        for args in [
            vec!["add", "-A"],
            vec!["commit", "-qm", "a genuine fix after the release"],
        ] {
            std::process::Command::new("git")
                .args(&args)
                .current_dir(dir.path())
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.com")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.com")
                .output()
                .unwrap();
        }

        let refs = probe_refs(dir.path(), &Config::default()).await.unwrap();
        assert_eq!(refs.commits_since_tag, Some(1));
        assert_eq!(
            refs.since_tag_subjects,
            vec!["a genuine fix after the release".to_string()]
        );
    }

    #[test]
    fn tag_version_comparison() {
        assert!(tag_eq_version("1.2.3", "1.2.3"));
        assert!(tag_eq_version("v1.2.3", "1.2.3"));
        assert!(!tag_eq_version("1.2.4", "1.2.3"));
    }
}
