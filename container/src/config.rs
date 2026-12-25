use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(not(test))]
use std::sync::{OnceLock, RwLock};

use ratatui::style::Color;
use serde::de::{self, Deserializer, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};

use crate::theme;

pub const DEFAULT_AGENTS: [&str; 6] = ["claude", "agy", "codex", "gemini", "opencode", "pi"];
pub const DEFAULT_SWITCHABLE: [&str; 6] = ["claude", "codex", "agy", "opencode", "gemini", "pi"];
pub const PROJECT_COLOR_CHOICES: [&str; 6] = ["auto", "mint", "blue", "rose", "amber", "coral"];
pub const BIDI_MODES: [&str; 3] = ["auto", "on", "off"];
pub const CODE_OPENERS: [&str; 2] = ["browser", "editor"];
pub const DEFAULT_EDITOR_CMD: &str = "code -g {path}:{line}";

static ATOMIC_SEQ: AtomicU64 = AtomicU64::new(0);

/// Deserialize an optional string loosely (accepting null, strings, numbers, bools) so
/// configs that Python's `bin/desk` accepts never fail to parse in Rust.
fn deserialize_opt_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let val: Option<serde_json::Value> = Option::deserialize(deserializer)?;
    Ok(match val {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(s)) => Some(s),
        Some(serde_json::Value::Number(n)) => Some(n.to_string()),
        Some(serde_json::Value::Bool(b)) => Some(b.to_string()),
        Some(_) => None,
    })
}

fn deserialize_opt_usize<'de, D>(deserializer: D) -> Result<Option<usize>, D::Error>
where
    D: Deserializer<'de>,
{
    let val = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(match val {
        Some(serde_json::Value::Number(n)) => n.as_u64().map(|v| v as usize),
        Some(serde_json::Value::String(s)) => s.trim().parse::<usize>().ok(),
        _ => None,
    })
}

fn deserialize_loose_env<'de, D>(deserializer: D) -> Result<BTreeMap<String, String>, D::Error>
where
    D: Deserializer<'de>,
{
    let val = Option::<serde_json::Value>::deserialize(deserializer)?;
    let Some(serde_json::Value::Object(map)) = val else {
        return Ok(BTreeMap::new());
    };
    let mut out = BTreeMap::new();
    for (k, v) in map {
        let s = match v {
            serde_json::Value::String(s) => s,
            serde_json::Value::Bool(b) => b.to_string(),
            serde_json::Value::Number(n) => n.to_string(),
            _ => continue,
        };
        out.insert(k, s);
    }
    Ok(out)
}

/// Deserialize `extra_args` loosely like Python's `[str(a) for a in extra_args]`,
/// accepting strings, numbers, and booleans (ignoring `null`).
fn deserialize_loose_args<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    struct LooseArgsVisitor;

    impl<'de> Visitor<'de> for LooseArgsVisitor {
        type Value = Vec<String>;

        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a list of command-line arguments or null")
        }

        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(Vec::new())
        }

        fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(Vec::new())
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut out = Vec::new();
            while let Some(v) = seq.next_element::<serde_json::Value>()? {
                match v {
                    serde_json::Value::String(s) => out.push(s),
                    serde_json::Value::Number(n) => out.push(n.to_string()),
                    serde_json::Value::Bool(b) => out.push(b.to_string()),
                    serde_json::Value::Null => {}
                    other => out.push(other.to_string()),
                }
            }
            Ok(out)
        }
    }

    deserializer.deserialize_any(LooseArgsVisitor)
}

fn deserialize_bool_or_false<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<bool>::deserialize(deserializer)?.unwrap_or(false))
}

fn deserialize_bool_or_true<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<bool>::deserialize(deserializer)?.unwrap_or(true))
}

fn deserialize_f32_or_one<'de, D>(deserializer: D) -> Result<f32, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<f32>::deserialize(deserializer)?.unwrap_or(1.0))
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct HarnessConfig {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_opt_string"
    )]
    pub binary: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "deserialize_loose_args"
    )]
    pub extra_args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_like: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agy_like: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opencode_like: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gemini_like: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pi_like: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub switchable: Option<bool>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_opt_string"
    )]
    pub prompt_flag: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "deserialize_loose_args"
    )]
    pub resume_args: Vec<String>,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "deserialize_loose_args"
    )]
    pub yolo_args: Vec<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_opt_string"
    )]
    pub busy_pattern: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_opt_usize"
    )]
    pub wall_trim_bottom: Option<usize>,
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        deserialize_with = "deserialize_loose_env"
    )]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_bidi: Option<bool>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_opt_string"
    )]
    pub exclusive_slot: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_opt_string"
    )]
    pub health_url: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_opt_string"
    )]
    pub label: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_opt_string"
    )]
    pub tag: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl HarnessConfig {
    pub fn is_empty(&self) -> bool {
        self.binary.is_none()
            && self.extra_args.is_empty()
            && self.claude_like.is_none()
            && self.agy_like.is_none()
            && self.opencode_like.is_none()
            && self.gemini_like.is_none()
            && self.pi_like.is_none()
            && self.switchable.is_none()
            && self.prompt_flag.is_none()
            && self.resume_args.is_empty()
            && self.yolo_args.is_empty()
            && self.busy_pattern.is_none()
            && self.wall_trim_bottom.is_none()
            && self.env.is_empty()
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
    #[serde(
        default = "default_true",
        deserialize_with = "deserialize_bool_or_true"
    )]
    pub enabled: bool,
    #[serde(
        default = "default_sound_volume",
        deserialize_with = "deserialize_f32_or_one"
    )]
    pub volume: f32,
    #[serde(default, deserialize_with = "deserialize_bool_or_false")]
    pub background_only: bool,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl Default for SoundConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            volume: 1.0,
            background_only: false,
            extra: BTreeMap::new(),
        }
    }
}

