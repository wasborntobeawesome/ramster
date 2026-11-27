//! Memory per AI agent session: each session's CLI plus everything it started
//! and still parents (MCP servers, language servers, builds, dev servers,
//! sub-agents), summed per workspace. Lets several agents sharing one machine
//! see who holds what, and lets an orchestrator space out heavy work.
//!
//! Attribution follows the process tree. Things that detach on purpose (Gradle
//! and Kotlin daemons, Docker) or outlive their session (orphaned MCP servers)
//! are not counted here; `suggest` reports them.

use serde::Serialize;
use std::collections::HashMap;
use std::path::Path;

use super::rules::{is_mcp, mcp_key};
use super::{agent_label, dev_kind, devtools, is_agent, Snapshot};
use crate::probe::{self, Proc};
use crate::util::{base_name, home, now_unix, tildify, uid};

/// Something a session started, with everything below it.
#[derive(Clone, Debug, Serialize)]
pub struct Part {
    pub name: String,
    pub mb: u64,
    pub procs: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct Session {
    /// The agent CLI's PID.
    pub pid: i32,
    /// claude, codex, gemini, ...
    pub agent: String,
    /// Conductor workspace ("repo/name"), else the git repository, else the directory.
    pub workspace: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub cwd: String,
    pub mb: u64,
    pub procs: usize,
    /// Percent of one core; -1 if not measured.
    pub cpu_percent: f64,
    pub age_minutes: u64,
    /// Heaviest things it started, biggest first.
    pub parts: Vec<Part>,
    /// The session asking (ramster runs inside it, e.g. as its MCP server).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub current: bool,
    #[serde(skip)]
    pub pids: Vec<i32>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Workspace {
    pub name: String,
    pub sessions: usize,
    pub mb: u64,
    /// Percent of one core; -1 if not measured.
    pub cpu_percent: f64,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Accounting {
    pub total_mb: u64,
    pub sessions: Vec<Session>,
    pub workspaces: Vec<Workspace>,
}

/// Is any ancestor of `p` an agent? (Then `p` belongs to that session.)
fn under_agent(s: &Snapshot, p: &Proc) -> bool {
    let mut cur = s.proc(p.ppid);
    for _ in 0..32 {
        let Some(c) = cur else { return false };
        if is_agent(c) {
            return true;
        }
        if c.ppid <= 1 || c.ppid == c.pid {
            return false;
        }
        cur = s.proc(c.ppid);
    }
    false
}

/// Agent CLIs of this user that no other agent started.
fn roots(s: &Snapshot) -> impl Iterator<Item = &Proc> {
    let me = uid();
    s.procs
        .iter()
        .filter(move |p| p.uid == me && is_agent(p) && !under_agent(s, p))
}

/// Per-session accounting. `own_pid` marks the session that contains it
/// (pass the current process to find "my" session).
pub fn account(s: &Snapshot, own_pid: Option<i32>) -> Accounting {
    account_with(s, own_pid, probe::cwd)
}

/// `account` with the working-directory lookup injected (tests).
pub fn account_with(
    s: &Snapshot,
    own_pid: Option<i32>,
    cwd_of: impl Fn(i32) -> String,
) -> Accounting {
    let now = now_unix();
    let mut sessions: Vec<Session> = roots(s)
        .map(|p| {
            let pids = s.tree(p.pid);
            let cwd = cwd_of(p.pid);
            let cpu: Vec<f64> = pids.iter().filter_map(|q| s.cpu.get(q).copied()).collect();
            Session {
                pid: p.pid,
                agent: agent_label(p),
                workspace: workspace_of(&cwd),
                cwd: tildify(&cwd),
                mb: s.bytes_of(&pids) >> 20,
                procs: pids.len(),
                cpu_percent: if cpu.is_empty() {
                    -1.0
                } else {
                    (cpu.iter().sum::<f64>() * 10.0).round() / 10.0
                },
                age_minutes: if p.start > 0 {
                    (now - p.start).max(0) as u64 / 60
                } else {
                    0
                },
                parts: parts(s, p.pid),
                current: own_pid.is_some_and(|o| pids.contains(&o)),
                pids,
            }
        })
        .collect();
    sessions.sort_by(|a, b| b.mb.cmp(&a.mb).then(a.pid.cmp(&b.pid)));

    let mut order: Vec<String> = Vec::new();
    let mut ws: HashMap<String, Workspace> = HashMap::new();
    for x in &sessions {
        let w = ws.entry(x.workspace.clone()).or_insert_with(|| {
            order.push(x.workspace.clone());
            Workspace {
                name: x.workspace.clone(),
                sessions: 0,
                mb: 0,
                cpu_percent: -1.0,
            }
        });
        w.sessions += 1;
        w.mb += x.mb;
        if x.cpu_percent >= 0.0 {
            w.cpu_percent = w.cpu_percent.max(0.0) + x.cpu_percent;
        }
    }
    let mut workspaces: Vec<Workspace> = order.iter().filter_map(|n| ws.remove(n)).collect();
    workspaces.sort_by(|a, b| b.mb.cmp(&a.mb).then(a.name.cmp(&b.name)));
    Accounting {
        total_mb: sessions.iter().map(|x| x.mb).sum(),
        sessions,
        workspaces,
    }
}

/// What a session's child is, for people: "MCP figma", "Vite dev server",
/// "tsserver.js", "codex (sub-agent)".
fn part_label(p: &Proc) -> String {
    if let Some(k) = dev_kind(p) {
        k.to_string()
    } else if is_agent(p) {
        format!("{} (sub-agent)", agent_label(p))
    } else if is_mcp(p) {
        match mcp_key(p) {
            k if k.is_empty() => "MCP server".into(),
            k => format!("MCP {k}"),
        }
    } else {
        devtools::child_label(p)
    }
}

/// The session's direct children, each with its subtree, merged by label.
/// Shells are looked through: `bash -c "gradle build"` counts as the build.
fn parts(s: &Snapshot, root: i32) -> Vec<Part> {
    let mut acc: HashMap<String, (u64, usize)> = HashMap::new();
    let mut stack: Vec<i32> = s.children.get(&root).cloned().unwrap_or_default();
    let mut seen = 0;
    while let Some(pid) = stack.pop() {
        seen += 1;
        if seen > 4096 {
            break;
        }
        let Some(p) = s.proc(pid).filter(|p| p.pid != root) else {
            continue;
        };
        if probe::is_shell(p) {
            if let Some(kids) = s.children.get(&pid) {
                stack.extend(kids.iter().copied().filter(|&k| k != pid));
            }
            let e = acc.entry("shell".into()).or_default();
            e.0 += p.footprint;
            e.1 += 1;
            continue;
        }
        let tree = s.tree(pid);
        let e = acc.entry(part_label(p)).or_default();
        e.0 += s.bytes_of(&tree);
        e.1 += tree.len();
    }
    let mut out: Vec<Part> = acc
        .into_iter()
        .map(|(name, (bytes, procs))| Part {
            name,
            mb: bytes >> 20,
            procs,
        })
        .filter(|p| p.mb >= 10)
        .collect();
    out.sort_by(|a, b| b.mb.cmp(&a.mb).then(a.name.cmp(&b.name)));
    out.truncate(6);
    out
}

/// A short, stable name for where a session works:
/// - a Conductor workspace: `<repo>/<workspace>`
/// - inside a git checkout: the checkout's directory name
/// - otherwise the directory name (`~` for home).
pub fn workspace_of(cwd: &str) -> String {
    if cwd.is_empty() {
        return "unknown".into();
    }
    if let Some(rest) = cwd.split("/conductor/workspaces/").nth(1) {
        let mut it = rest.split('/').filter(|c| !c.is_empty());
        if let (Some(repo), Some(ws)) = (it.next(), it.next()) {
            return format!("{repo}/{ws}");
        }
    }
    let h = home();
    let mut dir = Some(Path::new(cwd));
    for _ in 0..12 {
        let Some(d) = dir else { break };
        if d.as_os_str().is_empty() || d == Path::new("/") || d == Path::new(&h) {
            break;
        }
        if d.join(".git").exists() {
            return base_name(&d.to_string_lossy()).to_string();
        }
        dir = d.parent();
    }
    if cwd == h {
        "~".into()
    } else {
        base_name(cwd).to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analyze::tests::{p, snap};

    #[test]
    fn workspace_names() {
        assert_eq!(
            workspace_of("/Users/x/conductor/workspaces/ramster/canberra/src"),
            "ramster/canberra"
        );
        assert_eq!(workspace_of(""), "unknown");
        let d = std::env::temp_dir().join(format!("ramster-ws-{}", std::process::id()));
        std::fs::create_dir_all(d.join("repo/.git")).unwrap();
        std::fs::create_dir_all(d.join("repo/app/src")).unwrap();
        std::fs::create_dir_all(d.join("loose")).unwrap();
        let s = |sub: &str| d.join(sub).to_string_lossy().into_owned();
        assert_eq!(workspace_of(&s("repo/app/src")), "repo");
        assert_eq!(workspace_of(&s("loose")), "loose");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn sessions_sum_their_trees() {
        let procs = vec![
            p(10, 1, "claude", "claude", 400),
            p(11, 10, "node", "node /x/bin/figma-mcp-server --stdio", 300),
            p(12, 10, "zsh", "zsh -c npx vite", 5),
            p(
                13,
                12,
                "node",
                "node /x/node_modules/.bin/vite --port 5173",
                700,
            ),
            p(14, 10, "codex", "codex exec", 200), // a sub-agent: part of this session
            p(15, 14, "node", "node /x/bin/github-mcp-server", 100),
            p(20, 1, "codex", "codex", 250),
            p(21, 20, "rust-analyzer", "rust-analyzer", 900),
            p(30, 1, "node", "node /x/server.js", 999), // not an agent
        ];
        let s = snap(procs, &[(10, 1.0), (13, 4.0)]);
        let d = std::env::temp_dir().join(format!("ramster-acct-{}", std::process::id()));
        std::fs::create_dir_all(d.join("api")).unwrap();
        let cwd = |pid: i32| match pid {
            20 => d.join("api").to_string_lossy().into_owned(),
            _ => "/Users/x/conductor/workspaces/shop/lisbon".into(),
        };
        let a = account_with(&s, Some(15), cwd);
        std::fs::remove_dir_all(&d).unwrap();
        assert_eq!(a.sessions.len(), 2, "{:?}", a.sessions);
        let first = &a.sessions[0];
        assert_eq!((first.pid, first.agent.as_str()), (10, "claude"));
        assert_eq!(first.mb, 400 + 300 + 5 + 700 + 200 + 100);
        assert_eq!(first.procs, 6);
        assert_eq!(first.cpu_percent, 5.0);
        assert!(first.current && !a.sessions[1].current);
        let names: Vec<&str> = first.parts.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "Vite dev server",
                "MCP figma-mcp-server",
                "codex (sub-agent)"
            ]
        );
        assert_eq!((first.parts[2].mb, first.parts[2].procs), (300, 2));
        assert_eq!(first.workspace, "shop/lisbon");
        assert_eq!(a.sessions[1].mb, 1150);
        assert_eq!(a.total_mb, 1705 + 1150);
        let ws: Vec<(&str, usize, u64)> = a
            .workspaces
            .iter()
            .map(|w| (w.name.as_str(), w.sessions, w.mb))
            .collect();
        assert_eq!(ws, [("shop/lisbon", 1, 1705), ("api", 1, 1150)]);
    }
}
