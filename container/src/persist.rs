use std::collections::HashSet;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::desk_api::desk_home;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PersistedWorkspace {
    #[serde(default)]
    pub collapsed_projects: Vec<String>,
    #[serde(default)]
    pub wall_cols: Option<usize>,
    #[serde(default = "default_true")]
    pub show_rail: bool,
    #[serde(default = "default_true")]
    pub show_inspector: bool,
    #[serde(default)]
    pub rail_width: Option<u16>,
    #[serde(default)]
    pub inspector_width: Option<u16>,
    #[serde(default)]
    pub shell_height: Option<u16>,
    #[serde(default)]
    pub last_slots: Vec<String>,
}

fn default_true() -> bool {
    true
}

fn state_path() -> PathBuf {
    desk_home().join("cockpit.json")
}

pub fn load() -> PersistedWorkspace {
    std::fs::read_to_string(state_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(PersistedWorkspace {
            show_rail: true,
            show_inspector: true,
            ..Default::default()
        })
}

#[allow(clippy::too_many_arguments)]
pub fn save(
    collapsed: &HashSet<String>,
    wall_cols: Option<usize>,
    show_rail: bool,
    show_inspector: bool,
    rail_width: Option<u16>,
    inspector_width: Option<u16>,
    shell_height: Option<u16>,
    slots: &[String],
) {
    let mut col: Vec<String> = collapsed.iter().cloned().collect();
    col.sort();
    let ws = PersistedWorkspace {
        collapsed_projects: col,
        wall_cols,
        show_rail,
        show_inspector,
        rail_width,
        inspector_width,
        shell_height,
        last_slots: slots.to_vec(),
    };
    let path = state_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let partial = path.with_extension("partial");
    if let Ok(json) = serde_json::to_string_pretty(&ws)
        && std::fs::write(&partial, format!("{json}\n")).is_ok()
    {
        let _ = std::fs::rename(&partial, &path);
    }
}
