use std::path::{Path, PathBuf};

use super::catalog::{self, SimDevice, SimRuntime};
use super::*;

const MB: usize = 1 << 20;

/// A fresh home folder under the system temp dir, removed on drop.
struct Home(PathBuf);

impl Home {
    fn new(name: &str) -> Home {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let p = std::env::temp_dir().join(format!(
            "ramster-clean-{name}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&p).unwrap();
        // /var → /private/var on macOS: use the real path, as Env::live would.
        Home(std::fs::canonicalize(&p).unwrap())
    }
    fn p(&self, rel: &str) -> PathBuf {
        self.0.join(rel)
    }
    fn file(&self, rel: &str, bytes: usize) -> PathBuf {
        let p = self.p(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, vec![7u8; bytes]).unwrap();
        p
    }
    fn dir(&self, rel: &str) -> PathBuf {
        let p = self.p(rel);
        std::fs::create_dir_all(&p).unwrap();
        p
    }
    fn env(&self) -> Env {
        Env::at(&self.0, now_unix())
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Set the modification time of a path and everything below it.
fn age(p: &Path, t: i64) {
    if let Ok(rd) = std::fs::read_dir(p) {
        for e in rd.flatten() {
            if !e.file_type().unwrap().is_symlink() {
                age(&e.path(), t);
            }
        }
    }
    let c = std::ffi::CString::new(p.as_os_str().to_str().unwrap()).unwrap();
    let tv = [
        libc::timeval {
            tv_sec: t as libc::time_t,
            tv_usec: 0,
        },
        libc::timeval {
            tv_sec: t as libc::time_t,
            tv_usec: 0,
        },
    ];
    assert_eq!(unsafe { libc::utimes(c.as_ptr(), tv.as_ptr()) }, 0);
}

fn run_rule(env: &Env, rule: &str) -> Vec<Item> {
    let s = catalog::SCANNERS
        .iter()
        .find(|s| (s.rules)().contains(&rule))
        .unwrap_or_else(|| panic!("no scanner for {rule}"));
    (s.run)(env)
        .into_iter()
        .filter(|i| i.rule == rule)
        .collect()
}

#[test]
fn deleting_is_fenced_to_home() {
    let home = Path::new("/Users/me");
    assert!(allowed(Path::new("/Users/me/.npm/_cacache"), home).is_ok());
    assert!(allowed(Path::new("/Users/me/code/shop/node_modules"), home).is_ok());
    assert!(allowed(Path::new("/Users/me"), home).is_err());
    assert!(allowed(Path::new("/Users/me/Library"), home).is_err());
    assert!(allowed(Path::new("/Users/meow/x/y"), home).is_err());
    assert!(allowed(Path::new("/Users/me/x/../../other/y"), home).is_err());
    assert!(allowed(Path::new("/etc/hosts"), home).is_err());
    assert!(allowed(Path::new("relative/x/y"), home).is_err());
}

#[test]
fn du_counts_hard_links_once_and_skips_symlinks() {
    let h = Home::new("du");
    let a = h.file("tree/a.bin", MB);
    h.file("tree/sub/b.bin", MB);
    std::fs::hard_link(&a, h.p("tree/sub/a-link.bin")).unwrap();
    let outside = h.file("outside/big.bin", 4 * MB);
    std::os::unix::fs::symlink(h.p("outside"), h.p("tree/link")).unwrap();
    let got = du(&h.p("tree"));
    assert!((2 * MB as u64..3 * MB as u64).contains(&got), "{got}");
    // A file also linked from outside the tree frees nothing when the tree goes.
    std::fs::hard_link(&outside, h.p("tree/shared.bin")).unwrap();
    assert!(du(&h.p("tree")) < 3 * MB as u64);
    // Only old files.
    age(&h.p("tree/sub/b.bin"), now_unix() - 30 * DAY);
    let old = du_older(&h.p("tree"), now_unix() - DAY);
    assert!((MB as u64..2 * MB as u64).contains(&old), "{old}");
}

#[test]
fn caches_are_safe_unless_their_tool_runs() {
    let h = Home::new("caches");
    let rel = if cfg!(target_os = "macos") {
        "Library/Caches/pip"
    } else {
        ".cache/pip"
    };
    h.file(&format!("{rel}/http/x.bin"), 2 * MB);
    h.file(".npm/_cacache/content-v2/y.bin", MB);
    let mut env = h.env();
    let pip = run_rule(&env, "pip-cache");
    assert_eq!(pip.len(), 1);
    assert_eq!(pip[0].safety, SAFE);
    assert_eq!(pip[0].frees_mb, 2);
    // npm installing right now: still offered, but only with your OK.
    env.procs = vec![("node".into(), "node /opt/homebrew/bin/npm install".into())];
    let npm = run_rule(&env, "npm-cache");
    assert_eq!(npm[0].safety, CONFIRM);
    assert!(npm[0].detail.contains("npm install"), "{}", npm[0].detail);

    // Cleaning empties the cache but keeps the folder.
    let r = execute_in(&pip[0], &h.0);
    assert!(r.ok, "{}", r.message);
    assert!(h.p(rel).is_dir());
    assert_eq!(std::fs::read_dir(h.p(rel)).unwrap().count(), 0);
}

#[test]
fn execute_refuses_symlinks_and_paths_outside_home() {
    let h = Home::new("guard");
    let victim = h.file("precious/keep.txt", 10);
    h.dir("c/cache");
    std::os::unix::fs::symlink(h.p("precious"), h.p("c/cache/evil")).unwrap();
    // A symlinked target is refused outright.
    let it =
        Item::new("x", SAFE, "x").delete(vec![Target::new(h.p("c/cache/evil"), Mode::Contents)]);
    let r = execute_in(&it, &h.0);
    assert!(!r.ok && r.message.contains("symlink"), "{}", r.message);
    assert!(victim.exists());
    // Emptying a folder that contains a symlink removes the link, not what it points to.
    let it = Item::new("x", SAFE, "x").delete(vec![Target::new(h.p("c/cache"), Mode::Contents)]);
    let r = execute_in(&it, &h.0);
    assert!(r.ok, "{}", r.message);
    assert!(victim.exists() && !h.p("c/cache/evil").exists());
    // Right below home is too close.
    h.dir("cache");
    let it = Item::new("x", SAFE, "x").delete(vec![Target::new(h.p("cache"), Mode::Contents)]);
    assert!(execute_in(&it, &h.0).message.contains("too close"));
    // Outside home.
    let it = Item::new("x", SAFE, "x").delete(vec![Target::new(
        PathBuf::from("/tmp/ramster-nope/x"),
        Mode::Whole,
    )]);
    let r = execute_in(&it, &h.0);
    assert!(!r.ok && r.message.contains("outside"), "{}", r.message);
}

#[test]
fn derived_data_of_deleted_and_old_projects() {
    if !cfg!(target_os = "macos") {
        return;
    }
    let h = Home::new("dd");
    let dd = "Library/Developer/Xcode/DerivedData";
    let plist = |ws: &Path| {
        format!(
            "<?xml version=\"1.0\"?><plist><dict><key>LastAccessedDate</key><date>2026-01-01T00:00:00Z</date>\
             <key>WorkspacePath</key><string>{}</string></dict></plist>",
            ws.display()
        )
    };
    // Project gone (archived Conductor workspace).
    h.file(&format!("{dd}/Gone-aaa/Build/x.o"), MB);
    std::fs::write(
        h.p(&format!("{dd}/Gone-aaa/info.plist")),
        plist(&h.p("conductor/workspaces/shop/lisbon/ios/App.xcworkspace")),
    )
    .unwrap();
    // Project exists and was built today.
    let live = h.dir("code/live/App.xcworkspace");
    h.file(&format!("{dd}/Live-bbb/Build/x.o"), MB);
    std::fs::write(h.p(&format!("{dd}/Live-bbb/info.plist")), plist(&live)).unwrap();
    // Project exists but untouched for months.
    let old = h.dir("code/old/App.xcworkspace");
    h.file(&format!("{dd}/Old-ccc/Build/x.o"), MB);
    std::fs::write(h.p(&format!("{dd}/Old-ccc/info.plist")), plist(&old)).unwrap();
    age(&h.p(&format!("{dd}/Old-ccc")), now_unix() - 90 * DAY);
    h.dir(&format!("{dd}/ModuleCache.noindex"));

    let items = run_rule(&h.env(), "xcode-derived-data");
    assert_eq!(items.len(), 1);
    let it = &items[0];
    assert_eq!(it.safety, SAFE);
    assert_eq!(it.paths.len(), 2, "{:?}", it.paths);
    assert!(
        it.detail.contains("1 archived Conductor workspace"),
        "{}",
        it.detail
    );
    assert!(it.detail.contains("1 untouched"), "{}", it.detail);

    // The old project is built again before cleaning: its folder stays.
    std::fs::write(h.p(&format!("{dd}/Old-ccc/Build/new.o")), b"x").unwrap();
    let r = execute_in(it, &h.0);
    assert!(r.message.contains("in use again"), "{}", r.message);
    assert!(!h.p(&format!("{dd}/Gone-aaa")).exists());
    assert!(h.p(&format!("{dd}/Old-ccc")).exists());
    assert!(h.p(&format!("{dd}/Live-bbb")).exists());
}

#[test]
fn device_support_keeps_newest_per_model() {
    if !cfg!(target_os = "macos") {
        return;
    }
    let h = Home::new("ds");
    let root = "Library/Developer/Xcode/iOS DeviceSupport";
    for (name, days_ago) in [
        ("iPhone15,2 27.2 (24B119)", 20),
        ("iPhone15,2 27.2.1 (24B156)", 2),
        ("iPhone16,1 27.1 (24A1)", 40),
    ] {
        h.file(&format!("{root}/{name}/Symbols/x"), MB);
        age(&h.p(&format!("{root}/{name}")), now_unix() - days_ago * DAY);
    }
    let items = run_rule(&h.env(), "xcode-device-support");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].paths.len(), 1, "{:?}", items[0].paths);
    assert!(items[0].paths[0].contains("27.2 (24B119)"));
}

#[test]
fn simulators_and_runtimes() {
    let now = 1_800_000_000;
    let cutoff = now - 30 * DAY;
    let dev = |udid: &str, rt: &str, avail: bool, booted: bool, gb: u64, used: i64| SimDevice {
        udid: udid.into(),
        name: format!("iPhone {udid}"),
        runtime: format!("com.apple.CoreSimulator.SimRuntime.{rt}"),
        available: avail,
        booted,
        bytes: gb << 30,
        last_used: used,
    };
    let devices = vec![
        dev("A", "iOS-15-5", false, false, 1, now - 400 * DAY),
        dev("B", "iOS-26-2", true, false, 9, now - 60 * DAY),
        dev("C", "iOS-26-2", true, true, 30, now - 90 * DAY), // booted: stays
        dev("D", "iOS-26-2", true, false, 2, now - DAY),
        dev("E", "iOS-18-2", true, false, 3, now - 45 * DAY),
    ];
    let rt = |id: &str, r: &str, used: i64, deletable: bool| SimRuntime {
        id: id.into(),
        runtime: format!("com.apple.CoreSimulator.SimRuntime.{r}"),
        version: r.into(),
        build: id.into(),
        bytes: 10 << 30,
        last_used: used,
        deletable,
    };
    let runtimes = vec![
        rt("beta", "iOS-26-0", now - 400 * DAY, true), // superseded by "rel"
        rt("rel", "iOS-26-0", now - DAY, true),
        rt("r262", "iOS-26-2", now - 40 * DAY, true), // a device used it yesterday
        rt("r182", "iOS-18-2", now - 45 * DAY, true), // only unused devices left
        rt("sys", "iOS-17-0", now - 400 * DAY, false),
    ];
    let items = catalog::simulator_items(&devices, &runtimes, cutoff, 30, now);
    let by = |r: &str| items.iter().find(|i| i.rule == r).unwrap();
    assert_eq!(by("simulator-unavailable").safety, SAFE);
    let unused = by("simulator-devices");
    assert_eq!(unused.safety, CONFIRM);
    assert_eq!(unused.frees_mb, 12 << 10);
    let Act::Cmds(c) = &unused.act else { panic!() };
    assert_eq!(c[0][3..], ["B".to_string(), "E".to_string()]);
    let Act::Cmds(c) = &by("simulator-runtimes").act else {
        panic!()
    };
    let ids: Vec<&str> = c.iter().map(|c| c[4].as_str()).collect();
    assert_eq!(ids, ["beta", "r182"]);
}

#[test]
fn simctl_json_parses() {
    let devices = r#"{"devices": {"com.apple.CoreSimulator.SimRuntime.iOS-18-2": [
        {"dataPath": "/x", "dataPathSize": 2562121728, "udid": "8099", "lastUsedAt": "2026-08-24T15:30:57Z",
         "isAvailable": true, "state": "Shutdown", "name": "18.2"}]}}"#;
    let d = catalog::parse_sim_devices(devices);
    assert_eq!(d.len(), 1);
    assert_eq!(
        (d[0].bytes, d[0].booted, d[0].available),
        (2562121728, false, true)
    );
    assert_eq!(
        d[0].last_used,
        catalog::parse_iso8601("2026-08-24T15:30:57Z").unwrap()
    );
    let runtimes = r#"{"1E96": {"build": "24A94232", "deletable": true, "identifier": "1E96",
        "lastUsedAt": "2026-11-30T12:31:10Z", "runtimeIdentifier": "com.apple.CoreSimulator.SimRuntime.iOS-27-1",
        "sizeBytes": 7874596193, "version": "27.1"}}"#;
    let r = catalog::parse_sim_runtimes(runtimes);
    assert_eq!(
        (r[0].id.as_str(), r[0].bytes, r[0].deletable),
        ("1E96", 7874596193, true)
    );
}