impl SoundConfig {
    fn is_default(&self) -> bool {
        self.enabled
            && (self.volume - 1.0).abs() < 0.005
            && !self.background_only
            && self.extra.is_empty()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct FilesConfig {
    /// `"browser"` (Desk `/files` or standalone HTML preview) or `"editor"`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_opt_string"
    )]
    pub code_opener: Option<String>,
    /// External editor command template when `code_opener == "editor"`, e.g. `code -g {path}:{line}`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_opt_string"
    )]
    pub editor_cmd: Option<String>,
    /// Optional browser executable override (fallback when `DESK_BROWSER` env is unset).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_opt_string"
    )]
    pub browser: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl FilesConfig {
    fn is_empty(&self) -> bool {
        self.code_opener.is_none()
            && self.editor_cmd.is_none()
            && self.browser.is_none()
            && self.extra.is_empty()
    }
}

pub const DEFAULT_VOICE_PROVIDER: &str = "openrouter";
pub const DEFAULT_VOICE_MODEL_OPENROUTER: &str = "google/gemini-3.8-flash";
pub const DEFAULT_VOICE_MODEL_GEMINI: &str = "gemini-2.5-flash";
pub const DEFAULT_VOICE_MODEL_WHISPER_LOCAL: &str = "whisper-1";
pub const DEFAULT_VOICE_WHISPER_URL: &str = "http://127.0.0.1:2023/v1/audio/transcriptions";
pub const DEFAULT_VOICE_LANGUAGE: &str = "auto";
pub const DEFAULT_VOICE_MAX_SECS: u32 = 120;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct VoiceConfig {
    #[serde(
        default = "default_true",
        deserialize_with = "deserialize_bool_or_true"
    )]
    pub enabled: bool,
    /// `"openrouter"` (default), `"gemini"` (direct Google Gemini API), or `"whisper-local"` (local OpenAI-compatible STT).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_opt_string"
    )]
    pub provider: Option<String>,
    /// Model ID, e.g. `google/gemini-3.8-flash`, `gemini-2.5-flash`, or `whisper-1`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_opt_string"
    )]
    pub model: Option<String>,
    /// Optional model ID for per-project vocabulary seeding (default: `deepseek/deepseek-v4.1-flash-1214`).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_opt_string"
    )]
    pub vocab_model: Option<String>,
    /// Optional API key override (when unset, falls back to `$OPENROUTER_API_KEY` / `$GEMINI_API_KEY`).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_opt_string"
    )]
    pub api_key: Option<String>,
    /// Optional OpenAI-compatible transcription endpoint for `"whisper-local"` (falls back to `$WHISPER_URL` or `http://127.0.0.1:2023/v1/audio/transcriptions`).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_opt_string"
    )]
    pub whisper_url: Option<String>,
    /// Language hint: `"auto"` (Arabic + English code-switching), `"en"`, `"ar-EG"`, or custom.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_opt_string"
    )]
    pub language: Option<String>,
    /// Comma-separated spelling hints (project names, technical terms).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_opt_string"
    )]
    pub vocabulary: Option<String>,
    /// Optional microphone / input device name (e.g. Windows DirectShow or PulseAudio source).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_opt_string"
    )]
    pub input_device: Option<String>,
    /// When true, automatically press Enter after pasting the transcript (default: false).
    #[serde(
        default,
        skip_serializing_if = "is_false",
        deserialize_with = "deserialize_bool_or_false"
    )]
    pub auto_send: bool,
    /// Maximum recording duration in seconds (default: 120).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_seconds: Option<u32>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl Default for VoiceConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            provider: None,
            model: None,
            vocab_model: None,
            api_key: None,
            whisper_url: None,
            language: None,
            vocabulary: None,
            input_device: None,
            auto_send: false,
            max_seconds: None,
            extra: BTreeMap::new(),
        }
    }
}

impl VoiceConfig {
    pub fn enabled_option(&self, option: &str) -> bool {
        self.extra.get(option).and_then(serde_json::Value::as_bool) == Some(true)
    }

    pub fn is_default(&self) -> bool {
        self.enabled
            && self.provider.is_none()
            && self.model.is_none()
            && self.vocab_model.is_none()
            && self.api_key.is_none()
            && self.whisper_url.is_none()
            && self.language.is_none()
            && self.vocabulary.is_none()
            && self.input_device.is_none()
            && !self.auto_send
            && self.max_seconds.is_none()
            && self.extra.is_empty()
    }

