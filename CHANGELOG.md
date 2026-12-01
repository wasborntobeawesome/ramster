# Changelog

## Unreleased

**macOS app**
- Clearer menu: a plain-language status ("Memory is tight", "Disk is almost full") with what it means,
  then "Free up memory", "Free up disk space" and "What's using memory", each with one main button.
  The disk is checked automatically and the open menu updates live; cleaning everything safe shows the
  list first. Settings moved to a submenu, and "Turn on notifications…" appears when they're off.
- Results of your own clicks show in the menu instead of a Script Editor banner when notifications
  are off.
- New icon: a memory chip whose face is a screen of falling green code.
- Notifications come from ramster.app (name, icon, click opens the menu) instead of Script Editor:
  the menu bar app posts them with UserNotifications, and the sampler hands its notifications to
  ramster.app (`ramster-bar --notify`). When notifications are off for ramster or not decided yet,
  they still go out through AppleScript, so no warning is lost.

**Disk cleanup**
- `ramster clean` (and MCP `disk_scan` / `disk_clean`): caches and build data that tools rebuild on demand,
  in the same safe / confirm / info tiers as memory. Xcode DerivedData of deleted or old projects (archived
  Conductor workspaces included), old DeviceSupport versions, unused and unavailable simulators, old
  simulator runtimes, Android emulator snapshots, unused emulators and system images, old Gradle versions,
  caches of old IDE versions, package-manager caches, Docker build cache and unused images, old logs, the
  Trash, and build outputs (`node_modules`, `target`, `build`, `.venv`, `Pods`, …) of projects untouched for
  `stale_days`.
- Guarded deletion: only your own files at least two folders below home, no symlinks, and every folder is
  checked again (still unused, project still gone) right before it is deleted. Caches whose tool is running
  need your OK.
- Free disk in `ramster`, `status`, the menu bar (with a Clean disk submenu), `memory_status` and
  `memory_check`; the sampler notifies when it drops below `min_free_disk_gb` (default 20), since macOS
  swaps to disk.

## 0.4.0 (first release)

Everything built so far, released together.

**See and free memory (macOS and Linux)**
- Memory measured the way the OS reports it (macOS footprint incl. compressed; Linux PSS + swap), with
  helpers grouped under their app, and pressure from the kernel (macOS) or PSI (Linux).
- Rules for developer tools: Gradle/Kotlin/Maven daemons, Android emulator, iOS Simulators, Docker and
  other VMs, orphaned and duplicate MCP/LSP servers, nx/turbo daemons, local LLMs (Ollama, LM Studio,
  llama.cpp, MLX, vLLM), Xcode services, JetBrains IDEs, VS Code-style extension hosts, JS dev servers,
  Jest/Vitest leftovers, Electron apps, idle GUI apps. Your own rules in `~/.ramster/rules.d`.
- Three safety tiers; busy processes are never touched and PIDs are verified by start time.

**AI agents**
- MCP server (`ramster mcp`) with `memory_status`, `memory_check`, `memory_suggest`, `memory_free`,
  `memory_agents` and `memory_report`; `ramster setup` registers it with Claude Code, Codex, Cursor,
  Gemini CLI and opencode.
- `ramster agents` / `memory_agents`: memory per agent session (with its MCP servers, builds and dev
  servers), per Conductor workspace and repository; also in the menu bar.

**Habits**
- Background sampler (`ramster agent install`, ~4 MB) and `ramster report`: pressure over the day,
  heaviest and forgotten apps, agent sessions per workspace, advice.
- Learned habits ("the Android emulator is usually idle after 19:00"): reminders at that time, notes on
  matching findings, and a list in the report.

**macOS menu bar app**
- Native AppKit status item (16 MB idle): top apps, free safely, items needing your OK, agent sessions,
  advice, usage report, background sampler and launch-at-login toggles.
