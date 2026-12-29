mod cache;
mod cli;
mod column;
mod commits;
mod config;
mod discover;
mod filter;
mod fmt;
mod gh;
mod git;
mod hold;
mod jj;
mod model;
mod paths;
mod probe;
mod provider;
mod report;
mod tui;
mod watch;

use anyhow::{anyhow, Context, Result};
use clap::Parser;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

use cli::{Cli, Commands, ConfigCommands, ListArgs};
use filter::{Filter, MatchMode, Query, Sort};
use model::RepoStatus;
use probe::{Fetch, Tier};

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    init_tracing(cli.command.is_none());
    // Before anything reads or writes the cache, so a `--root` run doesn't
    // overwrite the fleet's.
    paths::set_cache_namespace(&cli.roots);
    let roots = cli.roots;

    match cli.command {
        None => tui::run(roots).await,
        Some(Commands::List(args)) => cmd_list(args, &roots).await,
        Some(Commands::Status { path, json }) => cmd_status(path, json, &roots).await,
        Some(Commands::Releasable {
            min_commits,
            include_changelog,
            include_held,
            json,
        }) => cmd_releasable(min_commits, include_changelog, include_held, json, &roots).await,
        Some(Commands::Scan {
            path: Some(path),
            fast,
            no_cache,
            fetch,
        }) => cmd_scan_one(&path, fast, no_cache, fetch, &roots).await,
        Some(Commands::Scan {
            path: None,
            fast,
            no_cache,
            fetch,
        }) => cmd_scan(fast, no_cache, fetch, &roots).await,
        Some(Commands::Groups { json }) => cmd_groups(json, &roots).await,
        Some(Commands::Hold { path, note }) => cmd_hold(path, note, &roots).await,
        Some(Commands::Unhold { path }) => cmd_unhold(path, &roots).await,
        Some(Commands::Holds { prune, json }) => cmd_holds(prune, json, &roots).await,
        Some(Commands::Config(c)) => cmd_config(c, &roots),
        Some(Commands::TuiSnapshot {
            width,
            height,
            view,
        }) => {
            print!("{}", tui::snapshot(width, height, &view, roots).await?);
            Ok(())
        }
    }
}

/// Start logging somewhere that won't wreck the output.
///
/// The dashboard owns the terminal, and stderr is not redirected while it
/// runs, so a single warning printed there lands on top of the frame and
/// scrolls the whole thing up. Under the dashboard the log goes to a file
/// instead, and to nowhere at all if that file cannot be opened. Every other
/// command is ordinary CLI output, where stderr is exactly right.
fn init_tracing(dashboard: bool) {
    let filter =
        tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into());
    if !dashboard {
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_writer(std::io::stderr)
            .init();
        return;
    }
    let file = paths::log_file().ok().and_then(|path| {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .ok()
    });
    match file {
        Some(file) => tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_ansi(false)
            .with_writer(std::sync::Mutex::new(file))
            .init(),
        None => tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_writer(std::io::sink)
            .init(),
    }
}

/// Load config, reporting a bad config file rather than dying on it.
fn load_config(roots: &[String]) -> Arc<config::Config> {
    let (cfg, warning) = config::load_or_default(roots);
    if let Some(warning) = warning {
        eprintln!("drydock: using defaults, config could not be read: {warning}");
    }
    for root in config::missing_roots(roots) {
        eprintln!("drydock: --root {root} is not a directory");
    }
    Arc::new(cfg)
}

async fn gather(
    cfg: Arc<config::Config>,
    tier: Tier,
    no_cache: bool,
    fetch: Fetch,
) -> Result<Vec<RepoStatus>> {
    if no_cache {
        let _ = cache::clear();
    }
    announce_fetch(&fetch);
    let fleet = probe::sweep(cfg, tier, fetch, None).await?;
    print_scan_note(&fleet.timings);
    print_fetch_note(&fleet.timings);
    Ok(fleet.repos)
}

/// A fetch across a few hundred remotes is not instant and not free, so say
/// it's happening before it starts rather than leaving the terminal silent.
fn announce_fetch(fetch: &Fetch) {
    match fetch {
        Fetch::Skip => {}
        Fetch::All => eprintln!("drydock: fetching every repo with a remote..."),
        Fetch::Group(group) => eprintln!("drydock: fetching the {group} group..."),
    }
}

