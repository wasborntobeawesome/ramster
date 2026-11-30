//! Habits learned from the sampler's history: the hours of the day when an app
//! you keep open usually sits idle ("the emulator is usually idle after 19:00").
//! The daemon recomputes them a few times a day, caches them in
//! `~/.ramster/habits.json`, and uses them to suggest freeing at the right time;
//! `suggest` mentions them next to matching findings, and `report` lists them.

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use super::rules::Finding;
use super::Snapshot;
use crate::config::Config;
use crate::history::{self, Sample, KIND_APP};
use crate::util::{fmt_mb, local, now_unix};

/// Idle below this CPU (permille of one core), as in the report.
const IDLE_PERMILLE: u32 = 5;
/// An hour counts when the app ran in it on this many different days...
const MIN_DAYS: usize = 3;
/// ...for an hour in total, and sat idle this share of that time.
const MIN_MINUTES: f64 = 60.0;
const IDLE_SHARE: f64 = 0.85;
/// A habit spans at least this many consecutive hours...
const MIN_HOURS: usize = 2;
/// ...of an app holding at least this much on average.
const MIN_MB: u64 = 500;
/// Apps below this in a sample aren't tracked (keeps the learner small).
const TRACK_MB: u32 = 200;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Habit {
    pub app: String,
    /// Local hours [from, to). `to` may be smaller than `from` (past midnight);
    /// 0..24 means at any hour.
    pub from_hour: u8,
    pub to_hour: u8,
    /// Share of its running time in those hours spent idle.
    pub idle_percent: f64,
    /// Days it ran in those hours.
    pub days: u32,
    /// Average memory then.
    pub avg_mb: u64,
    /// `history::KIND_APP` or `KIND_DEV`.
    #[serde(default)]
    pub kind: u8,
    /// The habit in a sentence.
    #[serde(default)]
    pub text: String,
}

impl Habit {
    pub fn all_day(&self) -> bool {
        self.from_hour == 0 && self.to_hour == 24
    }

    /// Does the habit cover this local hour?
    pub fn applies(&self, hour: u32) -> bool {
        let (f, t, h) = (self.from_hour as u32, self.to_hour as u32, hour);
        if f < t {
            (f..t).contains(&h)
        } else {
            h >= f || h < t
        }
    }

    /// "after 19:00", "before 10:00", "between 13:00 and 15:00", "at any hour".
    pub fn when(&self) -> String {
        match (self.from_hour, self.to_hour) {
            (0, 24) => "at any hour".into(),
            (f, 24) => format!("after {f:02}:00"),
            (0, t) => format!("before {t:02}:00"),
            (f, t) => format!("between {f:02}:00 and {t:02}:00"),
        }
    }

    pub fn text(&self) -> String {
        if self.all_day() {
            return format!(
                "{} sits idle almost whenever it runs: idle {:.0}% of the time on {} days, holding {} on average.",
                self.app,
                self.idle_percent,
                self.days,
                fmt_mb(self.avg_mb)
            );
        }
        format!(
            "{} is usually idle {}: idle {:.0}% of the time it runs then, on {} days, holding {} on average.",
            self.app,
            self.when(),
            self.idle_percent,
            self.days,
            fmt_mb(self.avg_mb)
        )
    }
}

#[derive(Clone, Default)]
struct Hour {
    present: f64,
    idle: f64,
    mb_min: f64,
    days: HashSet<u32>,
}

/// Accumulates samples one at a time (the daemon streams days of history
/// through it without holding them).
#[derive(Default)]
pub struct Learner {
    /// app → (kind, per-hour stats)
    apps: HashMap<String, (u8, Vec<Hour>)>,
    prev_t: i64,
}

