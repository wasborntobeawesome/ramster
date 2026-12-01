//! Build outputs and dependencies of projects you haven't touched in a while:
//! node_modules, Rust `target`, Gradle `build`, Python virtualenvs, Pods.
//! Each is recognised by the file that recreates it (package.json next to
//! node_modules, Cargo.toml next to target), so an unrelated folder that
//! happens to be called `build` is never offered.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::{
    days, du, last_activity, mtime, par_map, size, Env, Item, Mode, Recheck, Target, CONFIRM,
};
use crate::util::{slug, tildify};

struct Artifact {
    dir: &'static str,
    /// Any of these next to the folder (empty: no requirement).
    beside: &'static [&'static str],
    /// Any of these inside the folder (empty: no requirement).
    inside: &'static [&'static str],
    rebuild: &'static str,
}

const JS: &[&str] = &["package.json"];
const GRADLE: &[&str] = &[
    "build.gradle",
    "build.gradle.kts",
    "settings.gradle",
    "settings.gradle.kts",
];

const ARTIFACTS: &[Artifact] = &[
    Artifact {
        dir: "node_modules",
        beside: JS,
        inside: &[],
        rebuild: "npm/pnpm/yarn install",
    },
    Artifact {
        dir: "target",
        beside: &["Cargo.toml"],
        inside: &["CACHEDIR.TAG", ".rustc_info.json"],
        rebuild: "cargo build",
    },
    Artifact {
        dir: ".gradle",
        beside: GRADLE,
        inside: &[],
        rebuild: "the next Gradle build",
    },
    Artifact {
        dir: "build",
        beside: GRADLE,
        inside: &[],
        rebuild: "the next Gradle build",
    },
    Artifact {
        dir: "build",
        beside: &["pubspec.yaml"],
        inside: &[],
        rebuild: "flutter build",
    },
    Artifact {
        dir: ".dart_tool",
        beside: &["pubspec.yaml"],
        inside: &[],
        rebuild: "flutter pub get",
    },
    Artifact {
        dir: ".venv",
        beside: &[],
        inside: &["pyvenv.cfg"],
        rebuild: "uv sync / pip install",
    },
    Artifact {
        dir: "venv",
        beside: &[],
        inside: &["pyvenv.cfg"],
        rebuild: "pip install",
    },
    Artifact {
        dir: "Pods",
        beside: &["Podfile"],
        inside: &[],
        rebuild: "pod install",
    },
    Artifact {
        dir: ".next",
        beside: JS,
        inside: &[],
        rebuild: "next build",
    },
    Artifact {
        dir: ".nuxt",
        beside: JS,
        inside: &[],
        rebuild: "nuxt build",
    },
    Artifact {
        dir: ".svelte-kit",
        beside: JS,
        inside: &[],
        rebuild: "vite build",
    },
    Artifact {
        dir: ".turbo",
        beside: JS,
        inside: &[],
        rebuild: "turbo",
    },
    Artifact {
        dir: ".parcel-cache",
        beside: JS,
        inside: &[],
        rebuild: "parcel",
    },
];

/// Folders never descended into while looking for projects.
const SKIP: &[&str] = &["Library", "Applications", "Pictures", "Music", "Movies"];
const MAX_DEPTH: usize = 6;
const MAX_DIRS: usize = 150_000;

/// Usual places people keep code, when no `clean_roots` are configured.
pub fn default_roots(home: &Path) -> Vec<PathBuf> {
    let names = [
        "Developer",
        "Projects",
        "projects",
        "code",
        "Code",
        "src",
        "dev",
        "work",
        "repos",
        "git",
        "GitHub",
        "workspace",
        "AndroidStudioProjects",
        "StudioProjects",
        "IdeaProjects",
        "XcodeProjects",
        "conductor/workspaces",
        "conductor/repos",
    ];
    let mut seen = std::collections::HashSet::new();
    names
        .iter()
        .map(|n| home.join(n))
        .filter(|p| p.is_dir())
        // macOS is case-insensitive: ~/code and ~/Code are one folder.
        .filter(|p| seen.insert(std::fs::canonicalize(p).unwrap_or_else(|_| p.clone())))
        .collect()
}

/// A project folder is the nearest folder above the artifact with a `.git`
/// (a repository or worktree); without git, the folder holding the artifact
/// (where its package.json or build.gradle is).
struct Found {
    root: PathBuf,
    project: PathBuf,
    git: bool,
    path: PathBuf,
    marker: Vec<PathBuf>,
    rebuild: &'static str,
}

