//! Talking to Jujutsu (`jj`).
//!
//! A repo with `.jj` is read exclusively through `jj`, whether colocated or
//! not. If `jj` is missing, too old, or fails on a repo, callers get an error
//! and never fall back to `git`.

use anyhow::{anyhow, Context, Result};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;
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

/// Minimum `jj` version supporting `--no-integrate-operation` and the required
/// revsets (`remote_tags()`, `divergent()`, `conflicts()`).
const MIN_JJ_VERSION: (u32, u32, u32) = (0, 34, 0);

const ROOT_SHORT_ID: &str = "000000000000";

const HEAD_TEMPLATE: &str = concat!(
    r#"if(self.contained_in("@"), "WC", "P") ++ "\x1f" ++ "#,
    r#"change_id.shortest(8) ++ "\x1f" ++ "#,
    r#"commit_id.short(12) ++ "\x1f" ++ "#,
    r#"committer.timestamp().utc().format("%s") ++ "\x1f" ++ "#,
    r#"author.name() ++ "\x1f" ++ "#,
    r#"description.first_line() ++ "\x1f" ++ "#,
    r#"local_bookmarks.map(|b| b.name()).join(",") ++ "\x1f" ++ "#,
    r#"remote_bookmarks.map(|b| b.name() ++ "@" ++ b.remote()).join(",") ++ "\x1f" ++ "#,
    r#"parents.map(|p| p.commit_id().short(12)).join(",") ++ "\x1f" ++ "#,
    r#"empty ++ "\n""#,
);

const WORK_TEMPLATE: &str = concat!(
    r#"if(self.contained_in("::(remote_bookmarks() | remote_tags())"), "PUSHED", "LOCAL") "#,
    r#"++ "\n" ++ diff.summary()"#,
);

const UNPUSHED_REVSET: &str =
    "((remote_bookmarks() | remote_tags())..visible_heads()) ~ @ ~ empty()";

/// Build a `jj` command with standard non-interactive flags.
///
/// User jj config is intentionally preserved so custom `revset-aliases."trunk()"`
/// definitions continue to work.
fn jj_command(root: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new("jj");
    cmd.current_dir(root)
        .args(["--no-pager", "--color=never"])
        .args(args)
        .env("LC_ALL", "C")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    cmd
}

async fn run_jj_output(root: &Path, args: &[&str]) -> Result<std::process::Output> {
    let mut cmd = jj_command(root, args);
    tokio::time::timeout(JJ_TIMEOUT, cmd.output())
        .await
        .map_err(|_| anyhow!("jj {} timed out", args.join(" ")))?
        .with_context(|| format!("Running jj {}", args.join(" ")))
}