#[test]
fn small_parsers() {
    assert_eq!(catalog::parse_iso8601("1970-01-02T00:00:00Z"), Some(DAY));
    assert_eq!(
        catalog::parse_iso8601("2000-03-01T00:00:00Z"),
        Some(951_868_800)
    );
    assert_eq!(
        catalog::parse_iso8601("2026-11-30T17:00:00+05:00"),
        catalog::parse_iso8601("2026-11-30T12:00:00Z")
    );
    assert_eq!(catalog::parse_iso8601("soon"), None);
    let xml = "<dict><key>LastAccessedDate</key><date>2026-11-17T09:57:44Z</date>\
               <key>WorkspacePath</key><string>/Users/a/R&amp;D/App.xcworkspace</string></dict>";
    assert_eq!(
        catalog::plist_value(xml, "WorkspacePath").as_deref(),
        Some("/Users/a/R&D/App.xcworkspace")
    );
    assert_eq!(
        catalog::plist_value(xml, "LastAccessedDate").as_deref(),
        Some("2026-11-17T09:57:44Z")
    );
    assert_eq!(catalog::version_key("9.8.2"), Some(vec![9, 8, 2]));
    assert_eq!(catalog::version_key("8.14-rc-1"), Some(vec![8, 14]));
    assert_eq!(catalog::version_key("jars-9"), None);
    assert_eq!(catalog::version_key("modules-2"), None);
    assert_eq!(
        catalog::ide_version("AndroidStudio2026.2.1"),
        Some(("AndroidStudio".into(), vec![2026, 2, 1]))
    );
    assert_eq!(catalog::ide_version("Chrome"), None);
    assert_eq!(
        catalog::avd_system_image("avd.ini.encoding=UTF-8\nimage.sysdir.1=system-images/android-34/google_apis/arm64-v8a/\n").as_deref(),
        Some("system-images/android-34/google_apis/arm64-v8a")
    );
    assert_eq!(catalog::parse_docker_size("1.234GB (50%)"), 1_234_000_000);
    assert_eq!(catalog::parse_docker_size("512kB"), 512_000);
    assert_eq!(catalog::parse_docker_size("0B"), 0);
    let df = catalog::parse_docker_df(
        "{\"Active\":\"1\",\"Reclaimable\":\"11.4GB (90%)\",\"Size\":\"12GB\",\"TotalCount\":\"9\",\"Type\":\"Images\"}\n\
         {\"Reclaimable\":\"17.8GB\",\"Type\":\"Build Cache\"}\n",
    );
    let items = catalog::docker_items("docker", &df);
    let build = items
        .iter()
        .find(|i| i.rule == "docker-build-cache")
        .unwrap();
    assert_eq!((build.safety, build.frees_mb), (SAFE, 17_800_000_000 >> 20));
    assert!(matches!(&build.act, Act::Cmds(c) if c[0] == ["docker", "builder", "prune", "-f"]));
    assert_eq!(
        items
            .iter()
            .find(|i| i.rule == "docker-images")
            .unwrap()
            .safety,
        CONFIRM
    );
}