fn matches(a: &Artifact, dir: &Path) -> Option<Vec<PathBuf>> {
    let parent = dir.parent()?;
    let beside: Vec<PathBuf> = a.beside.iter().map(|m| parent.join(m)).collect();
    if !beside.is_empty() && !beside.iter().any(|p| p.is_file()) {
        return None;
    }
    if !a.inside.is_empty() && !a.inside.iter().any(|m| dir.join(m).exists()) {
        return None;
    }
    Some(if beside.is_empty() {
        a.inside.iter().map(|m| dir.join(m)).collect()
    } else {
        beside
    })
}

fn walk(root: &Path) -> Vec<Found> {
    let mut found = Vec::new();
    let mut visited = 0;
    // (dir, depth, nearest repository root)
    let mut stack: Vec<(PathBuf, usize, Option<PathBuf>)> = vec![(root.to_path_buf(), 0, None)];
    while let Some((dir, depth, repo)) = stack.pop() {
        visited += 1;
        if visited > MAX_DIRS {
            break;
        }
        let repo = if dir.join(".git").exists() {
            Some(dir.clone())
        } else {
            repo
        };
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in rd.flatten() {
            if !e.file_type().is_ok_and(|t| t.is_dir()) {
                continue; // symlinks and files
            }
            let name = e.file_name().to_string_lossy().into_owned();
            let path = e.path();
            if let Some((a, marker)) = ARTIFACTS
                .iter()
                .filter(|a| a.dir == name)
                .find_map(|a| matches(a, &path).map(|m| (a, m)))
            {
                found.push(Found {
                    root: root.to_path_buf(),
                    project: repo.clone().unwrap_or_else(|| dir.clone()),
                    git: repo.is_some(),
                    path,
                    marker,
                    rebuild: a.rebuild,
                });
                continue;
            }
            if name.starts_with('.')
                || name == "node_modules"
                || SKIP.contains(&name.as_str())
                || depth + 1 > MAX_DEPTH
            {
                continue;
            }
            stack.push((path, depth + 1, repo.clone()));
        }
    }
    found
}

/// How deep and how many entries `project_activity` looks at.
const ACTIVITY_DEPTH: usize = 4;
const ACTIVITY_BUDGET: usize = 5_000;

/// When a project was last worked on: the newest modification time among its
/// files and folders up to a few levels deep (build outputs, dependencies and
/// hidden folders are not descended into), and for a git checkout the index,
/// HEAD and reflog (worktrees included). Breadth first, so on huge projects
/// the levels near the top are always covered.
pub fn project_activity(dir: &Path) -> i64 {
    let mut t = tree_activity(dir);
    let dotgit = dir.join(".git");
    let gitdir = if dotgit.is_file() {
        std::fs::read_to_string(&dotgit)
            .ok()
            .and_then(|s| {
                s.trim()
                    .strip_prefix("gitdir:")
                    .map(|p| PathBuf::from(p.trim()))
            })
            .map(|p| if p.is_absolute() { p } else { dir.join(p) })
    } else {
        Some(dotgit)
    };
    if let Some(g) = gitdir {
        for f in ["index", "HEAD", "logs/HEAD"] {
            t = t.max(mtime(&g.join(f)));
        }
    }
    t
}

fn tree_activity(dir: &Path) -> i64 {
    let mut t = last_activity(dir);
    let mut seen = 0;
    let mut queue = std::collections::VecDeque::from([(dir.to_path_buf(), 0usize)]);
    while let Some((d, depth)) = queue.pop_front() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            seen += 1;
            if seen > ACTIVITY_BUDGET {
                return t;
            }
            let Ok(m) = e.metadata() else { continue };
            let mt = m
                .modified()
                .ok()
                .and_then(|x| x.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |x| x.as_secs() as i64);
            t = t.max(mt);
            let name = e.file_name();
            let name = name.to_string_lossy();
            if m.is_dir()
                && depth + 1 < ACTIVITY_DEPTH
                && !name.starts_with('.')
                && !ARTIFACTS.iter().any(|a| a.dir == name)
            {
                queue.push_back((e.path(), depth + 1));
            }
        }
    }
    t
}

/// Stable id part for a project: its path below home, so the same id never
/// points at a different project in a later scan. Conductor workspaces use
/// `<repo>/<workspace>`.
fn id_base(project: &Path, home: &Path) -> String {
    let full = project.to_string_lossy();
    if let Some(rest) = full.split("/conductor/workspaces/").nth(1) {
        return slug(&rest.replace('/', "-"));
    }
    let rel = project.strip_prefix(home).unwrap_or(project);
    slug(&rel.to_string_lossy().replace('/', "-"))
}

