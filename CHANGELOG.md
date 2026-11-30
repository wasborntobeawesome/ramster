# Changelog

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