#[test]
fn gradle_versions_are_judged_as_one_unit() {
    let h = Home::new("gradle");
    let now = now_unix();
    // 8.0: unused for months (cache + wrapper) → safe.
    h.file(".gradle/caches/8.0/transforms/x", MB);
    h.file(
        ".gradle/wrapper/dists/gradle-8.0-bin/abc/gradle-8.0/lib/x.jar",
        MB,
    );
    // 9.0: cache used today, wrapper download old → not offered at all.
    h.file(".gradle/caches/9.0/transforms/x", MB);
    h.file(
        ".gradle/wrapper/dists/gradle-9.0-bin/def/gradle-9.0/lib/x.jar",
        MB,
    );
    // 8.5: used 10 days ago, older than the newest → confirm.
    h.file(".gradle/caches/8.5/transforms/x", MB);
    // 7.0: old but its daemon is running → stays.
    h.file(".gradle/caches/7.0/transforms/x", MB);
    h.dir(".gradle/caches/modules-2");
    for (rel, d) in [
        (".gradle/caches/8.0", 90),
        (".gradle/wrapper/dists/gradle-8.0-bin", 90),
        (".gradle/wrapper/dists/gradle-9.0-bin", 90),
        (".gradle/caches/8.5", 10),
        (".gradle/caches/7.0", 90),
        (".gradle/caches/modules-2", 90),
    ] {
        age(&h.p(rel), now - d * DAY);
    }
    let mut env = h.env();
    env.procs = vec![(
        "java".into(),
        "java -cp x org.gradle.launcher.daemon.bootstrap.gradledaemon 7.0".into(),
    )];
    let old = run_rule(&env, "gradle-old-versions");
    assert_eq!(old.len(), 1);
    assert_eq!(old[0].detail, "Gradle 8.0");
    assert_eq!(old[0].paths.len(), 2);
    let other = run_rule(&env, "gradle-other-versions");
    assert_eq!(other.len(), 1);
    assert_eq!(other[0].detail, "Gradle 8.5");
}