/// Say what the fetch phase managed, on stderr so it never contaminates piped
/// output. Failures are worth a word: a repo that couldn't be reached still
/// reports whatever its last fetch left, and silently passing that off as
/// checked is the thing this whole flag exists to stop.
fn print_fetch_note(timings: &probe::Timings) {
    if timings.fetched == 0 && timings.fetch_skipped_jj == 0 {
        return;
    }
    let skipped = if timings.fetch_skipped_jj > 0 {
        format!(
            "skipped {} jj repo{} (set [jj] fetch_fleet = true to include)",
            timings.fetch_skipped_jj,
            if timings.fetch_skipped_jj == 1 {
                ""
            } else {
                "s"
            }
        )
    } else {
        String::new()
    };
    if timings.fetched == 0 {
        eprintln!("drydock: {skipped}");
        return;
    }
    let failed = if timings.fetch_failed > 0 {
        format!(
            ", {} could not be reached and still show their last known counts",
            timings.fetch_failed
        )
    } else {
        String::new()
    };
    let tail = if skipped.is_empty() {
        String::new()
    } else {
        format!("; {skipped}")
    };
    eprintln!(
        "drydock: fetched {} repos in {}{failed}{tail}",
        timings.fetched,
        fmt::duration(timings.fetch)
    );
}

/// A sweep across hundreds of repos takes a moment. Say what it cost, on
/// stderr, so it never contaminates piped output.
fn print_scan_note(timings: &probe::Timings) {
    tracing::debug!(
        repos = timings.repos,
        walk = ?timings.discovery,
        refs = ?timings.refs,
        work = ?timings.work,
        scanned = timings.work_scanned,
        cached = timings.work_cached,
        "sweep complete"
    );
}

fn build_query(args: &ListArgs) -> Result<Query> {
    let mut query = Query {
        match_mode: MatchMode::from_str(&args.match_mode).map_err(|e| anyhow!(e))?,
        sort: Sort::from_str(&args.sort).map_err(|e| anyhow!(e))?,
        reverse: args.reverse,
        group: args.group.clone(),
        search: args.search.clone().unwrap_or_default(),
        ..Query::default()
    };

    for (on, filter) in [
        (args.dirty, Filter::Dirty),
        (args.unpushed, Filter::Unpushed),
        (args.unreleased, Filter::Unreleased),
        (args.needs_release, Filter::NeedsRelease),
        (args.released, Filter::Released),
        (args.held, Filter::Held),
        (args.behind, Filter::Behind),
        (args.conflicted, Filter::Conflicted),
        (args.in_progress, Filter::InProgress),
        (args.detached, Filter::Detached),
        (args.no_remote, Filter::NoRemote),
        (args.no_upstream, Filter::NoUpstream),
        (args.stashed, Filter::Stashed),
        (args.clean, Filter::Clean),
        (args.errored, Filter::Error),
        (args.public, Filter::Public),
        (args.private, Filter::Private),
    ] {
        if on {
            query.filters.push(filter);
        }
    }
    for name in &args.filters {
        query
            .filters
            .push(Filter::from_str(name).map_err(|e| anyhow!(e))?);
    }
    if let Some(since) = &args.since {
        query.set_since(since).map_err(|e| anyhow!(e))?;
    }
    Ok(query)
}

/// What `--fetch` means for one `list` invocation. Narrowed to `--group` when
/// there is one: the rows outside it aren't going to be printed, so fetching
/// them is a few hundred network round trips spent on output nobody asked
/// for.
fn list_fetch(args: &ListArgs) -> Fetch {
    match (args.fetch, &args.group) {
        (false, _) => Fetch::Skip,
        (true, Some(group)) => Fetch::Group(group.clone()),
        (true, None) => Fetch::All,
    }
}

async fn cmd_list(args: ListArgs, roots: &[String]) -> Result<()> {
    let cfg = load_config(roots);
    let query = build_query(&args)?;
    // Resolved before `cfg` is handed to the sweep, which takes ownership.
    let columns = cfg.columns();

    let repos: Vec<RepoStatus> = if args.cached {
        let mut repos: Vec<RepoStatus> = cache::load_for(&cfg).into_values().collect();
        repos.sort_by(|a, b| a.root.cmp(&b.root));
        // The cache carries whatever holds were on these rows when it was
        // written, which is one `drydock hold` out of date the moment one is
        // placed. The file is the authority, so re-stamp from it.
        hold::apply(&mut repos, &hold::load());
        if repos.is_empty() {
            eprintln!("drydock: no cache yet, run `drydock scan` first");
        }
        repos
    } else {
        let tier = if args.fast { Tier::Refs } else { Tier::Full };
        gather(cfg, tier, args.no_cache, list_fetch(&args)).await?
    };

    let now = git::now_unix();
    let mut selected = query.apply(&repos, now);
    if let Some(limit) = args.limit {
        selected.truncate(limit);
    }

    if args.json {
        println!("{}", report::list_json(&selected, now)?);
        return Ok(());
    }

    if selected.is_empty() {
        println!("Nothing matched.");
    } else {
        print!(
            "{}",
            report::list_table(&selected, now, args.paths, &columns)
        );
    }
    let shown = selected.len();
    println!();
    println!("{}", report::summary(&repos, None));
    if shown != repos.len() {
        println!("Showing {shown} of {}.", repos.len());
    }
    Ok(())
}

