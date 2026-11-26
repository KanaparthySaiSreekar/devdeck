//! projects.json: which servers the deck knows about and how to start them.
//! Reloaded automatically when the file changes.

use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RawProject {
    name: String,
    dir: String,
    cmd: String,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    ports: Vec<u16>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    gpu: bool,
    #[serde(default)]
    id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    #[serde(default, rename = "$schema")]
    _schema: Option<String>,
    #[serde(default)]
    root: Option<String>,
    projects: Vec<RawProject>,
}

#[derive(Clone, Debug)]
pub struct Project {
    pub id: String,
    pub name: String,
    pub dir: PathBuf,
    pub cmd: String,
    pub url: Option<String>,
    pub ports: Vec<u16>,
    /// The port the URL points at (the one that means "ready"), else the first port.
    pub primary: Option<u16>,
    pub env: BTreeMap<String, String>,
    pub gpu: bool,
}

impl Project {
    /// Configured ports plus the URL's port, deduplicated.
    pub fn all_ports(&self) -> Vec<u16> {
        let mut v = self.ports.clone();
        if let Some(p) = self.primary {
            if !v.contains(&p) {
                v.insert(0, p);
            }
        }
        v
    }
}

pub struct Loaded {
    pub path: PathBuf,
    pub mtime: Option<SystemTime>,
    pub error: Option<String>,
    pub projects: Vec<Project>,
}

/// DEVDECK_CONFIG, else projects.json next to the exe, else the source folder's copy.
pub fn locate() -> PathBuf {
    if let Ok(p) = std::env::var("DEVDECK_CONFIG") {
        return PathBuf::from(p);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let p = dir.join("projects.json");
            if p.exists() {
                return p;
            }
        }
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("projects.json")
}

fn mtime(p: &Path) -> Option<SystemTime> {
    std::fs::metadata(p).and_then(|m| m.modified()).ok()
}

pub fn url_port(url: &str) -> Option<u16> {
    let (scheme, rest) = url.split_once("://")?;
    let host = rest.split(['/', '?', '#']).next()?;
    match host.rsplit_once(':') {
        Some((_, port)) if !port.ends_with(']') => port.parse().ok(),
        _ => match scheme {
            "http" => Some(80),
            "https" => Some(443),
            _ => None,
        },
    }
}

fn slug(name: &str) -> String {
    let mut s = String::new();
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            s.push(c.to_ascii_lowercase());
        } else if !s.ends_with('-') {
            s.push('-');
        }
    }
    s.trim_matches('-').to_string()
}

impl Loaded {
    pub fn load(path: PathBuf) -> Loaded {
        let mut l = Loaded { path, mtime: None, error: None, projects: Vec::new() };
        l.reload();
        l
    }

    fn reload(&mut self) {
        self.mtime = mtime(&self.path);
        match parse(&self.path) {
            Ok(p) => {
                self.projects = p;
                self.error = None;
            }
            // keep the last good list so a half-saved edit doesn't empty the deck
            Err(e) => self.error = Some(e),
        }
    }

    /// True when the file changed and was re-read.
    pub fn reload_if_changed(&mut self) -> bool {
        if mtime(&self.path) != self.mtime {
            self.reload();
            return true;
        }
        false
    }
}

fn parse(path: &Path) -> Result<Vec<Project>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("Can't read {}: {e}", path.display()))?;
    let raw: RawConfig = serde_json::from_str(&text)
        .map_err(|e| format!("projects.json, line {} column {}: {}", e.line(), e.column(), e))?;
    let base = path.parent().unwrap_or(Path::new("."));
    let root = base.join(raw.root.as_deref().unwrap_or(".."));
    let mut out: Vec<Project> = Vec::new();
    for p in raw.projects {
        let mut id = p.id.unwrap_or_else(|| slug(&p.name));
        if id.is_empty() {
            id = "project".into();
        }
        let base_id = id.clone();
        let mut n = 2;
        while out.iter().any(|o| o.id == id) {
            id = format!("{base_id}-{n}");
            n += 1;
        }
        let dir = root.join(&p.dir);
        let dir = std::fs::canonicalize(&dir).map(strip_verbatim).unwrap_or(dir);
        let primary = p.url.as_deref().and_then(url_port).or_else(|| p.ports.first().copied());
        out.push(Project { id, name: p.name, dir, cmd: p.cmd, url: p.url, ports: p.ports, primary, env: p.env, gpu: p.gpu });
    }
    Ok(out)
}

/// canonicalize() returns \\?\C:\..., which cmd.exe refuses as a working directory.
fn strip_verbatim(p: PathBuf) -> PathBuf {
    let s = p.to_string_lossy();
    match s.strip_prefix(r"\\?\") {
        Some(rest) if !rest.starts_with("UNC") => PathBuf::from(rest),
        _ => p,
    }
}