/// FNV-1a, for telling apart paths whose slugs collide.
fn short_hash(s: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{:06x}", h & 0xff_ffff)
}

pub fn scan(env: &Env) -> Vec<Item> {
    let found: Vec<Found> = par_map(&env.roots, 4, |r| walk(r))
        .into_iter()
        .flatten()
        .collect();
    let cutoff = env.cutoff();
    // Group by project; keep stale projects nobody is working in.
    let mut by_project: HashMap<PathBuf, Vec<Found>> = HashMap::new();
    for f in found {
        by_project.entry(f.project.clone()).or_default().push(f);
    }
    let mut groups: Vec<(PathBuf, Vec<Found>)> = by_project.into_iter().collect();
    groups.sort_by(|a, b| a.0.cmp(&b.0));
    let activity = par_map(&groups, 6, |(p, _)| project_activity(p));
    let stale: Vec<(PathBuf, i64, Vec<Found>)> = groups
        .into_iter()
        .zip(activity)
        .filter(|((p, _), last)| *last < cutoff && !env.in_use(p))
        .map(|((p, fs), last)| (p, last, fs))
        .collect();
    let sized: Vec<Vec<u64>> = par_map(&stale, 6, |(_, _, fs)| {
        fs.iter().map(|f| du(&f.path)).collect()
    });
    // Ids from the path; when two slugs collide, every one of them gets a hash
    // of its path, so no id ever moves to another project.
    let mut base_count: HashMap<String, usize> = HashMap::new();
    for (p, _, _) in &stale {
        *base_count.entry(id_base(p, &env.home)).or_default() += 1;
    }
    let mut items = Vec::new();
    for ((project, last, fs), sizes) in stale.into_iter().zip(sized) {
        let total: u64 = sizes.iter().sum();
        let full = project.to_string_lossy().into_owned();
        let name = project
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let label = if let Some(rest) = full.split("/conductor/workspaces/").nth(1) {
            // Conductor workspaces are named <repo>/<city>: show both.
            rest.split('/').take(2).collect::<Vec<_>>().join("/")
        } else if fs[0].git {
            name.clone()
        } else {
            // Without git, show where it sits under the root (MyApp/app).
            match project.strip_prefix(&fs[0].root) {
                Ok(r) if !r.as_os_str().is_empty() => r.to_string_lossy().into_owned(),
                _ => name.clone(),
            }
        };
        let mut parts: Vec<(String, u64)> = Vec::new();
        for (f, b) in fs.iter().zip(&sizes) {
            let rel = f
                .path
                .strip_prefix(&project)
                .map(|r| r.to_string_lossy().into_owned())
                .unwrap_or_else(|_| f.path.to_string_lossy().into_owned());
            parts.push((rel, *b));
        }
        parts.sort_by(|a, b| b.1.cmp(&a.1));
        let mut shown: Vec<String> = parts
            .iter()
            .take(3)
            .map(|(r, b)| format!("{r} {}", size(*b)))
            .collect();
        if parts.len() > 3 {
            shown.push(format!("{} more", parts.len() - 3));
        }
        let mut rebuild: Vec<&str> = fs.iter().map(|f| f.rebuild).collect();
        rebuild.sort();
        rebuild.dedup();
        let base = id_base(&project, &env.home);
        let id = if base_count[&base] > 1 {
            format!("stale-builds:{base}-{}", short_hash(&full))
        } else {
            format!("stale-builds:{base}")
        };
        let targets = fs
            .into_iter()
            .map(|f| {
                Target::new(f.path, Mode::Whole)
                    .check(Recheck::Project(project.clone(), cutoff))
                    .check(Recheck::AnyExists(f.marker))
            })
            .collect();
        let mut it = Item::new(
            "stale-builds",
            CONFIRM,
            format!("{label}: build outputs, untouched {}", days(env.now - last)),
        )
        .mb(total)
        .detail(format!("{} · {}", tildify(&full), shown.join(", ")))
        .tip(format!(
            "Recreated by {} when you work on it again.",
            rebuild.join(", ")
        ))
        .delete(targets);
        it.id = id;
        it.action = format!("delete {} build/dependency folders", it.paths.len());
        items.push(it);
    }
    items
}

#[cfg(test)]
pub(super) fn test_id_base(project: &Path, home: &Path) -> String {
    id_base(project, home)
}

#[cfg(test)]
pub(super) fn test_short_hash(s: &str) -> String {
    short_hash(s)
}