#[test]
fn android_snapshots_unused_emulators_and_images() {
    let h = Home::new("android");
    let now = now_unix();
    let avd = ".android/avd";
    // Used recently, not running: its Quick Boot snapshot can go.
    h.file(
        &format!("{avd}/Pixel.avd/snapshots/default_boot/ram.bin"),
        2 * MB,
    );
    h.file(&format!("{avd}/Pixel.avd/config.ini"), 0);
    std::fs::write(
        h.p(&format!("{avd}/Pixel.avd/config.ini")),
        "image.sysdir.1=system-images/android-36/google_apis/arm64-v8a/\n",
    )
    .unwrap();
    std::fs::write(
        h.p(&format!("{avd}/Pixel.ini")),
        format!("path={}\n", h.p(&format!("{avd}/Pixel.avd")).display()),
    )
    .unwrap();
    // Running: untouched.
    h.file(
        &format!("{avd}/Running.avd/snapshots/default_boot/ram.bin"),
        2 * MB,
    );
    std::fs::write(
        h.p(&format!("{avd}/Running.ini")),
        format!("path={}\n", h.p(&format!("{avd}/Running.avd")).display()),
    )
    .unwrap();
    // Unused for months.
    h.file(&format!("{avd}/Old_Phone.avd/userdata-qemu.img"), MB);
    for n in ["Running", "Old_Phone"] {
        std::fs::write(
            h.p(&format!("{avd}/{n}.avd/config.ini")),
            "image.sysdir.1=system-images/android-36/google_apis/arm64-v8a/\n",
        )
        .unwrap();
    }
    std::fs::write(
        h.p(&format!("{avd}/Old_Phone.ini")),
        format!("path={}\n", h.p(&format!("{avd}/Old_Phone.avd")).display()),
    )
    .unwrap();
    age(&h.p(&format!("{avd}/Old_Phone.avd")), now - 120 * DAY);
    // Left behind without its .ini.
    h.file(&format!("{avd}/Orphan.avd/userdata-qemu.img"), MB);
    // SDK images: one in use, one not.
    h.file(
        "sdk/system-images/android-36/google_apis/arm64-v8a/system.img",
        MB,
    );
    h.file(
        "sdk/system-images/android-24/google_apis/arm64-v8a/system.img",
        MB,
    );

    let mut env = h.env();
    env.android_sdk = Some(h.p("sdk"));
    env.procs = vec![(
        "qemu-system-aarch64".into(),
        "/sdk/emulator/qemu/qemu-system-aarch64 -avd running -no-window".into(),
    )];
    let snaps = run_rule(&env, "android-avd-snapshots");
    assert_eq!(snaps.len(), 1);
    assert_eq!(snaps[0].paths.len(), 1, "{:?}", snaps[0].paths);
    assert!(snaps[0].paths[0].contains("Pixel.avd/snapshots"));

    let mut avds: Vec<String> = run_rule(&env, "android-avd")
        .iter()
        .map(|i| i.id.clone())
        .collect();
    avds.sort();
    assert_eq!(avds, ["android-avd:old-phone", "android-avd:orphan"]);

    let images = run_rule(&env, "android-system-images");
    assert_eq!(images.len(), 1);
    assert_eq!(images[0].detail, "android-24 google_apis");
}

