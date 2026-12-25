use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crossterm::event::MouseEvent;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::Text;
use serde::{Deserialize, Deserializer, Serialize};

fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: Deserializer<'de>,
{
    Ok(Option::deserialize(deserializer)?.unwrap_or_default())
}
use unicode_width::UnicodeWidthStr;

use crate::git::GitSnapshot;
use crate::links::LinkHit;
use crate::modals::ModalState;
use crate::sound::BellKind;
use crate::tmux::tmux_name;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TranscriptStep {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub kind: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub label: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub text: String,
    #[serde(default)]
    pub at: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct StreamInfo {
    pub id: String,
    pub project: String,
    pub name: String,
    #[serde(default)]
    pub number: Option<usize>,
    pub agent: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub state: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub state_label: String,
    #[serde(default = "default_true")]
    pub in_desk: bool,
    #[serde(default)]
    pub attached: bool,
    #[serde(default)]
    pub touched_at: Option<i64>,
    #[serde(default)]
    pub finished_at: Option<String>,
    #[serde(default)]
    pub dir: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub doing: Option<String>,
    #[serde(default)]
    pub limit: Option<String>,
    /// Busy only for commands agy left running in the background: its own turn is over.
    #[serde(default)]
    pub background: bool,
    #[serde(default)]
    pub runner: Option<String>,
    #[serde(default)]
    pub pane: Option<String>,
    #[serde(default = "default_true")]
    pub steerable: bool,
    #[serde(default)]
    pub recent: Vec<TranscriptStep>,
    // Local enrichments (populated from tmux / registry / runtime clock):
    #[serde(skip)]
    pub tmux_session: Option<String>,
    #[serde(skip)]
    pub worktree: Option<String>,
    #[serde(skip)]
    pub busy_since: Option<Instant>,
    #[serde(skip)]
    pub finished_epoch: Option<i64>,
    #[serde(skip)]
    pub pane_in_mode: bool,
    #[serde(skip)]
    pub session_created: Option<i64>,
}

fn default_true() -> bool {
    true
}

impl StreamInfo {
    pub fn normalized_label(&self) -> &str {
        if self.state == "open" {
            return "Idle";
        }
        if !self.state_label.is_empty() {
            return &self.state_label;
        }
        derive_state_label(&self.state)
    }

    pub fn heading(&self) -> &str {
        if !self.in_desk
            && let Some(t) = self.title.as_deref()
            && !t.is_empty()
        {
            return t;
        }
        &self.name
    }

    pub fn session_target(&self) -> Option<String> {
        if let Some(s) = &self.tmux_session {
            return Some(s.clone());
        }
        if self.in_desk && self.runner.as_deref() != Some("aoe") {
            return Some(tmux_name(&self.id));
        }
        None
    }

    /// Minutes since finishing — persists while Idle until the user opens, closes, or restarts the stream.
    pub fn finished_mins_ago(&self) -> Option<i64> {
        if self.normalized_label() != "Idle" {
            return None;
        }
        let finished = self
            .finished_epoch
            .or_else(|| self.finished_at.as_deref().and_then(parse_iso_unix))?;
        let ago = (unix_now() - finished).max(0);
        Some((ago / 60).max(1))
    }

    pub fn is_open_live(&self) -> bool {
        !matches!(self.normalized_label(), "Parked" | "Stopped")
    }

    pub fn urgency_rank(&self) -> u8 {
        match self.normalized_label() {
            "Needs you" => 0,
            "Working" => 1,
            "Idle" if self.finished_mins_ago().is_some() => 2,
            "Idle" if self.attached => 3,
            "Idle" => 4,
            "Parked" => 5,
            _ => 6,
        }
    }

    pub fn busy_duration_label(&self) -> Option<String> {
        if self.normalized_label() != "Working" {
            return None;
        }
        let secs = self.busy_since?.elapsed().as_secs();
        if secs < 60 {
            Some(format!("{secs}s"))
        } else {
            Some(format!("{}m{:02}s", secs / 60, secs % 60))
        }
    }
}

pub fn derive_state_label(state: &str) -> &'static str {
    if state.starts_with("needs you") || state == "waiting" {
        "Needs you"
    } else if state == "busy" || state == "working" {
        "Working"
    } else if state == "idle" || state == "open" {
        "Idle"
    } else if state == "parked" {
        "Parked"
    } else {
        "Stopped"
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ProjectInfo {
    pub name: String,
    pub dir: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SavedChat {
    pub id: String,
    pub agent: String,
    pub project: String,
    #[serde(default)]
    pub dir: String,
    pub title: String,
    #[serde(default)]
    pub preview: String,
    #[serde(default)]
    pub updated_at: i64,
    #[serde(default)]
    pub in_stream: Option<String>,
    #[serde(default)]
    pub live: bool,
    #[serde(default)]
    pub suggested_name: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct QuestionOption {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub label: String,
    #[serde(default)]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct QuestionItem {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub question: String,
    #[serde(default)]
    pub header: Option<String>,
    #[serde(default, rename = "multiSelect")]
    pub multi_select: bool,
    #[serde(default)]
    pub options: Vec<QuestionOption>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct HeldRequest {
    pub id: String,
    pub stream_id: String,
    pub status: String,
    #[serde(default)]
    pub questions: Vec<QuestionItem>,
    #[serde(default)]
    pub default_answers: Option<HashMap<String, String>>,
    #[serde(default)]
    pub deadline_at: Option<String>,
    #[serde(default)]
    pub waits_because: Option<String>,
    #[serde(default)]
    pub second_opinion: Option<String>,
    #[serde(default)]
    pub second_agrees: Option<bool>,
    #[serde(default)]
    pub inserted_at: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct QueuedDirective {
    pub id: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub directive_id: String,
    pub stream_id: String,
    #[serde(default)]
    pub from: Option<String>,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default)]
    pub hop: Option<u32>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub summary: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub text: String,
    #[serde(default)]
    pub inserted_at: Option<String>,
}

/// Phoenix's proposal to move a stream whose plan ran out (`Desk.AutoSwitch`); it waits for a yes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct SwitchProposal {
    pub stream_id: String,
    pub from: String,
    pub to: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub why: String,
    #[serde(default)]
    pub fable_exhausted: bool,
    /// Claude models to offer, recommended first (e.g. `["opus", "sonnet"]`); empty for a plain switch.
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub models: Vec<String>,
    #[serde(default)]
    pub created_at: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct ShellRequest {
    #[serde(default)]
    pub launch: String,
    #[serde(default)]
    pub id: String,
    pub stream: String,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub cmd: String,
    #[serde(default)]
    pub note: String,
    #[serde(default = "default_true")]
    pub focus: bool,
    #[serde(default)]
    pub created_at: i64,
    /// Optional shell override (e.g. `"powershell"` on WSL2 via `desk shell --windows`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell: Option<String>,
    /// Optional case-insensitive `|`-separated pattern (`*` wildcards) to watch for in output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect: Option<String>,
    /// When true, auto-deliver command output + exit code back to `stream` upon completion.
    #[serde(default)]
    pub on_done: bool,
    /// When true, auto-paste `cmd` + Enter into the companion shell once its prompt is ready.
    #[serde(default)]
    pub auto_run: bool,
    /// When true, auto-close the companion shell drawer after watch output is delivered.
    #[serde(default)]
    pub close_on_done: bool,
}

impl ShellRequest {
    pub fn watch_spec(&self) -> Option<crate::shell_watch::ShellWatchSpec> {
        let spec = crate::shell_watch::ShellWatchSpec {
            request_id: self.id.clone(),
            stream_id: self.stream.clone(),
            expect: self.expect.clone(),
            on_done: self.on_done,
            staged: !self.sanitized_cmd().is_empty(),
            auto_run: self.auto_run,
        };
        (spec.staged && spec.is_active() && !self.launch.is_empty()).then_some(spec)
    }

    /// Strip any newline/carriage-return bytes so staging a command can NEVER auto-execute it.
    pub fn sanitized_cmd(&self) -> String {
        self.cmd
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect::<String>()
            .trim()
            .to_string()
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct UsagePace {
    pub word: Option<String>,
    pub out_at: Option<String>,
    #[serde(default)]
    pub projected: Option<f64>,
    #[serde(default)]
    pub burn_h: Option<f64>,
    #[serde(default)]
    pub burn_d: Option<f64>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct UsageWindow {
    pub name: String,
    pub used: Option<i64>,
    pub resets_at: Option<String>,
    #[serde(default)]
    pub reset: bool,
    pub detail: Option<String>,
    pub pace: Option<UsagePace>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct UsagePlan {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub read: Option<String>,
    #[serde(default)]
    pub windows: Vec<UsageWindow>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct HarnessHealth {
    #[serde(default)]
    pub online: bool,
    #[serde(default)]
    pub loaded: Option<bool>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub max_context: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct HarnessUsageRow {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub plan_id: Option<String>,
    #[serde(default)]
    pub peak_used: Option<i64>,
    #[serde(default)]
    pub streams_live: usize,
    #[serde(default)]
    pub streams_working: usize,
    #[serde(default)]
    pub streams_parked: usize,
    #[serde(default)]
    pub streams_stopped: usize,
    #[serde(default)]
    pub gpu_holder: Option<String>,
    #[serde(default)]
    pub exclusive_slot: Option<String>,
    #[serde(default)]
    pub health: Option<HarnessHealth>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct UsageAlert {
    pub key: String,
    pub text: String,
    pub until: i64,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct UsageState {
    #[serde(default)]
    pub plans: Vec<UsagePlan>,
    #[serde(default)]
    pub alerts: Vec<UsageAlert>,
    #[serde(default)]
    pub harnesses: Vec<HarnessUsageRow>,
    #[serde(default)]
    pub gpu_holder: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub generated_at: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct AlarmState {
    #[serde(default)]
    pub findings: Vec<serde_json::Value>,
    #[serde(default)]
    pub silenced_until: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct CockpitSnapshot {
    #[serde(default)]
    pub streams: Vec<StreamInfo>,
    #[serde(default)]
    pub projects: Vec<ProjectInfo>,
    #[serde(default)]
    pub requests: Vec<HeldRequest>,
    #[serde(default)]
    pub usage: UsageState,
    #[serde(default)]
    pub alarm: AlarmState,
    #[serde(default)]
    pub directives_open: usize,
    #[serde(default)]
    pub queued_directives: Vec<QueuedDirective>,
    #[serde(default)]
    pub switch_proposals: Vec<SwitchProposal>,
}

#[derive(Debug, Clone, Default)]
pub struct FleetCounts {
    pub needs_you: usize,
    pub working: usize,
    pub finished: usize,
    pub idle: usize,
    pub parked: usize,
    pub stopped: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RailRow {
    AttentionHeader(usize),
    AttentionStream(String),
    Divider,
    Spacer,
    ProjectHeader {
        name: String,
        count: usize,
        collapsed: bool,
    },
    Stream(String),
    OutsideHeader(usize),
    OutsideTab(String),
}

#[derive(Debug, Clone, Default)]
pub struct Fleet {
    pub streams: BTreeMap<String, StreamInfo>,
    pub projects: Vec<ProjectInfo>,
    pub requests: HashMap<String, HeldRequest>,
    pub usage: UsageState,
    pub alarm: AlarmState,
    pub directives_open: usize,
    pub queued_directives: Vec<QueuedDirective>,
    /// Plan-limit switch proposals waiting for the user's yes, keyed by stream id.
    pub switch_proposals: HashMap<String, SwitchProposal>,
    pub desk_connected: bool,
    /// Optional newer release version reported by cached 24h `desk update --check`.
    pub update_available: Option<String>,
    /// Unopened companion shell requests filed by agents via `desk shell` (keyed by stream id).
    pub pending_shell_requests: HashMap<String, ShellRequest>,
    /// Tracks when the user explicitly opened/viewed a stream in this session so stale snapshots
    /// never resurrect an already-seen finished checkmark until a new Working -> Idle turn completes.
    pub acknowledged_finished: HashMap<String, i64>,
    /// Queue of stream IDs newly marked seen that should be flushed asynchronously via `desk seen`.
    pub pending_seen: Vec<String>,
    /// Streams that were actively Working when tmux crashed or restarted unexpectedly.
    pub interrupted_streams: BTreeMap<String, crate::persist::TrackedRun>,
}

impl Fleet {
    /// Mark `stream_id` as seen/opened, clearing its finished checkmark and Attention badge.
    /// Returns `true` if the stream actually had an unacknowledged finished mark.
    pub fn mark_seen(&mut self, stream_id: &str) -> bool {
        let had_finished = self
            .streams
            .get(stream_id)
            .is_some_and(|s| s.finished_mins_ago().is_some());
        if let Some(s) = self.streams.get_mut(stream_id) {
            s.finished_epoch = None;
            s.finished_at = None;
        }
        if had_finished {
            self.acknowledged_finished
                .insert(stream_id.to_string(), unix_now());
            if !self.pending_seen.iter().any(|id| id == stream_id) {
                self.pending_seen.push(stream_id.to_string());
            }
        }
        had_finished
    }

    pub fn apply_snapshot(&mut self, snap: CockpitSnapshot) {
        let mut next = BTreeMap::new();
        for mut s in snap.streams {
            if let Some(prev) = self.streams.get(&s.id) {
                preserve_local_fields(&mut s, prev, &mut self.acknowledged_finished);
            } else {
                if s.normalized_label() == "Working" {
                    s.busy_since = Some(Instant::now());
                    self.acknowledged_finished.remove(&s.id);
                } else {
                    suppress_if_acknowledged(&mut s, &mut self.acknowledged_finished);
                }
            }
            next.insert(s.id.clone(), s);
        }
        self.streams = next;
        if !snap.projects.is_empty() {
            self.projects = snap.projects;
        }
        self.projects
            .sort_by(|a, b| crate::config::compare_projects(&a.name, &b.name));
        self.sync_numbers_for_project_order();
        self.requests = snap
            .requests
            .into_iter()
            .filter(|r| {
                self.streams
                    .get(&r.stream_id)
                    .is_none_or(StreamInfo::is_open_live)
            })
            .map(|r| (r.id.clone(), r))
            .collect();
        if !snap.usage.plans.is_empty() || !snap.usage.harnesses.is_empty() {
            self.apply_usage(snap.usage);
        }
        self.alarm = snap.alarm;
        self.directives_open = snap.directives_open;
        self.queued_directives = snap.queued_directives;
        self.set_switch_proposals(snap.switch_proposals);
    }

    pub fn set_switch_proposals(&mut self, list: Vec<SwitchProposal>) {
        self.switch_proposals = list.into_iter().map(|p| (p.stream_id.clone(), p)).collect();
    }

    /// A companion shell request or a plan-limit switch proposal is waiting on this stream.
    fn has_pending_action(&self, stream_id: &str) -> bool {
        self.pending_shell_requests.contains_key(stream_id)
            || self.switch_proposals.contains_key(stream_id)
    }

    pub fn apply_usage(&mut self, mut next: UsageState) {
        if next.harnesses.is_empty() && !self.usage.harnesses.is_empty() {
            next.harnesses = std::mem::take(&mut self.usage.harnesses);
            if next.gpu_holder.is_none() {
                next.gpu_holder = self.usage.gpu_holder.take();
            }
        }
        if !self.usage.plans.is_empty() {
            let prev_plans = std::mem::take(&mut self.usage.plans);
            for prev in prev_plans {
                if prev.windows.is_empty() {
                    continue;
                }
                if let Some(incoming) = next.plans.iter_mut().find(|p| p.id == prev.id) {
                    if incoming.windows.is_empty() {
                        incoming.windows = prev.windows;
                        incoming.read = prev.read;
                    }
                } else {
                    next.plans.push(prev);
                }
            }
        }
        self.usage = next;
    }

    pub fn upsert_stream(&mut self, mut s: StreamInfo) {
        if let Some(prev) = self.streams.get(&s.id) {
            preserve_local_fields(&mut s, prev, &mut self.acknowledged_finished);
        } else if s.normalized_label() == "Working" {
            s.busy_since = Some(Instant::now());
            self.acknowledged_finished.remove(&s.id);
        } else {
            suppress_if_acknowledged(&mut s, &mut self.acknowledged_finished);
        }
        if !s.is_open_live() {
            self.requests.retain(|_, r| r.stream_id != s.id);
        } else if s.normalized_label() != "Needs you" {
            self.requests.retain(|_, r| {
                r.stream_id != s.id || !matches!(r.status.as_str(), "terminal" | "released")
            });
        }
        self.streams.insert(s.id.clone(), s);
    }

    pub fn remove_stream(&mut self, id: &str) {
        self.streams.remove(id);
        self.requests.retain(|_, r| r.stream_id != id);
    }

    pub fn upsert_request(&mut self, req: HeldRequest) {
        if matches!(req.status.as_str(), "waiting" | "terminal" | "released") {
            self.requests.insert(req.id.clone(), req);
        } else {
            self.requests.remove(&req.id);
        }
    }

    pub fn counts(&self) -> FleetCounts {
        let mut c = FleetCounts::default();
        for s in self.streams.values() {
            match s.normalized_label() {
                "Needs you" => c.needs_you += 1,
                "Working" => c.working += 1,
                "Idle" if s.finished_mins_ago().is_some() => c.finished += 1,
                "Idle" => c.idle += 1,
                "Parked" => c.parked += 1,
                _ => c.stopped += 1,
            }
        }
        c
    }

    pub fn gpu_holder(&self) -> Option<&str> {
        self.streams
            .values()
            .find(|s| crate::config::harness_is_gpu_slot(&s.agent) && s.is_open_live())
            .map(|s| s.id.as_str())
    }

    pub fn harness_health(&self, agent: &str) -> Option<&HarnessHealth> {
        self.usage
            .harnesses
            .iter()
            .find(|h| h.id == agent)
            .and_then(|h| h.health.as_ref())
    }

    pub fn harness_is_gpu_slot(&self, agent: &str) -> bool {
        crate::config::harness_is_gpu_slot(agent)
            || self
                .usage
                .harnesses
                .iter()
                .any(|h| h.id == agent && h.exclusive_slot.as_deref() == Some("gpu"))
    }

    pub fn gpu_health(&self) -> Option<&HarnessHealth> {
        self.usage
            .harnesses
            .iter()
            .find(|h| h.exclusive_slot.as_deref() == Some("gpu"))
            .and_then(|h| h.health.as_ref())
    }

    pub fn has_usage_gpu_harness(&self) -> bool {
        self.usage
            .harnesses
            .iter()
            .any(|h| h.exclusive_slot.as_deref() == Some("gpu"))
    }

    /// Count how many live streams share each working folder (detects non-worktree collisions).
    pub fn checkout_collisions(&self) -> HashMap<&str, usize> {
        let mut counts: HashMap<&str, usize> = HashMap::new();
        for s in self.streams.values() {
            if s.is_open_live()
                && let Some(dir) = s.dir.as_deref()
                && !dir.is_empty()
            {
                *counts.entry(dir).or_insert(0) += 1;
            }
        }
        counts
    }

    pub fn request_for_stream(&self, stream_id: &str) -> Option<&HeldRequest> {
        let stream = self.streams.get(stream_id);
        if let Some(s) = stream
            && !s.is_open_live()
        {
            return None;
        }
        let needs_you = stream.is_none_or(|s| s.normalized_label() == "Needs you");
        self.requests
            .values()
            .filter(|r| {
                r.stream_id == stream_id
                    && (needs_you || !matches!(r.status.as_str(), "terminal" | "released"))
            })
            .max_by(|a, b| {
                a.inserted_at
                    .as_deref()
                    .unwrap_or("")
                    .cmp(b.inserted_at.as_deref().unwrap_or(""))
                    .then_with(|| a.id.cmp(&b.id))
            })
    }

    pub fn queued_directive_for_stream(&self, stream_id: &str) -> Option<&QueuedDirective> {
        self.queued_directives
            .iter()
            .find(|q| q.stream_id == stream_id)
    }

    pub fn has_queued_directive(&self, stream_id: &str) -> bool {
        self.queued_directive_for_stream(stream_id).is_some()
    }

    pub fn queued_count_for_stream(&self, stream_id: &str) -> usize {
        self.queued_directives
            .iter()
            .filter(|q| q.stream_id == stream_id)
            .count()
    }

    pub fn next_urgent(&self, except_id: Option<&str>) -> Option<String> {
        let mut candidates: Vec<&StreamInfo> = self
            .streams
            .values()
            .filter(|s| {
                Some(s.id.as_str()) != except_id
                    && (self.has_pending_action(&s.id)
                        || (s.steerable
                            && (s.normalized_label() == "Needs you"
                                || s.finished_mins_ago().is_some())))
            })
            .collect();
        candidates.sort_by(|a, b| {
            let a_shell = u8::from(!self.has_pending_action(&a.id));
            let b_shell = u8::from(!self.has_pending_action(&b.id));
            a_shell
                .cmp(&b_shell)
                .then_with(|| a.urgency_rank().cmp(&b.urgency_rank()))
                .then_with(|| a.name.cmp(&b.name))
        });
        candidates.first().map(|s| s.id.clone())
    }

    pub fn by_number(&self, num: usize) -> Option<&StreamInfo> {
        self.streams.values().find(|s| s.number == Some(num))
    }

    /// Re-number in-desk streams to match `config::project_order()` when configured, preserving
    /// relative order within each project.
    pub fn sync_numbers_for_project_order(&mut self) {
        if crate::config::project_order().is_empty() {
            return;
        }
        let mut keys: Vec<(usize, String, usize, String)> = self
            .streams
            .values()
            .filter(|s| s.in_desk)
            .map(|s| {
                (
                    crate::config::project_rank(&s.project),
                    s.project.clone(),
                    s.number.unwrap_or(usize::MAX),
                    s.id.clone(),
                )
            })
            .collect();
        keys.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
                .then_with(|| a.3.cmp(&b.3))
        });
        for (idx, (_, _, _, id)) in keys.into_iter().enumerate() {
            if let Some(s) = self.streams.get_mut(&id) {
                s.number = Some(idx + 1);
            }
        }
    }

    pub fn ranked_streams(
        &self,
        filter: &str,
        active_only: bool,
        project_filter: Option<&str>,
    ) -> Vec<&StreamInfo> {
        let q = filter.trim().to_lowercase();
        let mut list: Vec<&StreamInfo> = self
            .streams
            .values()
            .filter(|s| {
                if active_only
                    && !matches!(s.normalized_label(), "Needs you" | "Working")
                    && s.finished_mins_ago().is_none()
                {
                    return false;
                }
                if let Some(proj) = project_filter
                    && s.project != proj
                {
                    return false;
                }
                matches_query(s, &q)
            })
            .collect();
        list.sort_by(|a, b| {
            a.urgency_rank()
                .cmp(&b.urgency_rank())
                .then_with(|| a.project.cmp(&b.project))
                .then_with(|| a.name.cmp(&b.name))
        });
        list
    }

    pub fn stopped_unparked_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .streams
            .values()
            .filter(|s| s.in_desk && s.normalized_label() == "Stopped")
            .map(|s| s.id.clone())
            .collect();
        ids.sort();
        ids
    }

    pub fn inactive_open_ids(
        &self,
        keep: Option<&str>,
        keep_extra: &HashSet<String>,
    ) -> Vec<String> {
        let mut ids: Vec<String> = self
            .streams
            .values()
            .filter(|s| {
                s.in_desk
                    && keep != Some(s.id.as_str())
                    && !keep_extra.contains(&s.id)
                    && matches!(s.state.as_str(), "idle" | "agent exited")
            })
            .map(|s| s.id.clone())
            .collect();
        ids.sort();
        ids
    }

    pub fn parked_non_gpu_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .streams
            .values()
            .filter(|s| {
                s.in_desk
                    && matches!(s.state.as_str(), "parked" | "down")
                    && !crate::config::harness_is_gpu_slot(&s.agent)
            })
            .map(|s| s.id.clone())
            .collect();
        ids.sort();
        ids
    }

    pub fn rail_rows(&self, filter: &str, collapsed: &HashSet<String>) -> Vec<RailRow> {
        let q = filter.trim().to_lowercase();
        let mut rows = Vec::new();

        let mut urgent: Vec<&StreamInfo> = self
            .streams
            .values()
            .filter(|s| {
                matches_query(s, &q)
                    && (s.normalized_label() == "Needs you"
                        || s.finished_mins_ago().is_some()
                        || self.has_pending_action(&s.id))
            })
            .collect();
        urgent.sort_by(|a, b| {
            let a_shell = u8::from(!self.has_pending_action(&a.id));
            let b_shell = u8::from(!self.has_pending_action(&b.id));
            a_shell
                .cmp(&b_shell)
                .then_with(|| a.urgency_rank().cmp(&b.urgency_rank()))
                .then_with(|| a.id.cmp(&b.id))
        });
        if !urgent.is_empty() {
            rows.push(RailRow::AttentionHeader(urgent.len()));
            for s in urgent {
                rows.push(RailRow::AttentionStream(s.id.clone()));
            }
            rows.push(RailRow::Divider);
        }

        // Group desk streams by project (including registered projects with 0 streams when unfiltered).
        let mut by_project: BTreeMap<String, Vec<&StreamInfo>> = BTreeMap::new();
        if q.is_empty() {
            for p in &self.projects {
                by_project.entry(p.name.clone()).or_default();
            }
        }
        let mut outside: Vec<&StreamInfo> = Vec::new();
        for s in self.streams.values() {
            if !matches_query(s, &q) {
                continue;
            }
            if s.in_desk {
                by_project.entry(s.project.clone()).or_default().push(s);
            } else {
                outside.push(s);
            }
        }

        let mut ordered_projects: Vec<(String, Vec<&StreamInfo>)> =
            by_project.into_iter().collect();
        ordered_projects.sort_by(|a, b| crate::config::compare_projects(&a.0, &b.0));

        for (proj_idx, (project, mut list)) in ordered_projects.into_iter().enumerate() {
            if proj_idx > 0 {
                rows.push(RailRow::Spacer);
            }
            list.sort_by(|a, b| {
                a.urgency_rank()
                    .cmp(&b.urgency_rank())
                    .then(a.name.cmp(&b.name))
            });
            let is_collapsed = collapsed.contains(&project) && q.is_empty();
            rows.push(RailRow::ProjectHeader {
                name: project,
                count: list.len(),
                collapsed: is_collapsed,
            });
            if !is_collapsed {
                for s in list {
                    rows.push(RailRow::Stream(s.id.clone()));
                }
            }
        }

        if !outside.is_empty() {
            if !rows.is_empty() {
                rows.push(RailRow::Spacer);
            }
            outside.sort_by(|a, b| a.project.cmp(&b.project).then(a.heading().cmp(b.heading())));
            rows.push(RailRow::OutsideHeader(outside.len()));
            for s in outside {
                rows.push(RailRow::OutsideTab(s.id.clone()));
            }
        }

        rows
    }
}

fn suppress_if_acknowledged(next: &mut StreamInfo, ack: &mut HashMap<String, i64>) {
    if let Some(&seen_at) = ack.get(&next.id) {
        let incoming = next
            .finished_at
            .as_deref()
            .and_then(parse_iso_unix)
            .or(next.finished_epoch);
        if incoming.is_some_and(|t| t > seen_at + 1) {
            ack.remove(&next.id);
        } else {
            next.finished_at = None;
            next.finished_epoch = None;
        }
    }
}

fn preserve_local_fields(next: &mut StreamInfo, prev: &StreamInfo, ack: &mut HashMap<String, i64>) {
    if next.tmux_session.is_none() {
        next.tmux_session = prev.tmux_session.clone();
    }
    if next.worktree.is_none() {
        next.worktree = prev.worktree.clone();
    }
    if next.is_open_live() {
        if next.pane.is_none() {
            next.pane = prev.pane.clone();
        }
        if next.session_created.is_none() {
            next.session_created = prev.session_created;
        }
    } else {
        next.pane = None;
        next.session_created = None;
    }
    if !next.pane_in_mode && prev.pane_in_mode && next.is_open_live() {
        next.pane_in_mode = true;
    }
    let was_busy = prev.normalized_label() == "Working";
    let is_busy = next.normalized_label() == "Working";
    if is_busy {
        next.busy_since = prev.busy_since.or_else(|| Some(Instant::now()));
        next.finished_epoch = None;
        next.finished_at = None;
        ack.remove(&next.id);
    } else if !next.is_open_live() {
        next.busy_since = None;
        next.finished_epoch = None;
        next.finished_at = None;
        ack.remove(&next.id);
    } else {
        next.busy_since = None;
        if was_busy && next.normalized_label() == "Idle" {
            // A fresh turn just finished — always enter Attention until opened!
            ack.remove(&next.id);
            if next.finished_at.is_none() {
                next.finished_epoch = Some(unix_now());
            }
        } else if next.normalized_label() == "Idle" {
            // Carry forward an unacknowledged finished mark even if backend's 10m tmux mark aged out.
            if prev.finished_epoch.is_some()
                && next.finished_epoch.is_none()
                && next.finished_at.is_none()
            {
                next.finished_epoch = prev.finished_epoch;
            }
            suppress_if_acknowledged(next, ack);
        }
    }
}

fn matches_query(s: &StreamInfo, q: &str) -> bool {
    if q.is_empty() {
        return true;
    }
    s.id.to_lowercase().contains(q)
        || s.agent.to_lowercase().contains(q)
        || s.normalized_label().to_lowercase().contains(q)
        || s.title
            .as_deref()
            .is_some_and(|t| t.to_lowercase().contains(q))
        || s.doing
            .as_deref()
            .is_some_and(|d| d.to_lowercase().contains(q))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceMode {
    Focus,
    SplitVertical,
    SplitHorizontal,
    Wall,
    Zen,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusTarget {
    Stage(usize),
    Rail,
    Inspector,
    CompanionShell,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InspectorTab {
    Overview,
    GitDiff,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastKind {
    Info,
    Success,
    Error,
    Working,
}

#[derive(Debug, Clone)]
pub struct Toast {
    pub text: String,
    pub kind: ToastKind,
    pub expires: Option<Instant>,
}

impl Toast {
    pub fn info(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            kind: ToastKind::Info,
            expires: Some(Instant::now() + Duration::from_secs(4)),
        }
    }
    pub fn success(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            kind: ToastKind::Success,
            expires: Some(Instant::now() + Duration::from_secs(5)),
        }
    }
    pub fn error(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            kind: ToastKind::Error,
            expires: Some(Instant::now() + Duration::from_secs(7)),
        }
    }
    pub fn working(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            kind: ToastKind::Working,
            expires: None,
        }
    }
}

/// Interactive hit-regions populated on every frame for exact mouse click/scroll routing.
#[derive(Debug, Clone)]
pub enum ClickTarget {
    RailStream(String),
    RailProjectToggle(String),
    RailProjectAdd(String),
    RailNewProject,
    StageSlot(usize, Rect),
    StageQueue(String),
    WallTile(String),
    CompanionShell(Rect),
    ShellPasteCmd,
    ShellSendOutput,
    ShellDismissBanner,
    InspectorTab(InspectorTab),
    TopBarWallToggle,
    TopBarToggleRail,
    TopBarToggleZen,
    TopBarNextUrgent,
    TopBarQueue,
    TopBarUsage,
    TopBarSettings,
    SettingsModal,
    SettingsTab(crate::modals::SettingsTab),
    SettingsRow(usize),
    QueueModal,
    QueueRow(usize),
    QueuePreview,
    QueueOpen,
    QueueCancel,
    QueueNew,
    QueueClose,
    SwitchModal,
    SwitchChoice(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::enum_variant_names)]
pub enum ResizeDrag {
    RailBorder,
    InspectorBorder,
    ShellBorder,
}

#[derive(Debug, Clone)]
pub struct HitRegion {
    pub rect: Rect,
    pub target: ClickTarget,
}

#[derive(Debug, Clone)]
pub struct PendingPromptClear {
    pub stream_id: String,
    pub session_key: String,
    pub started_at: Instant,
    pub last_step_at: Instant,
    pub fallback_steps: usize,
    pub max_fallback_steps: usize,
    pub moved_to_bottom: bool,
    pub last_hash: Option<u64>,
    pub stalled_steps: usize,
}

#[derive(Debug, Clone)]
pub enum PendingPaneClick {
    Stage {
        slot_idx: usize,
        rx: u16,
        ry: u16,
        down_ev: MouseEvent,
    },
    Shell {
        rx: u16,
        ry: u16,
        down_ev: MouseEvent,
    },
}

/// Phase-2 horizontal settle after a vertical `Up`/`Down` tap jump inside a multiline prompt box.
#[derive(Debug, Clone)]
pub struct PendingTapCursor {
    pub session_key: String,
    pub target_col: usize,
    pub target_box_line: usize,
    pub deadline: Instant,
}

#[derive(Debug, Clone)]
pub struct TextSelection {
    /// Inner pane rect that bounds this selection (never bleeds across panel borders).
    pub pane: Rect,
    /// Anchor cell `(col, row)` in screen coordinates.
    pub anchor: (u16, u16),
    /// Current head cell `(col, row)` in screen coordinates.
    pub head: (u16, u16),
    /// True while left mouse button is held down.
    pub dragging: bool,
    /// True once dragged past the anchor cell or created by double/triple click.
    pub active: bool,
    /// Pending mouse-down for a Stage or Companion Shell PTY to replay if released without dragging.
    pub pending_stage_click: Option<PendingPaneClick>,
}

impl TextSelection {
    pub fn clamp(&self, col: u16, row: u16) -> (u16, u16) {
        let max_x = self
            .pane
            .x
            .saturating_add(self.pane.width)
            .saturating_sub(1);
        let max_y = self
            .pane
            .y
            .saturating_add(self.pane.height)
            .saturating_sub(1);
        (col.clamp(self.pane.x, max_x), row.clamp(self.pane.y, max_y))
    }

    /// Return `(start, end)` ordered top-to-bottom, left-to-right.
    pub fn ordered(&self) -> ((u16, u16), (u16, u16)) {
        if (self.anchor.1, self.anchor.0) <= (self.head.1, self.head.0) {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }

    pub fn contains(&self, col: u16, row: u16) -> bool {
        if !self.active || self.pane.width == 0 || self.pane.height == 0 {
            return false;
        }
        let max_x = self
            .pane
            .x
            .saturating_add(self.pane.width)
            .saturating_sub(1);
        if col < self.pane.x || col > max_x {
            return false;
        }
        let (start, end) = self.ordered();
        if row < start.1 || row > end.1 {
            return false;
        }
        if start.1 == end.1 {
            col >= start.0 && col <= end.0
        } else if row == start.1 {
            col >= start.0
        } else if row == end.1 {
            col <= end.0
        } else {
            true
        }
    }

    /// Extract selected text from the pre-BiDi logical buffer, trimming trailing spaces per line.
    /// Extract literal text from `buf` without stripping blockquote gutters.
    pub fn extract_text_raw(&self, buf: &Buffer) -> String {
        self.extract_lines(buf).0.join("\n")
    }

    /// Extract clean text from `buf`, automatically stripping Markdown blockquote left-gutter
    /// bars (`│`, `┃`, `▎`, `▏`, etc.) and joining soft-wrapped quote prose lines while leaving
    /// tables, boxed diagrams, and normal code untouched.
    pub fn extract_text(&self, buf: &Buffer) -> String {
        let (lines, pane_w) = self.extract_lines(buf);
        clean_blockquote_lines(&lines, pane_w)
    }

    fn extract_lines(&self, buf: &Buffer) -> (Vec<String>, usize) {
        if !self.active || self.pane.width == 0 || self.pane.height == 0 {
            return (Vec::new(), 0);
        }
        let area = buf.area;
        let max_buf_x = area.x.saturating_add(area.width).saturating_sub(1);
        let max_buf_y = area.y.saturating_add(area.height).saturating_sub(1);
        let pane_right = self
            .pane
            .x
            .saturating_add(self.pane.width)
            .saturating_sub(1)
            .min(max_buf_x);
        let pane_left = self.pane.x.min(max_buf_x);

        let (start, end) = self.ordered();
        let mut lines: Vec<String> = Vec::new();
        for row in start.1.min(max_buf_y)..=end.1.min(max_buf_y) {
            let x0 = if row == start.1 { start.0 } else { pane_left }.clamp(pane_left, pane_right);
            let x1 = if row == end.1 { end.0 } else { pane_right }.clamp(pane_left, pane_right);
            let mut line = String::new();
            let mut x = x0;
            while x <= x1 {
                let sym = buf[(x, row)].symbol();
                line.push_str(sym);
                let w = UnicodeWidthStr::width(sym).max(1) as u16;
                x = x.saturating_add(w);
            }
            lines.push(line.trim_end_matches(' ').to_string());
        }
        // Trim trailing completely-empty lines only when selecting across blank padding below content.
        while lines.len() > 1 && lines.last().is_some_and(String::is_empty) {
            lines.pop();
        }
        (lines, self.pane.width as usize)
    }
}

pub fn is_quote_gutter_char(ch: char) -> bool {
    matches!(ch, '│' | '┃' | '▎' | '▏' | '▍' | '▌')
}

/// If `line` starts with a Markdown blockquote left gutter (`\s*[│┃▎▏▍▌](?: .*)?`) and does NOT
/// contain a closing vertical box/table border, return `(gutter_col_chars, stripped_body)`.
fn strip_quote_gutter(line: &str) -> Option<(usize, &str)> {
    let mut lead_spaces = 0usize;
    let mut byte_idx = 0usize;
    for (idx, ch) in line.char_indices() {
        if ch == ' ' {
            lead_spaces += 1;
            continue;
        }
        if is_quote_gutter_char(ch) {
            byte_idx = idx + ch.len_utf8();
            break;
        }
        return None;
    }
    if byte_idx == 0 {
        return None;
    }
    let after = &line[byte_idx..];
    // Protect Markdown tables and boxed panels (which have a second `│`/`┃` on the same row).
    if after.chars().any(is_quote_gutter_char) {
        return None;
    }
    // Require either end-of-line or a space right after the gutter bar.
    let body = if after.is_empty() {
        ""
    } else {
        after.strip_prefix(' ')?
    };
    Some((lead_spaces, body))
}

fn looks_like_hard_break_start(line: &str) -> bool {
    let t = line.trim_start();
    if t.is_empty() {
        return true;
    }
    if t.starts_with("- ")
        || t.starts_with("* ")
        || t.starts_with("• ")
        || t.starts_with('#')
        || t.starts_with("```")
        || t.starts_with('>')
    {
        return true;
    }
    let mut chars = t.chars();
    matches!(
        (chars.next(), chars.next(), chars.next()),
        (Some('0'..='9'), Some('.' | ')'), Some(' '))
    )
}

fn join_soft_wrapped_quote(stripped: &[&str], gutter_cols: usize, pane_width: usize) -> String {
    let avail = pane_width.saturating_sub(gutter_cols + 2);
    let mut out = String::new();
    for (i, &cur) in stripped.iter().enumerate() {
        if i == 0 {
            out.push_str(cur);
            continue;
        }
        let prev = stripped[i - 1];
        let prev_len = prev.chars().count();
        let next_first_word = cur.split_whitespace().next().unwrap_or("");
        let next_word_len = next_first_word.chars().count();
        let should_join = !prev.is_empty()
            && !cur.is_empty()
            && !prev.ends_with(':')
            && !looks_like_hard_break_start(cur)
            && (avail == 0
                || prev_len + 1 + next_word_len >= avail.saturating_sub(4)
                || prev_len + 10 >= avail);
        if should_join {
            out.push(' ');
            out.push_str(cur.trim_start());
        } else {
            out.push('\n');
            out.push_str(cur);
        }
    }
    out
}

fn clean_blockquote_lines(lines: &[String], pane_width: usize) -> String {
    if lines.is_empty() {
        return String::new();
    }
    if lines.len() == 1 {
        if let Some((_, body)) = strip_quote_gutter(&lines[0]) {
            return body.to_string();
        }
        return lines[0].clone();
    }
    // Check whether every non-empty continuation line (`lines[1..]`) shares a quote gutter bar.
    let mut gutter_col: Option<usize> = None;
    let mut continuation_hits = 0usize;
    for line in &lines[1..] {
        if line.trim().is_empty() {
            continue;
        }
        let Some((col, _)) = strip_quote_gutter(line) else {
            return lines.join("\n");
        };
        if let Some(expected) = gutter_col {
            if col != expected {
                return lines.join("\n");
            }
        } else {
            gutter_col = Some(col);
        }
        continuation_hits += 1;
    }
    let Some(gcol) = gutter_col else {
        return lines.join("\n");
    };
    if continuation_hits == 0 {
        return lines.join("\n");
    }

    let mut stripped: Vec<&str> = Vec::with_capacity(lines.len());
    for (idx, line) in lines.iter().enumerate() {
        if idx == 0 {
            if let Some((_, body)) = strip_quote_gutter(line) {
                stripped.push(body);
            } else {
                // User started dragging inside the quote body (past the gutter bar) on line 0.
                stripped.push(line.as_str());
            }
        } else if line.trim().is_empty() {
            stripped.push("");
        } else if let Some((_, body)) = strip_quote_gutter(line) {
            stripped.push(body);
        } else {
            stripped.push(line.as_str());
        }
    }
    join_soft_wrapped_quote(&stripped, gcol, pane_width)
}

/// If the user clicked directly on a blockquote left-gutter bar (`│`, `┃`, `▎`, `▏`, etc.)
/// inside `pane`, locate the full contiguous quote block at that column and return
/// `(top_row, bottom_row, cleaned_text)` for 1-click copy.
pub fn extract_quote_block_at(
    buf: &Buffer,
    pane: Rect,
    col: u16,
    row: u16,
) -> Option<(u16, u16, String)> {
    if pane.width < 4 || pane.height == 0 {
        return None;
    }
    let area = buf.area;
    let max_x = area.x.saturating_add(area.width).saturating_sub(1);
    let max_y = area.y.saturating_add(area.height).saturating_sub(1);
    let pane_left = pane.x.min(max_x);
    let pane_right = pane
        .x
        .saturating_add(pane.width)
        .saturating_sub(1)
        .min(max_x);
    let pane_top = pane.y.min(max_y);
    let pane_bottom = pane
        .y
        .saturating_add(pane.height)
        .saturating_sub(1)
        .min(max_y);
    if col < pane_left || col > pane_right || row < pane_top || row > pane_bottom {
        return None;
    }

    let row_quote_body = |r: u16| -> Option<String> {
        let sym = buf[(col, r)].symbol();
        let ch = sym.chars().next()?;
        if !is_quote_gutter_char(ch) {
            return None;
        }
        // Must have only spaces to the left of `col` inside `pane`.
        for x in pane_left..col {
            if buf[(x, r)].symbol().trim() != "" {
                return None;
            }
        }
        // Collect everything to the right of `col` and reject tables/boxes with a closing bar.
        let mut after = String::new();
        let mut x = col.saturating_add(1);
        while x <= pane_right {
            let s = buf[(x, r)].symbol();
            if s.chars().any(is_quote_gutter_char) {
                return None;
            }
            after.push_str(s);
            let w = UnicodeWidthStr::width(s).max(1) as u16;
            x = x.saturating_add(w);
        }
        let trimmed = after.trim_end_matches(' ');
        if trimmed.is_empty() {
            return Some(String::new());
        }
        trimmed.strip_prefix(' ').map(str::to_string)
    };

    row_quote_body(row)?;

    let mut top = row;
    while top > pane_top && row_quote_body(top - 1).is_some() {
        top -= 1;
    }
    let mut bottom = row;
    while bottom < pane_bottom && row_quote_body(bottom + 1).is_some() {
        bottom += 1;
    }

    let bodies: Vec<String> = (top..=bottom).filter_map(row_quote_body).collect();
    if bodies.iter().all(|b| b.trim().is_empty()) {
        return None;
    }
    let refs: Vec<&str> = bodies.iter().map(String::as_str).collect();
    let gutter_cols = col.saturating_sub(pane_left) as usize;
    let text = join_soft_wrapped_quote(&refs, gutter_cols, pane.width as usize);
    let trimmed = text.trim().to_string();
    if trimmed.is_empty() {
        None
    } else {
        Some((top, bottom, trimmed))
    }
}

#[derive(Debug, Clone)]
pub struct PendingShellDelivery {
    pub request_id: String,
    pub launch: Option<String>,
    pub text: String,
    pub close_on_done: bool,
    pub created_at: Instant,
    pub next_attempt_at: Instant,
    pub retries: u8,
}

pub struct AppState {
    pub fleet: Fleet,
    pub mode: WorkspaceMode,
    pub prev_non_zen_mode: WorkspaceMode,
    pub focus: FocusTarget,
    /// Ordered stream IDs mounted into the interactive Stage slots (1 in Focus/Zen, 2–3 in Split).
    pub slots: Vec<String>,
    pub active_slot: usize,
    pub rail_cursor: usize,
    pub rail_scroll: usize,
    /// True after keyboard cursor movement so `ui/rail.rs` keeps `rail_cursor` visible;
    /// false during mouse/touch viewport scrolling so the sidebar scrolls freely like the main chat.
    pub rail_follow_cursor: bool,
    pub rail_filter: String,
    pub filtering_rail: bool,
    pub collapsed_projects: HashSet<String>,
    pub show_rail: bool,
    pub show_inspector: bool,
    /// Per-stream companion shell open state (stream IDs whose bottom shell drawer is open).
    pub open_companion_shells: HashSet<String>,
    /// When true while Rail is focused (e.g. right after closing the active stream), keep the
    /// hovered stream in read-only frosted skim preview even if `ensure_slot_populated` mounted it.
    pub rail_skim_force: bool,
    pub rail_width: Option<u16>,
    pub inspector_width: Option<u16>,
    pub shell_height: Option<u16>,
    pub resize_drag: Option<ResizeDrag>,
    pub last_left_down: Option<(u16, u16)>,
    pub inspector_tab: InspectorTab,
    pub inspector_scroll: u16,
    /// Maximum valid scroll offset computed during the last Inspector render (prevents overshoot).
    pub inspector_max_scroll: u16,
    pub git_cache: HashMap<String, GitSnapshot>,
    pub wall_cols: Option<usize>,
    pub wall_cursor: usize,
    pub wall_page: usize,
    pub wall_active_only: bool,
    pub wall_project: Option<String>,
    pub wall_filter_text: String,
    pub wall_filtering: bool,
    pub wall_quick_send: Option<String>,
    pub wall_tiles: HashMap<String, Text<'static>>,
    pub modal: Option<ModalState>,
    pub leader_since: Option<Instant>,
    /// Pending first digit in a two-digit `Ctrl+Space <d1><d2>` stream number jump.
    pub leader_num_prefix: Option<(usize, Instant)>,
    /// Recent `Alt+<1..9>` jump so a rapid second `Alt+<0..9>` composes two-digit `#10`–`#99`.
    pub alt_num_prefix: Option<(usize, Instant)>,
    pub spinner_frame: usize,
    pub toast: Option<Toast>,
    pub hit_regions: Vec<HitRegion>,
    pub link_hits: Vec<LinkHit>,
    pub selection: Option<TextSelection>,
    pub last_click: Option<(Instant, u16, u16, u8)>,
    pub last_logical_buf: Option<Buffer>,
    /// Streams currently queued or executing `desk restore` in the background action worker.
    pub restoring_streams: HashSet<String>,
    /// Live streams left with unsent prompt text (displayed with `✎` in Rail & Wall).
    pub draft_streams: HashSet<String>,
    /// Keystroke/paste draft fallback for panes without a standard boxed prompt.
    pub typed_draft_streams: HashSet<String>,
    /// Active non-blocking multiline prompt clear state (`Alt+c` / `Ctrl+Space c`).
    pub pending_prompt_clear: Option<PendingPromptClear>,
    /// Active phase-2 horizontal settle for a multiline tap-to-cursor move inside a prompt box.
    pub pending_tap_cursor: Option<PendingTapCursor>,
    /// Debounce timestamp of last `\x03` sent by safe prompt clear (prevents double-tap/repeat exits).
    pub last_prompt_clear_at: Option<(String, Instant)>,
    /// One-shot trigger set by Command Palette `ClearPrompt` and flushed immediately with PTY access.
    pub pending_clear_prompt_trigger: bool,
    /// One-shot trigger set by `F6` / `Ctrl+Space m` / Palette `ToggleVoice` and flushed in main loop.
    pub pending_voice_toggle: bool,
    /// One-shot trigger set by `Esc` while voice recording is active.
    pub pending_voice_cancel: bool,
    /// Active voice recording timer `(started_at, max_seconds)` for the top-bar `● REC` pill.
    pub voice_recording_since: Option<(Instant, u32)>,
    /// True while Gemini voice transcription is running on a background thread.
    pub voice_transcribing: bool,
    /// Projects whose per-project dictation vocabulary cache has already been ensured this session.
    pub voice_vocab_ensured: HashSet<String>,
    /// Active agent-requested terminal banners shown above each stream's companion shell.
    pub active_shell_banners: HashMap<String, ShellRequest>,
    /// Optional per-stream cwd override requested via `desk shell --cwd`.
    pub shell_cwd_overrides: HashMap<String, String>,
    /// Optional per-stream shell kind override (e.g. `"powershell"` via `desk shell --windows`).
    pub shell_kind_overrides: HashMap<String, String>,
    /// Staged single-line command waiting for manual `Alt+y` paste (or `--run` prompt readiness).
    pub pending_shell_stage: HashMap<String, (String, Instant)>,
    /// Streams whose staged command was requested with `--run` and is awaiting prompt readiness.
    pub pending_shell_auto_run: HashMap<String, Instant>,
    /// Completed companion-shell watch deliveries waiting for the agent stream to become idle.
    pub pending_shell_deliveries: HashMap<String, std::collections::VecDeque<PendingShellDelivery>>,
    /// Companion-shell deliveries currently in flight to `desk send --if-idle`.
    pub inflight_shell_deliveries: HashMap<String, PendingShellDelivery>,
    /// Pending watch spec (`Some(spec)` = arm, `None` = disarm stale watch) to apply once the
    /// companion shell PTY is available.
    pub pending_shell_watch: HashMap<String, Option<crate::shell_watch::ShellWatchSpec>>,
    /// IDs of background shell requests we already toasted so we don't repeat notifications.
    pub notified_shell_requests: HashSet<String>,
    /// Stream whose switch proposal was already offered while it stayed active (Esc means "later").
    pub switch_offered_for: Option<String>,
    /// True while the outer terminal window has OS focus (tracked via `EnableFocusChange`).
    pub terminal_focused: bool,
    /// Unique identifier for this `desk-ui` client process (used for multi-device active-client lease).
    pub client_id: String,
    /// Path to the shared active-client lease file (`None` in unit tests unless explicitly set).
    pub active_client_lease_path: Option<PathBuf>,
    /// Epoch milliseconds of the last real human interaction on this client (key/click/scroll/focus).
    pub last_local_input_ms: u64,
    /// Epoch milliseconds of the last debounced write to `active_client_lease_path`.
    pub last_lease_touch_ms: u64,
    /// When true, suppress audio notification bells for this session (toggleable in Command Palette).
    pub sound_muted: bool,
    /// When true, suppress bells for the currently focused active Stage stream.
    pub sound_background_only: bool,
    /// Suppress chimes during initial startup snapshot hydration.
    pub bell_ready_at: Instant,
    /// Last keystroke/paste delivered to the active Stage stream (suppresses false chimes while typing/editing).
    pub last_stage_input: Option<(String, Instant)>,
    /// Streams recently interrupted/stopped/parked manually by the user (Esc/Ctrl+C/Park/Remove/Reload);
    /// suppresses false "done" bells even if the user immediately switches away to another stream.
    pub manually_stopped: HashMap<String, Instant>,
    /// Optional one-shot bell queued by UI actions (e.g. unmuting in Command Palette or Settings test).
    pub pending_bell: Option<BellKind>,
    /// Bypass chime debounce when playing an explicit test tone from Settings.
    pub pending_bell_force: bool,
    /// Hot-reload chime volume when adjusted inside the Settings modal.
    pub pending_sound_volume: Option<f32>,
    pub popup_mode: bool,
    pub popup_client: Option<String>,
    pub should_quit: bool,
    pub raw_attach_target: Option<String>,
}

impl AppState {
    pub fn new(
        initial_mode: WorkspaceMode,
        popup_mode: bool,
        popup_client: Option<String>,
    ) -> Self {
        Self {
            fleet: Fleet::default(),
            mode: initial_mode,
            prev_non_zen_mode: if initial_mode == WorkspaceMode::Zen {
                WorkspaceMode::Focus
            } else {
                initial_mode
            },
            focus: FocusTarget::Stage(0),
            slots: Vec::new(),
            active_slot: 0,
            rail_cursor: 0,
            rail_scroll: 0,
            rail_follow_cursor: true,
            rail_filter: String::new(),
            filtering_rail: false,
            collapsed_projects: HashSet::new(),
            show_rail: true,
            show_inspector: true,
            open_companion_shells: HashSet::new(),
            rail_skim_force: false,
            rail_width: None,
            inspector_width: None,
            shell_height: None,
            resize_drag: None,
            last_left_down: None,
            inspector_tab: InspectorTab::Overview,
            inspector_scroll: 0,
            inspector_max_scroll: 0,
            git_cache: HashMap::new(),
            wall_cols: None,
            wall_cursor: 0,
            wall_page: 0,
            wall_active_only: false,
            wall_project: None,
            wall_filter_text: String::new(),
            wall_filtering: false,
            wall_quick_send: None,
            wall_tiles: HashMap::new(),
            modal: None,
            leader_since: None,
            leader_num_prefix: None,
            alt_num_prefix: None,
            spinner_frame: 0,
            toast: None,
            hit_regions: Vec::new(),
            link_hits: Vec::new(),
            selection: None,
            last_click: None,
            last_logical_buf: None,
            restoring_streams: HashSet::new(),
            draft_streams: HashSet::new(),
            typed_draft_streams: HashSet::new(),
            pending_prompt_clear: None,
            pending_tap_cursor: None,
            last_prompt_clear_at: None,
            pending_clear_prompt_trigger: false,
            active_shell_banners: HashMap::new(),
            shell_cwd_overrides: HashMap::new(),
            shell_kind_overrides: HashMap::new(),
            pending_shell_stage: HashMap::new(),
            pending_shell_auto_run: HashMap::new(),
            pending_shell_deliveries: HashMap::new(),
            inflight_shell_deliveries: HashMap::new(),
            pending_shell_watch: HashMap::new(),
            notified_shell_requests: HashSet::new(),
            switch_offered_for: None,
            terminal_focused: true,
            client_id: crate::persist::new_client_id(),
            active_client_lease_path: if cfg!(test) || popup_mode {
                None
            } else {
                Some(crate::persist::active_client_path())
            },
            last_local_input_ms: crate::persist::unix_now_ms(),
            last_lease_touch_ms: 0,
            sound_muted: !crate::config::sound_enabled(),
            sound_background_only: crate::config::sound_background_only(),
            bell_ready_at: if cfg!(test) {
                Instant::now() - Duration::from_secs(1)
            } else {
                Instant::now() + Duration::from_secs(2)
            },
            last_stage_input: None,
            manually_stopped: HashMap::new(),
            pending_bell: None,
            pending_bell_force: false,
            pending_sound_volume: None,
            pending_voice_toggle: false,
            pending_voice_cancel: false,
            voice_recording_since: None,
            voice_transcribing: false,
            voice_vocab_ensured: HashSet::new(),
            popup_mode,
            popup_client,
            should_quit: false,
            raw_attach_target: None,
        }
    }

    pub fn active_stream_id(&self) -> Option<&str> {
        self.slots
            .get(self.active_slot)
            .or_else(|| self.slots.first())
            .map(String::as_str)
    }

    pub fn active_stream(&self) -> Option<&StreamInfo> {
        self.active_stream_id()
            .and_then(|id| self.fleet.streams.get(id))
    }

    /// Record real human input on this Desk client and update the shared active-client lease
    /// (debounced on hot input unless `force` is true, e.g. on startup attach or `FocusGained`).
    pub fn record_local_activity(&mut self, force: bool) {
        if self.popup_mode {
            return;
        }
        let now_ms = crate::persist::unix_now_ms();
        self.last_local_input_ms = now_ms;
        let Some(path) = self.active_client_lease_path.as_deref() else {
            return;
        };
        if force
            || now_ms.saturating_sub(self.last_lease_touch_ms)
                >= crate::persist::ACTIVE_CLIENT_TOUCH_DEBOUNCE_MS
        {
            crate::persist::write_active_client_at(path, &self.client_id, now_ms);
            self.last_lease_touch_ms = now_ms;
        }
    }

    /// True if this client should play notification chimes right now under the last-input-wins lease.
    pub fn is_active_client_for_chime(&self) -> bool {
        if self.popup_mode {
            return false;
        }
        let Some(path) = self.active_client_lease_path.as_deref() else {
            return true;
        };
        let lease = crate::persist::read_active_client_at(path);
        crate::persist::is_active_client_for_chime(
            lease.as_ref(),
            &self.client_id,
            crate::persist::unix_now_ms(),
            crate::persist::ACTIVE_CLIENT_LEASE_MS,
        )
    }

    /// True if this client may passively auto-`mark_seen` an incoming completion on its active stream.
    pub fn can_auto_mark_seen(&self) -> bool {
        if self.popup_mode {
            return false;
        }
        let lease = self
            .active_client_lease_path
            .as_deref()
            .and_then(crate::persist::read_active_client_at);
        crate::persist::can_auto_mark_seen(
            lease.as_ref(),
            &self.client_id,
            self.last_local_input_ms,
            self.terminal_focused,
            crate::persist::unix_now_ms(),
            crate::persist::ACTIVE_CLIENT_LEASE_MS,
            crate::persist::AUTO_MARK_SEEN_IDLE_MS,
        )
    }

    pub fn link_at(&self, col: u16, row: u16) -> Option<&str> {
        self.link_hits
            .iter()
            .find(|h| h.contains(col, row))
            .map(|h| h.url.as_str())
    }

    pub fn rail_row_at(&self, cursor: usize) -> Option<RailRow> {
        self.fleet
            .rail_rows(&self.rail_filter, &self.collapsed_projects)
            .get(cursor)
            .cloned()
    }

    pub fn rail_stream_id_at(&self, cursor: usize) -> Option<String> {
        match self.rail_row_at(cursor) {
            Some(RailRow::Stream(id) | RailRow::AttentionStream(id) | RailRow::OutsideTab(id)) => {
                Some(id)
            }
            _ => None,
        }
    }

    pub fn active_shell_key(&self) -> String {
        self.active_stream_id().unwrap_or("_global").to_string()
    }

    pub fn is_companion_shell_open(&self) -> bool {
        self.open_companion_shells
            .contains(&self.active_shell_key())
    }

    pub fn set_companion_shell_open(&mut self, stream_id: &str, open: bool) {
        if open {
            self.open_companion_shells.insert(stream_id.to_string());
        } else {
            self.open_companion_shells.remove(stream_id);
        }
    }

    /// Stream currently hovered in the Left Rail when skimming (different from the active stream,
    /// or any hovered stream right after closing the active stream until opened/cancelled).
    /// Callers must additionally verify that both Rail and Stage are visible side-by-side (desktop/laptop),
    /// keeping skim preview off on narrow/mobile viewports.
    pub fn rail_preview_candidate(&self) -> Option<String> {
        if self.focus != FocusTarget::Rail
            || matches!(self.mode, WorkspaceMode::Wall | WorkspaceMode::Zen)
        {
            return None;
        }
        let hovered = self.rail_stream_id_at(self.rail_cursor)?;
        if !self.rail_skim_force && self.active_stream_id() == Some(hovered.as_str()) {
            return None;
        }
        Some(hovered)
    }

    /// Find the selectable Rail row right after `closed_id` (falling back to the row right before
    /// it if `closed_id` was the last item in the sidebar).
    pub fn next_rail_row_after_close(&self, closed_id: &str) -> Option<RailRow> {
        let rows = self
            .fleet
            .rail_rows(&self.rail_filter, &self.collapsed_projects);
        fn row_stream_id(r: &RailRow) -> Option<&str> {
            match r {
                RailRow::Stream(id) | RailRow::AttentionStream(id) | RailRow::OutsideTab(id) => {
                    Some(id.as_str())
                }
                _ => None,
            }
        }

        let start_idx = if self.focus == FocusTarget::Rail
            && self.rail_stream_id_at(self.rail_cursor).as_deref() == Some(closed_id)
        {
            Some(self.rail_cursor)
        } else {
            rows.iter()
                .position(|r| {
                    matches!(r, RailRow::Stream(id) | RailRow::OutsideTab(id) if id == closed_id)
                })
                .or_else(|| {
                    rows.iter()
                        .position(|r| matches!(r, RailRow::AttentionStream(id) if id == closed_id))
                })
        };

        if let Some(idx) = start_idx {
            if let Some(after) = rows
                .iter()
                .skip(idx + 1)
                .find(|r| row_stream_id(r).is_some_and(|id| id != closed_id))
            {
                return Some(after.clone());
            }
            if let Some(before) = rows[..idx]
                .iter()
                .rev()
                .find(|r| row_stream_id(r).is_some_and(|id| id != closed_id))
            {
                return Some(before.clone());
            }
            return None;
        }

        rows.into_iter()
            .find(|r| row_stream_id(r).is_some_and(|id| id != closed_id))
    }

    /// Move focus to the Left Rail on the item right after `closed_id` in frosted skim mode.
    pub fn focus_rail_after_close(&mut self, closed_id: &str) {
        self.open_companion_shells.remove(closed_id);
        if self.mode == WorkspaceMode::Wall {
            return;
        }
        let next_row = self.next_rail_row_after_close(closed_id);
        if self.mode == WorkspaceMode::Zen {
            self.mode = WorkspaceMode::Focus;
        }
        self.show_rail = true;
        self.focus = FocusTarget::Rail;
        self.rail_skim_force = true;
        if let Some(row) = next_row {
            self.sync_rail_cursor_to_row(Some(&row));
        } else {
            self.sync_rail_cursor_to(None);
        }
    }

    /// Preserve the exact hovered `RailRow` variant (e.g. `AttentionStream(id)` vs `Stream(id)`)
    /// across live fleet refreshes so hovering an Attention row never snaps down into the project tree.
    pub fn sync_rail_cursor_to_row(&mut self, target: Option<&RailRow>) {
        let rows = self
            .fleet
            .rail_rows(&self.rail_filter, &self.collapsed_projects);
        if let Some(wanted) = target {
            if let Some(idx) = rows.iter().position(|r| r == wanted) {
                self.rail_cursor = idx;
                return;
            }
            if let RailRow::ProjectHeader { name, .. } = wanted
                && let Some(idx) = rows
                    .iter()
                    .position(|r| matches!(r, RailRow::ProjectHeader { name: n, .. } if n == name))
            {
                self.rail_cursor = idx;
                return;
            }
            if let RailRow::AttentionStream(id) | RailRow::Stream(id) | RailRow::OutsideTab(id) =
                wanted
            {
                self.sync_rail_cursor_to(Some(id));
                return;
            }
        }
        self.sync_rail_cursor_to(None);
    }

    /// Position `rail_cursor` on `target_id` (preferring its project row over the Attention
    /// duplicate so Up/Down walks cleanly through the project tree), else first selectable stream.
    pub fn sync_rail_cursor_to(&mut self, target_id: Option<&str>) {
        self.rail_follow_cursor = true;
        let rows = self
            .fleet
            .rail_rows(&self.rail_filter, &self.collapsed_projects);
        if let Some(wanted) = target_id {
            if let Some(idx) = rows.iter().position(
                |r| matches!(r, RailRow::Stream(id) | RailRow::OutsideTab(id) if id == wanted),
            ) {
                self.rail_cursor = idx;
                return;
            }
            if let Some(idx) = rows
                .iter()
                .position(|r| matches!(r, RailRow::AttentionStream(id) if id == wanted))
            {
                self.rail_cursor = idx;
                return;
            }
        }
        if let Some(first) = rows.iter().position(is_selectable_rail_row) {
            self.rail_cursor = first;
        } else {
            self.rail_cursor = 0;
        }
    }

    /// Move `rail_cursor` to the next/previous selectable stream row, skipping all headers
    /// and wrapping smoothly at the ends.
    pub fn move_rail_cursor(&mut self, delta: isize) {
        self.rail_follow_cursor = true;
        let rows = self
            .fleet
            .rail_rows(&self.rail_filter, &self.collapsed_projects);
        let selectable: Vec<usize> = rows
            .iter()
            .enumerate()
            .filter_map(|(i, r)| is_selectable_rail_row(r).then_some(i))
            .collect();
        if selectable.is_empty() {
            self.rail_cursor = 0;
            return;
        }
        let pos = selectable
            .iter()
            .position(|&i| i == self.rail_cursor)
            .unwrap_or(0);
        let len = selectable.len() as isize;
        let next = ((pos as isize + delta).rem_euclid(len)) as usize;
        self.rail_cursor = selectable[next];
    }

    /// Scroll the Fleet Rail viewport directly (mouse wheel / touch swipe) without dragging
    /// `rail_cursor` along, clamped to `0..=max_scroll`.
    pub fn scroll_rail(&mut self, delta: isize, visible_height: usize) {
        let total = self
            .fleet
            .rail_rows(&self.rail_filter, &self.collapsed_projects)
            .len();
        let max_scroll = total.saturating_sub(visible_height.max(1));
        let cur = self.rail_scroll.min(max_scroll) as isize;
        self.rail_scroll = (cur + delta).clamp(0, max_scroll as isize) as usize;
        self.rail_follow_cursor = false;
    }

    pub fn focus_rail(&mut self) {
        if matches!(self.mode, WorkspaceMode::Wall | WorkspaceMode::Zen) {
            self.mode = WorkspaceMode::Focus;
        }
        self.show_rail = true;
        self.focus = FocusTarget::Rail;
        self.rail_skim_force = false;
        let active = self.active_stream_id().map(str::to_string);
        self.sync_rail_cursor_to(active.as_deref());
    }

    pub fn ensure_slot_populated(&mut self, preferred: Option<&str>) {
        // Drop any slot pointing to a deleted stream.
        self.slots.retain(|id| self.fleet.streams.contains_key(id));
        if self.slots.is_empty() {
            let pick = preferred
                .filter(|id| self.fleet.streams.contains_key(*id))
                .map(str::to_string)
                .or_else(|| {
                    self.fleet
                        .ranked_streams("", false, None)
                        .first()
                        .map(|s| s.id.clone())
                });
            if let Some(id) = pick {
                self.slots.push(id);
            }
        }
        if self.active_slot >= self.slots.len() {
            self.active_slot = self.slots.len().saturating_sub(1);
        }
    }

    /// Mount `stream_id` into the active stage slot (or focus it if already visible in another split slot).
    pub fn open_stream(&mut self, stream_id: &str) {
        self.fleet.mark_seen(stream_id);
        self.rail_skim_force = false;
        if let Some(pos) = self.slots.iter().position(|id| id == stream_id) {
            self.active_slot = pos;
        } else if self.slots.is_empty() {
            self.slots.push(stream_id.to_string());
            self.active_slot = 0;
        } else {
            self.slots[self.active_slot] = stream_id.to_string();
        }
        if self.mode == WorkspaceMode::Wall {
            self.mode = WorkspaceMode::Focus;
        }
        self.focus = FocusTarget::Stage(self.active_slot);
    }

    /// Add a new split slot (up to 3 live harnesses in vertical split, 2 in horizontal).
    pub fn add_split(&mut self, direction: WorkspaceMode) {
        let max_slots = match direction {
            WorkspaceMode::SplitVertical => 3,
            WorkspaceMode::SplitHorizontal => 2,
            _ => 1,
        };
        self.mode = direction;
        if self.slots.len() < max_slots {
            // Pick the highest-urgency stream not already mounted, else duplicate current.
            let next = self
                .fleet
                .ranked_streams("", false, None)
                .into_iter()
                .find(|s| s.steerable && !self.slots.iter().any(|id| id == &s.id))
                .map(|s| s.id.clone())
                .or_else(|| self.active_stream_id().map(str::to_string));
            if let Some(id) = next {
                self.slots.push(id);
                self.active_slot = self.slots.len() - 1;
            }
        }
        self.focus = FocusTarget::Stage(self.active_slot);
    }

    pub fn close_active_split(&mut self) {
        if self.slots.len() > 1 {
            self.slots.remove(self.active_slot);
            if self.active_slot >= self.slots.len() {
                self.active_slot = self.slots.len() - 1;
            }
            if self.slots.len() == 1
                && matches!(
                    self.mode,
                    WorkspaceMode::SplitVertical | WorkspaceMode::SplitHorizontal
                )
            {
                self.mode = WorkspaceMode::Focus;
            }
            self.focus = FocusTarget::Stage(self.active_slot);
        }
    }

    pub fn toggle_zen(&mut self) {
        if self.mode == WorkspaceMode::Zen {
            self.mode = self.prev_non_zen_mode;
        } else {
            self.prev_non_zen_mode = self.mode;
            self.mode = WorkspaceMode::Zen;
            self.focus = FocusTarget::Stage(self.active_slot);
        }
    }

    pub fn cycle_stream(&mut self, delta: isize) {
        let ordered: Vec<String> = self
            .fleet
            .ranked_streams(&self.rail_filter, false, None)
            .into_iter()
            .map(|s| s.id.clone())
            .collect();
        if ordered.is_empty() {
            return;
        }
        let cur = self
            .active_stream_id()
            .and_then(|id| ordered.iter().position(|x| x == id))
            .unwrap_or(0);
        let len = ordered.len() as isize;
        let next = ((cur as isize + delta).rem_euclid(len)) as usize;
        self.open_stream(&ordered[next]);
    }

    pub fn has_active_animation(&self) -> bool {
        !self.restoring_streams.is_empty()
            || self
                .fleet
                .streams
                .values()
                .any(|s| s.normalized_label() == "Working")
            || self
                .toast
                .as_ref()
                .is_some_and(|t| t.kind == ToastKind::Working)
    }

    pub fn expire_toast(&mut self) {
        if let Some(t) = &self.toast
            && let Some(exp) = t.expires
            && Instant::now() >= exp
        {
            self.toast = None;
        }
    }

    /// True when the user is actively composing or has an unsent draft in the main harness pane
    /// for `stream_id` — an incoming `desk shell` request must open the drawer and stage its
    /// command without stealing keyboard focus away from their typing.
    pub fn is_writing_in_stage(&self, stream_id: &str) -> bool {
        if !matches!(self.focus, FocusTarget::Stage(_)) {
            return false;
        }
        let recent_input = self
            .last_stage_input
            .as_ref()
            .is_some_and(|(id, at)| id == stream_id && at.elapsed() < Duration::from_secs(5));
        recent_input
            || self.typed_draft_streams.contains(stream_id)
            || self.draft_streams.contains(stream_id)
            || self.voice_recording_since.is_some()
            || self.voice_transcribing
    }

    /// Whether an incoming `ShellRequest` may replace any existing companion-shell banner for
    /// `req.stream`. Prevents re-activating the same request ID, letting an older request overwrite
    /// a newer banner, or clobbering a running watched command (even when hidden via `Alt+t`),
    /// while allowing consecutive `desk shell` calls once the prior watch finishes or disarms.
    pub fn can_replace_shell_banner(&self, req: &ShellRequest) -> bool {
        let Some(existing) = self.active_shell_banners.get(&req.stream) else {
            return true;
        };
        if !req.id.is_empty() && existing.id == req.id {
            return false;
        }
        if req.created_at < existing.created_at {
            return false;
        }
        let actively_watching =
            !self.pending_shell_stage.contains_key(&req.stream) && existing.watch_spec().is_some();
        !actively_watching
    }

    /// Open the companion shell for `req.stream` with its banner and optional staged command.
    /// Returns `true` if focus moved to `CompanionShell`, or `false` if focus stayed where the user was.
    pub fn activate_shell_request(&mut self, req: ShellRequest) -> bool {
        let stream_id = req.stream.clone();
        self.fleet.pending_shell_requests.remove(&stream_id);
        if !req.cwd.is_empty() {
            self.shell_cwd_overrides
                .insert(stream_id.clone(), req.cwd.clone());
        }
        if let Some(kind) = req.shell.clone() {
            self.shell_kind_overrides.insert(stream_id.clone(), kind);
        } else {
            self.shell_kind_overrides.remove(&stream_id);
        }
        let staged = req.sanitized_cmd();
        if !staged.is_empty() {
            let now = Instant::now();
            self.pending_shell_stage
                .insert(stream_id.clone(), (staged, now));
            if req.auto_run {
                self.pending_shell_auto_run.insert(stream_id.clone(), now);
            } else {
                self.pending_shell_auto_run.remove(&stream_id);
            }
        } else {
            self.pending_shell_stage.remove(&stream_id);
            self.pending_shell_auto_run.remove(&stream_id);
        }
        // A manual paste may never happen. Do not capture an unrelated command while waiting.
        let armed = if self.pending_shell_stage.contains_key(&stream_id) {
            None
        } else {
            req.watch_spec()
        };
        self.pending_shell_watch.insert(stream_id.clone(), armed);
        let should_focus = !req.auto_run
            && req.focus
            && self.modal.is_none()
            && !self.is_writing_in_stage(&stream_id);
        self.open_companion_shells.insert(stream_id.clone());
        self.active_shell_banners.insert(stream_id, req);
        if self.mode == WorkspaceMode::Zen {
            self.mode = self.prev_non_zen_mode;
        }
        if should_focus {
            self.rail_skim_force = false;
            self.focus = FocusTarget::CompanionShell;
        }
        should_focus
    }
}

/// Format a context window size in tokens concisely (`262144` -> `256k ctx`).
pub fn format_context_len(tokens: Option<u64>) -> Option<String> {
    let n = tokens.filter(|&v| v > 0)?;
    if n >= 1024 && n.is_multiple_of(1024) {
        Some(format!("{}k ctx", n / 1024))
    } else if n >= 1000 {
        Some(format!("{}k ctx", (n + 500) / 1000))
    } else {
        Some(format!("{n} ctx"))
    }
}

/// Shorten a local model identifier for tight spaces (top bar, form hints) by stripping org
/// prefix, weight extensions, and trailing quantization tags (`-ud-q4_k_xl`, `-q8_0`, etc.).
pub fn short_model_name(raw: &str) -> String {
    let base = raw.trim().rsplit('/').next().unwrap_or(raw.trim());
    let base = base
        .strip_suffix(".gguf")
        .or_else(|| base.strip_suffix(".safetensors"))
        .unwrap_or(base);
    let mut parts: Vec<&str> = base.split('-').filter(|p| !p.is_empty()).collect();
    while parts.len() > 1 {
        let last = parts.last().unwrap().to_ascii_lowercase();
        let is_quant = matches!(
            last.as_str(),
            "ud" | "fp8"
                | "fp16"
                | "bf16"
                | "f16"
                | "f32"
                | "awq"
                | "gptq"
                | "gguf"
                | "mlx"
                | "int4"
                | "int8"
                | "bnb"
        ) || ((last.starts_with('q')
            && last.as_bytes().get(1).is_some_and(u8::is_ascii_digit))
            || (last.starts_with("iq") && last.as_bytes().get(2).is_some_and(u8::is_ascii_digit)));
        if is_quant {
            parts.pop();
        } else {
            break;
        }
    }
    let compact = if parts.is_empty() {
        base.to_string()
    } else {
        parts.join("-")
    };
    if compact.chars().count() > 18 {
        let cut: String = compact.chars().take(17).collect();
        format!("{cut}…")
    } else {
        compact
    }
}

/// Format an ISO-8601 UTC reset timestamp as a concise countdown (`in 4h 12m`, `in 3d 1h`, or `reset`).
pub fn format_reset_countdown(resets_at: Option<&str>, is_reset: bool) -> String {
    if is_reset {
        return "reset".to_string();
    }
    let Some(raw) = resets_at else {
        return "—".to_string();
    };
    let Some(target) = parse_iso_unix(raw) else {
        return raw.chars().take(16).collect();
    };
    let diff = target - unix_now();
    if diff <= 0 {
        return "reset".to_string();
    }
    if diff < 3600 {
        format!("in {}m", (diff / 60).max(1))
    } else if diff < 86_400 {
        format!("in {}h {}m", diff / 3600, (diff % 3600) / 60)
    } else {
        format!("in {}d {}h", diff / 86_400, (diff % 86_400) / 3600)
    }
}

pub fn is_selectable_rail_row(row: &RailRow) -> bool {
    matches!(
        row,
        RailRow::Stream(_) | RailRow::AttentionStream(_) | RailRow::OutsideTab(_)
    )
}

pub fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Format an ISO-8601 UTC timestamp as concise elapsed age (`<1m`, `14m`, `2h`, `1d`).
pub fn format_elapsed_short(ts: Option<&str>) -> String {
    let Some(raw) = ts else {
        return String::new();
    };
    let Some(when) = parse_iso_unix(raw) else {
        return String::new();
    };
    let diff = (unix_now() - when).max(0);
    if diff < 60 {
        "<1m".to_string()
    } else if diff < 3600 {
        format!("{}m", diff / 60)
    } else if diff < 86_400 {
        format!("{}h", diff / 3600)
    } else {
        format!("{}d", diff / 86_400)
    }
}

/// Minimal ISO-8601 UTC timestamp parser (`YYYY-MM-DDTHH:MM:SS...Z`) -> unix seconds.
pub fn parse_iso_unix(s: &str) -> Option<i64> {
    if s.len() < 19 {
        return None;
    }
    let y: i64 = s[0..4].parse().ok()?;
    let m: i64 = s[5..7].parse().ok()?;
    let d: i64 = s[8..10].parse().ok()?;
    let hh: i64 = s[11..13].parse().ok()?;
    let mm: i64 = s[14..16].parse().ok()?;
    let ss: i64 = s[17..19].parse().ok()?;
    // Howard Hinnant's civil-to-days algorithm (UTC).
    let y_adj = y - if m <= 2 { 1 } else { 0 };
    let era = y_adj.div_euclid(400);
    let yoe = y_adj.rem_euclid(400);
    let m_adj = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * m_adj + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + hh * 3600 + mm * 60 + ss)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_iso8601_utc_accurately() {
        assert_eq!(parse_iso_unix("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_iso_unix("2026-12-04T20:00:00Z"), Some(1796414400));
    }

    #[test]
    fn checkout_collisions_counts_live_shared_dirs_only() {
        let mut fleet = Fleet::default();
        let mk = |id: &str, state: &str, dir: &str| StreamInfo {
            id: id.into(),
            project: "webapp".into(),
            name: id.split('/').next_back().unwrap().into(),
            number: Some(1),
            agent: "claude".into(),
            state: state.into(),
            state_label: derive_state_label(state).into(),
            in_desk: true,
            attached: false,
            touched_at: None,
            finished_at: None,
            dir: Some(dir.into()),
            title: None,
            doing: None,
            limit: None,
            background: false,
            runner: Some("tmux".into()),
            pane: None,
            steerable: true,
            recent: vec![],
            tmux_session: None,
            worktree: None,
            busy_since: None,
            finished_epoch: None,
            pane_in_mode: false,
            session_created: None,
        };
        fleet.upsert_stream(mk("webapp/a", "busy", "/work/webapp"));
        fleet.upsert_stream(mk("webapp/b", "idle", "/work/webapp"));
        fleet.upsert_stream(mk("webapp/c", "parked", "/work/webapp"));
        fleet.upsert_stream(mk("webapp/d", "idle", "/work/webapp/.claude/worktrees/d"));

        let col = fleet.checkout_collisions();
        assert_eq!(col.get("/work/webapp"), Some(&2));
        assert_eq!(col.get("/work/webapp/.claude/worktrees/d"), Some(&1));
    }

    #[test]
    fn deserializes_phoenix_snapshot_with_null_transcript_label() {
        let raw = r#"{
            "streams": [{
                "id": "webapp/help",
                "project": "webapp",
                "name": "help",
                "number": 1,
                "agent": "agy",
                "state": "busy",
                "state_label": "Working",
                "in_desk": true,
                "attached": true,
                "touched_at": 1796497110,
                "finished_at": null,
                "dir": "/work/webapp",
                "title": null,
                "doing": null,
                "limit": null,
                "runner": "tmux",
                "pane": null,
                "steerable": true,
                "recent": [{
                    "kind": "said",
                    "label": null,
                    "text": "Finished implementing feature.",
                    "at": "2026-12-05T19:00:00Z"
                }]
            }],
            "projects": [{"name": "webapp", "dir": "/work/webapp"}],
            "requests": [],
            "usage": {"plans": [], "alerts": []},
            "alarm": {"findings": [], "silenced_until": null},
            "directives_open": 0
        }"#;
        let snap: CockpitSnapshot = serde_json::from_str(raw).expect("snapshot should deserialize");
        assert_eq!(snap.streams.len(), 1);
        assert_eq!(snap.streams[0].normalized_label(), "Working");
        assert_eq!(snap.streams[0].recent.len(), 1);
        assert_eq!(snap.streams[0].recent[0].kind, "said");
        assert_eq!(snap.streams[0].recent[0].label, "");
    }

    #[test]
    fn blockquote_selection_strips_gutters_joins_wraps_and_supports_gutter_click() {
        let pane = Rect::new(0, 0, 52, 6);
        let mut buf = Buffer::empty(pane);
        let rows = [
            "Step 1 - Initial UI sample",
            "  │ Give me an interactive UI sample for an invoice",
            "  │ reconciliation screen, and open it in Chrome.",
            "What you should see:",
            "  │ col1 │ col2 │",
            "  │ val1 │ val2 │",
        ];
        for (y, line) in rows.iter().enumerate() {
            buf.set_string(0, y as u16, line, ratatui::style::Style::default());
        }

        // 1) Drag-selecting across both quote rows (starting past the `│` on row 1) strips `│`
        //    and joins soft-wrapped prose into one clean sentence.
        let sel = TextSelection {
            pane,
            anchor: (4, 1),
            head: (51, 2),
            dragging: false,
            active: true,
            pending_stage_click: None,
        };
        assert_eq!(
            sel.extract_text(&buf),
            "Give me an interactive UI sample for an invoice reconciliation screen, and open it in Chrome."
        );
        // Raw escape hatch preserves literal `│` gutter.
        assert!(sel.extract_text_raw(&buf).contains("  │ reconciliation"));

        // 2) Clicking directly on the `│` gutter bar (col 2, row 1 or 2) copies the whole quote block.
        let (top, bot, text) = extract_quote_block_at(&buf, pane, 2, 2).expect("quote block hit");
        assert_eq!((top, bot), (1, 2));
        assert_eq!(
            text,
            "Give me an interactive UI sample for an invoice reconciliation screen, and open it in Chrome."
        );

        // 3) Markdown tables with closing `│` borders are untouched by both drag-copy and gutter-click.
        let tbl_sel = TextSelection {
            pane,
            anchor: (0, 4),
            head: (20, 5),
            dragging: false,
            active: true,
            pending_stage_click: None,
        };
        assert_eq!(
            tbl_sel.extract_text(&buf),
            "  │ col1 │ col2 │\n  │ val1 │ val2 │"
        );
        assert!(extract_quote_block_at(&buf, pane, 2, 4).is_none());
    }

    #[test]
    fn apply_usage_preserves_existing_plans_when_incoming_probe_is_empty_or_omitted() {
        let mut fleet = Fleet::default();
        fleet.apply_usage(UsageState {
            plans: vec![
                UsagePlan {
                    id: "claude".into(),
                    name: "Claude".into(),
                    read: Some("read just now".into()),
                    windows: vec![UsageWindow {
                        name: "7-day".into(),
                        used: Some(42),
                        resets_at: None,
                        reset: false,
                        detail: None,
                        pace: None,
                    }],
                },
                UsagePlan {
                    id: "gemini".into(),
                    name: "Gemini (agy)".into(),
                    read: Some("read just now".into()),
                    windows: vec![UsageWindow {
                        name: "weekly".into(),
                        used: Some(15),
                        resets_at: None,
                        reset: false,
                        detail: None,
                        pace: None,
                    }],
                },
            ],
            ..UsageState::default()
        });

        // Next update has Claude with empty windows (transient probe failure) and omits Gemini.
        fleet.apply_usage(UsageState {
            plans: vec![UsagePlan {
                id: "claude".into(),
                name: "Claude".into(),
                read: None,
                windows: vec![],
            }],
            ..UsageState::default()
        });

        let claude = fleet
            .usage
            .plans
            .iter()
            .find(|p| p.id == "claude")
            .expect("claude kept");
        assert_eq!(claude.windows.len(), 1);
        assert_eq!(claude.windows[0].used, Some(42));
        assert_eq!(claude.read.as_deref(), Some("read just now"));

        let gemini = fleet
            .usage
            .plans
            .iter()
            .find(|p| p.id == "gemini")
            .expect("gemini kept");
        assert_eq!(gemini.windows.len(), 1);
        assert_eq!(gemini.windows[0].used, Some(15));
    }

    #[test]
    fn upsert_stream_evicts_terminal_and_released_requests_when_answered_in_terminal() {
        let mut fleet = Fleet::default();
        let make_stream = |state: &str, label: &str| -> StreamInfo {
            serde_json::from_value(serde_json::json!({
                "id": "proj/s1",
                "project": "proj",
                "name": "s1",
                "number": 1,
                "agent": "claude",
                "runner": "tmux",
                "state": state,
                "state_label": label,
                "in_desk": true,
                "attached": true,
                "steerable": true
            }))
            .unwrap()
        };
        let make_req = |id: &str, status: &str, ts: &str| HeldRequest {
            id: id.into(),
            stream_id: "proj/s1".into(),
            status: status.into(),
            questions: vec![],
            default_answers: None,
            deadline_at: None,
            waits_because: None,
            second_opinion: None,
            second_agrees: None,
            inserted_at: Some(ts.into()),
        };

        fleet.upsert_stream(make_stream("waiting", "Needs you"));
        fleet.upsert_request(make_req("req-term", "terminal", "2026-12-08T15:00:00Z"));
        assert!(fleet.request_for_stream("proj/s1").is_some());

        // User answers directly in the terminal; stream moves to Working then Idle.
        fleet.upsert_stream(make_stream("working", "Working"));
        assert!(fleet.request_for_stream("proj/s1").is_none());
        assert!(!fleet.requests.contains_key("req-term"));

        // Same for "released" requests when stream transitions to Idle.
        fleet.upsert_stream(make_stream("waiting", "Needs you"));
        fleet.upsert_request(make_req("req-rel", "released", "2026-12-08T15:01:00Z"));
        assert!(fleet.request_for_stream("proj/s1").is_some());
        fleet.upsert_stream(make_stream("idle", "Idle"));
        assert!(fleet.request_for_stream("proj/s1").is_none());
        assert!(!fleet.requests.contains_key("req-rel"));
    }
}
