use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Command;
use std::thread;

use crossbeam_channel::{Receiver, Sender};

use crate::desk_api;
use crate::model::{SavedChat, UsageState};

#[derive(Debug, Clone)]
pub enum ActionCmd {
    NewStream {
        project: String,
        stream: String,
        agent: String,
        worktree: bool,
        prompt: String,
        open_target: OpenTarget,
        park_first: Option<String>,
    },
    NewProject {
        name: String,
        dir: String,
        mkdir: bool,
        runner: String,
    },
    RemoveProject {
        name: String,
    },
    RenameStream {
        old_id: String,
        new_name: String,
    },
    ParkStream(String),
    RemoveStream {
        id: String,
        park: bool,
    },
    RestoreStream {
        id: String,
        park_first: Option<String>,
        open_target: OpenTarget,
    },
    RestoreAllStopped {
        ids: Vec<String>,
    },
    ParkInactive {
        keep: Vec<String>,
    },
    ActivateAllParked {
        ids: Vec<String>,
    },
    ResumeInterrupted {
        ids: Vec<String>,
    },
    ReloadStream {
        id: String,
        force: bool,
    },
    EndOutsideTab {
        session_id: String,
        now: bool,
    },
    MoveOutsideTab {
        session_id: String,
        project: String,
        name: Option<String>,
        now: bool,
        park_first: Option<String>,
    },
    SwitchHarness {
        id: String,
        to: String,
        note: String,
        now: bool,
        wait: Option<bool>,
        park_first: Option<String>,
    },
    ForkStream {
        id: String,
        project: String,
        to: String,
        name: String,
        note: String,
        worktree: bool,
        wait: Option<bool>,
        park_first: Option<String>,
    },
    SendText {
        target: String,
        text: String,
        interrupt: bool,
    },
    AnswerRequest {
        req_id: String,
        stream_id: String,
        answers: HashMap<String, String>,
    },
    DismissRequest {
        req_id: String,
        stream_id: String,
    },
    CancelDirective {
        id: String,
        stream_id: String,
    },
    /// Say yes to Phoenix's plan-limit switch proposal for a stream.
    ApproveSwitch {
        stream_id: String,
        model: Option<String>,
    },
    /// Say no to it; Phoenix waits six hours before proposing again.
    DismissSwitch {
        stream_id: String,
    },
    SendDirective {
        text: String,
        streams: Vec<String>,
        mode: String,
        to: String,
    },
    /// Quietly notify `desk seen <id>` in the background (no toast or extra snapshot reload).
    MarkSeen(String),
    /// Quietly delete a consumed `desk shell` request file in the background.
    ConsumeShellRequest(String),
    /// Deliver captured companion shell output back to the requesting agent stream (`desk send`).
    DeliverShellOutput {
        stream_id: String,
        launch: Option<String>,
        text: String,
        auto_watch: bool,
    },
    /// Refresh per-harness consumption (`desk usage --json [--refresh]`).
    RefreshUsage {
        force_refresh: bool,
    },
    /// Load saved past chats (`desk chats --json --limit 120`) for the Resume Chat modal.
    LoadSavedChats,
    /// Resume a saved chat into a new Desk stream (`desk adopt`).
    AdoptChat {
        session_id: String,
        project: String,
        stream: String,
        agent: String,
        dir: Option<String>,
        park_first: Option<String>,
    },
    /// Pull the latest screenshot from the SSH-forwarded Termux/mobile bridge into `/tmp/desk-uploads/`.
    PullMobileScreenshot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenTarget {
    Focus,
    Split,
    Background,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellDeliveryStatus {
    Delivered,
    AgentBusy,
    Failed,
}

#[derive(Debug, Clone, Default)]
pub struct ActionOutcome {
    pub ok: bool,
    pub message: String,
    pub open_stream: Option<(String, OpenTarget)>,
    /// Only focus `open_stream` when the user is still viewing that exact stream in Stage.
    pub only_focus_if_still_active: bool,
    pub renamed: Option<(String, String)>,
    pub detach_session: Option<String>,
    /// Detach only the agent's tmux view PTY (leaving any open companion shell drawer intact).
    pub detach_agent_only: Option<String>,
    pub removed_stream: Option<String>,
    pub removed_project: Option<String>,
    pub finished_restores: Vec<String>,
    pub usage: Option<UsageState>,
    pub saved_chats: Option<Vec<SavedChat>>,
    /// Bracketed-paste text into the currently focused PTY (never presses Enter unless `paste_auto_send`).
    pub paste_into_focused: Option<String>,
    /// Optional explicit stream ID for `paste_into_focused` (captured when voice recording started).
    pub paste_target_stream: Option<String>,
    /// When true, target the stream's companion shell instead of its agent PTY.
    pub paste_target_shell: bool,
    /// When true, send Enter (`\r`) after `paste_into_focused` (Voice `auto_send` setting).
    pub paste_auto_send: bool,
    /// Clears `state.voice_transcribing` when a background voice transcription finishes.
    pub voice_done: bool,
    /// Result of an `ActionCmd::DeliverShellOutput` attempt (drives busy-retry and `--close`).
    pub shell_delivery_result: Option<(String, ShellDeliveryStatus)>,
}

pub fn desk_bin() -> String {
    if let Ok(p) = std::env::var("DESK_BIN")
        && !p.is_empty()
    {
        let path = PathBuf::from(&p);
        if path.is_dir() {
            let nested = path.join("desk");
            if nested.is_file() {
                return nested.to_string_lossy().to_string();
            }
        } else {
            return p;
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join("desk");
        if sibling.is_file() {
            return sibling.to_string_lossy().to_string();
        }
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
    {
        let local = PathBuf::from(home).join(".local/bin/desk");
        if local.is_file() {
            return local.to_string_lossy().to_string();
        }
    }
    "desk".to_string()
}

pub fn spawn_action_worker(cmd_rx: Receiver<ActionCmd>, out_tx: Sender<ActionOutcome>) {
    let _ = thread::Builder::new()
        .name("action-worker".into())
        .spawn(move || {
            let bin = desk_bin();
            while let Ok(cmd) = cmd_rx.recv() {
                if let ActionCmd::MarkSeen(id) = cmd {
                    let _ = run_desk(&bin, &["seen".into(), id]);
                    continue;
                }
                if let ActionCmd::ConsumeShellRequest(id) = cmd {
                    desk_api::remove_shell_request_file(&id);
                    continue;
                }
                let outcome = execute(&bin, cmd);
                if out_tx.send(outcome).is_err() {
                    break;
                }
            }
        });
}

fn run_desk(bin: &str, args: &[String]) -> Result<String, String> {
    let out = Command::new(bin)
        .args(args)
        .output()
        .map_err(|e| format!("failed to run desk: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&out.stderr)
        .trim()
        .strip_prefix("desk: ")
        .unwrap_or_else(|| std::str::from_utf8(&out.stderr).unwrap_or("").trim())
        .to_string();
    if out.status.success() {
        Ok(if stdout.is_empty() {
            "done".into()
        } else {
            stdout
        })
    } else {
        Err(if stderr.is_empty() {
            if stdout.is_empty() {
                format!("exit {}", out.status)
            } else {
                stdout
            }
        } else {
            stderr
        })
    }
}

fn execute(bin: &str, cmd: ActionCmd) -> ActionOutcome {
    match cmd {
        ActionCmd::NewStream {
            project,
            stream,
            agent,
            worktree,
            prompt,
            open_target,
            park_first,
        } => {
            if let Some(holder) = &park_first
                && let Err(e) = run_desk(bin, &["park".into(), holder.clone()])
            {
                return err_outcome(format!("could not park {holder}: {e}"));
            }
            let full_id = format!("{project}/{stream}");
            let args = build_new_stream_args(&project, &stream, &agent, worktree, &prompt);
            match run_desk(bin, &args) {
                Ok(_) => ActionOutcome {
                    ok: true,
                    message: match &park_first {
                        Some(h) => format!("Parked {h} & started {full_id}"),
                        None => format!("Started {full_id}"),
                    },
                    open_stream: if open_target == OpenTarget::Background {
                        None
                    } else {
                        Some((full_id, open_target))
                    },
                    detach_session: park_first,
                    ..Default::default()
                },
                Err(e) => err_outcome(e),
            }
        }
        ActionCmd::NewProject {
            name,
            dir,
            mkdir,
            runner,
        } => {
            let mut args = vec!["project".into(), name.clone(), dir.clone()];
            if mkdir {
                args.push("--mkdir".into());
            }
            if !runner.is_empty() && runner != "tmux" {
                args.push("--runner".into());
                args.push(runner);
            }
            match run_desk(bin, &args) {
                Ok(_) => ok_outcome(format!(
                    "Registered project {name} ({dir}) — Alt+n to add a stream"
                )),
                Err(e) => err_outcome(e),
            }
        }
        ActionCmd::RemoveProject { name } => {
            match run_desk(bin, &["project".into(), name.clone(), "--remove".into()]) {
                Ok(_) => ActionOutcome {
                    ok: true,
                    message: format!("Removed project {name} from Desk (files untouched)"),
                    removed_project: Some(name),
                    ..Default::default()
                },
                Err(e) => err_outcome(e),
            }
        }
        ActionCmd::RenameStream { old_id, new_name } => {
            let project = old_id.split('/').next().unwrap_or("").to_string();
            let new_id = format!("{project}/{new_name}");
            match run_desk(bin, &["rename".into(), old_id.clone(), new_name]) {
                Ok(_) => ActionOutcome {
                    ok: true,
                    message: format!("Renamed {old_id} → {new_id}"),
                    renamed: Some((old_id, new_id)),
                    ..Default::default()
                },
                Err(e) => err_outcome(e),
            }
        }
        ActionCmd::ParkStream(id) => match run_desk(bin, &["park".into(), id.clone()]) {
            Ok(_) => ActionOutcome {
                ok: true,
                message: format!("Parked {id} (conversation kept)"),
                detach_session: Some(id),
                ..Default::default()
            },
            Err(e) => err_outcome(e),
        },
        ActionCmd::ReloadStream { id, force } => {
            let mut args = vec!["reload".into(), id.clone()];
            if force {
                args.push("--force".into());
            }
            match run_desk(bin, &args) {
                Ok(msg) => ActionOutcome {
                    ok: true,
                    message: if msg.trim().is_empty() {
                        format!("Reloaded {id}")
                    } else {
                        msg
                    },
                    detach_agent_only: Some(id.clone()),
                    open_stream: Some((id.clone(), OpenTarget::Focus)),
                    only_focus_if_still_active: true,
                    finished_restores: vec![id],
                    ..Default::default()
                },
                Err(e) => ActionOutcome {
                    ok: false,
                    message: e,
                    finished_restores: vec![id],
                    ..Default::default()
                },
            }
        }
        ActionCmd::RemoveStream { id, park } => {
            let mut args = vec!["rm".into(), id.clone()];
            if park {
                args.push("--park".into());
            }
            match run_desk(bin, &args) {
                Ok(_) => ActionOutcome {
                    ok: true,
                    message: format!("Removed {id} from Desk (conversation & files kept)"),
                    detach_session: Some(id.clone()),
                    removed_stream: Some(id),
                    ..Default::default()
                },
                Err(e) => err_outcome(e),
            }
        }
        ActionCmd::RestoreStream {
            id,
            park_first,
            open_target,
        } => {
            if let Some(holder) = &park_first
                && let Err(e) = run_desk(bin, &["park".into(), holder.clone()])
            {
                return ActionOutcome {
                    ok: false,
                    message: format!("could not park {holder}: {e}"),
                    finished_restores: vec![id],
                    ..Default::default()
                };
            }
            match run_desk(bin, &["restore".into(), id.clone()]) {
                Ok(_) => ActionOutcome {
                    ok: true,
                    message: match &park_first {
                        Some(h) => format!("Parked {h} & restored {id}"),
                        None => format!("Restored {id}"),
                    },
                    open_stream: if open_target == OpenTarget::Background {
                        None
                    } else {
                        Some((id.clone(), open_target))
                    },
                    only_focus_if_still_active: true,
                    detach_session: park_first,
                    finished_restores: vec![id],
                    ..Default::default()
                },
                Err(e) => ActionOutcome {
                    ok: false,
                    message: e,
                    finished_restores: vec![id],
                    ..Default::default()
                },
            }
        }
        ActionCmd::ResumeInterrupted { ids } => {
            match run_desk(
                bin,
                &[
                    "restore".into(),
                    "--interrupted".into(),
                    "--continue".into(),
                ],
            ) {
                Ok(out) => {
                    let msg = out
                        .lines()
                        .rev()
                        .find(|l| !l.trim().is_empty())
                        .map(|l| l.trim().to_string())
                        .unwrap_or_else(|| format!("Resumed {} interrupted stream(s)", ids.len()));
                    ActionOutcome {
                        ok: true,
                        message: msg,
                        finished_restores: ids,
                        ..Default::default()
                    }
                }
                Err(e) => ActionOutcome {
                    ok: false,
                    message: e,
                    finished_restores: ids,
                    ..Default::default()
                },
            }
        }
        ActionCmd::RestoreAllStopped { ids } => match run_desk(bin, &["restore".into()]) {
            Ok(out) => {
                // Partial failures have a nonzero exit and a summary on stderr.
                let restored = out
                    .lines()
                    .filter(|line| line.contains(" restored"))
                    .count();
                let msg = if restored == 0 {
                    "All unparked streams are already open".into()
                } else {
                    format!("Restored {restored} stopped stream(s)")
                };
                ActionOutcome {
                    ok: true,
                    message: msg,
                    finished_restores: ids,
                    ..Default::default()
                }
            }
            Err(e) => ActionOutcome {
                ok: false,
                message: e,
                finished_restores: ids,
                ..Default::default()
            },
        },
        ActionCmd::ParkInactive { keep } => {
            let mut args = vec!["park".into(), "--inactive".into()];
            for id in keep {
                args.push("--keep".into());
                args.push(id);
            }
            match run_desk(bin, &args) {
                Ok(out) => {
                    let msg = out
                        .lines()
                        .rev()
                        .find(|l| !l.trim().is_empty())
                        .unwrap_or("Parked inactive streams")
                        .trim()
                        .to_string();
                    ok_outcome(msg)
                }
                Err(e) => err_outcome(e),
            }
        }
        ActionCmd::ActivateAllParked { ids } => {
            match run_desk(bin, &["restore".into(), "--all".into()]) {
                Ok(out) => {
                    let msg = out
                        .lines()
                        .rev()
                        .find(|l| !l.trim().is_empty())
                        .unwrap_or("Activated parked streams")
                        .trim()
                        .to_string();
                    ActionOutcome {
                        ok: true,
                        message: msg,
                        finished_restores: ids,
                        ..Default::default()
                    }
                }
                Err(e) => ActionOutcome {
                    ok: false,
                    message: e,
                    finished_restores: ids,
                    ..Default::default()
                },
            }
        }
        ActionCmd::EndOutsideTab { session_id, now } => {
            let mut args = vec!["end".into(), session_id.clone()];
            if now {
                args.push("--now".into());
            }
            match run_desk(bin, &args) {
                Ok(msg) => ok_outcome(msg),
                Err(e) => err_outcome(e),
            }
        }
        ActionCmd::MoveOutsideTab {
            session_id,
            project,
            name,
            now,
            park_first,
        } => {
            if let Some(holder) = &park_first
                && let Err(e) = run_desk(bin, &["park".into(), holder.clone()])
            {
                return err_outcome(format!("could not park {holder}: {e}"));
            }
            let mut args = vec!["move".into(), session_id, project];
            if let Some(n) = name
                && !n.trim().is_empty()
            {
                args.push(n.trim().to_string());
            }
            if now {
                args.push("--now".into());
            }
            match run_desk(bin, &args) {
                Ok(msg) => {
                    let new_id = msg.split_whitespace().next().map(str::to_string);
                    ActionOutcome {
                        ok: true,
                        message: msg,
                        open_stream: new_id.map(|id| (id, OpenTarget::Focus)),
                        detach_session: park_first,
                        ..Default::default()
                    }
                }
                Err(e) => err_outcome(e),
            }
        }
        ActionCmd::SwitchHarness {
            id,
            to,
            note,
            now,
            wait,
            park_first,
        } => {
            if let Some(holder) = &park_first
                && let Err(e) = run_desk(bin, &["park".into(), holder.clone()])
            {
                return err_outcome(format!("could not park {holder}: {e}"));
            }
            let mut args = vec!["switch".into(), id.clone(), "--to".into(), to.clone()];
            if !note.trim().is_empty() {
                args.push("--note".into());
                args.push(note.trim().to_string());
            }
            if now {
                args.push("--now".into());
            }
            match wait {
                Some(true) => args.push("--wait".into()),
                Some(false) => args.push("--carry-on".into()),
                None => {}
            }
            match run_desk(bin, &args) {
                Ok(_) => ActionOutcome {
                    ok: true,
                    message: match &park_first {
                        Some(h) => format!("Parked {h} & switched {id} → {to}"),
                        None => format!("Switched {id} → {to}"),
                    },
                    detach_session: Some(id),
                    ..Default::default()
                },
                Err(e) => err_outcome(e),
            }
        }
        ActionCmd::ForkStream {
            id,
            project,
            to,
            name,
            note,
            worktree,
            wait,
            park_first,
        } => {
            if let Some(holder) = &park_first
                && let Err(e) = run_desk(bin, &["park".into(), holder.clone()])
            {
                return err_outcome(format!("could not park {holder}: {e}"));
            }
            let mut args = vec![
                "fork".into(),
                id.clone(),
                "--to".into(),
                to.clone(),
                "--name".into(),
                name.clone(),
            ];
            if worktree {
                args.push("--worktree".into());
            }
            if !note.trim().is_empty() {
                args.push("--note".into());
                args.push(note.trim().to_string());
            }
            match wait {
                Some(true) => args.push("--wait".into()),
                Some(false) => args.push("--carry-on".into()),
                None => {}
            }
            let new_id = format!("{project}/{name}");
            match run_desk(bin, &args) {
                Ok(_) => ActionOutcome {
                    ok: true,
                    message: match &park_first {
                        Some(h) => format!("Parked {h} & forked {id} → {new_id} ({to})"),
                        None => format!("Forked {id} → {new_id} ({to})"),
                    },
                    open_stream: Some((new_id, OpenTarget::Focus)),
                    detach_session: park_first,
                    ..Default::default()
                },
                Err(e) => err_outcome(e),
            }
        }
        ActionCmd::SendText {
            target,
            text,
            interrupt,
        } => {
            let mut args = vec!["send".into(), target.clone()];
            if interrupt {
                args.push("--interrupt".into());
            }
            args.push(text);
            match run_desk(bin, &args) {
                Ok(_) => ok_outcome(format!("Sent to {target}")),
                Err(e) => err_outcome(e),
            }
        }
        ActionCmd::AnswerRequest {
            req_id,
            stream_id,
            answers,
        } => match desk_api::post_answer(&req_id, &answers) {
            Ok(()) => ok_outcome(format!("Answered {stream_id}")),
            Err(e) => err_outcome(format!("Answer failed: {e}")),
        },
        ActionCmd::DismissRequest { req_id, stream_id } => match desk_api::post_dismiss(&req_id) {
            Ok(()) => ok_outcome(format!("Dismissed question for {stream_id}")),
            Err(e) => err_outcome(format!("Dismiss failed: {e}")),
        },
        ActionCmd::CancelDirective { id, stream_id } => {
            match desk_api::post_cancel_directive(&id) {
                Ok(()) => ok_outcome(format!("Cancelled queued directive for {stream_id}")),
                Err(e) => err_outcome(format!("Cancel directive failed: {e}")),
            }
        }
        ActionCmd::ApproveSwitch { stream_id, model } => {
            match desk_api::post_switch_approve(&stream_id, model.as_deref()) {
                Ok(said) if !said.is_empty() => ok_outcome(said),
                Ok(_) => ok_outcome(format!("Switched {stream_id}")),
                Err(e) => err_outcome(format!("{stream_id} did not switch: {e}")),
            }
        }
        ActionCmd::DismissSwitch { stream_id } => match desk_api::post_switch_dismiss(&stream_id) {
            Ok(_) => ok_outcome(format!("Kept {stream_id} where it is")),
            Err(e) => err_outcome(format!("Dismiss failed: {e}")),
        },
        ActionCmd::SendDirective {
            text,
            streams,
            mode,
            to,
        } => match desk_api::post_directive(&text, &streams, &mode, &to) {
            Ok(()) => ok_outcome(format!("Directive queued → {to}")),
            Err(_) => {
                // Standalone / pre-Phase-1 Phoenix fallback: send directly via `desk send`.
                let interrupt = mode == "now";
                let mut sent = 0usize;
                let mut last_err = None;
                for target in &streams {
                    let mut args = vec!["send".into(), target.clone()];
                    if interrupt {
                        args.push("--interrupt".into());
                    }
                    args.push(text.clone());
                    match run_desk(bin, &args) {
                        Ok(_) => sent += 1,
                        Err(e) => last_err = Some(e),
                    }
                }
                if sent > 0 {
                    ok_outcome(format!("Broadcast sent → {sent}/{} ({to})", streams.len()))
                } else {
                    err_outcome(format!(
                        "Broadcast failed: {}",
                        last_err.unwrap_or_else(|| "no live target streams".into())
                    ))
                }
            }
        },
        ActionCmd::RefreshUsage { force_refresh } => {
            match desk_api::read_local_usage(force_refresh) {
                Ok(usage) => ActionOutcome {
                    ok: true,
                    message: if force_refresh {
                        "Refreshed live harness consumption".into()
                    } else {
                        String::new()
                    },
                    usage: Some(usage),
                    ..Default::default()
                },
                Err(e) => err_outcome(format!("Usage refresh failed: {e}")),
            }
        }
        ActionCmd::LoadSavedChats => {
            match run_desk(
                bin,
                &[
                    "chats".into(),
                    "--json".into(),
                    "--limit".into(),
                    "120".into(),
                ],
            ) {
                Ok(raw) => match serde_json::from_str::<Vec<SavedChat>>(&raw) {
                    Ok(chats) => ActionOutcome {
                        ok: true,
                        saved_chats: Some(chats),
                        ..Default::default()
                    },
                    Err(e) => err_outcome(format!("Invalid saved chats JSON: {e}")),
                },
                Err(e) => err_outcome(format!("Could not list saved chats: {e}")),
            }
        }
        ActionCmd::AdoptChat {
            session_id,
            project,
            stream,
            agent,
            dir,
            park_first,
        } => {
            if let Some(holder) = &park_first
                && let Err(e) = run_desk(bin, &["park".into(), holder.clone()])
            {
                return err_outcome(format!("could not park {holder}: {e}"));
            }
            let full_id = format!("{project}/{stream}");
            let mut args = vec![
                "adopt".into(),
                session_id,
                project,
                stream,
                "--agent".into(),
                agent,
            ];
            if let Some(d) = dir
                && !d.trim().is_empty()
            {
                args.push("--dir".into());
                args.push(d);
            }
            match run_desk(bin, &args) {
                Ok(_) => ActionOutcome {
                    ok: true,
                    message: match &park_first {
                        Some(h) => format!("Parked {h} & resumed {full_id}"),
                        None => format!("Resumed {full_id}"),
                    },
                    open_stream: Some((full_id, OpenTarget::Focus)),
                    detach_session: park_first,
                    ..Default::default()
                },
                Err(e) => err_outcome(e),
            }
        }
        ActionCmd::PullMobileScreenshot => {
            let bridge = crate::links::mobile_bridge_url();
            let dest_dir = std::env::temp_dir().join("desk-uploads");
            match crate::links::pull_mobile_screenshot(&bridge, &dest_dir) {
                Ok(path) => {
                    let name = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("screenshot.png")
                        .to_string();
                    ActionOutcome {
                        ok: true,
                        message: format!("Attached screenshot: {name}"),
                        paste_into_focused: Some(format!("{} ", path.display())),
                        ..Default::default()
                    }
                }
                Err(err) => err_outcome(err),
            }
        }
        ActionCmd::DeliverShellOutput {
            stream_id,
            launch,
            text,
            auto_watch,
        } => {
            let mut args = vec!["send".into(), stream_id.clone()];
            if let Some(token) = launch {
                args.extend(["--if-launch".into(), token, "--if-idle".into()]);
            }
            args.extend(["--".into(), text]);
            match run_desk(bin, &args) {
                Ok(_) => ActionOutcome {
                    ok: true,
                    message: format!("⌘ Sent companion shell output to {stream_id}"),
                    shell_delivery_result: auto_watch
                        .then_some((stream_id, ShellDeliveryStatus::Delivered)),
                    ..Default::default()
                },
                Err(err) if auto_watch && err.contains("Agent is busy") => ActionOutcome {
                    ok: true,
                    message: String::new(),
                    shell_delivery_result: Some((stream_id, ShellDeliveryStatus::AgentBusy)),
                    ..Default::default()
                },
                Err(err) => ActionOutcome {
                    ok: false,
                    message: format!("Could not send shell output to {stream_id}: {err}"),
                    shell_delivery_result: auto_watch
                        .then_some((stream_id, ShellDeliveryStatus::Failed)),
                    ..Default::default()
                },
            }
        }
        ActionCmd::MarkSeen(_) | ActionCmd::ConsumeShellRequest(_) => ActionOutcome {
            ok: true,
            ..Default::default()
        },
    }
}

fn ok_outcome(msg: String) -> ActionOutcome {
    ActionOutcome {
        ok: true,
        message: msg,
        ..Default::default()
    }
}

fn err_outcome(msg: String) -> ActionOutcome {
    ActionOutcome {
        ok: false,
        message: msg,
        ..Default::default()
    }
}

/// Build `desk new` arguments with harness-specific initial-prompt flags (`agy` requires `-i`,
/// `opencode` requires `--prompt`, Claude/Codex accept positional) and Claude-only `--worktree`.
fn build_new_stream_args(
    project: &str,
    stream: &str,
    agent: &str,
    worktree: bool,
    prompt: &str,
) -> Vec<String> {
    let mut args = vec![
        "new".into(),
        project.into(),
        stream.into(),
        "--agent".into(),
        agent.into(),
    ];
    if worktree && crate::config::harness_supports_worktree(agent) {
        args.push("--worktree".into());
    }
    let trimmed = prompt.trim();
    if !trimmed.is_empty() {
        args.push("--".into());
        if let Some(flag) = crate::config::harness_prompt_flag(agent) {
            args.push(flag);
        }
        args.push(trimmed.to_string());
    }
    args
}

#[cfg(test)]
mod tests {
    use super::build_new_stream_args;

    #[test]
    fn builds_harness_specific_prompt_and_worktree_flags_for_desk_new() {
        assert_eq!(
            build_new_stream_args("webapp", "auth-fix", "agy", true, "Fix auth flow"),
            vec![
                "new",
                "webapp",
                "auth-fix",
                "--agent",
                "agy",
                "--",
                "-i",
                "Fix auth flow",
            ]
        );
        assert_eq!(
            build_new_stream_args("webapp", "auth-fix", "claude", true, "Fix auth flow"),
            vec![
                "new",
                "webapp",
                "auth-fix",
                "--agent",
                "claude",
                "--worktree",
                "--",
                "Fix auth flow",
            ]
        );
        assert_eq!(
            build_new_stream_args("webapp", "auth-fix", "opencode", true, "Fix auth flow"),
            vec![
                "new",
                "webapp",
                "auth-fix",
                "--agent",
                "opencode",
                "--",
                "--prompt",
                "Fix auth flow",
            ]
        );
        assert_eq!(
            build_new_stream_args("webapp", "auth-fix", "codex", true, "Fix auth flow"),
            vec![
                "new",
                "webapp",
                "auth-fix",
                "--agent",
                "codex",
                "--",
                "Fix auth flow",
            ]
        );
        // Blank prompt adds no `--` args.
        assert_eq!(
            build_new_stream_args("webapp", "auth-fix", "agy", false, "   "),
            vec!["new", "webapp", "auth-fix", "--agent", "agy"]
        );

        // Custom `opencode_like` harness inherits `--prompt` and no `--worktree`, and is switchable.
        let mut cfg = crate::config::UserConfig::default();
        cfg.harnesses.insert(
            "local-oc".into(),
            crate::config::HarnessConfig {
                binary: Some("opencode-local".into()),
                opencode_like: Some(true),
                exclusive_slot: Some("gpu".into()),
                ..Default::default()
            },
        );
        crate::config::apply_in_memory(cfg);
        assert!(crate::config::harness_is_opencode_like("local-oc"));
        assert!(crate::config::switchable_agents().contains(&"local-oc".to_string()));
        assert_eq!(
            build_new_stream_args("webapp", "auth-fix", "local-oc", true, "Fix auth flow"),
            vec![
                "new",
                "webapp",
                "auth-fix",
                "--agent",
                "local-oc",
                "--",
                "--prompt",
                "Fix auth flow",
            ]
        );
        crate::config::apply_in_memory(crate::config::UserConfig::default());
    }
}