#[test]
fn stale_projects_lose_build_outputs() {
    let h = Home::new("projects");
    let now = now_unix();
    // Old repo with node_modules and a Rust target.
    h.dir("code/shop/.git");
    h.file("code/shop/package.json", 10);
    h.file("code/shop/node_modules/react/index.js", MB);
    h.file("code/shop/Cargo.toml", 10);
    h.file("code/shop/target/CACHEDIR.TAG", 10);
    h.file("code/shop/target/debug/app", MB);
    // A plain folder called build (no Gradle/Flutter file next to it) is never offered.
    h.file("code/shop/docs/build/index.html", MB);
    // A nested package in the monorepo belongs to the same project.
    h.file("code/shop/packages/ui/package.json", 10);
    h.file("code/shop/packages/ui/node_modules/x/index.js", MB);
    age(&h.p("code/shop"), now - 100 * DAY);
    // Recent project: untouched.
    h.dir("code/blog/.git");
    h.file("code/blog/package.json", 10);
    h.file("code/blog/node_modules/x/index.js", MB);
    // Old project with a process working in it: untouched.
    h.dir("code/api/.git");
    h.file("code/api/package.json", 10);
    h.file("code/api/node_modules/x/index.js", MB);
    age(&h.p("code/api"), now - 100 * DAY);

    let mut env = h.env();
    env.roots = vec![h.p("code")];
    env.cwds = vec![h.p("code/api/src").to_string_lossy().into_owned()];
    let items = run_rule(&env, "stale-builds");
    assert_eq!(
        items.len(),
        1,
        "{:?}",
        items.iter().map(|i| &i.id).collect::<Vec<_>>()
    );
    let it = &items[0];
    assert_eq!(it.id, "stale-builds:code-shop");
    assert_eq!(it.safety, CONFIRM);
    let mut paths = it.paths.clone();
    paths.sort();
    assert_eq!(paths.len(), 3, "{paths:?}");
    assert!(paths.iter().all(|p| !p.contains("docs/build")));

    // package.json removed since the scan: that node_modules isn't recognised anymore.
    std::fs::remove_file(h.p("code/shop/packages/ui/package.json")).unwrap();
    age(&h.p("code/shop/packages"), now - 100 * DAY);
    let r = execute_in(it, &h.0);
    assert!(r.ok, "{}", r.message);
    assert!(r.message.starts_with("deleted 2 of 3"), "{}", r.message);
    assert!(!h.p("code/shop/node_modules").exists());
    assert!(!h.p("code/shop/target").exists());
    assert!(h.p("code/shop/packages/ui/node_modules").exists());
    assert!(h.p("code/shop/docs/build/index.html").exists());
    assert!(h.p("code/shop/Cargo.toml").exists());
}