    pub fn effective_provider(&self) -> &'static str {
        match self
            .provider
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some("gemini") | Some("google") => "gemini",
            Some("whisper-local") | Some("whisper") | Some("local") => "whisper-local",
            _ => DEFAULT_VOICE_PROVIDER,
        }
    }

    pub fn requires_api_key(&self) -> bool {
        self.effective_provider() != "whisper-local"
    }

    pub fn effective_whisper_url(&self) -> String {
        if let Some(u) = self
            .whisper_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return u.to_string();
        }
        if let Ok(u) = std::env::var("WHISPER_URL") {
            let trimmed = u.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
        DEFAULT_VOICE_WHISPER_URL.to_string()
    }

    pub fn effective_model(&self) -> String {
        if let Some(m) = self
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return m.to_string();
        }
        match self.effective_provider() {
            "gemini" => DEFAULT_VOICE_MODEL_GEMINI.to_string(),
            "whisper-local" => DEFAULT_VOICE_MODEL_WHISPER_LOCAL.to_string(),
            _ => DEFAULT_VOICE_MODEL_OPENROUTER.to_string(),
        }
    }

    pub fn effective_language(&self) -> String {
        self.language
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_VOICE_LANGUAGE)
            .to_string()
    }

    pub fn effective_max_seconds(&self) -> u32 {
        self.max_seconds
            .unwrap_or(DEFAULT_VOICE_MAX_SECS)
            .clamp(10, 300)
    }

    /// Resolve API key + human-readable source label (`"config"`, `"$OPENROUTER_API_KEY"`, etc.).
    pub fn resolved_api_key(&self) -> Option<(String, &'static str)> {
        if let Some(k) = self
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some((k.to_string(), "config"));
        }
        if self.effective_provider() == "whisper-local" {
            return None;
        }
        if self.effective_provider() == "gemini" {
            if let Ok(k) = std::env::var("GEMINI_API_KEY")
                && !k.trim().is_empty()
            {
                return Some((k.trim().to_string(), "$GEMINI_API_KEY"));
            }
            if let Ok(k) = std::env::var("GOOGLE_API_KEY")
                && !k.trim().is_empty()
            {
                return Some((k.trim().to_string(), "$GOOGLE_API_KEY"));
            }
            None
        } else if let Ok(k) = std::env::var("OPENROUTER_API_KEY")
            && !k.trim().is_empty()
        {
            Some((k.trim().to_string(), "$OPENROUTER_API_KEY"))
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct UserConfig {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_opt_string"
    )]
    pub owner: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_opt_string"
    )]
    pub default_agent: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "is_false",
        deserialize_with = "deserialize_bool_or_false"
    )]
    pub default_worktree: bool,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_opt_string"
    )]
    pub bidi: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub project_colors: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub project_order: Vec<String>,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "deserialize_loose_args"
    )]
    pub agent_order: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub harnesses: BTreeMap<String, HarnessConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_check: Option<bool>,
    #[serde(default, skip_serializing_if = "SoundConfig::is_default")]
    pub sound: SoundConfig,
    #[serde(default, skip_serializing_if = "FilesConfig::is_empty")]
    pub files: FilesConfig,
    #[serde(default, skip_serializing_if = "VoiceConfig::is_default")]
    pub voice: VoiceConfig,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

#[cfg(not(test))]
static USER_CONFIG: OnceLock<RwLock<UserConfig>> = OnceLock::new();

#[cfg(test)]
thread_local! {
    static TEST_CONFIG: std::cell::RefCell<UserConfig> = std::cell::RefCell::new(UserConfig::default());
    static TEST_CONFIG_PATH: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
    static TEST_PROJECTS_PATH: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub fn set_test_config_path(path: Option<PathBuf>) {
    TEST_CONFIG_PATH.with(|cell| *cell.borrow_mut() = path);
}

#[cfg(test)]
pub fn set_test_projects_path(path: Option<PathBuf>) {
    TEST_PROJECTS_PATH.with(|cell| *cell.borrow_mut() = path);
}

pub fn config_file() -> Option<PathBuf> {
    #[cfg(test)]
    {
        TEST_CONFIG_PATH.with(|cell| cell.borrow().clone())
    }
    #[cfg(not(test))]
    {
        if let Ok(h) = std::env::var("DESK_HOME")
            && !h.is_empty()
        {
            return Some(PathBuf::from(h).join("config.json"));
        }
        std::env::var("HOME")
            .ok()
            .filter(|h| !h.is_empty())
            .map(|h| {
                PathBuf::from(h)
                    .join(".config")
                    .join("desk")
                    .join("config.json")
            })
    }
}

fn projects_target_file() -> Option<PathBuf> {
    #[cfg(test)]
    {
        TEST_PROJECTS_PATH.with(|cell| cell.borrow().clone())
    }
    #[cfg(not(test))]
    {
        Some(crate::desk_api::projects_file())
    }
}

pub fn parse_config_strict(raw: &str) -> Result<UserConfig, String> {
    serde_json::from_str::<UserConfig>(raw).map_err(|e| {
        format!(
            "Invalid config.json (line {}, col {}): {e}",
            e.line(),
            e.column()
        )
    })
}

fn read_disk_config(path: &Path) -> Result<Option<UserConfig>, String> {
    match std::fs::read_to_string(path) {
        Ok(raw) => {
            if raw.trim().is_empty() {
                return Ok(Some(UserConfig::default()));
            }
            parse_config_strict(&raw).map(Some)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("Could not read {}: {e}", path.display())),
    }
}

#[cfg(not(test))]
fn config_lock() -> &'static RwLock<UserConfig> {
    USER_CONFIG.get_or_init(|| {
        let initial = config_file()
            .and_then(|path| read_disk_config(&path).ok().flatten())
            .unwrap_or_default();
        RwLock::new(initial)
    })
}

/// Zero-clone read access to the active in-memory config (fast enough for every render frame).
pub fn with_config<R>(f: impl FnOnce(&UserConfig) -> R) -> R {
    #[cfg(test)]
    {
        TEST_CONFIG.with(|cell| f(&cell.borrow()))
    }
    #[cfg(not(test))]
    {
        match config_lock().read() {
            Ok(guard) => f(&guard),
            Err(_) => f(&UserConfig::default()),
        }
    }
}

pub fn snapshot() -> UserConfig {
    with_config(Clone::clone)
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

/// Reload `config.json` from disk into memory so external edits (e.g. from `[o]` or another
/// `desk-ui` instance) are immediately visible. Returns `Err` if `config.json` exists on disk
/// with malformed JSON, leaving the current in-memory config untouched.
pub fn reload_from_disk() -> Result<UserConfig, String> {
    let Some(path) = config_file() else {
        return Ok(snapshot());
    };
    let disk = read_disk_config(&path)?;
    let cfg = disk.unwrap_or_default();
    apply_in_memory(cfg.clone());
    Ok(cfg)
}

fn cleanup_for_save(cfg: &mut UserConfig) {
    cfg.harnesses.retain(|k, v| {
        !k.trim().is_empty() && (!DEFAULT_AGENTS.contains(&k.as_str()) || !v.is_empty())
    });
    cfg.project_colors
        .retain(|k, v| !k.trim().is_empty() && !v.trim().is_empty() && v.trim() != "auto");
    if cfg.update_check == Some(true) {
        cfg.update_check = None;
    }
    let mut seen_order = std::collections::HashSet::new();
    cfg.project_order = cfg
        .project_order
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && seen_order.insert(s.clone()))
        .collect();
}

