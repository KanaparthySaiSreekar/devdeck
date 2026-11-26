//! Branch, uncommitted changes, ahead/behind and the last commit for each project,
//! refreshed every 30 s on a background thread (never on the UI tick).

use serde::Serialize;
use std::collections::HashMap;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Serialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct GitInfo {
    pub branch: String,
    pub dirty: u32,
    pub ahead: i32,
    pub behind: i32,
    pub upstream: bool,
    pub last_commit: i64,
    pub subject: String,
}

pub type Targets = Arc<Mutex<Vec<(String, PathBuf)>>>;
pub type Results = Arc<Mutex<HashMap<String, GitInfo>>>;

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("--no-optional-locks")
        .arg("-C")
        .arg(dir)
        .args(args)
        .creation_flags(crate::win::CREATE_NO_WINDOW_FLAG)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn probe(dir: &Path) -> Option<GitInfo> {
    if !dir.join(".git").exists() {
        return None;
    }
    let status = git(dir, &["status", "--porcelain=v2", "--branch"])?;
    let mut g = GitInfo::default();
    for line in status.lines() {
        if let Some(b) = line.strip_prefix("# branch.head ") {
            g.branch = b.to_string();
        } else if let Some(ab) = line.strip_prefix("# branch.ab ") {
            g.upstream = true;
            let mut it = ab.split_whitespace();
            g.ahead = it.next().and_then(|s| s.trim_start_matches('+').parse().ok()).unwrap_or(0);
            g.behind = it.next().and_then(|s| s.trim_start_matches('-').parse().ok()).unwrap_or(0);
        } else if !line.starts_with('#') && !line.is_empty() {
            g.dirty += 1;
        }
    }
    if let Some(log) = git(dir, &["log", "-1", "--format=%ct%x1f%s"]) {
        let mut it = log.trim_end().splitn(2, '\u{1f}');
        g.last_commit = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        g.subject = it.next().unwrap_or("").to_string();
    }
    Some(g)
}

pub fn spawn_poller(targets: Targets, results: Results, kick: Arc<AtomicBool>) {
    std::thread::Builder::new()
        .name("git".into())
        .spawn(move || {
            let mut last: Option<Instant> = None;
            loop {
                let due = last.map_or(true, |t| t.elapsed() >= Duration::from_secs(30));
                if due || kick.swap(false, Ordering::Relaxed) {
                    let list = targets.lock().unwrap_or_else(|e| e.into_inner()).clone();
                    let mut fresh = HashMap::new();
                    for (id, dir) in list {
                        if let Some(g) = probe(&dir) {
                            fresh.insert(id, g);
                        }
                    }
                    *results.lock().unwrap_or_else(|e| e.into_inner()) = fresh;
                    last = Some(Instant::now());
                }
                std::thread::sleep(Duration::from_millis(500));
            }
        })
        .expect("git thread");
}
