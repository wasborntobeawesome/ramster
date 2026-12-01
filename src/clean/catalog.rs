//! What `ramster clean` knows about: where developer tools keep caches and
//! build data, and when each is safe to delete.

use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::{
    days, du, du_older, last_activity, par_map, plural, projects, size, subdirs, Env, Item, Mode,
    Recheck, Target, CONFIRM, DAY, INFO, SAFE,
};
use crate::util::{run, tildify};

pub struct Scanner {
    /// Rule names it can produce (used to skip scanners when cleaning by id).
    pub rules: fn() -> Vec<&'static str>,
    pub run: fn(&Env) -> Vec<Item>,
}

pub static SCANNERS: &[Scanner] = &[
    Scanner {
        rules: || CACHES.iter().map(|c| c.rule).collect(),
        run: caches,
    },
    Scanner {
        rules: || vec!["xcode-derived-data"],
        run: derived_data,
    },
    Scanner {
        rules: || vec!["xcode-device-support"],
        run: device_support,
    },
    Scanner {
        rules: || {
            vec![
                "simulator-unavailable",
                "simulator-devices",
                "simulator-runtimes",
            ]
        },
        run: simulators,
    },
    Scanner {
        rules: || {
            vec![
                "android-avd-snapshots",
                "android-avd",
                "android-system-images",
            ]
        },
        run: android,
    },
    Scanner {
        rules: || vec!["gradle-old-versions", "gradle-other-versions"],
        run: gradle,
    },
    Scanner {
        rules: || vec!["ide-old-caches"],
        run: ide_caches,
    },
    Scanner {
        rules: || vec!["user-logs", "trash"],
        run: logs_and_trash,
    },
    Scanner {
        rules: || {
            vec![
                "docker-build-cache",
                "docker-images",
                "docker-containers",
                "docker-volumes",
            ]
        },
        run: docker,
    },
    Scanner {
        rules: || vec!["stale-builds"],
        run: projects::scan,
    },
];

/// Rule names `ramster clean` can produce (for docs and validation).
pub fn all_rules() -> Vec<&'static str> {
    SCANNERS.iter().flat_map(|s| (s.rules)()).collect()
}

const MAC: bool = cfg!(target_os = "macos");

// ---- plain cache folders -------------------------------------------------------

/// A folder a tool fills and refills by itself.
struct Cache {
    rule: &'static str,
    title: &'static str,
    /// Relative to home.
    mac: &'static [&'static str],
    linux: &'static [&'static str],
    tier: &'static str,
    /// Processes that may be writing to it right now (see `Env::running`);
    /// while one runs, a safe cache becomes "confirm".
    busy: &'static [&'static str],
    /// Advice-only entries are shown from this size.
    min_mb: u64,
    tip: &'static str,
}