async fn cmd_status(path: Option<String>, json: bool, roots: &[String]) -> Result<()> {
    let cfg = load_config(roots);
    let (root, vcs) = resolve_repo(path, cfg.jj.enabled)?;

    let (group, name) = split_for_display(&cfg, &root);
    let discovered = discover::Discovered {
        root: root.clone(),
        group,
        name,
        vcs,
    };
    let cached = cache::load_for(&cfg);
    // Forced: one repo asked about by name is worth the scan, and a cached
    // "clean" for a tree the caller just edited is the wrong answer.
    let mut status = probe::probe_one(&discovered, &cfg, cached.get(&root), Tier::Full, true).await;
    hold::apply(std::slice::from_mut(&mut status), &hold::load());

    let now = git::now_unix();
    if json {
        println!("{}", report::detail_json(&status, now)?);
    } else {
        print!("{}", report::detail(&status, now));
    }
    Ok(())
}

async fn cmd_releasable(
    min_commits: u32,
    include_changelog: bool,
    include_held: bool,
    json: bool,
    roots: &[String],
) -> Result<()> {
    let cfg = load_config(roots);
    let repos = gather(cfg, Tier::Full, false, Fetch::Skip).await?;
    let now = git::now_unix();

    let mut selected: Vec<&RepoStatus> = repos
        .iter()
        .filter(|r| {
            let by_commits = r.commits_since_tag() >= min_commits.max(1);
            let by_changelog = include_changelog
                && r.refs
                    .as_ref()
                    .and_then(|refs| refs.changelog.as_ref())
                    .map(|c| !c.tagged)
                    .unwrap_or(false);
            by_commits || by_changelog
        })
        .collect();
    // A hold says "not this batch", so a held repo is left out like a
    // released one unless asked for, the same as `list` and the dashboard.
    let held = selected
        .iter()
        .filter(|r| r.release_state() == model::ReleaseState::Held)
        .count();
    if !include_held {
        selected.retain(|r| r.release_state() != model::ReleaseState::Held);
    }
    filter::sort_repos(&mut selected, Sort::Activity, false);

    if json {
        println!("{}", report::list_json(&selected, now)?);
        return Ok(());
    }

    // Held repos left out, named so an empty or short list isn't mistaken for
    // the whole story.
    let held_note = if include_held || held == 0 {
        String::new()
    } else {
        format!(" {held} held, not shown (--include-held lists them).")
    };

    if selected.is_empty() {
        println!("Nothing has commits past its last tag.{held_note}");
        return Ok(());
    }

    let rows: Vec<Vec<String>> = selected
        .iter()
        .map(|r| {
            let changelog = r
                .refs
                .as_ref()
                .and_then(|refs| refs.changelog.as_ref())
                .map(|c| {
                    if c.tagged {
                        format!("{} (tagged)", c.version)
                    } else if c.unreleased_blocks > 1 {
                        let extra = c.unreleased_blocks - 1;
                        format!(
                            "{} (+{extra} block{})",
                            c.version,
                            if extra == 1 { "" } else { "s" }
                        )
                    } else {
                        format!("{} (untagged)", c.version)
                    }
                })
                .unwrap_or_else(|| "-".into());
            let notes = {
                let mut n = Vec::new();
                if r.flags().dirty {
                    n.push("dirty");
                }
                if r.refs.as_ref().map(|x| x.tag_off_branch()).unwrap_or(false) {
                    n.push("tag off branch");
                }
                if r.unpushed_total() > 0 {
                    n.push("unpushed");
                }
                if n.is_empty() {
                    "·".to_string()
                } else {
                    n.join(", ")
                }
            };
            vec![
                r.slug(),
                r.branch_label(),
                r.tag_label(),
                r.commits_since_tag().to_string(),
                changelog,
                fmt::age(r.activity_at(), now),
                notes,
            ]
        })
        .collect();

    print!(
        "{}",
        report::table(
            &[
                "REPO",
                "BRANCH",
                "LAST TAG",
                "COMMITS",
                "CHANGELOG",
                "AGE",
                "NOTES"
            ],
            &[
                report::Align::Left,
                report::Align::Left,
                report::Align::Left,
                report::Align::Right,
                report::Align::Left,
                report::Align::Right,
                report::Align::Left,
            ],
            &rows,
        )
    );
    println!();
    println!(
        "{} candidate{}.{held_note}",
        selected.len(),
        if selected.len() == 1 { "" } else { "s" }
    );
    Ok(())
}

