//! Human-readable terminal output.

use std::io::IsTerminal;
use std::sync::OnceLock;

use crate::analyze::agents::Accounting;
use crate::analyze::report::Report;
use crate::analyze::rules::{Finding, CONFIRM, SAFE};
use crate::analyze::Snapshot;
use crate::clean::{Disk, Item as CleanItem};
use crate::probe::pressure_name;
use crate::util::{fmt_gb, fmt_mb, fmt_minutes, fmt_stamp};

pub const RED: &str = "31";
pub const GREEN: &str = "32";
pub const YELLOW: &str = "33";
pub const BLUE: &str = "34";
pub const CYAN: &str = "36";
pub const DIM: &str = "2";
pub const BOLD: &str = "1";

fn color_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none())
}

pub fn c(code: &str, s: &str) -> String {
    if color_on() {
        format!("\x1b[{code}m{s}\x1b[0m")
    } else {
        s.to_string()
    }
}

pub fn pressure_word(level: i32) -> String {
    let n = pressure_name(level);
    match n {
        "critical" => c(&format!("{RED};{BOLD}"), &n.to_uppercase()),
        "warning" => c(&format!("{YELLOW};{BOLD}"), &n.to_uppercase()),
        _ => c(GREEN, n),
    }
}

fn trunc(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(n - 1).collect::<String>())
    }
}

pub fn mem_line(s: &Snapshot) {
    let m = &s.mem;
    println!(
        "{} {} / {} used · {} compressed · swap {} · pressure {}\n",
        c(BOLD, "Memory"),
        fmt_gb(m.used),
        fmt_gb(m.total),
        fmt_gb(m.compressed),
        fmt_gb(m.swap_used),
        pressure_word(m.pressure)
    );
}

pub fn mem(s: &Snapshot) {
    let m = &s.mem;
    mem_line(s);
    const W: f64 = 48.0;
    let seg = |b: u64| (b as f64 / m.total.max(1) as f64 * W) as usize;
    let (a, w, cp, ca) = (seg(m.app), seg(m.wired), seg(m.compressed), seg(m.cached));
    let rest = (W as usize).saturating_sub(a + w + cp + ca);
    println!(
        "  {}{}{}{}{}",
        c(BLUE, &"█".repeat(a)),
        c(RED, &"█".repeat(w)),
        c(YELLOW, &"█".repeat(cp)),
        c(CYAN, &"▒".repeat(ca)),
        c(DIM, &"░".repeat(rest))
    );
    println!(
        "  {} app {}  {} wired {}  {} compressed {}  {} cache {}  free {}\n",
        c(BLUE, "■"),
        fmt_gb(m.app),
        c(RED, "■"),
        fmt_gb(m.wired),
        c(YELLOW, "■"),
        fmt_gb(m.compressed),
        c(CYAN, "■"),
        fmt_gb(m.cached),
        fmt_gb(m.free)
    );
    if m.compressed > m.total / 4 {
        println!(
            "  {} {} of RAM is compressed memory. That costs CPU and is why the Mac feels slow.\n",
            c(YELLOW, "!"),
            fmt_gb(m.compressed)
        );
    }
}

pub fn groups(s: &Snapshot, n: usize) {
    println!(
        "{}{}",
        c(BOLD, "Top memory users"),
        c(DIM, " (helpers grouped under their app)")
    );
    let total_mb = (s.mem.total >> 20).max(1) as f64;
    for g in s.groups.iter().take(n) {
        let cpu = if g.cpu_percent >= 0.0 {
            format!("{:5.1}% cpu", g.cpu_percent)
        } else {
            String::new()
        };
        let bar = "▇".repeat((g.mb as f64 / total_mb * 60.0) as usize + 1);
        println!(
            "  {:<26} {:>9} {:>4} procs {}  {}",
            trunc(&g.name, 26),
            fmt_mb(g.mb),
            g.procs,
            c(DIM, &cpu),
            c(CYAN, &bar)
        );
    }
    println!();
}

/// One line of a tiered list: a memory finding or a disk cleanup item.
pub struct Row<'a> {
    pub safety: &'a str,
    pub actionable: bool,
    pub mb: u64,
    pub title: &'a str,
    pub id: &'a str,
    pub detail: &'a str,
    pub tip: &'a str,
}