/// Read the latest `config.json` from disk, apply a targeted mutation, write atomically, and
/// hot-apply in memory.
///
/// - Refuses to overwrite an existing `config.json` that fails to parse (preventing silent data loss).
/// - Re-reads disk before applying `mutate` so external edits made via `[o]` or another process
///   are preserved instead of clobbered.
pub fn mutate_and_save<F>(mutate: F) -> Result<UserConfig, String>
where
    F: FnOnce(&mut UserConfig) -> Result<(), String>,
{
    if let Some(path) = config_file() {
        let _guard = crate::persist::lock_file(&path.with_file_name(".config.lock"))?;
        let mut cfg = read_disk_config(&path)?.unwrap_or_default();
        mutate(&mut cfg)?;
        cleanup_for_save(&mut cfg);
        write_json_atomic(&path, &cfg)?;
        apply_in_memory(cfg.clone());
        Ok(cfg)
    } else {
        let mut cfg = snapshot();
        mutate(&mut cfg)?;
        cleanup_for_save(&mut cfg);
        apply_in_memory(cfg.clone());
        Ok(cfg)
    }
}

/// Read-modify-write `projects.json` against the latest file on disk so concurrent `desk project`
/// changes are preserved and a malformed `projects.json` is never overwritten.
pub fn mutate_projects_and_save<F>(mutator: F) -> Result<BTreeMap<String, String>, String>
where
    F: FnOnce(&mut BTreeMap<String, String>) -> Result<(), String>,
{
    let Some(path) = projects_target_file() else {
        let mut map = BTreeMap::new();
        mutator(&mut map)?;
        return Ok(map);
    };
    let _guard = crate::persist::lock_file(&path.with_file_name(".config.lock"))?;
    let mut map: BTreeMap<String, String> = match std::fs::read_to_string(&path) {
        Ok(raw) if raw.trim().is_empty() => BTreeMap::new(),
        Ok(raw) => serde_json::from_str(&raw)
            .map_err(|e| format!("Invalid projects.json (fix syntax before saving): {e}"))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
        Err(e) => return Err(format!("Could not read {}: {e}", path.display())),
    };
    mutator(&mut map)?;
    write_json_atomic(&path, &map)?;
    Ok(map)
}

fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    // Follow symlinks (e.g. GNU stow / dotfiles repos) so atomic rename updates the target
    // file rather than replacing the symlink with a plain file.
    let target = match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
        }
        _ => path.to_path_buf(),
    };
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Could not create {}: {e}", parent.display()))?;
    }
    let json = serde_json::to_string_pretty(value)
        .map_err(|e| format!("Could not serialize JSON: {e}"))?;
    let seq = ATOMIC_SEQ.fetch_add(1, Ordering::Relaxed);
    let partial = target.with_extension(format!("partial.{}.{seq}", std::process::id()));
    crate::persist::write_private(&partial, format!("{json}\n").as_bytes())
        .map_err(|e| format!("Could not write {}: {e}", partial.display()))?;
    if let Err(e) = std::fs::rename(&partial, &target) {
        let _ = std::fs::remove_file(&partial);
        return Err(format!("Could not replace {}: {e}", target.display()));
    }
    Ok(())
}

impl UserConfig {
    pub fn agent_rank(&self, agent: &str) -> usize {
        self.agent_order
            .iter()
            .position(|a| a == agent)
            .unwrap_or(usize::MAX)
    }

