//! Disk cleanup for developer machines (`ramster clean`): caches, build data,
//! simulators and emulators that tools rebuild or download again on demand.
//!
//! macOS needs free disk for swap: with little left, memory pressure turns into
//! hangs. So this lives next to the memory side and uses the same tiers:
//! `safe` (rebuilt on demand, nothing lost), `confirm` (deletes something you
//! may still want), `info` (advice only).
//!
//! Deleting is guarded: only paths at least two levels below your home
//! directory, owned by you, never through a symlink, and every target is
//! checked again right before it is deleted (still stale, project still gone).

pub mod catalog;
pub mod projects;
#[cfg(test)]
mod tests;

use serde::Serialize;
use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::analyze::act::Outcome;
pub use crate::analyze::rules::{CONFIRM, INFO, SAFE};
use crate::config::Config;
use crate::util::{fmt_mb, now_unix, run, tildify, uid};

/// Items smaller than this aren't worth a line.
pub const MIN_MB: u64 = 50;
pub const DAY: i64 = 86_400;

/// Free space on the volume that holds your home directory.
#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct Disk {
    pub total_mb: u64,
    pub free_mb: u64,
    /// Below `min_free_disk_gb`.
    pub low: bool,
}

impl Disk {
    pub fn used_percent(&self) -> f64 {
        if self.total_mb == 0 {
            return 0.0;
        }
        (self.total_mb.saturating_sub(self.free_mb)) as f64 / self.total_mb as f64 * 100.0
    }
}

pub fn disk(cfg: &Config) -> Option<Disk> {
    let (total, free) = statfs(Path::new(&crate::util::home()))?;
    let free_mb = free >> 20;
    Some(Disk {
        total_mb: total >> 20,
        free_mb,
        low: free_mb < cfg.min_free_disk_gb as u64 * 1024,
    })
}

/// (total, available to you) in bytes.
// Field types differ between macOS, glibc and musl.
#[allow(clippy::unnecessary_cast)]
fn statfs(p: &Path) -> Option<(u64, u64)> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(p.as_os_str().as_bytes()).ok()?;
    // statfs, not statvfs: macOS's statvfs has 32-bit block counts.
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    let bs = st.f_bsize as u64;
    Some((st.f_blocks as u64 * bs, st.f_bavail as u64 * bs))
}

/// What a cleanup item does when run.
#[derive(Clone, Debug, Default)]
pub enum Act {
    #[default]
    None,
    Delete(Vec<Target>),
    /// Commands run in order (the tool's own cleanup: simctl, docker).
    Cmds(Vec<Vec<String>>),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Mode {
    /// The path itself.
    Whole,
    /// Everything inside, keeping the directory (tools expect their cache dir).
    Contents,
    /// Files last modified before this unix time.
    OlderThan(i64),
}

/// Checked again right before deleting.
#[derive(Clone, Debug, PartialEq)]
pub enum Recheck {
    /// Nothing under this directory changed since the cutoff.
    Stale(PathBuf, i64),
    /// This path still doesn't exist (the project the build data was for).
    Gone(PathBuf),
    /// At least one of these still exists (package.json next to node_modules).
    AnyExists(Vec<PathBuf>),
    /// The project is still untouched (files a few levels deep, git index,
    /// HEAD and reflog, worktrees included) and no process works inside it.
    Project(PathBuf, i64),
}

#[derive(Clone, Debug)]
pub struct Target {
    pub path: PathBuf,
    pub mode: Mode,
    pub checks: Vec<Recheck>,
}

impl Target {
    pub fn new(path: PathBuf, mode: Mode) -> Target {
        Target {
            path,
            mode,
            checks: Vec::new(),
        }
    }
    pub fn check(mut self, c: Recheck) -> Target {
        self.checks.push(c);
        self
    }
}

/// One thing that can be cleaned. Same shape as a memory finding.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Item {
    pub id: String,
    pub rule: String,
    pub safety: &'static str,
    pub title: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub detail: String,
    pub frees_mb: u64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub action: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub tip: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    #[serde(skip)]
    pub act: Act,
}