async fn cmd_scan(fast: bool, no_cache: bool, fetch: bool, roots: &[String]) -> Result<()> {
    let cfg = load_config(roots);
    if no_cache {
        let _ = cache::clear();
    }
    let fetch = if fetch { Fetch::All } else { Fetch::Skip };
    announce_fetch(&fetch);
    let tier = if fast { Tier::Refs } else { Tier::Full };
    let fetched = fetch != Fetch::Skip;
    let fleet = probe::sweep(cfg, tier, fetch, None).await?;
    println!("{}", report::summary(&fleet.repos, Some(&fleet.timings)));
    if fast {
        println!("Working trees were not scanned (--fast).");
    }
    print_fetch_note(&fleet.timings);
    if !fetched {
        let never = fleet.repos.iter().filter(|r| r.never_fetched()).count();
        if never > 0 {
            println!(
                "{never} repos have never fetched, so their behind counts are unchecked. \
                 Run `drydock scan --fetch` to check them."
            );
        }
    }
    Ok(())
}

/// `drydock scan <path>`: refresh one repo and its worktrees in the cache,
/// leaving every other entry as it was.
///
/// The unit is the whole worktree family rather than the one checkout named,
/// because the hooks this exists for (issue #15) fire on a worktree being
/// added or removed, and the only place that change shows is the family's
/// list. A path that has already gone is fine: its cached rows are dropped,
/// and whatever repo they were worktrees of is refreshed in their place.
/// Resolve the combined worktree/workspace family for a checkout, unioning
/// git worktrees and jj workspaces around their shared canonical origin.
///
/// For pure git checkouts, preserves the strict `has no readable .git` error.
async fn resolve_combined_family(
    root: &Path,
    vcs: model::VcsKind,
    jj_enabled: bool,
) -> Result<git::Family> {
    if !vcs.is_jj() {
        let mut fam = git::worktree_family(root)
            .ok_or_else(|| anyhow!("{} has no readable .git", paths::contract(root)))?;
        if jj_enabled && fam.origin.join(".jj").exists() {
            if let Some(jj_fam) = jj::workspace_family(&fam.origin).await {
                for member in jj_fam.members {
                    if !fam.members.contains(&member) {
                        fam.members.push(member);
                    }
                }
            }
        }
        return Ok(fam);
    }

    let origin = jj::workspace_origin(root)
        .unwrap_or_else(|| root.canonicalize().unwrap_or_else(|_| root.to_path_buf()));
    let mut members: Vec<PathBuf> = match jj::workspace_family(root).await {
        Some(fam) => fam.members,
        None => {
            let mut fallback = Vec::new();
            let canonical_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
            if origin.exists() {
                fallback.push(origin.clone());
            }
            if canonical_root != origin && canonical_root.exists() {
                fallback.push(canonical_root);
            }
            fallback
        }
    };
    if origin.join(".git").exists() {
        if let Some(git_fam) = git::worktree_family(&origin) {
            for member in git_fam.members {
                if !members.contains(&member) {
                    members.push(member);
                }
            }
        }
    }
    members.retain(|p| *p != origin);
    members.sort();
    members.dedup();
    let mut all = Vec::with_capacity(members.len() + 1);
    if origin.exists() {
        all.push(origin.clone());
    }
    all.extend(members);
    Ok(git::Family {
        origin,
        members: all,
    })
}

