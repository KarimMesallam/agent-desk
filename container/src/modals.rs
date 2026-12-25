use std::collections::BTreeMap;

use crate::actions::OpenTarget;
use crate::config;
use crate::model::{AppState, SavedChat, StreamInfo, SwitchProposal};

pub const RUNNERS: [&str; 2] = ["tmux", "aoe"];

#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum ModalState {
    NewStream(NewStreamForm),
    NewProject(NewProjectForm),
    RemoveProject(RemoveProjectForm),
    ResumeChat(ResumeChatForm),
    Rename(RenameForm),
    Close(ClosePrompt),
    ConfirmReload { stream_id: String, agent: String },
    MoveTab(MoveTabForm),
    SwitchHarness(SwitchForm),
    SwitchProposal(SwitchProposalForm),
    Directive(DirectiveForm),
    DirectiveQueue(DirectiveQueueState),
    Usage,
    Settings(SettingsForm),
    Palette(PaletteState),
    Help,
}

#[derive(Debug, Clone)]
pub struct NewProjectForm {
    pub name: String,
    pub dir: String,
    pub create_dir: bool,
    pub confirm_create_dir: bool,
    pub runner_idx: usize,
    pub field: usize, // 0=name, 1=dir, 2=create_dir, 3=runner
    pub error: Option<String>,
}

impl NewProjectForm {
    pub fn new() -> Self {
        Self {
            name: String::new(),
            dir: String::new(),
            create_dir: false,
            confirm_create_dir: false,
            runner_idx: 0,
            field: 0,
            error: None,
        }
    }

