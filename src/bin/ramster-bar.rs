//! ramster-bar: a native macOS menu bar app (AppKit via objc2, no SwiftUI, no webview).
//!
//! Efficiency model:
//! - Idle: a coalesced 15 s timer reads system memory (one host_statistics64 call) to
//!   update the title. No process scanning.
//! - Menu open: one process scan (~20 ms). CPU is measured against the previous scan,
//!   so there is no sleep and no lag.
//! - Freeing runs on a background thread; the UI never blocks on it.
//! - Disk: one statfs per menu open. The cleanup scan (a few seconds of disk
//!   reads) runs only when asked, on a background thread; its result is kept
//!   for the next menu open.

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("ramster-bar is macOS only");
}

#[cfg(target_os = "macos")]
fn main() {
    // `ramster-bar --notify <title> [body]`: post one notification as ramster.app
    // and exit. The daemon uses it (through `open -n`) so notifications carry
    // ramster's name and icon instead of Script Editor's.
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--notify") {
        let title = args.get(1).map(String::as_str).unwrap_or("ramster");
        let body = args.get(2).map(String::as_str).unwrap_or("");
        std::process::exit(bar::notify_once(title, body));
    }
    bar::run();
}

#[cfg(target_os = "macos")]
mod bar {
    use std::cell::RefCell;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, Bool, ProtocolObject, Sel};
    use objc2::{
        define_class, msg_send, sel, AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly,
    };
    use objc2_app_kit::{
        NSAlert, NSAlertFirstButtonReturn, NSAlertStyle, NSApplication,
        NSApplicationActivationPolicy, NSColor, NSFont, NSFontAttributeName,
        NSForegroundColorAttributeName, NSImage, NSMenu, NSMenuDelegate, NSMenuItem,
        NSMutableParagraphStyle, NSParagraphStyleAttributeName, NSStatusBar, NSStatusItem,
        NSTextAlignment, NSTextTab, NSVariableStatusItemLength,
    };
    use objc2_foundation::{
        NSArray, NSAttributedString, NSAttributedStringKey, NSDictionary, NSError,
        NSMutableAttributedString, NSObject, NSObjectProtocol, NSRunLoop, NSRunLoopCommonModes,
        NSString, NSTimer,
    };
    use objc2_service_management::{SMAppService, SMAppServiceStatus};
    use objc2_user_notifications::{
        UNAuthorizationOptions, UNAuthorizationStatus, UNMutableNotificationContent,
        UNNotification, UNNotificationPresentationOptions, UNNotificationRequest,
        UNNotificationResponse, UNNotificationSettings, UNUserNotificationCenter,
        UNUserNotificationCenterDelegate,
    };

    use ramster::analyze::rules::{Finding, CONFIRM, INFO, SAFE};
    use ramster::analyze::{act, agents, habits, report};
    use ramster::config::Config;
    use ramster::util::{fmt_gb, fmt_mb, fmt_minutes, now_unix, run as run_cmd};
    use ramster::{clean, daemon, history, mcp, probe};

    const TAB_STOP: f64 = 300.0;
    const TOP_APPS: usize = 6;
    /// Safe memory items listed under "Free … now".
    const SAFE_SHOWN: usize = 4;
    /// The disk is checked again when the menu opens and the last check is older.
    const DISK_STALE: Duration = Duration::from_secs(3600);
    /// A "✓ Freed …" result stays in the menu this long.
    const RESULT_SHOWN: Duration = Duration::from_secs(15 * 60);
    /// Notification permission, as last asked (NOTIF_*).
    const NOTIF_UNKNOWN: u8 = 0;
    const NOTIF_ON: u8 = 1;
    const NOTIF_OFF: u8 = 2;

    /// Last disk cleanup scan, shown in the "Clean disk" submenu.
    struct DiskScan {
        at: Instant,
        items: Vec<clean::Item>,
    }

    #[derive(Default)]
    struct State {
        baseline: Option<(Vec<probe::Proc>, Instant)>,
        findings: Vec<Finding>,
    }

    pub struct Ivars {
        item: RefCell<Option<Retained<NSStatusItem>>>,
        state: RefCell<State>,
        busy: Arc<AtomicBool>,
        /// Result of the last free/clean, shown at the top of the menu for a while.
        last_msg: Arc<Mutex<Option<(String, Instant)>>>,
        scanning: Arc<AtomicBool>,
        disk_scan: Arc<Mutex<Option<DiskScan>>>,
        /// The menu is showing (a notification click must not toggle it shut).
        menu_open: std::cell::Cell<bool>,
        /// Set by background work when it finishes; an open menu then rebuilds.
        dirty: Arc<AtomicBool>,
        /// Checks `dirty` while the menu is open.
        live: RefCell<Option<Retained<NSTimer>>>,
        notif: Arc<AtomicU8>,
    }

    define_class!(
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[name = "RamsterBar"]
        #[ivars = Ivars]
        pub struct Bar;

        impl Bar {
            #[unsafe(method(tick:))]
            fn tick(&self, _timer: &NSTimer) {
                self.refresh_title();
            }

            #[unsafe(method(freeSafe:))]
            fn free_safe(&self, _sender: &NSMenuItem) {
                self.spawn_free(vec!["safe".into()], "safe items".into());
            }

            #[unsafe(method(freeOne:))]
            fn free_one(&self, sender: &NSMenuItem) {
                let f = {
                    let st = self.ivars().state.borrow();
                    match st.findings.get(sender.tag() as usize) {
                        Some(f) => f.clone(),
                        None => return,
                    }
                };
                if f.safety == CONFIRM && !self.confirm(&f) {
                    return;
                }
                self.spawn_free(vec![f.id.clone()], f.title.clone());
            }

            #[unsafe(method(scanDisk:))]
            fn scan_disk(&self, _sender: &NSMenuItem) {
                self.spawn_scan();
            }

            #[unsafe(method(cleanSafe:))]
            fn clean_safe(&self, _sender: &NSMenuItem) {
                if self.confirm_clean_safe() {
                    self.spawn_clean(vec!["safe".into()], "safe items".into(), false);
                }
            }

            #[unsafe(method(openNotificationSettings:))]
            fn open_notification_settings(&self, _sender: &NSMenuItem) {
                if self.ivars().notif.load(Ordering::Relaxed) == NOTIF_UNKNOWN {
                    request_authorization();
                } else {
                    let _ = run_cmd(
                        Duration::from_secs(5),
                        "/usr/bin/open",
                        &["x-apple.systempreferences:com.apple.Notifications-Settings.extension?id=dev.ramster.bar"],
                    );
                }
            }

            #[unsafe(method(liveTick:))]
            fn live_tick(&self, _timer: &NSTimer) {
                if self.ivars().dirty.swap(false, Ordering::SeqCst) {
                    let menu = self
                        .ivars()
                        .item
                        .borrow()
                        .as_ref()
                        .and_then(|i| i.menu(self.mtm()));
                    if let Some(menu) = menu {
                        self.rebuild(&menu);
                    }
                }
            }

            #[unsafe(method(cleanOne:))]
            fn clean_one(&self, sender: &NSMenuItem) {
                let it = {
                    let g = self.ivars().disk_scan.lock();
                    match g.ok().and_then(|g| g.as_ref().and_then(|d| d.items.get(sender.tag() as usize).cloned())) {
                        Some(it) => it,
                        None => return,
                    }
                };
                let confirmed = it.safety == CONFIRM;
                if confirmed && !self.confirm_clean(&it) {
                    return;
                }
                self.spawn_clean(vec![it.id.clone()], it.title.clone(), confirmed);
            }

            #[unsafe(method(showReport:))]
            fn show_report(&self, _sender: &NSMenuItem) {
                self.report_alert();
            }

            #[unsafe(method(toggleSampler:))]
            fn toggle_sampler(&self, _sender: &NSMenuItem) {
                self.toggle_agent();
            }

            #[unsafe(method(toggleLoginItem:))]
            fn toggle_login_item(&self, _sender: &NSMenuItem) {
                self.toggle_login();
            }

            #[unsafe(method(openMenu:))]
            fn open_menu(&self, _timer: &NSTimer) {
                // Self-test (RAMSTER_BAR_SELFTEST=n): open the menu, close it 3 s
                // later from a common-modes timer, repeat n times.
                let close = unsafe {
                    NSTimer::timerWithTimeInterval_target_selector_userInfo_repeats(3.0, self.target(), sel!(closeMenu:), None, false)
                };
                unsafe { NSRunLoop::currentRunLoop().addTimer_forMode(&close, NSRunLoopCommonModes) };
                if let Some(item) = self.ivars().item.borrow().as_ref() {
                    if let Some(button) = item.button(self.mtm()) {
                        unsafe { button.performClick(None) };
                    }
                }
            }

            #[unsafe(method(closeMenu:))]
            fn close_menu(&self, _timer: &NSTimer) {
                if let Some(item) = self.ivars().item.borrow().as_ref() {
                    if let Some(menu) = item.menu(self.mtm()) {
                        menu.cancelTracking();
                    }
                }
                let left: u32 = std::env::var("RAMSTER_BAR_SELFTEST").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
                if left > 1 {
                    std::env::set_var("RAMSTER_BAR_SELFTEST", (left - 1).to_string());
                    unsafe {
                        NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(1.0, self.target(), sel!(openMenu:), None, false)
                    };
                } else {
                    std::env::remove_var("RAMSTER_BAR_SELFTEST");
                }
            }

            #[unsafe(method(quit:))]
            fn quit(&self, _sender: &NSMenuItem) {
                NSApplication::sharedApplication(self.mtm()).terminate(None);
            }
        }

        unsafe impl NSObjectProtocol for Bar {}

        unsafe impl NSMenuDelegate for Bar {
            #[unsafe(method(menuNeedsUpdate:))]
            fn menu_needs_update(&self, menu: &NSMenu) {
                self.rebuild(menu);
            }

            #[unsafe(method(menuWillOpen:))]
            fn menu_will_open(&self, _menu: &NSMenu) {
                self.ivars().menu_open.set(true);
                // While open, pick up finished disk checks and results right away.
                let t = unsafe {
                    NSTimer::timerWithTimeInterval_target_selector_userInfo_repeats(
                        0.5, self.target(), sel!(liveTick:), None, true,
                    )
                };
                unsafe { NSRunLoop::currentRunLoop().addTimer_forMode(&t, NSRunLoopCommonModes) };
                *self.ivars().live.borrow_mut() = Some(t);
            }

            #[unsafe(method(menuDidClose:))]
            fn menu_did_close(&self, _menu: &NSMenu) {
                self.ivars().menu_open.set(false);
                if let Some(t) = self.ivars().live.borrow_mut().take() {
                    t.invalidate();
                }
            }
        }
    );

    thread_local! {
        /// The menu bar app, for the notification delegate (main thread only).
        static BAR: RefCell<Option<Retained<Bar>>> = const { RefCell::new(None) };
        /// UNUserNotificationCenter holds its delegate weakly.
        static DELEGATE: RefCell<Option<Retained<NotifyDelegate>>> = const { RefCell::new(None) };
    }

    define_class!(
        /// Shows banners even while the menu is open, and opens the menu when
        /// a notification is clicked. The system may call it off the main thread.
        #[unsafe(super(NSObject))]
        #[name = "RamsterNotifyDelegate"]
        pub struct NotifyDelegate;

        impl NotifyDelegate {
            #[unsafe(method(showMenu))]
            fn show_menu_main(&self) {
                BAR.with(|b| {
                    if let Some(bar) = b.borrow().as_ref() {
                        bar.show_menu();
                    }
                });
            }
        }

        unsafe impl NSObjectProtocol for NotifyDelegate {}

        unsafe impl UNUserNotificationCenterDelegate for NotifyDelegate {
            #[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
            fn will_present(
                &self,
                _center: &UNUserNotificationCenter,
                _n: &UNNotification,
                done: &block2::DynBlock<dyn Fn(UNNotificationPresentationOptions)>,
            ) {
                done.call((UNNotificationPresentationOptions::Banner
                    | UNNotificationPresentationOptions::List,));
            }

            #[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
            fn did_receive(
                &self,
                _center: &UNUserNotificationCenter,
                _r: &UNNotificationResponse,
                done: &block2::DynBlock<dyn Fn()>,
            ) {
                done.call(());
                unsafe {
                    let _: () = msg_send![
                        self,
                        performSelectorOnMainThread: sel!(showMenu),
                        withObject: None::<&AnyObject>,
                        waitUntilDone: false
                    ];
                }
            }
        }
    );

    impl NotifyDelegate {
        fn new() -> Retained<Self> {
            let this = Self::alloc().set_ivars(());
            unsafe { msg_send![super(this), init] }
        }
    }

    // ---- helpers ------------------------------------------------------------

    fn ns(s: &str) -> Retained<NSString> {
        NSString::from_str(s)
    }

    fn item(
        mtm: MainThreadMarker,
        title: &str,
        action: Option<Sel>,
        key: &str,
    ) -> Retained<NSMenuItem> {
        unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &ns(title),
                action,
                &ns(key),
            )
        }
    }

    /// "left<TAB>right" with a right-aligned tab stop so sizes line up.
    fn styled(
        text: &str,
        color: Option<&NSColor>,
        bold: bool,
        size: f64,
    ) -> Retained<NSAttributedString> {
        let style = NSMutableParagraphStyle::new();
        let tab = unsafe {
            NSTextTab::initWithTextAlignment_location_options(
                NSTextTab::alloc(),
                NSTextAlignment::Right,
                TAB_STOP,
                &NSDictionary::new(),
            )
        };
        style.setTabStops(Some(&NSArray::from_retained_slice(&[tab])));
        let font = if bold {
            NSFont::boldSystemFontOfSize(size)
        } else {
            NSFont::menuFontOfSize(size)
        };
        let mut keys: Vec<&NSAttributedStringKey> =
            unsafe { vec![NSParagraphStyleAttributeName, NSFontAttributeName] };
        let mut vals: Vec<&AnyObject> = vec![&style, &font];
        if let Some(c) = color {
            keys.push(unsafe { NSForegroundColorAttributeName });
            vals.push(c);
        }
        let attrs = NSDictionary::from_slices(&keys, &vals);
        unsafe {
            NSAttributedString::initWithString_attributes(
                NSAttributedString::alloc(),
                &ns(text),
                Some(&attrs),
            )
        }
    }

    fn row(
        mtm: MainThreadMarker,
        left: &str,
        right: &str,
        color: Option<&NSColor>,
    ) -> Retained<NSMenuItem> {
        let it = item(mtm, left, None, "");
        it.setAttributedTitle(Some(&styled(
            &format!("{left}\t{right}"),
            color,
            false,
            0.0,
        )));
        it
    }

    /// Several differently colored pieces on one line (each like `styled`), so
    /// color can mark a dot or a tag while the text stays readable.
    fn parts(pieces: &[(&str, Option<&NSColor>, bool)], size: f64) -> Retained<NSAttributedString> {
        let out = NSMutableAttributedString::new();
        for (text, color, bold) in pieces {
            out.appendAttributedString(&styled(text, *color, *bold, size));
        }
        Retained::into_super(out)
    }

    /// A disabled one-line note in a smaller font.
    fn small(mtm: MainThreadMarker, text: &str, color: &NSColor) -> Retained<NSMenuItem> {
        let it = item(mtm, "", None, "");
        it.setAttributedTitle(Some(&styled(text, Some(color), false, 12.0)));
        it.setEnabled(false);
        it
    }

    struct Status {
        title: String,
        detail: Vec<String>,
        level: u8, // 0 fine, 1 warning, 2 critical
    }

    impl Status {
        fn color(&self) -> Retained<NSColor> {
            match self.level {
                2 => NSColor::systemRedColor(),
                1 => NSColor::systemOrangeColor(),
                _ => NSColor::systemGreenColor(),
            }
        }
    }

    /// The menu's first line, in plain words, and what it means.
    fn status_text(m: &probe::Mem, disk: Option<&clean::Disk>) -> Status {
        let low_disk = disk.filter(|d| d.low);
        let (mut title, mut detail, mut level) = match m.pressure {
            p if p >= 4 => (
                "Memory is very low".to_string(),
                vec![
                    "Your Mac is moving memory to disk and will feel slow.".to_string(),
                    "Free some memory below.".to_string(),
                ],
                2,
            ),
            p if p >= 2 => (
                "Memory is tight".to_string(),
                vec![
                    format!("macOS is squeezing {} to make room.", fmt_gb(m.compressed)),
                    "That costs speed; freeing memory below helps.".to_string(),
                ],
                1,
            ),
            _ => ("Your Mac is in good shape".to_string(), Vec::new(), 0),
        };
        if let Some(d) = low_disk {
            let line = format!(
                "Only {} of disk left; macOS needs room to swap.",
                fmt_mb(d.free_mb)
            );
            if level == 0 {
                title = "Disk is almost full".into();
                detail = vec![line, "Free up disk space below.".into()];
                level = 1;
            } else {
                title += ", disk almost full";
                detail.insert(1, line);
            }
        }
        Status {
            title,
            detail,
            level,
        }
    }

    /// "Gradle daemon 9.8.2 · up 35m" so identical titles are distinguishable.
    fn with_age(f: &Finding) -> String {
        match f.detail.split(", ").find_map(|p| p.strip_prefix("up ")) {
            Some(age) => format!("{} · up {age}", f.title),
            None => f.title.clone(),
        }
    }

    /// Short imperative label for a confirm item.
    fn verb(f: &Finding) -> String {
        match f.rule.as_str() {
            "docker" => "Stop Docker Desktop".into(),
            "ios-simulator" => "Shut down iOS Simulators".into(),
            "idle-app" => format!("Quit {}", f.title.trim_end_matches(" is idle")),
            _ => format!("Stop {}", with_age(f)),
        }
    }

    fn clean_tip(c: &clean::Item) -> String {
        let mut t = c.detail.clone();
        if !c.action.is_empty() {
            t += &format!("\nAction: {}", c.action);
        }
        if !c.tip.is_empty() {
            t += &format!("\n\n{}", c.tip);
        }
        t.trim().to_string()
    }

    fn pressure_color(level: i32) -> Option<Retained<NSColor>> {
        match level {
            l if l >= 4 => Some(NSColor::systemRedColor()),
            l if l >= 2 => Some(NSColor::systemOrangeColor()),
            _ => None,
        }
    }

    /// The result of something you started from the menu (off the main thread).
    /// As a ramster notification when they're allowed; otherwise only in the
    /// menu ("✓ …" at the top). No Script Editor banner for your own clicks.
    fn notify_result(title: &str, body: &str) {
        if in_app_bundle() && authorized() == Some(true) && post(title, body) {
            return;
        }
        if !in_app_bundle() {
            applescript_notify(title, body); // dev build without a bundle
        }
    }

    fn applescript_notify(title: &str, body: &str) {
        let q = |s: &str| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""));
        let script = format!(
            "display notification {} with title {}",
            q(body),
            q(&format!("ramster: {title}"))
        );
        let _ = run_cmd(Duration::from_secs(10), "osascript", &["-e", &script]);
    }

    /// Hand one notification to the system; true once it accepted it.
    fn post(title: &str, body: &str) -> bool {
        let content = UNMutableNotificationContent::new();
        content.setTitle(&ns(title));
        content.setBody(&ns(body));
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let req = UNNotificationRequest::requestWithIdentifier_content_trigger(
            &ns(&format!("ramster-{nanos}")),
            &content,
            None,
        );
        let (tx, rx) = std::sync::mpsc::channel();
        let block = block2::RcBlock::new(move |err: *mut NSError| {
            let _ = tx.send(err.is_null());
        });
        UNUserNotificationCenter::currentNotificationCenter()
            .addNotificationRequest_withCompletionHandler(&req, Some(&block));
        rx.recv_timeout(Duration::from_secs(5)).unwrap_or(false)
    }

    /// Are notifications allowed? None: not decided yet (or no answer in time).
    /// Asked each time, so turning them on or off in System Settings counts.
    fn authorized() -> Option<bool> {
        let (tx, rx) = std::sync::mpsc::channel();
        let block =
            block2::RcBlock::new(move |settings: std::ptr::NonNull<UNNotificationSettings>| {
                let status = unsafe { settings.as_ref() }.authorizationStatus();
                let _ = tx.send(status);
            });
        UNUserNotificationCenter::currentNotificationCenter()
            .getNotificationSettingsWithCompletionHandler(&block);
        match rx.recv_timeout(Duration::from_secs(3)).ok()? {
            UNAuthorizationStatus::NotDetermined => None,
            UNAuthorizationStatus::Denied => Some(false),
            _ => Some(true), // authorized, provisional, ephemeral
        }
    }

    /// Ask for permission to show notifications (macOS shows the prompt once
    /// and remembers the answer).
    fn request_authorization() {
        let block = block2::RcBlock::new(|_granted: Bool, _err: *mut NSError| {});
        UNUserNotificationCenter::currentNotificationCenter()
            .requestAuthorizationWithOptions_completionHandler(
                UNAuthorizationOptions::Alert | UNAuthorizationOptions::Sound,
                &block,
            );
    }

    /// `--notify` mode, for the daemon: post one notification as ramster.app.
    /// Exit status 0 only when the system accepted it; the daemon falls back to
    /// AppleScript otherwise. While permission is undecided it asks for it and
    /// reports failure right away rather than keep the daemon waiting.
    pub fn notify_once(title: &str, body: &str) -> i32 {
        if !in_app_bundle() {
            eprintln!("ramster-bar --notify only works inside ramster.app");
            return 3;
        }
        match authorized() {
            Some(true) if post(title, body) => 0,
            Some(true) => 1,
            Some(false) => 2,
            None => {
                request_authorization();
                std::thread::sleep(Duration::from_millis(500)); // let the request reach the system
                4
            }
        }
    }

    /// The CLI binary that should run as the launchd daemon: our sibling in the
    /// app bundle / build dir, else whatever `ramster` is on PATH.
    fn cli_path() -> Option<PathBuf> {
        let sibling = std::env::current_exe().ok()?.with_file_name("ramster");
        if sibling.is_file() {
            return Some(sibling);
        }
        ramster::util::which("ramster", &[]).map(PathBuf::from)
    }

    /// SMAppService.mainAppService only works from an app bundle
    /// (`ramster.app/Contents/MacOS/ramster-bar`), not from target/release.
    fn in_app_bundle() -> bool {
        let Some(exe) = std::env::current_exe()
            .ok()
            .and_then(|p| p.canonicalize().ok())
        else {
            return false;
        };
        let contents = exe.parent().and_then(|m| {
            (m.file_name()? == "MacOS")
                .then_some(m.parent()?)
                .filter(|c| c.file_name().is_some_and(|n| n == "Contents"))
        });
        contents.is_some_and(|c| {
            c.join("Info.plist").is_file()
                && c.parent()
                    .and_then(|a| a.extension())
                    .is_some_and(|x| x == "app")
        })
    }

    /// Launch-at-login status, or None when not running from an app bundle.
    fn login_status() -> Option<SMAppServiceStatus> {
        in_app_bundle().then(|| unsafe { SMAppService::mainAppService().status() })
    }

    impl Bar {
        fn new(mtm: MainThreadMarker) -> Retained<Self> {
            let this = Self::alloc(mtm).set_ivars(Ivars {
                item: RefCell::new(None),
                state: RefCell::new(State::default()),
                busy: Arc::new(AtomicBool::new(false)),
                last_msg: Arc::new(Mutex::new(None)),
                scanning: Arc::new(AtomicBool::new(false)),
                disk_scan: Arc::new(Mutex::new(None)),
                menu_open: std::cell::Cell::new(false),
                dirty: Arc::new(AtomicBool::new(false)),
                live: RefCell::new(None),
                notif: Arc::new(AtomicU8::new(NOTIF_UNKNOWN)),
            });
            unsafe { msg_send![super(this), init] }
        }

        fn target(&self) -> &AnyObject {
            self.as_ref()
        }

        /// Open the status item's menu (after a notification was clicked);
        /// left alone when it is already open.
        fn show_menu(&self) {
            if self.ivars().menu_open.get() {
                return;
            }
            if let Some(item) = self.ivars().item.borrow().as_ref() {
                if let Some(button) = item.button(self.mtm()) {
                    unsafe { button.performClick(None) };
                }
            }
        }

        fn action_item(&self, title: &str, action: Sel, key: &str) -> Retained<NSMenuItem> {
            let it = item(self.mtm(), title, Some(action), key);
            unsafe { it.setTarget(Some(self.target())) };
            it
        }

        /// Cheap: one host_statistics64 call.
        fn refresh_title(&self) {
            let Ok(m) = probe::memory() else { return };
            let guard = self.ivars().item.borrow();
            let Some(status) = guard.as_ref() else { return };
            let Some(button) = status.button(self.mtm()) else {
                return;
            };
            let busy = self.ivars().busy.load(Ordering::Relaxed);
            let text = format!(
                " {:.0}G{}",
                m.used as f64 / (1u64 << 30) as f64,
                if busy { "…" } else { "" }
            );
            let color = pressure_color(m.pressure);
            let font = NSFont::monospacedDigitSystemFontOfSize_weight(12.0, 0.0);
            let mut keys: Vec<&NSAttributedStringKey> = unsafe { vec![NSFontAttributeName] };
            let mut vals: Vec<&AnyObject> = vec![&font];
            if let Some(c) = &color {
                keys.push(unsafe { NSForegroundColorAttributeName });
                vals.push(c);
            }
            let attrs = NSDictionary::from_slices(&keys, &vals);
            let title = unsafe {
                NSAttributedString::initWithString_attributes(
                    NSAttributedString::alloc(),
                    &ns(&text),
                    Some(&attrs),
                )
            };
            button.setAttributedTitle(&title);
            button.setToolTip(Some(&ns(&format!(
                "ramster · {} of {} used · {} compressed · pressure {}",
                fmt_gb(m.used),
                fmt_gb(m.total),
                fmt_gb(m.compressed),
                probe::pressure_name(m.pressure)
            ))));
        }

        fn rebuild(&self, menu: &NSMenu) {
            let mtm = self.mtm();
            menu.removeAllItems();
            let started = Instant::now();
            let cfg = Config::load();
            let mut st = self.ivars().state.borrow_mut();
            let result = {
                let base = st.baseline.as_ref().map(|(p, t)| (p.as_slice(), *t));
                mcp::findings_since(&cfg, base)
            };
            let (snap, fs) = match result {
                Ok(v) => v,
                Err(e) => {
                    menu.addItem(&item(mtm, &format!("ramster: {e}"), None, ""));
                    return;
                }
            };
            st.baseline = Some((daemon::slim(&snap.procs), Instant::now()));
            let m = &snap.mem;
            let sub = NSColor::secondaryLabelColor();
            let disk = clean::disk(&cfg);
            let busy = self.ivars().busy.load(Ordering::Relaxed);
            self.refresh_notif();
            // Check the disk in the background when the last check is old;
            // the open menu updates when it's done.
            let stale = self
                .ivars()
                .disk_scan
                .lock()
                .map(|g| g.as_ref().is_none_or(|d| d.at.elapsed() > DISK_STALE))
                .unwrap_or(false);
            if stale && !busy {
                self.spawn_scan();
            }

            // ---- Status: one sentence, then what it means.
            let st_line = status_text(m, disk.as_ref());
            let head = item(mtm, "", None, "");
            head.setAttributedTitle(Some(&parts(
                &[
                    ("● ", Some(&st_line.color()), true),
                    (&st_line.title, None, true),
                ],
                14.0,
            )));
            menu.addItem(&head);
            for line in &st_line.detail {
                menu.addItem(&small(mtm, line, &sub));
            }
            let facts = small(
                mtm,
                &format!(
                    "Memory {} of {} used{}",
                    fmt_gb(m.used),
                    fmt_gb(m.total),
                    disk.as_ref()
                        .map(|d| format!(" · Disk {} free", fmt_mb(d.free_mb)))
                        .unwrap_or_default()
                ),
                &sub,
            );
            facts.setToolTip(Some(&ns(&format!(
                "Compressed: {} (memory macOS squeezed to make room; costs speed)\nSwap: {} (memory moved to disk; slow)\nAvailable without slowing down: {}",
                fmt_gb(m.compressed),
                fmt_gb(m.swap_used),
                fmt_mb(mcp::headroom_mb(&snap).max(0) as u64)
            ))));
            menu.addItem(&facts);
            if busy {
                menu.addItem(&small(mtm, "Working on it…", &sub));
            } else if let Some((msg, at)) =
                self.ivars().last_msg.lock().ok().and_then(|g| g.clone())
            {
                if at.elapsed() < RESULT_SHOWN {
                    menu.addItem(&small(
                        mtm,
                        &format!("✓ {msg}"),
                        &NSColor::systemGreenColor(),
                    ));
                }
            }

            // ---- Free up memory.
            let safe: Vec<(usize, &Finding)> = fs
                .iter()
                .enumerate()
                .filter(|(_, f)| f.safety == SAFE && f.actionable())
                .collect();
            let confirm: Vec<(usize, &Finding)> = fs
                .iter()
                .enumerate()
                .filter(|(_, f)| f.safety == CONFIRM && f.actionable())
                .collect();
            let tips: Vec<&Finding> = fs
                .iter()
                .filter(|f| f.safety == INFO || !f.actionable())
                .collect();
            menu.addItem(&NSMenuItem::separatorItem(mtm));
            menu.addItem(&NSMenuItem::sectionHeaderWithTitle(
                &ns("Free up memory"),
                mtm,
            ));
            if safe.is_empty() && confirm.is_empty() {
                menu.addItem(&small(mtm, "Nothing to free right now", &sub));
            }
            if !safe.is_empty() {
                let total: u64 = safe.iter().map(|(_, f)| f.frees_mb).sum();
                let it = self.action_item("", sel!(freeSafe:), "f");
                it.setAttributedTitle(Some(&parts(
                    &[
                        (&format!("Free {} now", fmt_mb(total)), None, true),
                        ("\tsafe", Some(&NSColor::systemGreenColor()), true),
                    ],
                    0.0,
                )));
                it.setEnabled(!busy);
                it.setToolTip(Some(&ns("Stops things nobody is using that start again by themselves when needed: idle build daemons, leftover AI agent helpers and the like. Nothing is lost.")));
                menu.addItem(&it);
                for (i, f) in safe.iter().take(SAFE_SHOWN) {
                    let r = self.action_item("", sel!(freeOne:), "");
                    r.setAttributedTitle(Some(&styled(
                        &format!("{}\t{}", with_age(f), fmt_mb(f.frees_mb)),
                        Some(&sub),
                        false,
                        0.0,
                    )));
                    r.setIndentationLevel(1);
                    r.setTag(*i as isize);
                    r.setEnabled(!busy);
                    r.setToolTip(Some(&ns(&format!("{}\n{}", f.detail, f.action))));
                    menu.addItem(&r);
                }
                if safe.len() > SAFE_SHOWN {
                    let more = small(mtm, &format!("and {} more", safe.len() - SAFE_SHOWN), &sub);
                    more.setIndentationLevel(1);
                    menu.addItem(&more);
                }
            }
            if !confirm.is_empty() {
                let hint = small(mtm, "Might be in use, so ramster asks first:", &sub);
                menu.addItem(&hint);
                for (i, f) in &confirm {
                    let r = self.action_item("", sel!(freeOne:), "");
                    r.setAttributedTitle(Some(&styled(
                        &format!("{}…\t{}", verb(f), fmt_mb(f.frees_mb)),
                        None,
                        false,
                        0.0,
                    )));
                    r.setTag(*i as isize);
                    r.setEnabled(!busy);
                    let mut tip = format!("{}\nAction: {}", f.detail, f.action);
                    if !f.tip.is_empty() {
                        tip += &format!("\n\nTip: {}", f.tip);
                    }
                    r.setToolTip(Some(&ns(&tip)));
                    menu.addItem(&r);
                }
            }

            // ---- Free up disk space.
            self.add_disk(menu, disk.is_some_and(|d| d.low));

            // ---- What's using memory.
            menu.addItem(&NSMenuItem::separatorItem(mtm));
            menu.addItem(&NSMenuItem::sectionHeaderWithTitle(
                &ns("What's using memory"),
                mtm,
            ));
            let a = agents::account(&snap, None);
            for g in snap
                .groups
                .iter()
                // The sessions row below covers it, per session.
                .filter(|g| a.sessions.is_empty() || g.name != "AI agents")
                .take(TOP_APPS)
            {
                menu.addItem(&row(mtm, &g.name, &fmt_mb(g.mb), None));
            }
            self.add_agents(menu, &a);

            // ---- Tips, report, settings.
            menu.addItem(&NSMenuItem::separatorItem(mtm));
            if !tips.is_empty() {
                let adv = item(mtm, &format!("Tips ({})", tips.len()), None, "");
                let submenu = NSMenu::new(mtm);
                submenu.setAutoenablesItems(false);
                for f in &tips {
                    let r = item(mtm, &f.title, None, "");
                    r.setEnabled(true);
                    submenu.addItem(&r);
                    if !f.tip.is_empty() {
                        r.setToolTip(Some(&ns(&f.tip)));
                        let tip = small(mtm, &format!("→ {}", f.tip), &sub);
                        tip.setIndentationLevel(1);
                        submenu.addItem(&tip);
                    }
                }
                adv.setSubmenu(Some(&submenu));
                menu.addItem(&adv);
            }
            menu.addItem(&self.action_item("Usage report…", sel!(showReport:), "r"));
            let status = self.add_settings(menu);
            menu.addItem(&NSMenuItem::separatorItem(mtm));
            menu.addItem(&self.action_item("Quit ramster", sel!(quit:), "q"));

            if std::env::var_os("RAMSTER_BAR_DEBUG").is_some() {
                eprintln!(
                    "menu rebuilt in {} ms: {} groups, {} findings, launch at login: {}",
                    started.elapsed().as_millis(),
                    snap.groups.len(),
                    fs.len(),
                    status.map_or("n/a (not bundled)".into(), |s| format!("{}", s.0))
                );
            }
            st.findings = fs;
            drop(st);
            self.refresh_title();
        }

        /// Notifications (only when off), then a Settings submenu.
        fn add_settings(&self, menu: &NSMenu) -> Option<SMAppServiceStatus> {
            let mtm = self.mtm();
            let bundled = in_app_bundle();
            let notif = self.ivars().notif.load(Ordering::Relaxed);
            if bundled && notif != NOTIF_ON {
                let it = self.action_item("", sel!(openNotificationSettings:), "");
                it.setAttributedTitle(Some(&parts(
                    &[
                        ("● ", Some(&NSColor::systemOrangeColor()), false),
                        (
                            if notif == NOTIF_OFF {
                                "Turn on notifications…"
                            } else {
                                "Allow notifications…"
                            },
                            None,
                            false,
                        ),
                    ],
                    0.0,
                )));
                it.setToolTip(Some(&ns("ramster warns you when memory or disk runs low. With notifications off for ramster, those warnings come from Script Editor instead.")));
                menu.addItem(&it);
            }
            let head = item(mtm, "Settings", None, "");
            let submenu = NSMenu::new(mtm);
            submenu.setAutoenablesItems(false);
            let sampler = self.action_item("Learn when apps sit idle", sel!(toggleSampler:), "");
            sampler.setState(if daemon::agent_installed() { 1 } else { 0 });
            sampler.setToolTip(Some(&ns("Checks memory once a minute in the background (about 5 MB). Powers the usage report, low memory and disk warnings, and reminders like \"the emulator is usually idle by now\".")));
            submenu.addItem(&sampler);
            let login = self.action_item("Open at login", sel!(toggleLoginItem:), "");
            let status = login_status();
            match status {
                None => {
                    login.setEnabled(false);
                    login.setToolTip(Some(&ns("Only available when ramster runs from ramster.app (make app), not from a bare binary.")));
                }
                Some(s) if s == SMAppServiceStatus::Enabled => login.setState(1),
                Some(s) if s == SMAppServiceStatus::RequiresApproval => {
                    login.setState(-1); // mixed
                    login.setToolTip(Some(&ns(
                        "Waiting for your approval in System Settings › General › Login Items.",
                    )));
                }
                Some(_) => login.setState(0),
            }
            submenu.addItem(&login);
            if bundled {
                let n = self.action_item(
                    match notif {
                        NOTIF_ON => "Notifications: on",
                        NOTIF_OFF => "Notifications: off",
                        _ => "Notifications: not set up",
                    },
                    sel!(openNotificationSettings:),
                    "",
                );
                n.setToolTip(Some(&ns(
                    "Opens System Settings › Notifications › ramster.",
                )));
                submenu.addItem(&n);
            }
            head.setSubmenu(Some(&submenu));
            menu.addItem(&head);
            status
        }

        /// Ask macOS whether notifications are allowed; the answer lands in
        /// `notif` for the next rebuild (and marks the menu dirty if it changed).
        fn refresh_notif(&self) {
            if !in_app_bundle() {
                return;
            }
            let flag = self.ivars().notif.clone();
            let dirty = self.ivars().dirty.clone();
            let block =
                block2::RcBlock::new(move |settings: std::ptr::NonNull<UNNotificationSettings>| {
                    let v = match unsafe { settings.as_ref() }.authorizationStatus() {
                        UNAuthorizationStatus::NotDetermined => NOTIF_UNKNOWN,
                        UNAuthorizationStatus::Denied => NOTIF_OFF,
                        _ => NOTIF_ON,
                    };
                    if flag.swap(v, Ordering::SeqCst) != v {
                        dirty.store(true, Ordering::SeqCst);
                    }
                });
            UNUserNotificationCenter::currentNotificationCenter()
                .getNotificationSettingsWithCompletionHandler(&block);
        }

        /// "AI agent sessions (n) · size" with a submenu: each session with what
        /// it started. A few syscalls per session (its working directory).
        fn add_agents(&self, menu: &NSMenu, a: &agents::Accounting) {
            const SHOWN: usize = 15;
            let mtm = self.mtm();
            if a.sessions.is_empty() {
                return;
            }
            let sub = NSColor::secondaryLabelColor();
            let head = row(
                mtm,
                &format!("AI agent sessions ({})", a.sessions.len()),
                &fmt_mb(a.total_mb),
                None,
            );
            let submenu = NSMenu::new(mtm);
            submenu.setAutoenablesItems(false);
            for x in a.sessions.iter().take(SHOWN) {
                let r = row(
                    mtm,
                    &format!("{} · {}", x.workspace, x.agent),
                    &fmt_mb(x.mb),
                    None,
                );
                r.setEnabled(true);
                let mut tip = format!(
                    "{} · up {} · {} processes · pid {}",
                    x.cwd,
                    fmt_minutes(x.age_minutes as f64),
                    x.procs,
                    x.pid
                );
                for p in &x.parts {
                    tip += &format!("\n{}  {}", p.name, fmt_mb(p.mb));
                }
                r.setToolTip(Some(&ns(&tip)));
                submenu.addItem(&r);
                let parts: Vec<String> = x
                    .parts
                    .iter()
                    .take(2)
                    .map(|p| format!("{} {}", p.name, fmt_mb(p.mb)))
                    .collect();
                if !parts.is_empty() {
                    let d = row(mtm, &parts.join(", "), "", Some(&sub));
                    d.setIndentationLevel(1);
                    d.setEnabled(false);
                    submenu.addItem(&d);
                }
            }
            if a.sessions.len() > SHOWN {
                let more = row(
                    mtm,
                    &format!("{} more: ramster agents", a.sessions.len() - SHOWN),
                    "",
                    Some(&sub),
                );
                more.setEnabled(false);
                submenu.addItem(&more);
            }
            // Conductor names workspaces "<repo>/<name>": a per-repository total
            // once a repository has several sessions.
            let mut repos: Vec<(&str, usize, u64)> = Vec::new();
            for w in &a.workspaces {
                let repo = w.name.split('/').next().unwrap_or(&w.name);
                match repos.iter_mut().find(|r| r.0 == repo) {
                    Some(r) => (r.1, r.2) = (r.1 + w.sessions, r.2 + w.mb),
                    None => repos.push((repo, w.sessions, w.mb)),
                }
            }
            if repos.iter().any(|r| r.1 > 1) {
                repos.sort_by(|x, y| y.2.cmp(&x.2).then(x.0.cmp(y.0)));
                submenu.addItem(&NSMenuItem::separatorItem(mtm));
                submenu.addItem(&NSMenuItem::sectionHeaderWithTitle(
                    &ns("By repository"),
                    mtm,
                ));
                for (name, n, mb) in repos {
                    let r = row(mtm, &format!("{name} ({n})"), &fmt_mb(mb), None);
                    r.setEnabled(false);
                    submenu.addItem(&r);
                }
            }
            head.setSubmenu(Some(&submenu));
            menu.addItem(&head);
        }

        /// "Free up disk space": one button for everything safe, a submenu to
        /// pick items one by one, and when the disk was last checked.
        fn add_disk(&self, menu: &NSMenu, low: bool) {
            let mtm = self.mtm();
            let sub = NSColor::secondaryLabelColor();
            menu.addItem(&NSMenuItem::separatorItem(mtm));
            menu.addItem(&NSMenuItem::sectionHeaderWithTitle(
                &ns("Free up disk space"),
                mtm,
            ));
            let guard = self.ivars().disk_scan.lock();
            let scan = guard.as_ref().ok().and_then(|g| g.as_ref());
            let scanning = self.ivars().scanning.load(Ordering::Relaxed);
            let Some(scan) = scan else {
                menu.addItem(&small(
                    mtm,
                    if scanning {
                        "Checking your disk… (a few seconds)"
                    } else {
                        "Not checked yet"
                    },
                    &sub,
                ));
                return;
            };
            let busy = self.ivars().busy.load(Ordering::Relaxed);
            let items = &scan.items;
            let safe: Vec<(usize, &clean::Item)> = items
                .iter()
                .enumerate()
                .filter(|(_, i)| i.safety == SAFE && i.actionable())
                .collect();
            let confirm: Vec<(usize, &clean::Item)> = items
                .iter()
                .enumerate()
                .filter(|(_, i)| i.safety == CONFIRM && i.actionable())
                .collect();
            let safe_mb: u64 = safe.iter().map(|(_, i)| i.frees_mb).sum();
            let more_mb: u64 = confirm.iter().map(|(_, i)| i.frees_mb).sum();
            if !safe.is_empty() {
                let it = self.action_item("", sel!(cleanSafe:), "");
                let lead = if low { "● " } else { "" };
                it.setAttributedTitle(Some(&parts(
                    &[
                        (lead, Some(&NSColor::systemOrangeColor()), true),
                        (&format!("Clean {} now…", fmt_mb(safe_mb)), None, true),
                        ("\tsafe", Some(&NSColor::systemGreenColor()), true),
                    ],
                    0.0,
                )));
                it.setEnabled(!busy);
                it.setToolTip(Some(&ns("Caches and old build data that your tools rebuild or download again when they need them. You'll see the list first.")));
                menu.addItem(&it);
            }
            if !safe.is_empty() || !confirm.is_empty() {
                let pick = row(
                    mtm,
                    "Choose what to clean",
                    &fmt_mb(safe_mb + more_mb),
                    None,
                );
                let submenu = NSMenu::new(mtm);
                submenu.setAutoenablesItems(false);
                if !safe.is_empty() {
                    submenu.addItem(&NSMenuItem::sectionHeaderWithTitle(
                        &ns("Safe: rebuilt when needed"),
                        mtm,
                    ));
                    for (i, c) in &safe {
                        let r = self.action_item("", sel!(cleanOne:), "");
                        r.setAttributedTitle(Some(&styled(
                            &format!("{}\t{}", c.title, fmt_mb(c.frees_mb)),
                            None,
                            false,
                            0.0,
                        )));
                        r.setTag(*i as isize);
                        r.setEnabled(!busy);
                        r.setToolTip(Some(&ns(&clean_tip(c))));
                        submenu.addItem(&r);
                    }
                }
                if !confirm.is_empty() {
                    if !safe.is_empty() {
                        submenu.addItem(&NSMenuItem::separatorItem(mtm));
                    }
                    submenu.addItem(&NSMenuItem::sectionHeaderWithTitle(
                        &ns("You may still want these: asks first"),
                        mtm,
                    ));
                    for (i, c) in &confirm {
                        let r = self.action_item("", sel!(cleanOne:), "");
                        r.setAttributedTitle(Some(&styled(
                            &format!("{}…\t{}", c.title, fmt_mb(c.frees_mb)),
                            None,
                            false,
                            0.0,
                        )));
                        r.setTag(*i as isize);
                        r.setEnabled(!busy);
                        r.setToolTip(Some(&ns(&clean_tip(c))));
                        submenu.addItem(&r);
                    }
                }
                submenu.addItem(&NSMenuItem::separatorItem(mtm));
                let again = self.action_item("Check again", sel!(scanDisk:), "");
                again.setEnabled(!busy && !scanning);
                submenu.addItem(&again);
                pick.setSubmenu(Some(&submenu));
                menu.addItem(&pick);
            }
            let when = if scanning {
                "checking again…".to_string()
            } else {
                format!(
                    "checked {} ago",
                    fmt_minutes(scan.at.elapsed().as_secs_f64() / 60.0)
                )
            };
            let note = if safe.is_empty() && confirm.is_empty() {
                format!("Nothing worth cleaning · {when}")
            } else if confirm.is_empty() {
                when
            } else {
                format!("{} more needs your OK · {when}", fmt_mb(more_mb))
            };
            menu.addItem(&small(mtm, &note, &sub));
        }

        /// What "Clean … now" will delete, before it does.
        fn confirm_clean_safe(&self) -> bool {
            let (total, lines) = {
                let g = self.ivars().disk_scan.lock();
                let Some(scan) = g.as_ref().ok().and_then(|g| g.as_ref()) else {
                    return false;
                };
                let safe: Vec<&clean::Item> = scan
                    .items
                    .iter()
                    .filter(|i| i.safety == SAFE && i.actionable())
                    .collect();
                let total: u64 = safe.iter().map(|i| i.frees_mb).sum();
                let mut lines: Vec<String> = safe
                    .iter()
                    .take(8)
                    .map(|i| format!("• {}  {}", i.title, fmt_mb(i.frees_mb)))
                    .collect();
                if safe.len() > 8 {
                    lines.push(format!("• and {} more", safe.len() - 8));
                }
                (total, lines)
            };
            self.alert(
                &format!("Clean {} of disk space?", fmt_mb(total)),
                &format!(
                    "{}\n\nAll of it is cache or old build data: your tools rebuild or download it again when they need it. A few builds may be slower the first time.",
                    lines.join("\n")
                ),
                &["Clean", "Cancel"],
                false,
            )
        }

        fn confirm_clean(&self, it: &clean::Item) -> bool {
            let mut text = String::new();
            if !it.detail.is_empty() {
                text += &format!("{}\n\n", it.detail);
            }
            text += &format!(
                "This will {}.\nFrees about {}.",
                it.action,
                fmt_mb(it.frees_mb)
            );
            if !it.tip.is_empty() {
                text += &format!("\n\n{}", it.tip);
            }
            self.alert(
                &format!("{}?", it.title),
                &text,
                &["Delete", "Cancel"],
                true,
            )
        }

        /// Check the disk off the main thread. No notification: an open menu
        /// updates when it's done, and the next one shows it.
        fn spawn_scan(&self) {
            if self.ivars().scanning.swap(true, Ordering::SeqCst) {
                return;
            }
            let scanning = self.ivars().scanning.clone();
            let store = self.ivars().disk_scan.clone();
            let dirty = self.ivars().dirty.clone();
            std::thread::spawn(move || {
                let sc = clean::scan(&Config::load(), &[]);
                if let Ok(mut g) = store.lock() {
                    *g = Some(DiskScan {
                        at: Instant::now(),
                        items: sc.items,
                    });
                }
                scanning.store(false, Ordering::SeqCst);
                dirty.store(true, Ordering::SeqCst);
            });
        }

        /// Scan again for just these ids (fresh checks) and delete, off the main thread.
        /// Without `confirmed`, items the fresh scan puts in the confirm tier
        /// (a cache whose tool started since) are left alone.
        fn spawn_clean(&self, ids: Vec<String>, label: String, confirmed: bool) {
            if self.ivars().busy.swap(true, Ordering::SeqCst) {
                return;
            }
            let busy = self.ivars().busy.clone();
            let last = self.ivars().last_msg.clone();
            let store = self.ivars().disk_scan.clone();
            let dirty = self.ivars().dirty.clone();
            self.refresh_title();
            std::thread::spawn(move || {
                let cfg = Config::load();
                let sc = clean::scan(&cfg, &ids);
                let chosen = clean::select(&sc.items, &ids);
                let n = chosen.len();
                let mut ok = 0;
                let mut held = 0;
                let mut done: Vec<String> = Vec::new();
                for it in chosen {
                    if it.safety == CONFIRM && !confirmed {
                        held += 1;
                        continue;
                    }
                    let r = clean::execute(it);
                    if r.ok {
                        ok += 1;
                        done.push(it.id.clone());
                    }
                }
                let freed = match (sc.disk, clean::disk(&cfg)) {
                    (Some(b), Some(a)) => a.free_mb.saturating_sub(b.free_mb),
                    _ => 0,
                };
                if let Ok(mut g) = store.lock() {
                    if let Some(d) = g.as_mut() {
                        d.items.retain(|i| !done.contains(&i.id));
                        // Show what changed tier (now "in use") under Needs your OK.
                        for fresh in sc.items.iter().filter(|i| i.safety == CONFIRM) {
                            if let Some(old) = d.items.iter_mut().find(|i| i.id == fresh.id) {
                                *old = fresh.clone();
                            }
                        }
                    }
                }
                let mut msg = if n == 0 {
                    format!("{label}: nothing to clean anymore")
                } else {
                    format!("Cleaned {} of disk ({ok} of {n})", fmt_mb(freed))
                };
                if held > 0 {
                    msg += &format!(", {held} in use right now left for later");
                }
                notify_result("Disk cleaned", &msg);
                if let Ok(mut g) = last.lock() {
                    *g = Some((msg, Instant::now()));
                }
                busy.store(false, Ordering::SeqCst);
                dirty.store(true, Ordering::SeqCst);
            });
        }

        fn alert(&self, title: &str, text: &str, buttons: &[&str], critical: bool) -> bool {
            let mtm = self.mtm();
            let app = NSApplication::sharedApplication(mtm);
            #[allow(deprecated)]
            app.activateIgnoringOtherApps(true);
            let a = NSAlert::new(mtm);
            a.setMessageText(&ns(title));
            a.setInformativeText(&ns(text));
            a.setAlertStyle(if critical {
                NSAlertStyle::Critical
            } else {
                NSAlertStyle::Informational
            });
            for b in buttons {
                a.addButtonWithTitle(&ns(b));
            }
            a.runModal() == NSAlertFirstButtonReturn
        }

        fn confirm(&self, f: &Finding) -> bool {
            let mut text = format!(
                "{}\n\nThis will {}.\nFrees about {}.",
                f.detail,
                f.action,
                fmt_mb(f.frees_mb)
            );
            if !f.tip.is_empty() {
                text += &format!("\n\nTip: {}", f.tip);
            }
            self.alert(
                &format!("{}?", f.title),
                &text,
                &["Stop it", "Cancel"],
                false,
            )
        }

        /// Re-derive fresh findings off the main thread (CPU-verified) and execute.
        fn spawn_free(&self, ids: Vec<String>, label: String) {
            if self.ivars().busy.swap(true, Ordering::SeqCst) {
                return;
            }
            let busy = self.ivars().busy.clone();
            let last = self.ivars().last_msg.clone();
            let dirty = self.ivars().dirty.clone();
            self.refresh_title();
            std::thread::spawn(move || {
                let cfg = Config::load();
                let msg = match mcp::findings(&cfg) {
                    Err(e) => format!("could not free {label}: {e}"),
                    Ok((snap, fs)) => {
                        let before = snap.mem.used;
                        let chosen = mcp::select(&fs, &ids);
                        let n = chosen.len();
                        let mut est = 0;
                        let mut ok = 0;
                        for f in chosen {
                            let r = act::execute(f, false);
                            if r.ok {
                                ok += 1;
                                est += r.estimated_freed_mb;
                            }
                        }
                        std::thread::sleep(Duration::from_secs(2));
                        let after = probe::memory().map(|m| m.used).unwrap_or(before);
                        let dropped = before.saturating_sub(after) >> 20;
                        if n == 0 {
                            format!("{label}: nothing to free anymore")
                        } else {
                            format!(
                                "Freed about {} of memory ({ok} of {n})",
                                fmt_mb(est.max(dropped))
                            )
                        }
                    }
                };
                notify_result("Memory freed", &msg);
                if let Ok(mut g) = last.lock() {
                    *g = Some((msg, Instant::now()));
                }
                busy.store(false, Ordering::SeqCst);
                dirty.store(true, Ordering::SeqCst);
            });
        }

        fn report_alert(&self) {
            let samples = history::load(now_unix() - 24 * 3600);
            if samples.is_empty() {
                let enable = self.alert(
                    "No usage history yet",
                    "Turn on \"Learn when apps sit idle\" (in Settings) so ramster checks memory once a minute in the background (about 5 MB). After a few hours the report shows what you leave open and idle.",
                    &["Turn it on", "Not now"],
                    false,
                );
                if enable && !daemon::agent_installed() {
                    self.toggle_agent();
                }
                return;
            }
            let r = report::build(&samples);
            let mut t = format!(
                "Last {:.1} h · pressure elevated {:.0}% of the time · avg compressed {:.1} GB · peak swap {:.1} GB\n",
                r.covered_hours,
                r.pressure_warning_percent + r.pressure_critical_percent,
                r.avg_compressed_gb,
                r.peak_swap_gb
            );
            if !r.forgotten.is_empty() {
                t += "\nForgotten (memory held while idle):\n";
                for u in r.forgotten.iter().take(5) {
                    t += &format!(
                        "  • {}: {} avg, idle {:.0}% ({:.1} GB·h)\n",
                        u.name,
                        fmt_mb(u.avg_mb),
                        u.idle_percent,
                        u.idle_gb_hours
                    );
                }
            }
            if r.peak_agent_sessions > 0 {
                t += &format!(
                    "\nAI agent sessions: up to {} at once using {:.1} GB",
                    r.peak_agent_sessions, r.peak_agents_gb
                );
                if let Some(a) = r.agents.first() {
                    t += &format!(
                        " · heaviest workspace {} ({} avg)",
                        a.workspace,
                        fmt_mb(a.avg_mb)
                    );
                }
                t += "\n";
            }
            let cfg = Config::load();
            let mut learned = habits::load_cached();
            learned.retain(|h| habits::allowed(h, &cfg, &[]));
            if !learned.is_empty() {
                t += "\nHabits:\n";
                for h in learned.iter().take(4) {
                    t += &format!("  • {}\n", h.text);
                }
            }
            t += "\nHeaviest:\n";
            for u in r.apps.iter().take(6) {
                t += &format!("  • {}: {} avg\n", u.name, fmt_mb(u.avg_mb));
            }
            if !r.advice.is_empty() {
                t += "\nWhat to change:\n";
                for (i, a) in r.advice.iter().enumerate() {
                    t += &format!("{}. {a}\n", i + 1);
                }
            }
            self.alert("Your memory habits", &t, &["OK"], false);
        }

        fn toggle_agent(&self) {
            let installed = daemon::agent_installed();
            let Some(cli) = cli_path() else {
                self.alert(
                    "ramster CLI not found",
                    "Install it with `make install` so the background sampler can run.",
                    &["OK"],
                    true,
                );
                return;
            };
            let sub = if installed { "uninstall" } else { "install" };
            let (ok, out) = run_cmd(
                Duration::from_secs(20),
                &cli.to_string_lossy(),
                &["agent", sub],
            );
            if !ok {
                self.alert(
                    "Could not change the background sampler",
                    &out,
                    &["OK"],
                    true,
                );
            }
        }

        fn toggle_login(&self) {
            if !in_app_bundle() {
                self.alert(
                    "Launch at login needs the app",
                    "Build it with `make app` and run ramster.app; a bare binary can't be a login item.",
                    &["OK"],
                    true,
                );
                return;
            }
            let svc = unsafe { SMAppService::mainAppService() };
            let status = unsafe { svc.status() };
            if status == SMAppServiceStatus::RequiresApproval {
                if self.alert(
                    "Approve ramster in System Settings",
                    "macOS needs your OK in System Settings › General › Login Items before ramster can start at login.",
                    &["Open System Settings", "Later"],
                    false,
                ) {
                    unsafe { SMAppService::openSystemSettingsLoginItems() };
                }
                return;
            }
            let res = if status == SMAppServiceStatus::Enabled {
                unsafe { svc.unregisterAndReturnError() }
            } else {
                unsafe { svc.registerAndReturnError() }
            };
            if let Err(e) = res {
                self.alert(
                    "Could not change launch at login",
                    &e.localizedDescription().to_string(),
                    &["OK"],
                    true,
                );
            }
        }
    }

    pub fn run() {
        let mtm = MainThreadMarker::new().expect("must run on the main thread");
        let app = NSApplication::sharedApplication(mtm);
        app.setActivationPolicy(NSApplicationActivationPolicy::Accessory); // no Dock icon

        let bar = Bar::new(mtm);
        let status =
            NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
        if let Some(button) = status.button(mtm) {
            if let Some(img) = NSImage::imageWithSystemSymbolName_accessibilityDescription(
                &ns("memorychip"),
                Some(&ns("ramster")),
            ) {
                img.setTemplate(true);
                button.setImage(Some(&img));
            }
        }
        let menu = NSMenu::new(mtm);
        menu.setAutoenablesItems(false);
        menu.setDelegate(Some(ProtocolObject::from_ref(&*bar)));
        status.setMenu(Some(&menu));
        *bar.ivars().item.borrow_mut() = Some(status);
        bar.refresh_title();
        BAR.with(|b| *b.borrow_mut() = Some(bar.clone()));
        if in_app_bundle() {
            let delegate = NotifyDelegate::new();
            UNUserNotificationCenter::currentNotificationCenter()
                .setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
            DELEGATE.with(|d| *d.borrow_mut() = Some(delegate));
            request_authorization();
        }

        // Warm the launchctl/lsof/docker facts so the first menu open has them.
        ramster::analyze::facts::prefetch(ramster::analyze::facts::Need {
            procs: true,
            docker: true,
        });

        // Baseline for CPU measurement on first menu open.
        if let Ok(procs) = probe::procs() {
            bar.ivars().state.borrow_mut().baseline = Some((daemon::slim(&procs), Instant::now()));
        }

        let timer = unsafe {
            NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
                15.0,
                bar.target(),
                sel!(tick:),
                None,
                true,
            )
        };
        timer.setTolerance(5.0); // let macOS coalesce wakeups
        if std::env::var_os("RAMSTER_BAR_SELFTEST").is_some() {
            // Used for screenshots and memory tests.
            unsafe {
                NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
                    1.5,
                    bar.target(),
                    sel!(openMenu:),
                    None,
                    false,
                )
            };
        }
        app.run();
    }
}
