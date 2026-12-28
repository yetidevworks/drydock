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
    ChangeKind, ChangedFile, CommitInfo, Head, JjAttention, JjInfo, RefsInfo, TagInfo, WorkInfo,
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
}