impl Item {
    pub fn new(rule: &str, safety: &'static str, title: impl Into<String>) -> Item {
        Item {
            id: rule.to_string(),
            rule: rule.to_string(),
            safety,
            title: title.into(),
            ..Default::default()
        }
    }

    pub fn actionable(&self) -> bool {
        self.safety != INFO && !matches!(self.act, Act::None)
    }

    /// Delete these targets; fills `paths` and a default action text.
    pub fn delete(mut self, targets: Vec<Target>) -> Item {
        self.paths = targets
            .iter()
            .map(|t| tildify(&t.path.to_string_lossy()))
            .collect();
        if self.action.is_empty() {
            self.action = match (targets.len(), targets.first().map(|t| &t.mode)) {
                (1, Some(Mode::Contents)) => format!("delete what's inside {}", self.paths[0]),
                (1, Some(Mode::OlderThan(_))) => format!("delete old files in {}", self.paths[0]),
                (1, _) => format!("delete {}", self.paths[0]),
                (n, _) => format!("delete {n} folders"),
            };
        }
        self.act = Act::Delete(targets);
        self
    }

    pub fn cmds(mut self, cmds: Vec<Vec<String>>) -> Item {
        if self.action.is_empty() {
            self.action = match cmds.len() {
                1 => format!("run {}", cmds[0].join(" ")),
                n => format!("run {} ({n} commands)", cmds[0].join(" ")),
            };
        }
        self.act = Act::Cmds(cmds);
        self
    }

    pub fn mb(mut self, bytes: u64) -> Item {
        self.frees_mb = bytes >> 20;
        self
    }

    pub fn detail(mut self, d: impl Into<String>) -> Item {
        self.detail = d.into();
        self
    }

    pub fn tip(mut self, t: impl Into<String>) -> Item {
        self.tip = t.into();
        self
    }
}

/// What the scanners may look at. Built from the live system, or by hand in tests.
pub struct Env {
    pub home: PathBuf,
    pub now: i64,
    /// Untouched this long counts as stale.
    pub stale_days: u32,
    /// Where to look for projects with build outputs.
    pub roots: Vec<PathBuf>,
    /// Running processes as (lowercase name, lowercase command line).
    pub procs: Vec<(String, String)>,
    /// Working directories of running processes.
    pub cwds: Vec<String>,
    /// Ask external tools (xcrun simctl, docker); off in tests.
    pub tools: bool,
    /// $GRADLE_USER_HOME or ~/.gradle
    pub gradle_home: PathBuf,
    /// $ANDROID_AVD_HOME or ~/.android/avd
    pub avd_home: PathBuf,
    /// $ANDROID_HOME, $ANDROID_SDK_ROOT or the default SDK location, if present.
    pub android_sdk: Option<PathBuf>,
}

impl Env {
    pub fn live(cfg: &Config) -> Env {
        let home = PathBuf::from(crate::util::home());
        let me = uid();
        let mut procs = Vec::new();
        let mut cwds = Vec::new();
        for p in crate::probe::procs().unwrap_or_default() {
            procs.push((p.name.to_lowercase(), p.args.to_lowercase()));
            if p.uid == me {
                let c = crate::probe::cwd(p.pid);
                if !c.is_empty() && c != "/" {
                    cwds.push(c);
                }
            }
        }
        let roots = if cfg.clean_roots.is_empty() {
            projects::default_roots(&home)
        } else {
            cfg.clean_roots
                .iter()
                .map(|r| match r.strip_prefix("~/") {
                    Some(rest) => home.join(rest),
                    None => PathBuf::from(r),
                })
                .collect()
        };
        let var = |k: &str| {
            std::env::var(k)
                .ok()
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        };
        let default_sdk = home.join(if cfg!(target_os = "macos") {
            "Library/Android/sdk"
        } else {
            "Android/Sdk"
        });
        Env {
            gradle_home: var("GRADLE_USER_HOME").unwrap_or_else(|| home.join(".gradle")),
            avd_home: var("ANDROID_AVD_HOME").unwrap_or_else(|| home.join(".android/avd")),
            android_sdk: var("ANDROID_HOME")
                .or_else(|| var("ANDROID_SDK_ROOT"))
                .or(Some(default_sdk))
                .filter(|p| p.is_dir()),
            home,
            now: now_unix(),
            stale_days: cfg.stale_days,
            roots,
            procs,
            cwds,
            tools: true,
        }
    }

