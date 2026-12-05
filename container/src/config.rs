use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
#[cfg(not(test))]
use std::sync::{OnceLock, RwLock};

use ratatui::style::Color;
use serde::{Deserialize, Serialize};

use crate::theme;

pub const DEFAULT_AGENTS: [&str; 4] = ["claude", "agy", "codex", "opencode"];
pub const DEFAULT_SWITCHABLE: [&str; 3] = ["claude", "codex", "agy"];
pub const PROJECT_COLOR_CHOICES: [&str; 6] = ["auto", "mint", "blue", "rose", "amber", "coral"];
pub const BIDI_MODES: [&str; 3] = ["auto", "on", "off"];
pub const CODE_OPENERS: [&str; 2] = ["browser", "editor"];

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct HarnessConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_like: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_bidi: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclusive_slot: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl HarnessConfig {
    pub fn is_empty(&self) -> bool {
        self.binary.is_none()
            && self.extra_args.is_empty()
            && self.claude_like.is_none()
            && self.worktree.is_none()
            && self.native_bidi.is_none()
            && self.exclusive_slot.is_none()
            && self.health_url.is_none()
            && self.label.is_none()
            && self.tag.is_none()
            && self.extra.is_empty()
    }
}

fn default_true() -> bool {
    true
}

fn default_sound_volume() -> f32 {
    1.0
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SoundConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_sound_volume")]
    pub volume: f32,
    #[serde(default)]
    pub background_only: bool,
}

impl Default for SoundConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            volume: 1.0,
            background_only: false,
        }
    }
}

