//! What DevDeck remembers between launches: window spot, pin state, and per-project
//! history (starts, total runtime, boot times). Lives in %LOCALAPPDATA%\DevDeck.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

#[derive(Serialize, Deserialize, Default, Clone)]
#[serde(rename_all = "camelCase", default)]
pub struct Stat {
    pub starts: u32,
    pub lifetime_s: f64,
    /// Seconds from start to the port answering, most recent last (up to 20).
    pub boots: Vec<f32>,
    pub last_start: i64,
    pub last_end: i64,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct Persist {
    pub window: Option<[i32; 2]>,
    pub pinned: bool,
    pub stats: BTreeMap<String, Stat>,
}

pub fn data_dir() -> PathBuf {
    let base = std::env::var("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(|_| std::env::temp_dir());
    base.join("DevDeck")
}

fn file() -> PathBuf {
    data_dir().join("state.json")
}

impl Persist {
    pub fn load() -> Persist {
        std::fs::read_to_string(file()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
    }

    pub fn save(&self) {
        let _ = std::fs::create_dir_all(data_dir());
        if let Ok(s) = serde_json::to_string_pretty(self) {
            let tmp = file().with_extension("json.tmp");
            if std::fs::write(&tmp, s).is_ok() {
                let _ = std::fs::rename(&tmp, file());
            }
        }
    }
}
