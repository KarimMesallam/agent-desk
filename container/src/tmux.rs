use std::collections::HashMap;
use std::process::Command;

pub const VIEW_PREFIX: &str = "_desk_v_";

pub fn tmux_name(stream_id: &str) -> String {
    stream_id.replace(['.', ':'], "_")
}

#[derive(Debug, Clone)]
pub struct TmuxSessionFact {
    pub owner: String,
    pub launch: String,
    pub attached: bool,
    pub touched_at: Option<i64>,
    pub session_created: Option<i64>,
    pub pane_id: String,
    pub command: String,
    pub desk_mark: String,
    pub desk_note: String,
    pub pane_in_mode: bool,
}

#[derive(Debug, Clone, Default)]
pub struct TmuxClient {
    pub socket: Option<String>,
}

impl TmuxClient {
    pub fn from_env() -> Self {
        Self {
            socket: std::env::var("DESK_TMUX_SOCKET")
                .ok()
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    std::fs::read_to_string(crate::desk_api::desk_home().join("tmux-socket"))
                        .ok()
                        .map(|s| s.trim().to_owned())
                        .filter(|s| !s.is_empty())
                }),
        }
    }

    fn cmd(&self) -> Command {
        let mut c = Command::new("tmux");
        if let Some(sock) = &self.socket {
            c.arg("-L").arg(sock);
        }
        c
    }

    /// Exit tmux copy-mode on `pane_id` if active (100% no-op when not in copy-mode; never injects text).
    #[cfg(not(test))]
    pub fn cancel_copy_mode(&self, pane_id: &str) {
        let _ = self
            .cmd()
            .args(["send-keys", "-t", pane_id, "-X", "cancel"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }

    /// Read all open tmux sessions, marks, and agent panes in ONE single tmux invocation (~3.7 ms).
    /// Folds `_desk_v_*` grouped views onto their target session group.
    pub fn list_sessions(&self) -> HashMap<String, TmuxSessionFact> {
        let out = self
            .cmd()
            .args([
                "list-panes",
                "-a",
                "-F",
                "#{session_name}\t#{session_group}\t#{session_attached}\t#{session_activity}\t#{pane_id}\t#{@desk_agent}\t#{pane_current_command}\t#{@desk}\t#{@desk_note}\t#{pane_in_mode}\t#{session_created}\t#{@desk_owner}\t#{@desk_launch}",
            ])
            .output();
        let Ok(out) = out else {
            return HashMap::new();
        };
        if !out.status.success() {
            return HashMap::new();
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        let mut raw: HashMap<String, (TmuxSessionFact, bool, String)> = HashMap::new();
        let mut views: HashMap<String, (bool, Option<i64>)> = HashMap::new();

        for line in stdout.lines() {
            let parts: Vec<&str> = line.split('\t').collect();
            if parts.len() < 9 {
                continue;
            }
            let name = parts[0];
            let group = parts[1];
            let attached = parts[2] != "0";
            let touched_at = parts[3].parse::<i64>().ok();
            let pane_id = parts[4];
            let marked_agent = parts[5] == "1";
            let command = parts[6];
            let desk_mark = parts[7];
            let desk_note = parts[8];
            let pane_in_mode = parts.get(9).is_some_and(|v| *v != "0" && !v.is_empty());
            let session_created = parts.get(10).and_then(|v| v.parse::<i64>().ok());

            if name.starts_with(VIEW_PREFIX) {
                if !group.is_empty() {
                    let entry = views.entry(group.to_string()).or_insert((false, None));
                    entry.0 = entry.0 || attached;
                    if let Some(t) = touched_at {
                        entry.1 = Some(entry.1.map_or(t, |p| p.max(t)));
                    }
                }
                continue;
            }

            let pane_num = pane_id
                .trim_start_matches('%')
                .parse::<u32>()
                .unwrap_or(u32::MAX);
            raw.entry(name.to_string())
                .and_modify(|(fact, has_marked, _grp)| {
                    let cur_num = fact
                        .pane_id
                        .trim_start_matches('%')
                        .parse::<u32>()
                        .unwrap_or(u32::MAX);
                    if (pane_num < cur_num || marked_agent) && !*has_marked {
                        fact.pane_id = pane_id.to_string();
                        fact.command = command.to_string();
                        fact.pane_in_mode = pane_in_mode;
                        if marked_agent {
                            *has_marked = true;
                        }
                    }
                })
                .or_insert_with(|| {
                    (
                        TmuxSessionFact {
                            owner: parts.get(11).unwrap_or(&"").to_string(),
                            launch: parts.get(12).unwrap_or(&"").to_string(),
                            attached,
                            touched_at,
                            session_created,
                            pane_id: pane_id.to_string(),
                            command: command.to_string(),
                            desk_mark: desk_mark.to_string(),
                            desk_note: desk_note.to_string(),
                            pane_in_mode,
                        },
                        marked_agent,
                        group.to_string(),
                    )
                });
        }

        let mut sessions = HashMap::with_capacity(raw.len());
        for (name, (mut fact, _marked, group)) in raw {
            let view_key = if group.is_empty() {
                name.as_str()
            } else {
                group.as_str()
            };
            if let Some((v_att, v_at)) = views.get(view_key) {
                fact.attached = fact.attached || *v_att;
                if let Some(t) = v_at {
                    fact.touched_at = Some(fact.touched_at.map_or(*t, |p| p.max(*t)));
                }
            }
            sessions.insert(name, fact);
        }
        sessions
    }

    /// Capture multiple visible tmux panes with ANSI colors in ONE single batched tmux call (~5.7 ms for 9 panes).
    pub fn capture_panes_ansi(&self, targets: &[(String, String)]) -> HashMap<String, String> {
        self.capture_panes_batch(targets, true)
    }

    /// Capture multiple tmux panes as plain text in ONE single batched tmux call (used for
    /// standalone `agy` / `codex` working-state detection when Phoenix is not connected).
    pub fn capture_panes_plain(&self, targets: &[(String, String)]) -> HashMap<String, String> {
        self.capture_panes_batch(targets, false)
    }

    fn capture_panes_batch(
        &self,
        targets: &[(String, String)],
        with_ansi: bool,
    ) -> HashMap<String, String> {
        if targets.is_empty() {
            return HashMap::new();
        }
        let sentinel = format!("__DESK_WALL_{}__", std::process::id());
        let mut args: Vec<String> = Vec::with_capacity(targets.len() * 8);
        for (idx, (key, pane_target)) in targets.iter().enumerate() {
            if idx > 0 {
                args.push(";".to_string());
            }
            args.push("display-message".to_string());
            args.push("-p".to_string());
            args.push(format!("{sentinel}{key}"));
            args.push(";".to_string());
            args.push("capture-pane".to_string());
            args.push("-p".to_string());
            if with_ansi {
                args.push("-e".to_string());
            }
            args.push("-t".to_string());
            args.push(pane_target.clone());
        }
        let Ok(out) = self.cmd().args(&args).output() else {
            return HashMap::new();
        };
        if !out.status.success() {
            return HashMap::new();
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let mut result = HashMap::with_capacity(targets.len());
        let mut cur_key: Option<String> = None;
        let mut buf: Vec<&str> = Vec::new();
        for line in text.lines() {
            if let Some(key) = line.strip_prefix(&sentinel) {
                if let Some(prev) = cur_key.take() {
                    result.insert(prev, buf.join("\n"));
                }
                cur_key = Some(key.to_string());
                buf.clear();
            } else if cur_key.is_some() {
                buf.push(line);
            }
        }
        if let Some(prev) = cur_key {
            result.insert(prev, buf.join("\n"));
        }
        result
    }

    /// Switch a specific tmux client to a session (used in `--popup` mode).
    pub fn switch_client(&self, client: Option<&str>, session: &str) -> bool {
        let mut args = vec!["switch-client".to_string()];
        if let Some(c) = client
            && !c.is_empty()
        {
            args.push("-c".to_string());
            args.push(c.to_string());
        }
        args.push("-t".to_string());
        args.push(format!("={session}"));
        self.cmd().args(&args).status().is_ok_and(|s| s.success())
    }

    /// Run raw interactive `tmux attach-session` / `switch-client` (escape hatch `Alt+Enter`).
    pub fn exec_raw_attach(&self, session: &str) {
        let inside = std::env::var_os("TMUX").is_some();
        let target = format!("={session}");
        let mut cmd = self.cmd();
        if inside {
            cmd.args(["switch-client", "-t", &target]);
        } else {
            cmd.args(["attach-session", "-t", &target]);
        }
        let _ = cmd.status();
    }
}