struct Labels<'a> {
    nothing: &'a str,
    safe: &'a str,
    safe_hint: &'a str,
    confirm: &'a str,
    confirm_hint: &'a str,
    footer: &'a str,
    /// Show sizes on advice lines (disk items have one; memory advice doesn't).
    info_size: bool,
}

pub fn findings(fs: &[Finding], compact: bool) {
    let rows: Vec<Row> = fs
        .iter()
        .map(|f| Row {
            safety: f.safety,
            actionable: f.actionable(),
            mb: f.frees_mb,
            title: &f.title,
            id: &f.id,
            detail: &f.detail,
            tip: &f.tip,
        })
        .collect();
    tiered(
        &rows,
        compact,
        &Labels {
            nothing: "Nothing obvious to free. Memory use looks intentional.",
            safe: "SAFE TO FREE",
            safe_hint: "restarts on demand, nothing lost · ramster free --safe",
            confirm: "NEEDS YOUR OK",
            confirm_hint: "stops something you may be using · ramster free <id>",
            footer: "Run `ramster suggest` for details and tips, `ramster free --safe` to reclaim the safe items.",
            info_size: false,
        },
    );
}

/// `ramster clean`: disk line, then what can be cleaned by tier.
pub fn clean(disk: Option<&Disk>, items: &[CleanItem]) {
    if let Some(d) = disk {
        disk_line(d);
    }
    let rows: Vec<Row> = items
        .iter()
        .map(|i| Row {
            safety: i.safety,
            actionable: i.actionable(),
            mb: i.frees_mb,
            title: &i.title,
            id: &i.id,
            detail: &i.detail,
            tip: &i.tip,
        })
        .collect();
    tiered(
        &rows,
        false,
        &Labels {
            nothing:
                "Nothing worth cleaning: no big caches, old build data or unused simulators found.",
            safe: "SAFE TO CLEAN",
            safe_hint: "rebuilt or downloaded again on demand · ramster clean --safe",
            confirm: "NEEDS YOUR OK",
            confirm_hint: "deletes something you may still want · ramster clean <id>",
            footer: "",
            info_size: true,
        },
    );
}

pub fn disk_line(d: &Disk) {
    let free = fmt_mb(d.free_mb);
    let line = format!(
        "{} {} free of {} ({:.0}% used)",
        c(BOLD, "Disk"),
        if d.low {
            c(&format!("{RED};{BOLD}"), &free)
        } else {
            free
        },
        fmt_mb(d.total_mb),
        d.used_percent()
    );
    if d.low {
        println!(
            "{line} · {}\n",
            c(YELLOW, "low: macOS needs free disk for swap")
        );
    } else {
        println!("{line}\n");
    }
}

/// One line under the memory overview when the disk is nearly full.
pub fn disk_warning(d: &Disk) {
    println!(
        "  {} Only {} of disk left. macOS swaps to disk; when it runs out, memory pressure turns into hangs. Run `ramster clean`.\n",
        c(YELLOW, "!"),
        fmt_mb(d.free_mb)
    );
}