/// Whether a cached sibling row is genuinely gone from disk or detached from
/// its former origin (so live siblings omitted by a partial list are kept).
fn is_sibling_gone(status: &RepoStatus, origin: &Path) -> bool {
    if !status.root.exists() {
        return true;
    }
    if status.vcs.is_jj() {
        if !status.root.join(".jj").exists() {
            return true;
        }
        let origin_repo_id = jj::resolve_repo_dir(origin).ok();
        let member_repo_id = jj::resolve_repo_dir(&status.root).ok();
        if let (Some(o), Some(m)) = (origin_repo_id, member_repo_id) {
            return o != m;
        }
        false
    } else {
        if !status.root.join(".git").exists() {
            return true;
        }
        match git::worktree_family(&status.root) {
            Some(fam) => fam.origin != origin,
            None => false,
        }
    }
}

async fn cmd_scan_one(
    path: &str,
    fast: bool,
    no_cache: bool,
    fetch: bool,
    roots: &[String],
) -> Result<()> {
    let cfg = load_config(roots);
    let started = std::time::Instant::now();
    let target = canonical_or_nearest(&paths::expand(path));
    let mut cache = cache::load_for(&cfg);

    // What the refresh replaces: rows for the gone path, and every family
    // touched, found again from what's on disk now.
    let mut dropped: Vec<RepoStatus> = Vec::new();
    let mut families: Vec<git::Family> = Vec::new();
    if target.exists() {
        let (root, vcs) = find_repo_root(&target, cfg.jj.enabled)
            .ok_or_else(|| anyhow!("{}", missing_repo_message(&target, cfg.jj.enabled)))?;
        families.push(resolve_combined_family(&root, vcs, cfg.jj.enabled).await?);
    } else {
        let gone: Vec<PathBuf> = cache
            .keys()
            .filter(|root| root.starts_with(&target))
            .cloned()
            .collect();
        if gone.is_empty() {
            return Err(anyhow!(
                "Nothing at {}, and no cached repo there to drop",
                paths::contract(&target)
            ));
        }
        for root in gone {
            let status = cache.remove(&root).expect("listed from the cache");
            if let Some(origin) = status.worktree_of() {
                if origin.exists() {
                    let origin_vcs = if cfg.jj.enabled && origin.join(".jj").exists() {
                        model::VcsKind::Jj
                    } else {
                        model::VcsKind::Git
                    };
                    if let Ok(family) =
                        resolve_combined_family(origin, origin_vcs, cfg.jj.enabled).await
                    {
                        if !families.contains(&family) {
                            families.push(family);
                        }
                    }
                }
            }
            dropped.push(status);
        }
    }

    let mut wanted: Vec<discover::Discovered> = Vec::new();
    let mut unlisted: Vec<PathBuf> = Vec::new();
    for family in &families {
        for member in &family.members {
            if wanted.iter().any(|d| d.root == *member) {
                continue;
            }
            match discover::admit(&cfg, member) {
                Some(d) => wanted.push(d),
                None => unlisted.push(member.clone()),
            }
        }
    }

    // Take every cached row for these families out. A member that's still
    // listed keeps its row as the probe's previous answer, which is what lets
    // an unchanged working tree skip its scan; only a row genuinely gone from
    // disk or detached from its origin is reported as dropped.
    let mut previous: std::collections::HashMap<PathBuf, RepoStatus> = Default::default();
    let stale: Vec<PathBuf> = cache
        .values()
        .filter(|r| {
            families.iter().any(|f| {
                f.members.contains(&r.root)
                    || r.root == f.origin
                    || r.worktree_of() == Some(f.origin.as_path())
            })
        })
        .map(|r| r.root.clone())
        .collect();
    for root in stale {
        let status = cache.remove(&root).expect("listed from the cache");
        if wanted.iter().any(|d| d.root == root) {
            if !no_cache {
                previous.insert(root, status);
            }
        } else if let Some(fam) = families.iter().find(|f| {
            f.members.contains(&status.root)
                || status.root == f.origin
                || status.worktree_of() == Some(f.origin.as_path())
        }) {
            if is_sibling_gone(&status, &fam.origin) {
                dropped.push(status);
            } else {
                // Keep live siblings omitted by a partial or single-backend list.
                cache.insert(root, status);
            }
        } else {
            cache.insert(root, status);
        }
    }

    if wanted.is_empty() && dropped.is_empty() {
        return Err(anyhow!(
            "A full scan wouldn't list {} (it's outside the scan roots, or excluded, \
             pruned or too deep), so the cache is unchanged",
            paths::contract(&target)
        ));
    }

    let fetch = if fetch && !wanted.is_empty() {
        // Linked worktrees share their repo's refs, so one fetch per family
        // covers all of them.
        let mut once: Vec<PathBuf> = Vec::new();
        for family in &families {
            if let Some(d) = wanted.iter().find(|d| family.members.contains(&d.root)) {
                once.push(d.root.clone());
            }
        }
        eprintln!("drydock: fetching...");
        Some(probe::fetch_all(cfg.clone(), once).await)
    } else {
        None
    };

    let tier = if fast { Tier::Refs } else { Tier::Full };
    let mut timings = probe::Timings::default();
    let fresh = probe::sweep_repos(
        cfg.clone(),
        wanted,
        previous,
        Arc::new(hold::load()),
        tier,
        &None,
        &mut timings,
    )
    .await;

    let mut repos: Vec<RepoStatus> = cache.into_values().chain(fresh.iter().cloned()).collect();
    repos.sort_by(|a, b| a.root.cmp(&b.root));
    cache::save(&repos)?;

    let names = |rows: &[RepoStatus]| {
        rows.iter()
            .map(|r| r.display_name())
            .collect::<Vec<_>>()
            .join(", ")
    };
    if !fresh.is_empty() {
        println!(
            "Refreshed {} in {}: {}",
            count_of("repo", fresh.len()),
            fmt::duration(started.elapsed()),
            names(&fresh)
        );
    }
    if !dropped.is_empty() {
        println!("Dropped, no longer on disk: {}", names(&dropped));
    }
    for path in unlisted {
        println!(
            "Left out, a full scan wouldn't list it: {}",
            paths::contract(&path)
        );
    }
    if fast && !fresh.is_empty() {
        println!("Working trees were not scanned (--fast).");
    }
    if let Some(report) = fetch {
        if report.failed > 0 {
            println!(
                "The fetch failed for {}, which shows its last known counts.",
                count_of("repo", report.failed)
            );
        }
        if report.skipped_jj > 0 {
            eprintln!(
                "drydock: skipped {} (set [jj] fetch_fleet = true to include)",
                count_of("jj repo", report.skipped_jj)
            );
        }
    }
    Ok(())
}