#[test]
fn project_activity_follows_worktrees() {
    let h = Home::new("worktree");
    let now = now_unix();
    h.file("repo/.git/worktrees/lisbon/index", 10);
    h.file("ws/lisbon/README.md", 10);
    std::fs::write(
        h.p("ws/lisbon/.git"),
        format!("gitdir: {}\n", h.p("repo/.git/worktrees/lisbon").display()),
    )
    .unwrap();
    age(&h.p("ws/lisbon"), now - 100 * DAY);
    age(&h.p("repo"), now - 100 * DAY);
    assert!(projects::project_activity(&h.p("ws/lisbon")) < now - 99 * DAY);
    // A commit in the worktree updates its index in the main repository.
    std::fs::write(h.p("repo/.git/worktrees/lisbon/index"), b"y").unwrap();
    assert!(projects::project_activity(&h.p("ws/lisbon")) >= now - 5);
}

#[test]
fn old_logs_only() {
    if !cfg!(target_os = "macos") {
        return;
    }
    let h = Home::new("logs");
    let old = h.file("Library/Logs/App/old.log", MB);
    let new = h.file("Library/Logs/App/new.log", MB);
    age(&old, now_unix() - 30 * DAY);
    let items = run_rule(&h.env(), "user-logs");
    assert_eq!(items[0].frees_mb, 1);
    assert!(execute_in(&items[0], &h.0).ok);
    assert!(!old.exists() && new.exists());
}

#[test]
fn select_and_filter() {
    let mk = |id: &str, rule: &str, safety: &'static str| {
        let mut i = Item::new(rule, safety, id)
            .delete(vec![Target::new(PathBuf::from("/x/y/z"), Mode::Whole)]);
        i.id = id.into();
        i
    };
    let items = vec![
        mk("npm-cache", "npm-cache", SAFE),
        mk("stale-builds:shop", "stale-builds", CONFIRM),
        mk("stale-builds:blog", "stale-builds", CONFIRM),
        Item::new("maven-repo", INFO, "m"),
    ];
    let ids = |v: Vec<&Item>| v.iter().map(|i| i.id.clone()).collect::<Vec<_>>();
    assert_eq!(ids(select(&items, &["safe".into()])), ["npm-cache"]);
    assert_eq!(ids(select(&items, &["stale-builds".into()])).len(), 2);
    assert_eq!(
        ids(select(&items, &["stale-builds:blog".into()])),
        ["stale-builds:blog"]
    );
    assert_eq!(ids(select(&items, &["all".into()])).len(), 3); // never advice
    assert_eq!(plural(1, "simulator"), "1 simulator");
    assert_eq!(plural(3, "simulator"), "3 simulators");
}