fn tiered(rows: &[Row], compact: bool, l: &Labels) {
    if rows.is_empty() {
        println!("{}", c(GREEN, l.nothing));
        return;
    }
    let safe: Vec<&Row> = rows
        .iter()
        .filter(|f| f.safety == SAFE && f.actionable)
        .collect();
    let confirm: Vec<&Row> = rows
        .iter()
        .filter(|f| f.safety == CONFIRM && f.actionable)
        .collect();
    let info: Vec<&Row> = rows.iter().filter(|f| !f.actionable).collect();
    let section = |title: String, hint: &str, list: &[&Row]| {
        if list.is_empty() {
            return;
        }
        println!("{title}  {}", c(DIM, hint));
        for f in list {
            println!(
                "  {:<9} {}  {}",
                fmt_mb(f.mb),
                f.title,
                c(DIM, &format!("[{}]", f.id))
            );
            if !f.detail.is_empty() {
                println!("            {}", c(DIM, f.detail));
            }
            if !f.tip.is_empty() && !compact {
                println!("            {} {}", c(CYAN, "tip:"), f.tip);
            }
        }
        println!();
    };
    let sum = |l: &[&Row]| l.iter().map(|f| f.mb).sum::<u64>();
    section(
        c(
            &format!("{GREEN};{BOLD}"),
            &format!("{} · {}", l.safe, fmt_mb(sum(&safe))),
        ),
        l.safe_hint,
        &safe,
    );
    section(
        c(
            &format!("{YELLOW};{BOLD}"),
            &format!("{} · {}", l.confirm, fmt_mb(sum(&confirm))),
        ),
        l.confirm_hint,
        &confirm,
    );
    if !info.is_empty() {
        println!("{}", c(BOLD, "ADVICE"));
        for f in info {
            let mut line = f.title.to_string();
            if l.info_size && f.mb > 0 {
                line += &format!(" · {}", fmt_mb(f.mb));
            }
            if !f.detail.is_empty() {
                line += &c(DIM, &format!(" ({})", f.detail));
            }
            println!("  • {line}");
            if !f.tip.is_empty() && !compact {
                println!("    {}", c(DIM, f.tip));
            }
        }
        println!();
    }
    if compact && !l.footer.is_empty() {
        println!("{}", c(DIM, l.footer));
    }
}

pub fn agents(a: &Accounting, total_bytes: u64) {
    if a.sessions.is_empty() {
        println!("{}", c(DIM, "No AI agent sessions running."));
        return;
    }
    println!(
        "{}  {}",
        c(
            BOLD,
            &format!(
                "AI agent sessions · {} · {}",
                a.sessions.len(),
                fmt_mb(a.total_mb)
            )
        ),
        c(
            DIM,
            &format!(
                "{:.0}% of RAM, with everything each session started",
                a.total_mb as f64 / (total_bytes >> 20).max(1) as f64 * 100.0
            )
        )
    );
    for x in &a.sessions {
        let cpu = if x.cpu_percent >= 0.0 {
            format!("cpu {:.1}%", x.cpu_percent)
        } else {
            String::new()
        };
        let you = if x.current {
            c(GREEN, " ← this session")
        } else {
            String::new()
        };
        println!(
            "  {:>9}  {:<10} {:<28} {}{you}",
            fmt_mb(x.mb),
            trunc(&x.agent, 10),
            trunc(&x.workspace, 28),
            c(
                DIM,
                &format!(
                    "up {} · {} procs · {cpu} [pid {}]",
                    fmt_minutes(x.age_minutes as f64),
                    x.procs,
                    x.pid
                )
            )
        );
        if !x.parts.is_empty() {
            let parts: Vec<String> = x
                .parts
                .iter()
                .map(|p| format!("{} {}", p.name, fmt_mb(p.mb)))
                .collect();
            println!("             {}", c(DIM, &parts.join(", ")));
        }
    }
    println!();
    // Conductor names workspaces "<repo>/<workspace>": sum per repository too.
    let mut repos: Vec<(String, usize, u64)> = Vec::new();
    for w in &a.workspaces {
        let repo = w.name.split('/').next().unwrap_or(&w.name);
        match repos.iter_mut().find(|r| r.0 == repo) {
            Some(r) => (r.1, r.2) = (r.1 + w.sessions, r.2 + w.mb),
            None => repos.push((repo.to_string(), w.sessions, w.mb)),
        }
    }
    repos.sort_by(|x, y| y.2.cmp(&x.2).then(x.0.cmp(&y.0)));
    let shared = |n: usize| n > 1;
    if a.workspaces.iter().any(|w| shared(w.sessions)) {
        println!("{}", c(BOLD, "By workspace"));
        for w in &a.workspaces {
            println!(
                "  {:>9}  {:<39} {}",
                fmt_mb(w.mb),
                trunc(&w.name, 39),
                c(DIM, &format!("{} session(s)", w.sessions))
            );
        }
        println!();
    }
    if repos.len() < a.workspaces.len() && repos.iter().any(|r| shared(r.1)) {
        println!("{}", c(BOLD, "By repository"));
        for (name, n, mb) in &repos {
            println!(
                "  {:>9}  {:<39} {}",
                fmt_mb(*mb),
                trunc(name, 39),
                c(DIM, &format!("{n} session(s)"))
            );
        }
        println!();
    }
    println!(
        "{}",
        c(DIM, "Daemons that detach (Gradle, Kotlin, Docker) and orphaned MCP servers are not counted per session; see `ramster suggest`.")
    );
}

