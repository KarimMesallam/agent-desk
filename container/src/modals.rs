use crate::actions::OpenTarget;
use crate::config;
use crate::model::{AppState, SavedChat, StreamInfo};

pub const RUNNERS: [&str; 2] = ["tmux", "aoe"];

#[derive(Debug, Clone)]
pub enum ModalState {
    NewStream(NewStreamForm),
    NewProject(NewProjectForm),
    ResumeChat(ResumeChatForm),
    Rename(RenameForm),
    Close(ClosePrompt),
    MoveTab(MoveTabForm),
    SwitchHarness(SwitchForm),
    Directive(DirectiveForm),
    Usage,
    Palette(PaletteState),
    Help,
}

#[derive(Debug, Clone)]
pub struct NewProjectForm {
    pub name: String,
    pub dir: String,
    pub create_dir: bool,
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

    pub fn validate(&self) -> Result<(), String> {
        if !is_valid_name(&self.name) {
            return Err("Use lowercase letters, digits, dot, dash or underscore (max 48).".into());
        }
        let expanded = self.expanded_dir();
        if expanded.is_empty() {
            return Err("Give the project folder path (e.g. ~/my-project).".into());
        }
        if !std::path::Path::new(&expanded).is_dir() && !self.create_dir {
            return Err(format!(
                "{expanded} does not exist — toggle Create dir (Space) to mkdir -p it."
            ));
        }
        Ok(())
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
        let mut projects: Vec<String> = state.fleet.projects.iter().map(|p| p.name.clone()).collect();
        if projects.is_empty() {
            for s in state.fleet.streams.values() {
                if !projects.contains(&s.project) {
                    projects.push(s.project.clone());
                }
            }
            projects.sort();
        }
        let wanted = preferred_project
            .or_else(|| state.active_stream().map(|s| s.project.as_str()));
        let project_idx = wanted
            .and_then(|w| projects.iter().position(|p| p == w))
            .unwrap_or(0);

        Self {
            projects,
            project_idx,
            agents: config::configured_agents(),
            name: String::new(),
            agent_idx: 0,
            worktree: false,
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
        let full = format!("{proj}/{}", self.name);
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
        let gpu_conflict = if s.in_desk
            && !s.is_open_live()
            && state.fleet.harness_is_gpu_slot(&s.agent)
        {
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
    pub projects: Vec<String>,
    pub project_idx: usize,
    pub name: String,
    pub field: usize, // 0=project, 1=name
}

impl MoveTabForm {
    pub fn from_stream(state: &AppState, s: &StreamInfo) -> Self {
        let projects: Vec<String> = state.fleet.projects.iter().map(|p| p.name.clone()).collect();
        let project_idx = projects
            .iter()
            .position(|p| p == &s.project)
            .unwrap_or(0);
        Self {
            session_id: s.id.clone(),
            heading: s.heading().to_string(),
            projects,
            project_idx,
            name: String::new(),
            field: 1,
        }
    }

    pub fn selected_project(&self) -> &str {
        self.projects
            .get(self.project_idx)
            .map(String::as_str)
            .unwrap_or("")
    }
}

#[derive(Debug, Clone)]
pub struct SwitchForm {
    pub stream_id: String,
    pub from_agent: String,
    pub targets: Vec<String>,
    pub target_idx: usize,
    pub note: String,
    pub now: bool,
    pub wait_only: bool,
    pub field: usize, // 0=target, 1=note, 2=now, 3=wait_only
    pub error: Option<String>,
    /// Set on first Enter when target GPU harness is busy; pressing Enter again parks this holder & switches.
    pub park_holder_confirm: Option<String>,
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
        let targets: Vec<String> = switchable
            .iter()
            .filter(|a| a.as_str() != s.agent.as_str())
            .cloned()
            .collect();
        if targets.is_empty() {
            return None;
        }
        Some(Self {
            stream_id: s.id.clone(),
            from_agent: s.agent.clone(),
            targets,
            target_idx: 0,
            note: String::new(),
            now: false,
            wait_only: s.normalized_label() == "Parked",
            field: 0,
            error: None,
            park_holder_confirm: None,
        })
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
            .filter(|&h| h != self.stream_id)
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
        project_names.sort();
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
        let mut target_projects: Vec<String> =
            state.fleet.projects.iter().map(|p| p.name.clone()).collect();
        if target_projects.is_empty() {
            for s in state.fleet.streams.values() {
                if s.in_desk && !target_projects.contains(&s.project) {
                    target_projects.push(s.project.clone());
                }
            }
            target_projects.sort();
        }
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
        if chat.live && chat.agent == "claude" {
            return Err(
                "That Claude chat is still open in a terminal — close it there or Move it from the rail."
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

#[derive(Debug, Clone)]
pub enum PaletteAction {
    OpenStream(String),
    NewStream,
    NewProject,
    ResumeChat,
    RenameStream,
    CloseStream,
    RestoreStream,
    SwitchHarness,
    BroadcastDirective,
    ShowUsage,
    ToggleWall,
    SplitVertical,
    SplitHorizontal,
    ToggleGitDiff,
    ToggleShell,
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

        let cmds = [
            ("New stream", "Alt+n · add stream to a project", PaletteAction::NewStream),
            ("Resume past chat", "Alt+o / Ctrl+Space o · adopt saved Claude/agy/Codex chat", PaletteAction::ResumeChat),
            ("New project", "Alt+N / Ctrl+Space P · register a project folder", PaletteAction::NewProject),
            ("Harness consumption & limits", "Alt+u / Ctrl+Space u · Claude, Gemini, Codex, local harnesses", PaletteAction::ShowUsage),
            ("Rename stream", "Alt+r · live rename current stream", PaletteAction::RenameStream),
            ("Close / Park / Remove stream", "Alt+x · stop or remove stream", PaletteAction::CloseStream),
            ("Restore parked stream", "r · resume saved conversation", PaletteAction::RestoreStream),
            ("Switch harness", "Alt+s · hand off claude ↔ codex ↔ agy", PaletteAction::SwitchHarness),
            ("Broadcast directive", "Alt+g / Ctrl+Space b · send to stream, project, or all", PaletteAction::BroadcastDirective),
            ("Toggle Mission Control Wall", "Alt+w · live multi-terminal grid", PaletteAction::ToggleWall),
            ("Split side-by-side", "Alt+\\ · 2–3 live harnesses", PaletteAction::SplitVertical),
            ("Split top / bottom", "Alt+- · 2 stacked live harnesses", PaletteAction::SplitHorizontal),
            ("Toggle Live Git Diff", "Alt+d · status, diff, commits", PaletteAction::ToggleGitDiff),
            ("Toggle Companion Shell", "Alt+t · shell in stream folder", PaletteAction::ToggleShell),
            (
                if state.sound_muted {
                    "Unmute notification bell"
                } else {
                    "Mute notification bell"
                },
                "sonar chime on agent done / waiting",
                PaletteAction::ToggleSound,
            ),
            ("Toggle Zen Zoom", "Alt+z · full-screen active harness", PaletteAction::ToggleZen),
            ("Next stream needing you", "Alt+a · jump to urgent stream", PaletteAction::NextUrgent),
            ("Open in raw tmux", "Alt+Enter · native tmux attach", PaletteAction::RawTmux),
            ("Help & Keybindings", "Alt+? · full shortcut reference", PaletteAction::ShowHelp),
            ("Quit container", "Alt+Q · streams keep running", PaletteAction::Quit),
        ];
        for (label, detail, action) in cmds {
            items.push(PaletteItem {
                label: label.into(),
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
    bytes.iter().all(|&b| {
        b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-' | b'_')
    })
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
}