    /// For tests: everything under `home`, no processes, no external tools.
    pub fn at(home: &Path, now: i64) -> Env {
        Env {
            home: home.to_path_buf(),
            now,
            stale_days: 30,
            roots: Vec::new(),
            procs: Vec::new(),
            cwds: Vec::new(),
            tools: false,
            gradle_home: home.join(".gradle"),
            avd_home: home.join(".android/avd"),
            android_sdk: Some(home.join("Library/Android/sdk")).filter(|p| p.is_dir()),
        }
    }

    pub fn cutoff(&self) -> i64 {
        self.now - self.stale_days as i64 * DAY
    }

    pub fn path(&self, rel: &str) -> PathBuf {
        self.home.join(rel)
    }

    /// The first pattern a running process matches: "=name" compares the
    /// process name, anything else is a substring of the command line.
    pub fn running(&self, pats: &[&str]) -> Option<String> {
        pats.iter().find_map(|pat| {
            let hit = match pat.strip_prefix('=') {
                Some(name) => self.procs.iter().any(|(n, _)| n == name),
                None => self.procs.iter().any(|(_, a)| a.contains(pat)),
            };
            hit.then(|| pat.trim_start_matches('=').trim().to_string())
        })
    }

    /// Is a process working inside `dir`?
    pub fn in_use(&self, dir: &Path) -> bool {
        let d = dir.to_string_lossy();
        self.cwds
            .iter()
            .any(|c| c == d.as_ref() || c.starts_with(&format!("{d}/")))
    }
}

/// Everything found, sorted: safe, confirm, info; biggest first.
pub struct Scan {
    pub disk: Option<Disk>,
    pub items: Vec<Item>,
}

/// Scan the live system. With `only` (ids, rule names, tiers), skip scanners
/// that can't produce a match, so `ramster clean npm-cache` is quick.
pub fn scan(cfg: &Config, only: &[String]) -> Scan {
    let env = Env::live(cfg);
    let mut items = scan_env(&env, only);
    items.retain(|i| {
        let fields = protected_fields(i, &env.home);
        let refs: Vec<&str> = fields.iter().map(String::as_str).collect();
        !cfg.protected(&refs)
    });
    Scan {
        disk: disk(cfg),
        items,
    }
}

/// What `never_touch` is matched against: the id and every path, both as
/// shown (~/code/x) and absolute (/Users/me/code/x).
fn protected_fields(i: &Item, home: &Path) -> Vec<String> {
    let mut f = vec![i.id.clone()];
    for p in &i.paths {
        f.push(p.clone());
        if let Some(rest) = p.strip_prefix('~') {
            f.push(format!("{}{rest}", home.display()));
        }
    }
    f
}

pub fn scan_env(env: &Env, only: &[String]) -> Vec<Item> {
    let wanted = |rules: &[&str]| {
        only.is_empty()
            || only.iter().any(|id| {
                matches!(id.as_str(), "all" | SAFE | CONFIRM | INFO)
                    || rules.contains(&id.split(':').next().unwrap_or(id))
            })
    };
    let scanners: Vec<&catalog::Scanner> = catalog::SCANNERS
        .iter()
        .filter(|s| wanted(&(s.rules)()))
        .collect();
    let mut items: Vec<Item> = par_map(&scanners, 8, |s| (s.run)(env))
        .into_iter()
        .flatten()
        .filter(|i| i.safety == INFO || i.frees_mb >= MIN_MB)
        .collect();
    let rank = |s: &str| match s {
        SAFE => 0,
        CONFIRM => 1,
        _ => 2,
    };
    items.sort_by(|a, b| {
        rank(a.safety)
            .cmp(&rank(b.safety))
            .then(b.frees_mb.cmp(&a.frees_mb))
            .then(a.id.cmp(&b.id))
    });
    items
}