const CACHES: &[Cache] = &[
    Cache {
        rule: "npm-cache",
        title: "npm download cache",
        mac: &[".npm/_cacache"],
        linux: &[".npm/_cacache"],
        tier: SAFE,
        busy: &["npm install", "npm ci", "npm i ", "npm update", "npm-cli.js install"],
        min_mb: 0,
        tip: "npm downloads packages again when it needs them.",
    },
    Cache {
        rule: "yarn-cache",
        title: "Yarn cache",
        mac: &["Library/Caches/Yarn", ".yarn/berry/cache"],
        linux: &[".cache/yarn", ".yarn/berry/cache"],
        tier: SAFE,
        busy: &["yarn install", "yarn add", "yarn.js install", "/yarn.js", "/yarn.cjs"],
        min_mb: 0,
        tip: "Yarn downloads packages again when it needs them.",
    },
    Cache {
        rule: "pnpm-cache",
        title: "pnpm metadata cache",
        mac: &["Library/Caches/pnpm"],
        linux: &[".cache/pnpm"],
        tier: SAFE,
        busy: &["pnpm install", "pnpm i ", "pnpm add", "pnpm.cjs install"],
        min_mb: 0,
        tip: "",
    },
    Cache {
        rule: "bun-cache",
        title: "Bun install cache",
        mac: &[".bun/install/cache"],
        linux: &[".bun/install/cache"],
        tier: SAFE,
        busy: &["bun install", "bun add", "bun i "],
        min_mb: 0,
        tip: "",
    },
    Cache {
        rule: "homebrew-cache",
        title: "Homebrew downloads",
        mac: &["Library/Caches/Homebrew"],
        linux: &[".cache/Homebrew"],
        tier: SAFE,
        busy: &["homebrew/library/homebrew"],
        min_mb: 0,
        tip: "Old formula versions take space too: brew cleanup --prune=all",
    },
    Cache {
        rule: "pip-cache",
        title: "pip cache",
        mac: &["Library/Caches/pip"],
        linux: &[".cache/pip"],
        tier: SAFE,
        busy: &["pip install", "pip3 install", "-m pip"],
        min_mb: 0,
        tip: "",
    },
    Cache {
        rule: "uv-cache",
        title: "uv cache",
        mac: &[".cache/uv"],
        linux: &[".cache/uv"],
        tier: SAFE,
        busy: &["=uv"],
        min_mb: 0,
        tip: "Rebuilt on demand. uv clones or links files into virtualenvs, so less may come back than shown.",
    },
    Cache {
        rule: "cargo-cache",
        title: "Cargo registry and git cache",
        mac: &[
            ".cargo/registry/cache",
            ".cargo/registry/src",
            ".cargo/git/checkouts",
        ],
        linux: &[
            ".cargo/registry/cache",
            ".cargo/registry/src",
            ".cargo/git/checkouts",
        ],
        tier: SAFE,
        busy: &["=cargo"],
        min_mb: 0,
        tip: "Cargo downloads crates again on the next build.",
    },
    Cache {
        rule: "go-build-cache",
        title: "Go build cache",
        mac: &["Library/Caches/go-build"],
        linux: &[".cache/go-build"],
        tier: SAFE,
        busy: &["=go"],
        min_mb: 0,
        tip: "",
    },
    Cache {
        rule: "cocoapods-cache",
        title: "CocoaPods cache",
        mac: &["Library/Caches/CocoaPods"],
        linux: &[],
        tier: SAFE,
        busy: &["bin/pod "],
        min_mb: 0,
        tip: "",
    },
    Cache {
        rule: "swiftpm-cache",
        title: "Swift Package Manager cache",
        mac: &["Library/Caches/org.swift.swiftpm"],
        linux: &[".cache/org.swift.swiftpm"],
        tier: SAFE,
        busy: &["=swift-build", "=swift-package", "=xcodebuild"],
        min_mb: 0,
        tip: "",
    },
    Cache {
        rule: "xcode-cache",
        title: "Xcode caches",
        mac: &["Library/Caches/com.apple.dt.Xcode"],
        linux: &[],
        tier: SAFE,
        busy: &["=xcode"],
        min_mb: 0,
        tip: "",
    },
    Cache {
        rule: "xcode-previews",
        title: "SwiftUI preview data",
        mac: &["Library/Developer/Xcode/UserData/Previews"],
        linux: &[],
        tier: SAFE,
        busy: &["=xcode", "=xcpreviewagent"],
        min_mb: 0,
        tip: "",
    },
    Cache {
        rule: "simulator-caches",
        title: "Simulator caches",
        mac: &["Library/Developer/CoreSimulator/Caches"],
        linux: &[],
        tier: SAFE,
        busy: &["=simulator"],
        min_mb: 0,
        tip: "",
    },
    Cache {
        rule: "node-gyp-cache",
        title: "node-gyp headers",
        mac: &["Library/Caches/node-gyp"],
        linux: &[".cache/node-gyp"],
        tier: SAFE,
        busy: &["node-gyp"],
        min_mb: 0,
        tip: "",
    },
    Cache {
        rule: "typescript-cache",
        title: "TypeScript type acquisition cache",
        mac: &["Library/Caches/typescript"],
        linux: &[".cache/typescript"],
        tier: SAFE,
        busy: &[],
        min_mb: 0,
        tip: "",
    },
    Cache {
        rule: "deno-cache",
        title: "Deno cache",
        mac: &["Library/Caches/deno"],
        linux: &[".cache/deno"],
        tier: SAFE,
        busy: &["=deno"],
        min_mb: 0,
        tip: "",
    },
    Cache {
        rule: "electron-cache",
        title: "Electron downloads",
        mac: &["Library/Caches/electron", "Library/Caches/electron-builder"],
        linux: &[".cache/electron", ".cache/electron-builder"],
        tier: SAFE,
        busy: &["electron-builder"],
        min_mb: 0,
        tip: "",
    },
    Cache {
        rule: "playwright-browsers",
        title: "Playwright browsers",
        mac: &["Library/Caches/ms-playwright"],
        linux: &[".cache/ms-playwright"],
        tier: CONFIRM,
        busy: &["playwright"],
        min_mb: 0,
        tip: "Tests need them again: npx playwright install",
    },
    Cache {
        rule: "puppeteer-browsers",
        title: "Puppeteer browsers",
        mac: &[".cache/puppeteer"],
        linux: &[".cache/puppeteer"],
        tier: CONFIRM,
        busy: &["puppeteer"],
        min_mb: 0,
        tip: "Installing puppeteer downloads Chrome again: npx puppeteer browsers install chrome",
    },
    Cache {
        rule: "cypress-cache",
        title: "Cypress binaries",
        mac: &["Library/Caches/Cypress"],
        linux: &[".cache/Cypress"],
        tier: CONFIRM,
        busy: &["cypress"],
        min_mb: 0,
        tip: "Tests need it again: npx cypress install",
    },
    // Advice only: deleting these loses something ramster can't judge.
    Cache {
        rule: "pnpm-store",
        title: "pnpm store",
        mac: &["Library/pnpm/store"],
        linux: &[".local/share/pnpm/store"],
        tier: INFO,
        busy: &[],
        min_mb: 1024,
        tip: "pnpm store prune removes packages no project uses (projects link into the store, so it is never deleted wholesale).",
    },
    Cache {
        rule: "go-mod-cache",
        title: "Go module cache",
        mac: &["go/pkg/mod"],
        linux: &["go/pkg/mod"],
        tier: INFO,
        busy: &[],
        min_mb: 1024,
        tip: "go clean -modcache empties it; modules download again on the next build.",
    },
    Cache {
        rule: "maven-repo",
        title: "Maven local repository",
        mac: &[".m2/repository"],
        linux: &[".m2/repository"],
        tier: INFO,
        busy: &[],
        min_mb: 1024,
        tip: "It also holds what you `mvn install`ed yourself; delete folders of versions you no longer build.",
    },
    Cache {
        rule: "huggingface-cache",
        title: "Hugging Face models and datasets",
        mac: &[".cache/huggingface"],
        linux: &[".cache/huggingface"],
        tier: INFO,
        busy: &[],
        min_mb: 1024,
        tip: "hf cache scan lists them; hf cache delete removes the ones you don't use.",
    },
    Cache {
        rule: "ollama-models",
        title: "Ollama models",
        mac: &[".ollama/models"],
        linux: &[".ollama/models"],
        tier: INFO,
        busy: &[],
        min_mb: 2048,
        tip: "ollama list shows them; ollama rm <model> deletes one.",
    },
    Cache {
        rule: "rustup-toolchains",
        title: "Rust toolchains",
        mac: &[".rustup/toolchains"],
        linux: &[".rustup/toolchains"],
        tier: INFO,
        busy: &[],
        min_mb: 3072,
        tip: "rustup toolchain list; rustup toolchain uninstall <name> for old nightlies.",
    },
    Cache {
        rule: "xcode-archives",
        title: "Xcode archives",
        mac: &["Library/Developer/Xcode/Archives"],
        linux: &[],
        tier: INFO,
        busy: &[],
        min_mb: 1024,
        tip: "Keep archives of builds you shipped: their dSYMs symbolicate crash reports. Delete old ones in Xcode › Window › Organizer.",
    },
];