impl SoundConfig {
    fn is_default(&self) -> bool {
        self.enabled && (self.volume - 1.0).abs() < 0.005 && !self.background_only
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct FilesConfig {
    /// `"browser"` (Desk `/files` or standalone HTML preview) or `"editor"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_opener: Option<String>,
    /// External editor command template when `code_opener == "editor"`, e.g. `code -g {path}:{line}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub editor_cmd: Option<String>,
    /// Optional browser executable override (fallback when `DESK_BROWSER` env is unset).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser: Option<String>,
}

impl FilesConfig {
    fn is_empty(&self) -> bool {
        self.code_opener.is_none() && self.editor_cmd.is_none() && self.browser.is_none()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct UserConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_agent: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub default_worktree: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bidi: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub project_colors: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub harnesses: BTreeMap<String, HarnessConfig>,
    #[serde(default, skip_serializing_if = "SoundConfig::is_default")]
    pub sound: SoundConfig,
    #[serde(default, skip_serializing_if = "FilesConfig::is_empty")]
    pub files: FilesConfig,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

#[cfg(not(test))]
static USER_CONFIG: OnceLock<RwLock<UserConfig>> = OnceLock::new();

#[cfg(test)]
thread_local! {
    static TEST_CONFIG: std::cell::RefCell<UserConfig> = std::cell::RefCell::new(UserConfig::default());
}

pub fn config_file() -> Option<PathBuf> {
    if let Ok(h) = std::env::var("DESK_HOME")
        && !h.is_empty()
    {
        return Some(PathBuf::from(h).join("config.json"));
    }
    #[cfg(test)]
    {
        None
    }
    #[cfg(not(test))]
    {
        std::env::var("HOME")
            .ok()
            .filter(|h| !h.is_empty())
            .map(|h| PathBuf::from(h).join(".config").join("desk").join("config.json"))
    }
}

pub fn parse_config(raw: &str) -> UserConfig {
    serde_json::from_str(raw).unwrap_or_default()
}

#[cfg(not(test))]
fn config_lock() -> &'static RwLock<UserConfig> {
    USER_CONFIG.get_or_init(|| {
        let initial = config_file()
            .and_then(|path| std::fs::read_to_string(path).ok())
            .map(|raw| parse_config(&raw))
            .unwrap_or_default();
        RwLock::new(initial)
    })
}

pub fn snapshot() -> UserConfig {
    #[cfg(test)]
    {
        TEST_CONFIG.with(|cell| cell.borrow().clone())
    }
    #[cfg(not(test))]
    {
        config_lock()
            .read()
            .map(|g| g.clone())
            .unwrap_or_default()
    }
}

/// Update in-memory configuration immediately without touching disk.
pub fn apply_in_memory(cfg: UserConfig) {
    #[cfg(test)]
    {
        TEST_CONFIG.with(|cell| *cell.borrow_mut() = cfg);
    }
    #[cfg(not(test))]
    {
        if let Ok(mut guard) = config_lock().write() {
            *guard = cfg;
        }
    }
}

/// Atomically persist `cfg` to `config.json` (when a config path is active) and hot-apply it in memory.
pub fn save_and_apply(cfg: UserConfig) -> Result<Option<PathBuf>, String> {
    let mut cleaned = cfg;
    cleaned.harnesses.retain(|k, v| !k.trim().is_empty() && (!DEFAULT_AGENTS.contains(&k.as_str()) || !v.is_empty()));
    cleaned.project_colors.retain(|k, v| !k.trim().is_empty() && !v.trim().is_empty() && v.trim() != "auto");

    let saved_path = if let Some(path) = config_file() {
        write_json_atomic(&path, &cleaned)?;
        Some(path)
    } else {
        None
    };
    apply_in_memory(cleaned);
    Ok(saved_path)
}

/// Atomically write the project map (`name -> dir`) to `projects.json`.
pub fn save_projects_map(projects: &BTreeMap<String, String>) -> Result<PathBuf, String> {
    let path = crate::desk_api::projects_file();
    write_json_atomic(&path, projects)?;
    Ok(path)
}

fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Could not create {}: {e}", parent.display()))?;
    }
    let json = serde_json::to_string_pretty(value)
        .map_err(|e| format!("Could not serialize JSON: {e}"))?;
    let partial = path.with_extension(format!("partial.{}", std::process::id()));
    std::fs::write(&partial, format!("{json}\n"))
        .map_err(|e| format!("Could not write {}: {e}", partial.display()))?;
    std::fs::rename(&partial, path)
        .map_err(|e| format!("Could not replace {}: {e}", path.display()))
}

impl UserConfig {
    pub fn configured_agents(&self) -> Vec<String> {
        let mut agents: Vec<String> = DEFAULT_AGENTS.iter().map(|s| (*s).to_string()).collect();
        let mut extras: Vec<String> = self
            .harnesses
            .keys()
            .filter(|k| !DEFAULT_AGENTS.contains(&k.as_str()))
            .cloned()
            .collect();
        extras.sort();
        agents.extend(extras);
        agents
    }

    pub fn effective_default_agent(&self) -> String {
        let agents = self.configured_agents();
        if let Some(ref wanted) = self.default_agent {
            let trimmed = wanted.trim();
            if agents.iter().any(|a| a == trimmed) {
                return trimmed.to_string();
            }
        }
        "claude".to_string()
    }

    pub fn switchable_agents(&self) -> Vec<String> {
        let mut agents: Vec<String> = DEFAULT_SWITCHABLE.iter().map(|s| (*s).to_string()).collect();
        let mut extras: Vec<String> = self
            .harnesses
            .iter()
            .filter(|(k, c)| c.claude_like == Some(true) && !DEFAULT_SWITCHABLE.contains(&k.as_str()))
            .map(|(k, _)| k.clone())
            .collect();
        extras.sort();
        agents.extend(extras);
        agents
    }

    pub fn project_color_override(&self, project: &str) -> Option<Color> {
        let raw = self.project_colors.get(project)?.trim();
        parse_color(raw)
    }

    pub fn harness_supports_worktree(&self, agent: &str) -> bool {
        if let Some(cfg) = self.harnesses.get(agent) {
            if let Some(wt) = cfg.worktree {
                return wt;
            }
            if cfg.claude_like == Some(true) {
                return true;
            }
        }
        agent == "claude"
    }

    pub fn harness_native_bidi(&self, agent: &str) -> bool {
        if let Some(cfg) = self.harnesses.get(agent) {
            if let Some(nb) = cfg.native_bidi {
                return nb;
            }
            if cfg.claude_like == Some(true) {
                return true;
            }
        }
        agent == "claude"
    }

