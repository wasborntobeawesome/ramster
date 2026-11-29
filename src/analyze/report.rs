//! Behaviour report over the daemon's history.

use serde::Serialize;
use std::collections::HashMap;

use crate::history::Sample;
use crate::util::{fmt_mb, local_hour};

#[derive(Clone, Debug, Default, Serialize)]
pub struct AppUsage {
    pub name: String,
    /// Average while it was running.
    pub avg_mb: u64,
    pub peak_mb: u64,
    /// Share of the window it was running.
    pub present_percent: f64,
    pub avg_cpu_percent: f64,
    /// Share of its running time spent idle (<0.5% CPU).
    pub idle_percent: f64,
    /// Memory held while idle, GB × hours.
    pub idle_gb_hours: f64,
}

/// AI agent sessions in one workspace over the window.
#[derive(Clone, Debug, Default, Serialize)]
pub struct AgentUsage {
    pub workspace: String,
    /// Average while any session ran there.
    pub avg_mb: u64,
    pub peak_mb: u64,
    /// Hours with at least one session running.
    pub active_hours: f64,
    pub peak_sessions: u32,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Report {
    pub from: i64,
    pub to: i64,
    pub samples: usize,
    pub covered_hours: f64,
    pub total_gb: f64,
    pub avg_used_gb: f64,
    pub avg_compressed_gb: f64,
    pub peak_compressed_gb: f64,
    pub peak_swap_gb: f64,
    pub pressure_normal_percent: f64,
    pub pressure_warning_percent: f64,
    pub pressure_critical_percent: f64,
    /// % of samples at warning or worse, per local hour.
    pub pressure_by_hour_percent: [f64; 24],
    /// By average memory.
    pub apps: Vec<AppUsage>,
    /// By idle GB·h.
    pub forgotten: Vec<AppUsage>,
    /// Most AI agent sessions running at once, and their memory then.
    pub peak_agent_sessions: u32,
    pub peak_agents_gb: f64,
    /// Average memory of all agent sessions while any ran.
    pub avg_agents_gb: f64,
    /// Per workspace, by average memory.
    pub agents: Vec<AgentUsage>,
    /// When apps usually sit idle, learned over the whole history (filled in by
    /// the caller: `build` only sees the report's window).
    pub habits: Vec<super::habits::Habit>,
    pub advice: Vec<String>,
}

#[derive(Default)]
struct Acc {
    mb_min: f64,
    cpu_min: f64,
    present: f64,
    idle: f64,
    idle_gbh: f64,
    peak: u64,
}

pub fn build(samples: &[Sample]) -> Report {
    let mut r = Report::default();
    let (Some(first), Some(last)) = (samples.first(), samples.last()) else {
        return r;
    };
    r.from = first.t;
    r.to = last.t;
    r.samples = samples.len();

    let mut apps: HashMap<&str, Acc> = HashMap::new();
    // workspace → (mb·min, minutes, peak mb, peak sessions)
    let mut agents: HashMap<&str, (f64, f64, u64, u32)> = HashMap::new();
    let (mut agents_mb_min, mut agents_min) = (0.0, 0.0);
    let (mut total, mut used, mut comp, mut warn, mut crit) = (0.0, 0.0, 0.0, 0.0, 0.0);
    let mut hour_n = [0f64; 24];
    let mut hour_warn = [0f64; 24];
    let mut prev_t = 0i64;
    for s in samples {
        let mut dt = 1.0;
        if prev_t > 0 {
            dt = (s.t - prev_t) as f64 / 60.0;
            if !(0.0..=5.0).contains(&dt) || dt == 0.0 {
                dt = 1.0;
            }
        }
        prev_t = s.t;
        total += dt;
        used += s.s.used as f64 * dt;
        comp += s.s.comp as f64 * dt;
        r.total_gb = s.s.tot as f64 / 1024.0;
        r.peak_compressed_gb = r.peak_compressed_gb.max(s.s.comp as f64 / 1024.0);
        r.peak_swap_gb = r.peak_swap_gb.max(s.s.swap as f64 / 1024.0);
        let h = local_hour(s.t);
        hour_n[h] += 1.0;
        if s.s.pr >= 4 {
            crit += dt;
            hour_warn[h] += 1.0;
        } else if s.s.pr >= 2 {
            warn += dt;
            hour_warn[h] += 1.0;
        }
        if !s.a.is_empty() {
            let (n, mb) =
                s.a.iter()
                    .fold((0u32, 0u64), |(n, mb), w| (n + w.k as u32, mb + w.m as u64));
            if n > r.peak_agent_sessions
                || (n == r.peak_agent_sessions && mb as f64 / 1024.0 > r.peak_agents_gb)
            {
                r.peak_agent_sessions = n;
                r.peak_agents_gb = mb as f64 / 1024.0;
            }
            agents_mb_min += mb as f64 * dt;
            agents_min += dt;
            for w in &s.a {
                let a = agents.entry(w.n.as_str()).or_default();
                a.0 += w.m as f64 * dt;
                a.1 += dt;
                a.2 = a.2.max(w.m as u64);
                a.3 = a.3.max(w.k as u32);
            }
        }
        for g in &s.g {
            let a = apps.entry(g.n.as_str()).or_default();
            a.present += dt;
            a.mb_min += g.m as f64 * dt;
            a.cpu_min += g.c as f64 / 10.0 * dt;
            a.peak = a.peak.max(g.m as u64);
            if g.c < 5 {
                a.idle += dt;
                a.idle_gbh += g.m as f64 / 1024.0 * dt / 60.0;
            }
        }
    }
    r.covered_hours = total / 60.0;
    r.avg_used_gb = used / total / 1024.0;
    r.avg_compressed_gb = comp / total / 1024.0;
    r.pressure_warning_percent = warn / total * 100.0;
    r.pressure_critical_percent = crit / total * 100.0;
    r.pressure_normal_percent = 100.0 - r.pressure_warning_percent - r.pressure_critical_percent;
    for h in 0..24 {
        if hour_n[h] > 0.0 {
            r.pressure_by_hour_percent[h] = hour_warn[h] / hour_n[h] * 100.0;
        }
    }
    for (name, a) in apps {
        let u = AppUsage {
            name: name.to_string(),
            avg_mb: (a.mb_min / a.present) as u64,
            peak_mb: a.peak,
            present_percent: a.present / total * 100.0,
            avg_cpu_percent: a.cpu_min / a.present,
            idle_percent: a.idle / a.present * 100.0,
            idle_gb_hours: a.idle_gbh,
        };
        if u.avg_mb >= 100 {
            r.apps.push(u);
        }
    }
    r.apps
        .sort_by(|a, b| b.avg_mb.cmp(&a.avg_mb).then(a.name.cmp(&b.name)));
    r.forgotten = r
        .apps
        .iter()
        .filter(|u| u.idle_gb_hours >= 0.5 && u.idle_percent >= 50.0 && u.avg_mb >= 500)
        .cloned()
        .collect();
    r.forgotten
        .sort_by(|a, b| b.idle_gb_hours.total_cmp(&a.idle_gb_hours));
    r.apps.truncate(15);
    if agents_min > 0.0 {
        r.avg_agents_gb = agents_mb_min / agents_min / 1024.0;
    }
    r.agents = agents
        .into_iter()
        .map(|(name, (mb_min, min, peak, n))| AgentUsage {
            workspace: name.to_string(),
            avg_mb: (mb_min / min) as u64,
            peak_mb: peak,
            active_hours: min / 60.0,
            peak_sessions: n,
        })
        .collect();
    r.agents
        .sort_by(|a, b| b.avg_mb.cmp(&a.avg_mb).then(a.workspace.cmp(&b.workspace)));
    r.agents.truncate(10);
    r.advice = advise(&r);
    r
}

fn app_advice(name: &str, avg: &str) -> Option<String> {
    Some(match name {
        "Docker" => format!("Docker averaged {avg}. Turn on Resource Saver and cap its memory (Settings → Resources), or run `docker desktop stop` when you aren't using containers."),
        "Android emulator" => format!("The Android emulator averaged {avg}. Close it when you aren't testing, or use a physical device over USB/Wi-Fi."),
        "Gradle daemons" => format!("Gradle daemons averaged {avg}. Set org.gradle.daemon.idletimeout=1800000 and let `ramster daemon` with auto_free_safe stop idle ones."),
        "Kotlin daemon" => format!("The Kotlin daemon averaged {avg}. It goes away with the Gradle daemons; auto_free_safe handles both."),
        "AI agents" => format!("Agent sessions averaged {avg}. Archive finished sessions, and enable heavy MCP servers only in the projects that use them."),
        "iOS Simulator" => format!("Simulators averaged {avg}. Run `xcrun simctl shutdown all` when you're done."),
        "Google Chrome" => format!("Chrome averaged {avg}. Turn on Memory Saver (chrome://settings/performance)."),
        "Safari" => format!("Safari averaged {avg}. Close tabs you're not using; each tab is its own process."),
        _ => return None,
    })
}

fn advise(r: &Report) -> Vec<String> {
    let mut out = Vec::new();
    let elevated = r.pressure_warning_percent + r.pressure_critical_percent;
    if elevated >= 10.0 {
        out.push(format!(
            "Memory pressure was elevated {elevated:.0}% of the time: macOS was compressing and swapping instead of running your work. That is the slowdown you feel."
        ));
    }
    // Samples without the RAM size (`tot` 0) can't say what share was used.
    let total_gb = r.total_gb;
    if total_gb > 0.0 && r.peak_agents_gb >= total_gb * 0.25 && r.peak_agent_sessions >= 2 {
        out.push(format!(
            "Up to {} AI agent sessions ran at once, holding {:.1} GB ({:.0}% of RAM) with their MCP servers and tools. Archive finished sessions, and let agents call memory_check before heavy builds (`ramster setup`) so they wait for headroom instead of piling up.",
            r.peak_agent_sessions,
            r.peak_agents_gb,
            r.peak_agents_gb / total_gb * 100.0
        ));
    }
    let mut seen: Vec<&str> = Vec::new();
    for u in r.forgotten.iter().take(6) {
        seen.push(&u.name);
        let idle = format!(
            " It sat idle {:.0}% of the time ({:.1} GB·h wasted).",
            u.idle_percent, u.idle_gb_hours
        );
        match app_advice(&u.name, &fmt_mb(u.avg_mb)) {
            Some(a) => out.push(a + &idle),
            None => {
                out.push(format!(
                "{} held {} while idle {:.0}% of the time ({:.1} GB·h). Quit it when you're done.",
                u.name, fmt_mb(u.avg_mb), u.idle_percent, u.idle_gb_hours
            ))
            }
        }
    }
    for u in &r.apps {
        if out.len() >= 8 {
            break;
        }
        if u.avg_mb >= 2048 && !seen.contains(&u.name.as_str()) {
            if let Some(a) = app_advice(&u.name, &fmt_mb(u.avg_mb)) {
                out.push(a);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::{Group, Sys};

    fn ws(n: &str, m: u32, k: u16) -> Group {
        Group {
            n: n.into(),
            m,
            c: 0,
            k,
            q: 0,
        }
    }

    #[test]
    fn agent_sessions_per_workspace() {
        let t0 = 1_800_000_000;
        let samples: Vec<Sample> = (0..120)
            .map(|i| Sample {
                t: t0 + i * 60,
                s: Sys {
                    tot: 16 * 1024,
                    ..Default::default()
                },
                a: match i {
                    // First hour: two workspaces, three sessions; then one.
                    0..60 => vec![ws("shop/lisbon", 3000, 2), ws("api/oslo", 1200, 1)],
                    _ => vec![ws("shop/lisbon", 1000, 1)],
                },
                ..Default::default()
            })
            .collect();
        let r = build(&samples);
        assert_eq!(r.peak_agent_sessions, 3);
        assert!((r.peak_agents_gb - 4200.0 / 1024.0).abs() < 1e-9);
        let got: Vec<(&str, u64, u64, u32)> = r
            .agents
            .iter()
            .map(|a| (a.workspace.as_str(), a.avg_mb, a.peak_mb, a.peak_sessions))
            .collect();
        assert_eq!(
            got,
            [("shop/lisbon", 2000, 3000, 2), ("api/oslo", 1200, 1200, 1)]
        );
        assert!((r.agents[1].active_hours - 1.0).abs() < 0.02);
        // 4.1 GB of 16 GB at the peak: worth a word.
        assert!(
            r.advice.iter().any(|a| a.contains("3 AI agent sessions")),
            "{:?}",
            r.advice
        );
    }

    #[test]
    fn no_share_of_unknown_ram() {
        let samples: Vec<Sample> = (0..10)
            .map(|i| Sample {
                t: 1_800_000_000 + i * 60,
                a: vec![ws("shop/lisbon", 3000, 2)],
                ..Default::default()
            })
            .collect();
        let r = build(&samples);
        assert_eq!(r.peak_agent_sessions, 2);
        assert!(
            r.advice.iter().all(|a| !a.contains("of RAM")),
            "{:?}",
            r.advice
        );
    }
}