#[test]
fn every_rule_name_is_unique_and_not_a_tier() {
    let rules = catalog::all_rules();
    let mut seen = std::collections::HashSet::new();
    for r in &rules {
        assert!(seen.insert(*r), "duplicate rule {r}");
        assert!(!["all", SAFE, CONFIRM, INFO].contains(r));
    }
}

#[test]
fn project_ids_never_move_to_another_project() {
    let h = Home::new("ids");
    let now = now_unix();
    for p in ["code/app", "work/app"] {
        h.dir(&format!("{p}/.git"));
        h.file(&format!("{p}/package.json"), 10);
        h.file(&format!("{p}/node_modules/x/index.js"), MB);
        age(&h.p(p), now - 100 * DAY);
    }
    let mut env = h.env();
    env.roots = vec![h.p("code"), h.p("work")];
    let mut ids: Vec<String> = run_rule(&env, "stale-builds")
        .into_iter()
        .map(|i| i.id)
        .collect();
    ids.sort();
    assert_eq!(ids, ["stale-builds:code-app", "stale-builds:work-app"]);
    // ~/code/app is opened again: ~/work/app keeps its own id.
    std::fs::write(h.p("code/app/package.json"), b"{}").unwrap();
    let ids: Vec<String> = run_rule(&env, "stale-builds")
        .into_iter()
        .map(|i| i.id)
        .collect();
    assert_eq!(ids, ["stale-builds:work-app"]);
    // Slugs that collide both get a hash of their path.
    assert_eq!(
        projects::test_id_base(&h.p("code/a-b"), &h.0),
        projects::test_id_base(&h.p("code/a/b"), &h.0)
    );
    assert_ne!(
        projects::test_short_hash("/x/a-b"),
        projects::test_short_hash("/x/a/b")
    );
    assert_eq!(
        projects::test_id_base(&h.p("conductor/workspaces/shop/lisbon"), &h.0),
        "shop-lisbon"
    );
}

#[test]
fn never_deletes_through_a_symlinked_folder() {
    let h = Home::new("symparent");
    let outside = Home::new("symparent-ext");
    let precious = outside.file("caches/8.0/keep.bin", 10);
    // ~/.gradle is a link to an external disk.
    std::os::unix::fs::symlink(&outside.0, h.p(".gradle")).unwrap();
    let it =
        Item::new("x", SAFE, "x").delete(vec![Target::new(h.p(".gradle/caches/8.0"), Mode::Whole)]);
    let r = execute_in(&it, &h.0);
    assert!(
        !r.ok && r.message.contains("symlinked folder"),
        "{}",
        r.message
    );
    assert!(precious.exists());
    assert!(no_symlink_parents(&h.p("a/b/c"), &h.0).is_ok());
}

#[test]
fn never_touch_matches_absolute_and_tilde_paths() {
    let home = Path::new("/Users/me");
    let mut it = Item::new("stale-builds", CONFIRM, "x");
    it.id = "stale-builds:work-legacy".into();
    it.paths = vec!["~/work/legacy/node_modules".into()];
    let fields = protected_fields(&it, home);
    let refs: Vec<&str> = fields.iter().map(String::as_str).collect();
    let cfg = |pat: &str| crate::config::Config {
        never_touch: vec![pat.into()],
        ..Default::default()
    };
    assert!(cfg("/Users/me/work/legacy").protected(&refs));
    assert!(cfg("~/work/legacy").protected(&refs));
    assert!(cfg("legacy").protected(&refs));
    assert!(!cfg("/Users/me/work/other").protected(&refs));
}

#[test]
fn a_commit_in_a_worktree_stops_the_delete() {
    let h = Home::new("wt-recheck");
    let now = now_unix();
    h.file("repo/.git/worktrees/lisbon/index", 10);
    h.file("code/lisbon/package.json", 10);
    h.file("code/lisbon/node_modules/x/index.js", MB);
    std::fs::write(
        h.p("code/lisbon/.git"),
        format!("gitdir: {}\n", h.p("repo/.git/worktrees/lisbon").display()),
    )
    .unwrap();
    age(&h.p("code"), now - 100 * DAY);
    age(&h.p("repo"), now - 100 * DAY);
    let mut env = h.env();
    env.roots = vec![h.p("code")];
    let items = run_rule(&env, "stale-builds");
    assert_eq!(items.len(), 1);
    // Committed while the user was asked; top-level files didn't change.
    std::fs::write(h.p("repo/.git/worktrees/lisbon/index"), b"new").unwrap();
    let r = execute_in(&items[0], &h.0);
    assert!(r.message.contains("in use again"), "{}", r.message);
    assert!(h.p("code/lisbon/node_modules").exists());
}