pub fn report(r: &Report) {
    println!(
        "{} {} → {}  ({} samples, {:.1} h observed)\n",
        c(BOLD, "Usage report"),
        fmt_stamp(r.from),
        fmt_stamp(r.to),
        r.samples,
        r.covered_hours
    );
    println!(
        "  RAM {:.0} GB · avg used {:.1} GB · avg compressed {:.1} GB (peak {:.1}) · peak swap {:.1} GB",
        r.total_gb, r.avg_used_gb, r.avg_compressed_gb, r.peak_compressed_gb, r.peak_swap_gb
    );
    println!(
        "  Pressure: {} normal  {} warning  {} critical\n",
        c(GREEN, &format!("{:.0}%", r.pressure_normal_percent)),
        c(YELLOW, &format!("{:.0}%", r.pressure_warning_percent)),
        c(RED, &format!("{:.0}%", r.pressure_critical_percent))
    );
    if r.pressure_by_hour_percent.iter().any(|&v| v > 0.0) {
        let blocks: Vec<char> = " ▁▂▃▄▅▆▇█".chars().collect();
        let line: String = r
            .pressure_by_hour_percent
            .iter()
            .map(|v| blocks[((v / 100.0) * (blocks.len() - 1) as f64) as usize])
            .collect();
        println!(
            "  Pressure by hour  {}\n                    {}\n",
            c(YELLOW, &line),
            c(DIM, "0     6     12    18   23")
        );
    }
    println!(
        "{}{}",
        c(BOLD, "Heaviest apps"),
        c(
            DIM,
            "  (avg while running · share of time running · idle share)"
        )
    );
    for u in &r.apps {
        println!(
            "  {:<26} {:>9}  peak {:<9}  on {:>3.0}%  idle {:>3.0}%  cpu {:>4.1}%",
            trunc(&u.name, 26),
            fmt_mb(u.avg_mb),
            fmt_mb(u.peak_mb),
            u.present_percent,
            u.idle_percent,
            u.avg_cpu_percent
        );
    }
    println!();
    if !r.forgotten.is_empty() {
        println!(
            "{}{}",
            c(BOLD, "Forgotten: memory held while doing nothing"),
            c(DIM, "  (GB × hours idle)")
        );
        for u in &r.forgotten {
            println!(
                "  {:<26} {:>6.1} GB·h  {}",
                trunc(&u.name, 26),
                u.idle_gb_hours,
                c(
                    DIM,
                    &format!(
                        "{} avg, idle {:.0}% of its time",
                        fmt_mb(u.avg_mb),
                        u.idle_percent
                    )
                )
            );
        }
        println!();
    }
    if !r.habits.is_empty() {
        println!(
            "{}{}",
            c(BOLD, "Habits"),
            c(DIM, "  (learned over all history: when apps sit idle)")
        );
        for h in r.habits.iter().take(8) {
            println!("  • {}", h.text);
        }
        println!();
    }
    if r.peak_agent_sessions > 0 {
        println!(
            "{}{}",
            c(BOLD, "AI agent sessions"),
            c(
                DIM,
                &format!(
                    "  (peak {} at once using {:.1} GB · {:.1} GB on average while any ran)",
                    r.peak_agent_sessions, r.peak_agents_gb, r.avg_agents_gb
                )
            )
        );
        for a in &r.agents {
            println!(
                "  {:<32} {:>9}  peak {:<9}  {:>5.1} h  {}",
                trunc(&a.workspace, 32),
                fmt_mb(a.avg_mb),
                fmt_mb(a.peak_mb),
                a.active_hours,
                c(DIM, &format!("up to {} session(s)", a.peak_sessions))
            );
        }
        println!();
    }
    if !r.advice.is_empty() {
        println!("{}", c(BOLD, "What to change"));
        for (i, a) in r.advice.iter().enumerate() {
            println!("  {}. {a}", i + 1);
        }
        println!();
    }
}