    pub fn harness_is_gpu_slot(&self, agent: &str) -> bool {
        self.harnesses
            .get(agent)
            .and_then(|c| c.exclusive_slot.as_deref())
            == Some("gpu")
    }

    pub fn harness_is_claude_like(&self, agent: &str) -> bool {
        self.harnesses
            .get(agent)
            .and_then(|c| c.claude_like)
            == Some(true)
    }

    pub fn gpu_harnesses(&self) -> Vec<(String, String)> {
        let mut rows: Vec<(String, String)> = self
            .harnesses
            .iter()
            .filter(|(_, c)| c.exclusive_slot.as_deref() == Some("gpu"))
            .map(|(name, c)| {
                let label = c
                    .label
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("{name} (GPU)"));
                (name.clone(), label)
            })
            .collect();
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        rows
    }

    pub fn has_gpu_harness(&self) -> bool {
        self.harnesses
            .values()
            .any(|c| c.exclusive_slot.as_deref() == Some("gpu"))
    }

    pub fn harness_tag(&self, agent: &str) -> String {
        if let Some(tag) = self
            .harnesses
            .get(agent)
            .and_then(|c| c.tag.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return tag.chars().take(2).collect();
        }
        match agent {
            "claude" => "cl".to_string(),
            "codex" => "cx".to_string(),
            "agy" => "ag".to_string(),
            "opencode" => "oc".to_string(),
            other => {
                let short: String = other.chars().take(2).collect();
                if short.is_empty() { "??".to_string() } else { short }
            }
        }
    }

    pub fn effective_bidi_mode(&self) -> &str {
        match self.bidi.as_deref().map(str::trim) {
            Some("on") => "on",
            Some("off") => "off",
            _ => "auto",
        }
    }

    pub fn effective_code_opener(&self) -> &str {
        match self.files.code_opener.as_deref().map(str::trim) {
            Some("editor") => "editor",
            _ => "browser",
        }
    }
}

pub fn parse_color(raw: &str) -> Option<Color> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "mint" => Some(theme::MINT),
        "blue" => Some(theme::BLUE),
        "rose" => Some(theme::ROSE),
        "amber" => Some(theme::AMBER),
        "coral" => Some(theme::CORAL),
        hex if hex.starts_with('#') && hex.len() == 7 => {
            let r = u8::from_str_radix(&hex[1..3], 16).ok()?;
            let g = u8::from_str_radix(&hex[3..5], 16).ok()?;
            let b = u8::from_str_radix(&hex[5..7], 16).ok()?;
            Some(Color::Rgb(r, g, b))
        }
        _ => None,
    }
}

pub fn configured_agents() -> Vec<String> {
    snapshot().configured_agents()
}

pub fn default_agent() -> String {
    snapshot().effective_default_agent()
}

pub fn default_worktree() -> bool {
    snapshot().default_worktree
}

pub fn switchable_agents() -> Vec<String> {
    snapshot().switchable_agents()
}

pub fn project_color_override(project: &str) -> Option<Color> {
    snapshot().project_color_override(project)
}

pub fn harness_supports_worktree(agent: &str) -> bool {
    snapshot().harness_supports_worktree(agent)
}

pub fn harness_native_bidi(agent: &str) -> bool {
    snapshot().harness_native_bidi(agent)
}

pub fn harness_is_gpu_slot(agent: &str) -> bool {
    snapshot().harness_is_gpu_slot(agent)
}

pub fn harness_is_claude_like(agent: &str) -> bool {
    snapshot().harness_is_claude_like(agent)
}

pub fn gpu_harnesses() -> Vec<(String, String)> {
    snapshot().gpu_harnesses()
}

pub fn has_gpu_harness() -> bool {
    snapshot().has_gpu_harness()
}

pub fn harness_tag(agent: &str) -> String {
    snapshot().harness_tag(agent)
}

pub fn sound_enabled() -> bool {
    snapshot().sound.enabled
}