#[test]
fn projects_without_git_are_judged_one_by_one() {
    let h = Home::new("nogit");
    let now = now_unix();
    for p in ["code/clients/a", "code/clients/b"] {
        h.file(&format!("{p}/package.json"), 10);
        h.file(&format!("{p}/src/deep/index.ts"), 10);
        h.file(&format!("{p}/node_modules/x/index.js"), MB);
    }
    age(&h.p("code"), now - 100 * DAY);
    // Edited today, three levels down (overwriting leaves the folders' times alone).
    std::fs::write(h.p("code/clients/a/src/deep/index.ts"), b"edit").unwrap();
    let mut env = h.env();
    env.roots = vec![h.p("code")];
    let items = run_rule(&env, "stale-builds");
    let titles: Vec<&str> = items.iter().map(|i| i.title.as_str()).collect();
    assert_eq!(items.len(), 1, "{titles:?}");
    assert!(
        items[0].title.starts_with("clients/b:"),
        "{}",
        items[0].title
    );
    assert_eq!(items[0].id, "stale-builds:code-clients-b");
}

#[test]
fn images_of_emulators_stored_elsewhere_stay() {
    let h = Home::new("avd-elsewhere");
    h.file(
        "sdk/system-images/android-34/google_apis/arm64-v8a/system.img",
        MB,
    );
    h.file(
        "sdk/system-images/android-24/google_apis/arm64-v8a/system.img",
        MB,
    );
    // Pixel lives outside ~/.android/avd.
    h.file("avds/Pixel.avd/userdata.img", 10);
    std::fs::write(
        h.p("avds/Pixel.avd/config.ini"),
        "image.sysdir.1=system-images/android-34/google_apis/arm64-v8a/\n",
    )
    .unwrap();
    h.dir(".android/avd");
    std::fs::write(
        h.p(".android/avd/Pixel.ini"),
        format!(
            "path={}\npath.rel=avd/Pixel.avd\n",
            h.p("avds/Pixel.avd").display()
        ),
    )
    .unwrap();
    // A leftover .ini pointing nowhere doesn't block anything.
    std::fs::write(h.p(".android/avd/Gone.ini"), "path=/nowhere/Gone.avd\n").unwrap();
    let mut env = h.env();
    env.android_sdk = Some(h.p("sdk"));
    let images = run_rule(&env, "android-system-images");
    assert_eq!(images.len(), 1);
    assert_eq!(images[0].detail, "android-24 google_apis");

    // An emulator whose image can't be told: offer no images at all.
    std::fs::write(h.p("avds/Pixel.avd/config.ini"), "hw.ramSize=2048\n").unwrap();
    assert!(run_rule(&env, "android-system-images").is_empty());
    std::fs::write(h.p(".android/avd/Weird.ini"), "garbage\n").unwrap();
    std::fs::write(
        h.p("avds/Pixel.avd/config.ini"),
        "image.sysdir.1=system-images/android-34/google_apis/arm64-v8a/\n",
    )
    .unwrap();
    assert!(run_rule(&env, "android-system-images").is_empty());

    assert_eq!(
        catalog::avd_ini_path("path.rel=avd/X.avd\n", &h.p(".android/avd")),
        Some(None)
    );
    assert_eq!(catalog::avd_ini_path("hello\n", &h.p(".android/avd")), None);
}

#[test]
fn failed_log_deletes_are_reported() {
    let h = Home::new("logs-fail");
    let old = h.file("Library/Logs/App/old.log", 10);
    age(&old, now_unix() - 30 * DAY);
    let dir = h.p("Library/Logs/App");
    let ro = |mode: u32| {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    ro(0o555);
    let it = Item::new("user-logs", SAFE, "logs").delete(vec![Target::new(
        h.p("Library/Logs"),
        Mode::OlderThan(now_unix() - DAY),
    )]);
    let r = execute_in(&it, &h.0);
    ro(0o755);
    assert!(
        !r.ok && r.message.contains("couldn't be deleted"),
        "{}",
        r.message
    );
    assert_eq!(r.estimated_freed_mb, 0);
    // Nothing old left: not a success either.
    std::fs::remove_file(&old).unwrap();
    let r = execute_in(&it, &h.0);
    assert!(!r.ok, "{}", r.message);
}