/// Pick items by id, rule name, tier ("safe", "confirm") or "all".
pub fn select<'a>(items: &'a [Item], ids: &[String]) -> Vec<&'a Item> {
    items
        .iter()
        .filter(|i| i.actionable())
        .filter(|i| {
            ids.iter()
                .any(|id| id == &i.id || id == &i.rule || id == i.safety || id == "all")
        })
        .collect()
}

pub fn sum_mb(items: &[Item], safety: &str) -> u64 {
    items
        .iter()
        .filter(|i| i.safety == safety && i.actionable())
        .map(|i| i.frees_mb)
        .sum()
}

// ---- running an item -----------------------------------------------------------

pub fn execute(item: &Item) -> Outcome {
    execute_in(item, Path::new(&crate::util::home()))
}

pub fn execute_in(item: &Item, home: &Path) -> Outcome {
    let mut r = Outcome {
        id: item.id.clone(),
        ..Default::default()
    };
    if !item.actionable() {
        r.message = "advice only, nothing to run".into();
        return r;
    }
    match &item.act {
        Act::Delete(targets) => {
            let (mut done, mut skipped, mut errors) = (0, Vec::new(), Vec::new());
            // Check every target first: deleting one folder updates its
            // parent's modification time, which would make the project look
            // active to the checks of the next one.
            let cwds = std::cell::OnceCell::new();
            let verdicts: Vec<Result<bool, Skip>> = targets
                .iter()
                .map(|t| check_target(t, home, &cwds))
                .collect();
            for (t, v) in targets.iter().zip(verdicts) {
                match v.and_then(|exists| if exists { remove(t, home) } else { Ok(false) }) {
                    Ok(true) => done += 1,
                    Ok(false) => {}
                    Err(Skip(e)) if e.starts_with("skipped") => skipped.push(e),
                    Err(Skip(e)) => errors.push(e),
                }
            }
            r.ok = errors.is_empty() && done > 0;
            r.estimated_freed_mb = if r.ok && skipped.is_empty() {
                item.frees_mb
            } else {
                item.frees_mb * done as u64 / targets.len().max(1) as u64
            };
            r.message = format!("deleted {done} of {}", targets.len());
            if let Some(e) = errors.first() {
                r.message += &format!("; {} failed ({e})", errors.len());
            }
            if let Some(s) = skipped.first() {
                r.message += &format!("; {s}");
            }
        }
        Act::Cmds(cmds) => {
            for c in cmds {
                let args: Vec<&str> = c[1..].iter().map(String::as_str).collect();
                let (ok, out) = run(Duration::from_secs(600), &c[0], &args);
                if !ok {
                    r.message = format!("{} failed: {}", c.join(" "), first_line(&out));
                    return r;
                }
            }
            r.ok = true;
            r.estimated_freed_mb = item.frees_mb;
            r.message = format!("ran {}", cmds[0][..cmds[0].len().min(3)].join(" "));
        }
        Act::None => unreachable!(),
    }
    r
}

fn first_line(s: &str) -> &str {
    s.lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim()
}

struct Skip(String);

/// Working directories of your running processes (asked once per item).
fn live_cwds() -> Vec<String> {
    let me = uid();
    crate::probe::procs()
        .unwrap_or_default()
        .iter()
        .filter(|p| p.uid == me)
        .map(|p| crate::probe::cwd(p.pid))
        .filter(|c| !c.is_empty() && c != "/")
        .collect()
}

fn inside(dir: &Path, cwds: &[String]) -> bool {
    let d = dir.to_string_lossy();
    cwds.iter()
        .any(|c| c == d.as_ref() || c.starts_with(&format!("{d}/")))
}