async fn run_jj(root: &Path, args: &[&str]) -> Result<String> {
    let output = run_jj_output(root, args).await?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(anyhow!(
            "jj {} failed: {}",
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

async fn try_jj(root: &Path, args: &[&str]) -> Option<String> {
    run_jj(root, args).await.ok()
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

/// Verify once per process that `jj` is installed and meets `MIN_JJ_VERSION`.
async fn ensure_available() -> Result<()> {
    static CHECK: OnceCell<Result<(), String>> = OnceCell::const_new();
    let res = CHECK
        .get_or_init(|| async {
            let mut cmd = Command::new("jj");
            cmd.arg("--version")
                .env("LC_ALL", "C")
                .stdin(std::process::Stdio::null())
                .kill_on_drop(true);
            let output = match tokio::time::timeout(JJ_TIMEOUT, cmd.output()).await {
                Ok(Ok(out)) => out,
                Ok(Err(err)) => {
                    return Err(format!("jj is not available: {err}"));
                }
                Err(_) => return Err("jj --version timed out".into()),
            };
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
                return Err(format!("jj --version failed: {stderr}"));
            }
            let stdout = String::from_utf8_lossy(&output.stdout);
            let ver = match parse_jj_version(&stdout) {
                Ok(v) => v,
                Err(err) => return Err(format!("{err:#}")),
            };
            if ver < MIN_JJ_VERSION {
                return Err(format!(
                    "jj {}.{}.{} is too old (need >= {}.{}.{})",
                    ver.0, ver.1, ver.2, MIN_JJ_VERSION.0, MIN_JJ_VERSION.1, MIN_JJ_VERSION.2
                ));
            }
            Ok(())
        })
        .await;
    res.clone().map_err(|msg| anyhow!(msg))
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
/// Captures sorted op head filenames, working-copy checkout and tree_state
/// metadata, colocated `.git/HEAD` and `.git/index` metadata (when present),
/// and external git exclude-file mtimes.
pub fn work_key(root: &Path) -> WorkKey {
    let repo_dir = resolve_repo_dir(root).ok();
    let op_heads = repo_dir.as_deref().map(read_op_heads).unwrap_or_default();

    let wc_dir = root.join(".jj").join("working_copy");
    let checkout = wc_dir.join("checkout");
    let tree_state = wc_dir.join("tree_state");

    let dot_git = root.join(".git");
    let (git_head_mtime, git_index_mtime, git_index_size) = if dot_git.exists() {
        let head = dot_git.join("HEAD");
        let index = dot_git.join("index");
        (
            git::mtime_secs(&head),
            git::mtime_secs(&index),
            git::file_size(&index),
        )
    } else {
        (None, None, None)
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
            op_heads,
            checkout_mtime: git::mtime_secs(&checkout),
            checkout_size: git::file_size(&checkout),
            tree_state_mtime: git::mtime_secs(&tree_state),
            tree_state_size: git::file_size(&tree_state),
            git_head_mtime,
            git_index_mtime,
            git_index_size,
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
            if name.starts_with('.') || name.ends_with(".lock") {
                None
            } else {
                Some(name)
            }
        })
        .collect();
    heads.sort();
    heads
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

fn split_csv(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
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
        local_bookmarks: split_csv(fields[6]),
        remote_bookmarks: split_csv(fields[7]),
        parents: split_csv(fields[8]),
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
// Tier 1: refs, tags, unpushed, behind, and attention counts
// ---------------------------------------------------------------------------

pub async fn probe_refs(root: &Path, cfg: &Config) -> Result<RefsInfo> {
    ensure_available().await?;

    let repo_id = resolve_repo_dir(root)?;
    let is_colocated = root.join(".git").exists();
    let git_dir = resolve_git_dir(&repo_id);
    let remote_url = git_dir
        .as_ref()
        .and_then(|d| git::scan_git_config_file(&d.join("config")).remote_url);
    let fetched_at = git_dir
        .as_ref()
        .and_then(|d| git::mtime_secs(&d.join("FETCH_HEAD")));

    // Run `@ | @-` first so broken repos fail fast before spawning more queries.
    let head_raw = run_jj(
        root,
        &[
            "--ignore-working-copy",
            "log",
            "--no-graph",
            "-r",
            "@ | @-",
            "-T",
            HEAD_TEMPLATE,
        ],
    )
    .await?;

    let rows: Vec<ParsedCommitRow> = head_raw.lines().filter_map(parse_head_row).collect();
    let wc = rows.iter().find(|r| r.is_wc);
    let parents: Vec<&ParsedCommitRow> = rows.iter().filter(|r| !r.is_wc).collect();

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

    let has_remote = remote_url.is_some();
    let behind_revset = cfg.jj.behind_revset.trim().to_string();
    let tag_rev = tag_revset(&cfg.release.tag_pattern);
    let tag_pattern = cfg.release.tag_pattern.clone();

    let (unpushed_attn_raw, behind_raw, bm_conflict_raw, tags_raw) = tokio::join!(
        async {
            if has_remote {
                let revset = format!("({UNPUSHED_REVSET}) | conflicts() | divergent()");
                let tpl = format!(
                    r#"if(self.contained_in("{UNPUSHED_REVSET}"), "U", "") ++ "\t" ++ if(conflict, "C", "") ++ "\t" ++ if(divergent, "D", "") ++ "\t" ++ change_id ++ "\n""#
                );
                try_jj(
                    root,
                    &[
                        "--ignore-working-copy",
                        "log",
                        "--no-graph",
                        "-r",
                        &revset,
                        "-T",
                        &tpl,
                    ],
                )
                .await
            } else {
                let tpl = r#""\t" ++ if(conflict, "C", "") ++ "\t" ++ if(divergent, "D", "") ++ "\t" ++ change_id ++ "\n""#;
                try_jj(
                    root,
                    &[
                        "--ignore-working-copy",
                        "log",
                        "--no-graph",
                        "-r",
                        "conflicts() | divergent()",
                        "-T",
                        tpl,
                    ],
                )
                .await
            }
        },
        async {
            if behind_revset.is_empty() {
                return None;
            }
            let revset = format!("(({behind_revset}) ~ root()) | (@..({behind_revset}))");
            let escaped = escape_jj_string(&behind_revset);
            let tpl = format!(r#"if(self.contained_in("@..({escaped})"), "B", "T") ++ "\n""#);
            try_jj(
                root,
                &[
                    "--ignore-working-copy",
                    "log",
                    "--no-graph",
                    "-r",
                    &revset,
                    "-T",
                    &tpl,
                ],
            )
            .await
        },
        try_jj(
            root,
            &[
                "--ignore-working-copy",
                "bookmark",
                "list",
                "-T",
                r#"if(conflict, name ++ "\t" ++ remote ++ "\n")"#,
            ],
        ),
        async {
            let escaped_tag_rev = escape_jj_string(&tag_rev);
            let tpl = format!(
                r#"tags.map(|t| t.name() ++ "\t" ++ committer.timestamp().utc().format("%s") ++ "\t" ++ if(self.contained_in("heads(::@ & {escaped_tag_rev})"), "H", "")).join("\n") ++ "\n""#
            );
            try_jj(
                root,
                &[
                    "--ignore-working-copy",
                    "log",
                    "--no-graph",
                    "-r",
                    &tag_rev,
                    "-T",
                    &tpl,
                ],
            )
            .await
        }
    );

    let (unpushed, conflicted_commits, divergent_changes) =
        parse_unpushed_and_attention(unpushed_attn_raw.as_deref(), has_remote);

    let behind = behind_raw.as_deref().and_then(parse_behind);

    let conflicted_bookmarks = bm_conflict_raw
        .as_deref()
        .map(parse_conflicted_bookmarks)
        .unwrap_or(0);

    let (newest_tag, described_tag) = parse_tags(tags_raw.as_deref(), &tag_pattern);

    // Only evaluate `heads(::@ & <tag_rev>)..@` when a tag is actually reachable:
    // in jj, `empty_set..@` expands to `::@`.
    let (commits_since_tag, since_tag_subjects) = if described_tag.is_some() {
        let range = format!("(heads(::@ & {tag_rev})..@) ~ empty() ~ merges()");
        let raw = try_jj(
            root,
            &[
                "--ignore-working-copy",
                "log",
                "--no-graph",
                "-r",
                &range,
                "-T",
                r#"description.first_line() ++ "\n""#,
            ],
        )
        .await;
        match raw {
            Some(body) => {
                let lines: Vec<String> = body.lines().map(ToOwned::to_owned).collect();
                let count = lines.len() as u32;
                let subjects = lines.into_iter().take(cfg.release.max_subjects).collect();
                (Some(count), subjects)
            }
            None => (None, Vec::new()),
        }
    } else {
        (None, Vec::new())
    };

    let mut refs = RefsInfo {
        head,
        branches: Vec::new(),
        last_commit,
        stashes: 0,
        operation: None,
        newest_tag,
        described_tag,
        commits_since_tag,
        since_tag_subjects,
        tags_orphaned: false,
        index_mtime: None,
        fetched_at,
        remote_url,
        changelog: None,
        is_bare: false,
        is_shallow: false,
        worktree_of: None,
        jj: Some(JjInfo {
            hold_pin,
            unpushed,
            behind,
            attention: JjAttention {
                conflicted_commits,
                divergent_changes,
                conflicted_bookmarks,
                stale_working_copy: false,
            },
            is_colocated,
            repo_id,
        }),
    };

    if cfg.release.read_changelog {
        refs.changelog = git::read_changelog(root, &refs, &cfg.release);
    }

    Ok(refs)
}

fn parse_unpushed_and_attention(raw: Option<&str>, has_remote: bool) -> (u32, u32, u32) {
    let Some(raw) = raw else {
        return (0, 0, 0);
    };
    let mut unpushed = 0u32;
    let mut conflicted_commits = 0u32;
    let mut divergent_ids = HashSet::new();

    for line in raw.lines() {
        let mut fields = line.splitn(4, '\t');
        let u = fields.next().unwrap_or("");
        let c = fields.next().unwrap_or("");
        let d = fields.next().unwrap_or("");
        let change_id = fields.next().unwrap_or("");
        if has_remote && u == "U" {
            unpushed += 1;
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

fn parse_tags(raw: Option<&str>, pattern: &str) -> (Option<TagInfo>, Option<TagInfo>) {
    let Some(raw) = raw else {
        return (None, None);
    };
    let matcher = git::compile_tag_pattern(pattern);
    let mut all_tags: Vec<(TagInfo, bool)> = Vec::new();
    let mut seen = HashSet::new();

    for line in raw.lines() {
        let line = line.trim_end();
        if line.is_empty() {
            continue;
        }
        let mut fields = line.splitn(3, '\t');
        let name = fields.next().unwrap_or("");
        let at: i64 = fields.next().unwrap_or("0").parse().unwrap_or(0);
        let is_head = fields.next().unwrap_or("") == "H";
        if name.is_empty() {
            continue;
        }
        if let Some(m) = &matcher {
            if !m.is_match(name) {
                continue;
            }
        }
        if seen.insert(name.to_string()) {
            all_tags.push((
                TagInfo {
                    name: name.to_string(),
                    at,
                },
                is_head,
            ));
        }
    }

    let newest = all_tags
        .iter()
        .max_by(|(a, _), (b, _)| a.at.cmp(&b.at).then_with(|| a.name.cmp(&b.name)))
        .map(|(t, _)| t.clone());
    let described = all_tags
        .iter()
        .filter(|(_, is_head)| *is_head)
        .max_by(|(a, _), (b, _)| a.at.cmp(&b.at).then_with(|| a.name.cmp(&b.name)))
        .map(|(t, _)| t.clone());
    (newest, described)
}

// ---------------------------------------------------------------------------
// Tier 2: working-copy snapshot and diff summary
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
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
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
            return Err(anyhow!(
                "jj {} failed: {}",
                args.join(" "),
                if stderr.is_empty() {
                    "no output".into()
                } else {
                    stderr
                }
            ));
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

    let mut lines = raw.lines();
    let Some(first) = lines.next() else {
        return info;
    };
    if first.trim() == "PUSHED" {
        return info;
    }

    for line in lines {
        let Some((code, path)) = parse_diff_summary_line(line) else {
            continue;
        };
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
                path,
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

pub(crate) fn parse_diff_summary_line(line: &str) -> Option<(char, String)> {
    let line = line.trim_end_matches('\r');
    let mut chars = line.chars();
    let code = chars.next()?;
    let sep = chars.next()?;
    if sep != ' ' {
        return None;
    }
    let rest = chars.as_str();
    if rest.is_empty() {
        return None;
    }
    let path = if matches!(code, 'R' | 'C') {
        resolve_rename_dest(rest)
    } else {
        unquote_jj_path(rest)
    };
    Some((code, path))
}

/// Resolve a jj `{old => new}` rename/copy path expression to its destination path.
pub(crate) fn resolve_rename_dest(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after_open = &rest[open + 1..];
        let Some(close) = after_open.find('}') else {
            out.push('{');
            rest = after_open;
            continue;
        };
        let inner = &after_open[..close];
        if let Some((_, new_part)) = inner.split_once(" => ") {
            out.push_str(new_part);
        } else {
            out.push('{');
            out.push_str(inner);
            out.push('}');
        }
        rest = &after_open[close + 1..];
    }
    out.push_str(rest);
    normalize_path_slashes(&unquote_jj_path(&out))
}

fn normalize_path_slashes(path: &str) -> String {
    let mut parts = Vec::new();
    for seg in path.split('/') {
        if !seg.is_empty() {
            parts.push(seg);
        }
    }
    parts.join("/")
}

fn unquote_jj_path(raw: &str) -> String {
    let Some(inner) = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
        return raw.to_string();
    };
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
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

    #[test]
    fn parses_jj_versions() {
        assert_eq!(parse_jj_version("jj 0.48.0\n").unwrap(), (0, 48, 0));
        assert_eq!(
            parse_jj_version("jj 0.34.1-dev+abc123").unwrap(),
            (0, 34, 1)
        );
        assert!(parse_jj_version("jj 0.33.9").unwrap() < MIN_JJ_VERSION);
        assert!(parse_jj_version("not a version").is_err());
    }

    #[test]
    fn parses_diff_summary_and_renames() {
        assert_eq!(
            parse_diff_summary_line("A new file.txt"),
            Some(('A', "new file.txt".into()))
        );
        assert_eq!(
            parse_diff_summary_line("M src/lib.rs"),
            Some(('M', "src/lib.rs".into()))
        );
        assert_eq!(
            parse_diff_summary_line("D gone.txt"),
            Some(('D', "gone.txt".into()))
        );
        assert_eq!(
            parse_diff_summary_line("R {old.txt => new.txt}"),
            Some(('R', "new.txt".into()))
        );
        assert_eq!(
            parse_diff_summary_line("R sub/{b.txt => b2.txt}"),
            Some(('R', "sub/b2.txt".into()))
        );
        assert_eq!(
            parse_diff_summary_line("R {a => b}/file.txt"),
            Some(('R', "b/file.txt".into()))
        );
        assert_eq!(
            parse_diff_summary_line("R sub/{ => nested}/file.txt"),
            Some(('R', "sub/nested/file.txt".into()))
        );
        assert_eq!(
            parse_diff_summary_line("R sub/{old => }/file.txt"),
            Some(('R', "sub/file.txt".into()))
        );
        assert_eq!(
            parse_diff_summary_line("C sub/{a.txt => b.txt}"),
            Some(('C', "sub/b.txt".into()))
        );
        assert_eq!(parse_diff_summary_line(""), None);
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
        let raw = "latest\t200\tH\nv1.2.3\t200\tH\nv1.0.0\t100\t\n";
        let (newest, described) = parse_tags(Some(raw), "*[0-9]*");
        assert_eq!(newest.as_ref().map(|t| t.name.as_str()), Some("v1.2.3"));
        assert_eq!(described.as_ref().map(|t| t.name.as_str()), Some("v1.2.3"));
    }

    #[test]
    fn parse_unpushed_deduplicates_divergent_change_ids() {
        let raw = "U\t\tD\tabcd\nU\tC\tD\tabcd\n\t\tD\tefgh\n";
        let (unpushed, conflicted, divergent) = parse_unpushed_and_attention(Some(raw), true);
        assert_eq!(unpushed, 2);
        assert_eq!(conflicted, 1);
        assert_eq!(divergent, 2);

        let (unpushed_no_remote, _, _) = parse_unpushed_and_attention(Some(raw), false);
        assert_eq!(unpushed_no_remote, 0);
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
        let run = |cwd: &Path, args: &[&str]| {
            let out = std::process::Command::new("jj")
                .current_dir(cwd)
                .args(args)
                .env("JJ_CONFIG", "/dev/null")
                .output()
                .unwrap();
            assert!(out.status.success(), "jj {args:?}: {out:?}");
        };

        let co = dir.path().join("co");
        std::fs::create_dir_all(&co).unwrap();
        run(&co, &["git", "init", "--colocate"]);
        let co_repo = resolve_repo_dir(&co).unwrap();
        assert_eq!(
            resolve_git_dir(&co_repo).unwrap(),
            co.join(".git").canonicalize().unwrap()
        );

        let nc = dir.path().join("nc");
        std::fs::create_dir_all(&nc).unwrap();
        run(&nc, &["git", "init", "--no-colocate"]);
        let nc_repo = resolve_repo_dir(&nc).unwrap();
        assert_eq!(
            resolve_git_dir(&nc_repo).unwrap(),
            nc_repo.join("store/git").canonicalize().unwrap()
        );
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

    fn run_jj_test(cwd: &Path, args: &[&str]) -> String {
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
            .env("JJ_CONFIG", "/dev/null")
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

    #[tokio::test]
    async fn flag_off_ignores_non_colocated_and_keeps_colocated_as_git() {
        let dir = tempfile::tempdir().unwrap();
        let co = dir.path().join("g").join("co");
        let nc = dir.path().join("g").join("nc");
        std::fs::create_dir_all(&co).unwrap();
        std::fs::create_dir_all(&nc).unwrap();
        run_jj_test(&co, &["git", "init", "--colocate"]);
        std::fs::write(co.join("a.txt"), "hi\n").unwrap();
        run_jj_test(&co, &["describe", "-m", "init"]);
        run_jj_test(&nc, &["git", "init", "--no-colocate"]);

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
    async fn probes_clean_dirty_rename_pushed_at_unpushed_and_behind() {
        let dir = tempfile::tempdir().unwrap();
        let remote = dir.path().join("remote.git");
        std::fs::create_dir_all(&remote).unwrap();
        run_git_test(&remote, &["init", "--bare", "-b", "main"]);

        // Colocated repo with remote.
        let co = dir.path().join("g").join("co");
        std::fs::create_dir_all(&co).unwrap();
        run_jj_test(&co, &["git", "init", "--colocate"]);
        run_git_test(&co, &["remote", "add", "origin", remote.to_str().unwrap()]);
        std::fs::write(co.join("a.txt"), "v1\n").unwrap();
        std::fs::create_dir_all(co.join("sub")).unwrap();
        std::fs::write(co.join("sub/b.txt"), "line1\nline2\nline3\n").unwrap();
        run_jj_test(&co, &["describe", "-m", "init"]);
        run_jj_test(&co, &["bookmark", "create", "main", "-r", "@"]);
        run_jj_test(&co, &["git", "push", "--bookmark", "main"]);

        let cfg = jj_cfg(dir.path(), JjSnapshotMode::Unrecorded);
        let (found, _) = crate::discover::discover(&cfg).unwrap();
        let co_disc = found.iter().find(|d| d.name == "co").unwrap();

        // Clean repo with pushed main -> clean, unpushed 0, behind Some(0).
        let clean =
            crate::probe::probe_one(co_disc, &cfg, None, crate::probe::Tier::Full, true).await;
        assert!(clean.error.is_none(), "{:?}", clean.error);
        assert_eq!(clean.state_label(), "clean");
        assert_eq!(clean.unpushed_total(), 0);
        assert_eq!(
            clean.refs.as_ref().unwrap().jj.as_ref().unwrap().behind,
            Some(0)
        );
        assert!(
            clean
                .refs
                .as_ref()
                .unwrap()
                .jj
                .as_ref()
                .unwrap()
                .is_colocated
        );
        assert_eq!(
            clean.refs.as_ref().unwrap().remote_url.as_deref(),
            remote.to_str()
        );
        assert_eq!(crate::column::Column::Behind.cell(&clean, 0, false), "·");

        // Pushed @ on a mutable feature bookmark with file changes reads clean!
        run_jj_test(&co, &["new", "main", "-m", "feat"]);
        std::fs::write(co.join("feat.txt"), "pushed\n").unwrap();
        run_jj_test(&co, &["bookmark", "create", "feat", "-r", "@"]);
        run_jj_test(&co, &["git", "push", "--bookmark", "feat"]);
        // Move @ back onto the pushed mutable commit so @ itself has file changes
        // while being contained in `::(remote_bookmarks() | remote_tags())`.
        run_jj_test(&co, &["edit", "feat"]);
        let pushed_wc =
            crate::probe::probe_one(co_disc, &cfg, None, crate::probe::Tier::Full, true).await;
        assert_eq!(pushed_wc.state_label(), "clean");
        assert_eq!(pushed_wc.dirty_total(), 0);

        // Editing @ makes it dirty, and renames resolve destination path for mtime.
        std::fs::write(co.join("feat.txt"), "edited\n").unwrap();
        std::fs::write(co.join("new.txt"), "new\n").unwrap();
        std::fs::rename(co.join("sub/b.txt"), co.join("sub/b2.txt")).unwrap();
        let dirty =
            crate::probe::probe_one(co_disc, &cfg, None, crate::probe::Tier::Full, true).await;
        assert_eq!(dirty.state_label(), "dirty");
        let work = dirty.work.as_ref().unwrap();
        assert!(work.is_dirty());
        assert!(work.newest_mtime.is_some());
        assert!(work.files.iter().any(|f| f.path == "sub/b2.txt"));

        // Non-colocated repo with no remote -> behind is None (`?`).
        let nc = dir.path().join("g").join("nc");
        std::fs::create_dir_all(&nc).unwrap();
        run_jj_test(&nc, &["git", "init", "--no-colocate"]);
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
        assert!(
            !nc_status
                .refs
                .as_ref()
                .unwrap()
                .jj
                .as_ref()
                .unwrap()
                .is_colocated
        );

        // Second clone pushes a new commit onto remote main -> co is behind by 1.
        let other = dir.path().join("other");
        run_jj_test(
            dir.path(),
            &[
                "git",
                "clone",
                remote.to_str().unwrap(),
                other.to_str().unwrap(),
            ],
        );
        run_jj_test(&other, &["new", "main@origin", "-m", "upstream commit"]);
        std::fs::write(other.join("up.txt"), "up\n").unwrap();
        run_jj_test(&other, &["bookmark", "set", "main", "-r", "@"]);
        run_jj_test(&other, &["git", "push", "--bookmark", "main"]);
        run_jj_test(&co, &["git", "fetch", "--all-remotes"]);

        let behind =
            crate::probe::probe_one(co_disc, &cfg, None, crate::probe::Tier::Full, true).await;
        assert_eq!(
            behind.refs.as_ref().unwrap().jj.as_ref().unwrap().behind,
            Some(1)
        );
        assert_eq!(crate::column::Column::Behind.cell(&behind, 0, false), "1");

        // Unpushed commit on top of feat (excluding @).
        run_jj_test(&co, &["new", "-m", "local work"]);
        std::fs::write(co.join("local.txt"), "x\n").unwrap();
        run_jj_test(&co, &["new"]);
        let unpushed =
            crate::probe::probe_one(co_disc, &cfg, None, crate::probe::Tier::Full, true).await;
        assert!(unpushed.unpushed_total() >= 1);
        assert!(!unpushed.other_branches_unpushed());
        assert_eq!(
            crate::column::Column::Ahead.cell(&unpushed, 0, false),
            unpushed.unpushed_total().to_string()
        );

        // Stage-1 fetch_all skips colocated jj repos.
        let report = crate::probe::fetch_all(std::sync::Arc::new(cfg), vec![co.clone()]).await;
        assert_eq!(report.attempted, 0);
    }

    #[tokio::test]
    async fn attention_states_stay_separate_from_work_counts() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = jj_cfg(dir.path(), JjSnapshotMode::Unrecorded);

        // 1. Conflicted commit (working copy clean).
        let conflict_repo = dir.path().join("g").join("conflict");
        std::fs::create_dir_all(&conflict_repo).unwrap();
        run_jj_test(&conflict_repo, &["git", "init", "--no-colocate"]);
        std::fs::write(conflict_repo.join("f.txt"), "base\n").unwrap();
        run_jj_test(&conflict_repo, &["describe", "-m", "base"]);
        run_jj_test(&conflict_repo, &["new", "-m", "left"]);
        std::fs::write(conflict_repo.join("f.txt"), "left\n").unwrap();
        run_jj_test(&conflict_repo, &["new", "@-", "-m", "right"]);
        std::fs::write(conflict_repo.join("f.txt"), "right\n").unwrap();
        run_jj_test(
            &conflict_repo,
            &["rebase", "-s", "@", "-d", "description(substring:\"left\")"],
        );
        run_jj_test(&conflict_repo, &["new"]);

        // 2. Divergent change via documented `--at-op`.
        let div_repo = dir.path().join("g").join("div");
        std::fs::create_dir_all(&div_repo).unwrap();
        run_jj_test(&div_repo, &["git", "init", "--no-colocate"]);
        std::fs::write(div_repo.join("a.txt"), "1\n").unwrap();
        run_jj_test(&div_repo, &["describe", "-m", "base"]);
        let op = run_jj_test(
            &div_repo,
            &["op", "log", "--no-graph", "-n", "1", "-T", "id"],
        )
        .trim()
        .to_string();
        run_jj_test(&div_repo, &["describe", "-m", "branch A"]);
        run_jj_test(&div_repo, &["--at-op", &op, "describe", "-m", "branch B"]);
        // Move @ to an empty child so work_info is clean.
        run_jj_test(&div_repo, &["new", "root()"]);

        // 3. Stale working copy via plain git commit in a colocated repo.
        let stale_repo = dir.path().join("g").join("stale");
        std::fs::create_dir_all(&stale_repo).unwrap();
        run_jj_test(&stale_repo, &["git", "init", "--colocate"]);
        std::fs::write(stale_repo.join("a.txt"), "1\n").unwrap();
        run_jj_test(&stale_repo, &["describe", "-m", "init"]);
        std::fs::write(stale_repo.join("b.txt"), "2\n").unwrap();
        run_git_test(&stale_repo, &["add", "b.txt"]);
        run_git_test(&stale_repo, &["commit", "-m", "git commit"]);

        // 4. Conflicted bookmark via concurrent remote push + local move.
        let remote = dir.path().join("bm_remote.git");
        std::fs::create_dir_all(&remote).unwrap();
        run_git_test(&remote, &["init", "--bare", "-b", "main"]);
        let bm_repo = dir.path().join("g").join("bm");
        std::fs::create_dir_all(&bm_repo).unwrap();
        run_jj_test(&bm_repo, &["git", "init", "--colocate"]);
        run_git_test(
            &bm_repo,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        std::fs::write(bm_repo.join("a.txt"), "1\n").unwrap();
        run_jj_test(&bm_repo, &["describe", "-m", "init"]);
        run_jj_test(&bm_repo, &["bookmark", "create", "main", "-r", "@"]);
        run_jj_test(&bm_repo, &["git", "push", "--bookmark", "main"]);
        let bm_other = dir.path().join("bm_other");
        run_jj_test(
            dir.path(),
            &[
                "git",
                "clone",
                remote.to_str().unwrap(),
                bm_other.to_str().unwrap(),
            ],
        );
        run_jj_test(&bm_other, &["new", "main@origin", "-m", "remote"]);
        std::fs::write(bm_other.join("r.txt"), "r\n").unwrap();
        run_jj_test(&bm_other, &["bookmark", "set", "main", "-r", "@"]);
        run_jj_test(&bm_other, &["git", "push", "--bookmark", "main"]);
        run_jj_test(&bm_repo, &["new", "-m", "local"]);
        std::fs::write(bm_repo.join("l.txt"), "l\n").unwrap();
        run_jj_test(&bm_repo, &["bookmark", "set", "main", "-r", "@"]);
        run_jj_test(&bm_repo, &["git", "fetch", "--all-remotes"]);

        let (found, _) = crate::discover::discover(&cfg).unwrap();
        let find = |n: &str| found.iter().find(|d| d.name == n).unwrap();

        let c_status =
            crate::probe::probe_one(find("conflict"), &cfg, None, crate::probe::Tier::Full, true)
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
        assert!(!c_status.flags().clean());
        assert!(crate::filter::Filter::Conflicted.matches(&c_status));

        let d_status =
            crate::probe::probe_one(find("div"), &cfg, None, crate::probe::Tier::Full, true).await;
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
        assert!(!d_status.flags().clean());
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
        assert!(!s_status.flags().clean());
        assert!(crate::filter::Filter::Conflicted.matches(&s_status));
        assert!(crate::report::detail(&s_status, 1_000).contains("jj workspace update-stale"));

        let bm_status =
            crate::probe::probe_one(find("bm"), &cfg, None, crate::probe::Tier::Full, true).await;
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
        assert!(crate::filter::Filter::Conflicted.matches(&bm_status));
    }

    #[tokio::test]
    async fn snapshot_modes_cache_key_and_no_git_fallback_on_error() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("g").join("r");
        std::fs::create_dir_all(&repo).unwrap();
        run_jj_test(&repo, &["git", "init", "--colocate"]);
        std::fs::write(repo.join("a.txt"), "1\n").unwrap();

        let heads_before = read_op_heads(&resolve_repo_dir(&repo).unwrap());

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
        let key_before = work_key(&repo);
        let (rec_work, rec_stale) = probe_work(&repo, &off_cfg.status, JjSnapshotMode::Record)
            .await
            .unwrap();
        assert!(!rec_stale);
        assert_eq!(rec_work.total(), 1);
        assert_ne!(
            read_op_heads(&resolve_repo_dir(&repo).unwrap()),
            heads_before
        );
        assert_ne!(work_key(&repo), key_before);

        // Corrupt `.jj/repo` in a colocated repo -> error row, never falls back to git.
        let broken = dir.path().join("g").join("broken");
        std::fs::create_dir_all(&broken).unwrap();
        run_jj_test(&broken, &["git", "init", "--colocate"]);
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
    }
}
