use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::OnceLock;

use ratatui::style::Color;
use serde::Deserialize;

use crate::theme;

pub const DEFAULT_AGENTS: [&str; 4] = ["claude", "agy", "codex", "opencode"];
pub const DEFAULT_SWITCHABLE: [&str; 3] = ["claude", "codex", "agy"];

#[derive(Debug, Clone, Default, Deserialize)]
pub struct HarnessConfig {
    #[serde(default)]
    pub claude_like: Option<bool>,
    #[serde(default)]
    pub worktree: Option<bool>,
    #[serde(default)]
    pub native_bidi: Option<bool>,
    #[serde(default)]
    pub exclusive_slot: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub tag: Option<String>,
}

fn default_true() -> bool {
    true
}

fn default_sound_volume() -> f32 {
    1.0
}

#[derive(Debug, Clone, Deserialize)]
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

#[derive(Debug, Clone, Default, Deserialize)]
pub struct UserConfig {
    #[serde(default)]
    pub project_colors: HashMap<String, String>,
    #[serde(default)]
    pub harnesses: HashMap<String, HarnessConfig>,
    #[serde(default)]
    pub sound: SoundConfig,
}

static USER_CONFIG: OnceLock<UserConfig> = OnceLock::new();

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

pub fn user_config() -> &'static UserConfig {
    USER_CONFIG.get_or_init(|| {
        config_file()
            .and_then(|path| std::fs::read_to_string(path).ok())
            .map(|raw| parse_config(&raw))
            .unwrap_or_default()
    })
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
    user_config().configured_agents()
}

pub fn switchable_agents() -> Vec<String> {
    user_config().switchable_agents()
}

pub fn project_color_override(project: &str) -> Option<Color> {
    user_config().project_color_override(project)
}

pub fn harness_supports_worktree(agent: &str) -> bool {
    user_config().harness_supports_worktree(agent)
}

pub fn harness_native_bidi(agent: &str) -> bool {
    user_config().harness_native_bidi(agent)
}

pub fn harness_is_gpu_slot(agent: &str) -> bool {
    user_config().harness_is_gpu_slot(agent)
}

pub fn harness_is_claude_like(agent: &str) -> bool {
    user_config().harness_is_claude_like(agent)
}

pub fn gpu_harnesses() -> Vec<(String, String)> {
    user_config().gpu_harnesses()
}

pub fn has_gpu_harness() -> bool {
    user_config().has_gpu_harness()
}

pub fn harness_tag(agent: &str) -> String {
    user_config().harness_tag(agent)
}

pub fn sound_enabled() -> bool {
    user_config().sound.enabled
}

pub fn sound_volume() -> f32 {
    user_config().sound.volume
}

pub fn sound_background_only() -> bool {
    user_config().sound.background_only
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_uses_standard_four_harnesses_without_gpu_slot() {
        let cfg = UserConfig::default();
        assert_eq!(cfg.configured_agents(), vec!["claude", "agy", "codex", "opencode"]);
        assert!(cfg.harness_supports_worktree("claude"));
        assert!(!cfg.harness_supports_worktree("agy"));
        assert!(cfg.harness_native_bidi("claude"));
        assert!(!cfg.harness_native_bidi("codex"));
        assert!(!cfg.has_gpu_harness());
        assert_eq!(cfg.harness_tag("claude"), "cl");
        assert_eq!(cfg.harness_tag("agy"), "ag");
        assert_eq!(cfg.harness_tag("custom"), "cu");
    }

    #[test]
    fn parses_custom_harness_and_project_colors_from_json() {
        let raw = r##"{
            "owner": "Alex",
            "project_colors": {
                "webapp": "rose",
                "api": "#12AB34"
            },
            "harnesses": {
                "local-llm": {
                    "binary": "claude-local",
                    "claude_like": true,
                    "exclusive_slot": "gpu",
                    "health_url": "http://127.0.0.1:8080/health",
                    "label": "Local GPU",
                    "tag": "lg"
                }
            }
        }"##;
        let cfg = parse_config(raw);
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
        assert!(!cfg.sound.background_only);

        let sound_cfg = parse_config(
            r#"{"sound": {"enabled": false, "volume": 0.6, "background_only": true}}"#,
        );
        assert!(!sound_cfg.sound.enabled);
        assert!((sound_cfg.sound.volume - 0.6).abs() < 0.01);
        assert!(sound_cfg.sound.background_only);
    }
}