/// May this target be deleted? Ok(true) yes, Ok(false) it's already gone.
fn check_target(
    t: &Target,
    home: &Path,
    cwds: &std::cell::OnceCell<Vec<String>>,
) -> Result<bool, Skip> {
    let shown = tildify(&t.path.to_string_lossy());
    allowed(&t.path, home).map_err(|e| Skip(format!("{shown}: {e}")))?;
    no_symlink_parents(&t.path, home).map_err(|e| Skip(format!("{shown}: {e}")))?;
    let meta = match std::fs::symlink_metadata(&t.path) {
        Ok(m) => m,
        Err(_) => return Ok(false),
    };
    if meta.file_type().is_symlink() {
        return Err(Skip(format!("{shown}: is a symlink")));
    }
    if meta.uid() != uid() {
        return Err(Skip(format!("{shown}: not yours")));
    }
    for c in &t.checks {
        let still = match c {
            Recheck::Stale(dir, cutoff) => last_activity(dir) < *cutoff,
            Recheck::Gone(p) => !p.exists(),
            Recheck::AnyExists(ps) => ps.iter().any(|p| p.exists()),
            Recheck::Project(dir, cutoff) => {
                projects::project_activity(dir) < *cutoff
                    && !inside(dir, cwds.get_or_init(live_cwds))
            }
        };
        if !still {
            return Err(Skip(format!("skipped {shown}: in use again")));
        }
    }
    Ok(true)
}

fn remove(t: &Target, home: &Path) -> Result<bool, Skip> {
    let shown = tildify(&t.path.to_string_lossy());
    // Checked again just before: a folder swapped for a symlink in between is left alone.
    no_symlink_parents(&t.path, home).map_err(|e| Skip(format!("{shown}: {e}")))?;
    let meta = std::fs::symlink_metadata(&t.path).map_err(|e| Skip(format!("{shown}: {e}")))?;
    if meta.file_type().is_symlink() {
        return Err(Skip(format!("{shown}: is a symlink")));
    }
    let res = match &t.mode {
        Mode::Whole if meta.is_dir() => std::fs::remove_dir_all(&t.path),
        Mode::Whole => std::fs::remove_file(&t.path),
        Mode::Contents => remove_contents(&t.path),
        Mode::OlderThan(cutoff) => {
            return match remove_older(&t.path, *cutoff) {
                (_, failed, Some(e)) => Err(Skip(format!(
                    "{shown}: {failed} file(s) couldn't be deleted ({e})"
                ))),
                (0, _, None) => Ok(false),
                (_, _, None) => Ok(true),
            };
        }
    };
    res.map(|_| true).map_err(|e| Skip(format!("{shown}: {e}")))
}

/// No folder between home and `p` is a symlink: deleting must never follow
/// one out of your home folder (~/.gradle linked to an external disk).
pub fn no_symlink_parents(p: &Path, home: &Path) -> Result<(), &'static str> {
    let rest = p
        .strip_prefix(home)
        .map_err(|_| "outside your home folder")?;
    let mut cur = home.to_path_buf();
    let parts: Vec<_> = rest.components().collect();
    for c in &parts[..parts.len().saturating_sub(1)] {
        cur.push(c);
        match std::fs::symlink_metadata(&cur) {
            Ok(m) if m.file_type().is_symlink() => return Err("inside a symlinked folder"),
            _ => {}
        }
    }
    Ok(())
}

/// Only your own files, at least two levels below home, no `..` tricks.
pub fn allowed(p: &Path, home: &Path) -> Result<(), &'static str> {
    if !p.is_absolute() || p.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err("not a plain absolute path");
    }
    let rest = p
        .strip_prefix(home)
        .map_err(|_| "outside your home folder")?;
    if rest.components().count() < 2 {
        return Err("too close to your home folder");
    }
    Ok(())
}

fn remove_contents(dir: &Path) -> std::io::Result<()> {
    let mut first_err = None;
    for e in std::fs::read_dir(dir)?.flatten() {
        let p = e.path();
        let res = match e.file_type() {
            Ok(ft) if ft.is_dir() => std::fs::remove_dir_all(&p),
            _ => std::fs::remove_file(&p),
        };
        if let Err(err) = res {
            first_err.get_or_insert(err);
        }
    }
    first_err.map_or(Ok(()), Err)
}

/// Delete your files older than `cutoff` below `dir` (others' files are left).
/// Returns (deleted, failed, first error).
fn remove_older(dir: &Path, cutoff: i64) -> (usize, usize, Option<std::io::Error>) {
    let me = uid();
    let (mut deleted, mut failed, mut first) = (0, 0, None);
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let Ok(m) = e.metadata() else { continue };
            if m.is_dir() {
                stack.push(e.path());
            } else if m.mtime() < cutoff && m.uid() == me {
                match std::fs::remove_file(e.path()) {
                    Ok(()) => deleted += 1,
                    Err(err) => {
                        failed += 1;
                        first.get_or_insert(err);
                    }
                }
            }
        }
    }
    (deleted, failed, first)
}