fn caches(env: &Env) -> Vec<Item> {
    let found: Vec<(&Cache, Vec<PathBuf>)> = CACHES
        .iter()
        .map(|c| {
            let rels = if MAC { c.mac } else { c.linux };
            let dirs = rels
                .iter()
                .map(|r| env.path(r))
                .filter(|p| p.is_dir())
                .collect();
            (c, dirs)
        })
        .filter(|(_, d): &(&Cache, Vec<PathBuf>)| !d.is_empty())
        .collect();
    par_map(&found, 6, |(c, dirs)| {
        let bytes: u64 = dirs.iter().map(|d| du(d)).sum();
        if bytes >> 20 < c.min_mb {
            return None;
        }
        let mut tier = c.tier;
        let mut detail = String::new();
        if let Some(what) = (tier == SAFE).then(|| env.running(c.busy)).flatten() {
            tier = CONFIRM;
            detail = format!("in use right now ({what} is running)");
        }
        let targets = dirs
            .iter()
            .map(|d| Target::new(d.clone(), Mode::Contents))
            .collect();
        let mut it = Item::new(c.rule, tier, c.title)
            .mb(bytes)
            .detail(detail)
            .tip(c.tip);
        if tier == INFO {
            it.paths = dirs.iter().map(|d| tildify(&d.to_string_lossy())).collect();
            return Some(it);
        }
        it = it.delete(targets);
        if c.tier == SAFE && it.tip.is_empty() {
            it.tip = "Rebuilt on demand.".into();
        }
        Some(it)
    })
    .into_iter()
    .flatten()
    .collect()
}

// ---- Xcode ------------------------------------------------------------------------

/// Value of `<key>name</key><string|date>value</...>` in an XML plist.
pub fn plist_value(xml: &str, key: &str) -> Option<String> {
    let at = xml.find(&format!("<key>{key}</key>"))?;
    let rest = &xml[at..];
    let open = rest.find("<string>").map(|i| (i, "<string>", "</string>"));
    let date = rest.find("<date>").map(|i| (i, "<date>", "</date>"));
    let (i, o, c) = match (open, date) {
        (Some(a), Some(b)) => {
            if a.0 < b.0 {
                a
            } else {
                b
            }
        }
        (a, b) => a.or(b)?,
    };
    let body = &rest[i + o.len()..];
    let end = body.find(c)?;
    Some(
        body[..end]
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            .replace("&amp;", "&"),
    )
}