    fn apply_agent_order(&self, mut agents: Vec<String>) -> Vec<String> {
        if self.agent_order.is_empty() {
            return agents;
        }
        let mut sorted: Vec<(usize, String)> = agents.drain(..).enumerate().collect();
        sorted.sort_by_key(|(orig_idx, name)| (self.agent_rank(name), *orig_idx));
        sorted.into_iter().map(|(_, name)| name).collect()
    }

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
        self.apply_agent_order(agents)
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
        let mut agents: Vec<String> = DEFAULT_SWITCHABLE
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        let mut extras: Vec<String> = self
            .harnesses
            .iter()
            .filter(|(k, c)| {
                (c.claude_like == Some(true)
                    || c.agy_like == Some(true)
                    || c.opencode_like == Some(true)
                    || c.gemini_like == Some(true)
                    || c.pi_like == Some(true)
                    || c.switchable == Some(true))
                    && !DEFAULT_SWITCHABLE.contains(&k.as_str())
            })
            .map(|(k, _)| k.clone())
            .collect();
        extras.sort();
        agents.extend(extras);
        self.apply_agent_order(agents)
    }

    pub fn project_color_override(&self, project: &str) -> Option<Color> {
        let raw = self.project_colors.get(project)?.trim();
        parse_color(raw)
    }

    pub fn project_rank(&self, project: &str) -> usize {
        self.project_order
            .iter()
            .position(|p| p == project)
            .unwrap_or(usize::MAX)
    }

    pub fn compare_projects(&self, a: &str, b: &str) -> std::cmp::Ordering {
        self.project_rank(a)
            .cmp(&self.project_rank(b))
            .then_with(|| a.cmp(b))
    }

    pub fn harness_supports_worktree(&self, agent: &str) -> bool {
        if let Some(cfg) = self.harnesses.get(agent) {
            if let Some(wt) = cfg.worktree {
                return wt;
            }
            if cfg.claude_like == Some(true) || cfg.gemini_like == Some(true) {
                return true;
            }
        }
        matches!(agent, "claude" | "gemini")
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
        self.harnesses.get(agent).and_then(|c| c.claude_like) == Some(true)
    }

    pub fn harness_is_opencode_like(&self, agent: &str) -> bool {
        if let Some(flag) = self.harnesses.get(agent).and_then(|c| c.opencode_like) {
            return flag;
        }
        agent == "opencode"
    }

    pub fn harness_is_gemini_like(&self, agent: &str) -> bool {
        if let Some(flag) = self.harnesses.get(agent).and_then(|c| c.gemini_like) {
            return flag;
        }
        agent == "gemini"
    }

    pub fn harness_is_agy_like(&self, agent: &str) -> bool {
        if let Some(flag) = self.harnesses.get(agent).and_then(|c| c.agy_like) {
            return flag;
        }
        agent == "agy"
    }

    pub fn harness_is_pi_like(&self, agent: &str) -> bool {
        if let Some(flag) = self.harnesses.get(agent).and_then(|c| c.pi_like) {
            return flag;
        }
        agent == "pi"
    }

    pub fn harness_prompt_flag(&self, agent: &str) -> Option<String> {
        if let Some(flag) = self
            .harnesses
            .get(agent)
            .and_then(|c| c.prompt_flag.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(flag.to_string());
        }
        if self.harness_is_agy_like(agent) || self.harness_is_gemini_like(agent) {
            return Some("-i".to_string());
        }
        if self.harness_is_opencode_like(agent) {
            return Some("--prompt".to_string());
        }
        None
    }

    pub fn harness_busy_pattern(&self, agent: &str) -> Option<String> {
        self.harnesses
            .get(agent)
            .and_then(|c| c.busy_pattern.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }

    pub fn harness_wall_trim_bottom(&self, agent: &str) -> usize {
        self.harnesses
            .get(agent)
            .and_then(|c| c.wall_trim_bottom)
            .unwrap_or(0)
            .min(12)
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
            return tag.chars().take(5).collect();
        }
        match agent {
            "claude" => "cl".to_string(),
            "codex" => "cx".to_string(),
            "agy" => "ag".to_string(),
            "gemini" => "gm".to_string(),
            "opencode" => "oc".to_string(),
            "pi" => "pi".to_string(),
            other => {
                let short: String = other.chars().take(2).collect();
                if short.is_empty() {
                    "??".to_string()
                } else {
                    short
                }
            }
        }
    }

    pub fn harness_display_label(&self, agent: &str) -> String {
        if let Some(label) = self
            .harnesses
            .get(agent)
            .and_then(|c| c.label.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return label.to_string();
        }
        match agent {
            "claude" => "Claude".to_string(),
            "agy" => "Antigravity (agy)".to_string(),
            "codex" => "Codex".to_string(),
            "gemini" => "Gemini CLI".to_string(),
            "opencode" => "OpenCode".to_string(),
            "pi" => "Pi".to_string(),
            other => other.to_string(),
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

    pub fn effective_editor_cmd(&self) -> &str {
        self.files
            .editor_cmd
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_EDITOR_CMD)
    }

    pub fn update_check_pref(&self) -> bool {
        self.update_check != Some(false)
    }

    pub fn update_check_env_disabled() -> bool {
        std::env::var("DESK_NO_UPDATE_CHECK")
            .ok()
            .is_some_and(|raw| {
                matches!(
                    raw.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes"
                )
            })
    }

    pub fn effective_update_check(&self) -> bool {
        !Self::update_check_env_disabled() && self.update_check_pref()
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
    with_config(UserConfig::configured_agents)
}

pub fn default_agent() -> String {
    with_config(UserConfig::effective_default_agent)
}

pub fn default_worktree() -> bool {
    with_config(|c| c.default_worktree)
}

pub fn switchable_agents() -> Vec<String> {
    with_config(UserConfig::switchable_agents)
}

pub fn project_color_override(project: &str) -> Option<Color> {
    with_config(|c| c.project_color_override(project))
}

pub fn project_order() -> Vec<String> {
    with_config(|c| c.project_order.clone())
}

pub fn project_rank(project: &str) -> usize {
    with_config(|c| c.project_rank(project))
}

pub fn compare_projects(a: &str, b: &str) -> std::cmp::Ordering {
    with_config(|c| c.compare_projects(a, b))
}

fn compute_reordered_projects(
    visible_projects: &[String],
    cfg: &UserConfig,
    name: &str,
    delta: isize,
) -> Option<Vec<String>> {
    if delta == 0 || visible_projects.len() < 2 {
        return None;
    }
    let mut visible: Vec<String> = Vec::with_capacity(visible_projects.len());
    for p in visible_projects {
        if !visible.iter().any(|x| x == p) {
            visible.push(p.clone());
        }
    }
    visible.sort_by(|a, b| cfg.compare_projects(a, b));
    let pos = visible.iter().position(|p| p == name)?;
    let target = pos as isize + delta;
    if target < 0 || target >= visible.len() as isize {
        return None;
    }
    visible.swap(pos, target as usize);
    for existing in &cfg.project_order {
        if !visible.iter().any(|p| p == existing) {
            visible.push(existing.clone());
        }
    }
    Some(visible)
}

/// Move `name` up (`delta < 0`) or down (`delta > 0`) among `visible_projects`, persisting
/// `project_order` in `config.json`. Returns `Ok(None)` if already at the boundary or not found.
pub fn move_project_in_order(
    visible_projects: &[String],
    name: &str,
    delta: isize,
) -> Result<Option<UserConfig>, String> {
    if compute_reordered_projects(visible_projects, &snapshot(), name, delta).is_none() {
        return Ok(None);
    }
    let mut moved = false;
    let saved = mutate_and_save(|cfg| {
        if let Some(next_order) = compute_reordered_projects(visible_projects, cfg, name, delta) {
            cfg.project_order = next_order;
            moved = true;
        }
        Ok(())
    })?;
    Ok(if moved { Some(saved) } else { None })
}

/// Best-effort cleanup of a removed project's color and order entries from `config.json`.
pub fn remove_project_metadata(name: &str) -> Option<UserConfig> {
    if let Some(path) = config_file() {
        let disk = read_disk_config(&path).ok().flatten()?;
        if !disk.project_colors.contains_key(name) && !disk.project_order.iter().any(|p| p == name)
        {
            return Some(disk);
        }
    }
    mutate_and_save(|cfg| {
        cfg.project_colors.remove(name);
        cfg.project_order.retain(|p| p != name);
        Ok(())
    })
    .ok()
}

/// Best-effort cleanup of a removed project's entry in `runners.json` (beside `projects.json`).
pub fn remove_project_runner(name: &str) {
    let Some(proj_path) = projects_target_file() else {
        return;
    };
    let runners_path = proj_path.with_file_name("runners.json");
    let Ok(raw) = std::fs::read_to_string(&runners_path) else {
        return;
    };
    let Ok(mut map) = serde_json::from_str::<BTreeMap<String, String>>(&raw) else {
        return;
    };
    if map.remove(name).is_some() {
        let _ = write_json_atomic(&runners_path, &map);
    }
}

pub fn harness_supports_worktree(agent: &str) -> bool {
    with_config(|c| c.harness_supports_worktree(agent))
}

pub fn harness_native_bidi(agent: &str) -> bool {
    with_config(|c| c.harness_native_bidi(agent))
}

pub fn harness_is_gpu_slot(agent: &str) -> bool {
    with_config(|c| c.harness_is_gpu_slot(agent))
}

pub fn harness_is_claude_like(agent: &str) -> bool {
    with_config(|c| c.harness_is_claude_like(agent))
}

pub fn harness_is_opencode_like(agent: &str) -> bool {
    with_config(|c| c.harness_is_opencode_like(agent))
}

pub fn harness_is_gemini_like(agent: &str) -> bool {
    with_config(|c| c.harness_is_gemini_like(agent))
}

pub fn harness_is_agy_like(agent: &str) -> bool {
    with_config(|c| c.harness_is_agy_like(agent))
}

pub fn harness_is_pi_like(agent: &str) -> bool {
    with_config(|c| c.harness_is_pi_like(agent))
}

pub fn harness_prompt_flag(agent: &str) -> Option<String> {
    with_config(|c| c.harness_prompt_flag(agent))
}

pub fn harness_busy_pattern(agent: &str) -> Option<String> {
    with_config(|c| c.harness_busy_pattern(agent))
}

pub fn harness_wall_trim_bottom(agent: &str) -> usize {
    with_config(|c| c.harness_wall_trim_bottom(agent))
}

pub fn gpu_harnesses() -> Vec<(String, String)> {
    with_config(UserConfig::gpu_harnesses)
}

pub fn has_gpu_harness() -> bool {
    with_config(UserConfig::has_gpu_harness)
}

pub fn harness_tag(agent: &str) -> String {
    with_config(|c| c.harness_tag(agent))
}

pub fn harness_display_label(agent: &str) -> String {
    with_config(|c| c.harness_display_label(agent))
}

pub fn sound_enabled() -> bool {
    with_config(|c| c.sound.enabled)
}

pub fn sound_volume() -> f32 {
    with_config(|c| c.sound.volume)
}

pub fn sound_background_only() -> bool {
    with_config(|c| c.sound.background_only)
}

pub fn bidi_mode() -> String {
    with_config(|c| c.effective_bidi_mode().to_string())
}

pub fn code_opener() -> String {
    with_config(|c| c.effective_code_opener().to_string())
}

pub fn effective_editor_cmd() -> String {
    with_config(|c| c.effective_editor_cmd().to_string())
}

pub fn browser_override() -> Option<String> {
    with_config(|c| {
        c.files
            .browser
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    })
}

pub fn voice_config() -> VoiceConfig {
    with_config(|c| c.voice.clone())
}

pub fn update_check_enabled() -> bool {
    with_config(UserConfig::effective_update_check)
}

/// Split a shell-quoted argument string into words (supporting single/double quotes and backslash
/// escapes) and returning `Err` on an unterminated quote.
pub fn split_shell_words(input: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        match quote {
            Some('\'') => {
                if ch == '\'' {
                    quote = None;
                } else {
                    cur.push(ch);
                }
            }
            Some('"') => {
                if ch == '"' {
                    quote = None;
                } else if ch == '\\' {
                    match chars.peek().copied() {
                        Some(esc @ ('"' | '\\' | '$' | '`')) => {
                            chars.next();
                            cur.push(esc);
                        }
                        _ => cur.push('\\'),
                    }
                } else {
                    cur.push(ch);
                }
            }
            Some(_) => unreachable!(),
            None => match ch {
                '\'' | '"' => {
                    quote = Some(ch);
                    in_word = true;
                }
                '\\' => {
                    in_word = true;
                    if let Some(next) = chars.next() {
                        cur.push(next);
                    } else {
                        return Err("trailing backslash".into());
                    }
                }
                c if c.is_whitespace() => {
                    if in_word {
                        words.push(std::mem::take(&mut cur));
                        in_word = false;
                    }
                }
                _ => {
                    cur.push(ch);
                    in_word = true;
                }
            },
        }
    }
    if let Some(q) = quote {
        return Err(format!("unclosed {q} quote"));
    }
    if in_word {
        words.push(cur);
    }
    Ok(words)
}