pub fn sound_volume() -> f32 {
    snapshot().sound.volume
}

pub fn sound_background_only() -> bool {
    snapshot().sound.background_only
}

pub fn bidi_mode() -> String {
    snapshot().effective_bidi_mode().to_string()
}

pub fn code_opener() -> String {
    snapshot().effective_code_opener().to_string()
}

pub fn editor_cmd() -> Option<String> {
    snapshot()
        .files
        .editor_cmd
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn browser_override() -> Option<String> {
    snapshot()
        .files
        .browser
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_uses_standard_four_harnesses_without_gpu_slot() {
        let cfg = UserConfig::default();
        assert_eq!(cfg.configured_agents(), vec!["claude", "agy", "codex", "opencode"]);
        assert_eq!(cfg.effective_default_agent(), "claude");
        assert!(!cfg.default_worktree);
        assert!(cfg.harness_supports_worktree("claude"));
        assert!(!cfg.harness_supports_worktree("agy"));
        assert!(cfg.harness_native_bidi("claude"));
        assert!(!cfg.harness_native_bidi("codex"));
        assert!(!cfg.has_gpu_harness());
        assert_eq!(cfg.harness_tag("claude"), "cl");
        assert_eq!(cfg.harness_tag("agy"), "ag");
        assert_eq!(cfg.harness_tag("custom"), "cu");
        assert_eq!(cfg.effective_bidi_mode(), "auto");
        assert_eq!(cfg.effective_code_opener(), "browser");
    }

    #[test]
    fn parses_custom_harness_and_project_colors_from_json() {
        let raw = r##"{
            "owner": "Alex",
            "default_agent": "local-llm",
            "default_worktree": true,
            "bidi": "off",
            "project_colors": {
                "webapp": "rose",
                "api": "#12AB34"
            },
            "harnesses": {
                "local-llm": {
                    "binary": "claude-local",
                    "extra_args": ["--model", "qwen"],
                    "claude_like": true,
                    "exclusive_slot": "gpu",
                    "health_url": "http://127.0.0.1:8080/health",
                    "label": "Local GPU",
                    "tag": "lg"
                }
            },
            "files": {
                "code_opener": "editor",
                "editor_cmd": "code -g {path}:{line}"
            },
            "future_unknown_key": 42
        }"##;
        let cfg = parse_config(raw);
        assert_eq!(cfg.owner.as_deref(), Some("Alex"));
        assert_eq!(cfg.effective_default_agent(), "local-llm");
        assert!(cfg.default_worktree);
        assert_eq!(cfg.effective_bidi_mode(), "off");
        assert_eq!(cfg.effective_code_opener(), "editor");
        assert_eq!(cfg.files.editor_cmd.as_deref(), Some("code -g {path}:{line}"));
        assert_eq!(cfg.project_color_override("webapp"), Some(theme::ROSE));
        assert_eq!(cfg.project_color_override("api"), Some(Color::Rgb(0x12, 0xAB, 0x34)));
        assert_eq!(cfg.project_color_override("unknown"), None);
        assert!(cfg.configured_agents().contains(&"local-llm".to_string()));
        assert_eq!(
            cfg.switchable_agents(),
            vec!["claude", "codex", "agy", "local-llm"]
        );
        assert!(cfg.harness_supports_worktree("local-llm"));
        assert!(cfg.harness_native_bidi("local-llm"));
        assert!(cfg.harness_is_gpu_slot("local-llm"));
        assert!(cfg.has_gpu_harness());
        assert_eq!(cfg.gpu_harnesses(), vec![("local-llm".into(), "Local GPU".into())]);
        assert_eq!(cfg.harness_tag("local-llm"), "lg");
        assert!(cfg.sound.enabled);

        // Round-trip serialization preserves unknown keys and all custom harness properties.
        let serialized = serde_json::to_string_pretty(&cfg).unwrap();
        let reparsed = parse_config(&serialized);
        assert_eq!(reparsed, cfg);
        assert_eq!(
            reparsed.extra.get("future_unknown_key"),
            Some(&serde_json::json!(42))
        );
    }
}