/// "2026-08-24T15:30:57Z" (or with fractional seconds / offset) → unix seconds.
pub fn parse_iso8601(s: &str) -> Option<i64> {
    let s = s.trim();
    if s.len() < 19 {
        return None;
    }
    let num = |a: usize, b: usize| s.get(a..b)?.parse::<i64>().ok();
    let (y, mo, d) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
    let (h, mi, sec) = (num(11, 13)?, num(14, 16)?, num(17, 19)?);
    // Days from civil (Howard Hinnant).
    let y2 = if mo <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let mp = (mo + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let mut t = days * DAY + h * 3600 + mi * 60 + sec;
    // Offset like +05:00 at the end.
    let tail = &s[19..];
    if let Some(pos) = tail.rfind(['+', '-']) {
        let off = &tail[pos..];
        if off.len() >= 6 && off.as_bytes()[3] == b':' {
            let sign = if off.starts_with('-') { -1 } else { 1 };
            let oh: i64 = off[1..3].parse().ok()?;
            let om: i64 = off[4..6].parse().ok()?;
            t -= sign * (oh * 3600 + om * 60);
        }
    }
    Some(t)
}

/// Per-project folders in DerivedData whose project is gone or untouched.
fn derived_data(env: &Env) -> Vec<Item> {
    if !MAC {
        return Vec::new();
    }
    let root = env.path("Library/Developer/Xcode/DerivedData");
    let cutoff = env.cutoff();
    struct Cand {
        dir: PathBuf,
        gone: Option<PathBuf>,
        last: i64,
    }
    let cands: Vec<Cand> = subdirs(&root)
        .into_iter()
        .filter(|d| !d.to_string_lossy().ends_with(".noindex"))
        .filter_map(|dir| {
            let plist = std::fs::read_to_string(dir.join("info.plist")).unwrap_or_default();
            let ws = plist_value(&plist, "WorkspacePath").map(PathBuf::from);
            let accessed = plist_value(&plist, "LastAccessedDate")
                .and_then(|d| parse_iso8601(&d))
                .unwrap_or(0);
            let last = last_activity(&dir).max(accessed);
            let gone = ws.filter(|w| !w.exists());
            (gone.is_some() || last < cutoff).then_some(Cand { dir, gone, last })
        })
        .collect();
    if cands.is_empty() {
        return Vec::new();
    }
    let sizes = par_map(&cands, 4, |c| du(&c.dir));
    let gone = cands.iter().filter(|c| c.gone.is_some()).count();
    let stale = cands.len() - gone;
    let total: u64 = sizes.iter().sum();
    let targets = cands
        .iter()
        .map(|c| {
            let t = Target::new(c.dir.clone(), Mode::Whole);
            match &c.gone {
                Some(ws) => t.check(Recheck::Gone(ws.clone())),
                None => t.check(Recheck::Stale(c.dir.clone(), cutoff)),
            }
        })
        .collect();
    let mut parts = Vec::new();
    if gone > 0 {
        let conductor = cands
            .iter()
            .filter(|c| {
                c.gone
                    .as_ref()
                    .is_some_and(|w| w.to_string_lossy().contains("/conductor/workspaces/"))
            })
            .count();
        parts.push(if conductor > 0 {
            format!("{gone} for projects that no longer exist ({conductor} archived Conductor workspaces)")
        } else {
            format!("{gone} for projects that no longer exist")
        });
    }
    if stale > 0 {
        let oldest = cands.iter().map(|c| c.last).filter(|&t| t > 0).min();
        let mut s = format!("{stale} untouched for {}+ days", env.stale_days);
        if let Some(o) = oldest {
            s += &format!(" (oldest {})", days(env.now - o));
        }
        parts.push(s);
    }
    vec![Item::new(
        "xcode-derived-data",
        SAFE,
        format!("Xcode build data of {}", plural(cands.len(), "old project")),
    )
    .mb(total)
    .detail(parts.join(", "))
    .tip("Xcode builds them again if you reopen one. Projects you used recently are left alone.")
    .delete(targets)]
}

/// "iPhone15,2 27.2 (24B119)" → ("iPhone15,2", "27.2 (24B119)"); old Xcode names have no model.
fn device_support_key(name: &str) -> String {
    match name.split_once(' ') {
        Some((model, _)) if model.contains(',') => model.to_string(),
        _ => String::new(),
    }
}

/// Symbols Xcode copied from your devices: one folder per device and OS version.
/// Keeps the newest per device model.
fn device_support(env: &Env) -> Vec<Item> {
    if !MAC {
        return Vec::new();
    }
    let long_ago = env.now - 3 * env.stale_days as i64 * DAY;
    let mut old: Vec<PathBuf> = Vec::new();
    for platform in ["iOS", "watchOS", "tvOS", "visionOS"] {
        let root = env.path(&format!("Library/Developer/Xcode/{platform} DeviceSupport"));
        let mut by_model: BTreeMap<String, Vec<(i64, PathBuf)>> = BTreeMap::new();
        for d in subdirs(&root) {
            let name = d
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            by_model
                .entry(device_support_key(&name))
                .or_default()
                .push((last_activity(&d), d));
        }
        for (_, mut v) in by_model {
            v.sort_by_key(|(t, _)| std::cmp::Reverse(*t));
            for (i, (t, d)) in v.into_iter().enumerate() {
                if i > 0 || t < long_ago {
                    old.push(d);
                }
            }
        }
    }
    if old.is_empty() {
        return Vec::new();
    }
    let total: u64 = par_map(&old, 4, |d| du(d)).iter().sum();
    let names: Vec<String> = old
        .iter()
        .take(4)
        .map(|d| {
            d.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    vec![Item::new(
        "xcode-device-support",
        SAFE,
        format!("Debug symbols for {}", plural(old.len(), "old device OS version")),
    )
    .mb(total)
    .detail(names.join(", "))
    .tip("Xcode copies them again when you connect a device running that version (takes a few minutes).")
    .delete(old.into_iter().map(|d| Target::new(d, Mode::Whole)).collect())]
}

/// One simulator device from `simctl list devices -j`.
#[derive(Debug, Clone, PartialEq)]
pub struct SimDevice {
    pub udid: String,
    pub name: String,
    pub runtime: String,
    pub available: bool,
    pub booted: bool,
    pub bytes: u64,
    pub last_used: i64,
}

pub fn parse_sim_devices(json: &str) -> Vec<SimDevice> {
    let Ok(v) = serde_json::from_str::<Value>(json) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let Some(map) = v.get("devices").and_then(Value::as_object) else {
        return out;
    };
    for (rt, devs) in map {
        for d in devs.as_array().into_iter().flatten() {
            let s = |k: &str| d.get(k).and_then(Value::as_str).unwrap_or("").to_string();
            out.push(SimDevice {
                udid: s("udid"),
                name: s("name"),
                runtime: rt.clone(),
                available: d
                    .get("isAvailable")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
                booted: s("state") == "Booted",
                bytes: d.get("dataPathSize").and_then(Value::as_u64).unwrap_or(0),
                last_used: parse_iso8601(&s("lastUsedAt")).unwrap_or(0),
            });
        }
    }
    out
}

/// One simulator runtime from `simctl runtime list -j`.
#[derive(Debug, Clone, PartialEq)]
pub struct SimRuntime {
    pub id: String,
    pub runtime: String,
    pub version: String,
    pub build: String,
    pub bytes: u64,
    pub last_used: i64,
    pub deletable: bool,
}

pub fn parse_sim_runtimes(json: &str) -> Vec<SimRuntime> {
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(json) else {
        return Vec::new();
    };
    map.values()
        .map(|r| {
            let s = |k: &str| r.get(k).and_then(Value::as_str).unwrap_or("").to_string();
            SimRuntime {
                id: s("identifier"),
                runtime: s("runtimeIdentifier"),
                version: s("version"),
                build: s("build"),
                bytes: r.get("sizeBytes").and_then(Value::as_u64).unwrap_or(0),
                last_used: parse_iso8601(&s("lastUsedAt")).unwrap_or(0),
                deletable: r.get("deletable").and_then(Value::as_bool).unwrap_or(false),
            }
        })
        .collect()
}

fn simulators(env: &Env) -> Vec<Item> {
    if !MAC || !env.tools || crate::util::which("xcrun", &["/usr/bin/xcrun"]).is_none() {
        return Vec::new();
    }
    let (ok, out) = run(
        Duration::from_secs(30),
        "xcrun",
        &["simctl", "list", "devices", "-j"],
    );
    let devices = if ok {
        parse_sim_devices(&out)
    } else {
        Vec::new()
    };
    let (ok, out) = run(
        Duration::from_secs(30),
        "xcrun",
        &["simctl", "runtime", "list", "-j"],
    );
    let runtimes = if ok {
        parse_sim_runtimes(&out)
    } else {
        Vec::new()
    };
    simulator_items(&devices, &runtimes, env.cutoff(), env.stale_days, env.now)
}

pub fn simulator_items(
    devices: &[SimDevice],
    runtimes: &[SimRuntime],
    cutoff: i64,
    stale_days: u32,
    now: i64,
) -> Vec<Item> {
    let mut items = Vec::new();
    let cmd = |args: &[&str]| args.iter().map(|a| a.to_string()).collect::<Vec<String>>();

    let unavailable: Vec<&SimDevice> = devices.iter().filter(|d| !d.available).collect();
    if !unavailable.is_empty() {
        items.push(
            Item::new(
                "simulator-unavailable",
                SAFE,
                format!(
                    "{} whose iOS version is no longer installed",
                    plural(unavailable.len(), "simulator")
                ),
            )
            .mb(unavailable.iter().map(|d| d.bytes).sum())
            .detail(names_of(&unavailable))
            .tip("They can't boot anyway.")
            .cmds(vec![cmd(&["xcrun", "simctl", "delete", "unavailable"])]),
        );
    }

    let mut unused: Vec<&SimDevice> = devices
        .iter()
        .filter(|d| d.available && !d.booted && d.last_used > 0 && d.last_used < cutoff)
        .collect();
    unused.sort_by_key(|d| std::cmp::Reverse(d.bytes));
    if !unused.is_empty() {
        let mut delete = cmd(&["xcrun", "simctl", "delete"]);
        delete.extend(unused.iter().map(|d| d.udid.clone()));
        items.push(
            Item::new(
                "simulator-devices",
                CONFIRM,
                format!("{} unused for {stale_days}+ days", plural(unused.len(), "simulator")),
            )
            .mb(unused.iter().map(|d| d.bytes).sum())
            .detail(names_of(&unused))
            .tip("Deletes them with their installed apps and data. To keep a device and only reset it: xcrun simctl erase <udid>.")
            .cmds(vec![delete]),
        );
        if let Some(it) = items.last_mut() {
            it.action = format!("run xcrun simctl delete for {} devices", unused.len());
        }
    }

    // Runtimes: not used lately and either superseded by another build of the
    // same iOS version, or no device left that runs them.
    let in_use: HashSet<&str> = devices
        .iter()
        .filter(|d| d.available && (d.booted || d.last_used >= cutoff))
        .map(|d| d.runtime.as_str())
        .collect();
    let mut newest: HashMap<&str, i64> = HashMap::new();
    for r in runtimes {
        let e = newest.entry(r.runtime.as_str()).or_insert(r.last_used);
        *e = (*e).max(r.last_used);
    }
    let old: Vec<&SimRuntime> = runtimes
        .iter()
        .filter(|r| r.deletable && r.last_used > 0 && r.last_used < cutoff)
        .filter(|r| {
            newest[r.runtime.as_str()] > r.last_used || !in_use.contains(r.runtime.as_str())
        })
        .collect();
    if !old.is_empty() {
        let names: Vec<String> = old
            .iter()
            .map(|r| {
                format!(
                    "iOS {} ({}) last used {} ago",
                    r.version,
                    r.build,
                    days(now - r.last_used)
                )
            })
            .collect();
        items.push(
            Item::new(
                "simulator-runtimes",
                CONFIRM,
                format!(
                    "{} you no longer use",
                    plural(old.len(), "simulator runtime")
                ),
            )
            .mb(old.iter().map(|r| r.bytes).sum())
            .detail(names.join(", "))
            .tip("Xcode › Settings › Components downloads them again.")
            .cmds(
                old.iter()
                    .map(|r| cmd(&["xcrun", "simctl", "runtime", "delete", &r.id]))
                    .collect(),
            ),
        );
    }
    items
}

fn names_of(ds: &[&SimDevice]) -> String {
    let mut v: Vec<String> = ds
        .iter()
        .take(4)
        .map(|d| format!("{} {}", d.name, size(d.bytes)))
        .collect();
    if ds.len() > 4 {
        v.push(format!("{} more", ds.len() - 4));
    }
    v.join(", ")
}

// ---- Android ---------------------------------------------------------------------

/// The emulator folder a `<name>.ini` points to: `path=`, else `path.rel=`
/// (relative to ~/.android). Some(None) when it points nowhere (a leftover
/// .ini), None when it says nothing we understand.
pub fn avd_ini_path(ini: &str, avd_home: &Path) -> Option<Option<PathBuf>> {
    let get = |k: &str| {
        ini.lines().find_map(|l| {
            let (key, v) = l.split_once('=')?;
            (key.trim() == k).then(|| v.trim().to_string())
        })
    };
    let abs = get("path").map(PathBuf::from);
    let rel = get("path.rel").and_then(|r| Some(avd_home.parent()?.join(r)));
    if abs.is_none() && rel.is_none() {
        return None;
    }
    Some([abs, rel].into_iter().flatten().find(|p| p.is_dir()))
}

/// "image.sysdir.1=system-images/android-34/google_apis/arm64-v8a/" → that path.
pub fn avd_system_image(config_ini: &str) -> Option<String> {
    config_ini.lines().find_map(|l| {
        let v = l.strip_prefix("image.sysdir.1")?.trim_start();
        let v = v.strip_prefix('=')?.trim().trim_end_matches('/');
        (!v.is_empty()).then(|| v.to_string())
    })
}

fn android(env: &Env) -> Vec<Item> {
    let home = env.avd_home.clone();
    let cutoff = env.cutoff();
    let mut items = Vec::new();
    // System images in use, from every registered emulator (its <name>.ini
    // may point to a folder anywhere) and every folder here. If one can't be
    // read, nothing is offered: deleting an image breaks its emulator.
    let mut referenced: HashSet<String> = HashSet::new();
    let mut images_known = true;
    let mut avd_dirs: Vec<PathBuf> = subdirs(&home)
        .into_iter()
        .filter(|d| d.extension().is_some_and(|x| x == "avd"))
        .collect();
    let mut registered_dirs: HashSet<PathBuf> = HashSet::new();
    if let Ok(rd) = std::fs::read_dir(&home) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().is_none_or(|x| x != "ini") {
                continue;
            }
            match std::fs::read_to_string(&p)
                .ok()
                .and_then(|ini| avd_ini_path(&ini, &home))
            {
                Some(Some(d)) => {
                    registered_dirs.insert(d.clone());
                    if !avd_dirs.contains(&d) {
                        avd_dirs.push(d);
                    }
                }
                Some(None) => {}
                None => images_known = false,
            }
        }
    }
    for d in &avd_dirs {
        match std::fs::read_to_string(d.join("config.ini"))
            .ok()
            .and_then(|c| avd_system_image(&c))
        {
            Some(img) => {
                referenced.insert(img);
            }
            // A registered emulator whose image we can't tell.
            None if registered_dirs.contains(d) => images_known = false,
            None => {}
        }
    }
    let mut snapshots: Vec<(String, PathBuf)> = Vec::new();
    let mut unused: Vec<(String, PathBuf, Option<PathBuf>, i64, bool)> = Vec::new();
    for dir in subdirs(&home) {
        let file = dir
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let Some(name) = file.strip_suffix(".avd") else {
            continue;
        };
        let ini = home.join(format!("{name}.ini"));
        let lname = name.to_lowercase();
        let running = env.procs.iter().any(|(n, a)| {
            (n.starts_with("qemu-system") || n == "emulator")
                && (a.contains(&format!("@{lname}")) || a.contains(&format!("-avd {lname}")))
        });
        if running {
            continue;
        }
        let last = last_activity(&dir);
        let registered = ini.is_file();
        if !registered || last < cutoff {
            unused.push((
                name.to_string(),
                dir.clone(),
                registered.then_some(ini),
                last,
                registered,
            ));
        } else if dir.join("snapshots").is_dir() {
            snapshots.push((name.to_string(), dir.join("snapshots")));
        }
    }

    if !snapshots.is_empty() {
        let sizes = par_map(&snapshots, 4, |(_, p)| du(p));
        let total: u64 = sizes.iter().sum();
        let names: Vec<String> = snapshots
            .iter()
            .zip(&sizes)
            .filter(|(_, &b)| b >> 20 >= 10)
            .map(|((n, _), b)| format!("{n} {}", size(*b)))
            .collect();
        items.push(
            Item::new(
                "android-avd-snapshots",
                SAFE,
                format!("Quick Boot snapshots of {}", plural(names.len().max(1), "emulator")),
            )
            .mb(total)
            .detail(names.join(", "))
            .tip("Those emulators cold-boot next time (about 30 s) and save a fresh snapshot when closed.")
            .delete(
                snapshots
                    .iter()
                    .map(|(_, p)| Target::new(p.clone(), Mode::Contents))
                    .collect(),
            ),
        );
    }

    for (name, dir, ini, last, registered) in unused {
        let bytes = du(&dir);
        let detail = if registered {
            format!("last used {} ago", days(env.now - last))
        } else {
            "left behind: Device Manager no longer lists it".to_string()
        };
        let ini_path = home.join(format!("{name}.ini"));
        let first = Target::new(dir.clone(), Mode::Whole);
        let mut targets = vec![if registered {
            first.check(Recheck::Stale(dir.clone(), cutoff))
        } else {
            first.check(Recheck::Gone(ini_path))
        }];
        if let Some(ini) = ini {
            targets.push(Target::new(ini, Mode::Whole));
        }
        let mut it = Item::new(
            "android-avd",
            CONFIRM,
            format!("Android emulator {}", name.replace('_', " ")),
        )
        .mb(bytes)
        .detail(detail)
        .tip("Deletes the emulator with its apps and data; Device Manager can create a new one.")
        .delete(targets);
        it.id = format!("android-avd:{}", crate::util::slug(&name));
        items.push(it);
    }

    // System images no emulator uses.
    if let Some(sdk) = env.android_sdk.clone().filter(|_| images_known) {
        let images_root = sdk.join("system-images");
        let mut unref: Vec<(String, PathBuf)> = Vec::new();
        for api in subdirs(&images_root) {
            for tag in subdirs(&api) {
                for abi in subdirs(&tag) {
                    let rel = abi
                        .strip_prefix(&sdk)
                        .map(|r| r.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    if !referenced.contains(&rel) {
                        let label = format!(
                            "{} {}",
                            api.file_name().unwrap_or_default().to_string_lossy(),
                            tag.file_name().unwrap_or_default().to_string_lossy()
                        );
                        unref.push((label, abi));
                    }
                }
            }
        }
        if !unref.is_empty() {
            let total: u64 = par_map(&unref, 4, |(_, p)| du(p)).iter().sum();
            items.push(
                Item::new(
                    "android-system-images",
                    CONFIRM,
                    format!("{} no emulator uses", plural(unref.len(), "emulator system image")),
                )
                .mb(total)
                .detail(
                    unref
                        .iter()
                        .map(|(l, _)| l.as_str())
                        .collect::<Vec<_>>()
                        .join(", "),
                )
                .tip("Android Studio's SDK Manager downloads them again when you create an emulator with one.")
                .delete(
                    unref
                        .into_iter()
                        .map(|(_, p)| Target::new(p, Mode::Whole))
                        .collect(),
                ),
            );
        }
    }
    items
}

// ---- Gradle --------------------------------------------------------------------------

/// "9.8.2" → [9, 8, 2]; None for anything that isn't a version.
pub fn version_key(v: &str) -> Option<Vec<u32>> {
    let core = v.split(['-', '+']).next()?;
    let parts: Option<Vec<u32>> = core.split('.').map(|p| p.parse().ok()).collect();
    parts.filter(|p| !p.is_empty() && p.len() <= 4)
}

/// "gradle-8.14.3-bin" → "8.14.3"
fn wrapper_version(name: &str) -> Option<&str> {
    let v = name.strip_prefix("gradle-")?;
    let v = v
        .strip_suffix("-bin")
        .or_else(|| v.strip_suffix("-all"))
        .unwrap_or(v);
    version_key(v).map(|_| v)
}

fn gradle(env: &Env) -> Vec<Item> {
    let gh = &env.gradle_home;
    // Versions of running daemons stay.
    let running: HashSet<String> = env
        .procs
        .iter()
        .filter_map(|(_, a)| {
            let i = a.find("gradledaemon ")?;
            a[i + 13..].split_whitespace().next().map(String::from)
        })
        .collect();
    // One unit per version: its caches/<v> and wrapper/dists/gradle-<v>-*.
    // The cache folder shows use (Gradle touches it on every build); a wrapper
    // download on its own says little.
    let mut versions: BTreeMap<String, (Vec<PathBuf>, i64)> = BTreeMap::new();
    for d in subdirs(&gh.join("caches")) {
        let name = d
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        if version_key(&name).is_some() {
            let e = versions.entry(name).or_default();
            e.1 = e.1.max(last_activity(&d));
            e.0.push(d);
        }
    }
    for d in subdirs(&gh.join("wrapper/dists")) {
        let name = d
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        if let Some(v) = wrapper_version(&name) {
            // The distribution lives in <hash>/ with its lock and marker files.
            let last = subdirs(&d)
                .iter()
                .map(|h| last_activity(h))
                .max()
                .unwrap_or(0)
                .max(last_activity(&d));
            let e = versions.entry(v.to_string()).or_default();
            e.1 = e.1.max(last);
            e.0.push(d);
        }
    }
    let newest = versions
        .keys()
        .filter_map(|v| version_key(v))
        .max()
        .unwrap_or_default();
    let cutoff = env.cutoff();
    let week = env.now - 7 * DAY;
    type Unit = (String, Vec<PathBuf>);
    let mut old: Vec<Unit> = Vec::new();
    let mut other: Vec<Unit> = Vec::new();
    for (v, (dirs, last)) in versions {
        if running.contains(&v) {
            continue;
        }
        if last < cutoff {
            old.push((v, dirs));
        } else if last < week && version_key(&v).unwrap_or_default() < newest {
            other.push((v, dirs));
        }
    }
    let make = |rule: &str, tier: &'static str, list: Vec<Unit>, title: String, tip: &str| {
        if list.is_empty() {
            return None;
        }
        let dirs: Vec<&PathBuf> = list.iter().flat_map(|(_, d)| d).collect();
        let total: u64 = par_map(&dirs, 4, |d| du(d)).iter().sum();
        let mut names: Vec<&str> = list.iter().map(|(v, _)| v.as_str()).collect();
        names.sort_by_key(|v| version_key(v));
        let since = if tier == SAFE { cutoff } else { week };
        let mut targets = Vec::new();
        for (_, ds) in &list {
            for d in ds {
                let mut t = Target::new(d.clone(), Mode::Whole);
                for other in ds {
                    t = t.check(Recheck::Stale(other.clone(), since));
                }
                targets.push(t);
            }
        }
        Some(
            Item::new(rule, tier, title)
                .mb(total)
                .detail(format!("Gradle {}", names.join(", ")))
                .tip(tip)
                .delete(targets),
        )
    };
    [
        make(
            "gradle-old-versions",
            SAFE,
            old,
            format!("Gradle versions unused for {}+ days", env.stale_days),
            "Their caches and wrapper downloads; a project still on one downloads it again.",
        ),
        make(
            "gradle-other-versions",
            CONFIRM,
            other,
            "Older Gradle versions not used this week".into(),
            "A project still on one of these downloads it again and rebuilds its caches (a slow first build).",
        ),
    ]
    .into_iter()
    .flatten()
    .collect()
}

// ---- IDE caches ----------------------------------------------------------------------

/// "AndroidStudio2026.2.1" → ("AndroidStudio", [2026, 2, 1]).
pub fn ide_version(name: &str) -> Option<(String, Vec<u32>)> {
    let i = name.find(|c: char| c.is_ascii_digit())?;
    let (product, ver) = name.split_at(i);
    if product.is_empty() {
        return None;
    }
    Some((product.to_string(), version_key(ver)?))
}

/// Caches of IDE versions you have since upgraded from.
fn ide_caches(env: &Env) -> Vec<Item> {
    let parents: &[&str] = if MAC {
        &[
            "Library/Caches/JetBrains",
            "Library/Caches/Google",
            "Library/Logs/JetBrains",
            "Library/Logs/Google",
        ]
    } else {
        &[".cache/JetBrains", ".cache/Google"]
    };
    let week = env.now - 7 * DAY;
    let mut old: Vec<(String, PathBuf)> = Vec::new();
    for parent in parents {
        let mut by_product: HashMap<String, Vec<(Vec<u32>, PathBuf)>> = HashMap::new();
        for d in subdirs(&env.path(parent)) {
            let name = d
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            if let Some((product, v)) = ide_version(&name) {
                by_product.entry(product).or_default().push((v, d));
            }
        }
        for (_, mut v) in by_product {
            v.sort_by(|a, b| b.0.cmp(&a.0));
            for (_, d) in v.into_iter().skip(1) {
                // A version still opened this week stays (two installed side by side).
                if last_activity(&d) < week {
                    let name = d
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned();
                    old.push((name, d));
                }
            }
        }
    }
    if old.is_empty() {
        return Vec::new();
    }
    let total: u64 = par_map(&old, 4, |(_, d)| du(d)).iter().sum();
    let mut names: Vec<String> = old.iter().map(|(n, _)| n.clone()).collect();
    names.sort();
    names.dedup();
    vec![Item::new(
        "ide-old-caches",
        SAFE,
        format!("Caches and logs of {}", plural(names.len(), "old IDE version")),
    )
    .mb(total)
    .detail(names.join(", "))
    .tip("Left behind when JetBrains IDEs and Android Studio update; the current version keeps its own.")
    .delete(
        old.into_iter()
            .map(|(_, d)| Target::new(d.clone(), Mode::Whole).check(Recheck::Stale(d, week)))
            .collect(),
    )]
}

// ---- logs and Trash -------------------------------------------------------------------

fn logs_and_trash(env: &Env) -> Vec<Item> {
    let mut items = Vec::new();
    if MAC {
        let logs = env.path("Library/Logs");
        let cutoff = env.now - 14 * DAY;
        let bytes = du_older(&logs, cutoff);
        if bytes > 0 {
            items.push(
                Item::new("user-logs", SAFE, "App logs older than 2 weeks")
                    .mb(bytes)
                    .tip("Crash reports and app logs; recent ones stay.")
                    .delete(vec![Target::new(logs, Mode::OlderThan(cutoff))]),
            );
        }
    }
    let trash: Vec<PathBuf> = if MAC {
        vec![env.path(".Trash")]
    } else {
        vec![
            env.path(".local/share/Trash/files"),
            env.path(".local/share/Trash/info"),
        ]
    };
    // macOS hides the Trash from apps without Full Disk Access; then skip it.
    let readable: Vec<PathBuf> = trash
        .into_iter()
        .filter(|p| std::fs::read_dir(p).is_ok())
        .collect();
    if !readable.is_empty() {
        let bytes: u64 = readable.iter().map(|p| du(p)).sum();
        items.push(
            Item::new("trash", CONFIRM, "Trash")
                .mb(bytes)
                .tip("Files you deleted but haven't emptied yet.")
                .delete(
                    readable
                        .into_iter()
                        .map(|p| Target::new(p, Mode::Contents))
                        .collect(),
                ),
        );
    }
    items
}

// ---- Docker ------------------------------------------------------------------------------

/// "1.234GB (50%)" / "512.5MB" / "0B" → bytes (Docker uses decimal units).
pub fn parse_docker_size(s: &str) -> u64 {
    let s = s.split_whitespace().next().unwrap_or("");
    let i = s
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(s.len());
    let n: f64 = s[..i].parse().unwrap_or(0.0);
    let mult = match s[i..].to_ascii_uppercase().as_str() {
        "KB" => 1e3,
        "MB" => 1e6,
        "GB" => 1e9,
        "TB" => 1e12,
        _ => 1.0,
    };
    (n * mult) as u64
}

/// Reclaimable bytes per type from `docker system df --format '{{json .}}'`.
pub fn parse_docker_df(out: &str) -> HashMap<String, u64> {
    out.lines()
        .filter_map(|l| serde_json::from_str::<Value>(l.trim()).ok())
        .filter_map(|v| {
            let t = v.get("Type")?.as_str()?.to_string();
            let r = parse_docker_size(v.get("Reclaimable")?.as_str()?);
            Some((t, r))
        })
        .collect()
}

fn docker(env: &Env) -> Vec<Item> {
    if !env.tools {
        return Vec::new();
    }
    let Some(bin) = crate::analyze::facts::docker_bin() else {
        return Vec::new();
    };
    let (ok, out) = run(
        Duration::from_secs(20),
        &bin,
        &["system", "df", "--format", "{{json .}}"],
    );
    if !ok {
        return Vec::new(); // Docker isn't running
    }
    docker_items(&bin, &parse_docker_df(&out))
}

pub fn docker_items(bin: &str, df: &HashMap<String, u64>) -> Vec<Item> {
    let get = |k: &str| df.get(k).copied().unwrap_or(0);
    let cmd = |args: &[&str]| {
        let mut v = vec![bin.to_string()];
        v.extend(args.iter().map(|a| a.to_string()));
        v
    };
    let tip = "Docker Desktop hands freed space back to macOS over a few minutes.";
    let mut items = vec![
        Item::new("docker-build-cache", SAFE, "Docker build cache")
            .mb(get("Build Cache"))
            .tip(tip)
            .cmds(vec![cmd(&["builder", "prune", "-f"])]),
        Item::new("docker-images", CONFIRM, "Docker images no container uses")
            .mb(get("Images"))
            .tip("They are pulled or built again when needed.")
            .cmds(vec![cmd(&["image", "prune", "-a", "-f"])]),
        Item::new("docker-containers", CONFIRM, "Stopped Docker containers")
            .mb(get("Containers"))
            .tip("Their files are lost; anything in volumes stays.")
            .cmds(vec![cmd(&["container", "prune", "-f"])]),
    ];
    let vol = get("Local Volumes");
    if vol >> 20 >= 1024 {
        items.push(
            Item::new("docker-volumes", INFO, "Docker volumes no container uses")
                .mb(vol)
                .tip("They may hold databases, so ramster leaves them. docker volume ls -f dangling=true lists them; docker volume rm <name> deletes one."),
        );
    }
    items
}