impl Learner {
    pub fn add(&mut self, s: &Sample) {
        if s.t <= self.prev_t {
            return; // repeated or out of order (a day stored in two files)
        }
        let mut dt = 1.0;
        if self.prev_t > 0 {
            dt = (s.t - self.prev_t) as f64 / 60.0;
            if dt > 5.0 {
                dt = 1.0; // the sampler wasn't running; don't credit the gap
            }
        }
        self.prev_t = s.t;
        let (y, m, d, h, _) = local(s.t);
        let day = y as u32 * 10_000 + m * 100 + d;
        // Only what you could stop or quit: no habits about system processes,
        // agent sessions or unnamed processes (history from before kinds were
        // recorded has none, so it teaches nothing).
        for g in s.g.iter().filter(|g| g.m >= TRACK_MB && g.q != 0) {
            let (kind, hours) = self
                .apps
                .entry(g.n.clone())
                .or_insert_with(|| (g.q, vec![Hour::default(); 24]));
            *kind = g.q;
            let x = &mut hours[h as usize];
            x.present += dt;
            x.mb_min += g.m as f64 * dt;
            if g.c < IDLE_PERMILLE {
                x.idle += dt;
            }
            x.days.insert(day);
        }
    }

    /// The longest run of idle hours per app, heaviest first.
    pub fn finish(self) -> Vec<Habit> {
        let mut out: Vec<Habit> = self
            .apps
            .into_iter()
            .filter_map(|(app, (kind, hours))| habit_of(app, kind, &hours))
            .collect();
        out.sort_by(|a, b| b.avg_mb.cmp(&a.avg_mb).then(a.app.cmp(&b.app)));
        out
    }
}

fn idle_hour(h: &Hour) -> bool {
    h.days.len() >= MIN_DAYS && h.present >= MIN_MINUTES && h.idle / h.present >= IDLE_SHARE
}

fn habit_of(app: String, kind: u8, hours: &[Hour]) -> Option<Habit> {
    let ok: Vec<bool> = hours.iter().map(idle_hour).collect();
    // Hours with enough data to judge; when every one of them is idle, the app
    // is idle whenever it runs, which is not about the time of day.
    let judged = |h: &Hour| h.days.len() >= MIN_DAYS && h.present >= MIN_MINUTES;
    let all_day =
        ok.iter().any(|&b| b) && hours.iter().zip(&ok).all(|(h, &idle)| idle || !judged(h));
    let (from, len) = if all_day {
        (0, 24)
    } else {
        // Longest run, wrapping past midnight: start right after a gap.
        let mut best = (0, 0);
        for start in (0..24).filter(|&i| ok[i] && !ok[(i + 23) % 24]) {
            let len = (0..24).take_while(|k| ok[(start + k) % 24]).count();
            if len > best.1 {
                best = (start, len);
            }
        }
        best
    };
    if len < MIN_HOURS {
        return None;
    }
    let run: Vec<&Hour> = (0..len)
        .map(|k| &hours[(from + k) % 24])
        .filter(|h| h.present > 0.0)
        .collect();
    let present: f64 = run.iter().map(|h| h.present).sum();
    let avg_mb = (run.iter().map(|h| h.mb_min).sum::<f64>() / present) as u64;
    if avg_mb < MIN_MB {
        return None;
    }
    let days: HashSet<u32> = run.iter().flat_map(|h| h.days.iter().copied()).collect();
    // A run that ends at midnight ends at 24, so it reads "after 18:00".
    let to = from + len;
    let mut h = Habit {
        app,
        from_hour: from as u8,
        to_hour: if to == 24 { 24 } else { (to % 24) as u8 },
        idle_percent: (run.iter().map(|h| h.idle).sum::<f64>() / present * 1000.0).round() / 10.0,
        days: days.len() as u32,
        avg_mb,
        kind,
        text: String::new(),
    };
    h.text = h.text();
    Some(h)
}

/// Habits in a set of samples.
pub fn learn(samples: &[Sample]) -> Vec<Habit> {
    let mut l = Learner::default();
    for s in samples {
        l.add(s);
    }
    l.finish()
}

/// Habits over the last `days` of history, streamed from disk.
pub fn learn_from_history(days: u32) -> Vec<Habit> {
    let mut l = Learner::default();
    history::for_each(now_unix() - days as i64 * 86_400, |s| l.add(&s));
    l.finish()
}

pub fn cache_path() -> PathBuf {
    crate::config::home().join("habits.json")
}

/// What the daemon learned last (empty without the daemon).
pub fn load_cached() -> Vec<Habit> {
    std::fs::read(cache_path())
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

pub fn save_cached(habits: &[Habit]) -> std::io::Result<()> {
    std::fs::create_dir_all(crate::config::home())?;
    let tmp = cache_path().with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(habits)?)?;
    std::fs::rename(tmp, cache_path())
}

