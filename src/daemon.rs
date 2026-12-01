//! Background sampler and how it runs at login (launchd on macOS, a systemd
//! user service on Linux).
//!
//! Built to stay tiny: one thread, no subprocesses on the hot path, and a slim
//! copy of the previous sample (no command lines) kept between ticks.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::analyze::rules::{self, SAFE};
use crate::analyze::{
    act, agents, cpu_between, dev_kind, habits, is_dev_group, is_system_path, Group as AppGroup,
    Snapshot,
};
use crate::config::{self, Config};
use crate::history::{self, Group, ProcRec, Sample, Sys, KIND_APP, KIND_DEV};
use crate::probe::{self, Proc};
use crate::util::{fmt_mb, local_date, local_hour, now_unix, run, uid};

#[cfg(target_os = "macos")]
const LABEL: &str = "dev.ramster.daemon";

fn logf(msg: &str) {
    let (y, mo, d, h, mi) = crate::util::local(now_unix());
    eprintln!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02} {msg}");
}

pub fn run_daemon(cfg: Config) -> Result<(), String> {
    let interval = Duration::from_secs(cfg.interval_sec);
    let mut prev: Option<(Vec<Proc>, Instant)> = None;
    let (mut last_notify, mut last_auto, mut last_prune) = (0i64, 0i64, 0i64);
    // Survives restarts, so a login doesn't repeat the warning.
    let mut last_disk = read_stamp(&disk_stamp_path());
    let mut warn_streak = 0;
    // What was learned last time, until the first relearn finishes.
    let mut learned: Vec<habits::Habit> = habits::load_cached();
    let mut relearn: Option<mpsc::Receiver<Vec<habits::Habit>>> = None;
    let mut hints = Hints::default();
    logf(&format!(
        "daemon started: interval {}s, history in {}",
        cfg.interval_sec,
        history::dir().display()
    ));
    loop {
        let procs = probe::procs()?;
        let mem = probe::memory()?;
        let now = Instant::now();
        let slim_copy = slim(&procs);
        if let Some((prev_procs, prev_t)) = &prev {
            let cpu = cpu_between(prev_procs, &procs, now - *prev_t);
            let mut snap = Snapshot::build(procs, cpu, mem);
            if let Err(e) = history::append(&to_sample(&snap)) {
                logf(&format!("write history: {e}"));
            }
            warn_streak = if snap.mem.pressure >= 2 {
                warn_streak + 1
            } else {
                0
            };
            if warn_streak >= 2 {
                react(&cfg, &mut snap, &mut last_notify, &mut last_auto);
            } else if cfg.notify && cfg.habit_hints {
                hints.check(&cfg, &mut snap, &learned, &mut last_notify);
            }
        }
        if cfg.notify {
            disk_check(&cfg, &mut last_disk, last_notify);
        }
        if let Some(rx) = &relearn {
            match rx.try_recv() {
                Ok(h) => (learned, relearn) = (h, None),
                Err(mpsc::TryRecvError::Disconnected) => relearn = None,
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if now_unix() - last_prune > 6 * 3600 && relearn.is_none() {
            relearn = Some(housekeeping(cfg.retention_days));
            last_prune = now_unix();
        }
        prev = Some((slim_copy, now));
        std::thread::sleep(interval);
    }
}

/// Compress and prune history, then relearn habits from all of it, on a
/// background thread: reading days of history takes seconds, and sampling
/// must not pause for it. The habits arrive on the returned channel.
fn housekeeping(retention_days: u32) -> mpsc::Receiver<Vec<habits::Habit>> {
    let (tx, rx) = mpsc::channel();
    let work = move || {
        history::prune(retention_days);
        // Streamed through the learner, so it stays small.
        let learned = habits::learn_from_history(retention_days);
        if let Err(e) = habits::save_cached(&learned) {
            logf(&format!("write habits: {e}"));
        }
        let _ = tx.send(learned);
    };
    let spawned = std::thread::Builder::new()
        .name("housekeeping".into())
        .stack_size(512 << 10)
        .spawn(work);
    if let Err(e) = spawned {
        logf(&format!("housekeeping thread: {e}")); // retried in 6 h
    }
    rx
}

/// Only what CPU deltas need.
pub fn slim(ps: &[Proc]) -> Vec<Proc> {
    ps.iter()
        .map(|p| Proc {
            pid: p.pid,
            start: p.start,
            cpu_ns: p.cpu_ns,
            readable: p.readable,
            ..Default::default()
        })
        .collect()
}

/// What a group is, for habits: something you could stop or quit, or not.
fn kind_of(s: &Snapshot, g: &AppGroup) -> u8 {
    if is_dev_group(&g.name) {
        return KIND_DEV;
    }
    // Finder, the Dock and other OS parts are bundles under /System/Library;
    // Apple's own apps (Mail, Notes) under /System/Applications are fine. Only
    // the bundle counts: apps run helpers from /usr/bin too.
    let os_part = g
        .pids
        .iter()
        .filter_map(|&p| s.proc(p))
        .find(|p| p.path.contains(".app/Contents/"))
        .is_some_and(|p| p.path.starts_with("/System/Library/"));
    if g.is_app && !os_part && rules::may_suggest_quitting(&g.name) {
        KIND_APP
    } else {
        0
    }
}

pub fn to_sample(s: &Snapshot) -> Sample {
    let mb = |b: u64| (b >> 20) as u32;
    let mut smp = Sample {
        t: s.time,
        s: Sys {
            tot: mb(s.mem.total),
            used: mb(s.mem.used),
            comp: mb(s.mem.compressed),
            wired: mb(s.mem.wired),
            swap: mb(s.mem.swap_used),
            pr: s.mem.pressure,
        },
        ..Default::default()
    };
    for g in s.groups.iter().take_while(|g| g.mb >= 50).take(60) {
        smp.g.push(Group {
            n: g.name.clone(),
            m: g.mb as u32,
            c: (g.cpu_percent.max(0.0) * 10.0) as u32,
            k: g.procs.min(u16::MAX as usize) as u16,
            q: kind_of(s, g),
        });
    }
    // Agent sessions per workspace, for the report. Workspace names come from
    // each session's cwd: one syscall per session.
    for w in agents::account(s, None)
        .workspaces
        .iter()
        .filter(|w| w.mb >= 20)
        .take(30)
    {
        smp.a.push(Group {
            n: w.name.clone(),
            m: w.mb as u32,
            c: (w.cpu_percent.max(0.0) * 10.0) as u32,
            k: w.sessions.min(u16::MAX as usize) as u16,
            q: 0,
        });
    }
    // Only what idle detection needs: big processes, dev daemons, and detached
    // non-app processes (orphan candidates). Apps are covered by groups.
    let me = uid();
    for p in &s.procs {
        let g = s.group_of.get(&p.pid).map(String::as_str).unwrap_or("");
        let keep = p.footprint >= 512 << 20
            || (p.ppid == 1
                && matches!(
                    g,
                    "Gradle daemons"
                        | "Kotlin daemon"
                        | "Maven daemon"
                        | "nx daemon"
                        | "turbo daemon"
                ))
            // Dev servers, test runners and model runners: idle rules need their history.
            || (p.uid == me && p.footprint >= 20 << 20 && dev_kind(p).is_some())
            || (p.uid == me
                && p.ppid == 1
                && p.footprint >= 20 << 20
                && !p.path.contains(".app/Contents/")
                && p.app.is_empty()
                && !is_system_path(&p.path));
        if let (true, Some(c)) = (keep, s.cpu.get(&p.pid)) {
            smp.p.push(ProcRec {
                i: p.pid,
                st: p.start,
                m: mb(p.footprint),
                c: (c * 10.0) as u32,
            });
        }
    }
    smp
}

fn react(cfg: &Config, snap: &mut Snapshot, last_notify: &mut i64, last_auto: &mut i64) {
    let window = cfg.idle_minutes as i64 * 60;
    snap.attach_history(&history::load(now_unix() - window - 120), window);
    // Pick up rules.d edits without restarting the sampler.
    let mut cfg = cfg.clone();
    (cfg.custom_rules, cfg.rule_errors) = crate::analyze::custom::load(&config::rules_dir());
    let cfg = &cfg;
    let fs = rules::suggest(snap, cfg);
    let now = now_unix();

    if cfg.auto_free_safe && now - *last_auto > 600 {
        *last_auto = now;
        let mut freed = 0;
        let mut names = Vec::new();
        for f in fs.iter().filter(|f| f.safety == SAFE && f.actionable()) {
            let r = act::execute(f, false);
            if r.ok {
                freed += r.estimated_freed_mb;
                names.push(f.title.clone());
                logf(&format!("auto-freed {} ({})", f.id, fmt_mb(f.frees_mb)));
            }
        }
        if freed > 0 && cfg.notify {
            notify(&format!("Freed {}", fmt_mb(freed)), &names.join(", "));
            *last_notify = now;
            return;
        }
    }

    if !cfg.notify || now - *last_notify < 1800 {
        return;
    }
    let actionable: Vec<_> = fs.iter().filter(|f| f.actionable()).collect();
    let total: u64 = actionable.iter().map(|f| f.frees_mb).sum();
    if total < 512 {
        return;
    }
    let top: Vec<String> = actionable
        .iter()
        .take(3)
        .map(|f| format!("{} ({})", f.title, fmt_mb(f.frees_mb)))
        .collect();
    *last_notify = now;
    notify(
        &format!(
            "Memory pressure {} · {} reclaimable",
            probe::pressure_name(snap.mem.pressure),
            fmt_mb(total)
        ),
        &format!("{}. Run: ramster free", top.join(", ")),
    );
}

/// Nearly full disk: macOS swaps to disk, so say so (at most every 12 hours,
/// across daemon restarts). One statfs call; the cleanup scan itself only runs
/// when the user asks. Has its own timer: memory-pressure warnings must not be
/// held back by it.
fn disk_check(cfg: &Config, last_disk: &mut i64, last_notify: i64) {
    let now = now_unix();
    if !disk_due(now, *last_disk, last_notify) {
        return;
    }
    let Some(d) = crate::clean::disk(cfg).filter(|d| d.low) else {
        return;
    };
    *last_disk = now;
    let path = disk_stamp_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(&path, now.to_string());
    logf(&format!("low disk: {} free", fmt_mb(d.free_mb)));
    notify(
        &format!("Disk almost full: {} free", fmt_mb(d.free_mb)),
        "macOS swaps to disk; without room, memory pressure turns into hangs. Run: ramster clean",
    );
}

/// 12 h since the last disk warning, and not right on top of another notification.
fn disk_due(now: i64, last_disk: i64, last_notify: i64) -> bool {
    now - last_disk >= 12 * 3600 && now - last_notify >= 600
}

fn disk_stamp_path() -> std::path::PathBuf {
    config::home().join("disk-notified")
}

fn read_stamp(p: &std::path::Path) -> i64 {
    std::fs::read_to_string(p)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
}

// ---- habit hints -------------------------------------------------------------

/// "The Android emulator is usually idle by now": when an app is idle at an
/// hour it usually sits idle, say so once a day, with the command that frees it.
#[derive(Default)]
struct Hints {
    last_check: i64,
    /// app → local date it was last mentioned.
    told: std::collections::HashMap<String, String>,
}

impl Hints {
    fn check(
        &mut self,
        cfg: &Config,
        snap: &mut Snapshot,
        learned: &[habits::Habit],
        last_notify: &mut i64,
    ) {
        let now = now_unix();
        if now - self.last_check < 900 || now - *last_notify < 1800 {
            return;
        }
        self.last_check = now;
        let today = local_date(now);
        let due: Vec<&habits::Habit> = habits::due(learned, local_hour(now) as u32)
            .filter(|h| self.told.get(&h.app) != Some(&today))
            .filter(|h| {
                let Some(g) = snap.group(&h.app).filter(|g| g.mb >= 1024) else {
                    return false;
                };
                let names: Vec<&str> = g
                    .pids
                    .iter()
                    .filter_map(|&p| snap.proc(p))
                    .flat_map(|p| [p.name.as_str(), p.args.as_str()])
                    .collect();
                habits::allowed(h, cfg, &names)
            })
            .collect();
        if due.is_empty() {
            return;
        }
        let window = cfg.idle_minutes as i64 * 60;
        snap.attach_history(&history::load(now - window - 120), window);
        let Some(h) = due
            .into_iter()
            .filter(|h| {
                let i = snap.idle_group(&h.app, cfg.idle_minutes);
                i.known && i.idle
            })
            .max_by_key(|h| snap.group(&h.app).map(|g| g.mb))
        else {
            return;
        };
        let Some(g) = snap.group(&h.app) else { return };
        // Name the finding that frees it, when a rule has one.
        let fs = rules::suggest(snap, cfg);
        let how = fs
            .iter()
            .filter(|f| f.actionable())
            .find(|f| f.pids.iter().any(|p| g.pids.contains(p)))
            .map(|f| format!("Run: ramster free {}", f.id))
            .unwrap_or_else(|| "Quit it if you're done for now.".into());
        notify(
            &format!("{} is usually idle by now", h.app),
            &format!(
                "It's idle again and holds {} (on your days it's idle {}). {how}",
                fmt_mb(g.mb),
                h.when()
            ),
        );
        logf(&format!("habit hint: {} ({})", h.app, h.when()));
        self.told.insert(h.app.clone(), today);
        *last_notify = now;
    }
}

// ---- notifications ------------------------------------------------------------

#[cfg(target_os = "macos")]
fn applescript_str(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Notification as ramster.app when it's installed: its name and icon, and
/// clicking opens the ramster menu. Its `--notify` mode exits 0 only when the
/// system accepted the notification; otherwise (notifications off, not decided
/// yet, no app) AppleScript posts it, shown as Script Editor's, so a warning
/// is never lost.
#[cfg(target_os = "macos")]
fn notify(title: &str, body: &str) {
    if let Some(app) = app_bundle() {
        let bin = app.join("Contents/MacOS/ramster-bar");
        let (ok, _) = run(
            Duration::from_secs(15),
            &bin.to_string_lossy(),
            &["--notify", title, body],
        );
        if ok {
            return;
        }
    }
    let script = format!(
        "display notification {} with title {}",
        applescript_str(body),
        applescript_str(&format!("ramster: {title}"))
    );
    let _ = run(Duration::from_secs(10), "osascript", &["-e", &script]);
}

/// ramster.app to post notifications through: the bundle this binary lives in,
/// else ~/Applications, /Applications, or next to a Homebrew install.
#[cfg(target_os = "macos")]
pub fn app_bundle() -> Option<std::path::PathBuf> {
    let exe = std::env::current_exe().ok()?.canonicalize().ok();
    app_bundle_for(
        exe.as_deref(),
        &std::path::Path::new(&crate::util::home()).join("Applications"),
        std::path::Path::new("/Applications"),
    )
}

#[cfg(target_os = "macos")]
fn app_bundle_for(
    exe: Option<&std::path::Path>,
    user_apps: &std::path::Path,
    system_apps: &std::path::Path,
) -> Option<std::path::PathBuf> {
    use std::path::PathBuf;
    let mut cands: Vec<PathBuf> = Vec::new();
    if let Some(exe) = exe {
        // X.app/Contents/MacOS/ramster
        if let Some(app) = exe.ancestors().nth(3) {
            if app.extension().is_some_and(|x| x == "app") {
                cands.push(app.to_path_buf());
            }
        }
    }
    cands.push(user_apps.join("ramster.app"));
    cands.push(system_apps.join("ramster.app"));
    // Homebrew: <prefix>/bin/ramster next to <prefix>/ramster.app
    if let Some(prefix) = exe.and_then(|e| e.parent()?.parent()) {
        cands.push(prefix.join("ramster.app"));
    }
    // Older copies don't know `--notify` and would start a second menu bar item.
    cands
        .into_iter()
        .find(|a| a.join("Contents/MacOS/ramster-bar").is_file() && can_notify(a))
}

/// Does this ramster.app declare `RamsterCanNotify` = true? plutil reads XML
/// and binary plists alike.
#[cfg(target_os = "macos")]
fn can_notify(app: &std::path::Path) -> bool {
    let plist = app.join("Contents/Info.plist");
    let (ok, out) = run(
        Duration::from_secs(5),
        "/usr/bin/plutil",
        &[
            "-extract",
            "RamsterCanNotify",
            "raw",
            "-o",
            "-",
            &plist.to_string_lossy(),
        ],
    );
    ok && out.trim() == "true"
}

/// Desktop notification through the freedesktop `notify-send`, when installed.
#[cfg(not(target_os = "macos"))]
fn notify(title: &str, body: &str) {
    if let Some(bin) = crate::util::which("notify-send", &[]) {
        let title = format!("ramster: {title}");
        let _ = run(
            Duration::from_secs(10),
            &bin,
            &["--app-name=ramster", &title, body],
        );
    }
}

// ---- running at login: launchd (macOS) or a systemd user service (Linux) ------

/// Is the background sampler installed?
pub fn agent_installed() -> bool {
    service::installed()
}

/// install | uninstall | status. `exe` is the ramster CLI binary to run as the
/// daemon (defaults to the current executable).
pub fn cmd_agent(sub: &str, exe: Option<std::path::PathBuf>) -> Result<(), String> {
    match sub {
        "install" => {
            let exe = match exe {
                Some(p) => p,
                None => std::env::current_exe().map_err(|e| e.to_string())?,
            };
            let exe = exe.canonicalize().map_err(|e| e.to_string())?;
            let exe = exe.to_string_lossy().into_owned();
            if exe.contains("/target/debug/") || exe.starts_with("/tmp/") || exe.contains("/T/") {
                return Err(format!("install a real binary first (make install / cargo install); {exe} looks temporary"));
            }
            config::write_default().map_err(|e| e.to_string())?;
            let log = config::home()
                .join("daemon.log")
                .to_string_lossy()
                .into_owned();
            service::install(&exe, &log)?;
            println!(
                "Installed. The sampler runs at login and checks memory every {}s.",
                Config::load().interval_sec
            );
            println!("  config:  {}", config::path().display());
            println!("  history: {}", history::dir().display());
            println!("  log:     {log}");
            println!("Run `ramster report` after a few hours to see your usage pattern.");
        }
        "uninstall" => {
            service::uninstall()?;
            println!(
                "Uninstalled. History is kept in {}",
                history::dir().display()
            );
        }
        "status" => {
            let pid = match (service::installed(), service::running_pid()) {
                (_, Some(pid)) if pid > 0 => pid,
                (true, _) => {
                    println!(
                        "Installed, but not running right now. Check: {}",
                        service::HINT
                    );
                    return Ok(());
                }
                (false, _) => {
                    println!("Not installed. Install with: ramster agent install");
                    return Ok(());
                }
            };
            println!("Running (pid {pid}).");
            if let Some(p) = probe::procs()?.into_iter().find(|p| p.pid == pid) {
                println!(
                    "  daemon memory: {:.1} MB",
                    p.footprint as f64 / (1u64 << 20) as f64
                );
            }
            println!(
                "  samples in the last 24h: {}",
                history::load(now_unix() - 86_400).len()
            );
            println!("  config: {}", config::path().display());
        }
        _ => return Err("usage: ramster agent install|uninstall|status".into()),
    }
    Ok(())
}

#[cfg(target_os = "macos")]
mod service {
    use std::time::{Duration, Instant};

    use super::LABEL;
    use crate::util::{run, uid};

    fn domain() -> String {
        format!("gui/{}", uid())
    }

    fn target() -> String {
        format!("{}/{LABEL}", domain())
    }

    /// `bootout` returns before the old job is torn down; wait until launchd
    /// forgets the service so an immediate `bootstrap` doesn't fail with EIO.
    fn bootout_and_wait(service: &str) {
        if !run(Duration::from_secs(5), "launchctl", &["print", service]).0 {
            return; // not loaded
        }
        let _ = run(Duration::from_secs(10), "launchctl", &["bootout", service]);
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline
            && run(Duration::from_secs(5), "launchctl", &["print", service]).0
        {
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    fn bootstrap_with_retry(domain: &str, plist: &str) -> Result<(), String> {
        let mut last = String::new();
        for attempt in 0..5 {
            let (ok, out) = run(
                Duration::from_secs(10),
                "launchctl",
                &["bootstrap", domain, plist],
            );
            if ok {
                return Ok(());
            }
            last = out;
            std::thread::sleep(Duration::from_millis(300 * (attempt + 1)));
        }
        Err(format!("launchctl bootstrap: {last}"))
    }

    fn plist_path() -> String {
        format!("{}/Library/LaunchAgents/{LABEL}.plist", crate::util::home())
    }

    fn xml_escape(s: &str) -> String {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    }

    pub const HINT: &str =
        "launchctl print gui/$(id -u)/dev.ramster.daemon, and ~/.ramster/daemon.log";

    pub fn installed() -> bool {
        std::path::Path::new(&plist_path()).exists()
    }

    pub fn install(exe: &str, log: &str) -> Result<(), String> {
        let plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{LABEL}</string>
  <key>ProgramArguments</key><array><string>{exe}</string><string>daemon</string></array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>ProcessType</key><string>Background</string>
  <key>LowPriorityIO</key><true/>
  <key>Nice</key><integer>10</integer>
  <key>StandardErrorPath</key><string>{log}</string>
  <key>StandardOutPath</key><string>{log}</string>
  <key>EnvironmentVariables</key><dict><key>PATH</key><string>/usr/local/bin:/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin</string></dict>
</dict>
</plist>
"#,
            exe = xml_escape(exe),
            log = xml_escape(log)
        );
        let path = plist_path();
        if let Some(dir) = std::path::Path::new(&path).parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        bootout_and_wait(&target());
        std::fs::write(&path, plist).map_err(|e| e.to_string())?;
        bootstrap_with_retry(&domain(), &path)
    }

    pub fn uninstall() -> Result<(), String> {
        bootout_and_wait(&target());
        match std::fs::remove_file(plist_path()) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    }

    /// Some(pid) when launchd has the job loaded (pid 0 if not running right now).
    pub fn running_pid() -> Option<i32> {
        let (ok, out) = run(Duration::from_secs(5), "launchctl", &["print", &target()]);
        ok.then(|| {
            out.lines()
                .find_map(|l| l.trim().strip_prefix("pid = "))
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(0)
        })
    }
}

/// A systemd user unit: runs at login, restarts if it dies, low priority.
#[cfg(any(target_os = "linux", test))]
pub fn systemd_unit(exe: &str, log: &str) -> String {
    // systemd unit syntax: quote the command path, escape `\` and `"`, double
    // `%` (specifiers) and `$` (ExecStart expands $VAR).
    let q = |s: &str| {
        format!(
            "\"{}\"",
            s.replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('%', "%%")
                .replace('$', "$$")
        )
    };
    let raw = |s: &str| s.replace('%', "%%");
    format!(
        "[Unit]
Description=ramster memory sampler
Documentation=https://github.com/wasborntobeawesome/ramster

[Service]
ExecStart={} daemon
Restart=always
RestartSec=10
Nice=10
IOSchedulingClass=idle
StandardOutput=append:{}
StandardError=append:{}

[Install]
WantedBy=default.target
",
        q(exe),
        raw(log),
        raw(log)
    )
}

#[cfg(target_os = "linux")]
mod service {
    use std::time::Duration;

    use crate::util::run;

    const UNIT: &str = "ramster.service";

    fn unit_path() -> std::path::PathBuf {
        let base = match std::env::var("XDG_CONFIG_HOME") {
            Ok(d) if !d.is_empty() => std::path::PathBuf::from(d),
            _ => std::path::Path::new(&crate::util::home()).join(".config"),
        };
        base.join("systemd/user").join(UNIT)
    }

    fn systemctl(args: &[&str]) -> Result<String, String> {
        let mut all = vec!["--user"];
        all.extend_from_slice(args);
        match run(Duration::from_secs(20), "systemctl", &all) {
            (true, out) => Ok(out),
            (false, out) => Err(format!("systemctl --user {}: {out}", args.join(" "))),
        }
    }

    pub const HINT: &str = "systemctl --user status ramster, and ~/.ramster/daemon.log";

    pub fn installed() -> bool {
        unit_path().exists()
    }

    pub fn install(exe: &str, log: &str) -> Result<(), String> {
        let path = unit_path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        std::fs::write(&path, super::systemd_unit(exe, log)).map_err(|e| e.to_string())?;
        let started = systemctl(&["daemon-reload"])
            .and_then(|_| systemctl(&["enable", UNIT]))
            .and_then(|_| systemctl(&["restart", UNIT]));
        if let Err(e) = started {
            // Don't leave a unit behind that makes us look installed.
            let _ = std::fs::remove_file(&path);
            let _ = systemctl(&["daemon-reload"]);
            return Err(format!(
                "{e}\n(is there a systemd user session? `systemctl --user status` should work)"
            ));
        }
        Ok(())
    }

    pub fn uninstall() -> Result<(), String> {
        if installed() {
            let _ = systemctl(&["disable", "--now", UNIT]);
            std::fs::remove_file(unit_path()).map_err(|e| e.to_string())?;
            let _ = systemctl(&["daemon-reload"]);
        }
        Ok(())
    }

    pub fn running_pid() -> Option<i32> {
        let out = systemctl(&["show", "--property=MainPID", "--value", UNIT]).ok()?;
        out.trim().parse::<i32>().ok().filter(|&p| p > 0)
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
mod service {
    const NO: &str = "the background sampler needs launchd (macOS) or systemd (Linux)";
    pub const HINT: &str = NO;
    pub fn installed() -> bool {
        false
    }
    pub fn install(_exe: &str, _log: &str) -> Result<(), String> {
        Err(NO.into())
    }
    pub fn uninstall() -> Result<(), String> {
        Ok(())
    }
    pub fn running_pid() -> Option<i32> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn finds_the_app_to_notify_through() {
        let root = std::env::temp_dir().join(format!("ramster-appb-{}", std::process::id()));
        let plist = |v: &str| {
            format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\"><dict>\
                 <key>CFBundleIdentifier</key><string>dev.ramster.bar</string>{v}</dict></plist>\n"
            )
        };
        // An app bundle at `rel` whose Info.plist has `extra`.
        let app = |rel: &str, extra: &str| {
            let a = root.join(rel);
            std::fs::create_dir_all(a.join("Contents/MacOS")).unwrap();
            std::fs::write(a.join("Contents/MacOS/ramster-bar"), b"").unwrap();
            std::fs::write(a.join("Contents/Info.plist"), plist(extra)).unwrap();
        };
        let yes = "<key>RamsterCanNotify</key><true/>";
        let user = root.join("home/Applications");
        let system = root.join("Applications");
        std::fs::create_dir_all(&system).unwrap();
        app("dist/ramster.app", yes);
        std::fs::write(root.join("dist/ramster.app/Contents/MacOS/ramster"), b"").unwrap();
        app("Cellar/ramster/1.0/ramster.app", yes);
        std::fs::create_dir_all(root.join("Cellar/ramster/1.0/bin")).unwrap();
        std::fs::write(root.join("Cellar/ramster/1.0/bin/ramster"), b"").unwrap();
        // Older copies (no key, or false) are never used.
        app("home/Applications/ramster.app", "");
        app(
            "Applications/ramster.app",
            "<key>RamsterCanNotify</key><false/>",
        );

        let find = |exe: &str| app_bundle_for(Some(&root.join(exe)), &user, &system);
        // The CLI inside a bundle uses its own app.
        assert_eq!(
            find("dist/ramster.app/Contents/MacOS/ramster"),
            Some(root.join("dist/ramster.app"))
        );
        // Homebrew: the app next to bin/.
        let brew = "Cellar/ramster/1.0/bin/ramster";
        assert_eq!(
            find(brew),
            Some(root.join("Cellar/ramster/1.0/ramster.app"))
        );
        // An up-to-date ~/Applications copy wins, also as a binary plist.
        app("home/Applications/ramster.app", yes);
        let info = user.join("ramster.app/Contents/Info.plist");
        let (ok, out) = run(
            Duration::from_secs(5),
            "/usr/bin/plutil",
            &["-convert", "binary1", &info.to_string_lossy()],
        );
        assert!(ok, "{out}");
        assert_eq!(find(brew), Some(user.join("ramster.app")));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn disk_warning_has_its_own_timer() {
        let now = 1_800_000_000;
        assert!(disk_due(now, 0, 0));
        assert!(!disk_due(now, now - 3600, 0)); // warned an hour ago
        assert!(disk_due(now, now - 13 * 3600, 0));
        assert!(!disk_due(now, 0, now - 60)); // another notification just went out
        let dir = std::env::temp_dir().join(format!("ramster-stamp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("disk-notified");
        assert_eq!(read_stamp(&f), 0);
        std::fs::write(&f, "1234\n").unwrap();
        assert_eq!(read_stamp(&f), 1234);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn systemd_unit_quotes_paths() {
        let u = systemd_unit("/home/me/My Tools/ramster", "/home/me/.ramster/daemon.log");
        assert!(
            u.contains("ExecStart=\"/home/me/My Tools/ramster\" daemon\n"),
            "{u}"
        );
        assert!(u.contains("StandardOutput=append:/home/me/.ramster/daemon.log\n"));
        assert!(u.contains("WantedBy=default.target"));
        assert!(systemd_unit("/x/100%/ramster", "/l").contains("ExecStart=\"/x/100%%/ramster\""));
        assert!(systemd_unit("/home/me/$tools/ramster", "/l")
            .contains("ExecStart=\"/home/me/$$tools/ramster\" daemon"));
    }
}

#[cfg(test)]
mod kind_tests {
    use super::*;
    use crate::probe::Mem;

    fn proc(pid: i32, ppid: i32, name: &str, path: &str, args: &str) -> Proc {
        Proc {
            pid,
            ppid,
            uid: uid(),
            name: name.into(),
            path: path.into(),
            args: args.into(),
            start: 1,
            footprint: 600 << 20,
            readable: true,
            resp_pid: pid,
            ..Default::default()
        }
    }

    #[test]
    fn samples_say_what_each_group_is() {
        let procs = vec![
            proc(
                10,
                1,
                "Slack",
                "/Applications/Slack.app/Contents/MacOS/Slack",
                "",
            ),
            proc(
                11,
                1,
                "Finder",
                "/System/Library/CoreServices/Finder.app/Contents/MacOS/Finder",
                "",
            ),
            proc(
                12,
                1,
                "Mail",
                "/System/Applications/Mail.app/Contents/MacOS/Mail",
                "",
            ),
            proc(
                13,
                1,
                "Google Chrome",
                "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
                "",
            ),
            proc(
                14,
                1,
                "java",
                "/usr/bin/java",
                "java org.gradle.launcher.daemon.bootstrap.GradleDaemon 9.1",
            ),
            proc(15, 1, "claude", "/opt/claude/claude", "claude"),
            proc(
                16,
                1,
                "postgres",
                "/opt/homebrew/bin/postgres",
                "postgres -D /db",
            ),
            // An app with a helper from /usr/bin is still an app.
            proc(
                17,
                1,
                "studio",
                "/Applications/Android Studio.app/Contents/MacOS/studio",
                "",
            ),
            Proc {
                resp_pid: 17,
                ..proc(18, 17, "fsnotifier", "/usr/bin/fsnotifier", "")
            },
        ];
        let s = Snapshot::build(procs, Default::default(), Mem::default());
        let smp = to_sample(&s);
        let kind = |n: &str| smp.g.iter().find(|g| g.n == n).map(|g| g.q);
        assert_eq!(kind("Slack"), Some(KIND_APP));
        assert_eq!(kind("Mail"), Some(KIND_APP));
        assert_eq!(kind("Finder"), Some(0));
        assert_eq!(kind("Google Chrome"), Some(0));
        assert_eq!(kind("Gradle daemons"), Some(KIND_DEV));
        assert_eq!(kind("AI agents"), Some(0));
        assert_eq!(kind("postgres"), Some(0));
        assert_eq!(kind("Android Studio"), Some(KIND_APP));
    }
}