/// Format CLI arguments losslessly so arguments containing spaces or quotes round-trip cleanly
/// through `split_shell_words`.
pub fn join_shell_words(words: &[String]) -> String {
    words
        .iter()
        .map(|w| {
            let needs_quote = w.is_empty()
                || w.chars()
                    .any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '\\'));
            if !needs_quote {
                w.clone()
            } else {
                let mut out = String::with_capacity(w.len() + 2);
                out.push('"');
                for ch in w.chars() {
                    if matches!(ch, '"' | '\\' | '$' | '`') {
                        out.push('\\');
                    }
                    out.push(ch);
                }
                out.push('"');
                out
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "desk-cfg-test-{}-{}-{}",
            tag,
            std::process::id(),
            ATOMIC_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn default_config_uses_standard_four_harnesses_without_gpu_slot() {
        let cfg = UserConfig::default();
        assert_eq!(
            cfg.configured_agents(),
            vec!["claude", "agy", "codex", "gemini", "opencode", "pi"]
        );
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
        assert_eq!(cfg.effective_editor_cmd(), DEFAULT_EDITOR_CMD);
        assert!(cfg.sound.enabled);
        assert!((cfg.sound.volume - 1.0).abs() < 1e-5);
        assert!(!cfg.sound.background_only);
    }

    #[test]
    fn parses_custom_harness_sound_files_and_python_loose_types_from_json() {
        let raw = r##"{
            "owner": "Alex",
            "default_agent": "local-llm",
            "default_worktree": null,
            "bidi": "off",
            "project_colors": {
                "webapp": "rose",
                "api": "#12AB34"
            },
            "harnesses": {
                "local-llm": {
                    "binary": "claude-local",
                    "extra_args": ["--ctx", 8192, "--flag", true],
                    "claude_like": true,
                    "exclusive_slot": "gpu",
                    "health_url": "http://127.0.0.1:8080/health",
                    "label": "Local GPU",
                    "tag": "lg"
                }
            },
            "sound": {
                "enabled": false,
                "volume": 0.6,
                "background_only": true,
                "future_sound_opt": "chime2"
            },
            "files": {
                "code_opener": "editor",
                "editor_cmd": "code -g {path}:{line}",
                "future_files_opt": true
            },
            "future_unknown_key": 42
        }"##;
        let cfg = parse_config_strict(raw).expect("loose Python-compatible config should parse");
        assert_eq!(cfg.owner.as_deref(), Some("Alex"));
        assert_eq!(cfg.effective_default_agent(), "local-llm");
        assert!(!cfg.default_worktree);
        assert_eq!(cfg.effective_bidi_mode(), "off");
        assert_eq!(cfg.effective_code_opener(), "editor");
        assert_eq!(
            cfg.files.editor_cmd.as_deref(),
            Some("code -g {path}:{line}")
        );
        assert_eq!(cfg.project_color_override("webapp"), Some(theme::ROSE));
        assert_eq!(
            cfg.project_color_override("api"),
            Some(Color::Rgb(0x12, 0xAB, 0x34))
        );
        assert_eq!(cfg.project_color_override("unknown"), None);
        assert_eq!(
            cfg.harnesses["local-llm"].extra_args,
            vec!["--ctx", "8192", "--flag", "true"]
        );
        assert!(cfg.configured_agents().contains(&"local-llm".to_string()));
        assert_eq!(
            cfg.switchable_agents(),
            vec![
                "claude",
                "codex",
                "agy",
                "opencode",
                "gemini",
                "pi",
                "local-llm"
            ]
        );
        assert!(cfg.harness_supports_worktree("local-llm"));
        assert!(cfg.harness_native_bidi("local-llm"));
        assert!(cfg.harness_is_gpu_slot("local-llm"));
        assert!(cfg.has_gpu_harness());
        assert_eq!(
            cfg.gpu_harnesses(),
            vec![("local-llm".into(), "Local GPU".into())]
        );
        assert_eq!(cfg.harness_tag("local-llm"), "lg");
        assert!(!cfg.sound.enabled);
        assert!((cfg.sound.volume - 0.6).abs() < 1e-5);
        assert!(cfg.sound.background_only);

        // Round-trip serialization preserves unknown keys at top-level, sound, and files.
        let serialized = serde_json::to_string_pretty(&cfg).unwrap();
        let reparsed = parse_config_strict(&serialized).unwrap();
        assert_eq!(reparsed, cfg);
        assert_eq!(
            reparsed.extra.get("future_unknown_key"),
            Some(&serde_json::json!(42))
        );
        assert_eq!(
            reparsed.sound.extra.get("future_sound_opt"),
            Some(&serde_json::json!("chime2"))
        );
        assert_eq!(
            reparsed.files.extra.get("future_files_opt"),
            Some(&serde_json::json!(true))
        );

        // Loose env values (numbers/booleans), numeric-string wall_trim_bottom, multi-char tags,
        // display labels, and custom agent_order all parse cleanly without falling back to defaults.
        let loose_raw = r##"{
            "agent_order": ["pi", "local-oc", "claude"],
            "harnesses": {
                "local-oc": {
                    "binary": "opencode-local",
                    "opencode_like": true,
                    "label": "OpenCode (Local)",
                    "tag": "⚡oc",
                    "wall_trim_bottom": "3",
                    "env": {"PORT": 8081, "DEBUG": true, "MODE": "desk"}
                }
            }
        }"##;
        let loose =
            parse_config_strict(loose_raw).expect("loose env and wall_trim_bottom must parse");
        assert_eq!(loose.harness_wall_trim_bottom("local-oc"), 3);
        assert_eq!(
            loose.harnesses["local-oc"]
                .env
                .get("PORT")
                .map(String::as_str),
            Some("8081")
        );
        assert_eq!(
            loose.harnesses["local-oc"]
                .env
                .get("DEBUG")
                .map(String::as_str),
            Some("true")
        );
        assert_eq!(loose.harness_tag("local-oc"), "⚡oc");
        assert_eq!(loose.harness_display_label("local-oc"), "OpenCode (Local)");
        assert_eq!(loose.harness_display_label("claude"), "Claude");
        let ordered = loose.configured_agents();
        assert_eq!(&ordered[..3], &["pi", "local-oc", "claude"]);
    }

    #[test]
    fn mutate_and_save_refuses_to_overwrite_malformed_config_and_preserves_external_edits() {
        let dir = temp_dir("guard");
        let cfg_path = dir.join("config.json");
        set_test_config_path(Some(cfg_path.clone()));

        // 1) Malformed JSON on disk (e.g. trailing comma while hand-editing) must NEVER be clobbered.
        let broken = "{\n  \"owner\": \"Alex\",\n}\n";
        std::fs::write(&cfg_path, broken).unwrap();
        let err = mutate_and_save(|c| {
            c.default_agent = Some("agy".into());
            Ok(())
        })
        .unwrap_err();
        assert!(err.contains("Invalid config.json"), "unexpected err: {err}");
        assert_eq!(std::fs::read_to_string(&cfg_path).unwrap(), broken);

        // 2) Valid initial config saved cleanly.
        std::fs::write(&cfg_path, "{\"owner\": \"Alex\"}\n").unwrap();
        let initial = reload_from_disk().unwrap();
        assert_eq!(initial.owner.as_deref(), Some("Alex"));

        // 3) External edit adds a custom harness and project color on disk while desk-ui is running.
        std::fs::write(
            &cfg_path,
            r#"{"owner": "Alex", "project_colors": {"webapp": "mint"}, "harnesses": {"local": {"binary": "my-llm"}}}"#,
        )
        .unwrap();

        // 4) Next Settings toggle mutates ONLY sound volume — external edits MUST survive!
        let saved = mutate_and_save(|c| {
            c.sound.volume = 0.5;
            Ok(())
        })
        .unwrap();
        assert_eq!(
            saved.project_colors.get("webapp").map(String::as_str),
            Some("mint")
        );
        assert_eq!(
            saved
                .harnesses
                .get("local")
                .and_then(|h| h.binary.as_deref()),
            Some("my-llm")
        );
        assert!((saved.sound.volume - 0.5).abs() < 1e-5);

        let on_disk = parse_config_strict(&std::fs::read_to_string(&cfg_path).unwrap()).unwrap();
        assert_eq!(on_disk, saved);

        set_test_config_path(None);
        apply_in_memory(UserConfig::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn write_json_atomic_preserves_symlink_target_and_save_projects_map_round_trips() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let dir = temp_dir("symlink");
        let real_cfg = dir.join("dotfiles-config.json");
        let link_cfg = dir.join("config.json");
        std::fs::write(&real_cfg, "{\"owner\": \"Alex\"}\n").unwrap();
        std::fs::set_permissions(&real_cfg, std::fs::Permissions::from_mode(0o600)).unwrap();
        symlink(&real_cfg, &link_cfg).unwrap();

        set_test_config_path(Some(link_cfg.clone()));
        mutate_and_save(|c| {
            c.default_agent = Some("codex".into());
            Ok(())
        })
        .unwrap();

        // Symlink itself must still be a symlink, target must contain updated JSON, mode kept.
        assert!(
            std::fs::symlink_metadata(&link_cfg)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        let target_raw = std::fs::read_to_string(&real_cfg).unwrap();
        let parsed = parse_config_strict(&target_raw).unwrap();
        assert_eq!(parsed.default_agent.as_deref(), Some("codex"));
        assert_eq!(
            std::fs::metadata(&real_cfg).unwrap().permissions().mode() & 0o777,
            0o600
        );

        // projects.json read-modify-write: preserves external edits and refuses malformed JSON.
        let proj_path = dir.join("projects.json");
        set_test_projects_path(Some(proj_path.clone()));
        let saved = mutate_projects_and_save(|m| {
            m.insert("acme".into(), "/tmp/acme".into());
            Ok(())
        })
        .unwrap();
        assert_eq!(saved.get("acme").map(String::as_str), Some("/tmp/acme"));

        // External CLI edit adds a second project while desk-ui is open.
        std::fs::write(
            &proj_path,
            "{\n  \"acme\": \"/tmp/acme\",\n  \"beta\": \"/tmp/beta\"\n}\n",
        )
        .unwrap();
        let merged = mutate_projects_and_save(|m| {
            m.insert("acme".into(), "/tmp/acme-v2".into());
            Ok(())
        })
        .unwrap();
        assert_eq!(merged.get("acme").map(String::as_str), Some("/tmp/acme-v2"));
        assert_eq!(merged.get("beta").map(String::as_str), Some("/tmp/beta"));
        let disk_projects: BTreeMap<String, String> =
            serde_json::from_str(&std::fs::read_to_string(&proj_path).unwrap()).unwrap();
        assert_eq!(disk_projects, merged);

        // Malformed projects.json must never be overwritten.
        let broken_projects = "{\n  \"acme\": \"/tmp/acme\",\n}\n";
        std::fs::write(&proj_path, broken_projects).unwrap();
        let err = mutate_projects_and_save(|m| {
            m.remove("acme");
            Ok(())
        })
        .unwrap_err();
        assert!(
            err.contains("Invalid projects.json"),
            "unexpected err: {err}"
        );
        assert_eq!(
            std::fs::read_to_string(&proj_path).unwrap(),
            broken_projects
        );

        set_test_config_path(None);
        set_test_projects_path(None);
        apply_in_memory(UserConfig::default());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