/// May ramster bring this habit up? Never for anything `never_touch` matches
/// (the app's name, or `names`: its processes' names and command lines), and
/// for apps only those in `quit_candidates` when that list is set.
pub fn allowed(h: &Habit, cfg: &Config, names: &[&str]) -> bool {
    let mut fields = vec![h.app.as_str()];
    fields.extend_from_slice(names);
    !cfg.protected(&fields)
        && (h.kind != KIND_APP
            || cfg.quit_candidates.is_empty()
            || cfg.quit_candidates.contains(&h.app))
}

/// Habits that cover this hour, by app (all-day ones excluded: there is no
/// "right time" for those, and the report already calls them forgotten).
pub fn due(habits: &[Habit], hour: u32) -> impl Iterator<Item = &Habit> {
    habits
        .iter()
        .filter(move |h| !h.all_day() && h.applies(hour))
}

/// Mention a habit that covers the current hour next to the findings about
/// that app: "usually idle after 19:00".
pub fn annotate(fs: &mut [Finding], s: &Snapshot, habits: &[Habit], hour: u32) {
    for f in fs.iter_mut() {
        let Some(group) = f.pids.first().and_then(|p| s.group_of.get(p)) else {
            continue;
        };
        if let Some(h) = due(habits, hour).find(|h| &h.app == group) {
            let note = format!("usually idle {} on your days", h.when());
            if f.detail.is_empty() {
                f.detail = note;
            } else {
                f.detail = format!("{}, {note}", f.detail);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::{Group, Sys, KIND_APP, KIND_DEV};

    /// Local unix time for `day` days after a fixed date at `hour:min`.
    fn at(day: i64, hour: u32, min: u32) -> i64 {
        // Find local midnight of a reference date by stepping from a UTC guess.
        let base = 1_800_000_000 - 1_800_000_000 % 86_400 + day * 86_400;
        let (_, _, _, h, m) = local(base);
        base - (h as i64 * 3600 + m as i64 * 60) + (hour as i64 * 3600 + min as i64 * 60)
    }

    fn sample(t: i64, apps: &[(&str, u32, u32)]) -> Sample {
        Sample {
            t,
            s: Sys::default(),
            g: apps
                .iter()
                .map(|&(n, m, c)| Group {
                    n: n.into(),
                    m,
                    c,
                    k: 1,
                    // "kernel_task" stands for what isn't an app or dev tool.
                    q: if n == "kernel_task" { 0 } else { KIND_APP },
                })
                .collect(),
            ..Default::default()
        }
    }

    /// Five days, sampled every 5 minutes 09:00–23:00. The emulator is busy
    /// until 19:00, then idle; Slack is idle all the time; the dev tool
    /// is idle in the evening on only two days.
    fn week() -> Vec<Sample> {
        let mut out = Vec::new();
        for day in 0..5 {
            for k in 0..(14 * 12) {
                let (h, m) = (9 + k / 12, (k % 12) * 5);
                let emu = if h >= 19 { 1 } else { 150 };
                let tool = if day < 2 && h >= 20 { 0 } else { 80 };
                out.push(sample(
                    at(day, h, m),
                    &[
                        ("Android emulator", 3000, emu),
                        ("Slack", 600, 2),
                        ("Tool", 900, tool),
                        ("Tiny", 100, 0),
                        ("kernel_task", 2000, 0),
                    ],
                ));
            }
        }
        out
    }

    #[test]
    fn learns_the_idle_evening() {
        let hs = learn(&week());
        let emu = hs
            .iter()
            .find(|h| h.app == "Android emulator")
            .expect("emulator habit");
        assert_eq!((emu.from_hour, emu.to_hour, emu.days), (19, 23, 5));
        assert_eq!(emu.when(), "between 19:00 and 23:00");
        assert!(emu.idle_percent >= 99.0 && emu.avg_mb == 3000, "{emu:?}");
        assert!(emu.applies(20) && !emu.applies(18) && !emu.applies(23));
        // Idle in every hour it ran: whenever it runs, not a time of day.
        let slack = hs.iter().find(|h| h.app == "Slack").expect("slack habit");
        assert!(slack.all_day(), "{slack:?}");
        assert!(
            slack.text.contains("almost whenever it runs"),
            "{}",
            slack.text
        );
        // Two days are not a habit; small apps aren't tracked.
        assert!(
            hs.iter().all(|h| h.app != "Tool" && h.app != "Tiny"),
            "{hs:?}"
        );
    }

    #[test]
    fn runs_wrap_past_midnight_and_cover_the_day() {
        let mk = |idle: &dyn Fn(u32) -> bool| {
            let mut out = Vec::new();
            for day in 0..4 {
                for h in 0..24 {
                    for m in (0..60).step_by(5) {
                        let c = if idle(h) { 0 } else { 100 };
                        out.push(sample(at(day, h, m), &[("Docker", 4000, c)]));
                    }
                }
            }
            learn(&out)
        };
        let night = mk(&|h| !(8..20).contains(&h));
        let d = &night[0];
        assert_eq!((d.from_hour, d.to_hour), (20, 8));
        assert_eq!(d.when(), "between 20:00 and 08:00");
        assert!(d.applies(23) && d.applies(3) && !d.applies(12));
        let always = mk(&|_| true);
        assert!(always[0].all_day() && always[0].applies(13));
        assert_eq!(always[0].when(), "at any hour");
        assert_eq!(
            due(&always, 13).count(),
            0,
            "no right time for all-day habits"
        );
        let late = mk(&|h| h >= 18);
        assert_eq!((late[0].from_hour, late[0].to_hour), (18, 24));
        assert_eq!(late[0].when(), "after 18:00");
    }

    #[test]
    fn repeated_samples_are_ignored() {
        let mut s = week();
        let again = s.clone();
        s.extend(again); // the same days read twice
        assert_eq!(learn(&s), learn(&week()));
    }

    #[test]
    fn findings_mention_the_habit_now() {
        use crate::analyze::rules::Finding;
        use crate::analyze::tests::{p, snap};
        let s = snap(
            vec![p(
                5,
                1,
                "qemu-system-aarch64",
                "qemu-system-aarch64 -avd Pixel",
                3000,
            )],
            &[],
        );
        let h = Habit {
            app: "Android emulator".into(),
            from_hour: 19,
            to_hour: 24,
            idle_percent: 95.0,
            days: 4,
            avg_mb: 3000,
            kind: KIND_DEV,
            text: String::new(),
        };
        let mk = || {
            vec![Finding {
                detail: "up 2d".into(),
                pids: vec![5],
                ..Default::default()
            }]
        };
        let mut evening = mk();
        annotate(&mut evening, &s, std::slice::from_ref(&h), 21);
        assert_eq!(
            evening[0].detail,
            "up 2d, usually idle after 19:00 on your days"
        );
        let mut noon = mk();
        annotate(&mut noon, &s, &[h], 12);
        assert_eq!(noon[0].detail, "up 2d");
    }

    #[test]
    fn never_touch_and_quit_candidates_are_respected() {
        let h = |app: &str, kind| Habit {
            app: app.into(),
            from_hour: 19,
            to_hour: 24,
            idle_percent: 95.0,
            days: 4,
            avg_mb: 3000,
            kind,
            text: String::new(),
        };
        let mut cfg = Config::default();
        assert!(allowed(&h("Docker", KIND_DEV), &cfg, &[]));
        cfg.never_touch = vec!["docker".into()];
        assert!(!allowed(&h("Docker", KIND_DEV), &cfg, &[]));
        // Matched through a process command line too.
        cfg.never_touch = vec!["pixel_7".into()];
        let emu = h("Android emulator", KIND_DEV);
        assert!(!allowed(&emu, &cfg, &["qemu-system-aarch64 -avd Pixel_7"]));
        assert!(allowed(&emu, &cfg, &["qemu-system-aarch64 -avd Pixel_9"]));
        // quit_candidates limits apps, not dev tools.
        cfg.never_touch.clear();
        cfg.quit_candidates = vec!["Slack".into()];
        assert!(allowed(&h("Slack", KIND_APP), &cfg, &[]));
        assert!(!allowed(&h("Figma", KIND_APP), &cfg, &[]));
        assert!(allowed(&emu, &cfg, &[]));
    }
}