    pub fn selected_runner(&self) -> &'static str {
        RUNNERS[self.runner_idx % RUNNERS.len()]
    }

    pub fn expanded_dir(&self) -> String {
        let trimmed = self.dir.trim();
        if trimmed == "~" {
            return std::env::var("HOME").unwrap_or_else(|_| trimmed.to_string());
        }
        if let Some(rest) = trimmed.strip_prefix("~/") {
            let home = std::env::var("HOME").unwrap_or_default();
            if !home.is_empty() {
                return format!("{home}/{rest}");
            }
        }
        trimmed.to_string()
    }

    pub fn dir_exists(&self) -> bool {
        let expanded = self.expanded_dir();
        !expanded.is_empty() && std::path::Path::new(&expanded).is_dir()
    }

    pub fn validate_fields(&self) -> Result<(), String> {
        if !is_valid_name(&self.name) {
            return Err("Use lowercase letters, digits, dot, dash or underscore (max 48).".into());
        }
        let expanded = self.expanded_dir();
        if expanded.is_empty() {
            return Err("Give the project folder path (e.g. ~/my-project).".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct RemoveProjectForm {
    pub projects: Vec<(String, String)>,
    pub idx: usize,
}

impl RemoveProjectForm {
    pub fn for_state(state: &AppState, preferred_project: Option<&str>) -> Option<Self> {
        let mut projects: Vec<(String, String)> = state
            .fleet
            .projects
            .iter()
            .map(|p| (p.name.clone(), p.dir.clone()))
            .collect();
        if projects.is_empty() {
            return None;
        }
        projects.sort_by(|a, b| config::compare_projects(&a.0, &b.0));
        let idx = preferred_project
            .and_then(|wanted| projects.iter().position(|(n, _)| n == wanted))
            .unwrap_or(0);
        Some(Self { projects, idx })
    }

    pub fn selected(&self) -> Option<(&str, &str)> {
        self.projects
            .get(self.idx)
            .map(|(n, d)| (n.as_str(), d.as_str()))
    }

    pub fn cycle(&mut self, delta: isize) {
        if self.projects.is_empty() {
            return;
        }
        let len = self.projects.len() as isize;
        self.idx = ((self.idx as isize + delta).rem_euclid(len)) as usize;
    }

    pub fn blocking_streams(&self, state: &AppState) -> Vec<String> {
        let Some((name, _)) = self.selected() else {
            return Vec::new();
        };
        let mut ids: Vec<String> = state
            .fleet
            .streams
            .values()
            .filter(|s| s.in_desk && s.project == name)
            .map(|s| s.id.clone())
            .collect();
        ids.sort();
        ids
    }
}

#[derive(Debug, Clone)]
pub struct NewStreamForm {
    pub projects: Vec<String>,
    pub project_idx: usize,
    pub agents: Vec<String>,
    pub name: String,
    pub agent_idx: usize,
    pub worktree: bool,
    pub prompt: String,
    pub open_idx: usize, // 0=Focus, 1=Split, 2=Background
    pub field: usize,    // 0..=5
    pub error: Option<String>,
    /// Set on first Enter when selected GPU harness is busy; pressing Enter again parks this holder & starts.
    pub park_holder_confirm: Option<String>,
}

impl NewStreamForm {
    pub fn for_state(state: &AppState, preferred_project: Option<&str>) -> Self {
        let mut projects: Vec<String> = state
            .fleet
            .projects
            .iter()
            .map(|p| p.name.clone())
            .collect();
        if projects.is_empty() {
            for s in state.fleet.streams.values() {
                if !projects.contains(&s.project) {
                    projects.push(s.project.clone());
                }
            }
        }
        projects.sort_by(|a, b| config::compare_projects(a, b));
        let wanted =
            preferred_project.or_else(|| state.active_stream().map(|s| s.project.as_str()));
        let project_idx = wanted
            .and_then(|w| projects.iter().position(|p| p == w))
            .unwrap_or(0);

        let agents = config::configured_agents();
        let def_agent = config::default_agent();
        let agent_idx = agents.iter().position(|a| a == &def_agent).unwrap_or(0);
        let selected = agents
            .get(agent_idx)
            .map(String::as_str)
            .unwrap_or("claude");
        let worktree = config::default_worktree() && config::harness_supports_worktree(selected);

        Self {
            projects,
            project_idx,
            agents,
            name: String::new(),
            agent_idx,
            worktree,
            prompt: String::new(),
            open_idx: 0,
            field: 1, // Land cursor directly on Name so typing starts immediately!
            error: None,
            park_holder_confirm: None,
        }
    }

    pub fn selected_project(&self) -> &str {
        self.projects
            .get(self.project_idx)
            .map(String::as_str)
            .unwrap_or("")
    }

    pub fn selected_agent(&self) -> &str {
        if self.agents.is_empty() {
            return "claude";
        }
        self.agents[self.agent_idx % self.agents.len()].as_str()
    }

    pub fn open_target(&self) -> OpenTarget {
        match self.open_idx % 3 {
            1 => OpenTarget::Split,
            2 => OpenTarget::Background,
            _ => OpenTarget::Focus,
        }
    }

    pub fn validate_fields(&self, state: &AppState) -> Result<(), String> {
        let proj = self.selected_project();
        if proj.is_empty() {
            return Err("No projects registered — press Alt+N to add a project.".into());
        }
        if !is_valid_name(&self.name) {
            return Err("Use lowercase letters, digits, dot, dash or underscore (max 48).".into());
        }
        if self.worktree && !config::harness_supports_worktree(self.selected_agent()) {
            return Err("This agent cannot create a worktree. Turn off worktree mode or choose another agent.".into());
        }
        let full = format!("{proj}/{}", self.name);
        if state.fleet.streams.keys().any(|other| {
            *other != full && crate::tmux::tmux_name(other) == crate::tmux::tmux_name(&full)
        }) {
            return Err("Another stream already uses this tmux name.".into());
        }
        if state.fleet.streams.contains_key(&full) {
            return Err(format!("{full} already exists."));
        }
        Ok(())
    }

    pub fn gpu_conflict<'a>(&self, state: &'a AppState) -> Option<&'a str> {
        if !state.fleet.harness_is_gpu_slot(self.selected_agent()) {
            return None;
        }
        state
            .fleet
            .gpu_holder()
            .or(state.fleet.usage.gpu_holder.as_deref())
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn validate(&self, state: &AppState) -> Result<(), String> {
        self.validate_fields(state)?;
        if let Some(holder) = self.gpu_conflict(state) {
            return Err(format!("Local GPU slot in use by {holder}: park it first."));
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct RenameForm {
    pub old_id: String,
    pub project: String,
    pub old_name: String,
    pub new_name: String,
    pub error: Option<String>,
}

impl RenameForm {
    pub fn from_stream(s: &StreamInfo) -> Self {
        Self {
            old_id: s.id.clone(),
            project: s.project.clone(),
            old_name: s.name.clone(),
            new_name: s.name.clone(),
            error: None,
        }
    }

    pub fn validate(&self, state: &AppState) -> Result<(), String> {
        if !is_valid_name(&self.new_name) {
            return Err("Use lowercase letters, digits, dot, dash or underscore (max 48).".into());
        }
        if self.new_name == self.old_name {
            return Err("Name is unchanged.".into());
        }
        let full = format!("{}/{}", self.project, self.new_name);
        if state.fleet.streams.contains_key(&full) {
            return Err(format!("{full} already exists."));
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct ClosePrompt {
    pub stream_id: String,
    pub heading: String,
    pub in_desk: bool,
    pub is_live: bool,
    pub is_busy: bool,
    pub state_label: String,
    /// When restoring a parked GPU-slot stream while another holds the GPU, offers parking it first.
    pub gpu_conflict: Option<String>,
}

impl ClosePrompt {
    pub fn from_state(state: &AppState, s: &StreamInfo) -> Self {
        let label = s.normalized_label().to_string();
        let is_busy = matches!(label.as_str(), "Working" | "Needs you");
        let gpu_conflict =
            if s.in_desk && !s.is_open_live() && state.fleet.harness_is_gpu_slot(&s.agent) {
                state
                    .fleet
                    .gpu_holder()
                    .or(state.fleet.usage.gpu_holder.as_deref())
                    .filter(|&h| h != s.id)
                    .map(str::to_string)
            } else {
                None
            };
        Self {
            stream_id: s.id.clone(),
            heading: s.heading().to_string(),
            in_desk: s.in_desk,
            is_live: s.is_open_live(),
            is_busy,
            state_label: label,
            gpu_conflict,
        }
    }
}

#[derive(Debug, Clone)]
pub struct MoveTabForm {
    pub session_id: String,
    pub heading: String,
    pub agent: String,
    pub is_busy: bool,
    pub projects: Vec<String>,
    pub project_idx: usize,
    pub name: String,
    pub field: usize, // 0=project, 1=name
    /// Set on first Enter when tab reports busy or another stream holds the local GPU slot.
    pub confirm_force: bool,
    pub park_holder_confirm: Option<String>,
}

impl MoveTabForm {
    pub fn from_stream(state: &AppState, s: &StreamInfo) -> Self {
        let mut projects: Vec<String> = state
            .fleet
            .projects
            .iter()
            .map(|p| p.name.clone())
            .collect();
        projects.sort_by(|a, b| config::compare_projects(a, b));
        let project_idx = projects.iter().position(|p| p == &s.project).unwrap_or(0);
        Self {
            session_id: s.id.clone(),
            heading: s.heading().to_string(),
            agent: s.agent.clone(),
            is_busy: s.normalized_label() == "Working",
            projects,
            project_idx,
            name: String::new(),
            field: 1,
            confirm_force: false,
            park_holder_confirm: None,
        }
    }

    pub fn selected_project(&self) -> &str {
        self.projects
            .get(self.project_idx)
            .map(String::as_str)
            .unwrap_or("")
    }

    pub fn gpu_conflict<'a>(&self, state: &'a AppState) -> Option<&'a str> {
        if !state.fleet.harness_is_gpu_slot(&self.agent) {
            return None;
        }
        state
            .fleet
            .streams
            .values()
            .find(|s| {
                s.in_desk
                    && s.is_open_live()
                    && state.fleet.harness_is_gpu_slot(&s.agent)
                    && s.id != self.session_id
            })
            .map(|s| s.id.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SwitchChoice {
    /// Say yes, optionally naming the Claude model to start on.
    Approve(Option<String>),
    /// Say no; Phoenix waits six hours before proposing again for this stream.
    Dismiss,
}

/// Yes/no on a plan-limit switch proposal from Phoenix (`Desk.AutoSwitch`).
#[derive(Debug, Clone)]
pub struct SwitchProposalForm {
    pub proposal: SwitchProposal,
    pub selected: usize,
}

impl SwitchProposalForm {
    pub fn new(proposal: SwitchProposal) -> Self {
        Self {
            proposal,
            selected: 0,
        }
    }

    /// One yes per offered Claude model (recommended first), or a single plain yes; Dismiss last.
    pub fn choices(&self) -> Vec<SwitchChoice> {
        let mut out: Vec<SwitchChoice> = if self.proposal.models.is_empty() {
            vec![SwitchChoice::Approve(None)]
        } else {
            self.proposal
                .models
                .iter()
                .map(|m| SwitchChoice::Approve(Some(m.clone())))
                .collect()
        };
        out.push(SwitchChoice::Dismiss);
        out
    }

    pub fn move_selection(&mut self, delta: isize) {
        let len = self.choices().len() as isize;
        self.selected = (self.selected as isize + delta).rem_euclid(len) as usize;
    }
}

#[derive(Debug, Clone)]
pub struct SwitchForm {
    pub stream_id: String,
    pub project: String,
    pub source_stream: String,
    pub from_agent: String,
    pub targets: Vec<String>,
    pub switch_targets: Vec<String>,
    pub all_targets: Vec<String>,
    pub target_idx: usize,
    pub note: String,
    pub now: bool,
    pub wait_only: bool,
    /// When true, fork into a new sibling stream (`desk fork`) instead of replacing in-place.
    pub fork: bool,
    pub fork_name: String,
    pub fork_name_edited: bool,
    pub fork_worktree: bool,
    pub fork_wait_edited: bool,
    pub field: usize, // Switch: 0=target,1=note,2=now,3=wait_only | Fork: 0=target,1=name,2=note,3=worktree,4=wait_only
    pub error: Option<String>,
    /// Set on first Enter when target GPU harness is busy; pressing Enter again parks this holder & proceeds.
    pub park_holder_confirm: Option<String>,
    /// The agent is mid-turn or waiting on him (not just running commands in the background): Enter
    /// without Interrupt ticks it and asks once more instead of failing.
    pub mid_turn: bool,
}

impl SwitchForm {
    pub fn from_stream(s: &StreamInfo) -> Option<Self> {
        Self::from_stream_with_agents(s, &config::switchable_agents())
    }

    pub fn from_stream_with_agents(s: &StreamInfo, switchable: &[String]) -> Option<Self> {
        if !s.in_desk
            || s.runner.as_deref() == Some("aoe")
            || !switchable.iter().any(|a| a == &s.agent)
        {
            return None;
        }
        let switch_targets: Vec<String> = switchable
            .iter()
            .filter(|a| a.as_str() != s.agent.as_str())
            .cloned()
            .collect();
        if switch_targets.is_empty() {
            return None;
        }
        let mut all_targets = switch_targets.clone();
        all_targets.push(s.agent.clone());
        let first_target = switch_targets[0].clone();
        let default_name = format!("{}-{first_target}", s.name);
        Some(Self {
            stream_id: s.id.clone(),
            project: s.project.clone(),
            source_stream: s.name.clone(),
            from_agent: s.agent.clone(),
            targets: switch_targets.clone(),
            switch_targets,
            all_targets,
            target_idx: 0,
            note: String::new(),
            now: false,
            wait_only: s.normalized_label() == "Parked",
            fork: false,
            fork_name: default_name,
            fork_name_edited: false,
            fork_worktree: false,
            fork_wait_edited: false,
            field: 0,
            error: None,
            park_holder_confirm: None,
            mid_turn: matches!(s.normalized_label(), "Working" | "Needs you") && !s.background,
        })
    }

    pub fn for_fork(state: &AppState, s: &StreamInfo) -> Option<Self> {
        Self::for_fork_with_agents(state, s, &config::switchable_agents())
    }

    pub fn for_fork_with_agents(
        state: &AppState,
        s: &StreamInfo,
        switchable: &[String],
    ) -> Option<Self> {
        if !s.in_desk
            || s.runner.as_deref() == Some("aoe")
            || !switchable.iter().any(|a| a == &s.agent)
        {
            return None;
        }
        let switch_targets: Vec<String> = switchable
            .iter()
            .filter(|a| a.as_str() != s.agent.as_str())
            .cloned()
            .collect();
        let mut all_targets = switch_targets.clone();
        all_targets.push(s.agent.clone());
        let mut form = Self {
            stream_id: s.id.clone(),
            project: s.project.clone(),
            source_stream: s.name.clone(),
            from_agent: s.agent.clone(),
            targets: all_targets.clone(),
            switch_targets,
            all_targets,
            target_idx: 0,
            note: String::new(),
            now: false,
            wait_only: true,
            fork: true,
            fork_name: String::new(),
            fork_name_edited: false,
            fork_worktree: false,
            fork_wait_edited: false,
            field: 0,
            error: None,
            park_holder_confirm: None,
            mid_turn: matches!(s.normalized_label(), "Working" | "Needs you") && !s.background,
        };
        form.refresh_default_fork_name(state);
        Some(form)
    }

    pub fn default_fork_name_for(&self, state: &AppState, target: &str) -> String {
        let suffix = format!("-{target}");
        let stem_max = 48usize.saturating_sub(suffix.len()).max(1);
        let stem: String = self
            .source_stream
            .to_ascii_lowercase()
            .chars()
            .take(stem_max)
            .collect();
        let stem = stem.trim_end_matches(['.', '_', '-']);
        let stem = if stem.is_empty() { "s" } else { stem };
        let base = format!("{stem}{suffix}");
        for n in 1..100 {
            let cand = if n == 1 {
                base.clone()
            } else {
                let num = format!("-{n}");
                let max_base = 48usize.saturating_sub(num.len()).max(1);
                let prefix = base[..base.len().min(max_base)].trim_end_matches(['.', '_', '-']);
                format!("{prefix}{num}")
            };
            let full = format!("{}/{cand}", self.project);
            if !state.fleet.streams.contains_key(&full) {
                return cand;
            }
        }
        base
    }

    pub fn refresh_default_fork_name(&mut self, state: &AppState) {
        if !self.fork_name_edited {
            let target = self.selected_target().to_string();
            self.fork_name = self.default_fork_name_for(state, &target);
        }
    }

    pub fn toggle_fork_mode(&mut self, state: &AppState) {
        if !self.fork && self.all_targets.is_empty() {
            return;
        }
        if self.fork && self.switch_targets.is_empty() {
            return;
        }
        let cur_target = self.selected_target().to_string();
        self.fork = !self.fork;
        self.targets = if self.fork {
            self.all_targets.clone()
        } else {
            self.switch_targets.clone()
        };
        self.target_idx = self
            .targets
            .iter()
            .position(|t| t == &cur_target)
            .unwrap_or(0);
        self.field = 0;
        self.error = None;
        self.park_holder_confirm = None;
        if self.fork {
            if !self.fork_wait_edited {
                self.wait_only = self.note.trim().is_empty();
            }
            self.refresh_default_fork_name(state);
        } else {
            self.wait_only = state
                .fleet
                .streams
                .get(&self.stream_id)
                .is_some_and(|s| s.normalized_label() == "Parked");
        }
    }

    pub fn cycle_target(&mut self, state: &AppState, delta: isize) {
        if self.targets.is_empty() {
            return;
        }
        let len = self.targets.len() as isize;
        self.target_idx = ((self.target_idx as isize + delta).rem_euclid(len)) as usize;
        self.error = None;
        self.park_holder_confirm = None;
        if self.fork {
            self.refresh_default_fork_name(state);
        }
    }

    pub fn sync_fork_wait_for_note(&mut self) {
        if self.fork && !self.fork_wait_edited {
            self.wait_only = self.note.trim().is_empty();
        }
    }

    pub fn validate_fork(&self, state: &AppState) -> Result<String, String> {
        let trimmed = self.fork_name.trim();
        if trimmed.is_empty() {
            return Err("Fork stream name cannot be empty.".into());
        }
        if trimmed.len() > 48 {
            return Err("Fork stream name must be at most 48 characters.".into());
        }
        if !trimmed
            .as_bytes()
            .first()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
            || !trimmed.bytes().all(|b| {
                b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.')
            })
        {
            return Err(
                "Use lowercase letters, numbers, '-', '_' or '.' (starting with a letter or digit)."
                    .into(),
            );
        }
        let full = format!("{}/{trimmed}", self.project);
        if state.fleet.streams.contains_key(&full) {
            return Err(format!("{full} already exists."));
        }
        Ok(trimmed.to_string())
    }

    pub fn selected_target(&self) -> &str {
        self.targets
            .get(self.target_idx)
            .map(String::as_str)
            .unwrap_or("claude")
    }

    pub fn gpu_conflict<'a>(&self, state: &'a AppState) -> Option<&'a str> {
        let target = self.selected_target();
        if !state.fleet.harness_is_gpu_slot(target) {
            return None;
        }
        state
            .fleet
            .gpu_holder()
            .or(state.fleet.usage.gpu_holder.as_deref())
            .filter(|&h| self.fork || h != self.stream_id)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn validate(&self, state: &AppState) -> Result<(), String> {
        if let Some(holder) = self.gpu_conflict(state) {
            return Err(format!("Local GPU slot in use by {holder}: park it first."));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirectiveScope {
    Stream(String),
    Project(String),
    All,
}

#[derive(Debug, Clone)]
pub struct DirectiveForm {
    pub scopes: Vec<DirectiveScope>,
    pub scope_idx: usize,
    pub immediate: bool,
    pub text: String,
    pub field: usize, // 0=scope, 1=mode, 2=text
}

impl DirectiveForm {
    pub fn for_state(state: &AppState) -> Self {
        let cur = state.active_stream();
        let cur_project = cur.map(|s| s.project.clone());
        let mut scopes: Vec<DirectiveScope> = Vec::new();

        if let Some(s) = cur
            && s.is_open_live()
        {
            scopes.push(DirectiveScope::Stream(s.id.clone()));
        }

        // Collect every registered project AND any project present in streams (active project first,
        // then all remaining projects alphabetically).
        let mut project_names: Vec<String> = state
            .fleet
            .projects
            .iter()
            .map(|p| p.name.clone())
            .collect();
        for s in state.fleet.streams.values() {
            if s.in_desk && !project_names.contains(&s.project) {
                project_names.push(s.project.clone());
            }
        }
        project_names.sort_by(|a, b| config::compare_projects(a, b));
        project_names.dedup();

        if let Some(cp) = &cur_project
            && let Some(pos) = project_names.iter().position(|p| p == cp)
        {
            let first = project_names.remove(pos);
            scopes.push(DirectiveScope::Project(first));
        }
        for proj in project_names {
            scopes.push(DirectiveScope::Project(proj));
        }
        scopes.push(DirectiveScope::All);

        Self {
            scopes,
            scope_idx: 0,
            immediate: false,
            text: String::new(),
            field: 2, // Start ready to type the directive immediately!
        }
    }

    pub fn current_scope(&self) -> &DirectiveScope {
        self.scopes
            .get(self.scope_idx)
            .unwrap_or(&DirectiveScope::All)
    }

    pub fn cycle_scope(&mut self, delta: isize) {
        if self.scopes.is_empty() {
            return;
        }
        let len = self.scopes.len() as isize;
        self.scope_idx = ((self.scope_idx as isize + delta).rem_euclid(len)) as usize;
    }

    pub fn scope_label(&self) -> String {
        match self.current_scope() {
            DirectiveScope::Stream(id) => id.clone(),
            DirectiveScope::Project(p) => format!("Project: {p}"),
            DirectiveScope::All => "All live streams".into(),
        }
    }

    pub fn desk_send_target(&self) -> String {
        match self.current_scope() {
            DirectiveScope::Stream(id) => id.clone(),
            DirectiveScope::Project(p) => p.clone(),
            DirectiveScope::All => "all".into(),
        }
    }

    pub fn target_streams(&self, state: &AppState) -> Vec<String> {
        let mut ids: Vec<String> = match self.current_scope() {
            DirectiveScope::Stream(id) => state
                .fleet
                .streams
                .get(id)
                .filter(|s| s.is_open_live())
                .map(|s| s.id.clone())
                .into_iter()
                .collect(),
            DirectiveScope::Project(proj) => state
                .fleet
                .streams
                .values()
                .filter(|s| s.is_open_live() && s.project == *proj)
                .map(|s| s.id.clone())
                .collect(),
            DirectiveScope::All => state
                .fleet
                .streams
                .values()
                .filter(|s| s.is_open_live())
                .map(|s| s.id.clone())
                .collect(),
        };
        ids.sort();
        ids
    }
}

#[derive(Debug, Clone)]
pub struct ResumeChatForm {
    /// `"all"` followed by registered project names.
    pub projects: Vec<String>,
    pub project_idx: usize,
    /// Target project when resuming an `"other"` (unregistered) chat.
    pub target_projects: Vec<String>,
    pub query: String,
    pub chats: Vec<SavedChat>,
    pub loading: bool,
    pub cursor: usize,
    pub scroll: usize,
    pub stream_name: String,
    pub custom_name_edited: bool,
    pub agent_choices: Vec<String>,
    pub agent_idx: usize,
    /// 0=Filter & pick chat, 1=Stream name, 2=Harness
    pub field: usize,
    pub error: Option<String>,
    pub park_holder_confirm: Option<String>,
}

impl ResumeChatForm {
    pub fn for_state(state: &AppState, preferred_project: Option<&str>) -> Self {
        let mut target_projects: Vec<String> = state
            .fleet
            .projects
            .iter()
            .map(|p| p.name.clone())
            .collect();
        if target_projects.is_empty() {
            for s in state.fleet.streams.values() {
                if s.in_desk && !target_projects.contains(&s.project) {
                    target_projects.push(s.project.clone());
                }
            }
        }
        target_projects.sort_by(|a, b| config::compare_projects(a, b));
        let mut projects = vec!["all".to_string()];
        projects.extend(target_projects.iter().cloned());

        let wanted = preferred_project.or_else(|| {
            state
                .active_stream()
                .filter(|s| s.in_desk)
                .map(|s| s.project.as_str())
        });
        let project_idx = wanted
            .and_then(|w| projects.iter().position(|p| p == w))
            .unwrap_or(0);

        Self {
            projects,
            project_idx,
            target_projects,
            query: String::new(),
            chats: Vec::new(),
            loading: true,
            cursor: 0,
            scroll: 0,
            stream_name: String::new(),
            custom_name_edited: false,
            agent_choices: vec!["claude".into()],
            agent_idx: 0,
            field: 0,
            error: None,
            park_holder_confirm: None,
        }
    }

    pub fn selected_project_filter(&self) -> &str {
        self.projects
            .get(self.project_idx)
            .map(String::as_str)
            .unwrap_or("all")
    }

    pub fn filtered_chats(&self) -> Vec<&SavedChat> {
        let proj = self.selected_project_filter();
        let q = self.query.trim().to_lowercase();
        self.chats
            .iter()
            .filter(|c| {
                if proj != "all" && c.project != proj {
                    return false;
                }
                if q.is_empty() {
                    return true;
                }
                c.title.to_lowercase().contains(&q)
                    || c.preview.to_lowercase().contains(&q)
                    || c.project.to_lowercase().contains(&q)
                    || c.agent.to_lowercase().contains(&q)
                    || c.id.to_lowercase().starts_with(&q)
            })
            .collect()
    }

    pub fn selected_chat(&self) -> Option<&SavedChat> {
        let list = self.filtered_chats();
        list.get(self.cursor.min(list.len().saturating_sub(1)))
            .copied()
    }

    pub fn selected_agent(&self) -> &str {
        self.agent_choices
            .get(self.agent_idx)
            .map(String::as_str)
            .unwrap_or("claude")
    }

    pub fn gpu_conflict<'a>(&self, state: &'a AppState) -> Option<&'a str> {
        let agent = self.selected_agent();
        if !state.fleet.harness_is_gpu_slot(agent) {
            return None;
        }
        state
            .fleet
            .gpu_holder()
            .or(state.fleet.usage.gpu_holder.as_deref())
    }

    pub fn target_project_for_selected(&self) -> Option<String> {
        let chat = self.selected_chat()?;
        if chat.project != "other" && self.target_projects.contains(&chat.project) {
            return Some(chat.project.clone());
        }
        let filter = self.selected_project_filter();
        if filter != "all" && self.target_projects.iter().any(|p| p == filter) {
            return Some(filter.to_string());
        }
        self.target_projects.first().cloned()
    }

    pub fn set_chats(&mut self, chats: Vec<SavedChat>) {
        self.chats = chats;
        self.loading = false;
        self.cursor = 0;
        self.scroll = 0;
        // If current project filter has 0 saved chats, automatically widen to "all" so user sees options.
        if self.filtered_chats().is_empty() && !self.chats.is_empty() && self.project_idx != 0 {
            self.project_idx = 0;
        }
        self.sync_selection(true);
    }

    pub fn sync_selection(&mut self, reset_name: bool) {
        let list_len = self.filtered_chats().len();
        if list_len == 0 {
            self.cursor = 0;
            self.scroll = 0;
            if reset_name {
                self.stream_name.clear();
                self.custom_name_edited = false;
            }
            self.agent_choices = vec!["claude".into()];
            self.agent_idx = 0;
            self.park_holder_confirm = None;
            return;
        }
        if self.cursor >= list_len {
            self.cursor = list_len - 1;
        }
        let (suggested, agent) = {
            let c = self.filtered_chats()[self.cursor];
            (c.suggested_name.clone(), c.agent.clone())
        };
        if reset_name || !self.custom_name_edited {
            self.stream_name = suggested;
            self.custom_name_edited = false;
        }
        self.agent_choices = if agent == "claude" || config::harness_is_claude_like(&agent) {
            let mut choices: Vec<String> = config::configured_agents()
                .into_iter()
                .filter(|a| a == "claude" || config::harness_is_claude_like(a))
                .collect();
            if !choices.contains(&agent) {
                choices.insert(0, agent.clone());
            }
            choices
        } else if config::harness_is_pi_like(&agent) {
            let mut choices: Vec<String> = config::configured_agents()
                .into_iter()
                .filter(|a| config::harness_is_pi_like(a))
                .collect();
            if !choices.contains(&agent) {
                choices.insert(0, agent.clone());
            }
            choices
        } else if config::harness_is_gemini_like(&agent) {
            let mut choices: Vec<String> = config::configured_agents()
                .into_iter()
                .filter(|a| config::harness_is_gemini_like(a))
                .collect();
            if !choices.contains(&agent) {
                choices.insert(0, agent.clone());
            }
            choices
        } else if agent == "agy" || config::harness_is_agy_like(&agent) {
            let mut choices: Vec<String> = config::configured_agents()
                .into_iter()
                .filter(|a| a == "agy" || config::harness_is_agy_like(a))
                .collect();
            if !choices.contains(&agent) {
                choices.insert(0, agent.clone());
            }
            choices
        } else {
            vec![agent.clone()]
        };
        self.agent_idx = self
            .agent_choices
            .iter()
            .position(|a| a == &agent)
            .unwrap_or(0);
        self.park_holder_confirm = None;
    }

    pub fn validate(&self) -> Result<(SavedChat, String, String, String), String> {
        let Some(chat) = self.selected_chat().cloned() else {
            return Err("No matching saved chat selected.".into());
        };
        if chat.live && !matches!(chat.agent.as_str(), "agy" | "codex") {
            return Err(
                "That session is still open in a terminal — close it there or Move it from the rail."
                    .into(),
            );
        }
        let Some(project) = self.target_project_for_selected() else {
            return Err("Register a project first (Alt+N).".into());
        };
        let stream = if self.stream_name.trim().is_empty() {
            chat.suggested_name.clone()
        } else {
            self.stream_name.trim().to_string()
        };
        if !is_valid_name(&stream) {
            return Err(
                "Stream name must be lowercase letters, digits, dot, dash or underscore (max 48)."
                    .into(),
            );
        }
        let agent = self.selected_agent().to_string();
        Ok((chat, project, stream, agent))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsTab {
    General,
    Interface,
    Harnesses,
    Projects,
    Voice,
}

impl SettingsTab {
    pub const ALL: [SettingsTab; 5] = [
        SettingsTab::General,
        SettingsTab::Interface,
        SettingsTab::Harnesses,
        SettingsTab::Projects,
        SettingsTab::Voice,
    ];

    pub fn index(self) -> usize {
        match self {
            Self::General => 0,
            Self::Interface => 1,
            Self::Harnesses => 2,
            Self::Projects => 3,
            Self::Voice => 4,
        }
    }

    pub fn from_index(idx: usize) -> Self {
        Self::ALL[idx % Self::ALL.len()]
    }

    pub fn next(self) -> Self {
        Self::from_index(self.index() + 1)
    }

    pub fn prev(self) -> Self {
        Self::from_index(self.index() + Self::ALL.len() - 1)
    }
}

#[derive(Debug, Clone)]
pub struct SettingsForm {
    pub tab: SettingsTab,
    pub row: usize,
    pub scroll: std::cell::Cell<usize>,
    pub cfg: config::UserConfig,
    pub show_rail: bool,
    pub show_inspector: bool,
    pub wall_cols: Option<usize>,
    pub harness_names: Vec<String>,
    pub harness_idx: usize,
    pub adding_harness: Option<String>,
    pub confirm_delete_harness: Option<String>,
    pub projects: Vec<(String, String)>,
    pub confirm_delete_project: Option<String>,
    pub editing: Option<String>,
    pub status_msg: Option<(String, bool)>,
    pub voice_devices: Vec<String>,
}

impl SettingsForm {
    pub fn for_state(state: &AppState) -> Self {
        let (mut cfg, load_err) = match config::reload_from_disk() {
            Ok(fresh) => (fresh, None),
            Err(e) => (config::snapshot(), Some((format!("✕ {e}"), true))),
        };
        // Keep Settings in sync with live runtime mute/background-only toggles (e.g. from Palette).
        if load_err.is_none() {
            cfg.sound.enabled = !state.sound_muted;
            cfg.sound.background_only = state.sound_background_only;
        }
        let harness_names = cfg.configured_agents();
        let def_agent = cfg.effective_default_agent();
        let harness_idx = harness_names
            .iter()
            .position(|a| a == &def_agent)
            .unwrap_or(0);
        let mut projects: Vec<(String, String)> = state
            .fleet
            .projects
            .iter()
            .map(|p| (p.name.clone(), p.dir.clone()))
            .collect();
        projects.sort_by(|a, b| cfg.compare_projects(&a.0, &b.0));

        Self {
            tab: SettingsTab::General,
            row: 0,
            scroll: std::cell::Cell::new(0),
            cfg,
            show_rail: state.show_rail,
            show_inspector: state.show_inspector,
            wall_cols: state.wall_cols,
            harness_names,
            harness_idx,
            adding_harness: None,
            confirm_delete_harness: None,
            projects,
            confirm_delete_project: None,
            editing: None,
            status_msg: load_err,
            voice_devices: if cfg!(test) {
                Vec::new()
            } else {
                crate::voice::list_input_devices()
            },
        }
    }

    pub fn row_count(&self) -> usize {
        match self.tab {
            SettingsTab::General => 7,
            SettingsTab::Interface => 8,
            SettingsTab::Harnesses => 10,
            SettingsTab::Projects => self.projects.len().max(1),
            SettingsTab::Voice => 9,
        }
    }

    pub fn switch_tab(&mut self, tab: SettingsTab) {
        self.tab = tab;
        self.row = 0;
        self.scroll.set(0);
        self.editing = None;
        self.adding_harness = None;
        self.confirm_delete_harness = None;
        self.confirm_delete_project = None;
    }

    pub fn move_row(&mut self, delta: isize) {
        let count = self.row_count();
        if count == 0 {
            self.row = 0;
            return;
        }
        self.row = ((self.row as isize + delta).rem_euclid(count as isize)) as usize;
        self.confirm_delete_harness = None;
        self.confirm_delete_project = None;
    }

    pub fn selected_harness_name(&self) -> &str {
        self.harness_names
            .get(self.harness_idx)
            .map(String::as_str)
            .unwrap_or("claude")
    }

    pub fn is_selected_harness_custom(&self) -> bool {
        let name = self.selected_harness_name();
        !config::DEFAULT_AGENTS.contains(&name)
    }

    pub fn selected_harness_cfg(&self) -> config::HarnessConfig {
        self.cfg
            .harnesses
            .get(self.selected_harness_name())
            .cloned()
            .unwrap_or_default()
    }

    pub fn selected_project(&self) -> Option<&(String, String)> {
        self.projects.get(self.row)
    }

    pub fn refresh_harness_names(&mut self, select: Option<&str>) {
        let prev = select
            .map(str::to_string)
            .unwrap_or_else(|| self.selected_harness_name().to_string());
        self.harness_names = self.cfg.configured_agents();
        self.harness_idx = self
            .harness_names
            .iter()
            .position(|a| a == &prev)
            .unwrap_or(0);
    }

    pub fn current_text_value(&self) -> Option<String> {
        match (self.tab, self.row) {
            (SettingsTab::General, 0) => Some(self.cfg.owner.clone().unwrap_or_default()),
            (SettingsTab::Interface, 5) => {
                Some(self.cfg.files.editor_cmd.clone().unwrap_or_default())
            }
            (SettingsTab::Interface, 6) => Some(self.cfg.files.browser.clone().unwrap_or_default()),
            (SettingsTab::Harnesses, 1) => {
                Some(self.selected_harness_cfg().binary.unwrap_or_default())
            }
            (SettingsTab::Harnesses, 2) => {
                Some(self.selected_harness_cfg().tag.unwrap_or_default())
            }
            (SettingsTab::Harnesses, 3) => {
                Some(self.selected_harness_cfg().label.unwrap_or_default())
            }
            (SettingsTab::Harnesses, 4) => Some(config::join_shell_words(
                &self.selected_harness_cfg().extra_args,
            )),
            (SettingsTab::Harnesses, 9) => {
                Some(self.selected_harness_cfg().health_url.unwrap_or_default())
            }
            (SettingsTab::Projects, r) => self.projects.get(r).map(|(_, dir)| dir.clone()),
            (SettingsTab::Voice, 2) => Some(self.cfg.voice.effective_model()),
            (SettingsTab::Voice, 3) => {
                if self.cfg.voice.effective_provider() == "whisper-local" {
                    Some(self.cfg.voice.effective_whisper_url())
                } else {
                    Some(self.cfg.voice.api_key.clone().unwrap_or_default())
                }
            }
            (SettingsTab::Voice, 4) => Some(self.cfg.voice.effective_language()),
            (SettingsTab::Voice, 5) => Some(self.cfg.voice.vocabulary.clone().unwrap_or_default()),
            (SettingsTab::Voice, 6) => {
                Some(self.cfg.voice.input_device.clone().unwrap_or_default())
            }
            _ => None,
        }
    }

    /// Re-read `config.json` from disk, apply `mutate`, persist atomically, and sync the form.
    /// Leaves the form and disk untouched if `config.json` is malformed or the write fails.
    pub fn apply_cfg_mutation<F>(
        &mut self,
        ok_msg: &str,
        select_harness: Option<&str>,
        mutate: F,
    ) -> Result<(), String>
    where
        F: FnOnce(&mut config::UserConfig) -> Result<(), String>,
    {
        match config::mutate_and_save(mutate) {
            Ok(saved) => {
                self.cfg = saved;
                self.refresh_harness_names(select_harness);
                self.status_msg = Some((format!("✓ {ok_msg}"), false));
                Ok(())
            }
            Err(e) => {
                self.status_msg = Some((format!("✕ {e}"), true));
                Err(e)
            }
        }
    }

    pub fn commit_text_edit(&mut self, raw: String) -> Result<bool, String> {
        let trimmed = raw.trim().to_string();
        let opt_val = if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.clone())
        };
        match (self.tab, self.row) {
            (SettingsTab::General, 0) => {
                self.apply_cfg_mutation("Saved owner name", None, |cfg| {
                    cfg.owner = opt_val;
                    Ok(())
                })?;
                Ok(false)
            }
            (SettingsTab::Interface, 5) => {
                if let Some(ref tpl) = opt_val {
                    config::split_shell_words(tpl)
                        .map_err(|e| format!("Invalid editor command quoting: {e}"))?;
                }
                self.apply_cfg_mutation("Saved editor command", None, |cfg| {
                    cfg.files.editor_cmd = opt_val;
                    Ok(())
                })?;
                Ok(false)
            }
            (SettingsTab::Interface, 6) => {
                self.apply_cfg_mutation("Saved browser override", None, |cfg| {
                    cfg.files.browser = opt_val;
                    Ok(())
                })?;
                Ok(false)
            }
            (SettingsTab::Harnesses, row @ (1 | 2 | 3 | 4 | 9)) => {
                let name = self.selected_harness_name().to_string();
                let parsed_args = if row == 4 {
                    if trimmed.is_empty() {
                        Some(Vec::new())
                    } else {
                        Some(
                            config::split_shell_words(&trimmed)
                                .map_err(|e| format!("Invalid extra args quoting: {e}"))?,
                        )
                    }
                } else {
                    None
                };
                if row == 9
                    && let Some(ref u) = opt_val
                    && !u.starts_with("http://")
                    && !u.starts_with("https://")
                {
                    return Err("Health URL must start with http:// or https://".into());
                }
                let ok_msg = format!("Updated harness {name}");
                self.apply_cfg_mutation(&ok_msg, Some(&name), |cfg| {
                    let entry = cfg.harnesses.entry(name.clone()).or_default();
                    match row {
                        1 => entry.binary = opt_val,
                        2 => entry.tag = opt_val.map(|t| t.chars().take(5).collect()),
                        3 => entry.label = opt_val,
                        4 => entry.extra_args = parsed_args.unwrap_or_default(),
                        9 => entry.health_url = opt_val,
                        _ => {}
                    }
                    Ok(())
                })?;
                Ok(false)
            }
            (SettingsTab::Projects, r) => {
                let Some((name, _)) = self.projects.get(r).cloned() else {
                    return Ok(false);
                };
                let expanded = expand_tilde(&trimmed);
                if expanded.is_empty() || !std::path::Path::new(&expanded).is_dir() {
                    return Err(format!("Folder does not exist: {expanded}"));
                }
                let updated = self.mutate_projects(&format!("Updated {name} folder"), |map| {
                    map.insert(name.clone(), expanded.clone());
                    Ok(())
                })?;
                self.sync_projects_from_map(&updated, Some(&name));
                Ok(true)
            }
            (SettingsTab::Voice, row @ 2..=6) => {
                let is_whisper = self.cfg.voice.effective_provider() == "whisper-local";
                if row == 3
                    && is_whisper
                    && let Some(ref u) = opt_val
                    && !u.starts_with("http://")
                    && !u.starts_with("https://")
                {
                    return Err("Whisper URL must start with http:// or https://".into());
                }
                let msg = match row {
                    2 => "Saved voice model",
                    3 if is_whisper => "Saved local Whisper URL",
                    3 => "Saved voice API key",
                    4 => "Saved voice language hint",
                    5 => "Saved voice vocabulary hints",
                    _ => "Saved voice input device",
                };
                self.apply_cfg_mutation(msg, None, |cfg| {
                    match row {
                        2 => cfg.voice.model = opt_val,
                        3 if is_whisper => cfg.voice.whisper_url = opt_val,
                        3 => cfg.voice.api_key = opt_val,
                        4 => cfg.voice.language = opt_val,
                        5 => cfg.voice.vocabulary = opt_val,
                        6 => cfg.voice.input_device = opt_val,
                        _ => {}
                    }
                    Ok(())
                })?;
                Ok(false)
            }
            _ => Ok(false),
        }
    }

    pub fn commit_add_harness(&mut self, raw: String) -> Result<(), String> {
        let name = raw.trim().to_string();
        if !is_valid_name(&name) {
            return Err(
                "Harness name must be lowercase letters, digits, dot, dash, or underscore.".into(),
            );
        }
        if self.harness_names.iter().any(|h| h == &name) {
            return Err(format!("Harness '{name}' already exists."));
        }
        let ok_msg = format!("Added custom harness '{name}'");
        self.apply_cfg_mutation(&ok_msg, Some(&name), |cfg| {
            if cfg.harnesses.contains_key(&name) {
                return Err(format!("Harness '{name}' already exists."));
            }
            cfg.harnesses
                .insert(name.clone(), config::HarnessConfig::default());
            Ok(())
        })
    }

    pub fn delete_selected_harness(&mut self) -> Result<(), String> {
        let name = self.selected_harness_name().to_string();
        if config::DEFAULT_AGENTS.contains(&name.as_str()) {
            return Err(format!("Built-in harness '{name}' cannot be removed."));
        }
        self.confirm_delete_harness = None;
        let ok_msg = format!("Removed custom harness '{name}'");
        self.apply_cfg_mutation(&ok_msg, None, |cfg| {
            cfg.harnesses.remove(&name);
            if cfg.default_agent.as_deref() == Some(name.as_str()) {
                cfg.default_agent = None;
            }
            Ok(())
        })
    }

    pub fn move_selected_project(&mut self, delta: isize) -> Result<bool, String> {
        let Some((name, _)) = self.projects.get(self.row).cloned() else {
            return Ok(false);
        };
        self.confirm_delete_project = None;
        let visible: Vec<String> = self.projects.iter().map(|(n, _)| n.clone()).collect();
        match config::move_project_in_order(&visible, &name, delta) {
            Ok(Some(fresh_cfg)) => {
                self.cfg = fresh_cfg;
                self.projects
                    .sort_by(|a, b| self.cfg.compare_projects(&a.0, &b.0));
                if let Some(idx) = self.projects.iter().position(|(n, _)| n == &name) {
                    self.row = idx;
                }
                let dir_word = if delta < 0 { "up" } else { "down" };
                self.status_msg = Some((format!("✓ Moved '{name}' {dir_word}"), false));
                Ok(true)
            }
            Ok(None) => Ok(false),
            Err(e) => {
                self.status_msg = Some((format!("✕ {e}"), true));
                Err(e)
            }
        }
    }

    pub fn delete_selected_project(
        &mut self,
        projects_with_streams: &[String],
    ) -> Result<String, String> {
        let Some((name, _)) = self.projects.get(self.row).cloned() else {
            return Err("No project selected.".into());
        };
        self.confirm_delete_project = None;
        if projects_with_streams.iter().any(|p| p == &name) {
            let msg = format!("Close/remove streams in '{name}' before unregistering it.");
            self.status_msg = Some((format!("✕ {msg}"), true));
            return Err(msg);
        }
        let updated = self.mutate_projects(&format!("Removed project '{name}'"), |map| {
            map.remove(&name);
            Ok(())
        })?;
        config::remove_project_runner(&name);
        if let Some(fresh_cfg) = config::remove_project_metadata(&name) {
            self.cfg = fresh_cfg;
        }
        self.sync_projects_from_map(&updated, None);
        if self.row >= self.projects.len() && self.row > 0 {
            self.row -= 1;
        }
        Ok(name)
    }

    fn mutate_projects<F>(
        &mut self,
        ok_msg: &str,
        mutator: F,
    ) -> Result<BTreeMap<String, String>, String>
    where
        F: FnOnce(&mut BTreeMap<String, String>) -> Result<(), String>,
    {
        match config::mutate_projects_and_save(mutator) {
            Ok(fresh) => {
                self.status_msg = Some((format!("✓ {ok_msg}"), false));
                Ok(fresh)
            }
            Err(e) => {
                self.status_msg = Some((format!("✕ {e}"), true));
                Err(e)
            }
        }
    }

    fn sync_projects_from_map(
        &mut self,
        map: &BTreeMap<String, String>,
        select_name: Option<&str>,
    ) {
        self.projects = map.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        self.projects
            .sort_by(|a, b| self.cfg.compare_projects(&a.0, &b.0));
        if let Some(target) = select_name
            && let Some(idx) = self.projects.iter().position(|(k, _)| k == target)
        {
            self.row = idx;
        }
    }
}

fn expand_tilde(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed == "~" {
        return std::env::var("HOME").unwrap_or_else(|_| trimmed.to_string());
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        let home = std::env::var("HOME").unwrap_or_default();
        if !home.is_empty() {
            return format!("{home}/{rest}");
        }
    }
    trimmed.to_string()
}

#[derive(Debug, Clone, Default)]
pub struct DirectiveQueueState {
    /// Selected index into `state.fleet.queued_directives` (clamped dynamically on render/input).
    pub selected: usize,
    /// Vertical scroll offset for the selected directive's body preview.
    pub detail_scroll: u16,
    /// Pending delivery ID currently being cancelled (prevents duplicate cancel taps).
    pub cancelling_id: Option<String>,
}

impl DirectiveQueueState {
    pub fn for_state(state: &AppState, focus_stream: Option<&str>) -> Self {
        let target = focus_stream.or_else(|| state.active_stream_id());
        let selected = target
            .and_then(|sid| {
                state
                    .fleet
                    .queued_directives
                    .iter()
                    .position(|q| q.stream_id == sid)
            })
            .unwrap_or(0);
        Self {
            selected,
            detail_scroll: 0,
            cancelling_id: None,
        }
    }

    pub fn clamped_selected(&self, len: usize) -> usize {
        if len == 0 {
            0
        } else {
            self.selected.min(len - 1)
        }
    }

    pub fn move_selection(&mut self, delta: isize, len: usize) {
        if len == 0 {
            self.selected = 0;
            self.detail_scroll = 0;
            return;
        }
        let cur = self.clamped_selected(len) as isize;
        let next = (cur + delta).clamp(0, len as isize - 1) as usize;
        if next != self.selected {
            self.selected = next;
            self.detail_scroll = 0;
        }
    }
}

#[derive(Debug, Clone)]
pub enum PaletteAction {
    OpenStream(String),
    NewStream,
    NewProject,
    RemoveProject,
    ResumeChat,
    RenameStream,
    CloseStream,
    RestoreStream,
    RestoreAllStopped,
    ParkInactive,
    ActivateAllParked,
    ResumeInterrupted,
    ClearInterrupted,
    ReloadStream,
    SwitchHarness,
    ForkStream,
    BroadcastDirective,
    ShowDirectiveQueue,
    ShowUsage,
    ShowSettings,
    ToggleWall,
    SplitVertical,
    SplitHorizontal,
    ToggleGitDiff,
    ToggleShell,
    ClearPrompt,
    PullMobileScreenshot,
    ToggleVoice,
    ToggleSound,
    ToggleZen,
    NextUrgent,
    RawTmux,
    ShowHelp,
    Quit,
}

#[derive(Debug, Clone)]
pub struct PaletteItem {
    pub label: String,
    pub detail: String,
    pub action: PaletteAction,
}

#[derive(Debug, Clone)]
pub struct PaletteState {
    pub query: String,
    pub cursor: usize,
}

impl PaletteState {
    pub fn new() -> Self {
        Self {
            query: String::new(),
            cursor: 0,
        }
    }

    pub fn filtered_items(&self, state: &AppState) -> Vec<PaletteItem> {
        let mut items = Vec::new();
        for s in state.fleet.ranked_streams("", false, None) {
            let num = s.number.map(|n| format!("#{n} ")).unwrap_or_default();
            items.push(PaletteItem {
                label: format!("{num}{}", s.id),
                detail: format!("[{}] {}", s.agent, s.normalized_label()),
                action: PaletteAction::OpenStream(s.id.clone()),
            });
        }

        let stopped_n = state.fleet.stopped_unparked_ids().len();
        let restore_all_label = if stopped_n > 0 {
            format!("Restore all stopped streams ({stopped_n})")
        } else {
            "Restore all stopped streams".to_string()
        };
        let focused_id = state.active_stream_id();
        let mut keep_visible: std::collections::HashSet<String> = state.typed_draft_streams.clone();
        keep_visible.extend(state.draft_streams.iter().cloned());
        keep_visible.extend(state.slots.iter().cloned());
        let inactive_n = state
            .fleet
            .inactive_open_ids(focused_id, &keep_visible)
            .len();
        let park_inactive_label = if inactive_n > 0 {
            format!("Park all inactive streams ({inactive_n})")
        } else {
            "Park all inactive streams".to_string()
        };
        let parked_n = state.fleet.parked_non_gpu_ids().len();
        let activate_all_label = if parked_n > 0 {
            format!("Activate all parked streams ({parked_n})")
        } else {
            "Activate all parked streams".to_string()
        };
        let mut cmds: Vec<(String, &'static str, PaletteAction)> = Vec::new();
        let interrupted_n = state.fleet.interrupted_streams.len();
        if interrupted_n > 0 {
            cmds.push((
                format!("Resume interrupted streams ({interrupted_n})"),
                "reopen & nudge streams that were mid-run when Desk/tmux restarted",
                PaletteAction::ResumeInterrupted,
            ));
            cmds.push((
                format!("Clear interrupted markers ({interrupted_n})"),
                "dismiss crash-interrupted badges without sending messages",
                PaletteAction::ClearInterrupted,
            ));
        }
        cmds.extend(vec![
            ("New stream".into(), "Alt+n · add stream to a project", PaletteAction::NewStream),
            ("Resume past chat".into(), "Alt+o / Ctrl+Space o · adopt saved Claude/agy/Codex/Gemini/Pi chat", PaletteAction::ResumeChat),
            ("New project".into(), "Alt+N / Ctrl+Space P · register a project folder", PaletteAction::NewProject),
            ("Remove project".into(), "x on Rail project header · unregister project from Desk (files untouched)", PaletteAction::RemoveProject),
            ("Harness consumption & limits".into(), "Alt+u / Ctrl+Space u · Claude, Gemini, Codex, local harnesses", PaletteAction::ShowUsage),
            ("Settings".into(), "Alt+, / Ctrl+Space , · default harness, sound, BiDi, files, colors", PaletteAction::ShowSettings),
            ("Rename stream".into(), "Alt+r · live rename current stream", PaletteAction::RenameStream),
            ("Close / Park / Remove stream".into(), "Alt+x · stop or remove stream", PaletteAction::CloseStream),
            ("Restore parked/stopped stream".into(), "r · resume saved conversation in background", PaletteAction::RestoreStream),
            ("Reload current harness".into(), "F5 / Ctrl+Space r · restart agent in-place on saved conversation", PaletteAction::ReloadStream),
            (restore_all_label, "A (in Rail/Wall) · reopen all unparked stopped streams after reboot", PaletteAction::RestoreAllStopped),
            (park_inactive_label, "free RAM · parks idle streams, keeps busy, waiting & current stream", PaletteAction::ParkInactive),
            (activate_all_label, "reopen all parked & stopped non-GPU streams", PaletteAction::ActivateAllParked),
            ("Switch harness".into(), "Alt+s · hand off claude ↔ codex ↔ agy", PaletteAction::SwitchHarness),
            ("Fork stream".into(), "Alt+f · branch convo into new stream (any harness)", PaletteAction::ForkStream),
            ("Broadcast directive".into(), "Alt+g / Ctrl+Space b · send to stream, project, or all", PaletteAction::BroadcastDirective),
            (
                if state.fleet.queued_directives.is_empty() {
                    "Directives queue".to_string()
                } else {
                    format!("Directives queue ({} pending)", state.fleet.queued_directives.len())
                },
                "Alt+G / Ctrl+Space q · inspect, open, or cancel queued directives",
                PaletteAction::ShowDirectiveQueue,
            ),
            ("Toggle Mission Control Wall".into(), "Alt+w · live multi-terminal grid", PaletteAction::ToggleWall),
            ("Split side-by-side".into(), "Alt+\\ · 2–3 live harnesses", PaletteAction::SplitVertical),
            ("Split top / bottom".into(), "Alt+- · 2 stacked live harnesses", PaletteAction::SplitHorizontal),
            ("Toggle Live Git Diff".into(), "Alt+d · status, diff, commits", PaletteAction::ToggleGitDiff),
            ("Toggle Companion Shell".into(), "Alt+t · shell in stream folder", PaletteAction::ToggleShell),
            ("Clear prompt safely".into(), "Alt+c / Ctrl+Space c · clear multiline draft without exiting agent", PaletteAction::ClearPrompt),
            ("Pull latest screenshot from phone".into(), "F7 / Ctrl+Space v (or Alt+v over SSH) · fetch Android screenshot via Termux bridge", PaletteAction::PullMobileScreenshot),
            ("Voice note (Gemini transcribe)".into(), "F6 / Ctrl+Space m · record mic & paste transcript into prompt", PaletteAction::ToggleVoice),
            (
                if state.sound_muted {
                    "Unmute notification bell".into()
                } else {
                    "Mute notification bell".into()
                },
                "sonar chime on agent done / waiting",
                PaletteAction::ToggleSound,
            ),
            ("Toggle Zen Zoom".into(), "Alt+z · full-screen active harness", PaletteAction::ToggleZen),
            ("Next stream needing you".into(), "Alt+a · jump to urgent stream", PaletteAction::NextUrgent),
            ("Open in raw tmux".into(), "Alt+Enter · native tmux attach", PaletteAction::RawTmux),
            ("Help & Keybindings".into(), "Alt+? · full shortcut reference", PaletteAction::ShowHelp),
            ("Quit container".into(), "Alt+Q · streams keep running", PaletteAction::Quit),
        ]);
        for (label, detail, action) in cmds {
            items.push(PaletteItem {
                label,
                detail: detail.into(),
                action,
            });
        }

        let q = self.query.trim().to_lowercase();
        if q.is_empty() {
            return items;
        }
        items
            .into_iter()
            .filter(|it| {
                it.label.to_lowercase().contains(&q) || it.detail.to_lowercase().contains(&q)
            })
            .collect()
    }
}

/// Mirrors `bin/desk` NAME regex: `^[a-z0-9][a-z0-9._-]{0,47}$`.
pub fn is_valid_name(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() || bytes.len() > 48 {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    bytes
        .iter()
        .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-' | b'_'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_stream_names_identically_to_bin_desk() {
        assert!(is_valid_name("ui-redesign"));
        assert!(is_valid_name("release-8.3.0"));
        assert!(is_valid_name("a_1"));
        assert!(!is_valid_name(""));
        assert!(!is_valid_name("-leading"));
        assert!(!is_valid_name("UPPER"));
        assert!(!is_valid_name("has space"));
        assert!(!is_valid_name("a/b"));
        assert!(!is_valid_name(&"x".repeat(49)));
    }

    #[test]
    fn switch_proposal_offers_one_yes_per_model_then_dismiss_and_wraps_selection() {
        let mut with_models = SwitchProposalForm::new(SwitchProposal {
            stream_id: "acme/api".into(),
            from: "agy".into(),
            to: "claude".into(),
            models: vec!["opus".into(), "sonnet".into()],
            ..Default::default()
        });
        assert_eq!(
            with_models.choices(),
            vec![
                SwitchChoice::Approve(Some("opus".into())),
                SwitchChoice::Approve(Some("sonnet".into())),
                SwitchChoice::Dismiss,
            ]
        );
        with_models.move_selection(-1);
        assert_eq!(with_models.selected, 2);
        with_models.move_selection(1);
        assert_eq!(with_models.selected, 0);

        let plain = SwitchProposalForm::new(SwitchProposal {
            stream_id: "acme/api".into(),
            from: "claude".into(),
            to: "codex".into(),
            ..Default::default()
        });
        assert_eq!(
            plain.choices(),
            vec![SwitchChoice::Approve(None), SwitchChoice::Dismiss]
        );
    }
}