fn count_of(noun: &str, count: usize) -> String {
    format!("{count} {noun}{}", if count == 1 { "" } else { "s" })
}

/// Canonicalize a path that may no longer exist, by resolving the deepest
/// ancestor that does. A removed worktree has to come out matching the
/// canonical root it was cached under, or nothing would be dropped.
fn canonical_or_nearest(path: &Path) -> PathBuf {
    let mut tail: Vec<&std::ffi::OsStr> = Vec::new();
    let mut current = path;
    loop {
        if let Ok(resolved) = current.canonicalize() {
            return tail.iter().rev().fold(resolved, |p, part| p.join(part));
        }
        match (current.file_name(), current.parent()) {
            (Some(name), Some(parent)) => {
                tail.push(name);
                current = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

async fn cmd_groups(json: bool, roots: &[String]) -> Result<()> {
    let cfg = load_config(roots);
    let repos = gather(cfg, Tier::Full, false, Fetch::Skip).await?;
    if json {
        let now = git::now_unix();
        let views: Vec<_> = repos.iter().map(|r| report::view(r, now)).collect();
        println!("{}", serde_json::to_string_pretty(&views)?);
        return Ok(());
    }
    print!("{}", report::groups_table(&repos));
    println!();
    println!("{}", report::summary(&repos, None));
    Ok(())
}

/// Find a repo the way `status` does, so every command that takes a path
/// agrees about what "." means and about which root a hold is filed under.
fn resolve_repo(path: Option<String>, jj_enabled: bool) -> Result<(PathBuf, model::VcsKind)> {
    let start = match path {
        Some(p) => paths::expand(&p),
        None => std::env::current_dir().context("Reading the current directory")?,
    };
    let start = start.canonicalize().unwrap_or(start);
    find_repo_root(&start, jj_enabled)
        .ok_or_else(|| anyhow!("{}", missing_repo_message(&start, jj_enabled)))
}

fn missing_repo_message(path: &Path, jj_enabled: bool) -> String {
    if jj_enabled {
        format!("No git or jj repo at or above {}", paths::contract(path))
    } else {
        format!("No git repo at or above {}", paths::contract(path))
    }
}

/// Probe one repo's refs. Tier 1 only: a hold is about commits and tags, and
/// nothing here needs a working-tree scan.
async fn probe_refs_only(cfg: &config::Config, root: &Path) -> RepoStatus {
    let (group, name) = split_for_display(cfg, root);
    let vcs = if cfg.jj.enabled && root.join(".jj").exists() {
        model::VcsKind::Jj
    } else {
        model::VcsKind::Git
    };
    let discovered = discover::Discovered {
        root: root.to_path_buf(),
        group,
        name,
        vcs,
    };
    probe::probe_one(&discovered, cfg, None, Tier::Refs, true).await
}

async fn cmd_hold(path: Option<String>, note: Option<String>, roots: &[String]) -> Result<()> {
    let cfg = load_config(roots);
    let (root, _) = resolve_repo(path, cfg.jj.enabled)?;
    let status = probe_refs_only(&cfg, &root).await;

    let Some(sha) = status.hold_pin_sha().map(|s| s.to_string()) else {
        return Err(anyhow!("{} has no commits to hold", paths::contract(&root)));
    };
    // Holding a repo with nothing past its tag would place something that can
    // never suppress anything: the first commit to make it releasable is also
    // the one that lifts the hold.
    if status.release_state_raw() == model::ReleaseState::Released {
        println!(
            "{} is released, with nothing past {}. Nothing to hold.",
            status.slug(),
            status.tag_label()
        );
        return Ok(());
    }

    let mut holds = hold::load();
    let previous = holds.get(&root).cloned();
    holds.set(
        &root,
        hold::Hold {
            sha: sha.clone(),
            branch: status
                .refs
                .as_ref()
                .and_then(|r| r.head.branch().map(|b| b.to_string())),
            tag: status.refs.as_ref().and_then(|r| {
                r.described_tag
                    .as_ref()
                    .or(r.newest_tag.as_ref())
                    .map(|t| t.name.clone())
            }),
            at: git::now_unix(),
            note,
        },
    );
    let file = hold::save(&holds)?;

    let what = match previous {
        Some(prev) if prev.covers(Some(&sha)) => "Still holding",
        Some(_) => "Re-held at the current commit:",
        None => "Held",
    };
    println!(
        "{what} {} at {} ({} past {}).",
        status.slug(),
        sha,
        commits_note(status.commits_since_tag()),
        status.tag_label()
    );
    println!("The next commit lifts it. Written to {}", file.display());
    Ok(())
}

fn commits_note(count: u32) -> String {
    format!("{count} commit{}", if count == 1 { "" } else { "s" })
}

async fn cmd_unhold(path: Option<String>, roots: &[String]) -> Result<()> {
    let cfg = load_config(roots);
    let (root, _) = resolve_repo(path, cfg.jj.enabled)?;
    let mut holds = hold::load();
    match holds.remove(&root) {
        Some(held) => {
            hold::save(&holds)?;
            println!(
                "Lifted the hold on {} (placed at {}).",
                paths::contract(&root),
                held.label()
            );
        }
        None => println!("Nothing is holding {}.", paths::contract(&root)),
    }
    Ok(())
}

/// What one held repo is doing right now. Probing is the only way to know
/// whether a hold still covers HEAD, and there are only ever a handful of
/// these, so each one is asked directly rather than run through a sweep.
struct HeldRepo {
    root: PathBuf,
    hold: hold::Hold,
    /// `None` when the repo is no longer on disk.
    status: Option<RepoStatus>,
}

impl HeldRepo {
    fn active(&self) -> bool {
        match &self.status {
            Some(status) => self.hold.covers(status.hold_pin_sha()),
            None => false,
        }
    }

    fn state(&self) -> &'static str {
        match &self.status {
            None => "repo is gone",
            Some(status) if self.hold.covers(status.hold_pin_sha()) => "holding",
            Some(_) => "lifted, HEAD moved",
        }
    }
}

async fn cmd_holds(prune: bool, json: bool, roots: &[String]) -> Result<()> {
    let cfg = load_config(roots);
    let holds = hold::load();
    if holds.is_empty() {
        if json {
            println!("[]");
        } else {
            println!("Nothing is held. Press h in the dashboard, or run `drydock hold <path>`.");
        }
        return Ok(());
    }

    let mut held: Vec<HeldRepo> = Vec::new();
    for (root, hold) in holds.iter() {
        let status = if root.is_dir() {
            Some(probe_refs_only(&cfg, root).await)
        } else {
            None
        };
        held.push(HeldRepo {
            root: root.clone(),
            hold: hold.clone(),
            status,
        });
    }

    let now = git::now_unix();
    if json {
        #[derive(serde::Serialize)]
        struct Row<'a> {
            path: &'a Path,
            sha: &'a str,
            branch: Option<&'a str>,
            tag: Option<&'a str>,
            at: i64,
            note: Option<&'a str>,
            active: bool,
            state: &'a str,
            head_sha: Option<&'a str>,
        }
        let rows: Vec<Row> = held
            .iter()
            .map(|h| Row {
                path: &h.root,
                sha: &h.hold.sha,
                branch: h.hold.branch.as_deref(),
                tag: h.hold.tag.as_deref(),
                at: h.hold.at,
                note: h.hold.note.as_deref(),
                active: h.active(),
                state: h.state(),
                head_sha: h.status.as_ref().and_then(|s| s.hold_pin_sha()),
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }

    let rows: Vec<Vec<String>> = held
        .iter()
        .map(|h| {
            vec![
                h.status
                    .as_ref()
                    .map(|s| s.slug())
                    .unwrap_or_else(|| paths::contract(&h.root)),
                h.hold.branch.clone().unwrap_or_else(|| "·".into()),
                h.hold.tag.clone().unwrap_or_else(|| "·".into()),
                h.hold.sha.clone(),
                fmt::age(h.hold.at, now),
                h.state().to_string(),
                h.hold.note.clone().unwrap_or_else(|| "·".into()),
            ]
        })
        .collect();

    print!(
        "{}",
        report::table(
            &["REPO", "BRANCH", "TAG", "COMMIT", "HELD", "STATE", "NOTE"],
            &[
                report::Align::Left,
                report::Align::Left,
                report::Align::Left,
                report::Align::Left,
                report::Align::Right,
                report::Align::Left,
                report::Align::Left,
            ],
            &rows,
        )
    );

    let live = held.iter().filter(|h| h.active()).count();
    let spent = held.len() - live;
    println!();
    println!(
        "{live} holding, {spent} lifted{}.",
        if spent > 0 && !prune {
            " — `drydock holds --prune` forgets the lifted ones"
        } else {
            ""
        }
    );

    if prune && spent > 0 {
        let mut holds = holds;
        let keep: Vec<PathBuf> = held
            .iter()
            .filter(|h| h.active())
            .map(|h| h.root.clone())
            .collect();
        holds.retain(|path, _| keep.iter().any(|k| k == path));
        hold::save(&holds)?;
        println!("Pruned {spent}.");
    }
    Ok(())
}

fn cmd_config(command: ConfigCommands, roots: &[String]) -> Result<()> {
    match command {
        ConfigCommands::Path => {
            println!("config  {}", paths::config_file()?.display());
            println!("holds   {}", paths::holds_file()?.display());
            println!("cache   {}", paths::cache_file()?.display());
            Ok(())
        }
        ConfigCommands::Init { force } => {
            let path = paths::config_file()?;
            if path.exists() && !force {
                println!(
                    "{} already exists. Pass --force to overwrite it.",
                    path.display()
                );
                return Ok(());
            }
            let written = config::save(&config::Config::default())?;
            println!("Wrote {}", written.display());
            Ok(())
        }
        ConfigCommands::Show => {
            let (cfg, warning) = config::load_or_default(roots);
            if let Some(warning) = warning {
                eprintln!("drydock: showing defaults, config could not be read: {warning}");
            }
            print!("{}", toml::to_string_pretty(&cfg)?);
            Ok(())
        }
    }
}

/// Walk up from a path looking for a checkout.
fn find_repo_root(start: &Path, jj_enabled: bool) -> Option<(PathBuf, model::VcsKind)> {
    let mut current = if start.is_dir() {
        start.to_path_buf()
    } else {
        start.parent()?.to_path_buf()
    };
    loop {
        if jj_enabled && current.join(".jj").exists() {
            return Some((current, model::VcsKind::Jj));
        }
        if current.join(".git").exists() {
            return Some((current, model::VcsKind::Git));
        }
        current = current.parent()?.to_path_buf();
    }
}

/// Work out the group and name for a repo found outside a normal sweep, so a
/// one-off `status` call labels it the same way the table would.
fn split_for_display(cfg: &config::Config, root: &Path) -> (String, String) {
    // Canonicalized like the walk's roots, since `resolve_repo` hands over a
    // canonical path and a symlinked root would otherwise never match.
    for scan_root in cfg.root_paths() {
        let scan_root = scan_root.canonicalize().unwrap_or(scan_root);
        if root.starts_with(&scan_root) {
            return discover::split_slug(&scan_root, root);
        }
    }
    (
        String::new(),
        root.file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| root.display().to_string()),
    )
}
