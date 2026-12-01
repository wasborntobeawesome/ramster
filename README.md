# ramster

**What is eating your RAM, and how to get it back.** Built for developers who run several AI agents,
build daemons, emulators, Docker and three browsers on one Mac (or Linux box) at the same time.

- **Sees memory the way macOS does**: footprint plus compressed memory (Activity Monitor's number), not RSS,
  with helpers grouped under their app (WebKit tabs → Safari, the Docker VM → Docker, MCP servers → AI agents).
- **Knows dev tools**: idle Gradle/Kotlin/Maven daemons, Android emulators, iOS Simulators, the Docker VM,
  nx/turbo daemons, orphaned MCP and language servers left behind by finished agent sessions, duplicate MCP servers,
  loaded local LLMs (Ollama, LM Studio, llama.cpp, MLX, vLLM), Xcode's SourceKit and build services,
  JetBrains IDEs, VS Code/Cursor extension hosts, idle Next/Vite/webpack/Metro dev servers, Jest/Vitest
  leftovers and Electron apps. Add your own with [rule packs](#custom-rules).
- **Frees memory safely**: three tiers (`safe`, `confirm`, `info`). It never touches a busy process, and before
  every signal it checks the process start time so a reused PID is never hit.
- **Cleans the disk too**: `ramster clean` finds caches and build data that tools rebuild on demand: Xcode
  DerivedData of deleted projects (archived Conductor workspaces included), unused simulators and runtimes,
  Android emulator snapshots and system images, old Gradle versions, the Docker build cache, package-manager
  caches, and `node_modules`/`target`/`build` of projects you haven't touched in a month. macOS swaps to disk,
  so a nearly full disk turns memory pressure into hangs.
- **Learns your habits**: a tiny background sampler (~4.6 MB RAM, ~3 MB of history a day) shows what you keep open
  and forget, what pressure looks like across the day, and what to change. It learns when your apps usually
  sit idle ("the Android emulator is usually idle after 19:00") and reminds you at that time.
- **Memory per agent session**: what each Claude Code / Codex / Gemini session holds with its MCP servers,
  builds and dev servers, per Conductor workspace or git checkout.
- **AI-friendly**: `--json` on every command, plus an MCP server so your agents can check headroom before
  heavy builds and clean up after themselves.
- Written in Rust: one ~950 KB binary with three dependencies (`libc`, `serde`, `serde_json`). It reads the
  kernel directly (libproc, host_statistics64) without spawning `ps` or `top`; a full scan of ~1,000 processes
  takes about 20 ms. Everything stays on your machine.

## Install

```sh
brew install wasborntobeawesome/tap/ramster   # CLI + menu bar app, prebuilt (Apple Silicon + Intel)
# or
cargo install ramster
# or from a checkout
make install                 # → ~/.local/bin/ramster (override with PREFIX=...)

ramster setup                # optional: let your AI agents use it (MCP), asks per step
ramster agent install        # optional: background sampler at login (launchd / systemd)
```

Runs on macOS (Apple Silicon or Intel) and Linux (x86_64, arm64; kernel 4.20+ for pressure via PSI);
building needs Rust 1.82+. On Linux, download the static `ramster-<version>-linux-<arch>.tar.gz` from the
[releases](https://github.com/wasborntobeawesome/ramster/releases), or `cargo install ramster`. The menu bar
app is macOS only.

## Menu bar app

The Homebrew formula includes it; copy it into Applications:

```sh
cp -R "$(brew --prefix ramster)/ramster.app" ~/Applications/ && open ~/Applications/ramster.app
```

Or build it from a checkout:

```sh
make app                     # → dist/ramster.app (menu bar app + CLI inside)
make install-app             # → ~/Applications/ramster.app
```

ramster isn't signed with an Apple Developer ID yet. Homebrew and source builds aren't affected: macOS only
checks apps downloaded by a browser. If you download `ramster-<version>.app.zip` from the
[releases](https://github.com/wasborntobeawesome/ramster/releases) instead, macOS says it can't verify the
app; allow it once with System Settings → Privacy & Security → **Open Anyway**, or
`xattr -dr com.apple.quarantine ramster.app`.

Turn on **Settings › Open at login** in the menu: ramster registers itself as a login item (`SMAppService`), and
macOS may ask you to approve it in System Settings → General → Login Items. This needs the app bundle;
run as a bare binary, the item is greyed out.

A native AppKit status item (Rust + objc2: no SwiftUI, no webview). The title shows memory in use,
colored by pressure (orange = warning, red = critical). The menu reads top to bottom:

- **Status** in plain words ("Memory is tight", "Disk is almost full") and what it means; hover the
  memory/disk line for compressed memory and swap.
- **Free up memory**: one **Free N GB now** button for the safe items, then things that might be in use
  (each asks first).
- **Free up disk space**: **Clean N GB now…** (shows the list before deleting) and **Choose what to clean**.
  The disk is checked in the background when you open the menu and the last check is over an hour old;
  the open menu updates when it's done.
- **What's using memory**, with AI agent sessions per workspace.
- **Tips**, the usage report, and **Settings** (learn when apps sit idle, open at login, notifications).
  When notifications are off for ramster, **Turn on notifications…** opens System Settings.

Results of what you start from the menu show at its top ("✓ Cleaned 4.2 GB of disk"), and as a
notification when they're allowed.

Built to cost as little as possible:

| | ramster-bar | typical SwiftUI menu bar app | Tauri / Electron |
|---|---|---|---|
| RAM idle | **16 MB** | 40–80 MB | 60–300 MB |
| RAM after opening the menu | **~26 MB**, flat across reopens (AppKit's menu drawing caches) | | |
| CPU idle | **0.0%**, one coalesced timer every 15 s that reads system memory only | | |

Processes are scanned only when you open the menu (~20 ms). CPU is measured against the previous scan,
so opening the menu never waits, and freeing runs on a background thread.

## Use

```sh
ramster                      # overview: memory, top apps, what can be freed
ramster status               # fast: memory + top apps
ramster suggest              # every finding with id, tier, size, reason and a prevention tip
ramster free --safe          # free all safe items (idle build daemons, orphaned MCP/LSP servers, ...)
ramster free docker          # free by id or rule name; asks before "confirm" items
ramster free --all --yes     # everything actionable, no questions
ramster clean                # disk: what can be cleaned, by tier (nothing is deleted)
ramster clean --safe         # delete caches and build data that are rebuilt on demand
ramster clean simulator-devices stale-builds   # by id or rule; asks before "confirm" items
ramster agents               # memory per AI agent session and workspace
ramster report --hours 24    # behaviour: pressure over the day, heaviest and "forgotten" apps, agent
                             # sessions, learned habits, advice
ramster rules                # custom rules loaded from ~/.ramster/rules.d
```

Example:

```
Memory 40.9 GB / 48.0 GB used · 21.0 GB compressed · swap 4.6 GB · pressure WARNING

SAFE TO FREE · 7.4 GB  restarts on demand, nothing lost · ramster free --safe
  4.8 GB    Gradle daemon 9.8.2  [gradle-daemon:89269]
            idle right now, up 2h12m, heap limit 4096m
  2.4 GB    Gradle daemon 9.7.1  [gradle-daemon:80165]
  170 MB    nx daemon  [nx-daemon:96005]

NEEDS YOUR OK · 14.9 GB  stops something you may be using · ramster free <id>
  8.6 GB    Docker VM holds 8.6 GB for 1 container(s)  [docker]
            containers actually use 12 MB; the rest is VM overhead and cache
  6.3 GB    1 booted iOS Simulator(s)  [ios-simulator]
```

### Safety tiers

| tier | meaning | examples |
|---|---|---|
| `safe` | restarts on demand, nobody is using it | idle Gradle/Kotlin daemons (not used recently), orphaned MCP/LSP servers, idle nx/turbo daemons, detached processes whose directory was deleted, Ollama models idle for 20+ min (reloaded on the next request), Xcode services left over after Xcode quit, leftover Jest/Vitest workers |
| `confirm` | stops something a human may still want | Android emulator, iOS Simulators, Docker, idle GUI apps, detached node/python processes, Gradle daemons used in the last 20 min, llama.cpp/MLX/vLLM servers, LM Studio models, a bloated SourceKit while Xcode is open, idle dev servers and watch-mode test runners |
| `info` | advice only | browser memory, duplicate MCP servers, agent sessions, missing Gradle idle timeout, JetBrains IDEs, editor extension hosts (with the heaviest language servers named), Electron apps |

Busy processes (CPU above about 2% right now, or above 1% in recent history) are never suggested.

## Disk cleanup

```sh
ramster clean               # or --json; MCP: disk_scan
ramster clean --safe        # everything in the safe tier
ramster clean <id|rule>...  # e.g. xcode-derived-data, stale-builds:code-shop; asks before "confirm" items
```

```
Disk 11.1 GB free of 926.4 GB (99% used) · low: macOS needs free disk for swap

SAFE TO CLEAN · 102.2 GB  rebuilt or downloaded again on demand · ramster clean --safe
  58.6 GB   Xcode build data of 21 old projects  [xcode-derived-data]
            21 for projects that no longer exist (21 archived Conductor workspaces)
  17.8 GB   Docker build cache  [docker-build-cache]
  6.6 GB    Debug symbols for 1 old device OS version  [xcode-device-support]
  5.0 GB    Quick Boot snapshots of 2 emulators  [android-avd-snapshots]
  ...
NEEDS YOUR OK · 117.2 GB  deletes something you may still want · ramster clean <id>
  56.8 GB   25 simulators unused for 30+ days  [simulator-devices]
  35.9 GB   4 simulator runtimes you no longer use  [simulator-runtimes]
  11.4 GB   Docker images no container uses  [docker-images]
  456 MB    DailyXP/composeApp: build outputs, untouched 512 days  [stale-builds:androidstudioprojects-dailyxp-composeapp]
```

A full scan takes about 5 seconds; cleaning by id only runs the scanners that can match it.

| tier | what |
|---|---|
| `safe` | package-manager caches (npm, Yarn, pnpm metadata, Bun, Homebrew, pip, uv, Cargo, Go, CocoaPods, SwiftPM, node-gyp, Deno, Electron), Xcode DerivedData of projects that no longer exist or weren't opened for `stale_days`, old iOS DeviceSupport versions (newest per device kept), simulators whose runtime is gone, simulator and Xcode caches, Quick Boot snapshots of emulators that aren't running, Gradle versions unused for `stale_days`, caches of IDE versions you upgraded from, app logs older than 2 weeks, the Docker build cache |
| `confirm` | simulators unused for `stale_days` (with their apps and data), simulator runtimes not used since (superseded builds or no device left), unused or orphaned Android emulators, system images no emulator uses, older Gradle versions not used this week, unused Docker images, stopped containers, Playwright/Puppeteer/Cypress browsers, the Trash, and build outputs of projects untouched for `stale_days` |
| `info` | pnpm store, Go module cache, Maven repository, Hugging Face cache, Ollama models, Rust toolchains, Xcode archives, unused Docker volumes: sizes and the command to prune them yourself |

A safe cache whose tool is running right now (an `npm install`, a Gradle daemon of that version, a running
emulator, `xcodebuild`) moves to `confirm` or is skipped. Projects with build outputs are searched in
`~/Developer`, `~/Projects`, `~/code`, `~/src`, `~/AndroidStudioProjects`, `~/conductor/workspaces` and
similar (or `clean_roots`); `node_modules`, `target`, `build`, `.gradle`, `.dart_tool`, `.venv`, `Pods`, `.next`
and friends count only next to the file that recreates them (`package.json`, `Cargo.toml`, `build.gradle`,
`pubspec.yaml`, `Podfile`, a `pyvenv.cfg` inside), and a project counts as untouched when neither its files
nor its git index, HEAD or reflog changed and no process is working in it. Files are checked up to four
folders deep; a project is the git repository or worktree, or without git the folder holding the
`package.json`/`build.gradle`. Ids come from the project's path (`stale-builds:code-shop` for `~/code/shop`),
so an id you approved never points at another project later.

Deleting is fenced: only your own files at least two folders below your home folder, never through a symlink
(nor inside a symlinked folder such as a `~/.gradle` that points to another disk), and right before deleting
ramster checks again that each folder is still unused (the project wasn't opened or committed to, the deleted
workspace didn't come back, no process works in it). System images count as used by every registered
emulator, wherever its folder is; if one can't be read, none are offered. In the menu bar, a safe item that
became busy since the scan is left for later instead of deleted. Simulators, runtimes and Docker are cleaned with their own tools
(`xcrun simctl delete`, `docker builder prune`). Sizes count allocated blocks; files hard-linked from outside
(uv, pnpm) don't count, APFS clones may.

The menu bar shows free disk and a **Clean disk** submenu after **Find disk space to clean…**; the background
sampler notifies you (at most every 12 hours, also across restarts) when free disk drops below
`min_free_disk_gb`. That warning has its own timer and never holds back a memory-pressure notification.

## Let your AI agents use it (MCP)

```sh
ramster setup              # detect your agents, show the plan, ask before each step
ramster setup --yes        # do every pending step without asking
ramster setup --dry-run    # only show what would change (also the default when not in a terminal)
ramster setup --remove     # undo: unregister the MCP server and remove the instruction line
```

It finds Claude Code, Codex, Cursor, Gemini CLI and opencode, registers the MCP server with each and adds
the `memory_check` line (below) to the agent's global instructions:

| agent | MCP server | instructions |
|---|---|---|
| Claude Code | `claude mcp add --scope user ramster -- <bin> mcp` | `~/.claude/CLAUDE.md` |
| Codex | `codex mcp add ramster -- <bin> mcp` (or `[mcp_servers.ramster]` in `~/.codex/config.toml`) | `~/.codex/AGENTS.md` |
| Cursor | `mcpServers.ramster` in `~/.cursor/mcp.json` | printed for you to paste into Settings → Rules → User Rules |
| Gemini CLI | `mcpServers.ramster` in `~/.gemini/settings.json` | `~/.gemini/GEMINI.md` |
| opencode | `mcp.ramster` in `~/.config/opencode/opencode.json` | `~/.config/opencode/AGENTS.md` |

Steps already done are skipped, so running it again changes nothing. Before changing a file for the first
time ramster saves a copy as `<file>.ramster.bak`; other settings keep their order. Config files with
comments (JSONC) are left alone and ramster prints the snippet to add yourself. Run `make install` first so
agents point at `~/.local/bin/ramster`, not at a build directory.

Or by hand:

```sh
claude mcp add --scope user ramster -- ~/.local/bin/ramster mcp            # Claude Code
codex mcp add ramster -- ~/.local/bin/ramster mcp                           # Codex
```

Tools: `memory_status`, `memory_check {need_mb}`, `memory_suggest`, `memory_free {ids, confirm}`, `memory_agents`,
`disk_scan`, `disk_clean {ids, confirm}`, `memory_report {hours}`. `memory_status` and `memory_check` include
free disk, and `memory_check` says so when it's low. `memory_agents` marks the session the server runs in as `current`, so an agent can see
what it holds itself and what the other sessions on the machine hold.
The server tells agents to call `memory_check` before heavy work, to free only `safe` items on their own,
and to ask you before anything in the `confirm` tier. `memory_free` refuses `confirm` items unless `confirm=true`.

Add this line to your global `CLAUDE.md` / `AGENTS.md` so agents actually use it:

```
Before starting memory-heavy work (Gradle/Xcode builds, emulators, Docker, big test runs), call ramster's memory_check.
```

## Background sampler

`ramster agent install` starts `ramster daemon` at login: on macOS through
`~/Library/LaunchAgents/dev.ramster.daemon.plist`, on Linux as the systemd user service
`~/.config/systemd/user/ramster.service` (`systemctl --user status ramster`). Notifications use
`notify-send` on Linux. On macOS they come from ramster.app (its name and icon; clicking one opens the
ramster menu) when it is in `~/Applications`, `/Applications` or next to a Homebrew install; allow them once
in System Settings › Notifications › ramster. While they are off (or there is no app), AppleScript posts
them instead, so macOS shows them as Script Editor's, but no warning is lost.

- Samples every 60 s; ~4.6 MB footprint, a few ms of CPU per sample, low-priority I/O.
- History: `~/.ramster/history/YYYY-MM-DD.ndjson`, about 3 MB a day, kept 7 days. Finished days are
  gzipped (`.ndjson.gz`, ~14× smaller) with the system `gzip`; ramster reads both forms.
- Under sustained pressure it shows a notification with the biggest reclaimable items (at most every 30 min).
- With `"auto_free_safe": true` it frees `safe` items on its own while pressure stays at warning or worse.
- Every 6 hours, on a background thread, it learns habits from the whole history and caches them in
  `~/.ramster/habits.json`: for each app you could quit and each dev tool ramster can stop (not system
  processes or agent sessions), the longest stretch of hours in which it sat idle at least 85% of the time
  it ran, on 3 or more days, holding 500 MB or more. When such an app is idle again during its hours and
  holds over 1 GB, it notifies you once that day with the command that frees it. `never_touch` and
  `quit_candidates` apply; `"habit_hints": false` turns this off. `ramster suggest` adds "usually idle
  after 19:00 on your days" to matching findings. History recorded before v0.4 doesn't say which groups
  are apps, so habits start after 3 days of new samples.
- It also records memory per agent workspace, for the report's "AI agent sessions" section.

`~/.ramster/config.json`:

```json
{
  "interval_sec": 60,
  "retention_days": 7,
  "idle_minutes": 20,
  "notify": true,
  "auto_free_safe": false,
  "habit_hints": true,
  "never_touch": ["my-important-server"],
  "quit_candidates": [],
  "stale_days": 30,
  "min_free_disk_gb": 20,
  "clean_roots": ["~/code", "~/work"]
}
```

`never_touch` matches app names, process names and command lines (case-insensitive substring), and for
`ramster clean` item ids and paths (written either as `~/work/legacy` or `/Users/me/work/legacy`). `stale_days` is when projects, simulators and caches count as unused
(minimum 7), `min_free_disk_gb` when the disk counts as low, and `clean_roots` where `ramster clean` looks
for projects (default: the usual code folders in your home).

## Custom rules

Drop rule packs into `~/.ramster/rules.d/*.json` to teach ramster about your own tools, and share them
with your team. Examples are in [contrib/rules.d](contrib/rules.d).

```json
{
  "rules": [
    {
      "id": "elasticsearch",
      "title": "Local Elasticsearch node",
      "match": {"args": ["org.elasticsearch.bootstrap.Elasticsearch", "org.opensearch.bootstrap.OpenSearch"]},
      "tier": "confirm",
      "min_mb": 500,
      "when": "idle",
      "action": "term",
      "tip": "Cap the heap for development: -Xms1g -Xmx1g in config/jvm.options.d/heap.options."
    }
  ]
}
```

| field | meaning |
|---|---|
| `id` | rule name; findings get ids like `elasticsearch:1234` (or `chat:slack` for app rules), so `ramster free elasticsearch` works. Must not be a built-in rule name or `all`/`safe`/`confirm`/`info` |
| `match` | `name` (executable), `args` (command line), `path` (executable path): case-insensitive substrings, a string or a list (any entry matches); `app`: exact app name. Every given field must match. With only `app`, the rule covers the whole app |
| `tier` | `safe`, `confirm` (default) or `info`. `safe` is only applied when the process is known to be idle; otherwise the finding is `confirm` |
| `min_mb` | ignore smaller matches (default 100) |
| `when` | `idle` (default), `detached` (idle and its terminal or agent is gone) or `always` (also when activity is unknown, then as `confirm`; never with `safe`) |
| `action` | `term` (default, SIGTERM the process tree), `quit` (apps only), `none`, or `{"cmd": ["brew", "services", "stop", "postgresql@16"]}` |
| `title`, `detail`, `tip` | text shown with the finding |

Whatever a rule says, ramster never suggests a busy process, only signals your own processes, re-checks
start times before signalling, and honours `never_touch`. When your rule and a built-in rule match the same
process, yours replaces the built-in one, so nothing is counted or stopped twice. `safe` rules can be freed by agents and by
`auto_free_safe` without asking, so use it only for things that restart on demand. `ramster rules` lists
what loaded and points at mistakes; the daemon picks up changes on its next check.

## How it measures

- **Per process**: `proc_pid_rusage` → `ri_phys_footprint` (Activity Monitor's "Memory", includes compressed pages),
  CPU time, `proc_pidinfo` for parent and start time, `KERN_PROCARGS2` for the command line (your own processes only).
- **Grouping**: the responsible-process API (`responsibility_get_pid_responsible_for_pid`) attributes XPC helpers,
  WebKit tabs and VM services to their app; helpers that disclaim responsibility fall back to their nearest app
  ancestor. Agent CLIs and everything they spawn count as "AI agents". Things started from a terminal keep
  their own name.
- **System**: `host_statistics64` (app, wired, compressed, cached), `vm.swapusage`, `kern.memorystatus_vm_pressure_level`.

On Linux, everything comes from `/proc` and `/sys`, without subprocesses:

- **Per process**: PSS + SwapPss from `/proc/<pid>/smaps_rollup` (shared pages split between the processes
  that share them, plus swapped-out memory: the closest match to macOS's footprint), CPU and start time
  from `/proc/<pid>/stat`.
- **Grouping**: the systemd scope or service a process runs in, which desktop launchers create per app
  (`app-gnome-firefox-1234.scope`, Flatpak and Snap scopes), so browser helpers group under their browser.
  Processes adopted by `systemd --user` after their terminal or agent exited count as orphans, as
  processes adopted by launchd do on macOS; systemd services and D-Bus activated processes are managed,
  never orphans.
- **System**: `/proc/meminfo` (used = total − available), zswap and zram for compressed memory, and PSI
  (`/proc/pressure/memory`) for pressure: warning when tasks stall on memory more than ~5% of the last
  minute, critical when everything stalls. Without PSI, available memory below 15% / 5%.
- **Electron and editors**: Electron apps are recognised by `resources/app.asar` next to their executable;
  the extension host of VS Code and its forks is the editor's Node utility process that carries the inspector
  flags (`--inspect-port=0`); its pty host, file watcher and shared process don't, and aren't counted.

Processes owned by other users (root daemons, WindowServer) show up in the system totals but not per process,
unless you run ramster as root.

## Memory per agent session

```sh
ramster agents          # or --json; MCP: memory_agents
```

```
AI agent sessions · 4 · 3.9 GB  8% of RAM, with everything each session started
     2.1 GB  claude     shop/lisbon                  up 1h55m · 9 procs · cpu 3.2% [pid 84122]
             Vite dev server 1.2 GB, MCP firebase-tools mcp 210 MB, tsserver.js 180 MB
     ...
By repository
     3.1 GB  shop                                    3 session(s)
```

A session is an agent CLI that no other agent started, plus everything it still parents: MCP servers,
language servers, sub-agents, and builds or dev servers it ran through a shell. Sessions are named by
Conductor workspace (`<repo>/<workspace>`), else by the git checkout they run in, else by directory.
Daemons that detach on purpose (Gradle, Kotlin, Docker) and MCP servers orphaned by a finished session
aren't attributed to a session; `ramster suggest` reports those.

## How it compares

| tool | what it covers | what it lacks |
|---|---|---|
| [zclean](https://github.com/TheStack-ai/zclean), [cc-reaper](https://github.com/theQuert/cc-reaper), [proc-janitor](https://github.com/jhlee0409/proc-janitor) | reap orphaned agent processes (MCP servers, subagents) | no memory model, pressure, history, dev-tool rules or MCP interface |
| [DaemonHunter](https://github.com/PaulWoitaschek/DaemonHunter), [daemonitor](https://github.com/cdsap/daemonitor) | idle Gradle/Kotlin daemons | Gradle only |
| [Stats](https://github.com/exelban/stats), [macmon](https://github.com/vladkens/macmon), [btop](https://github.com/aristocratos/btop) | monitoring | they show memory, they don't tell you what to free or free it |
| system-monitor MCP servers | `ps`/psutil over MCP | RSS only (wrong on macOS), no pressure, no freeing |

ramster combines footprint-accurate measurement, dev-aware rules, safe freeing, habit history and an MCP
interface in one small binary.

## Development

```sh
make test    # unit tests (rules, report, MCP protocol, real-kernel probe checks)
make lint    # rustfmt + clippy -D warnings
```

### Release

1. Bump `version` in `Cargo.toml` (the app's Info.plist version is filled in from it) and commit.
2. `git tag v0.4.0 && git push --tags`. The `release` workflow builds universal binaries, runs `make dist` and
   attaches `ramster-<v>-macos-universal.tar.gz`, `ramster-<v>.app.zip` and `SHA256SUMS` to the GitHub release.
   No Apple account is needed: without signing secrets the build is ad-hoc signed, which is all the Homebrew
   formula and `cargo install` need. Later, with a Developer ID, set the `MACOS_CERT_P12`, `MACOS_CERT_PASSWORD`,
   `APPLE_ID`, `APPLE_TEAM_ID` and `APPLE_APP_PASSWORD` secrets and the workflow also signs with it (hardened
   runtime) and notarizes, so the downloaded app zip opens without a warning.
3. Update the version in both URLs and the two `sha256` values (from `SHA256SUMS`) in
   `packaging/homebrew/ramster.rb`, and copy it to `Formula/ramster.rb` in the `homebrew-tap` repo.
   (`ramster-app.rb`, a cask, is only for notarized builds: casks are quarantined.)
4. `cargo publish`.

Locally:

```sh
make universal                                   # target/universal/{ramster,ramster-bar}
make app SIGN_ID="Developer ID Application: …"   # hardened runtime + timestamp (ad-hoc if unset)
make notarize NOTARY_PROFILE=ramster             # after: xcrun notarytool store-credentials ramster …
make dist [NOTARIZE=1]                           # dist/: CLI tarball, app zip, SHA256SUMS
make icon                                        # regenerate packaging/ramster.icns
```

Layout: `src/lib.rs` (core library), `src/probe` (OS backends: `macos.rs`, `linux.rs` + `procfs.rs` parsers), `src/analyze` (grouping, rules in
`rules.rs` and `devtools.rs`, rules.d in `custom.rs`, actions, report), `src/clean` (disk cleanup: guarded
deletion in `mod.rs`, what it knows in `catalog.rs`, stale projects in `projects.rs`), `src/mcp.rs`, `src/daemon.rs` (sampler + launchd/systemd), `src/history.rs`, `src/ui.rs` (terminal output),
`src/main.rs` (CLI), `src/setup.rs` (`ramster setup`), `src/bin/ramster-bar.rs` (menu bar app),
`packaging/` (Info.plist, icon generator, Homebrew formula and cask), `contrib/rules.d` (example rule packs),
`.github/workflows/` (CI, release).

The CLI and daemon don't link AppKit; only `ramster-bar` does. `RAMSTER_BAR_SELFTEST=n` opens and closes
the menu n times (for screenshots and memory checks); `RAMSTER_BAR_DEBUG=1` logs rebuilds.