// ---- measuring -----------------------------------------------------------------

/// Bytes allocated on disk under `p`: no symlinks followed, one filesystem,
/// hard links counted once. Sparse files (emulator images) count what they use.
pub fn du(p: &Path) -> u64 {
    du_filtered(p, None)
}

/// Like `du`, counting only files last modified before `cutoff`.
pub fn du_older(p: &Path, cutoff: i64) -> u64 {
    du_filtered(p, Some(cutoff))
}

fn du_filtered(p: &Path, older: Option<i64>) -> u64 {
    let Ok(root) = std::fs::symlink_metadata(p) else {
        return 0;
    };
    let counts = |m: &std::fs::Metadata| older.is_none_or(|c| m.mtime() < c);
    if !root.is_dir() {
        return if counts(&root) && root.nlink() <= 1 {
            root.blocks() * 512
        } else {
            0
        };
    }
    let dev = root.dev();
    // Hard-linked files free space only when every link goes (uv and pnpm link
    // their caches into projects): count them once all links were seen here.
    let mut linked: HashMap<(u64, u64), (u64, u64)> = HashMap::new();
    let mut total = 0;
    let mut stack = vec![p.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let Ok(m) = e.metadata() else { continue };
            if m.dev() != dev {
                continue;
            }
            if m.is_dir() {
                stack.push(e.path());
                continue;
            }
            if !counts(&m) {
                continue;
            }
            if m.nlink() > 1 {
                let seen = linked.entry((m.dev(), m.ino())).or_insert((0, 0));
                seen.0 += 1;
                if seen.0 == m.nlink() {
                    total += m.blocks() * 512;
                }
                continue;
            }
            total += m.blocks() * 512;
        }
    }
    total
}

pub fn mtime(p: &Path) -> i64 {
    std::fs::symlink_metadata(p)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs() as i64)
}

/// When a folder was last used: the newest modification time of the folder
/// and what's directly inside it. Cheap (one directory read), and tools touch
/// their top-level files and folders whenever they run.
pub fn last_activity(dir: &Path) -> i64 {
    let mut t = mtime(dir);
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            if let Ok(m) = e.metadata() {
                let mt = m
                    .modified()
                    .unwrap_or(SystemTime::UNIX_EPOCH)
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs() as i64);
                t = t.max(mt);
            }
        }
    }
    t
}

/// Subdirectories of `dir` (no symlinks).
pub fn subdirs(dir: &Path) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut v: Vec<PathBuf> = rd
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .collect();
    v.sort();
    v
}

pub fn days(secs: i64) -> String {
    let d = secs / DAY;
    match d {
        0 => "today".into(),
        1 => "1 day".into(),
        d => format!("{d} days"),
    }
}

/// "1 simulator", "3 simulators".
pub fn plural(n: usize, what: &str) -> String {
    if n == 1 {
        format!("1 {what}")
    } else {
        format!("{n} {what}s")
    }
}

/// Map with up to `threads` workers, results in input order.
pub fn par_map<T: Sync, R: Send>(xs: &[T], threads: usize, f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let n = threads.min(xs.len());
    if n <= 1 {
        return xs.iter().map(f).collect();
    }
    let next = AtomicUsize::new(0);
    let out: Mutex<Vec<Option<R>>> = Mutex::new((0..xs.len()).map(|_| None).collect());
    std::thread::scope(|s| {
        for _ in 0..n {
            s.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                if i >= xs.len() {
                    break;
                }
                let r = f(&xs[i]);
                if let Ok(mut o) = out.lock() {
                    o[i] = Some(r);
                }
            });
        }
    });
    out.into_inner()
        .unwrap_or_default()
        .into_iter()
        .flatten()
        .collect()
}

/// "2.4 GB" for item lists.
pub fn size(bytes: u64) -> String {
    fmt_mb(bytes >> 20)
}
