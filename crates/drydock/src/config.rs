//! Configuration, with defaults tuned for a `~/Projects/<org>/<repo>` layout.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::column::Column;
use crate::paths;

/// Directory names never worth descending into. These hold vendored code with
/// its own `.git` dirs, or build output that generates enormous numbers of
/// filesystem events.
pub const DEFAULT_PRUNE: &[&str] = &[
    "node_modules",
    "vendor",
    "target",
    "bower_components",
    "Pods",
    "Carthage",
    ".build",
    ".venv",
    "venv",
    "__pycache__",
    ".terraform",
    "dist",
    "build",
    ".next",
    ".nuxt",
    ".cache",
    ".tox",
    "DerivedData",
];

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Directories to scan. Each immediate subdirectory becomes a "group", and
    /// repos sitting directly in a root are grouped under the root's name.
    pub roots: Vec<String>,
    /// How deep below a root to look for repos.
    pub max_depth: usize,
    /// Descend into a repo looking for more repos. Off by default, which keeps
    /// submodules and vendored checkouts out of the list.
    pub follow_nested_repos: bool,
    /// Follow symlinked directories while scanning. Off by default, so a
    /// symlink into another tree doesn't produce duplicate rows.
    pub follow_symlinks: bool,
    /// Glob patterns matched against the path relative to the root. Anything
    /// matching is skipped entirely.
    pub exclude: Vec<String>,
    /// Extra directory names to prune on top of [`DEFAULT_PRUNE`].
    pub prune: Vec<String>,

    pub refresh: RefreshConfig,
    pub status: StatusConfig,
    pub remote: RemoteConfig,
    pub visibility: VisibilityConfig,
    pub release: ReleaseConfig,
    #[serde(default, skip_serializing_if = "JjConfig::is_default")]
    pub jj: JjConfig,
    pub ui: UiConfig,
    pub keys: KeysConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            roots: vec!["~/Projects".into()],
            max_depth: 4,
            follow_nested_repos: false,
            follow_symlinks: false,
            exclude: vec![
                // Throwaway fixture repos: dozens of tiny checkouts that would
                // otherwise swamp the list.
                "riffle-testbed/**".into(),
                "riffle-pr-testbed/**".into(),
                "riffle-merge-test/**".into(),
            ],
            prune: Vec::new(),
            refresh: RefreshConfig::default(),
            status: StatusConfig::default(),
            remote: RemoteConfig::default(),
            visibility: VisibilityConfig::default(),
            release: ReleaseConfig::default(),
            jj: JjConfig::default(),
            ui: UiConfig::default(),
            keys: KeysConfig::default(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RefreshConfig {
    /// How often to re-walk the roots and re-probe everything, as a backstop
    /// for anything the watcher misses. Every sweep re-discovers, so newly
    /// cloned repos appear on this interval too.
    pub interval: String,
    /// Watch the filesystem and re-probe individual repos as they change.
    pub watch: bool,
    /// How long to coalesce filesystem events before acting on them.
    pub debounce: String,
}

impl Default for RefreshConfig {
    fn default() -> Self {
        Self {
            interval: "5m".into(),
            watch: true,
            debounce: "1s".into(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StatusConfig {
    /// `normal` counts an untracked directory once, `all` counts every file in
    /// it, `no` skips untracked files (and is much faster).
    pub untracked: UntrackedMode,
    /// Concurrent working-tree scans. This work is syscall-bound, so past about
    /// one per core it stops helping.
    pub concurrency: Option<usize>,
    /// How many changed file paths to keep per repo for the detail pane.
    pub max_files: usize,
    /// How long cached working-tree counts stay trusted. The cache key is HEAD
    /// plus the index, and editing a tracked file touches neither, so without
    /// an expiry a repo you edited but never staged reads as clean forever.
    /// `0` rescans on every sweep; empty trusts the key indefinitely.
    pub max_age: String,
}

impl Default for StatusConfig {
    fn default() -> Self {
        Self {
            untracked: UntrackedMode::Normal,
            concurrency: None,
            max_files: 200,
            max_age: "1h".into(),
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum UntrackedMode {
    No,
    Normal,
    All,
}

impl UntrackedMode {
    pub fn as_git_arg(&self) -> &'static str {
        match self {
            UntrackedMode::No => "--untracked-files=no",
            UntrackedMode::Normal => "--untracked-files=normal",
            UntrackedMode::All => "--untracked-files=all",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RemoteConfig {
    /// Periodically fetch, so "behind" counts mean something. Off by default:
    /// it is real network traffic against every remote you own, and a remote
    /// that wants credentials can hang.
    pub fetch: bool,
    pub interval: String,
    pub concurrency: usize,
    pub timeout: String,
}

impl Default for RemoteConfig {
    fn default() -> Self {
        Self {
            fetch: false,
            interval: "1h".into(),
            concurrency: 4,
            timeout: "20s".into(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VisibilityConfig {
    /// Check each repo's public/private status via `gh repo view`. Off by
    /// default, for the same reason `remote.fetch` is: real network traffic
    /// against every remote you own, and it depends on `gh` being installed
    /// and authenticated rather than anything `drydock` controls itself.
    pub enabled: bool,
    /// How long a checked visibility is trusted before it's worth asking
    /// again. Visibility changes rarely if ever, so this can be generous —
    /// unlike `remote.interval`, there's no "behind" count quietly going
    /// stale in the meantime.
    pub interval: String,
    pub concurrency: usize,
    pub timeout: String,
}

impl Default for VisibilityConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            interval: "24h".into(),
            concurrency: 4,
            timeout: "10s".into(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ReleaseConfig {
    /// Glob deciding which tags count as releases. The default requires a
    /// digit, which keeps marker tags like `latest` or `polar-live` from being
    /// mistaken for the last release. Set to `*` to count every tag.
    pub tag_pattern: String,
    /// How many commit subjects since the last tag to keep for the detail pane.
    pub max_subjects: usize,
    /// Look at `CHANGELOG.md` and compare its top version against the newest
    /// tag.
    pub read_changelog: bool,
    /// Filename candidates for the changelog check.
    pub changelog_files: Vec<String>,
}

impl Default for ReleaseConfig {
    fn default() -> Self {
        Self {
            tag_pattern: "*[0-9]*".into(),
            max_subjects: 30,
            read_changelog: true,
            changelog_files: vec![
                "CHANGELOG.md".into(),
                "CHANGELOG".into(),
                "changelog.md".into(),
            ],
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum JjSnapshotMode {
    #[default]
    Unrecorded,
    Record,
    Off,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct JjConfig {
    /// Enable native Jujutsu (jj) repository detection and probing. Off by
    /// default so existing git-only fleets see zero behavior change.
    pub enabled: bool,
    /// How Tier 2 working-copy probes interact with jj snapshots.
    pub snapshot: JjSnapshotMode,
    /// Opt-in for bulk and scheduled fetches of jj repos.
    pub fetch_fleet: bool,
    /// Target revset for the BEHIND column.
    pub behind_revset: String,
}

impl JjConfig {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

impl Default for JjConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            snapshot: JjSnapshotMode::Unrecorded,
            fetch_fleet: false,
            behind_revset: "trunk()".into(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UiConfig {
    /// Filters active when the dashboard opens. Empty means show everything.
    pub default_filters: Vec<String>,
    /// Initial sort key.
    pub default_sort: String,
    /// Initial "modified since" window, e.g. `1h`, `1d`, `1w`. Empty for all.
    pub default_since: String,
    /// Command used by the editor key, `O` unless `[keys]` moves it. `{path}`
    /// is replaced with the repo root.
    pub editor_command: Vec<String>,
    /// Command used by the git client key, `t` unless `[keys]` moves it.
    pub git_client_command: Vec<String>,
    /// Optional command used by the client key (`t` unless `[keys]` moves it)
    /// on `jj` repos, e.g. `["jjui", "{path}"]`. Unset by default so existing
    /// configs stay unchanged; colocated `jj` repos fall back to
    /// `git_client_command` when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jj_client_command: Option<Vec<String>>,
    /// Command used by the terminal key, `T` unless `[keys]` moves it, and by
    /// `ctrl-o`.
    pub terminal_command: Vec<String>,
    /// Command used by the file manager key, `o` unless `[keys]` moves it.
    /// `open {path}` shows the repo's folder in Finder; `open -R {path}` would
    /// reveal it in its parent instead.
    pub file_manager_command: Vec<String>,
    /// Columns to show, left to right. Unset means the defaults, which
    /// include VISIBILITY only when `visibility.enabled` is on. Set it and
    /// you get exactly what you list, in that order — the `c` key in the
    /// dashboard writes this.
    pub columns: Option<Vec<Column>>,
    /// Wrap long lines in the history view's diff rather than cutting them
    /// at the edge. The `W` key in that view writes this.
    pub history_wrap: bool,
    /// Widths set by dragging a column's edge in the dashboard header, in
    /// characters including the gutter. A column listed here keeps its width
    /// instead of the built-in one; double-clicking the edge takes it back
    /// out. REPO is never listed: it takes whatever the others leave.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub column_widths: BTreeMap<Column, usize>,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            default_filters: Vec::new(),
            default_sort: "activity".into(),
            default_since: String::new(),
            editor_command: vec!["zed".into(), "{path}".into()],
            git_client_command: vec!["open".into(), "-a".into(), "Tower".into(), "{path}".into()],
            jj_client_command: None,
            terminal_command: vec![
                "open".into(),
                "-a".into(),
                "Terminal".into(),
                "{path}".into(),
            ],
            file_manager_command: vec!["open".into(), "{path}".into()],
            columns: None,
            history_wrap: false,
            column_widths: BTreeMap::new(),
        }
    }
}

/// The keys that hand a repo off to another tool, so they can follow the
/// tools the commands point at: `v` for nvim, `g` for lazygit. Each is one
/// character, case counts, and the same key works in the table, the detail
/// view and the history view. They're kept as strings rather than `char` so a
/// bad one costs only the `[keys]` table, not the whole config; the dashboard
/// checks them at startup and says what's wrong.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct KeysConfig {
    /// Runs `[ui] editor_command`.
    pub editor: String,
    /// Runs `[ui] git_client_command`.
    pub git_client: String,
    /// Runs `[ui] file_manager_command`.
    pub file_manager: String,
    /// Runs `[ui] terminal_command`. `ctrl-o` does too, wherever this is.
    pub terminal: String,
    /// Copies the repo's path, or the commit hash in the history view.
    pub copy: String,
}

impl Default for KeysConfig {
    fn default() -> Self {
        Self {
            editor: "O".into(),
            git_client: "t".into(),
            file_manager: "o".into(),
            terminal: "T".into(),
            copy: "y".into(),
        }
    }
}

impl Config {
    pub fn root_paths(&self) -> Vec<PathBuf> {
        self.roots.iter().map(|r| paths::expand(r)).collect()
    }

    pub fn prune_names(&self) -> Vec<String> {
        let mut names: Vec<String> = DEFAULT_PRUNE.iter().map(|s| s.to_string()).collect();
        names.extend(self.prune.iter().cloned());
        names
    }

    pub fn work_concurrency(&self) -> usize {
        self.status
            .concurrency
            .unwrap_or_else(|| num_cpus::get().clamp(2, 12))
    }

    /// Tier 1 is cheap enough to oversubscribe: it reads a few small files per
    /// repo and spends most of its time waiting on process startup.
    pub fn refs_concurrency(&self) -> usize {
        (self.work_concurrency() * 2).clamp(4, 32)
    }

    /// `None` means cached working-tree counts never expire on their own, which
    /// is what an empty `max_age` asks for.
    pub fn work_max_age(&self) -> Option<Duration> {
        let raw = self.status.max_age.trim();
        if raw.is_empty() {
            return None;
        }
        Some(parse_duration(raw).unwrap_or(Duration::from_secs(3600)))
    }

    pub fn refresh_interval(&self) -> Duration {
        parse_duration(&self.refresh.interval).unwrap_or(Duration::from_secs(300))
    }

    pub fn debounce(&self) -> Duration {
        parse_duration(&self.refresh.debounce).unwrap_or(Duration::from_secs(1))
    }

    pub fn remote_interval(&self) -> Duration {
        parse_duration(&self.remote.interval).unwrap_or(Duration::from_secs(3600))
    }

    pub fn remote_timeout(&self) -> Duration {
        parse_duration(&self.remote.timeout).unwrap_or(Duration::from_secs(20))
    }

    pub fn visibility_interval(&self) -> Duration {
        parse_duration(&self.visibility.interval).unwrap_or(Duration::from_secs(86_400))
    }

    /// The columns to render, resolved from `[ui] columns` or the defaults.
    /// A configured list is honoured as written — order included — beyond
    /// dropping repeats and putting REPO back if it was left out.
    pub fn columns(&self) -> Vec<Column> {
        match &self.ui.columns {
            Some(list) => crate::column::sanitise(list.clone()),
            None => Column::defaults(self.visibility.enabled),
        }
    }

    pub fn visibility_timeout(&self) -> Duration {
        parse_duration(&self.visibility.timeout).unwrap_or(Duration::from_secs(10))
    }
}

/// Parse a short duration like `500ms`, `30s`, `5m`, `2h`, `7d`. A bare number
/// is seconds.
pub fn parse_duration(input: &str) -> Option<Duration> {
    let s = input.trim();
    if s.is_empty() {
        return None;
    }
    let (digits, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len()));
    let n: u64 = digits.parse().ok()?;
    let unit_key = unit.trim().to_ascii_lowercase();
    // Milliseconds are the one sub-second case worth having: the watcher's
    // debounce window is naturally expressed that way.
    if unit_key == "ms" {
        return Some(Duration::from_millis(n));
    }
    let secs = match unit_key.as_str() {
        "" | "s" | "sec" | "secs" => n,
        "m" | "min" | "mins" => n * 60,
        "h" | "hr" | "hrs" => n * 3600,
        "d" | "day" | "days" => n * 86_400,
        "w" | "wk" | "week" | "weeks" => n * 604_800,
        "mo" | "month" | "months" => n * 2_592_000,
        "y" | "yr" | "year" | "years" => n * 31_536_000,
        _ => return None,
    };
    Some(Duration::from_secs(secs))
}

pub fn load() -> Result<Config> {
    let path = paths::config_file()?;
    if !path.exists() {
        return Ok(Config::default());
    }
    let raw = std::fs::read_to_string(&path)
        .with_context(|| format!("Reading config at {}", path.display()))?;
    let cfg: Config =
        toml::from_str(&raw).with_context(|| format!("Parsing config at {}", path.display()))?;
    Ok(cfg)
}

/// Load config, falling back to defaults with a warning rather than failing.
/// A dashboard that refuses to open because of one bad key is worse than one
/// that opens with defaults and says so.
///
/// `root_override` is what `--root` was given, and replaces `roots` outright
/// rather than adding to it. Adding would mean there's no way to look at one
/// tree without also walking whatever the config already lists, which is the
/// main thing you'd reach for the flag to do.
pub fn load_or_default(root_override: &[String]) -> (Config, Option<String>) {
    let (mut cfg, warning) = match load() {
        Ok(cfg) => (cfg, None),
        Err(err) => (Config::default(), Some(format!("{err:#}"))),
    };
    if !root_override.is_empty() {
        cfg.roots = root_override.to_vec();
    }
    (cfg, warning)
}

/// Which of these roots aren't directories, rendered as given.
///
/// Worth saying out loud for anything typed on the command line: a mistyped
/// `--root`, or a `$GHQ_ROOT` that isn't set in this shell, produces an empty
/// table that looks exactly like a fleet with nothing in it.
pub fn missing_roots(roots: &[String]) -> Vec<String> {
    roots
        .iter()
        .filter(|r| !paths::expand(r).is_dir())
        .cloned()
        .collect()
}

pub fn save(cfg: &Config) -> Result<PathBuf> {
    let path = paths::config_file()?;
    write_to(&path, cfg)?;
    Ok(path)
}

/// Change one thing in the config file and leave the rest as the file has it.
///
/// This is what the dashboard's remembered settings go through, rather than
/// [`save`] with the config it's running on: that config has `--root`
/// folded into it, and writing it back would replace your configured roots
/// with whatever one run was pointed at. A file that won't parse is left
/// alone rather than overwritten with defaults.
pub fn update(change: impl FnOnce(&mut Config)) -> Result<PathBuf> {
    let path = paths::config_file()?;
    update_at(&path, change)?;
    Ok(path)
}

fn update_at(path: &Path, change: impl FnOnce(&mut Config)) -> Result<()> {
    let mut cfg = if path.exists() {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("Reading config at {}", path.display()))?;
        toml::from_str(&raw).with_context(|| format!("Parsing config at {}", path.display()))?
    } else {
        Config::default()
    };
    change(&mut cfg);
    write_to(path, &cfg)
}

fn write_to(path: &Path, cfg: &Config) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("Creating {}", dir.display()))?;
    }
    let body = toml::to_string_pretty(cfg).context("Serializing config")?;
    std::fs::write(path, body).with_context(|| format!("Writing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    // A remembered setting must not write a one-off `--root` over the roots
    // in the file, which is what saving the running config used to do.
    #[test]
    fn an_update_keeps_what_the_file_says_about_everything_else() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "roots = [\"~/Projects\"]\n").unwrap();

        update_at(&path, |cfg| cfg.ui.history_wrap = true).unwrap();

        let cfg: Config = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(cfg.roots, vec!["~/Projects".to_string()]);
        assert!(cfg.ui.history_wrap);
    }

    // A dragged width has to come back on the next start, keyed by the same
    // names `[ui] columns` uses -- and a config with none written has to stay
    // free of an empty table nobody asked for.
    #[test]
    fn column_widths_round_trip_and_stay_out_of_the_file_when_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");

        update_at(&path, |cfg| cfg.ui.history_wrap = true).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("column_widths"), "{raw}");

        update_at(&path, |cfg| {
            cfg.ui.column_widths.insert(Column::Branch, 30);
            cfg.ui.column_widths.insert(Column::SinceTag, 4);
        })
        .unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("branch = 30"), "{raw}");
        assert!(raw.contains("since_tag = 4"), "{raw}");

        let cfg: Config = toml::from_str(&raw).unwrap();
        assert_eq!(cfg.ui.column_widths.get(&Column::Branch), Some(&30));
        assert_eq!(cfg.ui.column_widths.get(&Column::SinceTag), Some(&4));
    }

    #[test]
    fn an_update_leaves_a_file_it_cannot_read_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "roots = [unterminated").unwrap();
        assert!(update_at(&path, |cfg| cfg.ui.history_wrap = true).is_err());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "roots = [unterminated"
        );
    }

    #[test]
    fn durations_parse() {
        assert_eq!(parse_duration("250ms"), Some(Duration::from_millis(250)));
        assert_eq!(parse_duration("30s"), Some(Duration::from_secs(30)));
        assert_eq!(parse_duration("5m"), Some(Duration::from_secs(300)));
        assert_eq!(parse_duration("2h"), Some(Duration::from_secs(7200)));
        assert_eq!(parse_duration("7d"), Some(Duration::from_secs(604_800)));
        assert_eq!(parse_duration("1w"), Some(Duration::from_secs(604_800)));
        assert_eq!(parse_duration("90"), Some(Duration::from_secs(90)));
        assert_eq!(parse_duration(""), None);
        assert_eq!(parse_duration("nope"), None);
    }

    // What the column picker writes has to be readable again on the next
    // start, or the panel silently forgets everything on quit.
    #[test]
    fn a_saved_column_list_round_trips() {
        let cfg = Config {
            ui: UiConfig {
                columns: Some(vec![Column::Repo, Column::State, Column::SinceTag]),
                ..UiConfig::default()
            },
            ..Config::default()
        };
        let body = toml::to_string_pretty(&cfg).unwrap();
        let back: Config = toml::from_str(&body).unwrap();
        assert_eq!(back.ui.columns, cfg.ui.columns);
        assert_eq!(
            back.columns(),
            vec![Column::Repo, Column::State, Column::SinceTag]
        );
    }

    // Unset has to stay unset through a save, or `config init` would bake
    // today's defaults in and the list would stop tracking visibility.enabled.
    #[test]
    fn an_unset_column_list_stays_unset() {
        let body = toml::to_string_pretty(&Config::default()).unwrap();
        assert!(!body.contains("columns"), "{body}");
        let back: Config = toml::from_str(&body).unwrap();
        assert_eq!(back.ui.columns, None);
        assert_eq!(back.columns(), Column::defaults(false));
    }

    // `--root` replaces the configured roots rather than adding to them, so
    // one flag is enough to look at a tree the config has never heard of.
    #[test]
    fn a_root_override_replaces_the_configured_roots() {
        let (cfg, _) = load_or_default(&["/one".to_string(), "/two".to_string()]);
        assert_eq!(cfg.roots, vec!["/one".to_string(), "/two".to_string()]);
    }

    #[test]
    fn missing_roots_are_reported_and_real_ones_are_not() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().display().to_string();
        let fake = dir.path().join("nope").display().to_string();
        assert_eq!(missing_roots(&[real, fake.clone()]), vec![fake],);
    }

    // Keys left out keep their defaults, so a `[keys]` table can be as short
    // as the one key you want to move.
    #[test]
    fn a_partial_keys_table_keeps_the_other_defaults() {
        let cfg: Config = toml::from_str("[keys]\neditor = \"v\"\n").unwrap();
        assert_eq!(cfg.keys.editor, "v");
        assert_eq!(cfg.keys.git_client, "t");
        assert_eq!(cfg.keys.copy, "y");
    }

    #[test]
    fn default_config_round_trips() {
        let cfg = Config::default();
        let body = toml::to_string_pretty(&cfg).unwrap();
        let back: Config = toml::from_str(&body).unwrap();
        assert_eq!(back.roots, cfg.roots);
        assert_eq!(back.max_depth, cfg.max_depth);
        assert!(!back.jj.enabled);
        assert_eq!(back.jj.snapshot, JjSnapshotMode::Unrecorded);
        assert!(!back.jj.fetch_fleet);
        assert_eq!(back.jj.behind_revset, "trunk()");
    }

    #[test]
    fn existing_config_without_jj_uses_defaults() {
        let cfg: Config = toml::from_str("roots = [\"~/Projects\"]\n").unwrap();
        assert!(!cfg.jj.enabled);
        assert_eq!(cfg.jj.snapshot, JjSnapshotMode::Unrecorded);
        assert!(!cfg.jj.fetch_fleet);
        assert_eq!(cfg.jj.behind_revset, "trunk()");
    }

    #[test]
    fn jj_client_command_omitted_when_unset_and_round_trips() {
        let body = toml::to_string_pretty(&Config::default()).unwrap();
        assert!(!body.contains("jj_client_command"), "{body}");

        let input = "[ui]\njj_client_command = [\"jjui\", \"{path}\"]\n";
        let cfg: Config = toml::from_str(input).unwrap();
        assert_eq!(
            cfg.ui.jj_client_command,
            Some(vec!["jjui".to_string(), "{path}".to_string()])
        );
        let back: Config = toml::from_str(&toml::to_string_pretty(&cfg).unwrap()).unwrap();
        assert_eq!(back.ui.jj_client_command, cfg.ui.jj_client_command);
    }

    #[test]
    fn default_jj_section_is_omitted_from_serialized_config() {
        let body = toml::to_string_pretty(&Config::default()).unwrap();
        assert!(!body.contains("[jj]"), "{body}");
        assert!(!body.contains("behind_revset"), "{body}");

        let mut enabled = Config::default();
        enabled.jj.enabled = true;
        enabled.jj.behind_revset = "main@origin".into();
        let encoded = toml::to_string_pretty(&enabled).unwrap();
        assert!(encoded.contains("[jj]"), "{encoded}");
        let back: Config = toml::from_str(&encoded).unwrap();
        assert!(back.jj.enabled);
        assert_eq!(back.jj.behind_revset, "main@origin");
    }

    #[test]
    fn jj_snapshot_modes_round_trip() {
        for (raw, expected) in [
            ("unrecorded", JjSnapshotMode::Unrecorded),
            ("record", JjSnapshotMode::Record),
            ("off", JjSnapshotMode::Off),
        ] {
            let input = format!("[jj]\nenabled = true\nsnapshot = \"{raw}\"\n");
            let cfg: Config = toml::from_str(&input).unwrap();
            assert!(cfg.jj.enabled);
            assert_eq!(cfg.jj.snapshot, expected);
            let back: Config = toml::from_str(&toml::to_string_pretty(&cfg).unwrap()).unwrap();
            assert_eq!(back.jj.snapshot, expected);
        }
    }
}
