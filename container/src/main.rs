mod actions;
mod bidi;
mod config;
mod desk_api;
mod git;
mod input_encode;
mod layout;
mod links;
mod modals;
mod model;
mod persist;
mod pty_pool;
mod shell_watch;
mod sound;
mod terminal_guard;
mod theme;
mod tmux;
mod ui;
mod voice;
mod vt_render;
mod wall_poller;

use std::collections::HashMap;
use std::env;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::{Select, Sender, bounded, tick};
use crossterm::event::{
    self, Event as CEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};

use crate::actions::{ActionCmd, ActionOutcome, OpenTarget, spawn_action_worker};
use crate::desk_api::{
    SyncEvent, WakeSocketGuard, read_local_snapshot, read_local_snapshot_probed, spawn_sync_thread,
    spawn_update_check_once, wake_socket_path,
};
use crate::git::{GitQuery, GitSnapshot, spawn_git_worker};
use crate::layout::{ShellAreas, wall_grid};
use crate::modals::{
    ClosePrompt, DirectiveForm, DirectiveQueueState, ModalState, MoveTabForm, NewProjectForm,
    NewStreamForm, PaletteAction, PaletteState, RUNNERS, RemoveProjectForm, RenameForm,
    ResumeChatForm, SettingsForm, SettingsTab, SwitchChoice, SwitchForm, SwitchProposalForm,
};
use crate::model::{
    AppState, ClickTarget, FocusTarget, InspectorTab, PendingPaneClick, PendingTapCursor, RailRow,
    ResizeDrag, StreamInfo, TextSelection, Toast, WorkspaceMode,
};
use crate::pty_pool::{PtyNotice, PtyPool};
use crate::sound::{BellKind, SoundPlayer};
use crate::terminal_guard::{TerminalGuard, copy_to_clipboard, emit_osc52, restore_terminal};
use crate::tmux::TmuxClient;
use crate::wall_poller::{WallPlan, WallUpdate, spawn_wall_poller};

struct CliOpts {
    mode: WorkspaceMode,
    popup: bool,
    client: Option<String>,
    current: Option<String>,
    open_new: bool,
    show_version: bool,
}

fn parse_args() -> CliOpts {
    let mut opts = CliOpts {
        mode: WorkspaceMode::Focus,
        popup: false,
        client: None,
        current: None,
        open_new: false,
        show_version: false,
    };
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-V" | "--version" => opts.show_version = true,
            "--mode" => {
                if let Some(m) = args.next() {
                    opts.mode = match m.as_str() {
                        "wall" => WorkspaceMode::Wall,
                        "split" => WorkspaceMode::SplitVertical,
                        "zen" => WorkspaceMode::Zen,
                        _ => WorkspaceMode::Focus,
                    };
                }
            }
            "--popup" => opts.popup = true,
            "--client" => opts.client = args.next(),
            "--current" => opts.current = args.next(),
            "--new" => opts.open_new = true,
            _ => {}
        }
    }
    opts
}

struct Workers {
    action_tx: Sender<ActionCmd>,
    git_tx: Sender<GitQuery>,
}

fn is_disconnect_io_error(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::BrokenPipe || err.raw_os_error() == Some(5)
}

fn check_nested_ui_guard(opts: &CliOpts) -> Result<(), String> {
    if opts.popup || opts.show_version {
        return Ok(());
    }
    if env::var("DESK_ALLOW_NESTED")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
    {
        return Ok(());
    }
    if env::var("DESK_UI").ok().is_some_and(|v| v.trim() == "1") {
        return Err(
            "Already inside Agent Desk (nested desk-ui can crash tmux). Detach first (Ctrl+Space d / Alt+Q), or set DESK_ALLOW_NESTED=1."
                .to_string(),
        );
    }
    if let Ok(stream) = env::var("DESK_STREAM")
        && !stream.trim().is_empty()
    {
        return Err(format!(
            "Already inside Desk stream '{}' (nested desk-ui can crash tmux). Detach first (Ctrl+Space d / Alt+Q), or set DESK_ALLOW_NESTED=1.",
            stream.trim()
        ));
    }
    Ok(())
}

fn main() {
    if let Err(err) = run() {
        // SSH/terminal disconnect returns EIO (os error 5) or BrokenPipe on stderr/stdout;
        // exit cleanly instead of letting Rust's Result Termination panic writing to dead stderr.
        if is_disconnect_io_error(&err) {
            return;
        }
        terminal_guard::log_crash("io_error", &err.to_string());
        use std::io::Write as _;
        let _ = writeln!(io::stderr(), "desk-ui: {err}");
        std::process::exit(1);
    }
}

fn new_stream_dialog(state: &AppState) -> ModalState {
    if state.fleet.projects.is_empty() {
        ModalState::NewProject(NewProjectForm::new())
    } else {
        ModalState::NewStream(NewStreamForm::for_state(state, None))
    }
}

fn run() -> io::Result<()> {
    let opts = parse_args();
    if opts.show_version {
        println!("desk-ui {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if let Err(msg) = check_nested_ui_guard(&opts) {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, msg));
    }
    let tmux = TmuxClient::from_env();

    // Frame-0 fast load (< 8 ms): local streams.json + tmux list-panes + saved workspace prefs.
    let (local_snap, _) = read_local_snapshot(&tmux);
    let saved = persist::load();

    let mut state = AppState::new(opts.mode, opts.popup, opts.client.clone());
    state.collapsed_projects = saved.collapsed_projects.into_iter().collect();
    state.wall_cols = saved.wall_cols;
    state.show_rail = saved.show_rail;
    state.show_inspector = saved.show_inspector;
    state.rail_width = saved.rail_width;
    state.inspector_width = saved.inspector_width;
    state.shell_height = saved.shell_height;
    state.fleet.apply_snapshot(local_snap);
    let startup_interrupted = sync_running_tracker(&mut state, true);
    if !startup_interrupted.is_empty() {
        let names = startup_interrupted
            .iter()
            .take(3)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        let more = if startup_interrupted.len() > 3 {
            format!(" (+{} more)", startup_interrupted.len() - 3)
        } else {
            String::new()
        };
        state.toast = Some(Toast::info(format!(
            "↺ Interrupted mid-run: {names}{more} — Alt+p → Resume interrupted"
        )));
    }

    // Restore previous slots if still live and no explicit --current was given.
    if opts.current.is_none() {
        for id in saved.last_slots {
            if state.fleet.streams.contains_key(&id) && !state.slots.contains(&id) {
                state.slots.push(id);
            }
        }
    }
    state.ensure_slot_populated(opts.current.as_deref());
    if opts.mode == WorkspaceMode::SplitVertical && state.slots.len() < 2 {
        state.add_split(WorkspaceMode::SplitVertical);
    }
    if opts.open_new {
        state.modal = Some(new_stream_dialog(&state));
    } else if opts.popup && opts.mode == WorkspaceMode::Focus {
        state.focus_rail();
    } else if state.mode != WorkspaceMode::Wall
        && let Some(active) = state.active_stream_id().map(str::to_string)
    {
        state.fleet.mark_seen(&active);
    }
    // Claim the multi-device active-client lease on startup attach so opening Desk on a phone,
    // tablet, or handheld immediately shifts chimes & attention ownership to the device in hand.
    if !state.popup_mode {
        state.record_local_activity(true);
    }

    let term_flag = Arc::new(AtomicBool::new(false));
    let _ = signal_hook::flag::register(SIGTERM, Arc::clone(&term_flag));
    let _ = signal_hook::flag::register(SIGINT, Arc::clone(&term_flag));
    let _ = signal_hook::flag::register(SIGHUP, Arc::clone(&term_flag));

    let _wake_guard = WakeSocketGuard(wake_socket_path());
    let (sync_tx, sync_rx) = bounded::<SyncEvent>(256);
    if !opts.popup {
        spawn_update_check_once(sync_tx.clone());
    }
    spawn_sync_thread(tmux.clone(), sync_tx);

    let (pty_tx, pty_rx) = bounded::<PtyNotice>(512);
    let mut pty_pool = PtyPool::new(4, tmux.socket.clone(), pty_tx);

    let (wall_plan_tx, wall_plan_rx) = bounded::<WallPlan>(16);
    let (wall_upd_tx, wall_upd_rx) = bounded::<Vec<WallUpdate>>(64);
    spawn_wall_poller(tmux.clone(), wall_plan_rx, wall_upd_tx);

    let (git_req_tx, git_req_rx) = bounded::<GitQuery>(32);
    let (git_res_tx, git_res_rx) = bounded::<GitSnapshot>(32);
    spawn_git_worker(git_req_rx, git_res_tx);

    let (action_tx, action_rx_worker) = bounded::<ActionCmd>(32);
    let (action_out_tx, action_out_rx) = bounded::<ActionOutcome>(32);
    let voice_out_tx = action_out_tx.clone();
    spawn_action_worker(action_rx_worker, action_out_tx);

    let workers = Workers {
        action_tx,
        git_tx: git_req_tx,
    };
    let sound = SoundPlayer::spawn(config::sound_volume());
    flush_pending_seen(&mut state, &workers);

    let mut guard = TerminalGuard::enter()?;

    // Spawn the input reader AFTER TerminalGuard::enter() so crossterm::event::read() never
    // races with ratatui's initial cursor-position DSR (\x1b[6n) query on startup.
    let (input_tx, input_rx) = bounded::<CEvent>(256);
    let _ = thread::Builder::new().name("input".into()).spawn(move || {
        while let Ok(ev) = event::read() {
            if input_tx.send(ev).is_err() {
                break;
            }
        }
    });
    let anim_tick = tick(Duration::from_millis(250));
    let mut last_areas: Option<ShellAreas> = None;
    let mut last_wall_plan = WallPlan::default();
    let mut last_git_dir = String::new();
    let mut last_git_poll = Instant::now();
    let mut active_voice: Option<voice::ActiveRecording> = None;
    let mut dirty = true;
    let mut urgent_redraw = true;
    let mut last_draw = Instant::now() - Duration::from_secs(1);
    const FRAME_PACING: Duration = Duration::from_millis(16);

    while !state.should_quit && !term_flag.load(Ordering::Relaxed) {
        state.expire_toast();

        if let Some(dir) = state.active_stream().and_then(|s| s.dir.as_deref())
            && (dir != last_git_dir
                || (state.show_inspector && last_git_poll.elapsed() >= Duration::from_secs(3)))
        {
            last_git_poll = Instant::now();
            last_git_dir = dir.to_string();
            let _ = workers.git_tx.try_send(GitQuery {
                dir: last_git_dir.clone(),
                force: false,
            });
        }

        if state.pending_voice_cancel || state.pending_voice_toggle {
            flush_voice_triggers(&mut state, &mut active_voice, &voice_out_tx);
            dirty = true;
            urgent_redraw = true;
        }

        if dirty && (urgent_redraw || last_draw.elapsed() >= FRAME_PACING) {
            let mut areas_out = None;
            let mut plan_out = WallPlan::default();
            guard.terminal.draw(|f| {
                let (a, p) = ui::draw(f, &mut state, &mut pty_pool);
                areas_out = Some(a);
                plan_out = p;
            })?;
            last_areas = areas_out;
            if plan_out.active != last_wall_plan.active
                || plan_out.targets != last_wall_plan.targets
            {
                last_wall_plan = plan_out.clone();
                let _ = wall_plan_tx.try_send(plan_out);
            }
            dirty = false;
            urgent_redraw = false;
            last_draw = Instant::now();
        }

        let mut sel = Select::new();
        let i_idx = sel.recv(&input_rx);
        let p_idx = sel.recv(&pty_rx);
        let s_idx = sel.recv(&sync_rx);
        let w_idx = sel.recv(&wall_upd_rx);
        let g_idx = sel.recv(&git_res_rx);
        let a_idx = sel.recv(&action_out_rx);
        let t_idx = sel.recv(&anim_tick);

        let sync_wait = pty_pool
            .next_sync_deadline()
            .map(|dl| dl.saturating_duration_since(Instant::now()));
        let timeout = match (dirty, sync_wait) {
            (true, Some(sw)) => Some(FRAME_PACING.saturating_sub(last_draw.elapsed()).min(sw)),
            (true, None) => Some(FRAME_PACING.saturating_sub(last_draw.elapsed())),
            (false, Some(sw)) => Some(sw),
            (false, None) => None,
        };
        let oper = if let Some(wait) = timeout {
            match sel.select_timeout(wait) {
                Ok(op) => op,
                Err(_) => {
                    for key in pty_pool.drain_expired_sync_redraws(Instant::now()) {
                        if handle_pty_notice(
                            PtyNotice::Redraw(key),
                            &mut state,
                            &pty_pool,
                            last_areas.as_ref(),
                        ) {
                            dirty = true;
                        }
                    }
                    if tick_pending_tap_cursor(&mut state, &pty_pool) {
                        dirty = true;
                    }
                    continue;
                }
            }
        } else {
            sel.select()
        };
        match oper.index() {
            idx if idx == i_idx => {
                match oper.recv(&input_rx) {
                    Ok(ev) => {
                        handle_input(ev, &mut state, &mut pty_pool, &workers, last_areas.as_ref());
                        while let Ok(more) = input_rx.try_recv() {
                            handle_input(
                                more,
                                &mut state,
                                &mut pty_pool,
                                &workers,
                                last_areas.as_ref(),
                            );
                        }
                        if let Some(vol) = state.pending_sound_volume.take() {
                            sound.set_volume(vol);
                        }
                        if let Some(bell) = state.pending_bell.take() {
                            if state.pending_bell_force {
                                state.pending_bell_force = false;
                                sound.play_test(bell);
                            } else if state.is_active_client_for_chime() {
                                sound.play(bell);
                            }
                        }
                        dirty = true;
                        urgent_redraw = true;
                    }
                    Err(_) => {
                        // Input reader exited (stdin EOF / disconnected PTY); exit cleanly instead
                        // of busy-spinning on a disconnected channel.
                        state.should_quit = true;
                    }
                }
            }
            idx if idx == p_idx => {
                if let Ok(notice) = oper.recv(&pty_rx) {
                    let mut shell_exited = matches!(
                        &notice,
                        PtyNotice::Exited(k, id)
                            if k.strip_prefix("shell:")
                                .is_some_and(|sk| pty_pool.is_current_shell_exit(sk, *id))
                    );
                    let mut need_draw =
                        handle_pty_notice(notice, &mut state, &pty_pool, last_areas.as_ref());
                    while let Ok(more) = pty_rx.try_recv() {
                        if matches!(
                            &more,
                            PtyNotice::Exited(k, id)
                                if k.strip_prefix("shell:")
                                    .is_some_and(|sk| pty_pool.is_current_shell_exit(sk, *id))
                        ) {
                            shell_exited = true;
                        }
                        if handle_pty_notice(more, &mut state, &pty_pool, last_areas.as_ref()) {
                            need_draw = true;
                        }
                    }
                    if shell_exited {
                        maybe_activate_pending_shell(&mut state, &workers);
                        need_draw = true;
                    }
                    if need_draw {
                        dirty = true;
                    }
                    if tick_pending_prompt_clear(&mut state, &pty_pool) {
                        dirty = true;
                    }
                    if tick_pending_tap_cursor(&mut state, &pty_pool) {
                        dirty = true;
                    }
                    if sync_and_poll_shell_watches(&mut state, &mut pty_pool, &workers) {
                        dirty = true;
                    }
                }
            }
            idx if idx == s_idx => {
                if let Ok(ev) = oper.recv(&sync_rx) {
                    let prev_panes = snapshot_stream_panes(&state);
                    let mut live_tmux: Option<std::collections::HashSet<String>> = None;
                    if let SyncEvent::TmuxSessions(ref map) = ev {
                        live_tmux = Some(map.keys().cloned().collect());
                    }
                    let prev_banner_ids: Vec<(String, String)> = state
                        .active_shell_banners
                        .iter()
                        .map(|(k, b)| (k.clone(), b.id.clone()))
                        .collect();
                    let mut bell = apply_sync(ev, &mut state, &workers);
                    while let Ok(more) = sync_rx.try_recv() {
                        if let SyncEvent::TmuxSessions(ref map) = more {
                            live_tmux = Some(map.keys().cloned().collect());
                        }
                        bell = BellKind::merge(bell, apply_sync(more, &mut state, &workers));
                    }
                    evict_stale_pty_views(&mut pty_pool, &state, &prev_panes, live_tmux.as_ref());
                    if let Some(kind) = bell {
                        sound.play(kind);
                    }
                    state.ensure_slot_populated(None);
                    maybe_activate_pending_shell(&mut state, &workers);
                    flush_pending_shell_deliveries(&mut state, &workers);
                    maybe_offer_switch_proposal(&mut state);
                    if state.active_shell_banners.iter().any(|(k, b)| {
                        !prev_banner_ids
                            .iter()
                            .any(|(pk, pid)| pk == k && pid == &b.id)
                    }) {
                        urgent_redraw = true;
                    }
                    dirty = true;
                }
            }
            idx if idx == w_idx => {
                if let Ok(batch) = oper.recv(&wall_upd_rx) {
                    for u in batch {
                        state.wall_tiles.insert(u.stream_id, u.text);
                    }
                    while let Ok(more) = wall_upd_rx.try_recv() {
                        for u in more {
                            state.wall_tiles.insert(u.stream_id, u.text);
                        }
                    }
                    dirty = true;
                }
            }
            idx if idx == g_idx => {
                if let Ok(snap) = oper.recv(&git_res_rx) {
                    if state.git_cache.len() >= 16 && !state.git_cache.contains_key(&snap.dir) {
                        state.git_cache.clear();
                    }
                    state.git_cache.insert(snap.dir.clone(), snap);
                    dirty = true;
                }
            }
            idx if idx == a_idx => {
                if let Ok(outcome) = oper.recv(&action_out_rx) {
                    apply_action_outcome(outcome, &mut state, &mut pty_pool, &tmux, &workers);
                    dirty = true;
                    urgent_redraw = true;
                }
            }
            idx if idx == t_idx => {
                let _ = oper.recv(&anim_tick);
                if sync_and_poll_shell_watches(&mut state, &mut pty_pool, &workers) {
                    dirty = true;
                }
                if tick_pending_prompt_clear(&mut state, &pty_pool) {
                    dirty = true;
                }
                if tick_pending_tap_cursor(&mut state, &pty_pool) {
                    dirty = true;
                }
                if let Some((prefix, since)) = state.leader_num_prefix
                    && since.elapsed() >= Duration::from_millis(700)
                {
                    state.leader_num_prefix = None;
                    jump_by_number(&mut state, prefix);
                    dirty = true;
                }
                if let Some(since) = state.leader_since
                    && since.elapsed() > Duration::from_secs(3)
                {
                    state.leader_since = None;
                    dirty = true;
                }
                if let Some(rec) = active_voice.as_ref()
                    && rec.elapsed_secs() >= rec.max_seconds as u64
                {
                    state.pending_voice_toggle = true;
                    dirty = true;
                }
                if state.has_active_animation()
                    || state.voice_recording_since.is_some()
                    || state.voice_transcribing
                {
                    state.spinner_frame = state.spinner_frame.wrapping_add(1);
                    dirty = true;
                }
            }
            _ => {}
        }
    }

    if let Some(rec) = active_voice.take() {
        voice::cancel_recording(rec);
    }

    // Save workspace prefs cleanly on exit and release our active-client lease if we hold it.
    if !state.popup_mode {
        if let Some(path) = state.active_client_lease_path.as_deref() {
            persist::release_active_client_at(path, &state.client_id);
        }
        persist::save(
            &state.collapsed_projects,
            state.wall_cols,
            state.show_rail,
            state.show_inspector,
            state.rail_width,
            state.inspector_width,
            state.shell_height,
            &state.slots,
        );
    }

    pty_pool.clear_all();
    drop(guard);
    restore_terminal();

    if let Some(session) = state.raw_attach_target {
        if state.popup_mode {
            tmux.switch_client(state.popup_client.as_deref(), &session);
        } else {
            tmux.exec_raw_attach(&session);
        }
    }
    Ok(())
}

fn apply_action_outcome(
    outcome: ActionOutcome,
    state: &mut AppState,
    pty_pool: &mut PtyPool,
    tmux: &TmuxClient,
    workers: &Workers,
) {
    if let Some((stream_id, status)) = outcome.shell_delivery_result {
        let inflight = state.inflight_shell_deliveries.remove(&stream_id);
        match status {
            actions::ShellDeliveryStatus::Delivered => {
                if let Some(delivery) = inflight
                    && delivery.close_on_done
                    && state
                        .active_shell_banners
                        .get(&stream_id)
                        .is_some_and(|b| b.id == delivery.request_id)
                {
                    state.open_companion_shells.remove(&stream_id);
                    state.active_shell_banners.remove(&stream_id);
                    state.pending_shell_stage.remove(&stream_id);
                    state.pending_shell_auto_run.remove(&stream_id);
                    state.pending_shell_watch.remove(&stream_id);
                    if state.focus == FocusTarget::CompanionShell
                        && state.active_shell_key() == stream_id
                    {
                        state.focus = FocusTarget::Stage(state.active_slot);
                    }
                }
                maybe_activate_pending_shell(state, workers);
            }
            actions::ShellDeliveryStatus::AgentBusy => {
                if let Some(mut delivery) = inflight {
                    if delivery.retries < 20 {
                        delivery.retries += 1;
                        delivery.next_attempt_at = Instant::now() + Duration::from_secs(1);
                        state
                            .pending_shell_deliveries
                            .entry(stream_id)
                            .or_default()
                            .push_front(delivery);
                        return;
                    }
                    state.toast = Some(Toast::info(format!(
                        "⌘ {stream_id} still busy — press Alt+e once agent is idle"
                    )));
                    return;
                }
                return;
            }
            actions::ShellDeliveryStatus::Failed => {}
        }
    }
    if let Some(chats) = outcome.saved_chats {
        if let Some(ModalState::ResumeChat(form)) = &mut state.modal {
            form.set_chats(chats);
        }
        return;
    }
    if !outcome.ok
        && outcome.message.starts_with("Could not list saved chats:")
        && let Some(ModalState::ResumeChat(form)) = &mut state.modal
    {
        form.loading = false;
        form.error = Some(outcome.message);
        return;
    }
    if !outcome.ok
        && outcome.message.starts_with("Cancel directive failed:")
        && let Some(ModalState::DirectiveQueue(form)) = &mut state.modal
    {
        form.cancelling_id = None;
    }
    let hovered_rail_row = if state.focus == FocusTarget::Rail {
        state.rail_row_at(state.rail_cursor)
    } else {
        None
    };

    if let Some(id) = outcome.detach_session {
        if let Some(sess) = state
            .fleet
            .streams
            .get(&id)
            .and_then(|s| s.session_target())
        {
            pty_pool.detach(&sess);
        }
        pty_pool.close_shell(&id);
        state.open_companion_shells.remove(&id);
        state.active_shell_banners.remove(&id);
        state.pending_shell_stage.remove(&id);
        state.pending_shell_auto_run.remove(&id);
        state.pending_shell_deliveries.remove(&id);
        state.inflight_shell_deliveries.remove(&id);
        state.pending_shell_watch.remove(&id);
        state.shell_cwd_overrides.remove(&id);
        state.shell_kind_overrides.remove(&id);
    }
    if let Some(id) = outcome.detach_agent_only
        && let Some(sess) = state
            .fleet
            .streams
            .get(&id)
            .and_then(|s| s.session_target())
    {
        pty_pool.detach(&sess);
    }
    if let Some((old_id, new_id)) = outcome.renamed {
        if let Some(sess) = state
            .fleet
            .streams
            .get(&old_id)
            .and_then(|s| s.session_target())
        {
            pty_pool.detach(&sess);
        }
        for slot in &mut state.slots {
            if *slot == old_id {
                *slot = new_id.clone();
            }
        }
        if state.draft_streams.remove(&old_id) {
            state.draft_streams.insert(new_id.clone());
        }
        if state.typed_draft_streams.remove(&old_id) {
            state.typed_draft_streams.insert(new_id.clone());
        }
        if state.open_companion_shells.remove(&old_id) {
            state.open_companion_shells.insert(new_id.clone());
        }
        if let Some(mut banner) = state.active_shell_banners.remove(&old_id) {
            banner.stream = new_id.clone();
            state.active_shell_banners.insert(new_id.clone(), banner);
        }
        if let Some(stage) = state.pending_shell_stage.remove(&old_id) {
            state.pending_shell_stage.insert(new_id.clone(), stage);
        }
        if let Some(auto_run) = state.pending_shell_auto_run.remove(&old_id) {
            state
                .pending_shell_auto_run
                .insert(new_id.clone(), auto_run);
        }
        if let Some(delivery) = state.pending_shell_deliveries.remove(&old_id) {
            state
                .pending_shell_deliveries
                .insert(new_id.clone(), delivery);
        }
        // Drop any old_id in-flight entry so new_id is never wedged when old_id's outcome arrives.
        state.inflight_shell_deliveries.remove(&old_id);
        if let Some(mut watch) = state.pending_shell_watch.remove(&old_id) {
            if let Some(ref mut spec) = watch {
                spec.stream_id = new_id.clone();
            }
            state.pending_shell_watch.insert(new_id.clone(), watch);
        }
        pty_pool.rename_shell(&old_id, &new_id);
        if let Some(cwd) = state.shell_cwd_overrides.remove(&old_id) {
            state.shell_cwd_overrides.insert(new_id.clone(), cwd);
        }
        if let Some(kind) = state.shell_kind_overrides.remove(&old_id) {
            state.shell_kind_overrides.insert(new_id.clone(), kind);
        }
    }
    for id in &outcome.finished_restores {
        state.restoring_streams.remove(id);
    }
    if let Some(removed_id) = &outcome.removed_stream {
        state.fleet.remove_stream(removed_id);
        state.restoring_streams.remove(removed_id);
    }
    if let Some(removed_proj) = &outcome.removed_project {
        state.fleet.projects.retain(|p| p.name != *removed_proj);
        state.collapsed_projects.remove(removed_proj);
        let _ = config::reload_from_disk();
    }
    if let Some(usage) = outcome.usage {
        state.fleet.apply_usage(usage);
    }
    let prev_panes = snapshot_stream_panes(state);
    let (snap, local_sessions) = if state.fleet.desk_connected {
        read_local_snapshot(tmux)
    } else {
        read_local_snapshot_probed(tmux)
    };
    let live_tmux_set: std::collections::HashSet<String> = local_sessions.keys().cloned().collect();
    let snap_projects_empty = snap.projects.is_empty();
    if !state.fleet.desk_connected {
        state.fleet.apply_snapshot(snap);
        if snap_projects_empty && outcome.removed_project.is_some() {
            state.fleet.projects.clear();
        }
    } else {
        if !snap_projects_empty || outcome.removed_project.is_some() {
            state.fleet.projects = snap.projects;
        }
        for local in snap.streams {
            if let Some(existing) = state.fleet.streams.get_mut(&local.id) {
                let was_live = existing.is_open_live();
                let now_live = local.is_open_live();
                existing.agent = local.agent;
                existing.dir = local.dir;
                existing.worktree = local.worktree;
                existing.tmux_session = local.tmux_session;
                existing.pane = local.pane;
                existing.attached = local.attached;
                existing.touched_at = local.touched_at;
                existing.pane_in_mode = local.pane_in_mode;
                // Immediately reflect live <-> stopped/parked transitions (e.g. restore/park)
                // without waiting for Phoenix's next `desk ls` poll.
                if was_live != now_live || !now_live {
                    existing.state = local.state;
                    existing.state_label = local.state_label;
                    existing.finished_at = None;
                    existing.finished_epoch = None;
                    if !now_live {
                        existing.busy_since = None;
                    }
                }
            } else {
                state.fleet.streams.insert(local.id.clone(), local);
            }
        }
        state.fleet.sync_numbers_for_project_order();
    }
    evict_stale_pty_views(pty_pool, state, &prev_panes, Some(&live_tmux_set));
    if let Some((id, target)) = outcome.open_stream {
        let should_focus = if outcome.only_focus_if_still_active {
            state.modal.is_none()
                && state.mode != WorkspaceMode::Wall
                && matches!(state.focus, FocusTarget::Stage(_))
                && state.active_stream_id() == Some(id.as_str())
        } else {
            true
        };
        if should_focus {
            if state.popup_mode
                && let Some(sess) = state
                    .fleet
                    .streams
                    .get(&id)
                    .and_then(|s| s.session_target())
            {
                state.raw_attach_target = Some(sess);
                state.should_quit = true;
            } else {
                match target {
                    OpenTarget::Focus => state.open_stream(&id),
                    OpenTarget::Split => {
                        state.add_split(WorkspaceMode::SplitVertical);
                        state.open_stream(&id);
                    }
                    OpenTarget::Background => {}
                }
            }
        }
    }
    state.ensure_slot_populated(None);
    if state.focus == FocusTarget::CompanionShell && !state.is_companion_shell_open() {
        state.focus = FocusTarget::Stage(state.active_slot);
    }
    if let Some(row) = hovered_rail_row
        && state.focus == FocusTarget::Rail
    {
        state.sync_rail_cursor_to_row(Some(&row));
    }
    if outcome.voice_done {
        state.voice_transcribing = false;
    }
    if let Some(text) = outcome.paste_into_focused {
        let resolved: Option<(Arc<pty_pool::LivePty>, Option<String>)> =
            if let Some(ref stream_id) = outcome.paste_target_stream {
                if outcome.paste_target_shell {
                    pty_pool
                        .get_existing_shell(stream_id)
                        .map(|p| (p, Some(stream_id.clone())))
                } else {
                    state
                        .fleet
                        .streams
                        .get(stream_id)
                        .and_then(|s| s.session_target())
                        .and_then(|sess| pty_pool.get_existing(&sess))
                        .map(|p| (p, None))
                }
            } else {
                None
            }
            .or_else(|| {
                focused_pty(state, pty_pool).map(|p| {
                    let shell_key = (state.focus == FocusTarget::CompanionShell)
                        .then(|| state.active_shell_key());
                    (p, shell_key)
                })
            });

        if let Some((pty, shell_target_key)) = resolved {
            if let Some(ref shell_key) = shell_target_key {
                let bypassed = state.pending_shell_stage.remove(shell_key).is_some();
                state.pending_shell_auto_run.remove(shell_key);
                if bypassed && let Some(banner) = state.active_shell_banners.get_mut(shell_key) {
                    banner.expect = None;
                    banner.on_done = false;
                    banner.close_on_done = false;
                }
            }
            let bytes = input_encode::encode_paste(&text, pty.mode());
            pty.write_bytes(&bytes);
            if outcome.paste_auto_send {
                if shell_target_key.is_some() {
                    pty.notify_enter();
                }
                pty.write_bytes(b"\r");
            } else if shell_target_key.is_some() && !text.is_empty() {
                pty.mark_user_input();
            }
        } else {
            copy_to_clipboard(text.trim());
        }
    }
    if !outcome.message.is_empty() {
        state.toast = Some(if outcome.ok {
            Toast::success(outcome.message)
        } else {
            Toast::error(outcome.message)
        });
    }
}

fn is_pty_visible(key: &str, state: &AppState, areas: Option<&ShellAreas>) -> bool {
    if let Some(shell_key) = key.strip_prefix("shell:") {
        return state.is_companion_shell_open() && shell_key == state.active_shell_key();
    }
    if state.mode == WorkspaceMode::Wall {
        return false;
    }
    let stage_slots = areas.map_or(1, |a| a.stage_slots.len());
    if stage_slots == 0 {
        return false;
    }
    if let Some(skim_id) = state.rail_preview_candidate()
        && areas.is_some_and(|a| a.rail.is_some())
        && state
            .fleet
            .streams
            .get(&skim_id)
            .and_then(|s| s.session_target())
            .as_deref()
            == Some(key)
    {
        return true;
    }
    if stage_slots == 1 {
        return state
            .active_stream()
            .and_then(|s| s.session_target())
            .as_deref()
            == Some(key);
    }
    state
        .slots
        .iter()
        .take(stage_slots)
        .filter_map(|id| state.fleet.streams.get(id)?.session_target())
        .any(|sess| sess == key)
}

fn handle_pty_notice(
    notice: PtyNotice,
    state: &mut AppState,
    pty_pool: &PtyPool,
    areas: Option<&ShellAreas>,
) -> bool {
    match notice {
        PtyNotice::Redraw(key) => is_pty_visible(&key, state, areas),
        PtyNotice::Clipboard(text) => {
            emit_osc52(&text);
            false
        }
        PtyNotice::ShellWatchReady => true,
        PtyNotice::Exited(key, exited_id) => {
            if let Some(shell_key) = key.strip_prefix("shell:") {
                // Ignore stale exit notices from a previously closed or replaced PTY.
                if !pty_pool.is_current_shell_exit(shell_key, exited_id) {
                    return false;
                }
                let was_visible =
                    state.is_companion_shell_open() && shell_key == state.active_shell_key();
                state.open_companion_shells.remove(shell_key);
                state.active_shell_banners.remove(shell_key);
                state.pending_shell_stage.remove(shell_key);
                state.pending_shell_auto_run.remove(shell_key);
                state.pending_shell_watch.remove(shell_key);
                if was_visible && state.focus == FocusTarget::CompanionShell {
                    state.focus = FocusTarget::Stage(state.active_slot);
                }
                was_visible
            } else {
                is_pty_visible(&key, state, areas)
            }
        }
    }
}

/// Suppress chimes on the active focused Stage stream while the user is actively typing/editing
/// in it (e.g. Esc Esc rewind/edit in Claude Code or cancelling a turn).
const ACTIVE_INPUT_QUIET: Duration = Duration::from_secs(6);
const MANUAL_STOP_QUIET: Duration = Duration::from_secs(30);

fn should_chime_for_stream(state: &AppState, stream_id: &str) -> bool {
    if state
        .manually_stopped
        .get(stream_id)
        .is_some_and(|at| at.elapsed() < MANUAL_STOP_QUIET)
    {
        return false;
    }
    let viewing_focused = state.can_auto_mark_seen()
        && state.mode != WorkspaceMode::Wall
        && !matches!(state.focus, FocusTarget::Rail)
        && state.active_stream_id() == Some(stream_id);
    if !viewing_focused {
        return true;
    }
    if state.sound_background_only {
        return false;
    }
    if let Some((last_id, at)) = &state.last_stage_input
        && last_id == stream_id
        && at.elapsed() < ACTIVE_INPUT_QUIET
    {
        return false;
    }
    true
}

fn stream_transition_bell(prev: &StreamInfo, next: &StreamInfo) -> Option<BellKind> {
    let prev_lbl = prev.normalized_label();
    let next_lbl = next.normalized_label();
    if prev_lbl != "Needs you" && next_lbl == "Needs you" {
        Some(BellKind::Waiting)
    } else if prev_lbl == "Working" && next_lbl == "Idle" {
        Some(BellKind::Done)
    } else {
        None
    }
}

fn snapshot_stream_panes(state: &AppState) -> HashMap<String, String> {
    state
        .fleet
        .streams
        .values()
        .filter_map(|s| Some((s.session_target()?, s.pane.clone()?)))
        .collect()
}

/// Evict any cached grouped PTY view whose stream became non-live externally, whose underlying
/// tmux pane ID changed (parked and recreated with the same name), or whose tmux session is
/// absent from a fresh `TmuxSessions` scan.
fn evict_stale_pty_views(
    pty_pool: &mut PtyPool,
    state: &AppState,
    prev_panes: &HashMap<String, String>,
    live_tmux_sessions: Option<&std::collections::HashSet<String>>,
) {
    let mut keep_sessions: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut confirmed_live: Vec<String> = Vec::new();
    for s in state.fleet.streams.values().filter(|s| s.is_open_live()) {
        let Some(sess) = s.session_target() else {
            continue;
        };
        if let Some(live_tmux) = live_tmux_sessions {
            if !live_tmux.contains(&sess) {
                continue;
            }
            confirmed_live.push(sess.clone());
        }
        if let (Some(prev), Some(cur)) = (prev_panes.get(&sess), s.pane.as_ref())
            && prev != cur
        {
            // Session was recreated with a new pane ID: drop stale view AND clear any attach backoff
            // so the next render attaches cleanly to the new session.
            confirmed_live.push(sess);
            continue;
        }
        keep_sessions.insert(sess);
    }
    pty_pool.retain_views(|sess| keep_sessions.contains(sess));
    for sess in confirmed_live {
        pty_pool.clear_backoff(&sess);
    }
}

fn apply_sync(ev: SyncEvent, state: &mut AppState, workers: &Workers) -> Option<BellKind> {
    let hovered_rail_row = if state.focus == FocusTarget::Rail {
        state.rail_row_at(state.rail_cursor)
    } else {
        None
    };
    let mut bell: Option<BellKind> = None;

    match ev {
        SyncEvent::Snapshot(snap) => {
            for s in &snap.streams {
                if let Some(prev) = state.fleet.streams.get(&s.id)
                    && should_chime_for_stream(state, &s.id)
                {
                    bell = BellKind::merge(bell, stream_transition_bell(prev, s));
                }
            }
            for r in &snap.requests {
                if r.status == "waiting"
                    && !state.fleet.requests.contains_key(&r.id)
                    && should_chime_for_stream(state, &r.stream_id)
                {
                    bell = BellKind::merge(bell, Some(BellKind::Waiting));
                }
            }
            state.fleet.apply_snapshot(snap);
        }
        SyncEvent::LocalWake(snap) => {
            if !state.fleet.desk_connected {
                for s in &snap.streams {
                    if let Some(prev) = state.fleet.streams.get(&s.id)
                        && should_chime_for_stream(state, &s.id)
                    {
                        bell = BellKind::merge(bell, stream_transition_bell(prev, s));
                    }
                }
                state.fleet.apply_snapshot(snap);
            } else {
                // While connected to Phoenix, only merge `agy` waiting-state changes so
                // `desk-agy-hook` remains instant without clobbering Phoenix's requests,
                // transcript steps, or non-agy stream states with tmux `@desk` marks.
                for local in snap.streams {
                    if !config::harness_is_agy_like(&local.agent) {
                        continue;
                    }
                    if let Some(existing) = state.fleet.streams.get(&local.id) {
                        let prev_wait = existing.normalized_label() == "Needs you";
                        let next_wait = local.normalized_label() == "Needs you";
                        if prev_wait != next_wait {
                            if should_chime_for_stream(state, &local.id) {
                                bell =
                                    BellKind::merge(bell, stream_transition_bell(existing, &local));
                            }
                            if let Some(target) = state.fleet.streams.get_mut(&local.id) {
                                target.state = local.state;
                                target.state_label = local.state_label;
                            }
                        }
                    }
                }
            }
        }
        SyncEvent::ProjectsChanged(mut projects) => {
            let _ = config::reload_from_disk();
            projects.sort_by(|a, b| config::compare_projects(&a.name, &b.name));
            state.fleet.projects = projects;
            state.fleet.sync_numbers_for_project_order();
        }
        SyncEvent::ShellRequests(reqs) => {
            let mut next_pending = HashMap::new();
            let active_id = state.active_stream_id().map(str::to_string);
            let can_open_now = state.modal.is_none() && state.mode != WorkspaceMode::Wall;
            for req in reqs {
                if state
                    .active_shell_banners
                    .get(&req.stream)
                    .is_some_and(|r| r.id == req.id)
                {
                    let _ = workers
                        .action_tx
                        .try_send(ActionCmd::ConsumeShellRequest(req.id));
                    continue;
                }
                if can_open_now
                    && active_id.as_deref() == Some(req.stream.as_str())
                    && state.can_replace_shell_banner(&req)
                {
                    if !desk_api::claim_shell_request(&req) {
                        continue;
                    }
                    let request_id = req.id.clone();
                    let stream = req.stream.clone();
                    let note = req.note.clone();
                    let is_auto_run = req.auto_run;
                    if !is_auto_run && should_chime_for_stream(state, &stream) {
                        bell = BellKind::merge(bell, Some(BellKind::Waiting));
                    }
                    let focused_shell = state.activate_shell_request(req);
                    let _ = workers
                        .action_tx
                        .try_send(ActionCmd::ConsumeShellRequest(request_id));
                    let msg = if is_auto_run {
                        if note.is_empty() {
                            format!("⌘ Running command in companion shell for {stream}")
                        } else {
                            format!("⌘ {stream}: {note} (running…)")
                        }
                    } else {
                        let focus_hint = if focused_shell {
                            ""
                        } else {
                            " (Alt+l to focus)"
                        };
                        if note.is_empty() {
                            format!("⌘ Companion shell opened by {stream}{focus_hint}")
                        } else {
                            format!("⌘ {stream}: {note}{focus_hint}")
                        }
                    };
                    state.toast = Some(Toast::info(msg));
                } else {
                    if !req.id.is_empty() && state.notified_shell_requests.insert(req.id.clone()) {
                        let summary = if !req.note.is_empty() {
                            req.note.clone()
                        } else if !req.cmd.is_empty() {
                            req.sanitized_cmd()
                        } else {
                            "terminal ready".to_string()
                        };
                        if req.auto_run {
                            state.toast = Some(Toast::info(format!(
                                "⌘ {} queued --run command: {summary} (switch stream or Alt+a to run)",
                                req.stream
                            )));
                        } else {
                            bell = BellKind::merge(bell, Some(BellKind::Waiting));
                            state.toast = Some(Toast::info(format!(
                                "⌘ {} requested a terminal: {summary} (Alt+a to open)",
                                req.stream
                            )));
                        }
                    }
                    next_pending.insert(req.stream.clone(), req);
                }
            }
            state.fleet.pending_shell_requests = next_pending;
        }
        SyncEvent::StreamChanged(s) => {
            if let Some(prev) = state.fleet.streams.get(&s.id)
                && should_chime_for_stream(state, &s.id)
            {
                bell = BellKind::merge(bell, stream_transition_bell(prev, &s));
            }
            state.fleet.upsert_stream(s);
        }
        SyncEvent::StreamGone(id) => state.fleet.remove_stream(&id),
        SyncEvent::RequestChanged(r) => {
            if r.status == "waiting"
                && !state.fleet.requests.contains_key(&r.id)
                && should_chime_for_stream(state, &r.stream_id)
            {
                bell = BellKind::merge(bell, Some(BellKind::Waiting));
            }
            state.fleet.upsert_request(r);
        }
        SyncEvent::UsageChanged(u) => state.fleet.apply_usage(u),
        SyncEvent::AlarmChanged(a) => state.fleet.alarm = a,
        SyncEvent::DirectivesChanged { open, queued } => {
            state.fleet.directives_open = open;
            if let Some(q) = queued {
                state.fleet.queued_directives = q;
            }
            if let Some(ModalState::DirectiveQueue(f)) = &mut state.modal {
                let len = state.fleet.queued_directives.len();
                f.selected = f.clamped_selected(len);
                if let Some(cid) = &f.cancelling_id
                    && !state.fleet.queued_directives.iter().any(|d| &d.id == cid)
                {
                    f.cancelling_id = None;
                }
            }
        }
        SyncEvent::SwitchProposals(list) => {
            for p in &list {
                if !state.fleet.switch_proposals.contains_key(&p.stream_id)
                    && should_chime_for_stream(state, &p.stream_id)
                {
                    bell = BellKind::merge(bell, Some(BellKind::Waiting));
                }
            }
            state.fleet.set_switch_proposals(list);
            // Answered elsewhere (Decide on the phone): close the stale question here too.
            if let Some(ModalState::SwitchProposal(f)) = &state.modal
                && !state
                    .fleet
                    .switch_proposals
                    .contains_key(&f.proposal.stream_id)
            {
                state.modal = None;
            }
        }
        SyncEvent::DeskConnected(ok) => state.fleet.desk_connected = ok,
        SyncEvent::UpdateAvailable(ver) => state.fleet.update_available = ver,
        SyncEvent::TmuxSessions(sessions) => {
            for s in state.fleet.streams.values_mut() {
                if let Some(sess_name) = s.session_target()
                    && let Some(fact) = sessions.get(&sess_name)
                {
                    s.attached = fact.attached;
                    s.touched_at = fact.touched_at;
                    s.pane = Some(fact.pane_id.clone());
                    s.pane_in_mode = fact.pane_in_mode;
                    s.session_created = fact.session_created;
                }
            }
        }
    }

    let newly_interrupted = sync_running_tracker(state, false);
    if !newly_interrupted.is_empty() {
        let names = newly_interrupted.join(", ");
        state.toast = Some(Toast::info(format!(
            "↺ Interrupted mid-run: {names} — Alt+p → Resume interrupted"
        )));
    }

    state
        .manually_stopped
        .retain(|_, at| at.elapsed() < MANUAL_STOP_QUIET);
    let stopped_ids: Vec<String> = state.manually_stopped.keys().cloned().collect();
    for sid in stopped_ids {
        if state
            .fleet
            .streams
            .get(&sid)
            .is_some_and(|s| s.normalized_label() == "Idle" && s.finished_mins_ago().is_some())
            && state.fleet.mark_seen(&sid)
        {
            flush_pending_seen(state, workers);
        }
    }

    // Drop draft markers for streams that were closed, parked, or removed.
    state.draft_streams.retain(|id| {
        state
            .fleet
            .streams
            .get(id)
            .is_some_and(StreamInfo::is_open_live)
    });
    state.typed_draft_streams.retain(|id| {
        state
            .fleet
            .streams
            .get(id)
            .is_some_and(StreamInfo::is_open_live)
    });
    state
        .open_companion_shells
        .retain(|id| id == "_global" || state.fleet.streams.contains_key(id));
    if state.focus == FocusTarget::CompanionShell && !state.is_companion_shell_open() {
        state.focus = FocusTarget::Stage(state.active_slot);
    }

    // If the user is actively viewing the current stream in Stage (focused window, recent local
    // input, and no other device holds a newer active lease), a newly completed turn on that
    // stream is already seen — never push it to ATTENTION. Idle mobile/SSH terminals (which don't
    // emit FocusLost when locked) fail this check and can never steal mark_seen from the active PC.
    if state.can_auto_mark_seen()
        && state.mode != WorkspaceMode::Wall
        && !matches!(state.focus, FocusTarget::Rail)
        && let Some(active_id) = state.active_stream_id().map(str::to_string)
        && state.fleet.mark_seen(&active_id)
    {
        flush_pending_seen(state, workers);
    }

    if let Some(row) = hovered_rail_row {
        state.sync_rail_cursor_to_row(Some(&row));
    }

    if bell.is_some()
        && !state.sound_muted
        && Instant::now() >= state.bell_ready_at
        && state.is_active_client_for_chime()
    {
        bell
    } else {
        None
    }
}

fn flush_pending_seen(state: &mut AppState, workers: &Workers) {
    for id in state.fleet.pending_seen.drain(..) {
        let _ = workers.action_tx.try_send(ActionCmd::MarkSeen(id));
    }
}

fn maybe_activate_pending_shell(state: &mut AppState, workers: &Workers) {
    if state.modal.is_some() || state.mode == WorkspaceMode::Wall {
        return;
    }
    let Some(active_id) = state.active_stream_id().map(str::to_string) else {
        return;
    };
    let can_replace = state
        .fleet
        .pending_shell_requests
        .get(&active_id)
        .is_some_and(|req| state.can_replace_shell_banner(req));
    if !can_replace {
        return;
    }
    if let Some(req) = state.fleet.pending_shell_requests.remove(&active_id) {
        if !desk_api::claim_shell_request(&req) {
            return;
        }
        let request_id = req.id.clone();
        state.activate_shell_request(req);
        let _ = workers
            .action_tx
            .try_send(ActionCmd::ConsumeShellRequest(request_id));
    }
}

/// Ask about a plan-limit switch once each time its stream becomes the active one, so Esc means
/// "later" instead of the question popping straight back on the next sync.
fn maybe_offer_switch_proposal(state: &mut AppState) {
    if state.modal.is_some() || state.mode == WorkspaceMode::Wall {
        return;
    }
    let Some(proposal) = state
        .active_stream_id()
        .and_then(|id| state.fleet.switch_proposals.get(id))
        .cloned()
    else {
        state.switch_offered_for = None;
        return;
    };
    if state.switch_offered_for.as_deref() == Some(proposal.stream_id.as_str()) {
        return;
    }
    state.switch_offered_for = Some(proposal.stream_id.clone());
    state.modal = Some(ModalState::SwitchProposal(SwitchProposalForm::new(
        proposal,
    )));
}

fn submit_switch_choice(state: &mut AppState, workers: &Workers, form: &SwitchProposalForm) {
    let Some(choice) = form.choices().get(form.selected).cloned() else {
        return;
    };
    let stream_id = form.proposal.stream_id.clone();
    state.fleet.switch_proposals.remove(&stream_id);
    let cmd = match choice {
        SwitchChoice::Approve(model) => {
            let to = config::harness_display_label(&form.proposal.to);
            let on = model
                .as_deref()
                .map(|m| format!(" ({m})"))
                .unwrap_or_default();
            state.toast = Some(Toast::working(format!("Switching {stream_id} → {to}{on}…")));
            ActionCmd::ApproveSwitch { stream_id, model }
        }
        SwitchChoice::Dismiss => ActionCmd::DismissSwitch { stream_id },
    };
    let _ = workers.action_tx.try_send(cmd);
}

fn paste_active_shell_cmd(state: &mut AppState, pty_pool: &PtyPool) {
    let key = state.active_stream_id().unwrap_or("_global").to_string();
    let Some((clean, _)) = state.pending_shell_stage.get(&key) else {
        state.toast = Some(Toast::info("No new command to paste"));
        return;
    };
    if pty_pool.get_existing_shell(&key).is_some_and(|pty| {
        pty.mode()
            .contains(alacritty_terminal::term::TermMode::ALT_SCREEN)
    }) {
        state.toast = Some(Toast::info("Exit the full-screen program before pasting"));
        return;
    }
    if let Some(pty) = pty_pool.get_existing_shell(&key) {
        let Some(req) = state.active_shell_banners.get(&key) else {
            return;
        };
        if req.stream != key || !desk_api::shell_request_current(req) {
            state.toast = Some(Toast::info("Stream changed. Request a new command."));
            return;
        }
        state.pending_shell_watch.remove(&key);
        state.pending_shell_auto_run.remove(&key);
        pty.write_bytes(clean.as_bytes());
        pty.mark_user_input();
        if let Some(spec) = req.watch_spec() {
            pty.arm_watch(spec);
        } else {
            pty.disarm_watch();
        }
        state.pending_shell_stage.remove(&key);
        state.focus = FocusTarget::CompanionShell;
        state.toast = Some(Toast::info(
            "Pasted command into shell (review and press Enter)",
        ));
    }
}

fn flush_pending_shell_auto_runs(state: &mut AppState, pty_pool: &mut PtyPool) -> bool {
    let mut changed = false;
    let keys: Vec<String> = state.pending_shell_auto_run.keys().cloned().collect();
    for key in keys {
        if !state.open_companion_shells.contains(&key) {
            state.pending_shell_auto_run.remove(&key);
            continue;
        }
        let Some(req) = state.active_shell_banners.get(&key).cloned() else {
            state.pending_shell_auto_run.remove(&key);
            continue;
        };
        if !req.auto_run {
            state.pending_shell_auto_run.remove(&key);
            continue;
        }
        if req.stream != key || !desk_api::shell_request_current(&req) {
            state.pending_shell_auto_run.remove(&key);
            state.pending_shell_stage.remove(&key);
            state.toast = Some(Toast::info("Stream changed. Request a new command."));
            changed = true;
            continue;
        }
        let Some(pty) = pty_pool.get_existing_shell(&key) else {
            continue;
        };
        if !pty_pool.shell_matches(&key, req.shell.as_deref(), &req.cwd) {
            // Existing PTY has the wrong shell kind (e.g. bash vs PowerShell) or cwd; close it so
            // the next draw spawns the matching shell and waits for its fresh prompt.
            pty_pool.close_shell(&key);
            changed = true;
            continue;
        }
        if !pty.supports_auto_run() {
            state.pending_shell_auto_run.remove(&key);
            state.toast = Some(Toast::info(format!(
                "{key}: auto-run requires bash, zsh, or PowerShell — press Alt+y to run"
            )));
            changed = true;
            continue;
        }
        if pty
            .mode()
            .contains(alacritty_terminal::term::TermMode::ALT_SCREEN)
        {
            state.pending_shell_auto_run.remove(&key);
            state.toast = Some(Toast::info(format!(
                "{key}: exit the full-screen program and press Alt+y to run the staged command"
            )));
            changed = true;
            continue;
        }
        if pty.has_dirty_prompt() {
            state.pending_shell_auto_run.remove(&key);
            state.toast = Some(Toast::info(format!(
                "{key}: companion shell has unsent input — clear prompt and press Alt+y"
            )));
            changed = true;
            continue;
        }
        if !pty.is_prompt_ready() {
            let waited = state
                .pending_shell_auto_run
                .get(&key)
                .map_or(pty.age(), |at| at.elapsed().min(pty.age()));
            if waited >= Duration::from_secs(10) {
                state.pending_shell_auto_run.remove(&key);
                state.toast = Some(Toast::info(format!(
                    "{key}: shell prompt not ready — press Alt+y to run"
                )));
                changed = true;
            }
            continue;
        }
        state.pending_shell_auto_run.remove(&key);
        state.pending_shell_watch.remove(&key);
        let Some((clean, _)) = state.pending_shell_stage.remove(&key) else {
            continue;
        };
        pty.run_command_with_watch(&clean, req.watch_spec());
        changed = true;
    }
    changed
}

fn flush_pending_shell_deliveries(state: &mut AppState, workers: &Workers) -> bool {
    let mut changed = false;
    let now = Instant::now();
    let keys: Vec<String> = state.pending_shell_deliveries.keys().cloned().collect();
    for stream_id in keys {
        let Some(stream) = state.fleet.streams.get(&stream_id) else {
            state.pending_shell_deliveries.remove(&stream_id);
            continue;
        };
        if state.inflight_shell_deliveries.contains_key(&stream_id) {
            continue;
        }
        let Some(queue) = state.pending_shell_deliveries.get(&stream_id) else {
            continue;
        };
        let Some(entry) = queue.front() else {
            state.pending_shell_deliveries.remove(&stream_id);
            continue;
        };
        if now < entry.next_attempt_at {
            continue;
        }
        if stream.state == "busy" || stream.normalized_label() == "Working" {
            if entry.created_at.elapsed() >= Duration::from_secs(120) {
                if let Some(q) = state.pending_shell_deliveries.get_mut(&stream_id) {
                    q.pop_front();
                    if q.is_empty() {
                        state.pending_shell_deliveries.remove(&stream_id);
                    }
                }
                state.toast = Some(Toast::info(format!(
                    "⌘ {stream_id} stayed busy — press Alt+e to send shell output"
                )));
                changed = true;
            }
            continue;
        }
        let Some(mut delivery) = state
            .pending_shell_deliveries
            .get_mut(&stream_id)
            .and_then(|q| q.pop_front())
        else {
            continue;
        };
        if state
            .pending_shell_deliveries
            .get(&stream_id)
            .is_some_and(|q| q.is_empty())
        {
            state.pending_shell_deliveries.remove(&stream_id);
        }
        if workers
            .action_tx
            .try_send(ActionCmd::DeliverShellOutput {
                stream_id: stream_id.clone(),
                launch: delivery.launch.clone(),
                text: delivery.text.clone(),
                auto_watch: true,
            })
            .is_ok()
        {
            state.inflight_shell_deliveries.insert(stream_id, delivery);
        } else {
            delivery.next_attempt_at = now + Duration::from_millis(500);
            state
                .pending_shell_deliveries
                .entry(stream_id)
                .or_default()
                .push_front(delivery);
        }
        changed = true;
    }
    changed
}

fn sync_and_poll_shell_watches(
    state: &mut AppState,
    pty_pool: &mut PtyPool,
    workers: &Workers,
) -> bool {
    let mut changed = flush_pending_shell_auto_runs(state, pty_pool);
    let pending_keys: Vec<String> = state.pending_shell_watch.keys().cloned().collect();
    for key in pending_keys {
        if let Some(pty) = pty_pool.get_existing_shell(&key)
            && let Some(opt_spec) = state.pending_shell_watch.remove(&key)
        {
            match opt_spec {
                Some(spec) => pty.arm_watch(spec),
                None => pty.disarm_watch(),
            }
            changed = true;
        }
    }

    let now = Instant::now();
    let mut activate_check = false;
    for (shell_key, pty) in pty_pool.shell_entries() {
        if let Some(delivery) = pty.take_ready_watch_delivery(now) {
            let Some(banner) = state.active_shell_banners.get_mut(&shell_key) else {
                continue;
            };
            if banner.id != delivery.request_id
                || banner.launch.is_empty()
                || banner.stream != shell_key
                || !state.fleet.streams.contains_key(&shell_key)
            {
                continue;
            }
            let close_on_done = banner.close_on_done;
            let request_id = banner.id.clone();
            let launch = banner.launch.clone();
            banner.expect = None;
            banner.on_done = false;
            banner.close_on_done = false;
            let msg = delivery.format_agent_message();
            state
                .pending_shell_deliveries
                .entry(shell_key)
                .or_default()
                .push_back(crate::model::PendingShellDelivery {
                    request_id,
                    launch: Some(launch),
                    text: msg,
                    close_on_done,
                    created_at: now,
                    next_attempt_at: now,
                    retries: 0,
                });
            activate_check = true;
            changed = true;
        } else if !state.pending_shell_stage.contains_key(&shell_key)
            && !state.pending_shell_watch.contains_key(&shell_key)
            && !state.pending_shell_auto_run.contains_key(&shell_key)
            && pty.watch_status().is_none()
            && let Some(banner) = state.active_shell_banners.get_mut(&shell_key)
            && banner.watch_spec().is_some()
        {
            // PTY watch disarmed (e.g. user edited/aborted before Enter, or pure `--expect`
            // exited without matching) — clear stale watch flags so subsequent requests can run.
            banner.expect = None;
            banner.on_done = false;
            banner.close_on_done = false;
            activate_check = true;
            changed = true;
        }
    }
    if flush_pending_shell_deliveries(state, workers) {
        changed = true;
    }
    if activate_check {
        maybe_activate_pending_shell(state, workers);
    }
    changed
}

fn send_active_shell_output(state: &mut AppState, pty_pool: &PtyPool, workers: &Workers) {
    let Some(stream_id) = state.active_stream_id().map(str::to_string) else {
        state.toast = Some(Toast::info(
            "No active stream to send companion shell output to",
        ));
        return;
    };
    let Some(pty) = pty_pool.get_existing_shell(&stream_id) else {
        state.toast = Some(Toast::info("Companion shell is not running"));
        return;
    };
    let snapshot = pty.manual_shell_snapshot().or_else(|| {
        let term = pty.term.lock().ok()?;
        let text = vt_render::extract_visible_plain_text(&term);
        let cleaned = shell_watch::sanitize_and_cap_output(&text, 3000);
        (!cleaned.is_empty()).then_some((cleaned, None))
    });
    let Some((output, exit_code)) = snapshot else {
        state.toast = Some(Toast::info("No companion shell output to send yet"));
        return;
    };
    // Disarm any armed watch and drop queued automatic deliveries since the user explicitly pushed
    // the output now (prevents duplicate delivery on the next idle tick).
    state.pending_shell_watch.remove(&stream_id);
    state.pending_shell_deliveries.remove(&stream_id);
    pty.disarm_watch();
    if let Some(banner) = state.active_shell_banners.get_mut(&stream_id) {
        banner.expect = None;
        banner.on_done = false;
        banner.close_on_done = false;
    }
    let delivery = shell_watch::ShellWatchDelivery {
        request_id: String::new(),
        stream_id: stream_id.clone(),
        matched_pattern: None,
        exit_code,
        output,
    };
    let _ = workers.action_tx.try_send(ActionCmd::DeliverShellOutput {
        launch: state
            .active_shell_banners
            .get(&stream_id)
            .map(|b| b.launch.clone())
            .filter(|s| !s.is_empty()),
        stream_id,
        text: delivery.format_agent_message(),
        auto_watch: false,
    });
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PromptClearAction {
    Done,
    Send(Vec<u8>),
    Stalled,
}

fn next_prompt_clear_action(
    box_state: vt_render::PromptBoxState,
    pending: &mut crate::model::PendingPromptClear,
) -> PromptClearAction {
    if !box_state.has_draft {
        return PromptClearAction::Done;
    }
    if pending.fallback_steps >= pending.max_fallback_steps {
        return PromptClearAction::Stalled;
    }
    if !pending.moved_to_bottom
        && let Some(cur_line) = box_state.cursor_line_in_box
    {
        let last_line = box_state.inner_lines.saturating_sub(1);
        if cur_line < last_line {
            let down_count = last_line - cur_line;
            let mut bytes = Vec::with_capacity(down_count * 3);
            for _ in 0..down_count {
                bytes.extend_from_slice(b"\x1b[B");
            }
            pending.moved_to_bottom = true;
            pending.fallback_steps += 1;
            pending.last_hash = None;
            return PromptClearAction::Send(bytes);
        }
    }
    pending.moved_to_bottom = true;
    if pending.fallback_steps > 0 && pending.last_hash == Some(box_state.content_hash) {
        pending.stalled_steps += 1;
        if pending.stalled_steps >= 2 {
            return PromptClearAction::Stalled;
        }
    } else {
        pending.stalled_steps = 0;
    }
    pending.last_hash = Some(box_state.content_hash);
    pending.fallback_steps += 1;
    let mut bytes = Vec::with_capacity(3);
    bytes.extend_from_slice(b"\x05\x15");
    if box_state.inner_lines > 1 {
        bytes.push(0x7f);
    }
    PromptClearAction::Send(bytes)
}

fn clear_prompt_outcome(
    state: &mut AppState,
    from_palette: bool,
    shell_alt_screen: Option<bool>,
    prompt_box: Option<vt_render::PromptBoxState>,
    has_attached_pty: bool,
) -> Option<(&'static str, Vec<u8>)> {
    if state.mode == WorkspaceMode::Wall {
        state.pending_prompt_clear = None;
        if from_palette {
            state.toast = Some(Toast::info("Open a stream first to clear its prompt"));
        }
        return None;
    }
    if state.focus == FocusTarget::CompanionShell {
        state.pending_prompt_clear = None;
        match shell_alt_screen {
            None => {
                state.toast = Some(Toast::info("Companion shell not attached yet"));
                return None;
            }
            Some(true) => {
                state.toast = Some(Toast::info("Fullscreen app open in shell — not clearing"));
                return None;
            }
            Some(false) => {
                let key = state.active_shell_key();
                let bypassed = state.pending_shell_stage.remove(&key).is_some();
                state.pending_shell_auto_run.remove(&key);
                if bypassed && let Some(banner) = state.active_shell_banners.get_mut(&key) {
                    banner.expect = None;
                    banner.on_done = false;
                    banner.close_on_done = false;
                }
                state.toast = Some(Toast::info("Cleared shell line"));
                return Some(("shell", b"\x05\x15".to_vec()));
            }
        }
    }
    if !matches!(state.focus, FocusTarget::Stage(_)) {
        state.pending_prompt_clear = None;
        if from_palette {
            state.toast = Some(Toast::info("Focus a terminal pane to clear its prompt"));
        }
        return None;
    }
    let Some(stream) = state.active_stream().cloned() else {
        state.pending_prompt_clear = None;
        state.toast = Some(Toast::info("No active terminal to clear"));
        return None;
    };
    if !stream.is_open_live() {
        state.pending_prompt_clear = None;
        state.toast = Some(Toast::info("No active terminal to clear"));
        return None;
    }
    let is_pi = crate::config::harness_is_pi_like(&stream.agent);
    if stream.normalized_label() == "Needs you" {
        state.pending_prompt_clear = None;
        state.toast = Some(Toast::info(
            "Agent is waiting on a dialog — use Esc or Ctrl+C directly",
        ));
        return None;
    }
    let Some(session_key) = stream.session_target() else {
        state.pending_prompt_clear = None;
        return None;
    };
    if !has_attached_pty {
        state.pending_prompt_clear = None;
        state.toast = Some(Toast::info("Terminal not attached yet"));
        return None;
    }
    // While a non-Pi agent is actively Working, clear its input textbox with Ctrl+E + Ctrl+U
    // (readline kill-line) so we NEVER send Ctrl+C and never interrupt the running turn!
    if !is_pi && stream.normalized_label() == "Working" {
        state.pending_prompt_clear = None;
        state.draft_streams.remove(&stream.id);
        state.typed_draft_streams.remove(&stream.id);
        state.toast = Some(Toast::info("Cleared input line (agent still working)"));
        return Some(("stage", b"\x05\x15".to_vec()));
    }
    // Debounce double-taps / auto-repeat so a second Ctrl+C can never land on an already-cleared prompt.
    if state
        .pending_prompt_clear
        .as_ref()
        .is_some_and(|p| p.stream_id == stream.id)
    {
        return None;
    }
    if state
        .last_prompt_clear_at
        .as_ref()
        .is_some_and(|(id, t)| id == &stream.id && t.elapsed() < Duration::from_millis(1200))
    {
        return None;
    }
    state.pending_prompt_clear = None;

    match prompt_box {
        Some(b) if !b.has_draft => {
            state.draft_streams.remove(&stream.id);
            state.typed_draft_streams.remove(&stream.id);
            state.toast = Some(Toast::info("Prompt is already empty"));
            None
        }
        Some(b) => {
            let now = Instant::now();
            state.last_prompt_clear_at = Some((stream.id.clone(), now));
            state.pending_prompt_clear = Some(crate::model::PendingPromptClear {
                stream_id: stream.id.clone(),
                session_key,
                started_at: now,
                last_step_at: now,
                fallback_steps: 0,
                max_fallback_steps: (b.inner_lines + 4).min(40),
                moved_to_bottom: false,
                last_hash: None,
                stalled_steps: 0,
            });
            state.toast = Some(Toast::info("Clearing prompt…"));
            Some(("stage", b"\x03".to_vec()))
        }
        None => {
            // Never send a blind Ctrl+C when the prompt box isn't positively recognized
            // (protects non-ruled harnesses like opencode and numbered choice menus).
            state.toast = Some(Toast::info("Prompt box not detected — clear manually"));
            None
        }
    }
}

fn clear_active_prompt(state: &mut AppState, pty_pool: &PtyPool, from_palette: bool) {
    let shell_pty = if state.focus == FocusTarget::CompanionShell {
        focused_pty(state, pty_pool)
    } else {
        None
    };
    let shell_alt_screen = shell_pty.as_ref().map(|p| {
        p.mode()
            .contains(alacritty_terminal::term::TermMode::ALT_SCREEN)
    });

    let stage_pty = if matches!(state.focus, FocusTarget::Stage(_)) {
        state
            .active_stream()
            .and_then(|s| s.session_target())
            .and_then(|sess| pty_pool.get_existing(&sess))
    } else {
        None
    };
    let prompt_box = stage_pty.as_ref().and_then(|pty| {
        pty.term
            .lock()
            .ok()
            .and_then(|t| vt_render::inspect_prompt_box(&*t))
    });

    if let Some((target, bytes)) = clear_prompt_outcome(
        state,
        from_palette,
        shell_alt_screen,
        prompt_box,
        stage_pty.is_some(),
    ) {
        match target {
            "shell" => {
                if let Some(pty) = shell_pty {
                    pty.write_bytes(&bytes);
                    // PowerShell (Windows PSReadLine default mode) does not bind Ctrl+E/Ctrl+U to
                    // clear the line, so keep `user_dirty_prompt` set until Ctrl+C / Enter / 133;A.
                    if !pty.is_powershell() {
                        pty.clear_user_dirty();
                    }
                }
            }
            "stage" => {
                if let Some(pty) = stage_pty {
                    pty.write_bytes(&bytes);
                }
            }
            _ => {}
        }
    }
}

fn dismiss_clearing_toast(state: &mut AppState) {
    if state
        .toast
        .as_ref()
        .is_some_and(|t| t.text == "Clearing prompt…")
    {
        state.toast = None;
    }
}

fn tick_pending_prompt_clear_with_box(
    state: &mut AppState,
    box_state: Option<vt_render::PromptBoxState>,
) -> (bool, Option<Vec<u8>>) {
    let Some(mut pending) = state.pending_prompt_clear.take() else {
        return (false, None);
    };
    if pending.started_at.elapsed() > Duration::from_secs(4) {
        dismiss_clearing_toast(state);
        return (true, None);
    }
    let still_active = state.mode != WorkspaceMode::Wall
        && matches!(state.focus, FocusTarget::Stage(_))
        && state.active_stream_id() == Some(pending.stream_id.as_str())
        && state
            .fleet
            .streams
            .get(&pending.stream_id)
            .is_some_and(|s| {
                let is_pi = crate::config::harness_is_pi_like(&s.agent);
                s.is_open_live()
                    && s.normalized_label() != "Needs you"
                    && (is_pi || s.normalized_label() != "Working")
            });
    if !still_active {
        dismiss_clearing_toast(state);
        return (true, None);
    }
    let Some(b) = box_state else {
        dismiss_clearing_toast(state);
        return (true, None);
    };
    if !b.has_draft {
        state.draft_streams.remove(&pending.stream_id);
        state.typed_draft_streams.remove(&pending.stream_id);
        state.toast = Some(Toast::info("Cleared prompt"));
        return (true, None);
    }
    if pending.last_step_at.elapsed() < Duration::from_millis(85) {
        state.pending_prompt_clear = Some(pending);
        return (false, None);
    }
    match next_prompt_clear_action(b, &mut pending) {
        PromptClearAction::Done => {
            state.draft_streams.remove(&pending.stream_id);
            state.typed_draft_streams.remove(&pending.stream_id);
            state.toast = Some(Toast::info("Cleared prompt"));
            (true, None)
        }
        PromptClearAction::Send(bytes) => {
            pending.last_step_at = Instant::now();
            state.pending_prompt_clear = Some(pending);
            (false, Some(bytes))
        }
        PromptClearAction::Stalled => {
            state.toast = Some(Toast::info("Could not clear prompt automatically"));
            (true, None)
        }
    }
}

fn tick_pending_prompt_clear(state: &mut AppState, pty_pool: &PtyPool) -> bool {
    let Some(session_key) = state
        .pending_prompt_clear
        .as_ref()
        .map(|p| p.session_key.clone())
    else {
        return false;
    };
    let pty = pty_pool.get_existing(&session_key);
    let box_state = pty.as_ref().and_then(|p| {
        p.term
            .lock()
            .ok()
            .and_then(|t| vt_render::inspect_prompt_box(&*t))
    });
    let (dirty, send_bytes) = tick_pending_prompt_clear_with_box(state, box_state);
    if let (Some(bytes), Some(p)) = (send_bytes, pty) {
        p.write_bytes(&bytes);
    }
    dirty
}

fn refresh_stream_draft(stream_id: &str, state: &mut AppState, pty_pool: &PtyPool) {
    let Some(stream) = state.fleet.streams.get(stream_id) else {
        state.draft_streams.remove(stream_id);
        state.typed_draft_streams.remove(stream_id);
        return;
    };
    if !stream.is_open_live() {
        state.draft_streams.remove(stream_id);
        state.typed_draft_streams.remove(stream_id);
        return;
    }

    let inspected = stream
        .session_target()
        .and_then(|sess| pty_pool.get_existing(&sess))
        .and_then(|pty| {
            pty.term
                .lock()
                .ok()
                .and_then(|t| vt_render::detect_prompt_draft(&*t))
        });

    match inspected {
        Some(true) => {
            state.draft_streams.insert(stream_id.to_string());
        }
        Some(false) => {
            state.draft_streams.remove(stream_id);
            state.typed_draft_streams.remove(stream_id);
        }
        None => {
            if state.typed_draft_streams.contains(stream_id) {
                state.draft_streams.insert(stream_id.to_string());
            } else {
                state.draft_streams.remove(stream_id);
            }
        }
    }
}

fn handle_input(
    ev: CEvent,
    state: &mut AppState,
    pty_pool: &mut PtyPool,
    workers: &Workers,
    areas: Option<&ShellAreas>,
) {
    let prev_active = state.active_stream_id().map(str::to_string);
    let prev_in_stage =
        matches!(state.focus, FocusTarget::Stage(_)) && state.mode != WorkspaceMode::Wall;

    match ev {
        CEvent::Resize(_, _) => {}
        CEvent::FocusLost => {
            state.terminal_focused = false;
        }
        CEvent::FocusGained => {
            state.terminal_focused = true;
            state.record_local_activity(true);
            if state.mode != WorkspaceMode::Wall
                && !matches!(state.focus, FocusTarget::Rail)
                && let Some(active_id) = state.active_stream_id().map(str::to_string)
            {
                state.fleet.mark_seen(&active_id);
            }
        }
        CEvent::Paste(text) => {
            state.terminal_focused = true;
            state.record_local_activity(false);
            if state.pending_prompt_clear.take().is_some() {
                dismiss_clearing_toast(state);
            }
            if let Some(modal) = &mut state.modal {
                paste_into_modal(modal, text.trim());
                return;
            }
            if let Some(qs) = &mut state.wall_quick_send {
                qs.push_str(text.trim());
                return;
            }
            if state.wall_filtering {
                state.wall_filter_text.push_str(text.trim());
                return;
            }
            if state.filtering_rail {
                state.rail_filter.push_str(text.trim());
                return;
            }
            if let Some(pty) = focused_pty(state, pty_pool) {
                let is_companion = state.focus == FocusTarget::CompanionShell;
                let shell_key = is_companion.then(|| state.active_shell_key());
                let bracketed = pty
                    .mode()
                    .contains(alacritty_terminal::term::TermMode::BRACKETED_PASTE);
                if let Some(ref sk) = shell_key {
                    let bypassed = state.pending_shell_stage.remove(sk).is_some();
                    state.pending_shell_auto_run.remove(sk);
                    if bypassed && let Some(banner) = state.active_shell_banners.get_mut(sk) {
                        banner.expect = None;
                        banner.on_done = false;
                        banner.close_on_done = false;
                    }
                }
                if matches!(state.focus, FocusTarget::Stage(_)) {
                    exit_copy_mode_if_active(state);
                }
                let bytes = input_encode::encode_paste(&text, pty.mode());
                // Write paste bytes BEFORE any notify_enter so `before_input()` disarms an armed
                // staged watch in `WaitingForExec`, and respect bracketed paste (which inserts
                // newlines into the prompt buffer without executing).
                pty.write_bytes(&bytes);
                if let Some(ref sk) = shell_key {
                    if !bracketed && (text.ends_with('\r') || text.ends_with('\n')) {
                        pty.notify_enter();
                    } else if !text.is_empty() {
                        pty.mark_user_input();
                    }
                    if pty.watch_status().is_none()
                        && let Some(banner) = state.active_shell_banners.get_mut(sk)
                    {
                        banner.expect = None;
                        banner.on_done = false;
                        banner.close_on_done = false;
                    }
                }
                if matches!(state.focus, FocusTarget::Stage(_))
                    && !text.trim().is_empty()
                    && let Some(id) = state.active_stream_id().map(str::to_string)
                {
                    state.typed_draft_streams.insert(id.clone());
                    state.last_stage_input = Some((id.clone(), Instant::now()));
                    state.fleet.mark_seen(&id);
                }
            }
        }
        CEvent::Mouse(m) => {
            if !matches!(m.kind, MouseEventKind::Moved) {
                state.terminal_focused = true;
                state.record_local_activity(false);
            }
            if state.modal.is_none() {
                handle_mouse(m, state, pty_pool, workers, areas);
            }
        }
        CEvent::Key(k) if k.kind != KeyEventKind::Release => {
            state.terminal_focused = true;
            state.record_local_activity(false);
            handle_key(k, state, pty_pool, workers, areas);
        }
        _ => {}
    }

    let next_active = state.active_stream_id().map(str::to_string);
    let next_in_stage =
        matches!(state.focus, FocusTarget::Stage(_)) && state.mode != WorkspaceMode::Wall;

    // Leaving a stream (switching stream, opening Rail/Wall/Inspector, or focusing another split):
    // snapshot whether it still has unsent prompt text so the `✎` draft icon appears.
    if let Some(prev_id) = prev_active.as_deref()
        && (next_active.as_deref() != Some(prev_id) || (prev_in_stage && !next_in_stage))
    {
        refresh_stream_draft(prev_id, state, pty_pool);
    }

    // Opening or focusing a stream in Stage clears its finished checkmark & Attention entry.
    if next_in_stage
        && let Some(next_id) = next_active.as_deref()
        && (prev_active.as_deref() != Some(next_id) || !prev_in_stage)
    {
        state.fleet.mark_seen(next_id);
    }

    flush_pending_seen(state, workers);
    maybe_activate_pending_shell(state, workers);
    maybe_offer_switch_proposal(state);
}

fn paste_into_modal(modal: &mut ModalState, text: &str) {
    match modal {
        ModalState::NewStream(f) => match f.field {
            1 => f.name.push_str(text),
            4 => f.prompt.push_str(text),
            _ => {}
        },
        ModalState::NewProject(f) => match f.field {
            0 => {
                f.name.push_str(text);
                f.error = None;
            }
            1 => {
                f.dir.push_str(text);
                f.error = None;
                if f.confirm_create_dir {
                    f.create_dir = false;
                    f.confirm_create_dir = false;
                }
            }
            _ => {}
        },
        ModalState::ResumeChat(f) => match f.field {
            0 => {
                f.query.push_str(text);
                f.cursor = 0;
                f.scroll = 0;
                f.sync_selection(false);
                f.error = None;
            }
            1 => {
                f.stream_name.push_str(text);
                f.custom_name_edited = true;
                f.error = None;
            }
            _ => {}
        },
        ModalState::Rename(f) => f.new_name.push_str(text),
        ModalState::MoveTab(f) if f.field == 1 => f.name.push_str(text),
        ModalState::SwitchHarness(f) if !f.fork && f.field == 1 => f.note.push_str(text),
        ModalState::SwitchHarness(f) if f.fork && f.field == 1 => {
            f.fork_name.push_str(text);
            f.fork_name_edited = true;
            f.error = None;
        }
        ModalState::SwitchHarness(f) if f.fork && f.field == 2 => {
            f.note.push_str(text);
            f.sync_fork_wait_for_note();
        }
        ModalState::Directive(f) if f.field == 2 => f.text.push_str(text),
        ModalState::Settings(f) => {
            if let Some(buf) = &mut f.adding_harness {
                buf.push_str(text);
            } else if let Some(buf) = &mut f.editing {
                buf.push_str(text);
            }
        }
        ModalState::Palette(p) => p.query.push_str(text),
        _ => {}
    }
}

fn target_stream_for_action(state: &AppState) -> Option<StreamInfo> {
    if state.mode == WorkspaceMode::Wall {
        let matching = state.fleet.ranked_streams(
            &state.wall_filter_text,
            state.wall_active_only,
            state.wall_project.as_deref(),
        );
        return matching.get(state.wall_cursor).copied().cloned();
    }
    if state.focus == FocusTarget::Rail {
        let rows = state
            .fleet
            .rail_rows(&state.rail_filter, &state.collapsed_projects);
        if let Some(RailRow::Stream(id) | RailRow::AttentionStream(id) | RailRow::OutsideTab(id)) =
            rows.get(state.rail_cursor)
        {
            return state.fleet.streams.get(id).cloned();
        }
    }
    state.active_stream().cloned()
}

fn open_rename_modal(state: &mut AppState) {
    if let Some(s) = target_stream_for_action(state) {
        if !s.in_desk {
            state.toast = Some(Toast::info("Move outside tab into Desk first (Alt+x → m)."));
            return;
        }
        state.modal = Some(ModalState::Rename(RenameForm::from_stream(&s)));
    }
}

fn open_close_modal(state: &mut AppState) {
    if let Some(s) = target_stream_for_action(state) {
        state.modal = Some(ModalState::Close(ClosePrompt::from_state(state, &s)));
    }
}

fn open_remove_project_modal(state: &mut AppState, preferred: Option<&str>) {
    if let Some(wanted) = preferred
        && !state.fleet.projects.iter().any(|p| p.name == wanted)
    {
        state.toast = Some(Toast::info(format!(
            "Project '{wanted}' is not registered in projects.json."
        )));
        return;
    }
    let fallback = state
        .active_stream()
        .filter(|s| s.in_desk)
        .map(|s| s.project.as_str());
    if let Some(form) = RemoveProjectForm::for_state(state, preferred.or(fallback)) {
        state.modal = Some(ModalState::RemoveProject(form));
    } else {
        state.toast = Some(Toast::info("No registered projects to remove."));
    }
}

fn sync_fleet_projects_from_settings(state: &mut AppState, f: &SettingsForm) {
    state.fleet.projects = f
        .projects
        .iter()
        .map(|(n, d)| crate::model::ProjectInfo {
            name: n.clone(),
            dir: d.clone(),
        })
        .collect();
    state.fleet.sync_numbers_for_project_order();
}

fn reorder_rail_project(state: &mut AppState, rows: &[RailRow], delta: isize) {
    let project_name = match rows.get(state.rail_cursor) {
        Some(RailRow::ProjectHeader { name, .. }) => name.clone(),
        _ => return,
    };
    if !state.rail_filter.is_empty() {
        state.toast = Some(Toast::info(
            "Clear Rail filter (Esc) before reordering projects.",
        ));
        return;
    }
    let visible: Vec<String> = rows
        .iter()
        .filter_map(|r| match r {
            RailRow::ProjectHeader { name, .. } => Some(name.clone()),
            _ => None,
        })
        .collect();
    match config::move_project_in_order(&visible, &project_name, delta) {
        Ok(Some(_)) => {
            state
                .fleet
                .projects
                .sort_by(|a, b| config::compare_projects(&a.name, &b.name));
            state.fleet.sync_numbers_for_project_order();
            let target = RailRow::ProjectHeader {
                name: project_name,
                count: 0,
                collapsed: false,
            };
            state.sync_rail_cursor_to_row(Some(&target));
        }
        Ok(None) => {}
        Err(e) => {
            state.toast = Some(Toast::error(e));
        }
    }
}

fn request_reload_stream(state: &mut AppState, workers: &Workers) {
    let Some(s) = target_stream_for_action(state) else {
        state.toast = Some(Toast::error("No active stream to reload"));
        return;
    };
    if !s.in_desk {
        state.toast = Some(Toast::error("Reload works on Desk streams only"));
        return;
    }
    if !s.is_open_live() {
        state.toast = Some(Toast::info("Stream is not running — press r to restore"));
        return;
    }
    if state.restoring_streams.contains(&s.id) {
        state.toast = Some(Toast::info(format!("Already reloading {}…", s.id)));
        return;
    }
    if matches!(s.normalized_label(), "Working" | "Needs you") {
        state.modal = Some(ModalState::ConfirmReload {
            stream_id: s.id,
            agent: s.agent,
        });
        return;
    }
    let id = s.id;
    state.restoring_streams.insert(id.clone());
    state.manually_stopped.insert(id.clone(), Instant::now());
    state.toast = Some(Toast::info(format!("Reloading {id}…")));
    let _ = workers
        .action_tx
        .send(ActionCmd::ReloadStream { id, force: false });
}

fn request_restore_stream(id: String, state: &mut AppState, workers: &Workers) {
    if state.restoring_streams.contains(&id) {
        state.toast = Some(Toast::info(format!("Already restoring {id}…")));
        return;
    }
    if let Some(s) = state.fleet.streams.get(&id).cloned()
        && !s.is_open_live()
        && s.in_desk
    {
        let prompt = ClosePrompt::from_state(state, &s);
        if prompt.gpu_conflict.is_some() {
            state.modal = Some(ModalState::Close(prompt));
            return;
        }
        // Restoring from Rail or Wall runs in the background so rapid restores never yank
        // focus out of the list or send navigation keys into a newly restored terminal.
        let open_target = if state.focus == FocusTarget::Rail || state.mode == WorkspaceMode::Wall {
            OpenTarget::Background
        } else {
            OpenTarget::Focus
        };
        if workers
            .action_tx
            .try_send(ActionCmd::RestoreStream {
                id: id.clone(),
                park_first: None,
                open_target,
            })
            .is_ok()
        {
            state.restoring_streams.insert(id.clone());
            let queued = state.restoring_streams.len();
            state.toast = Some(Toast::working(if queued > 1 {
                format!("Restoring {id} ({queued} queued)…")
            } else {
                format!("Restoring {id}…")
            }));
        } else {
            state.toast = Some(Toast::error("Action queue is busy — try again in a moment"));
        }
    }
}

fn request_restore_all_stopped(state: &mut AppState, workers: &Workers) {
    let to_restore: Vec<String> = state
        .fleet
        .stopped_unparked_ids()
        .into_iter()
        .filter(|id| !state.restoring_streams.contains(id))
        .collect();
    if to_restore.is_empty() {
        state.toast = Some(Toast::info("No stopped streams to restore"));
        return;
    }
    let count = to_restore.len();
    if workers
        .action_tx
        .try_send(ActionCmd::RestoreAllStopped {
            ids: to_restore.clone(),
        })
        .is_ok()
    {
        for id in to_restore {
            state.restoring_streams.insert(id);
        }
        state.toast = Some(Toast::working(format!(
            "Restoring {count} stopped stream(s) in background…"
        )));
    } else {
        state.toast = Some(Toast::error("Action queue is busy — try again in a moment"));
    }
}

fn request_park_inactive(state: &mut AppState, workers: &Workers) {
    let focused = state.active_stream_id().map(str::to_string);
    let mut protected: std::collections::HashSet<String> = state.typed_draft_streams.clone();
    protected.extend(state.draft_streams.iter().cloned());
    protected.extend(state.slots.iter().cloned());
    let candidates = state
        .fleet
        .inactive_open_ids(focused.as_deref(), &protected);
    if candidates.is_empty() {
        state.toast = Some(Toast::info("No inactive streams to park"));
        return;
    }
    if let Some(id) = focused {
        protected.insert(id);
    }
    let mut keep: Vec<String> = protected
        .into_iter()
        .filter(|id| state.fleet.streams.get(id).is_some_and(|s| s.in_desk))
        .collect();
    keep.sort();
    let count = candidates.len();
    if workers
        .action_tx
        .try_send(ActionCmd::ParkInactive { keep })
        .is_ok()
    {
        state.toast = Some(Toast::working(format!(
            "Parking {count} inactive stream(s) and reclaiming RAM…"
        )));
    } else {
        state.toast = Some(Toast::error("Action queue is busy — try again in a moment"));
    }
}

fn request_activate_all_parked(state: &mut AppState, workers: &Workers) {
    let to_restore: Vec<String> = state
        .fleet
        .parked_non_gpu_ids()
        .into_iter()
        .filter(|id| !state.restoring_streams.contains(id))
        .collect();
    if to_restore.is_empty() {
        state.toast = Some(Toast::info("No parked non-GPU streams to activate"));
        return;
    }
    let count = to_restore.len();
    if workers
        .action_tx
        .try_send(ActionCmd::ActivateAllParked {
            ids: to_restore.clone(),
        })
        .is_ok()
    {
        for id in to_restore {
            state.restoring_streams.insert(id);
        }
        state.toast = Some(Toast::working(format!(
            "Activating {count} parked stream(s) in background…"
        )));
    } else {
        state.toast = Some(Toast::error("Action queue is busy — try again in a moment"));
    }
}

/// Reconcile `running.json` against the live fleet snapshot, persisting active Working streams
/// and promoting any crashed/recreated ones into `interrupted_streams`.
/// When `include_existing` is true (on startup), returns all currently interrupted IDs so the UI
/// can surface a single startup banner; otherwise returns only newly interrupted IDs.
fn sync_running_tracker(state: &mut AppState, include_existing: bool) -> Vec<String> {
    if state.fleet.streams.is_empty() {
        return Vec::new();
    }
    let Ok(_guard) = persist::lock_file(&desk_api::desk_home().join(".running.lock")) else {
        state.toast = Some(Toast::info("Could not lock crash recovery state"));
        return Vec::new();
    };
    let prev = persist::load_running();
    let now = model::unix_now();
    let (next, newly_interrupted) = persist::reconcile_running(&prev, &state.fleet.streams, now);
    if next.active != prev.active || next.interrupted != prev.interrupted {
        persist::save_running(&next);
    }
    state.fleet.interrupted_streams = next.interrupted;
    if include_existing {
        state.fleet.interrupted_streams.keys().cloned().collect()
    } else {
        newly_interrupted
    }
}

fn request_resume_interrupted(state: &mut AppState, workers: &Workers) {
    let ids: Vec<String> = state.fleet.interrupted_streams.keys().cloned().collect();
    if ids.is_empty() {
        state.toast = Some(Toast::info("No crash-interrupted streams to resume"));
        return;
    }
    let count = ids.len();
    if workers
        .action_tx
        .try_send(ActionCmd::ResumeInterrupted { ids: ids.clone() })
        .is_ok()
    {
        for id in ids {
            if state
                .fleet
                .streams
                .get(&id)
                .is_some_and(|s| !s.is_open_live())
            {
                state.restoring_streams.insert(id);
            }
        }
        state.toast = Some(Toast::working(format!(
            "Resuming {count} interrupted stream(s)…"
        )));
    } else {
        state.toast = Some(Toast::error("Action queue is busy — try again in a moment"));
    }
}

fn open_switch_modal(state: &mut AppState) {
    if let Some(s) = target_stream_for_action(state) {
        if let Some(form) = SwitchForm::from_stream(&s) {
            state.modal = Some(ModalState::SwitchHarness(form));
        } else {
            let allowed = config::switchable_agents().join(", ");
            state.toast = Some(Toast::info(format!(
                "Harness switch supports tmux streams on {allowed}."
            )));
        }
    }
}

fn open_fork_modal(state: &mut AppState) {
    if let Some(s) = target_stream_for_action(state) {
        if let Some(form) = SwitchForm::for_fork(state, &s) {
            state.modal = Some(ModalState::SwitchHarness(form));
        } else {
            let allowed = config::switchable_agents().join(", ");
            state.toast = Some(Toast::info(format!(
                "Forking supports tmux streams on {allowed}."
            )));
        }
    }
}

fn handle_key(
    key: KeyEvent,
    state: &mut AppState,
    pty_pool: &mut PtyPool,
    workers: &Workers,
    areas: Option<&ShellAreas>,
) {
    // Any keyboard action dismisses an existing drag-selection highlight cleanly and cancels
    // any in-flight automated prompt clear (except a repeat Alt+c / leader c, which debounces)
    // or pending tap-to-cursor vertical settle.
    state.selection = None;
    state.pending_tap_cursor = None;
    let is_repeat_clear = (key.code == KeyCode::Char('c')
        && key.modifiers.contains(KeyModifiers::ALT)
        && !key.modifiers.contains(KeyModifiers::CONTROL))
        || (state.leader_since.is_some() && key.code == KeyCode::Char('c'));
    if !is_repeat_clear && state.pending_prompt_clear.take().is_some() {
        dismiss_clearing_toast(state);
    }

    // 0) Active modal consumes all keys
    if state.modal.is_some() {
        handle_modal_key(key, state, workers);
        if state.pending_clear_prompt_trigger {
            state.pending_clear_prompt_trigger = false;
            clear_active_prompt(state, pty_pool, true);
        }
        return;
    }

    // 0b) Pending second digit of `Ctrl+Space <d1><d2>` two-digit stream number jump
    if let Some((prefix, _)) = state.leader_num_prefix.take() {
        match key.code {
            KeyCode::Char(c @ '0'..='9') => {
                let target = prefix * 10 + (c as u8 - b'0') as usize;
                jump_by_number(state, target);
                return;
            }
            KeyCode::Enter => {
                jump_by_number(state, prefix);
                return;
            }
            KeyCode::Esc => {
                state.toast = None;
                return;
            }
            _ => {
                // Any other key commits the single-digit jump first and then processes the key normally.
                jump_by_number(state, prefix);
            }
        }
    }

    // 1) Active Ctrl+Space / Alt+Space leader chord
    if state.leader_since.is_some() {
        state.leader_since = None;
        if key.code == KeyCode::Char(' ') {
            if key.modifiers.contains(KeyModifiers::CONTROL)
                && !key.modifiers.contains(KeyModifiers::ALT)
            {
                if let Some(pty) = focused_pty(state, pty_pool) {
                    pty.write_bytes(&[0x00]);
                }
                return;
            }
            if key.modifiers.contains(KeyModifiers::ALT)
                && !key.modifiers.contains(KeyModifiers::CONTROL)
            {
                if let Some(pty) = focused_pty(state, pty_pool) {
                    pty.write_bytes(b"\x1b ");
                }
                return;
            }
        }
        match key.code {
            KeyCode::Char('s') => state.focus_rail(),
            KeyCode::Char('w') => toggle_wall(state),
            KeyCode::Char('a') => jump_next_urgent(state),
            KeyCode::Char('%') => state.add_split(WorkspaceMode::SplitVertical),
            KeyCode::Char('"') => state.add_split(WorkspaceMode::SplitHorizontal),
            KeyCode::Char('z') => state.toggle_zen(),
            KeyCode::Char('t') => toggle_shell(state),
            KeyCode::Char('c') => clear_active_prompt(state, pty_pool, false),
            KeyCode::Char('v') => request_pull_mobile_screenshot(state, workers),
            KeyCode::Char('m') => state.pending_voice_toggle = true,
            KeyCode::Char('n') => {
                state.modal = Some(new_stream_dialog(state));
            }
            KeyCode::Char('P') => {
                state.modal = Some(ModalState::NewProject(NewProjectForm::new()));
            }
            KeyCode::Char('o') => {
                open_resume_chat_modal(state, workers, None);
            }
            KeyCode::Char('u') => {
                open_usage_modal(state, workers);
            }
            KeyCode::Char(',') => {
                state.modal = Some(ModalState::Settings(SettingsForm::for_state(state)));
            }
            KeyCode::Char('r') => request_reload_stream(state, workers),
            KeyCode::Char('$') => open_rename_modal(state),
            KeyCode::Char('X') => open_close_modal(state),
            KeyCode::Char('b') => {
                state.modal = Some(ModalState::Directive(DirectiveForm::for_state(state)));
            }
            KeyCode::Char('q') => {
                open_directive_queue_modal(state, None);
            }
            KeyCode::Char('h') | KeyCode::Char('?') => state.modal = Some(ModalState::Help),
            KeyCode::Char('d') => state.should_quit = true,
            KeyCode::Char(')') => state.cycle_stream(1),
            KeyCode::Char('(') => state.cycle_stream(-1),
            KeyCode::Char(c @ '1'..='9') => {
                let d = (c as u8 - b'0') as usize;
                if has_two_digit_stream_with_prefix(&state.fleet, d) {
                    state.leader_num_prefix = Some((d, Instant::now()));
                    state.toast = Some(Toast::info(format!(
                        "Jump #{d}_ — press 2nd digit (or Enter for #{d})"
                    )));
                } else {
                    jump_by_number(state, d);
                }
            }
            KeyCode::Left => move_focus_split(state, -1),
            KeyCode::Right => move_focus_split(state, 1),
            KeyCode::Esc => {}
            _ => {}
        }
        return;
    }

    // 2) Desk leader: Ctrl+Space or Alt+Space (Android-safe when Ctrl+Space switches IME)
    if key.code == KeyCode::Char(' ')
        && (key.modifiers.contains(KeyModifiers::CONTROL)
            ^ key.modifiers.contains(KeyModifiers::ALT))
    {
        state.leader_since = Some(Instant::now());
        return;
    }

    // F2 renames active stream anywhere; F5 reloads active harness in place
    if key.code == KeyCode::F(2) {
        open_rename_modal(state);
        return;
    }
    if key.code == KeyCode::F(5) {
        request_reload_stream(state, workers);
        return;
    }
    if key.code == KeyCode::F(6) {
        state.pending_voice_toggle = true;
        return;
    }
    if key.code == KeyCode::F(7) {
        request_pull_mobile_screenshot(state, workers);
        return;
    }
    if state.voice_recording_since.is_some() {
        if key.code == KeyCode::Esc {
            state.pending_voice_cancel = true;
            return;
        }
        if key.code == KeyCode::Enter {
            state.pending_voice_toggle = true;
            return;
        }
    }

    // 3) Direct Alt+ chords (NEVER intercept Alt+m — belongs to agy!)
    if key.modifiers.contains(KeyModifiers::ALT) && !key.modifiers.contains(KeyModifiers::CONTROL) {
        match key.code {
            KeyCode::Char('m') => {} // Fall through to agy!
            KeyCode::Char('Q') => {
                state.should_quit = true;
                return;
            }
            KeyCode::Char('q') => {
                if state.focus == FocusTarget::CompanionShell {
                    let key = state.active_shell_key();
                    state.open_companion_shells.remove(&key);
                    state.active_shell_banners.remove(&key);
                    state.pending_shell_stage.remove(&key);
                    state.pending_shell_auto_run.remove(&key);
                    state.pending_shell_watch.remove(&key);
                    if let Some(pty) = pty_pool.get_existing_shell(&key) {
                        pty.disarm_watch();
                    }
                    state.focus = FocusTarget::Stage(state.active_slot);
                } else {
                    state.close_active_split();
                }
                return;
            }
            KeyCode::Char('p') => {
                state.modal = Some(ModalState::Palette(PaletteState::new()));
                return;
            }
            KeyCode::Char('n') => {
                state.modal = Some(new_stream_dialog(state));
                return;
            }
            KeyCode::Char('N') => {
                state.modal = Some(ModalState::NewProject(NewProjectForm::new()));
                return;
            }
            KeyCode::Char('o') => {
                open_resume_chat_modal(state, workers, None);
                return;
            }
            KeyCode::Char('u') => {
                open_usage_modal(state, workers);
                return;
            }
            KeyCode::Char(',') => {
                state.modal = Some(ModalState::Settings(SettingsForm::for_state(state)));
                return;
            }
            KeyCode::Char('y') if state.is_companion_shell_open() => {
                paste_active_shell_cmd(state, pty_pool);
                return;
            }
            KeyCode::Char('e') if state.is_companion_shell_open() => {
                send_active_shell_output(state, pty_pool, workers);
                return;
            }
            KeyCode::Char('r') => {
                open_rename_modal(state);
                return;
            }
            KeyCode::Char('x') => {
                open_close_modal(state);
                return;
            }
            KeyCode::Char('s') => {
                open_switch_modal(state);
                return;
            }
            KeyCode::Char('f') => {
                open_fork_modal(state);
                return;
            }
            KeyCode::Char('g') | KeyCode::Char('D') => {
                state.modal = Some(ModalState::Directive(DirectiveForm::for_state(state)));
                return;
            }
            KeyCode::Char('G') => {
                open_directive_queue_modal(state, None);
                return;
            }
            KeyCode::Char('?') => {
                state.modal = Some(ModalState::Help);
                return;
            }
            KeyCode::Char('w') => {
                toggle_wall(state);
                return;
            }
            KeyCode::Char('z') => {
                state.toggle_zen();
                return;
            }
            KeyCode::Char('i') => {
                if state.show_inspector && state.focus == FocusTarget::Inspector {
                    state.show_inspector = false;
                    state.focus = FocusTarget::Stage(state.active_slot);
                } else {
                    state.show_inspector = true;
                    state.focus = FocusTarget::Inspector;
                }
                return;
            }
            KeyCode::Char('d') => {
                state.show_inspector = true;
                state.inspector_tab = if state.inspector_tab == InspectorTab::GitDiff
                    && state.focus == FocusTarget::Inspector
                {
                    InspectorTab::Overview
                } else {
                    InspectorTab::GitDiff
                };
                state.inspector_scroll = 0;
                state.focus = FocusTarget::Inspector;
                if let Some(dir) = state.active_stream().and_then(|s| s.dir.as_deref()) {
                    let _ = workers.git_tx.try_send(GitQuery {
                        dir: dir.to_string(),
                        force: true,
                    });
                }
                return;
            }
            KeyCode::Char('t') => {
                toggle_shell(state);
                return;
            }
            KeyCode::Char('c') => {
                clear_active_prompt(state, pty_pool, false);
                return;
            }
            KeyCode::Char('v') if links::is_ssh_session() => {
                request_pull_mobile_screenshot(state, workers);
                return;
            }
            KeyCode::Char('b') => {
                if state.focus == FocusTarget::Rail {
                    state.rail_skim_force = false;
                    state.focus = FocusTarget::Stage(state.active_slot);
                } else {
                    state.focus_rail();
                }
                return;
            }
            KeyCode::Char('\\') => {
                state.add_split(WorkspaceMode::SplitVertical);
                return;
            }
            KeyCode::Char('-') => {
                state.add_split(WorkspaceMode::SplitHorizontal);
                return;
            }
            KeyCode::Char('a') => {
                jump_next_urgent(state);
                return;
            }
            KeyCode::Char('j') => {
                state.cycle_stream(1);
                return;
            }
            KeyCode::Char('k') => {
                state.cycle_stream(-1);
                return;
            }
            KeyCode::Char('h') => {
                move_focus_split(state, -1);
                return;
            }
            KeyCode::Char('l') => {
                move_focus_split(state, 1);
                return;
            }
            KeyCode::Char('[') | KeyCode::Char('(') => {
                adjust_rail_width(state, areas, -4);
                return;
            }
            KeyCode::Char(']') | KeyCode::Char(')') => {
                adjust_rail_width(state, areas, 4);
                return;
            }
            KeyCode::Char('{') | KeyCode::Char('<') => {
                adjust_inspector_width(state, areas, -4);
                return;
            }
            KeyCode::Char('}') | KeyCode::Char('>') => {
                adjust_inspector_width(state, areas, 4);
                return;
            }
            KeyCode::Char('0') => {
                if let Some((prefix, since)) = state.alt_num_prefix.take()
                    && since.elapsed() <= Duration::from_millis(600)
                    && state.fleet.by_number(prefix * 10).is_some()
                {
                    jump_by_number(state, prefix * 10);
                    return;
                }
                state.rail_width = None;
                state.inspector_width = None;
                state.shell_height = None;
                state.toast = Some(Toast::info("Reset pane sizes to defaults"));
                return;
            }
            KeyCode::Char(c @ '1'..='9') => {
                let d = (c as u8 - b'0') as usize;
                if let Some((prefix, since)) = state.alt_num_prefix.take()
                    && since.elapsed() <= Duration::from_millis(600)
                {
                    let combined = prefix * 10 + d;
                    if state.fleet.by_number(combined).is_some() {
                        jump_by_number(state, combined);
                        return;
                    }
                }
                jump_by_number(state, d);
                if has_two_digit_stream_with_prefix(&state.fleet, d) {
                    state.alt_num_prefix = Some((d, Instant::now()));
                } else {
                    state.alt_num_prefix = None;
                }
                return;
            }
            KeyCode::Enter => {
                if let Some(sess) = state.active_stream().and_then(|s| s.session_target()) {
                    state.raw_attach_target = Some(sess);
                    state.should_quit = true;
                }
                return;
            }
            _ => {}
        }
    }

    // 4) Mission Control Wall keys
    if state.mode == WorkspaceMode::Wall {
        handle_wall_key(key, state, workers, areas);
        return;
    }

    // 5) Inspector focus keys
    if state.focus == FocusTarget::Inspector {
        handle_inspector_key(key, state, workers, areas);
        return;
    }

    // 6) Rail focus keys
    if state.focus == FocusTarget::Rail {
        handle_rail_key(key, state, workers, areas);
        return;
    }

    // 7) Shift+PageUp / Shift+PageDown local scrollback inside embedded VT
    if key.modifiers.contains(KeyModifiers::SHIFT) {
        if key.code == KeyCode::PageUp
            && let Some(pty) = focused_pty(state, pty_pool)
        {
            pty.scroll(10);
            return;
        }
        if key.code == KeyCode::PageDown
            && let Some(pty) = focused_pty(state, pty_pool)
        {
            pty.scroll(-10);
            return;
        }
    }

    // 8) Forward directly into focused live PTY (or handle 'r' restore on parked/stopped screen)
    if let Some(pty) = focused_pty(state, pty_pool) {
        if let Some(bytes) = input_encode::encode_key(key, pty.mode()) {
            let mut companion_shell_key: Option<String> = None;
            let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
            let alt = key.modifiers.contains(KeyModifiers::ALT);
            if state.focus == FocusTarget::CompanionShell {
                let shell_key = state.active_stream_id().unwrap_or("_global").to_string();
                let is_redraw_or_scroll = matches!(key.code, KeyCode::PageUp | KeyCode::PageDown)
                    || (ctrl && !alt && matches!(key.code, KeyCode::Char('l' | 'L')));
                let is_interrupt_clear =
                    ctrl && !alt && matches!(key.code, KeyCode::Char('c' | 'C'));
                if !is_redraw_or_scroll {
                    let bypassed = state.pending_shell_stage.remove(&shell_key).is_some();
                    state.pending_shell_auto_run.remove(&shell_key);
                    if bypassed && let Some(banner) = state.active_shell_banners.get_mut(&shell_key)
                    {
                        banner.expect = None;
                        banner.on_done = false;
                        banner.close_on_done = false;
                    }
                    if key.code == KeyCode::Enter && !ctrl && !alt {
                        pty.notify_enter();
                    } else if is_interrupt_clear {
                        pty.clear_user_dirty();
                    } else {
                        pty.mark_user_input();
                    }
                }
                companion_shell_key = Some(shell_key);
            }
            // If the tmux pane is in copy-mode and the user types a non-scroll key, exit copy-mode
            // via `tmux send-keys -X cancel` (a 100% no-op if already exited — never injects stray keys).
            let is_scroll_nav = matches!(
                key.code,
                KeyCode::Up
                    | KeyCode::Down
                    | KeyCode::Left
                    | KeyCode::Right
                    | KeyCode::PageUp
                    | KeyCode::PageDown
                    | KeyCode::Home
                    | KeyCode::End
            ) && !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
            if matches!(state.focus, FocusTarget::Stage(_)) && !is_scroll_nav {
                exit_copy_mode_if_active(state);
            }
            pty.write_bytes(&bytes);
            if let Some(ref shell_key) = companion_shell_key
                && pty.watch_status().is_none()
                && !state.pending_shell_stage.contains_key(shell_key)
                && let Some(banner) = state.active_shell_banners.get_mut(shell_key)
            {
                banner.expect = None;
                banner.on_done = false;
                banner.close_on_done = false;
            }
            if matches!(state.focus, FocusTarget::Stage(_))
                && let Some(id) = state.active_stream_id().map(str::to_string)
            {
                let is_manual_interrupt = !alt
                    && matches!(
                        (key.code, ctrl),
                        (KeyCode::Esc, false) | (KeyCode::Char('c'), true)
                    );
                if is_manual_interrupt
                    && state
                        .fleet
                        .streams
                        .get(&id)
                        .is_some_and(|s| s.normalized_label() == "Working")
                {
                    state.manually_stopped.insert(id.clone(), Instant::now());
                } else if key.code == KeyCode::Enter
                    && !ctrl
                    && !alt
                    && !key.modifiers.contains(KeyModifiers::SHIFT)
                {
                    state.manually_stopped.remove(&id);
                }
                state.last_stage_input = Some((id.clone(), Instant::now()));
                state.fleet.mark_seen(&id);
                track_stage_keystroke_draft(key, &id, state);
            }
        }
    } else if key.code == KeyCode::Char('r')
        && let Some(s) = state.active_stream().cloned()
        && !s.is_open_live()
        && s.in_desk
    {
        request_restore_stream(s.id, state, workers);
    } else if key.code == KeyCode::Char('a')
        && let Some(s) = state.active_stream().cloned()
        && !s.is_open_live()
        && s.in_desk
        && state.fleet.stopped_unparked_ids().len() > 1
    {
        request_restore_all_stopped(state, workers);
    }
}

fn track_stage_keystroke_draft(key: KeyEvent, stream_id: &str, state: &mut AppState) {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    match key.code {
        // Unmodified Enter sends the prompt; Ctrl+C/U/D clears or cancels it.
        KeyCode::Enter if !shift && !alt && !ctrl => {
            state.typed_draft_streams.remove(stream_id);
            state.draft_streams.remove(stream_id);
        }
        KeyCode::Char('c' | 'u' | 'd' | 'C' | 'U' | 'D') if ctrl && !alt => {
            state.typed_draft_streams.remove(stream_id);
            state.draft_streams.remove(stream_id);
        }
        KeyCode::Char(c) if !ctrl && !alt && !c.is_whitespace() => {
            state.typed_draft_streams.insert(stream_id.to_string());
        }
        _ => {}
    }
}

fn handle_modal_key(key: KeyEvent, state: &mut AppState, workers: &Workers) {
    let Some(mut modal) = state.modal.take() else {
        return;
    };

    match &mut modal {
        ModalState::Help => {
            if matches!(
                key.code,
                KeyCode::Esc | KeyCode::Char('?') | KeyCode::Char('q') | KeyCode::Enter
            ) {
                return; // stays closed
            }
        }
        ModalState::NewStream(f) => match key.code {
            KeyCode::Esc => return,
            KeyCode::Char('N') if key.modifiers.contains(KeyModifiers::ALT) => {
                state.modal = Some(ModalState::NewProject(NewProjectForm::new()));
                return;
            }
            KeyCode::Tab | KeyCode::Down => f.field = (f.field + 1) % 6,
            KeyCode::BackTab | KeyCode::Up => f.field = (f.field + 5) % 6,
            KeyCode::Left if f.field == 2 && key.modifiers.contains(KeyModifiers::SHIFT) => {
                reorder_new_stream_agent(f, -1, state);
            }
            KeyCode::Right if f.field == 2 && key.modifiers.contains(KeyModifiers::SHIFT) => {
                reorder_new_stream_agent(f, 1, state);
            }
            KeyCode::Char('<') if f.field == 2 => reorder_new_stream_agent(f, -1, state),
            KeyCode::Char('>') if f.field == 2 => reorder_new_stream_agent(f, 1, state),
            KeyCode::Char('d') if f.field == 2 => {
                let chosen = f.selected_agent().to_string();
                let label = config::harness_display_label(&chosen);
                match config::mutate_and_save(|cfg| {
                    cfg.default_agent = Some(chosen.clone());
                    Ok(())
                }) {
                    Ok(_) => state.toast = Some(Toast::success(format!("Default agent → {label}"))),
                    Err(e) => state.toast = Some(Toast::error(e)),
                }
            }
            KeyCode::Left => match f.field {
                0 if !f.projects.is_empty() => {
                    f.project_idx = (f.project_idx + f.projects.len() - 1) % f.projects.len();
                    f.error = None;
                    f.park_holder_confirm = None;
                }
                2 if !f.agents.is_empty() => {
                    f.agent_idx = (f.agent_idx + f.agents.len() - 1) % f.agents.len();
                    f.error = None;
                    f.park_holder_confirm = None;
                }
                5 => f.open_idx = (f.open_idx + 2) % 3,
                _ => {}
            },
            KeyCode::Right => match f.field {
                0 if !f.projects.is_empty() => {
                    f.project_idx = (f.project_idx + 1) % f.projects.len();
                    f.error = None;
                    f.park_holder_confirm = None;
                }
                2 if !f.agents.is_empty() => {
                    f.agent_idx = (f.agent_idx + 1) % f.agents.len();
                    f.error = None;
                    f.park_holder_confirm = None;
                }
                5 => f.open_idx = (f.open_idx + 1) % 3,
                _ => {}
            },
            KeyCode::Char(' ') if f.field == 3 => f.worktree = !f.worktree,
            KeyCode::Backspace => match f.field {
                1 => {
                    f.name.pop();
                    f.error = None;
                    f.park_holder_confirm = None;
                }
                4 => {
                    f.prompt.pop();
                }
                _ => {}
            },
            KeyCode::Enter => match f.validate_fields(state) {
                Ok(()) => {
                    let park_first = if let Some(holder) = f.gpu_conflict(state).map(str::to_string)
                    {
                        if f.park_holder_confirm.as_deref() == Some(holder.as_str()) {
                            Some(holder)
                        } else {
                            f.park_holder_confirm = Some(holder);
                            f.error = None;
                            state.modal = Some(modal);
                            return;
                        }
                    } else {
                        None
                    };
                    let project = f.selected_project().to_string();
                    let stream = f.name.clone();
                    let agent = f.selected_agent().to_string();
                    state.toast = Some(Toast::working(match &park_first {
                        Some(h) => format!("Parking {h} & starting {project}/{stream} ({agent})…"),
                        None => format!("Starting {project}/{stream} ({agent})…"),
                    }));
                    let _ = workers.action_tx.try_send(ActionCmd::NewStream {
                        project,
                        stream,
                        agent,
                        worktree: f.worktree,
                        prompt: f.prompt.clone(),
                        open_target: f.open_target(),
                        park_first,
                    });
                    return;
                }
                Err(e) => {
                    f.error = Some(e);
                    f.park_holder_confirm = None;
                }
            },
            KeyCode::Char(c) => match f.field {
                1 => {
                    f.name.push(c);
                    f.error = None;
                    f.park_holder_confirm = None;
                }
                4 => f.prompt.push(c),
                _ => {}
            },
            _ => {}
        },
        ModalState::NewProject(f) => match key.code {
            KeyCode::Esc => return,
            KeyCode::Char('m' | 'M') if key.modifiers.contains(KeyModifiers::ALT) => {
                f.create_dir = !f.create_dir;
                f.confirm_create_dir = false;
                f.error = None;
            }
            KeyCode::Tab | KeyCode::Down => f.field = (f.field + 1) % 4,
            KeyCode::BackTab | KeyCode::Up => f.field = (f.field + 3) % 4,
            KeyCode::Left | KeyCode::Right | KeyCode::Char(' ') if f.field == 2 => {
                f.create_dir = !f.create_dir;
                f.confirm_create_dir = false;
                f.error = None;
            }
            KeyCode::Left if f.field == 3 => {
                f.runner_idx = (f.runner_idx + RUNNERS.len() - 1) % RUNNERS.len();
            }
            KeyCode::Right | KeyCode::Char(' ') if f.field == 3 => {
                f.runner_idx = (f.runner_idx + 1) % RUNNERS.len();
            }
            KeyCode::Backspace => match f.field {
                0 => {
                    f.name.pop();
                    f.error = None;
                }
                1 => {
                    f.dir.pop();
                    f.error = None;
                    if f.confirm_create_dir {
                        f.create_dir = false;
                        f.confirm_create_dir = false;
                    }
                }
                _ => {}
            },
            KeyCode::Enter => match f.validate_fields() {
                Ok(()) => {
                    if !f.dir_exists() && !f.create_dir {
                        f.create_dir = true;
                        f.confirm_create_dir = true;
                        f.error = None;
                        state.modal = Some(modal);
                        return;
                    }
                    let name = f.name.clone();
                    let dir = f.expanded_dir();
                    let runner = f.selected_runner().to_string();
                    state.toast = Some(Toast::working(format!("Registering project {name}…")));
                    let _ = workers.action_tx.try_send(ActionCmd::NewProject {
                        name,
                        dir,
                        mkdir: f.create_dir,
                        runner,
                    });
                    return;
                }
                Err(e) => f.error = Some(e),
            },
            KeyCode::Char(c)
                if !(key.modifiers.contains(KeyModifiers::ALT)
                    ^ key.modifiers.contains(KeyModifiers::CONTROL)) =>
            {
                match f.field {
                    0 => {
                        f.name.push(c);
                        f.error = None;
                    }
                    1 => {
                        f.dir.push(c);
                        f.error = None;
                        if f.confirm_create_dir {
                            f.create_dir = false;
                            f.confirm_create_dir = false;
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        },
        ModalState::RemoveProject(f) => match key.code {
            KeyCode::Esc => return,
            KeyCode::Left | KeyCode::Up | KeyCode::Char('h') | KeyCode::Char('k') => f.cycle(-1),
            KeyCode::Right | KeyCode::Down | KeyCode::Char('l') | KeyCode::Char('j') => f.cycle(1),
            KeyCode::Enter | KeyCode::Char('d') => {
                if let Some((name, _)) = f.selected()
                    && f.blocking_streams(state).is_empty()
                {
                    let name = name.to_string();
                    if workers
                        .action_tx
                        .try_send(ActionCmd::RemoveProject { name: name.clone() })
                        .is_ok()
                    {
                        state.toast = Some(Toast::working(format!("Removing project {name}…")));
                        return;
                    }
                    state.toast = Some(Toast::error("Action queue busy — try again"));
                }
            }
            _ => {}
        },
        ModalState::ResumeChat(f) => match key.code {
            KeyCode::Esc => return,
            KeyCode::Tab => f.field = (f.field + 1) % 3,
            KeyCode::BackTab => f.field = (f.field + 2) % 3,
            KeyCode::Down => {
                let len = f.filtered_chats().len();
                if len > 0 {
                    f.cursor = (f.cursor + 1).min(len - 1);
                    f.sync_selection(false);
                    f.error = None;
                }
            }
            KeyCode::Up => {
                if f.cursor > 0 {
                    f.cursor -= 1;
                    f.sync_selection(false);
                    f.error = None;
                }
            }
            KeyCode::Left => match f.field {
                0 if !f.projects.is_empty() => {
                    f.project_idx = (f.project_idx + f.projects.len() - 1) % f.projects.len();
                    f.cursor = 0;
                    f.scroll = 0;
                    f.sync_selection(false);
                    f.error = None;
                }
                2 if !f.agent_choices.is_empty() => {
                    f.agent_idx = (f.agent_idx + f.agent_choices.len() - 1) % f.agent_choices.len();
                    f.error = None;
                    f.park_holder_confirm = None;
                }
                _ => {}
            },
            KeyCode::Right => match f.field {
                0 if !f.projects.is_empty() => {
                    f.project_idx = (f.project_idx + 1) % f.projects.len();
                    f.cursor = 0;
                    f.scroll = 0;
                    f.sync_selection(false);
                    f.error = None;
                }
                2 if !f.agent_choices.is_empty() => {
                    f.agent_idx = (f.agent_idx + 1) % f.agent_choices.len();
                    f.error = None;
                    f.park_holder_confirm = None;
                }
                _ => {}
            },
            KeyCode::Backspace => match f.field {
                0 => {
                    f.query.pop();
                    f.cursor = 0;
                    f.scroll = 0;
                    f.sync_selection(false);
                    f.error = None;
                }
                1 => {
                    f.stream_name.pop();
                    f.custom_name_edited = true;
                    f.error = None;
                }
                _ => {}
            },
            KeyCode::Enter => match f.validate() {
                Ok((chat, project, stream, agent)) => {
                    let park_first = if let Some(holder) = f.gpu_conflict(state).map(str::to_string)
                    {
                        if f.park_holder_confirm.as_deref() == Some(holder.as_str()) {
                            Some(holder)
                        } else {
                            f.park_holder_confirm = Some(holder);
                            f.error = None;
                            state.modal = Some(modal);
                            return;
                        }
                    } else {
                        None
                    };
                    state.toast = Some(Toast::working(match &park_first {
                        Some(h) => {
                            format!("Parking {h} & resuming {project}/{stream} ({agent})…")
                        }
                        None => format!("Resuming {project}/{stream} ({agent})…"),
                    }));
                    let _ = workers.action_tx.try_send(ActionCmd::AdoptChat {
                        session_id: chat.id,
                        project,
                        stream,
                        agent,
                        dir: if chat.dir.is_empty() {
                            None
                        } else {
                            Some(chat.dir)
                        },
                        park_first,
                    });
                    return;
                }
                Err(e) => {
                    f.error = Some(e);
                    f.park_holder_confirm = None;
                }
            },
            KeyCode::Char(c) => match f.field {
                0 => {
                    f.query.push(c);
                    f.cursor = 0;
                    f.scroll = 0;
                    f.sync_selection(false);
                    f.error = None;
                }
                1 => {
                    f.stream_name.push(c);
                    f.custom_name_edited = true;
                    f.error = None;
                }
                _ => {}
            },
            _ => {}
        },
        ModalState::Usage => match key.code {
            KeyCode::Esc | KeyCode::Char('q') => return,
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::ALT) => return,
            KeyCode::Char('r') => {
                state.toast = Some(Toast::working("Probing live harness consumption…"));
                let _ = workers.action_tx.try_send(ActionCmd::RefreshUsage {
                    force_refresh: true,
                });
            }
            KeyCode::Char('s') => {
                open_switch_modal(state);
                return;
            }
            KeyCode::Char('f') => {
                open_fork_modal(state);
                return;
            }
            _ => {}
        },
        ModalState::Settings(f) => match handle_settings_key(key, f, state) {
            SettingsOutcome::Keep => {}
            SettingsOutcome::Close => return,
            SettingsOutcome::OpenNewProject => {
                state.modal = Some(ModalState::NewProject(NewProjectForm::new()));
                return;
            }
        },
        ModalState::Rename(f) => match key.code {
            KeyCode::Esc => return,
            KeyCode::Backspace => {
                f.new_name.pop();
                f.error = None;
            }
            KeyCode::Enter => match f.validate(state) {
                Ok(()) => {
                    state.toast = Some(Toast::working(format!(
                        "Renaming {} → {}/{}…",
                        f.old_id, f.project, f.new_name
                    )));
                    let _ = workers.action_tx.try_send(ActionCmd::RenameStream {
                        old_id: f.old_id.clone(),
                        new_name: f.new_name.clone(),
                    });
                    return;
                }
                Err(e) => f.error = Some(e),
            },
            KeyCode::Char(c) => {
                f.new_name.push(c);
                f.error = None;
            }
            _ => {}
        },
        ModalState::Close(c) => match key.code {
            KeyCode::Esc => return,
            KeyCode::Char('p') if c.in_desk && c.is_live => {
                let was_viewing = state.active_stream_id() == Some(c.stream_id.as_str())
                    || state.focus == FocusTarget::Rail;
                state
                    .manually_stopped
                    .insert(c.stream_id.clone(), Instant::now());
                state.toast = Some(Toast::working(format!("Parking {}…", c.stream_id)));
                let _ = workers
                    .action_tx
                    .try_send(ActionCmd::ParkStream(c.stream_id.clone()));
                if was_viewing {
                    state.focus_rail_after_close(&c.stream_id);
                }
                return;
            }
            KeyCode::Char('d') if c.in_desk => {
                let was_viewing = state.active_stream_id() == Some(c.stream_id.as_str())
                    || state.focus == FocusTarget::Rail;
                state
                    .manually_stopped
                    .insert(c.stream_id.clone(), Instant::now());
                state.toast = Some(Toast::working(format!("Removing {}…", c.stream_id)));
                // Always pass `--park`: a Stopped ("agent exited") stream still has its open tmux
                // shell session, and `--park` is a safe no-op if no tmux session exists.
                let _ = workers.action_tx.try_send(ActionCmd::RemoveStream {
                    id: c.stream_id.clone(),
                    park: true,
                });
                if was_viewing {
                    state.focus_rail_after_close(&c.stream_id);
                }
                return;
            }
            KeyCode::Char('r') if c.in_desk && !c.is_live => {
                if state.restoring_streams.contains(&c.stream_id) {
                    state.toast = Some(Toast::info(format!("Already restoring {}…", c.stream_id)));
                    return;
                }
                let open_target =
                    if state.focus == FocusTarget::Rail || state.mode == WorkspaceMode::Wall {
                        OpenTarget::Background
                    } else {
                        OpenTarget::Focus
                    };
                if workers
                    .action_tx
                    .try_send(ActionCmd::RestoreStream {
                        id: c.stream_id.clone(),
                        park_first: c.gpu_conflict.clone(),
                        open_target,
                    })
                    .is_ok()
                {
                    state.restoring_streams.insert(c.stream_id.clone());
                    state.toast = Some(Toast::working(match &c.gpu_conflict {
                        Some(h) => format!("Parking {h} & restoring {}…", c.stream_id),
                        None => format!("Restoring {}…", c.stream_id),
                    }));
                } else {
                    state.toast =
                        Some(Toast::error("Action queue is busy — try again in a moment"));
                }
                return;
            }
            KeyCode::Char('e') if !c.in_desk => {
                let was_viewing = state.active_stream_id() == Some(c.stream_id.as_str())
                    || state.focus == FocusTarget::Rail;
                state
                    .manually_stopped
                    .insert(c.stream_id.clone(), Instant::now());
                state.toast = Some(Toast::working(format!("Ending {}…", c.heading)));
                let _ = workers.action_tx.try_send(ActionCmd::EndOutsideTab {
                    session_id: c.stream_id.clone(),
                    now: c.is_busy,
                });
                if was_viewing {
                    state.focus_rail_after_close(&c.stream_id);
                }
                return;
            }
            KeyCode::Char('m') if !c.in_desk => {
                if let Some(s) = state.fleet.streams.get(&c.stream_id).cloned() {
                    state.modal = Some(ModalState::MoveTab(MoveTabForm::from_stream(state, &s)));
                }
                return;
            }
            _ => {}
        },
        ModalState::MoveTab(f) => match key.code {
            KeyCode::Esc => return,
            KeyCode::Tab | KeyCode::Up | KeyCode::Down => f.field = 1 - f.field,
            KeyCode::Left if f.field == 0 && !f.projects.is_empty() => {
                f.project_idx = (f.project_idx + f.projects.len() - 1) % f.projects.len();
                f.confirm_force = false;
                f.park_holder_confirm = None;
            }
            KeyCode::Right if f.field == 0 && !f.projects.is_empty() => {
                f.project_idx = (f.project_idx + 1) % f.projects.len();
                f.confirm_force = false;
                f.park_holder_confirm = None;
            }
            KeyCode::Backspace if f.field == 1 => {
                f.name.pop();
                f.confirm_force = false;
                f.park_holder_confirm = None;
            }
            KeyCode::Char(c) if f.field == 1 => {
                f.name.push(c);
                f.confirm_force = false;
                f.park_holder_confirm = None;
            }
            KeyCode::Enter => {
                let proj = f.selected_project().to_string();
                if !proj.is_empty() {
                    let conflict = f.gpu_conflict(state).map(str::to_string);
                    let needs_gpu_confirm = conflict.is_some()
                        && f.park_holder_confirm.as_deref() != conflict.as_deref();
                    let needs_busy_confirm = f.is_busy && !f.confirm_force;
                    if needs_gpu_confirm || needs_busy_confirm {
                        f.park_holder_confirm = conflict;
                        f.confirm_force = f.is_busy;
                    } else {
                        let park_first = conflict;
                        let now = f.is_busy;
                        let toast_msg = match &park_first {
                            Some(h) => format!("Parking {h} & moving {} into {proj}…", f.heading),
                            None => format!("Moving {} into {proj}…", f.heading),
                        };
                        if workers
                            .action_tx
                            .try_send(ActionCmd::MoveOutsideTab {
                                session_id: f.session_id.clone(),
                                project: proj,
                                name: if f.name.trim().is_empty() {
                                    None
                                } else {
                                    Some(f.name.trim().to_string())
                                },
                                now,
                                park_first,
                            })
                            .is_ok()
                        {
                            state.toast = Some(Toast::working(toast_msg));
                        } else {
                            state.toast = Some(Toast::error("Action queue busy — try again"));
                        }
                        return;
                    }
                }
            }
            _ => {}
        },
        ModalState::SwitchHarness(f) => {
            if key.modifiers.contains(KeyModifiers::CONTROL)
                && matches!(key.code, KeyCode::Char('f'))
            {
                f.toggle_fork_mode(state);
                state.modal = Some(modal);
                return;
            }
            if f.fork {
                match key.code {
                    KeyCode::Esc => return,
                    KeyCode::Tab | KeyCode::Down => f.field = (f.field + 1) % 5,
                    KeyCode::BackTab | KeyCode::Up => f.field = (f.field + 4) % 5,
                    KeyCode::Left if f.field == 0 => f.cycle_target(state, -1),
                    KeyCode::Right if f.field == 0 => f.cycle_target(state, 1),
                    KeyCode::Char(' ') if f.field == 3 => f.fork_worktree = !f.fork_worktree,
                    KeyCode::Char(' ') if f.field == 4 => {
                        f.wait_only = !f.wait_only;
                        f.fork_wait_edited = true;
                    }
                    KeyCode::Backspace if f.field == 1 => {
                        f.fork_name.pop();
                        f.fork_name_edited = true;
                        f.error = None;
                    }
                    KeyCode::Char(c) if f.field == 1 => {
                        f.fork_name.push(c);
                        f.fork_name_edited = true;
                        f.error = None;
                    }
                    KeyCode::Backspace if f.field == 2 => {
                        f.note.pop();
                        f.sync_fork_wait_for_note();
                    }
                    KeyCode::Char(c) if f.field == 2 => {
                        f.note.push(c);
                        f.sync_fork_wait_for_note();
                    }
                    KeyCode::Enter => {
                        let name = match f.validate_fork(state) {
                            Ok(n) => n,
                            Err(err) => {
                                f.error = Some(err);
                                state.modal = Some(modal);
                                return;
                            }
                        };
                        let park_first =
                            if let Some(holder) = f.gpu_conflict(state).map(str::to_string) {
                                if f.park_holder_confirm.as_deref() == Some(holder.as_str()) {
                                    Some(holder)
                                } else {
                                    f.park_holder_confirm = Some(holder);
                                    f.error = None;
                                    state.modal = Some(modal);
                                    return;
                                }
                            } else {
                                None
                            };
                        let to = f.selected_target().to_string();
                        state.toast = Some(Toast::working(match &park_first {
                            Some(h) => format!(
                                "Parking {h} & forking {} → {}/{name} ({to})…",
                                f.stream_id, f.project
                            ),
                            None => {
                                format!("Forking {} → {}/{name} ({to})…", f.stream_id, f.project)
                            }
                        }));
                        let _ = workers.action_tx.try_send(ActionCmd::ForkStream {
                            id: f.stream_id.clone(),
                            project: f.project.clone(),
                            to,
                            name,
                            note: f.note.clone(),
                            worktree: f.fork_worktree,
                            wait: Some(f.wait_only),
                            park_first,
                        });
                        return;
                    }
                    _ => {}
                }
            } else {
                match key.code {
                    KeyCode::Esc => return,
                    KeyCode::Tab | KeyCode::Down => f.field = (f.field + 1) % 4,
                    KeyCode::BackTab | KeyCode::Up => f.field = (f.field + 3) % 4,
                    KeyCode::Left if f.field == 0 => f.cycle_target(state, -1),
                    KeyCode::Right if f.field == 0 => f.cycle_target(state, 1),
                    KeyCode::Char(' ') if f.field == 2 => f.now = !f.now,
                    KeyCode::Char(' ') if f.field == 3 => f.wait_only = !f.wait_only,
                    KeyCode::Backspace if f.field == 1 => {
                        f.note.pop();
                    }
                    KeyCode::Char(c) if f.field == 1 => f.note.push(c),
                    KeyCode::Enter => {
                        let park_first =
                            if let Some(holder) = f.gpu_conflict(state).map(str::to_string) {
                                if f.park_holder_confirm.as_deref() == Some(holder.as_str()) {
                                    Some(holder)
                                } else {
                                    f.park_holder_confirm = Some(holder);
                                    f.error = None;
                                    state.modal = Some(modal);
                                    return;
                                }
                            } else {
                                None
                            };
                        if f.mid_turn && !f.now {
                            f.now = true;
                            f.error = Some(
                                "Mid-turn: Enter again interrupts it and switches · Esc cancels"
                                    .into(),
                            );
                            state.modal = Some(modal);
                            return;
                        }
                        let to = f.selected_target().to_string();
                        state.toast = Some(Toast::working(match &park_first {
                            Some(h) => format!("Parking {h} & switching {} → {to}…", f.stream_id),
                            None => format!("Switching {} → {to}…", f.stream_id),
                        }));
                        let _ = workers.action_tx.try_send(ActionCmd::SwitchHarness {
                            id: f.stream_id.clone(),
                            to,
                            note: f.note.clone(),
                            now: f.now,
                            wait: Some(f.wait_only),
                            park_first,
                        });
                        return;
                    }
                    _ => {}
                }
            }
        }
        ModalState::Directive(f) => match key.code {
            KeyCode::Esc => return,
            KeyCode::Tab | KeyCode::Down => f.field = (f.field + 1) % 3,
            KeyCode::BackTab | KeyCode::Up => f.field = (f.field + 2) % 3,
            KeyCode::Left if f.field == 0 => f.cycle_scope(-1),
            KeyCode::Right if f.field == 0 => f.cycle_scope(1),
            KeyCode::Char(' ') | KeyCode::Left | KeyCode::Right if f.field == 1 => {
                f.immediate = !f.immediate;
            }
            KeyCode::Backspace if f.field == 2 => {
                f.text.pop();
            }
            KeyCode::Char(c) if f.field == 2 => f.text.push(c),
            KeyCode::Enter => {
                let text = f.text.trim().to_string();
                let targets = f.target_streams(state);
                if !text.is_empty() && !targets.is_empty() {
                    let to = f.scope_label();
                    state.toast = Some(Toast::working(format!("Sending directive → {to}…")));
                    if state.fleet.desk_connected {
                        let _ = workers.action_tx.try_send(ActionCmd::SendDirective {
                            text,
                            streams: targets,
                            mode: if f.immediate { "now" } else { "next_pause" }.into(),
                            to,
                        });
                    } else {
                        let _ = workers.action_tx.try_send(ActionCmd::SendText {
                            target: f.desk_send_target(),
                            text,
                            interrupt: f.immediate,
                        });
                    }
                    return;
                }
            }
            _ => {}
        },
        ModalState::DirectiveQueue(f) => {
            let len = state.fleet.queued_directives.len();
            match key.code {
                KeyCode::Esc | KeyCode::Char('q') => return,
                KeyCode::Char('G') if key.modifiers.contains(KeyModifiers::ALT) => return,
                KeyCode::Up | KeyCode::Char('k') => f.move_selection(-1, len),
                KeyCode::Down | KeyCode::Char('j') => f.move_selection(1, len),
                KeyCode::PageDown | KeyCode::Char('J') => {
                    f.detail_scroll = f.detail_scroll.saturating_add(4);
                }
                KeyCode::PageUp | KeyCode::Char('K') => {
                    f.detail_scroll = f.detail_scroll.saturating_sub(4);
                }
                KeyCode::Char('n') | KeyCode::Char('g') => {
                    state.modal = Some(ModalState::Directive(DirectiveForm::for_state(state)));
                    return;
                }
                KeyCode::Enter => {
                    if let Some(q) = state
                        .fleet
                        .queued_directives
                        .get(f.clamped_selected(len))
                        .cloned()
                    {
                        select_stream_from_picker(state, &q.stream_id);
                        return;
                    }
                }
                KeyCode::Char('x') | KeyCode::Char('X') | KeyCode::Delete => {
                    cancel_selected_queued_directive(f, state, workers);
                }
                _ => {}
            }
        }
        ModalState::SwitchProposal(f) => match key.code {
            KeyCode::Esc => return,
            KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => f.move_selection(-1),
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => f.move_selection(1),
            KeyCode::Char(c @ '1'..='9') => {
                let idx = c as usize - '1' as usize;
                if idx < f.choices().len() {
                    f.selected = idx;
                    submit_switch_choice(state, workers, f);
                    return;
                }
            }
            KeyCode::Char('d') => {
                f.selected = f.choices().len() - 1;
                submit_switch_choice(state, workers, f);
                return;
            }
            KeyCode::Enter => {
                submit_switch_choice(state, workers, f);
                return;
            }
            _ => {}
        },
        ModalState::ConfirmReload { stream_id, .. } => match key.code {
            KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => return,
            KeyCode::Enter | KeyCode::Char('y') | KeyCode::Char('Y') => {
                let id = stream_id.clone();
                if state.restoring_streams.insert(id.clone()) {
                    state.manually_stopped.insert(id.clone(), Instant::now());
                    state.toast = Some(Toast::info(format!("Reloading {id}…")));
                    let _ = workers
                        .action_tx
                        .send(ActionCmd::ReloadStream { id, force: true });
                }
                return;
            }
            _ => {}
        },
        ModalState::Palette(p) => {
            let items = p.filtered_items(state);
            match key.code {
                KeyCode::Esc => return,
                KeyCode::Down if !items.is_empty() => {
                    p.cursor = (p.cursor + 1).min(items.len() - 1);
                }
                KeyCode::Up => {
                    p.cursor = p.cursor.saturating_sub(1);
                }
                KeyCode::Backspace => {
                    p.query.pop();
                    p.cursor = 0;
                }
                KeyCode::Char(c) => {
                    p.query.push(c);
                    p.cursor = 0;
                }
                KeyCode::Enter => {
                    if let Some(chosen) = items.get(p.cursor.min(items.len().saturating_sub(1))) {
                        execute_palette_action(chosen.action.clone(), state, workers);
                    }
                    return;
                }
                _ => {}
            }
        }
    }

    state.modal = Some(modal);
}

fn execute_palette_action(action: PaletteAction, state: &mut AppState, workers: &Workers) {
    match action {
        PaletteAction::OpenStream(id) => state.open_stream(&id),
        PaletteAction::NewStream => {
            state.modal = Some(new_stream_dialog(state));
        }
        PaletteAction::NewProject => {
            state.modal = Some(ModalState::NewProject(NewProjectForm::new()));
        }
        PaletteAction::RemoveProject => {
            open_remove_project_modal(state, None);
        }
        PaletteAction::ResumeChat => open_resume_chat_modal(state, workers, None),
        PaletteAction::ShowUsage => open_usage_modal(state, workers),
        PaletteAction::ShowSettings => {
            state.modal = Some(ModalState::Settings(SettingsForm::for_state(state)));
        }
        PaletteAction::RenameStream => open_rename_modal(state),
        PaletteAction::CloseStream => open_close_modal(state),
        PaletteAction::RestoreStream => {
            if let Some(s) = target_stream_for_action(state) {
                request_restore_stream(s.id, state, workers);
            }
        }
        PaletteAction::ReloadStream => request_reload_stream(state, workers),
        PaletteAction::RestoreAllStopped => request_restore_all_stopped(state, workers),
        PaletteAction::ParkInactive => request_park_inactive(state, workers),
        PaletteAction::ActivateAllParked => request_activate_all_parked(state, workers),
        PaletteAction::ResumeInterrupted => request_resume_interrupted(state, workers),
        PaletteAction::ClearInterrupted => {
            let rs = persist::clear_interrupted(None);
            state.fleet.interrupted_streams = rs.interrupted;
            state.toast = Some(Toast::info("Cleared crash-interrupted markers"));
        }
        PaletteAction::SwitchHarness => open_switch_modal(state),
        PaletteAction::ForkStream => open_fork_modal(state),
        PaletteAction::BroadcastDirective => {
            state.modal = Some(ModalState::Directive(DirectiveForm::for_state(state)));
        }
        PaletteAction::ShowDirectiveQueue => {
            open_directive_queue_modal(state, None);
        }
        PaletteAction::ToggleWall => toggle_wall(state),
        PaletteAction::SplitVertical => state.add_split(WorkspaceMode::SplitVertical),
        PaletteAction::SplitHorizontal => state.add_split(WorkspaceMode::SplitHorizontal),
        PaletteAction::ToggleGitDiff => {
            state.show_inspector = true;
            state.inspector_tab = InspectorTab::GitDiff;
            state.focus = FocusTarget::Inspector;
            if let Some(dir) = state.active_stream().and_then(|s| s.dir.as_deref()) {
                let _ = workers.git_tx.try_send(GitQuery {
                    dir: dir.to_string(),
                    force: true,
                });
            }
        }
        PaletteAction::ToggleShell => toggle_shell(state),
        PaletteAction::ClearPrompt => {
            state.pending_clear_prompt_trigger = true;
        }
        PaletteAction::PullMobileScreenshot => {
            request_pull_mobile_screenshot(state, workers);
        }
        PaletteAction::ToggleVoice => {
            state.pending_voice_toggle = true;
        }
        PaletteAction::ToggleSound => {
            state.sound_muted = !state.sound_muted;
            if state.sound_muted {
                state.toast = Some(Toast::info("Notification bell muted"));
            } else {
                state.pending_bell = Some(BellKind::Done);
                state.toast = Some(Toast::info("Notification bell enabled (sonar)"));
            }
        }
        PaletteAction::ToggleZen => state.toggle_zen(),
        PaletteAction::NextUrgent => jump_next_urgent(state),
        PaletteAction::RawTmux => {
            if let Some(sess) = state.active_stream().and_then(|s| s.session_target()) {
                state.raw_attach_target = Some(sess);
                state.should_quit = true;
            }
        }
        PaletteAction::ShowHelp => state.modal = Some(ModalState::Help),
        PaletteAction::Quit => state.should_quit = true,
    }
}

fn handle_wall_key(
    key: KeyEvent,
    state: &mut AppState,
    workers: &Workers,
    areas: Option<&ShellAreas>,
) {
    let matching: Vec<String> = state
        .fleet
        .ranked_streams(
            &state.wall_filter_text,
            state.wall_active_only,
            state.wall_project.as_deref(),
        )
        .into_iter()
        .map(|s| s.id.clone())
        .collect();
    let total = matching.len();

    if let Some(buf) = &mut state.wall_quick_send {
        match key.code {
            KeyCode::Esc => state.wall_quick_send = None,
            KeyCode::Backspace => {
                buf.pop();
            }
            KeyCode::Enter => {
                let text = buf.trim().to_string();
                state.wall_quick_send = None;
                if !text.is_empty()
                    && let Some(target_id) = matching.get(state.wall_cursor).cloned()
                {
                    state.toast = Some(Toast::working(format!("Sending to {target_id}…")));
                    let _ = workers.action_tx.try_send(ActionCmd::SendText {
                        target: target_id,
                        text,
                        interrupt: false,
                    });
                }
            }
            KeyCode::Char(c) => buf.push(c),
            _ => {}
        }
        return;
    }

    if state.wall_filtering {
        match key.code {
            KeyCode::Esc => {
                state.wall_filter_text.clear();
                state.wall_filtering = false;
                state.wall_cursor = 0;
            }
            KeyCode::Enter => state.wall_filtering = false,
            KeyCode::Backspace => {
                state.wall_filter_text.pop();
                state.wall_cursor = 0;
            }
            KeyCode::Char(c) => {
                state.wall_filter_text.push(c);
                state.wall_cursor = 0;
            }
            _ => {}
        }
        return;
    }

    let (cols, rows) = areas
        .and_then(|a| a.wall_area)
        .map(|w| {
            let (c, r, _) = wall_grid(w, state.wall_cols);
            (c, r)
        })
        .unwrap_or((3, 2));
    let per_page = (cols * rows).max(1);

    match key.code {
        KeyCode::Esc => {
            if !state.wall_filter_text.is_empty() {
                state.wall_filter_text.clear();
                state.wall_cursor = 0;
            } else {
                state.mode = WorkspaceMode::Focus;
                state.focus = FocusTarget::Stage(state.active_slot);
            }
        }
        KeyCode::Char('/') => state.wall_filtering = true,
        KeyCode::Char('?') => state.modal = Some(ModalState::Help),
        KeyCode::Char('n') => {
            let proj = matching
                .get(state.wall_cursor)
                .and_then(|id| state.fleet.streams.get(id))
                .map(|s| s.project.clone());
            state.modal = Some(ModalState::NewStream(NewStreamForm::for_state(
                state,
                proj.as_deref(),
            )));
        }
        KeyCode::Char('P') => {
            state.modal = Some(ModalState::NewProject(NewProjectForm::new()));
        }
        KeyCode::Char('o') => {
            let proj = matching
                .get(state.wall_cursor)
                .and_then(|id| state.fleet.streams.get(id))
                .map(|s| s.project.clone());
            open_resume_chat_modal(state, workers, proj.as_deref());
        }
        KeyCode::Char('R') => open_rename_modal(state),
        KeyCode::Char('x') => open_close_modal(state),
        KeyCode::Char(']') => {
            let next = state.wall_cols.unwrap_or(cols).saturating_add(1).min(4);
            state.wall_cols = Some(next);
        }
        KeyCode::Char('[') => {
            let next = state.wall_cols.unwrap_or(cols).saturating_sub(1).max(1);
            state.wall_cols = Some(next);
        }
        KeyCode::Char('f') => cycle_wall_filter(state),
        KeyCode::Right | KeyCode::Char('l') if total > 0 => {
            state.wall_cursor = (state.wall_cursor + 1).min(total - 1);
        }
        KeyCode::Left | KeyCode::Char('h') if total > 0 => {
            state.wall_cursor = state.wall_cursor.saturating_sub(1);
        }
        KeyCode::Down | KeyCode::Char('j') if total > 0 => {
            state.wall_cursor = (state.wall_cursor + cols).min(total - 1);
        }
        KeyCode::Up | KeyCode::Char('k') if total > 0 => {
            state.wall_cursor = state.wall_cursor.saturating_sub(cols);
        }
        KeyCode::PageDown if total > 0 => {
            state.wall_cursor = (state.wall_cursor + per_page).min(total - 1);
        }
        KeyCode::PageUp if total > 0 => {
            state.wall_cursor = state.wall_cursor.saturating_sub(per_page);
        }
        KeyCode::Enter => {
            if let Some(id) = matching.get(state.wall_cursor).cloned() {
                if state.popup_mode
                    && let Some(sess) = state
                        .fleet
                        .streams
                        .get(&id)
                        .and_then(|s| s.session_target())
                {
                    state.raw_attach_target = Some(sess);
                    state.should_quit = true;
                } else {
                    state.open_stream(&id);
                }
            }
        }
        KeyCode::Char('s') => {
            if let Some(id) = matching.get(state.wall_cursor).cloned() {
                state.add_split(WorkspaceMode::SplitVertical);
                state.open_stream(&id);
            }
        }
        KeyCode::Char('m') => {
            if let Some(id) = matching.get(state.wall_cursor)
                && state
                    .fleet
                    .streams
                    .get(id)
                    .is_some_and(|s| s.is_open_live() && s.steerable)
            {
                state.wall_quick_send = Some(String::new());
            }
        }
        KeyCode::Char('r') => {
            if let Some(id) = matching.get(state.wall_cursor).cloned() {
                request_restore_stream(id, state, workers);
            }
        }
        KeyCode::Char('A') => {
            request_restore_all_stopped(state, workers);
        }
        _ => {}
    }
}

fn cycle_wall_filter(state: &mut AppState) {
    state.wall_cursor = 0;
    if !state.wall_active_only && state.wall_project.is_none() {
        state.wall_active_only = true;
        return;
    }
    if state.wall_active_only {
        state.wall_active_only = false;
        state.wall_project = state.fleet.projects.first().map(|p| p.name.clone());
        return;
    }
    if let Some(cur) = &state.wall_project {
        let pos = state.fleet.projects.iter().position(|p| &p.name == cur);
        state.wall_project = pos
            .and_then(|i| state.fleet.projects.get(i + 1))
            .map(|p| p.name.clone());
    }
}

fn handle_inspector_key(
    key: KeyEvent,
    state: &mut AppState,
    workers: &Workers,
    areas: Option<&ShellAreas>,
) {
    match key.code {
        KeyCode::Esc => {
            state.focus = FocusTarget::Stage(state.active_slot);
        }
        KeyCode::Char('<') => adjust_inspector_width(state, areas, -4),
        KeyCode::Char('>') => adjust_inspector_width(state, areas, 4),
        KeyCode::Tab => {
            state.inspector_tab = match state.inspector_tab {
                InspectorTab::Overview => InspectorTab::GitDiff,
                InspectorTab::GitDiff => InspectorTab::Overview,
            };
            state.inspector_scroll = 0;
        }
        KeyCode::Down | KeyCode::Char('j') => {
            state.inspector_scroll = state.inspector_scroll.saturating_add(1);
        }
        KeyCode::Up | KeyCode::Char('k') => {
            state.inspector_scroll = state.inspector_scroll.saturating_sub(1);
        }
        KeyCode::PageDown => {
            state.inspector_scroll = state.inspector_scroll.saturating_add(10);
        }
        KeyCode::PageUp => {
            state.inspector_scroll = state.inspector_scroll.saturating_sub(10);
        }
        KeyCode::Char('g') => {
            if let Some(dir) = state.active_stream().and_then(|s| s.dir.as_deref()) {
                let _ = workers.git_tx.try_send(GitQuery {
                    dir: dir.to_string(),
                    force: true,
                });
                state.toast = Some(Toast::info("Refreshing git status…"));
            }
        }
        KeyCode::Char(c @ '1'..='9') if state.inspector_tab == InspectorTab::Overview => {
            let idx = (c as u8 - b'1') as usize;
            if let Some(stream_id) = state.active_stream_id().map(str::to_string)
                && let Some(req) = state.fleet.request_for_stream(&stream_id).cloned()
                && req.questions.len() == 1
                && let Some(q) = req.questions.first()
                && let Some(opt) = q.options.get(idx)
            {
                let mut answers = HashMap::new();
                answers.insert(q.question.clone(), opt.label.clone());
                state.toast = Some(Toast::working(format!(
                    "Answering {stream_id}: {}…",
                    opt.label
                )));
                let _ = workers.action_tx.try_send(ActionCmd::AnswerRequest {
                    req_id: req.id,
                    stream_id,
                    answers,
                });
            }
        }
        KeyCode::Char('x') if state.inspector_tab == InspectorTab::Overview => {
            if let Some(stream_id) = state.active_stream_id().map(str::to_string)
                && let Some(req) = state.fleet.request_for_stream(&stream_id).cloned()
            {
                state.fleet.requests.remove(&req.id);
                state.toast = Some(Toast::working(format!(
                    "Dismissing question for {stream_id}…"
                )));
                let _ = workers.action_tx.try_send(ActionCmd::DismissRequest {
                    req_id: req.id,
                    stream_id,
                });
            }
        }
        KeyCode::Char('X') if state.inspector_tab == InspectorTab::Overview => {
            if let Some(stream_id) = state.active_stream_id().map(str::to_string)
                && let Some(q) = state.fleet.queued_directive_for_stream(&stream_id).cloned()
            {
                state.toast = Some(Toast::working(format!(
                    "Cancelling queued directive for {stream_id}…"
                )));
                let _ = workers.action_tx.try_send(ActionCmd::CancelDirective {
                    id: q.id,
                    stream_id,
                });
            }
        }
        _ => {}
    }
}

fn select_stream_from_picker(state: &mut AppState, id: &str) {
    state.pending_tap_cursor = None;
    if state.popup_mode
        && let Some(sess) = state.fleet.streams.get(id).and_then(|s| s.session_target())
    {
        state.raw_attach_target = Some(sess);
        state.should_quit = true;
    } else {
        state.open_stream(id);
    }
}

fn reorder_new_stream_agent(f: &mut NewStreamForm, delta: isize, state: &mut AppState) {
    if f.agents.len() < 2 {
        return;
    }
    let idx = f.agent_idx.min(f.agents.len() - 1);
    let next = idx as isize + delta;
    if next < 0 || next as usize >= f.agents.len() {
        return;
    }
    let next_idx = next as usize;
    f.agents.swap(idx, next_idx);
    f.agent_idx = next_idx;
    let new_order = f.agents.clone();
    let label = config::harness_display_label(f.selected_agent());
    match config::mutate_and_save(|cfg| {
        cfg.agent_order = new_order.clone();
        Ok(())
    }) {
        Ok(_) => {
            let dir = if delta < 0 { "earlier" } else { "later" };
            state.toast = Some(Toast::success(format!(
                "{label} moved {dir} in agent order"
            )));
        }
        Err(e) => state.toast = Some(Toast::error(e)),
    }
}

fn handle_rail_key(
    key: KeyEvent,
    state: &mut AppState,
    workers: &Workers,
    areas: Option<&ShellAreas>,
) {
    if state.filtering_rail {
        match key.code {
            KeyCode::Esc => {
                state.rail_filter.clear();
                state.filtering_rail = false;
                let active = state.active_stream_id().map(str::to_string);
                state.sync_rail_cursor_to(active.as_deref());
            }
            KeyCode::Enter => {
                state.filtering_rail = false;
                if state.rail_stream_id_at(state.rail_cursor).is_none() {
                    state.sync_rail_cursor_to(None);
                }
            }
            KeyCode::Backspace => {
                state.rail_filter.pop();
                state.sync_rail_cursor_to(None);
            }
            KeyCode::Char(c) => {
                state.rail_filter.push(c);
                state.sync_rail_cursor_to(None);
            }
            _ => {}
        }
        return;
    }

    let rows = state
        .fleet
        .rail_rows(&state.rail_filter, &state.collapsed_projects);
    match key.code {
        KeyCode::Esc => {
            if !state.rail_filter.is_empty() {
                state.rail_filter.clear();
                let active = state.active_stream_id().map(str::to_string);
                state.sync_rail_cursor_to(active.as_deref());
            } else {
                state.rail_skim_force = false;
                state.focus = FocusTarget::Stage(state.active_slot);
            }
        }
        KeyCode::Char('/') => state.filtering_rail = true,
        KeyCode::Char('?') => state.modal = Some(ModalState::Help),
        KeyCode::Char('n') => {
            let proj = match rows.get(state.rail_cursor) {
                Some(RailRow::ProjectHeader { name, .. }) => Some(name.clone()),
                Some(RailRow::Stream(id) | RailRow::AttentionStream(id)) => {
                    state.fleet.streams.get(id).map(|s| s.project.clone())
                }
                _ => None,
            };
            state.modal = Some(ModalState::NewStream(NewStreamForm::for_state(
                state,
                proj.as_deref(),
            )));
        }
        KeyCode::Char('P') => {
            state.modal = Some(ModalState::NewProject(NewProjectForm::new()));
        }
        KeyCode::Char('o') => {
            let proj = match rows.get(state.rail_cursor) {
                Some(RailRow::ProjectHeader { name, .. }) => Some(name.clone()),
                Some(RailRow::Stream(id) | RailRow::AttentionStream(id)) => {
                    state.fleet.streams.get(id).map(|s| s.project.clone())
                }
                _ => None,
            };
            open_resume_chat_modal(state, workers, proj.as_deref());
        }
        KeyCode::Char('R') => open_rename_modal(state),
        KeyCode::Char('x') => {
            if let Some(RailRow::ProjectHeader { name, .. }) = rows.get(state.rail_cursor) {
                open_remove_project_modal(state, Some(name));
            } else {
                open_close_modal(state);
            }
        }
        KeyCode::Char('<')
        | KeyCode::Char(',')
        | KeyCode::Char('[')
        | KeyCode::Char('(')
        | KeyCode::Left => adjust_rail_width(state, areas, -4),
        KeyCode::Char('>')
        | KeyCode::Char('.')
        | KeyCode::Char(']')
        | KeyCode::Char(')')
        | KeyCode::Right => adjust_rail_width(state, areas, 4),
        KeyCode::Up if key.modifiers.contains(KeyModifiers::SHIFT) => {
            reorder_rail_project(state, &rows, -1);
        }
        KeyCode::Down if key.modifiers.contains(KeyModifiers::SHIFT) => {
            reorder_rail_project(state, &rows, 1);
        }
        KeyCode::Char('K') => reorder_rail_project(state, &rows, -1),
        KeyCode::Char('J') => reorder_rail_project(state, &rows, 1),
        KeyCode::Down | KeyCode::Char('j') => state.move_rail_cursor(1),
        KeyCode::Up | KeyCode::Char('k') => state.move_rail_cursor(-1),
        KeyCode::Char(' ') => {
            let proj = match rows.get(state.rail_cursor) {
                Some(RailRow::ProjectHeader { name, .. }) => Some(name.clone()),
                Some(RailRow::Stream(id) | RailRow::AttentionStream(id)) => {
                    state.fleet.streams.get(id).map(|s| s.project.clone())
                }
                _ => None,
            };
            if let Some(name) = proj {
                if !state.collapsed_projects.remove(&name) {
                    state.collapsed_projects.insert(name);
                }
                state.sync_rail_cursor_to(None);
            }
        }
        KeyCode::Char('e') => {
            state.collapsed_projects.clear();
            let active = state.active_stream_id().map(str::to_string);
            state.sync_rail_cursor_to(active.as_deref());
        }
        KeyCode::Char('r') => {
            if let Some(RailRow::Stream(id) | RailRow::AttentionStream(id)) =
                rows.get(state.rail_cursor)
            {
                request_restore_stream(id.clone(), state, workers);
            }
        }
        KeyCode::Char('A') => {
            request_restore_all_stopped(state, workers);
        }
        KeyCode::Enter => {
            if let Some(id) = state.rail_stream_id_at(state.rail_cursor) {
                select_stream_from_picker(state, &id);
            }
        }
        _ => {}
    }
}

fn handle_mouse(
    mouse: MouseEvent,
    state: &mut AppState,
    pty_pool: &mut PtyPool,
    workers: &Workers,
    areas: Option<&ShellAreas>,
) {
    let col = mouse.column;
    let row = mouse.row;

    if state.modal.is_some() {
        handle_modal_mouse(mouse, state, workers);
        return;
    }

    if matches!(
        mouse.kind,
        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
    ) {
        state.selection = None;
        if let Some(a) = areas {
            if let Some(rail) = a.rail
                && rect_contains(rail, col, row)
            {
                let visible_h = rail.height.saturating_sub(2).max(1) as usize;
                let delta = if mouse.kind == MouseEventKind::ScrollUp {
                    -3
                } else {
                    3
                };
                state.scroll_rail(delta, visible_h);
                return;
            }
            if let Some(insp) = a.inspector
                && rect_contains(insp, col, row)
            {
                if mouse.kind == MouseEventKind::ScrollUp {
                    state.inspector_scroll = state.inspector_scroll.saturating_sub(3);
                } else {
                    state.inspector_scroll = state
                        .inspector_scroll
                        .saturating_add(3)
                        .min(state.inspector_max_scroll);
                }
                return;
            }
            for (view_idx, &slot_rect) in a.stage_slots.iter().enumerate() {
                if rect_contains(slot_rect, col, row) {
                    let slot_idx = if a.stage_slots.len() == 1 {
                        state.active_slot.min(state.slots.len().saturating_sub(1))
                    } else {
                        view_idx
                    };
                    if let Some(pty) = pty_for_slot(state, pty_pool, slot_idx) {
                        let pty_rect = stage_slot_pty_rect(state, slot_idx, slot_rect);
                        let rx = col.saturating_sub(pty_rect.x);
                        let ry = row.saturating_sub(pty_rect.y);
                        if let Some(bytes) = input_encode::encode_mouse(mouse, rx, ry, pty.mode()) {
                            pty.write_bytes(&bytes);
                        } else {
                            pty.scroll(if mouse.kind == MouseEventKind::ScrollUp {
                                3
                            } else {
                                -3
                            });
                        }
                    }
                    return;
                }
            }
            if let Some(shell_rect) = a.companion_shell
                && rect_contains(shell_rect, col, row)
            {
                let key = state.active_stream_id().unwrap_or("_global");
                if let Some(pty) = pty_pool.get_existing_shell(key) {
                    let pty_rect = companion_shell_pty_rect(state, shell_rect);
                    let rx = col.saturating_sub(pty_rect.x);
                    let ry = row.saturating_sub(pty_rect.y);
                    if let Some(bytes) = input_encode::encode_mouse(mouse, rx, ry, pty.mode()) {
                        pty.write_bytes(&bytes);
                    } else {
                        pty.scroll(if mouse.kind == MouseEventKind::ScrollUp {
                            3
                        } else {
                            -3
                        });
                    }
                }
                return;
            }
        }
        if let Some(pty) = focused_pty(state, pty_pool) {
            pty.scroll(if mouse.kind == MouseEventKind::ScrollUp {
                3
            } else {
                -3
            });
        }
        return;
    }

    match mouse.kind {
        MouseEventKind::Drag(MouseButton::Left) => {
            if state.resize_drag.is_none()
                && let Some((down_col, down_row)) = state.last_left_down
                && let Some(drag) = hit_compact_rail_drag_border(down_col, down_row, col, areas)
            {
                state.selection = None;
                state.resize_drag = Some(drag);
            }
            if let Some(drag) = state.resize_drag {
                apply_resize_drag(drag, col, row, state, areas);
                return;
            }
            if let Some(sel) = &mut state.selection
                && sel.dragging
            {
                let clamped = sel.clamp(col, row);
                if clamped != sel.anchor {
                    sel.active = true;
                    sel.pending_stage_click = None;
                }
                sel.head = clamped;
            }
        }
        MouseEventKind::Up(MouseButton::Left) => {
            state.last_left_down = None;
            if state.resize_drag.take().is_some() {
                return;
            }
            let mut copy_text: Option<String> = None;
            let mut replay_click: Option<PendingPaneClick> = None;
            let mut plain_click_pane: Option<ratatui::layout::Rect> = None;
            let mut plain_click = false;
            if let Some(sel) = &mut state.selection
                && sel.dragging
            {
                sel.dragging = false;
                if sel.active {
                    let clamped = sel.clamp(col, row);
                    sel.head = clamped;
                    if let Some(buf) = &state.last_logical_buf {
                        // Hold Shift on release to copy raw characters (including `│` gutters).
                        let text = if mouse.modifiers.contains(KeyModifiers::SHIFT) {
                            sel.extract_text_raw(buf)
                        } else {
                            sel.extract_text(buf)
                        };
                        if !text.is_empty() {
                            copy_text = Some(text);
                        }
                    }
                } else {
                    plain_click = true;
                    plain_click_pane = Some(sel.pane);
                    replay_click = sel.pending_stage_click.take();
                    state.selection = None;
                }
            }
            if let Some(text) = copy_text {
                copy_and_toast(state, &text);
            } else if plain_click && let Some(url) = state.link_at(col, row).map(str::to_string) {
                open_link_and_toast(state, &url);
            } else if plain_click
                && let Some(pane) = plain_click_pane
                && let Some(buf) = &state.last_logical_buf
                && let Some((top, bottom, quote_text)) =
                    crate::model::extract_quote_block_at(buf, pane, col, row)
            {
                let pane_right = pane.x.saturating_add(pane.width).saturating_sub(1);
                state.selection = Some(TextSelection {
                    pane,
                    anchor: (col.saturating_add(1).min(pane_right), top),
                    head: (pane_right, bottom),
                    dragging: false,
                    active: true,
                    pending_stage_click: None,
                });
                copy_and_toast(state, &quote_text);
            } else if let Some(click) = replay_click {
                replay_pane_click(click, mouse, state, pty_pool);
            }
        }
        MouseEventKind::Down(MouseButton::Right) => {
            if let Some(sel) = state.selection.take()
                && sel.active
                && let Some(buf) = &state.last_logical_buf
            {
                let text = sel.extract_text(buf);
                if !text.is_empty() {
                    copy_and_toast(state, &text);
                }
            }
        }
        MouseEventKind::Down(MouseButton::Left) => {
            state.pending_tap_cursor = None;
            state.last_left_down = Some((col, row));
            // 0) Border seam drag-to-resize (Left Rail, Right Inspector, Companion Shell).
            if let Some(drag) = hit_resize_border(col, row, areas) {
                state.selection = None;
                state.resize_drag = Some(drag);
                apply_resize_drag(drag, col, row, state, areas);
                return;
            }

            // 0b) Ctrl+Click on any detected URL opens immediately in the host browser.
            if mouse.modifiers.contains(KeyModifiers::CONTROL)
                && let Some(url) = state.link_at(col, row).map(str::to_string)
            {
                state.selection = None;
                open_link_and_toast(state, &url);
                return;
            }

            // 1) Interactive UI buttons/tabs/rail rows take priority over text selection.
            for region in state.hit_regions.clone().into_iter().rev() {
                if !rect_contains(region.rect, col, row) {
                    continue;
                }
                match region.target {
                    ClickTarget::RailStream(id) => {
                        state.selection = None;
                        select_stream_from_picker(state, &id);
                        return;
                    }
                    ClickTarget::RailProjectToggle(name) => {
                        state.selection = None;
                        if !state.collapsed_projects.remove(&name) {
                            state.collapsed_projects.insert(name);
                        }
                        return;
                    }
                    ClickTarget::RailProjectAdd(name) => {
                        state.selection = None;
                        state.modal = Some(ModalState::NewStream(NewStreamForm::for_state(
                            state,
                            Some(&name),
                        )));
                        return;
                    }
                    ClickTarget::RailNewProject => {
                        state.selection = None;
                        state.modal = Some(ModalState::NewProject(NewProjectForm::new()));
                        return;
                    }
                    ClickTarget::TopBarWallToggle => {
                        state.selection = None;
                        toggle_wall(state);
                        return;
                    }
                    ClickTarget::TopBarToggleRail => {
                        state.selection = None;
                        if state.focus == FocusTarget::Rail {
                            state.rail_skim_force = false;
                            state.focus = FocusTarget::Stage(state.active_slot);
                        } else {
                            state.focus_rail();
                        }
                        return;
                    }
                    ClickTarget::TopBarToggleZen => {
                        state.selection = None;
                        state.toggle_zen();
                        return;
                    }
                    ClickTarget::TopBarNextUrgent => {
                        state.selection = None;
                        jump_next_urgent(state);
                        return;
                    }
                    ClickTarget::TopBarQueue => {
                        state.selection = None;
                        open_directive_queue_modal(state, None);
                        return;
                    }
                    ClickTarget::StageQueue(stream_id) => {
                        state.selection = None;
                        open_directive_queue_modal(state, Some(&stream_id));
                        return;
                    }
                    ClickTarget::TopBarUsage => {
                        state.selection = None;
                        open_usage_modal(state, workers);
                        return;
                    }
                    ClickTarget::TopBarSettings => {
                        state.selection = None;
                        state.modal = Some(ModalState::Settings(SettingsForm::for_state(state)));
                        return;
                    }
                    ClickTarget::SettingsModal
                    | ClickTarget::SettingsTab(_)
                    | ClickTarget::SettingsRow(_)
                    | ClickTarget::QueueModal
                    | ClickTarget::QueueRow(_)
                    | ClickTarget::QueuePreview
                    | ClickTarget::QueueOpen
                    | ClickTarget::QueueCancel
                    | ClickTarget::QueueNew
                    | ClickTarget::QueueClose
                    | ClickTarget::SwitchModal
                    | ClickTarget::SwitchChoice(_) => {
                        return;
                    }
                    ClickTarget::ShellPasteCmd => {
                        state.selection = None;
                        paste_active_shell_cmd(state, pty_pool);
                        return;
                    }
                    ClickTarget::ShellSendOutput => {
                        state.selection = None;
                        send_active_shell_output(state, pty_pool, workers);
                        return;
                    }
                    ClickTarget::ShellDismissBanner => {
                        state.selection = None;
                        let key = state.active_stream_id().unwrap_or("_global").to_string();
                        state.active_shell_banners.remove(&key);
                        state.pending_shell_stage.remove(&key);
                        state.pending_shell_auto_run.remove(&key);
                        state.pending_shell_watch.remove(&key);
                        if let Some(pty) = pty_pool.get_existing_shell(&key) {
                            pty.disarm_watch();
                        }
                        return;
                    }
                    ClickTarget::WallTile(id) => {
                        state.selection = None;
                        select_stream_from_picker(state, &id);
                        return;
                    }
                    ClickTarget::InspectorTab(tab) => {
                        state.selection = None;
                        state.inspector_tab = tab;
                        state.inspector_scroll = 0;
                        state.focus = FocusTarget::Inspector;
                        return;
                    }
                    ClickTarget::StageSlot(idx, pty_rect) => {
                        let was_skim = areas.is_some_and(|a| a.rail.is_some())
                            && state.rail_preview_candidate().is_some();
                        state.rail_skim_force = false;
                        state.active_slot = idx;
                        state.focus = FocusTarget::Stage(idx);
                        if pty_rect.width > 0
                            && pty_rect.height > 0
                            && rect_contains(pty_rect, col, row)
                        {
                            let rx = col - pty_rect.x;
                            let ry = row - pty_rect.y;
                            let pending = if was_skim {
                                None
                            } else {
                                Some(PendingPaneClick::Stage {
                                    slot_idx: idx,
                                    rx,
                                    ry,
                                    down_ev: mouse,
                                })
                            };
                            begin_pane_selection(state, pty_rect, col, row, pending);
                        } else {
                            state.selection = None;
                        }
                        return;
                    }
                    ClickTarget::CompanionShell(pty_rect) => {
                        state.rail_skim_force = false;
                        state.focus = FocusTarget::CompanionShell;
                        if pty_rect.width > 0
                            && pty_rect.height > 0
                            && rect_contains(pty_rect, col, row)
                        {
                            let rx = col - pty_rect.x;
                            let ry = row - pty_rect.y;
                            begin_pane_selection(
                                state,
                                pty_rect,
                                col,
                                row,
                                Some(PendingPaneClick::Shell {
                                    rx,
                                    ry,
                                    down_ev: mouse,
                                }),
                            );
                        } else {
                            state.selection = None;
                        }
                        return;
                    }
                }
            }

            // 2) Right Inspector body (below the 1-row tab strip) supports drag/word/line copy too.
            if let Some(insp) = areas.and_then(|a| a.inspector)
                && let Some(body) = inset_rect(insp, 1, 2, 1, 1)
                && rect_contains(body, col, row)
            {
                state.focus = FocusTarget::Inspector;
                begin_pane_selection(state, body, col, row, None);
                return;
            }

            state.selection = None;
        }
        _ => {}
    }
}

fn inset_rect(
    r: ratatui::layout::Rect,
    left: u16,
    top: u16,
    right: u16,
    bottom: u16,
) -> Option<ratatui::layout::Rect> {
    let w = r.width.checked_sub(left.saturating_add(right))?;
    let h = r.height.checked_sub(top.saturating_add(bottom))?;
    if w == 0 || h == 0 {
        return None;
    }
    Some(ratatui::layout::Rect::new(
        r.x.saturating_add(left),
        r.y.saturating_add(top),
        w,
        h,
    ))
}

fn stage_slot_pty_rect(
    state: &AppState,
    slot_idx: usize,
    fallback_outer: ratatui::layout::Rect,
) -> ratatui::layout::Rect {
    state
        .hit_regions
        .iter()
        .rev()
        .find_map(|r| match r.target {
            ClickTarget::StageSlot(i, pty_rect) if i == slot_idx => Some(pty_rect),
            _ => None,
        })
        .unwrap_or_else(|| inset_rect(fallback_outer, 1, 1, 1, 1).unwrap_or(fallback_outer))
}

fn companion_shell_pty_rect(
    state: &AppState,
    fallback_outer: ratatui::layout::Rect,
) -> ratatui::layout::Rect {
    state
        .hit_regions
        .iter()
        .rev()
        .find_map(|r| match r.target {
            ClickTarget::CompanionShell(pty_rect) => Some(pty_rect),
            _ => None,
        })
        .unwrap_or_else(|| inset_rect(fallback_outer, 1, 1, 1, 1).unwrap_or(fallback_outer))
}

/// Harnesses that natively reposition their prompt cursor on forwarded SGR mouse clicks.
/// All other harnesses (`agy`, `codex`, `gemini`, ...) ignore SGR prompt clicks, so
/// Desk translates prompt-box taps directly into exact arrow-key moves.
fn harness_handles_prompt_click(agent: &str) -> bool {
    agent == "claude"
        || crate::config::harness_is_claude_like(agent)
        || crate::config::harness_is_opencode_like(agent)
        || crate::config::harness_is_pi_like(agent)
}

fn encode_repeat_cursor_key(
    code: KeyCode,
    count: usize,
    mode: alacritty_terminal::term::TermMode,
) -> Vec<u8> {
    let n = count.min(512);
    if n == 0 {
        return Vec::new();
    }
    let Some(unit) = input_encode::encode_key(KeyEvent::new(code, KeyModifiers::NONE), mode) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(unit.len() * n);
    for _ in 0..n {
        out.extend_from_slice(&unit);
    }
    out
}

fn encode_horizontal_delta(delta: i32, mode: alacritty_terminal::term::TermMode) -> Vec<u8> {
    if delta < 0 {
        encode_repeat_cursor_key(KeyCode::Left, (-delta) as usize, mode)
    } else if delta > 0 {
        encode_repeat_cursor_key(KeyCode::Right, delta as usize, mode)
    } else {
        Vec::new()
    }
}

fn encode_vertical_delta(row_delta: i32, mode: alacritty_terminal::term::TermMode) -> Vec<u8> {
    if row_delta < 0 {
        encode_repeat_cursor_key(KeyCode::Up, (-row_delta) as usize, mode)
    } else if row_delta > 0 {
        encode_repeat_cursor_key(KeyCode::Down, row_delta as usize, mode)
    } else {
        Vec::new()
    }
}

fn resolve_stage_tap_bytes<T: alacritty_terminal::event::EventListener>(
    agent: &str,
    pane_in_mode: bool,
    term: &alacritty_terminal::Term<T>,
    mode: alacritty_terminal::term::TermMode,
    rel: (u16, u16),
    down_ev: MouseEvent,
    up_ev: MouseEvent,
) -> (Vec<u8>, Option<(usize, usize)>) {
    let (rx, ry) = rel;
    if !pane_in_mode && !harness_handles_prompt_click(agent) {
        match vt_render::plan_prompt_tap(term, rx, ry) {
            Some(vt_render::PromptCursorMove::Horizontal(delta)) => {
                return (encode_horizontal_delta(delta, mode), None);
            }
            Some(vt_render::PromptCursorMove::VerticalThenHorizontal {
                row_delta,
                target_col,
                target_box_line,
            }) => {
                return (
                    encode_vertical_delta(row_delta, mode),
                    Some((target_col, target_box_line)),
                );
            }
            None => {}
        }
    }
    let mut bytes = Vec::new();
    if let Some(b_down) = input_encode::encode_mouse(down_ev, rx, ry, mode) {
        bytes.extend_from_slice(&b_down);
    }
    if let Some(b_up) = input_encode::encode_mouse(up_ev, rx, ry, mode) {
        bytes.extend_from_slice(&b_up);
    }
    (bytes, None)
}

fn resolve_shell_tap_bytes<T: alacritty_terminal::event::EventListener>(
    term: &alacritty_terminal::Term<T>,
    mode: alacritty_terminal::term::TermMode,
    rx: u16,
    ry: u16,
    down_ev: MouseEvent,
    up_ev: MouseEvent,
) -> Vec<u8> {
    if let Some(b_down) = input_encode::encode_mouse(down_ev, rx, ry, mode) {
        let mut bytes = b_down;
        if let Some(b_up) = input_encode::encode_mouse(up_ev, rx, ry, mode) {
            bytes.extend_from_slice(&b_up);
        }
        return bytes;
    }
    match vt_render::plan_shell_tap(term, rx, ry) {
        Some(delta) => encode_horizontal_delta(delta, mode),
        None => Vec::new(),
    }
}

fn replay_pane_click(
    click: PendingPaneClick,
    up_ev: MouseEvent,
    state: &mut AppState,
    pty_pool: &PtyPool,
) {
    match click {
        PendingPaneClick::Stage {
            slot_idx,
            rx,
            ry,
            down_ev,
        } => {
            let Some((agent, pane_in_mode, session_key)) = state
                .slots
                .get(slot_idx)
                .and_then(|id| state.fleet.streams.get(id))
                .and_then(|s| {
                    s.session_target()
                        .map(|sess| (s.agent.clone(), s.pane_in_mode, sess))
                })
            else {
                return;
            };
            let Some(pty) = pty_pool.get_existing(&session_key) else {
                return;
            };
            let mode = pty.mode();
            let resolved = pty.term.lock().ok().map(|t| {
                resolve_stage_tap_bytes(&agent, pane_in_mode, &*t, mode, (rx, ry), down_ev, up_ev)
            });
            if let Some((bytes, settle)) = resolved {
                if !bytes.is_empty() {
                    pty.write_bytes(&bytes);
                }
                if let Some((target_col, target_box_line)) = settle {
                    state.pending_tap_cursor = Some(PendingTapCursor {
                        session_key,
                        target_col,
                        target_box_line,
                        deadline: Instant::now() + Duration::from_millis(300),
                    });
                }
            }
        }
        PendingPaneClick::Shell { rx, ry, down_ev } => {
            let key = state.active_shell_key();
            let Some(pty) = pty_pool.get_existing_shell(&key) else {
                return;
            };
            let mode = pty.mode();
            let bytes = pty
                .term
                .lock()
                .ok()
                .map(|t| resolve_shell_tap_bytes(&*t, mode, rx, ry, down_ev, up_ev))
                .unwrap_or_default();
            if !bytes.is_empty() {
                pty.write_bytes(&bytes);
            }
        }
    }
}

fn tick_pending_tap_cursor_with_settle(
    state: &mut AppState,
    settled: Option<i32>,
    mode: alacritty_terminal::term::TermMode,
) -> (bool, Vec<u8>) {
    let Some(pending) = state.pending_tap_cursor.take() else {
        return (false, Vec::new());
    };
    if Instant::now() > pending.deadline {
        return (false, Vec::new());
    }
    let still_same_session = state.mode != WorkspaceMode::Wall
        && matches!(state.focus, FocusTarget::Stage(_))
        && state
            .active_stream()
            .and_then(|s| s.session_target())
            .is_some_and(|sess| sess == pending.session_key);
    if !still_same_session {
        return (false, Vec::new());
    }
    match settled {
        Some(delta) => (true, encode_horizontal_delta(delta, mode)),
        None => {
            state.pending_tap_cursor = Some(pending);
            (false, Vec::new())
        }
    }
}

fn tick_pending_tap_cursor(state: &mut AppState, pty_pool: &PtyPool) -> bool {
    let Some((session_key, target_col, target_box_line)) = state
        .pending_tap_cursor
        .as_ref()
        .map(|p| (p.session_key.clone(), p.target_col, p.target_box_line))
    else {
        return false;
    };
    let Some(pty) = pty_pool.get_existing(&session_key) else {
        state.pending_tap_cursor = None;
        return false;
    };
    let mode = pty.mode();
    let settled =
        pty.term.lock().ok().and_then(|t| {
            vt_render::plan_prompt_horizontal_settle(&*t, target_col, target_box_line)
        });
    let (dirty, bytes) = tick_pending_tap_cursor_with_settle(state, settled, mode);
    if !bytes.is_empty() {
        pty.write_bytes(&bytes);
    }
    dirty
}

fn begin_pane_selection(
    state: &mut AppState,
    pane: ratatui::layout::Rect,
    col: u16,
    row: u16,
    pending_stage_click: Option<PendingPaneClick>,
) {
    let now = Instant::now();
    let streak = match state.last_click {
        Some((t, pc, pr, count))
            if now.duration_since(t) <= Duration::from_millis(400)
                && pr == row
                && (count >= 2 || pc.abs_diff(col) <= 1) =>
        {
            (count % 3) + 1
        }
        _ => 1,
    };
    state.last_click = Some((now, col, row, streak));

    if streak == 2
        && let Some(buf) = &state.last_logical_buf
    {
        let (x0, x1) = expand_word_bounds(buf, pane, col, row);
        let sel = TextSelection {
            pane,
            anchor: (x0, row),
            head: (x1, row),
            dragging: false,
            active: true,
            pending_stage_click: None,
        };
        let text = sel.extract_text(buf);
        state.selection = Some(sel);
        if !text.is_empty() {
            copy_and_toast(state, &text);
        }
        return;
    }

    if streak == 3
        && let Some(buf) = &state.last_logical_buf
    {
        let pane_right = pane.x.saturating_add(pane.width).saturating_sub(1);
        let sel = TextSelection {
            pane,
            anchor: (pane.x, row),
            head: (pane_right, row),
            dragging: false,
            active: true,
            pending_stage_click: None,
        };
        let text = sel.extract_text(buf);
        state.selection = Some(sel);
        if !text.is_empty() {
            copy_and_toast(state, &text);
        }
        return;
    }

    state.selection = Some(TextSelection {
        pane,
        anchor: (col, row),
        head: (col, row),
        dragging: true,
        active: false,
        pending_stage_click,
    });
}

fn expand_word_bounds(
    buf: &ratatui::buffer::Buffer,
    pane: ratatui::layout::Rect,
    col: u16,
    row: u16,
) -> (u16, u16) {
    let is_word_cell = |x: u16| -> bool {
        buf[(x, row)].symbol().chars().next().is_some_and(|c| {
            !c.is_whitespace()
                && !matches!(
                    c,
                    '"' | '\'' | '`' | '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';'
                )
        })
    };
    let pane_right = pane.x.saturating_add(pane.width).saturating_sub(1);
    let mut left = col.clamp(pane.x, pane_right);
    let mut right = left;
    if !is_word_cell(left) {
        return (left, right);
    }
    while left > pane.x && is_word_cell(left - 1) {
        left -= 1;
    }
    while right < pane_right && is_word_cell(right + 1) {
        right += 1;
    }
    (left, right)
}

fn copy_and_toast(state: &mut AppState, text: &str) {
    copy_to_clipboard(text);
    let line_count = text.lines().count();
    let char_count = text.chars().count();
    let msg = if line_count > 1 {
        format!("Copied {line_count} lines ({char_count} chars)")
    } else {
        format!("Copied {char_count} chars")
    };
    state.toast = Some(Toast::success(msg));
}

fn flush_voice_triggers(
    state: &mut AppState,
    active_voice: &mut Option<voice::ActiveRecording>,
    out_tx: &crossbeam_channel::Sender<ActionOutcome>,
) {
    if state.pending_voice_cancel {
        state.pending_voice_cancel = false;
        state.pending_voice_toggle = false;
        if let Some(rec) = active_voice.take() {
            voice::cancel_recording(rec);
            state.voice_recording_since = None;
            state.toast = Some(Toast::info("Voice recording cancelled."));
        }
        return;
    }
    if !state.pending_voice_toggle {
        return;
    }
    state.pending_voice_toggle = false;

    // 1) If already recording, stop & transcribe on a background thread.
    if let Some(rec) = active_voice.take() {
        state.voice_recording_since = None;
        state.voice_transcribing = true;
        state.toast = Some(Toast::info("Transcribing voice note…"));
        let cfg = config::voice_config();
        let target_stream = rec.target_stream_id.clone();
        let target_shell = rec.target_was_shell;
        let auto_send = cfg.auto_send;
        let tx = out_tx.clone();
        let _ = thread::Builder::new()
            .name("desk-voice-transcribe".into())
            .spawn(move || {
                let outcome = match voice::finish_recording(rec) {
                    Ok(audio) => match voice::transcribe_audio_with_context(&audio, &cfg) {
                        Ok(out) => {
                            let text = out.text;
                            let preview: String = if text.chars().count() > 48 {
                                format!("{}…", text.chars().take(47).collect::<String>())
                            } else {
                                text.clone()
                            };
                            let warn: Vec<&str> = out
                                .health_flags
                                .iter()
                                .map(String::as_str)
                                .filter(|f| *f != "OK")
                                .collect();
                            let message = if warn.is_empty() {
                                format!("Voice: {preview}")
                            } else {
                                format!("Voice [{}]: {preview}", warn.join(","))
                            };
                            ActionOutcome {
                                ok: true,
                                message,
                                paste_into_focused: Some(format!("{text} ")),
                                paste_target_stream: target_stream,
                                paste_target_shell: target_shell,
                                paste_auto_send: auto_send,
                                voice_done: true,
                                ..Default::default()
                            }
                        }
                        Err(err) => ActionOutcome {
                            ok: false,
                            message: err,
                            voice_done: true,
                            ..Default::default()
                        },
                    },
                    Err(err) => ActionOutcome {
                        ok: false,
                        message: err,
                        voice_done: true,
                        ..Default::default()
                    },
                };
                let _ = tx.send(outcome);
            });
        return;
    }

    // 2) Otherwise start a new recording!
    if state.voice_transcribing {
        state.toast = Some(Toast::info("Still transcribing previous voice note…"));
        return;
    }
    let cfg = config::voice_config();
    if !cfg.enabled {
        state.toast = Some(Toast::info(
            "Voice notes disabled (enable in Alt+, → Voice).",
        ));
        return;
    }
    if cfg.requires_api_key() && cfg.resolved_api_key().is_none() {
        let env_hint = if cfg.effective_provider() == "gemini" {
            "$GEMINI_API_KEY"
        } else {
            "$OPENROUTER_API_KEY"
        };
        state.toast = Some(Toast::error(format!(
            "Voice API key missing — set {env_hint} or configure in Alt+, → Voice"
        )));
        return;
    }
    let target_shell = state.focus == FocusTarget::CompanionShell;
    let target_stream = state.active_stream_id().map(str::to_string);
    let target_project = state
        .active_stream()
        .map(|s| s.project.clone())
        .or_else(|| {
            target_stream
                .as_deref()
                .and_then(|id| id.split_once('/').map(|(p, _)| p.to_string()))
        });
    if let Some(proj) = target_project.as_deref()
        && config::with_config(|cfg| cfg.voice.enabled_option("auto_vocab"))
        && state.voice_vocab_ensured.insert(proj.to_string())
    {
        voice::spawn_ensure_project_vocab(proj);
    }
    let max_secs = cfg.effective_max_seconds();
    match voice::start_recording(
        max_secs,
        cfg.input_device.as_deref(),
        target_stream,
        target_project,
        target_shell,
    ) {
        Ok(rec) => {
            state.voice_recording_since = Some((rec.started_at, rec.max_seconds));
            *active_voice = Some(rec);
            state.toast = Some(Toast::info(
                "● Recording… F6 / Enter to transcribe · Esc cancel",
            ));
        }
        Err(err) => {
            state.toast = Some(Toast::error(err));
        }
    }
}

fn exit_copy_mode_if_active(state: &mut AppState) {
    let Some(id) = state.active_stream_id().map(str::to_string) else {
        return;
    };
    let pane_id = state
        .fleet
        .streams
        .get(&id)
        .filter(|s| s.pane_in_mode)
        .and_then(|s| s.pane.clone());
    if let Some(pane) = pane_id {
        #[cfg(not(test))]
        TmuxClient::from_env().cancel_copy_mode(&pane);
        #[cfg(test)]
        let _ = pane;
        if let Some(s) = state.fleet.streams.get_mut(&id) {
            s.pane_in_mode = false;
        }
    }
}

fn request_pull_mobile_screenshot(state: &mut AppState, workers: &Workers) {
    let has_target = state.focus == FocusTarget::CompanionShell
        || (state.mode != WorkspaceMode::Wall
            && state.active_stream().is_some_and(|s| s.is_open_live()));
    if !has_target {
        state.toast = Some(Toast::info(
            "Open a live stream before pulling a screenshot.",
        ));
        return;
    }
    state.toast = Some(Toast::info("Pulling latest screenshot from phone…"));
    let _ = workers.action_tx.try_send(ActionCmd::PullMobileScreenshot);
}

fn open_link_and_toast(state: &mut AppState, url: &str) {
    if let Some(spec) = url.strip_prefix("deskfile://") {
        match links::open_file_link(spec, state.fleet.desk_connected, &desk_api::desk_url()) {
            Ok(browser) => {
                let (abs_path, frag) = spec.split_once('#').unwrap_or((spec, ""));
                let name = std::path::Path::new(abs_path)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(abs_path);
                let suffix = if frag.is_empty() {
                    String::new()
                } else {
                    format!("#{frag}")
                };
                let mode = if state.fleet.desk_connected {
                    "Desk viewer"
                } else {
                    "HTML preview"
                };
                state.toast = Some(Toast::success(format!(
                    "Opened {name}{suffix} in {browser} ({mode})"
                )));
            }
            Err(err) => {
                state.toast = Some(Toast::error(err));
            }
        }
        return;
    }
    match links::open_url(url) {
        Ok(browser) => {
            let short = if url.chars().count() > 64 {
                format!("{}…", url.chars().take(63).collect::<String>())
            } else {
                url.to_string()
            };
            state.toast = Some(Toast::success(format!("Opened in {browser}: {short}")));
        }
        Err(err) => {
            state.toast = Some(Toast::error(err));
        }
    }
}

fn hit_resize_border(col: u16, row: u16, areas: Option<&ShellAreas>) -> Option<ResizeDrag> {
    let a = areas?;
    if let Some(r) = a.rail
        && row >= r.y
        && row < r.y.saturating_add(r.height)
    {
        let right_edge = r.x.saturating_add(r.width).saturating_sub(1);
        if col == right_edge || col == right_edge.saturating_add(1) {
            return Some(ResizeDrag::RailBorder);
        }
    }
    if let Some(insp) = a.inspector
        && row >= insp.y
        && row < insp.y.saturating_add(insp.height)
        && (col == insp.x || col.saturating_add(1) == insp.x)
    {
        return Some(ResizeDrag::InspectorBorder);
    }
    if let Some(sh) = a.companion_shell
        && col >= sh.x
        && col < sh.x.saturating_add(sh.width)
        && row == sh.y
    {
        return Some(ResizeDrag::ShellBorder);
    }
    None
}

fn hit_compact_rail_drag_border(
    down_col: u16,
    down_row: u16,
    cur_col: u16,
    areas: Option<&ShellAreas>,
) -> Option<ResizeDrag> {
    if down_col == cur_col {
        return None;
    }
    let a = areas?;
    let viewport = ratatui::layout::Rect::new(
        0,
        0,
        a.top_bar.width,
        a.bottom_bar.y.saturating_add(a.bottom_bar.height),
    );
    if !layout::is_compact_viewport(viewport) {
        return None;
    }
    let r = a.rail?;
    if down_row < r.y || down_row >= r.y.saturating_add(r.height) {
        return None;
    }
    let right_edge = r.x.saturating_add(r.width).saturating_sub(1);
    if down_col >= right_edge.saturating_sub(2) && down_col <= right_edge.saturating_add(2) {
        return Some(ResizeDrag::RailBorder);
    }
    None
}

fn apply_resize_drag(
    drag: ResizeDrag,
    col: u16,
    row: u16,
    state: &mut AppState,
    areas: Option<&ShellAreas>,
) {
    let total_w = areas.map(|a| a.top_bar.width).unwrap_or(200);
    let bottom_y = areas.map(|a| a.bottom_bar.y).unwrap_or(50);
    match drag {
        ResizeDrag::RailBorder => {
            let max_w = total_w.saturating_sub(30).min(total_w / 2).max(18);
            state.rail_width = Some(col.saturating_add(1).clamp(18, max_w));
        }
        ResizeDrag::InspectorBorder => {
            let max_w = total_w.saturating_sub(30).min((total_w * 2) / 3).max(24);
            state.inspector_width = Some(total_w.saturating_sub(col).clamp(24, max_w));
        }
        ResizeDrag::ShellBorder => {
            let max_h = bottom_y.saturating_sub(8).max(5);
            state.shell_height = Some(bottom_y.saturating_sub(row).clamp(5, max_h));
        }
    }
}

fn adjust_rail_width(state: &mut AppState, areas: Option<&ShellAreas>, delta: i16) {
    let cur = state
        .rail_width
        .or_else(|| areas.and_then(|a| a.rail.map(|r| r.width)))
        .unwrap_or(38);
    let max_w = areas
        .map(|a| {
            let total_w = a.top_bar.width;
            total_w.saturating_sub(30).min(total_w / 2).max(18)
        })
        .unwrap_or(120);
    let next = (cur as i16 + delta).clamp(18, max_w as i16) as u16;
    state.show_rail = true;
    state.rail_width = Some(next);
    state.toast = Some(Toast::info(format!(
        "Left sidebar: {next} cols (Alt+0 to reset)"
    )));
}

fn adjust_inspector_width(state: &mut AppState, areas: Option<&ShellAreas>, delta: i16) {
    let cur = state
        .inspector_width
        .or_else(|| areas.and_then(|a| a.inspector.map(|r| r.width)))
        .unwrap_or(60);
    let next = (cur as i16 + delta).clamp(24, 160) as u16;
    state.show_inspector = true;
    state.inspector_width = Some(next);
    state.toast = Some(Toast::info(format!(
        "Right sidebar: {next} cols (Alt+0 to reset)"
    )));
}

fn pty_for_slot(
    state: &AppState,
    pty_pool: &PtyPool,
    slot_idx: usize,
) -> Option<Arc<crate::pty_pool::LivePty>> {
    state
        .slots
        .get(slot_idx)
        .and_then(|id| state.fleet.streams.get(id))
        .and_then(|s| s.session_target())
        .and_then(|sess| pty_pool.get_existing(&sess))
}

fn rect_contains(r: ratatui::layout::Rect, col: u16, row: u16) -> bool {
    col >= r.x
        && col < r.x.saturating_add(r.width)
        && row >= r.y
        && row < r.y.saturating_add(r.height)
}

fn focused_pty(state: &AppState, pty_pool: &PtyPool) -> Option<Arc<crate::pty_pool::LivePty>> {
    match state.focus {
        FocusTarget::Stage(_) => state
            .active_stream()
            .and_then(|s| s.session_target())
            .and_then(|sess| pty_pool.get_existing(&sess)),
        FocusTarget::CompanionShell => {
            let key = state.active_stream_id().unwrap_or("_global");
            pty_pool.get_existing_shell(key)
        }
        _ => None,
    }
}

fn toggle_wall(state: &mut AppState) {
    if state.mode == WorkspaceMode::Wall {
        state.mode = WorkspaceMode::Focus;
        state.focus = FocusTarget::Stage(state.active_slot);
    } else {
        state.mode = WorkspaceMode::Wall;
    }
}

fn toggle_shell(state: &mut AppState) {
    let key = state.active_shell_key();
    if state.open_companion_shells.contains(&key) && state.focus == FocusTarget::CompanionShell {
        state.set_companion_shell_open(&key, false);
        state.focus = FocusTarget::Stage(state.active_slot);
    } else {
        if state.mode == WorkspaceMode::Zen {
            state.mode = state.prev_non_zen_mode;
        }
        state.set_companion_shell_open(&key, true);
        state.rail_skim_force = false;
        state.focus = FocusTarget::CompanionShell;
    }
}

fn open_usage_modal(state: &mut AppState, workers: &Workers) {
    state.modal = Some(ModalState::Usage);
    if state.fleet.usage.plans.is_empty() {
        let _ = workers.action_tx.try_send(ActionCmd::RefreshUsage {
            force_refresh: false,
        });
    }
}

enum SettingsOutcome {
    Keep,
    Close,
    OpenNewProject,
}

fn persist_workspace_now(state: &AppState) {
    #[cfg(not(test))]
    if !state.popup_mode {
        persist::save(
            &state.collapsed_projects,
            state.wall_cols,
            state.show_rail,
            state.show_inspector,
            state.rail_width,
            state.inspector_width,
            state.shell_height,
            &state.slots,
        );
    }
    #[cfg(test)]
    let _ = state;
}

fn open_directive_queue_modal(state: &mut AppState, focus_stream: Option<&str>) {
    state.modal = Some(ModalState::DirectiveQueue(DirectiveQueueState::for_state(
        state,
        focus_stream,
    )));
}

fn cancel_selected_queued_directive(
    f: &mut DirectiveQueueState,
    state: &mut AppState,
    workers: &Workers,
) {
    let len = state.fleet.queued_directives.len();
    let Some(q) = state
        .fleet
        .queued_directives
        .get(f.clamped_selected(len))
        .cloned()
    else {
        return;
    };
    if f.cancelling_id.as_deref() == Some(q.id.as_str()) {
        return;
    }
    f.cancelling_id = Some(q.id.clone());
    state.toast = Some(Toast::working(format!(
        "Cancelling queued directive for {}…",
        q.stream_id
    )));
    if workers
        .action_tx
        .try_send(ActionCmd::CancelDirective {
            id: q.id,
            stream_id: q.stream_id,
        })
        .is_err()
    {
        f.cancelling_id = None;
        state.toast = Some(Toast::error("Action queue busy — try again"));
    }
}

fn handle_modal_mouse(mouse: MouseEvent, state: &mut AppState, workers: &Workers) {
    let col = mouse.column;
    let row = mouse.row;

    match mouse.kind {
        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
            let delta: isize = if mouse.kind == MouseEventKind::ScrollUp {
                -1
            } else {
                1
            };
            if let Some(ModalState::Settings(f)) = &mut state.modal
                && f.editing.is_none()
                && f.adding_harness.is_none()
            {
                f.move_row(delta);
                return;
            }
            if matches!(state.modal, Some(ModalState::DirectiveQueue(_))) {
                let over_preview = state
                    .hit_regions
                    .iter()
                    .rev()
                    .find(|r| rect_contains(r.rect, col, row))
                    .is_some_and(|r| matches!(r.target, ClickTarget::QueuePreview));
                let len = state.fleet.queued_directives.len();
                if let Some(ModalState::DirectiveQueue(f)) = &mut state.modal {
                    if over_preview {
                        if delta < 0 {
                            f.detail_scroll = f.detail_scroll.saturating_sub(2);
                        } else {
                            f.detail_scroll = f.detail_scroll.saturating_add(2);
                        }
                    } else {
                        f.move_selection(delta, len);
                    }
                }
            }
        }
        MouseEventKind::Down(MouseButton::Left) => {
            if matches!(state.modal, Some(ModalState::DirectiveQueue(_))) {
                let hit = state
                    .hit_regions
                    .iter()
                    .rev()
                    .find(|r| rect_contains(r.rect, col, row))
                    .map(|r| r.target.clone());
                let Some(ModalState::DirectiveQueue(mut f)) = state.modal.take() else {
                    return;
                };
                let len = state.fleet.queued_directives.len();
                match hit {
                    Some(ClickTarget::QueueRow(idx)) => {
                        let clamped = f.clamped_selected(len);
                        if idx == clamped
                            && let Some(q) = state.fleet.queued_directives.get(idx).cloned()
                        {
                            // Second tap on already-selected row jumps straight to that stream.
                            select_stream_from_picker(state, &q.stream_id);
                        } else {
                            f.selected = idx.min(len.saturating_sub(1));
                            f.detail_scroll = 0;
                            state.modal = Some(ModalState::DirectiveQueue(f));
                        }
                    }
                    Some(ClickTarget::QueueOpen) => {
                        if let Some(q) = state
                            .fleet
                            .queued_directives
                            .get(f.clamped_selected(len))
                            .cloned()
                        {
                            select_stream_from_picker(state, &q.stream_id);
                        } else {
                            state.modal = Some(ModalState::DirectiveQueue(f));
                        }
                    }
                    Some(ClickTarget::QueueCancel) => {
                        cancel_selected_queued_directive(&mut f, state, workers);
                        state.modal = Some(ModalState::DirectiveQueue(f));
                    }
                    Some(ClickTarget::QueueNew) => {
                        state.modal = Some(ModalState::Directive(DirectiveForm::for_state(state)));
                    }
                    Some(ClickTarget::QueueClose) | None => {
                        // Close modal on `[×]`, `[Close]`, or tapping outside the modal box.
                    }
                    Some(ClickTarget::QueueModal | ClickTarget::QueuePreview) => {
                        state.modal = Some(ModalState::DirectiveQueue(f));
                    }
                    _ => {}
                }
                return;
            }
            if matches!(state.modal, Some(ModalState::SwitchProposal(_))) {
                let hit = state
                    .hit_regions
                    .iter()
                    .rev()
                    .find(|r| rect_contains(r.rect, col, row))
                    .map(|r| r.target.clone());
                let Some(ModalState::SwitchProposal(mut f)) = state.modal.take() else {
                    return;
                };
                match hit {
                    Some(ClickTarget::SwitchChoice(idx)) => {
                        f.selected = idx;
                        submit_switch_choice(state, workers, &f);
                    }
                    Some(ClickTarget::SwitchModal) => {
                        state.modal = Some(ModalState::SwitchProposal(f));
                    }
                    // A tap outside the box means "later", like Esc.
                    _ => {}
                }
                return;
            }
            if !matches!(state.modal, Some(ModalState::Settings(_))) {
                return;
            }
            let hit = state
                .hit_regions
                .iter()
                .rev()
                .find(|r| rect_contains(r.rect, col, row))
                .map(|r| r.target.clone());
            let Some(ModalState::Settings(mut f)) = state.modal.take() else {
                return;
            };
            match hit {
                Some(ClickTarget::SettingsTab(tab)) => {
                    f.switch_tab(tab);
                    state.modal = Some(ModalState::Settings(f));
                }
                Some(ClickTarget::SettingsRow(idx)) => {
                    f.adding_harness = None;
                    f.confirm_delete_harness = None;
                    f.confirm_delete_project = None;
                    if f.row != idx {
                        f.editing = None;
                        f.row = idx.min(f.row_count().saturating_sub(1));
                    } else if f.editing.is_none() {
                        if let Some(val) = f.current_text_value() {
                            f.editing = Some(val);
                            f.status_msg = None;
                        } else {
                            adjust_setting_row(&mut f, state, 1);
                        }
                    }
                    state.modal = Some(ModalState::Settings(f));
                }
                Some(ClickTarget::SettingsModal) => {
                    state.modal = Some(ModalState::Settings(f));
                }
                _ => {
                    // Clicking outside the modal cancels an active inline edit, or closes Settings.
                    if f.editing.is_some() || f.adding_harness.is_some() {
                        f.editing = None;
                        f.adding_harness = None;
                        state.modal = Some(ModalState::Settings(f));
                    }
                }
            }
        }
        _ => {}
    }
}

fn handle_settings_key(
    key: KeyEvent,
    f: &mut SettingsForm,
    state: &mut AppState,
) -> SettingsOutcome {
    // 1) Inline "add custom harness" input
    if let Some(mut buf) = f.adding_harness.take() {
        match key.code {
            KeyCode::Esc => {
                f.status_msg = None;
            }
            KeyCode::Backspace => {
                buf.pop();
                f.adding_harness = Some(buf);
            }
            KeyCode::Enter => {
                if let Err(e) = f.commit_add_harness(buf.clone()) {
                    f.status_msg = Some((format!("✕ {e}"), true));
                    f.adding_harness = Some(buf);
                }
            }
            KeyCode::Char(c) => {
                buf.push(c);
                f.adding_harness = Some(buf);
            }
            _ => {
                f.adding_harness = Some(buf);
            }
        }
        return SettingsOutcome::Keep;
    }

    // 2) Inline text field editing
    if let Some(mut buf) = f.editing.take() {
        match key.code {
            KeyCode::Esc => {
                f.status_msg = None;
            }
            KeyCode::Backspace => {
                buf.pop();
                f.editing = Some(buf);
            }
            KeyCode::Enter => match f.commit_text_edit(buf.clone()) {
                Ok(projects_changed) => {
                    if projects_changed {
                        state.fleet.projects = f
                            .projects
                            .iter()
                            .map(|(name, dir)| crate::model::ProjectInfo {
                                name: name.clone(),
                                dir: dir.clone(),
                            })
                            .collect();
                    }
                }
                Err(e) => {
                    f.status_msg = Some((format!("✕ {e}"), true));
                    f.editing = Some(buf);
                }
            },
            KeyCode::Char(c) => {
                buf.push(c);
                f.editing = Some(buf);
            }
            _ => {
                f.editing = Some(buf);
            }
        }
        return SettingsOutcome::Keep;
    }

    // 3) Normal Settings navigation & instant-apply controls
    match key.code {
        KeyCode::Esc => return SettingsOutcome::Close,
        KeyCode::Char(',') if key.modifiers.contains(KeyModifiers::ALT) => {
            return SettingsOutcome::Close;
        }
        KeyCode::Char('1') => f.switch_tab(SettingsTab::General),
        KeyCode::Char('2') => f.switch_tab(SettingsTab::Interface),
        KeyCode::Char('3') => f.switch_tab(SettingsTab::Harnesses),
        KeyCode::Char('4') => f.switch_tab(SettingsTab::Projects),
        KeyCode::Char('5') => f.switch_tab(SettingsTab::Voice),
        KeyCode::Tab | KeyCode::Char(']') => f.switch_tab(f.tab.next()),
        KeyCode::BackTab | KeyCode::Char('[') => f.switch_tab(f.tab.prev()),
        KeyCode::Up
            if f.tab == SettingsTab::Projects && key.modifiers.contains(KeyModifiers::SHIFT) =>
        {
            if f.move_selected_project(-1).unwrap_or(false) {
                sync_fleet_projects_from_settings(state, f);
            }
        }
        KeyCode::Down
            if f.tab == SettingsTab::Projects && key.modifiers.contains(KeyModifiers::SHIFT) =>
        {
            if f.move_selected_project(1).unwrap_or(false) {
                sync_fleet_projects_from_settings(state, f);
            }
        }
        KeyCode::Char('K') if f.tab == SettingsTab::Projects => {
            if f.move_selected_project(-1).unwrap_or(false) {
                sync_fleet_projects_from_settings(state, f);
            }
        }
        KeyCode::Char('J') if f.tab == SettingsTab::Projects => {
            if f.move_selected_project(1).unwrap_or(false) {
                sync_fleet_projects_from_settings(state, f);
            }
        }
        KeyCode::Down | KeyCode::Char('j') => f.move_row(1),
        KeyCode::Up | KeyCode::Char('k') => f.move_row(-1),
        KeyCode::Char('t') if f.tab == SettingsTab::General => {
            state.pending_bell = Some(BellKind::Done);
            state.pending_bell_force = true;
            f.status_msg = Some(("♪ Playing Done sonar chime…".into(), false));
        }
        KeyCode::Char('T') if f.tab == SettingsTab::General => {
            state.pending_bell = Some(BellKind::Waiting);
            state.pending_bell_force = true;
            f.status_msg = Some(("♪ Playing Waiting sonar chime…".into(), false));
        }
        KeyCode::Char('a') if f.tab == SettingsTab::Harnesses => {
            f.confirm_delete_harness = None;
            f.adding_harness = Some(String::new());
            f.status_msg = None;
        }
        KeyCode::Char('a') if f.tab == SettingsTab::Projects => {
            return SettingsOutcome::OpenNewProject;
        }
        KeyCode::Char('d') if f.tab == SettingsTab::Harnesses => {
            let name = f.selected_harness_name().to_string();
            if !f.is_selected_harness_custom() {
                f.status_msg = Some((
                    format!("✕ Built-in harness '{name}' cannot be removed."),
                    true,
                ));
            } else if f.confirm_delete_harness.as_deref() == Some(name.as_str()) {
                let _ = f.delete_selected_harness();
            } else {
                f.confirm_delete_harness = Some(name);
            }
        }
        KeyCode::Char('d') if f.tab == SettingsTab::Projects => {
            if let Some((name, _)) = f.selected_project().cloned() {
                if f.confirm_delete_project.as_deref() == Some(name.as_str()) {
                    let active_projects: Vec<String> = state
                        .fleet
                        .streams
                        .values()
                        .filter(|s| s.in_desk)
                        .map(|s| s.project.clone())
                        .collect();
                    if let Ok(removed) = f.delete_selected_project(&active_projects) {
                        state.collapsed_projects.remove(&removed);
                        sync_fleet_projects_from_settings(state, f);
                    }
                } else {
                    f.confirm_delete_project = Some(name);
                }
            }
        }
        KeyCode::Char('o') if f.tab == SettingsTab::Projects => {
            if let Some(path) = config::config_file() {
                if !path.is_file() {
                    let _ = f.apply_cfg_mutation("Created config.json", None, |_| Ok(()));
                }
                match links::open_file_link(
                    &path.to_string_lossy(),
                    state.fleet.desk_connected,
                    &desk_api::desk_url(),
                ) {
                    Ok(browser) => {
                        f.status_msg = Some((format!("✓ Opened config.json in {browser}"), false));
                    }
                    Err(e) => {
                        f.status_msg = Some((format!("✕ {e}"), true));
                    }
                }
            } else {
                f.status_msg = Some(("Config file path unavailable in this session.".into(), true));
            }
        }
        KeyCode::Enter => {
            f.confirm_delete_harness = None;
            f.confirm_delete_project = None;
            if let Some(val) = f.current_text_value() {
                f.editing = Some(val);
                f.status_msg = None;
            } else {
                adjust_setting_row(f, state, 1);
            }
        }
        KeyCode::Left | KeyCode::Char('h') => {
            f.confirm_delete_harness = None;
            f.confirm_delete_project = None;
            adjust_setting_row(f, state, -1);
        }
        KeyCode::Right | KeyCode::Char('l') | KeyCode::Char(' ') => {
            f.confirm_delete_harness = None;
            f.confirm_delete_project = None;
            adjust_setting_row(f, state, 1);
        }
        _ => {
            f.confirm_delete_harness = None;
            f.confirm_delete_project = None;
        }
    }
    SettingsOutcome::Keep
}

fn adjust_setting_row(f: &mut SettingsForm, state: &mut AppState, delta: isize) {
    match (f.tab, f.row) {
        // Tab 1: General & Sound
        (SettingsTab::General, 1) if !f.harness_names.is_empty() => {
            let cur = f.cfg.effective_default_agent();
            let idx = f.harness_names.iter().position(|a| a == &cur).unwrap_or(0);
            let len = f.harness_names.len() as isize;
            let next_idx = ((idx as isize + delta).rem_euclid(len)) as usize;
            let chosen = f.harness_names[next_idx].clone();
            let _ = f.apply_cfg_mutation(&format!("Default harness → {chosen}"), None, |cfg| {
                cfg.default_agent = Some(chosen);
                Ok(())
            });
        }
        (SettingsTab::General, 2) => {
            let next = !f.cfg.default_worktree;
            let lbl = if next { "On" } else { "Off" };
            let _ = f.apply_cfg_mutation(&format!("Default worktree → {lbl}"), None, |cfg| {
                cfg.default_worktree = next;
                Ok(())
            });
        }
        (SettingsTab::General, 3) => {
            let next_enabled = !f.cfg.sound.enabled;
            let lbl = if next_enabled { "On" } else { "Muted" };
            if f.apply_cfg_mutation(&format!("Notification chime → {lbl}"), None, |cfg| {
                cfg.sound.enabled = next_enabled;
                Ok(())
            })
            .is_ok()
            {
                state.sound_muted = !next_enabled;
            }
        }
        (SettingsTab::General, 4) => {
            let step = (f.cfg.sound.volume * 10.0).round() as isize + delta;
            let clamped = step.clamp(0, 10) as f32 / 10.0;
            let pct = (clamped * 100.0).round() as usize;
            if f.apply_cfg_mutation(&format!("Chime volume → {pct}%"), None, |cfg| {
                cfg.sound.volume = clamped;
                Ok(())
            })
            .is_ok()
            {
                state.pending_sound_volume = Some(clamped);
            }
        }
        (SettingsTab::General, 5) => {
            let next = !f.cfg.sound.background_only;
            let lbl = if next { "On" } else { "Off" };
            if f.apply_cfg_mutation(&format!("Background-only chime → {lbl}"), None, |cfg| {
                cfg.sound.background_only = next;
                Ok(())
            })
            .is_ok()
            {
                state.sound_background_only = next;
            }
        }
        (SettingsTab::General, 6) => {
            if config::UserConfig::update_check_env_disabled() {
                f.status_msg = Some((
                    "✕ Disabled via DESK_NO_UPDATE_CHECK environment variable".into(),
                    true,
                ));
            } else {
                let next = !f.cfg.update_check_pref();
                let lbl = if next { "On" } else { "Off" };
                if f.apply_cfg_mutation(&format!("Update check → {lbl}"), None, |cfg| {
                    cfg.update_check = Some(next);
                    Ok(())
                })
                .is_ok()
                    && !next
                {
                    state.fleet.update_available = None;
                }
            }
        }

        // Tab 2: Interface & Files
        (SettingsTab::Interface, 0) => {
            f.show_rail = !f.show_rail;
            state.show_rail = f.show_rail;
            persist_workspace_now(state);
            let lbl = if f.show_rail { "Shown" } else { "Hidden" };
            f.status_msg = Some((format!("✓ Left rail → {lbl}"), false));
        }
        (SettingsTab::Interface, 1) => {
            f.show_inspector = !f.show_inspector;
            state.show_inspector = f.show_inspector;
            persist_workspace_now(state);
            let lbl = if f.show_inspector { "Shown" } else { "Hidden" };
            f.status_msg = Some((format!("✓ Inspector → {lbl}"), false));
        }
        (SettingsTab::Interface, 2) => {
            let choices: [Option<usize>; 4] = [None, Some(2), Some(3), Some(4)];
            let cur = choices.iter().position(|c| *c == f.wall_cols).unwrap_or(0);
            let next = ((cur as isize + delta).rem_euclid(choices.len() as isize)) as usize;
            f.wall_cols = choices[next];
            state.wall_cols = f.wall_cols;
            persist_workspace_now(state);
            let lbl = match f.wall_cols {
                None => "Auto".into(),
                Some(n) => format!("{n} cols"),
            };
            f.status_msg = Some((format!("✓ Wall grid → {lbl}"), false));
        }
        (SettingsTab::Interface, 3) => {
            let cur = f.cfg.effective_bidi_mode();
            let idx = config::BIDI_MODES
                .iter()
                .position(|m| *m == cur)
                .unwrap_or(0);
            let next =
                ((idx as isize + delta).rem_euclid(config::BIDI_MODES.len() as isize)) as usize;
            let chosen = config::BIDI_MODES[next];
            let _ = f.apply_cfg_mutation(&format!("BiDi reordering → {chosen}"), None, |cfg| {
                cfg.bidi = if chosen == "auto" {
                    None
                } else {
                    Some(chosen.into())
                };
                Ok(())
            });
        }
        (SettingsTab::Interface, 4) => {
            let cur = f.cfg.effective_code_opener();
            let idx = config::CODE_OPENERS
                .iter()
                .position(|m| *m == cur)
                .unwrap_or(0);
            let next =
                ((idx as isize + delta).rem_euclid(config::CODE_OPENERS.len() as isize)) as usize;
            let chosen = config::CODE_OPENERS[next];
            let _ = f.apply_cfg_mutation(&format!("Code file clicks → {chosen}"), None, |cfg| {
                cfg.files.code_opener = if chosen == "browser" {
                    None
                } else {
                    Some(chosen.into())
                };
                Ok(())
            });
        }
        (SettingsTab::Interface, 7) => {
            state.rail_width = None;
            state.inspector_width = None;
            state.shell_height = None;
            persist_workspace_now(state);
            f.status_msg = Some(("✓ Reset pane sizes to defaults".into(), false));
        }

        // Tab 3: Harnesses
        (SettingsTab::Harnesses, 0) if !f.harness_names.is_empty() => {
            let len = f.harness_names.len() as isize;
            f.harness_idx = ((f.harness_idx as isize + delta).rem_euclid(len)) as usize;
            f.status_msg = None;
        }
        (SettingsTab::Harnesses, 5) => {
            let name = f.selected_harness_name().to_string();
            let next = !f
                .cfg
                .harnesses
                .get(&name)
                .and_then(|h| h.claude_like)
                .unwrap_or(name == "claude");
            let name_for_cfg = name.clone();
            let _ = f.apply_cfg_mutation(
                &format!("{name}: claude_like → {next}"),
                Some(&name),
                |cfg| {
                    cfg.harnesses.entry(name_for_cfg).or_default().claude_like = Some(next);
                    Ok(())
                },
            );
        }
        (SettingsTab::Harnesses, 6) => {
            let name = f.selected_harness_name().to_string();
            let next = !f.cfg.harness_supports_worktree(&name);
            let name_for_cfg = name.clone();
            let _ =
                f.apply_cfg_mutation(&format!("{name}: worktree → {next}"), Some(&name), |cfg| {
                    cfg.harnesses.entry(name_for_cfg).or_default().worktree = Some(next);
                    Ok(())
                });
        }
        (SettingsTab::Harnesses, 7) => {
            let name = f.selected_harness_name().to_string();
            let next = !f.cfg.harness_native_bidi(&name);
            let name_for_cfg = name.clone();
            let _ = f.apply_cfg_mutation(
                &format!("{name}: native_bidi → {next}"),
                Some(&name),
                |cfg| {
                    cfg.harnesses.entry(name_for_cfg).or_default().native_bidi = Some(next);
                    Ok(())
                },
            );
        }
        (SettingsTab::Harnesses, 8) => {
            let name = f.selected_harness_name().to_string();
            let next = if f
                .cfg
                .harnesses
                .get(&name)
                .and_then(|h| h.exclusive_slot.as_deref())
                == Some("gpu")
            {
                None
            } else {
                Some("gpu".to_string())
            };
            let lbl = next.as_deref().unwrap_or("none").to_string();
            let name_for_cfg = name.clone();
            let _ = f.apply_cfg_mutation(
                &format!("{name}: exclusive_slot → {lbl}"),
                Some(&name),
                |cfg| {
                    cfg.harnesses
                        .entry(name_for_cfg)
                        .or_default()
                        .exclusive_slot = next;
                    Ok(())
                },
            );
        }

        // Tab 4: Projects (cycle project accent color!)
        (SettingsTab::Projects, r) => {
            if let Some((name, _)) = f.projects.get(r).cloned() {
                let cur = f
                    .cfg
                    .project_colors
                    .get(&name)
                    .map(String::as_str)
                    .unwrap_or("auto");
                let idx = config::PROJECT_COLOR_CHOICES
                    .iter()
                    .position(|c| *c == cur)
                    .unwrap_or(0);
                let next = ((idx as isize + delta)
                    .rem_euclid(config::PROJECT_COLOR_CHOICES.len() as isize))
                    as usize;
                let chosen = config::PROJECT_COLOR_CHOICES[next];
                let _ = f.apply_cfg_mutation(&format!("{name} color → {chosen}"), None, |cfg| {
                    if chosen == "auto" {
                        cfg.project_colors.remove(&name);
                    } else {
                        cfg.project_colors.insert(name, chosen.into());
                    }
                    Ok(())
                });
            }
        }

        // Tab 5: Voice Notes (Gemini transcription settings)
        (SettingsTab::Voice, 0) => {
            let next = !f.cfg.voice.enabled;
            let _ = f.apply_cfg_mutation(
                if next {
                    "Voice notes enabled"
                } else {
                    "Voice notes disabled"
                },
                None,
                |cfg| {
                    cfg.voice.enabled = next;
                    Ok(())
                },
            );
        }
        (SettingsTab::Voice, 1) => {
            const PROVIDERS: &[&str] = &["openrouter", "gemini", "whisper-local"];
            let cur = f.cfg.voice.effective_provider();
            let idx = PROVIDERS.iter().position(|p| *p == cur).unwrap_or(0);
            let next_idx = ((idx as isize + delta).rem_euclid(PROVIDERS.len() as isize)) as usize;
            let next = PROVIDERS[next_idx];
            let _ = f.apply_cfg_mutation(&format!("Voice provider → {next}"), None, |cfg| {
                cfg.voice.api_key = None;
                cfg.voice.provider = if next == config::DEFAULT_VOICE_PROVIDER {
                    None
                } else {
                    Some(next.into())
                };
                if let Some(ref m) = cfg.voice.model
                    && (next == "whisper-local"
                        || cur == "whisper-local"
                        || (next == "gemini" && m.starts_with("google/"))
                        || (next == "openrouter" && !m.contains('/')))
                {
                    cfg.voice.model = None;
                }
                Ok(())
            });
        }
        (SettingsTab::Voice, 2) => {
            let presets: &[&str] = match f.cfg.voice.effective_provider() {
                "gemini" => &[
                    "gemini-2.5-flash",
                    "gemini-2.5-flash-lite",
                    "gemini-3-flash-preview",
                ],
                "whisper-local" => &["whisper-1"],
                _ => &[
                    "google/gemini-3.8-flash",
                    "google/gemini-3.7-flash",
                    "google/gemini-3.5-flash-lite",
                    "google/gemini-2.5-flash-lite",
                ],
            };
            let cur = f.cfg.voice.effective_model();
            let idx = presets.iter().position(|p| *p == cur).unwrap_or(0);
            let next = ((idx as isize + delta).rem_euclid(presets.len() as isize)) as usize;
            let chosen = presets[next];
            let _ = f.apply_cfg_mutation(&format!("Voice model → {chosen}"), None, |cfg| {
                cfg.voice.model = Some(chosen.into());
                Ok(())
            });
        }
        (SettingsTab::Voice, 4) => {
            const LANGS: &[&str] = &["auto", "en", "ar-EG"];
            let cur = f.cfg.voice.effective_language();
            let idx = LANGS.iter().position(|l| *l == cur).unwrap_or(0);
            let next = ((idx as isize + delta).rem_euclid(LANGS.len() as isize)) as usize;
            let chosen = LANGS[next];
            let _ = f.apply_cfg_mutation(&format!("Voice language → {chosen}"), None, |cfg| {
                cfg.voice.language = if chosen == "auto" {
                    None
                } else {
                    Some(chosen.into())
                };
                Ok(())
            });
        }
        (SettingsTab::Voice, 6) => {
            let mut choices: Vec<String> = vec!["auto".to_string()];
            choices.extend(f.voice_devices.iter().cloned());
            let cur = f
                .cfg
                .voice
                .input_device
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("auto");
            let idx = choices.iter().position(|c| c == cur).unwrap_or(0);
            let next = ((idx as isize + delta).rem_euclid(choices.len() as isize)) as usize;
            let chosen = choices[next].clone();
            let _ = f.apply_cfg_mutation(&format!("Voice mic → {chosen}"), None, |cfg| {
                cfg.voice.input_device = if chosen == "auto" { None } else { Some(chosen) };
                Ok(())
            });
        }
        (SettingsTab::Voice, 7) => {
            let next = !f.cfg.voice.auto_send;
            let _ = f.apply_cfg_mutation(
                if next {
                    "Voice auto-send: On"
                } else {
                    "Voice auto-send: Off (paste for review)"
                },
                None,
                |cfg| {
                    cfg.voice.auto_send = next;
                    Ok(())
                },
            );
        }
        (SettingsTab::Voice, 8) => {
            const CAPS: &[u32] = &[60, 120, 180, 300];
            let cur = f.cfg.voice.effective_max_seconds();
            let idx = CAPS.iter().position(|&c| c == cur).unwrap_or(1);
            let next = ((idx as isize + delta).rem_euclid(CAPS.len() as isize)) as usize;
            let chosen = CAPS[next];
            let _ =
                f.apply_cfg_mutation(&format!("Voice max duration → {chosen}s"), None, |cfg| {
                    cfg.voice.max_seconds = if chosen == config::DEFAULT_VOICE_MAX_SECS {
                        None
                    } else {
                        Some(chosen)
                    };
                    Ok(())
                });
        }
        _ => {}
    }
}

fn open_resume_chat_modal(
    state: &mut AppState,
    workers: &Workers,
    preferred_project: Option<&str>,
) {
    let rail_proj = if preferred_project.is_none() && state.focus == FocusTarget::Rail {
        let rows = state
            .fleet
            .rail_rows(&state.rail_filter, &state.collapsed_projects);
        match rows.get(state.rail_cursor) {
            Some(RailRow::ProjectHeader { name, .. }) => Some(name.clone()),
            Some(RailRow::Stream(id) | RailRow::AttentionStream(id)) => {
                state.fleet.streams.get(id).map(|s| s.project.clone())
            }
            _ => None,
        }
    } else {
        None
    };
    let form = ResumeChatForm::for_state(state, preferred_project.or(rail_proj.as_deref()));
    state.modal = Some(ModalState::ResumeChat(form));
    let _ = workers.action_tx.try_send(ActionCmd::LoadSavedChats);
}

fn jump_next_urgent(state: &mut AppState) {
    if let Some(id) = state.fleet.next_urgent(state.active_stream_id()) {
        state.open_stream(&id);
    } else {
        state.toast = Some(Toast::info("Nothing needs you right now."));
    }
}

fn has_two_digit_stream_with_prefix(fleet: &crate::model::Fleet, prefix: usize) -> bool {
    let lo = prefix * 10;
    let hi = lo + 9;
    fleet
        .streams
        .values()
        .any(|s| s.number.is_some_and(|n| (lo..=hi).contains(&n)))
}

fn jump_by_number(state: &mut AppState, num: usize) {
    if let Some(id) = state.fleet.by_number(num).map(|s| s.id.clone()) {
        state.open_stream(&id);
    } else {
        state.toast = Some(Toast::info(format!("No stream #{num}")));
    }
}

fn move_focus_split(state: &mut AppState, delta: isize) {
    if state.slots.len() > 1
        && matches!(
            state.mode,
            WorkspaceMode::SplitVertical | WorkspaceMode::SplitHorizontal
        )
    {
        let len = state.slots.len() as isize;
        state.active_slot = ((state.active_slot as isize + delta).rem_euclid(len)) as usize;
        state.rail_skim_force = false;
        state.focus = FocusTarget::Stage(state.active_slot);
    } else if delta < 0 {
        state.focus_rail();
    } else {
        state.rail_skim_force = false;
        state.focus = FocusTarget::Stage(state.active_slot);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::{GitFileStatus, GitSnapshot};
    use crate::model::{
        HeldRequest, ProjectInfo, QuestionItem, QuestionOption, StreamInfo, derive_state_label,
    };
    use crate::wall_poller::parse_ansi_safe;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    #[test]
    fn empty_workspace_offers_a_project_at_phone_width() {
        let mut state = AppState::new(WorkspaceMode::Focus, false, None);
        assert!(matches!(
            new_stream_dialog(&state),
            ModalState::NewProject(_)
        ));
        let (tx, _rx) = bounded(4);
        let mut pool = PtyPool::new(1, None, tx);
        for width in [41, 130] {
            let mut term = Terminal::new(TestBackend::new(width, 23)).unwrap();
            term.draw(|f| {
                ui::draw(f, &mut state, &mut pool);
            })
            .unwrap();
            let screen: String = term
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|c| c.symbol())
                .collect();
            assert!(screen.contains("Alt+n Add project"), "{screen}");
        }
        assert!(matches!(
            new_stream_dialog(&sample_state()),
            ModalState::NewStream(_)
        ));
    }

    fn sample_state() -> AppState {
        let mut st = AppState::new(WorkspaceMode::Focus, false, None);
        st.fleet.projects = vec![
            ProjectInfo {
                name: "acme".into(),
                dir: "/work/acme".into(),
            },
            ProjectInfo {
                name: "desk".into(),
                dir: "/work/desk".into(),
            },
            ProjectInfo {
                name: "webapp".into(),
                dir: "/work/webapp".into(),
            },
        ];
        let mk =
            |id: &str, proj: &str, name: &str, num: usize, agent: &str, state: &str| StreamInfo {
                id: id.into(),
                project: proj.into(),
                name: name.into(),
                number: Some(num),
                agent: agent.into(),
                state: state.into(),
                state_label: derive_state_label(state).into(),
                in_desk: true,
                attached: false,
                touched_at: None,
                finished_at: None,
                dir: Some(format!("/work/{proj}")),
                title: None,
                doing: Some("Running tests".into()),
                limit: None,
                background: false,
                runner: Some("tmux".into()),
                pane: Some(format!("%{num}")),
                steerable: false,
                recent: vec![],
                tmux_session: None,
                worktree: None,
                busy_since: None,
                finished_epoch: None,
                pane_in_mode: false,
                session_created: None,
            };
        st.fleet.upsert_stream(mk(
            "acme/watch",
            "acme",
            "watch",
            1,
            "claude",
            "needs you: question",
        ));
        st.fleet
            .upsert_stream(mk("desk/improve", "desk", "improve", 2, "agy", "busy"));
        st.fleet
            .upsert_stream(mk("webapp/build", "webapp", "build", 3, "claude", "idle"));
        st.fleet.desk_connected = true;
        st.ensure_slot_populated(Some("acme/watch"));
        st
    }

    #[test]
    fn renders_cleanly_across_all_responsive_breakpoints() {
        let sizes = [(283, 55), (160, 45), (100, 32), (55, 30), (36, 24)];
        for (w, h) in sizes {
            let mut st = sample_state();
            let (tx, _rx) = bounded(8);
            let mut pool = PtyPool::new(2, None, tx);
            let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
            let mut rendered_areas = None;
            term.draw(|f| {
                rendered_areas = Some(ui::draw(f, &mut st, &mut pool).0);
            })
            .unwrap();

            let areas = rendered_areas.unwrap();
            let buf = term.backend().buffer();
            let top_text: String = (0..w).map(|x| buf[(x, 0)].symbol()).collect();
            assert!(
                top_text.contains("DESK"),
                "size {w}x{h} missing DESK brand: {top_text}"
            );

            if w >= 200 {
                assert!(areas.rail.is_some());
                assert!(areas.inspector.is_some());
                assert_eq!(areas.stage_slots.len(), 1);
            } else if w >= 85 {
                assert!(areas.rail.is_some());
                assert_eq!(areas.stage_slots.len(), 1);
            } else {
                assert!(areas.rail.is_none());
                assert_eq!(areas.stage_slots.len(), 1);
            }
        }
    }

    #[test]
    fn multi_pane_split_mounts_distinct_streams_on_ultrawide() {
        let mut st = sample_state();
        st.add_split(WorkspaceMode::SplitVertical);
        st.add_split(WorkspaceMode::SplitVertical);
        assert_eq!(st.slots.len(), 3);

        let (tx, _rx) = bounded(8);
        let mut pool = PtyPool::new(4, None, tx);
        let mut term = Terminal::new(TestBackend::new(283, 55)).unwrap();
        let mut areas = None;
        term.draw(|f| {
            areas = Some(ui::draw(f, &mut st, &mut pool).0);
        })
        .unwrap();
        assert_eq!(areas.unwrap().stage_slots.len(), 3);
    }

    #[test]
    fn wall_renders_live_ansi_tiles_and_targets_only_visible_steerable_panes() {
        let mut st = sample_state();
        st.mode = WorkspaceMode::Wall;
        for s in st.fleet.streams.values_mut() {
            s.steerable = true;
        }
        st.wall_tiles.insert(
            "acme/watch".into(),
            parse_ansi_safe("\x1b[38;2;244;183;64mWaiting for approval\x1b[0m\n1. Yes\n2. No"),
        );

        let (tx, _rx) = bounded(8);
        let mut pool = PtyPool::new(2, None, tx);
        let mut term = Terminal::new(TestBackend::new(283, 55)).unwrap();
        let mut plan = WallPlan::default();
        term.draw(|f| {
            plan = ui::draw(f, &mut st, &mut pool).1;
        })
        .unwrap();

        assert!(plan.active);
        assert_eq!(plan.targets.len(), 3);
        assert!(plan.targets[0].fast);
        let rendered: String = term
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(rendered.contains("WALL"));
        assert!(rendered.contains("Waiting for approval"));
    }

    #[test]
    fn inspector_renders_held_question_second_opinion_and_git_diff_tab() {
        let mut st = sample_state();
        st.fleet.upsert_request(HeldRequest {
            id: "req-1".into(),
            stream_id: "acme/watch".into(),
            status: "waiting".into(),
            questions: vec![QuestionItem {
                question: "Deploy hotfix?".into(),
                header: Some("Deploy".into()),
                multi_select: false,
                options: vec![
                    QuestionOption {
                        label: "Yes".into(),
                        description: None,
                    },
                    QuestionOption {
                        label: "No".into(),
                        description: None,
                    },
                ],
            }],
            default_answers: None,
            deadline_at: None,
            waits_because: Some("deploy".into()),
            second_opinion: Some("Prefer No until tests pass".into()),
            second_agrees: Some(false),
            inserted_at: None,
        });
        st.git_cache.insert(
            "/work/acme".into(),
            GitSnapshot {
                refreshed: None,
                dir: "/work/acme".into(),
                is_repo: true,
                branch: "fix/watch".into(),
                ahead: 1,
                behind: 0,
                files: vec![GitFileStatus {
                    xy: "M ".into(),
                    path: "src/app.ts".into(),
                }],
                diff_lines: vec!["@@ -1,2 +1,2 @@".into(), "+fixed line".into()],
                commits: vec!["abc1234 Fix watcher".into()],
            },
        );

        let (tx, _rx) = bounded(8);
        let mut pool = PtyPool::new(2, None, tx);
        let mut term = Terminal::new(TestBackend::new(283, 55)).unwrap();

        term.draw(|f| {
            let _ = ui::draw(f, &mut st, &mut pool);
        })
        .unwrap();
        let ov_text: String = term
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(ov_text.contains("Deploy hotfix?"));
        assert!(ov_text.contains("Prefer No until tests pass"));

        st.inspector_tab = InspectorTab::GitDiff;
        term.draw(|f| {
            let _ = ui::draw(f, &mut st, &mut pool);
        })
        .unwrap();
        let diff_text: String = term
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(diff_text.contains("fix/watch"));
        assert!(diff_text.contains("+fixed line"));
    }

    #[test]
    fn modals_and_command_palette_render_and_validate() {
        let mut st = sample_state();
        let (tx, _rx) = bounded(8);
        let mut pool = PtyPool::new(2, None, tx);
        let mut term = Terminal::new(TestBackend::new(160, 45)).unwrap();

        // 1) NewStream modal warns about shared folder and rejects duplicates
        let mut form = NewStreamForm::for_state(&st, Some("acme"));
        form.name = "watch".into();
        assert!(form.validate(&st).is_err());
        form.name = "fresh-task".into();
        assert!(form.validate(&st).is_ok());
        st.modal = Some(ModalState::NewStream(form));
        term.draw(|f| {
            let _ = ui::draw(f, &mut st, &mut pool);
        })
        .unwrap();
        let txt: String = term
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(txt.contains("New Stream"));
        assert!(txt.contains("fresh-task"));
        assert!(txt.contains("consider Worktree"));

        // 2) Close modal shows busy warning on Needs you stream
        open_close_modal(&mut st);
        term.draw(|f| {
            let _ = ui::draw(f, &mut st, &mut pool);
        })
        .unwrap();
        let close_txt: String = term
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(close_txt.contains("Agent is currently Needs you"));
        assert!(close_txt.contains("[p]"));
        assert!(close_txt.contains("[d]"));

        // 3) Command palette filters both streams and commands
        let mut pal = PaletteState::new();
        pal.query = "improve".into();
        let items = pal.filtered_items(&st);
        assert!(items.iter().any(|i| i.label.contains("desk/improve")));
        st.modal = Some(ModalState::Palette(pal));
        term.draw(|f| {
            let _ = ui::draw(f, &mut st, &mut pool);
        })
        .unwrap();
        let pal_txt: String = term
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(pal_txt.contains("Command Palette"));
        assert!(pal_txt.contains("desk/improve"));
    }

    #[test]
    fn alt_m_is_never_intercepted_from_focused_agent() {
        let mut st = sample_state();
        let (a_tx, _a_rx) = bounded(4);
        let (g_tx, _g_rx) = bounded(4);
        let workers = Workers {
            action_tx: a_tx,
            git_tx: g_tx,
        };
        let (p_tx, _p_rx) = bounded(4);
        let mut pool = PtyPool::new(2, None, p_tx);

        handle_key(
            KeyEvent::new(KeyCode::Char('m'), KeyModifiers::ALT),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert!(st.modal.is_none());
        assert_eq!(st.mode, WorkspaceMode::Focus);
        assert!(!st.should_quit);
    }

    #[test]
    fn focus_mode_renders_selected_stream_in_both_stage_and_inspector_after_split() {
        let mut st = sample_state();
        let (a_tx, _a_rx) = bounded(4);
        let (g_tx, _g_rx) = bounded(4);
        let workers = Workers {
            action_tx: a_tx,
            git_tx: g_tx,
        };
        let (p_tx, _p_rx) = bounded(4);
        let mut pool = PtyPool::new(4, None, p_tx);

        // Enter split (2 slots: acme/watch in slot 0, desk/improve in slot 1, active_slot = 1)
        st.add_split(WorkspaceMode::SplitVertical);
        assert_eq!(st.slots.len(), 2);
        assert_eq!(st.active_slot, 1);

        // Return to Focus mode and select webapp/build — BOTH center Stage AND right Inspector must show webapp/build!
        st.mode = WorkspaceMode::Focus;
        st.open_stream("webapp/build");

        let mut term = Terminal::new(TestBackend::new(283, 55)).unwrap();
        term.draw(|f| {
            let _ = ui::draw(f, &mut st, &mut pool);
        })
        .unwrap();

        let buf = term.backend().buffer();
        // Center stage sits in cols 38..223; right inspector sits in cols 223..283.
        let stage_top: String = (38..223).map(|x| buf[(x, 1)].symbol()).collect();
        let insp_text: String = (0..10)
            .flat_map(|y| (223..283).map(move |x| buf[(x, y)].symbol()))
            .collect();
        assert!(
            stage_top.contains("webapp/build"),
            "Center stage stuck on wrong stream! stage_top={stage_top:?}"
        );
        assert!(
            insp_text.contains("webapp/build"),
            "Inspector missing webapp/build! insp_text={insp_text:?}"
        );
        let _ = workers;
    }

    #[test]
    fn ctrl_space_s_navigates_every_stream_without_collapsing_projects_or_doing_nothing() {
        let mut st = sample_state();
        let (a_tx, _a_rx) = bounded(4);
        let (g_tx, _g_rx) = bounded(4);
        let workers = Workers {
            action_tx: a_tx,
            git_tx: g_tx,
        };
        let (p_tx, _p_rx) = bounded(4);
        let mut pool = PtyPool::new(4, None, p_tx);

        // Start focused on desk/improve.
        st.open_stream("desk/improve");

        // Press Ctrl+Space then s to focus the left rail.
        handle_key(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        handle_key(
            KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert_eq!(st.focus, FocusTarget::Rail);

        // Cursor must already sit on a real stream (desk/improve), NOT a header!
        let rows = st.fleet.rail_rows(&st.rail_filter, &st.collapsed_projects);
        assert_eq!(
            rows.get(st.rail_cursor),
            Some(&RailRow::Stream("desk/improve".into())),
            "rail_cursor did not sync to active stream; landed on {:?}",
            rows.get(st.rail_cursor)
        );

        // Pressing Down + Enter repeatedly must reach every stream and NEVER collapse any project.
        let mut visited = std::collections::HashSet::new();
        for _ in 0..6 {
            handle_key(
                KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
                &mut st,
                &mut pool,
                &workers,
                None,
            );
            handle_key(
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                &mut st,
                &mut pool,
                &workers,
                None,
            );
            assert_eq!(
                st.focus,
                FocusTarget::Stage(st.active_slot),
                "Enter in rail did nothing instead of opening a stream!"
            );
            assert!(
                st.collapsed_projects.is_empty(),
                "Enter accidentally collapsed a project: {:?}",
                st.collapsed_projects
            );
            if let Some(id) = st.active_stream_id() {
                visited.insert(id.to_string());
            }
            // Re-enter rail for next step
            handle_key(
                KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
                &mut st,
                &mut pool,
                &workers,
                None,
            );
            handle_key(
                KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE),
                &mut st,
                &mut pool,
                &workers,
                None,
            );
        }
        assert!(
            visited.contains("acme/watch"),
            "missed acme/watch: {visited:?}"
        );
        assert!(
            visited.contains("desk/improve"),
            "missed desk/improve: {visited:?}"
        );
        assert!(
            visited.contains("webapp/build"),
            "missed webapp/build: {visited:?}"
        );
    }

    #[test]
    fn apply_sync_preserves_hovered_rail_stream_across_reordering() {
        let mut st = sample_state();
        st.focus_rail();
        st.sync_rail_cursor_to(Some("webapp/build"));
        assert_eq!(
            st.rail_stream_id_at(st.rail_cursor).as_deref(),
            Some("webapp/build")
        );

        // Simulate a 2s snapshot update that injects a new urgent stream at the top of the rail,
        // shifting every row index downward.
        let mut updated = st.fleet.streams.values().cloned().collect::<Vec<_>>();
        let mut urgent = updated[0].clone();
        urgent.id = "alpha/urgent".into();
        urgent.project = "alpha".into();
        urgent.name = "urgent".into();
        urgent.state_label = "Needs you".into();
        urgent.state = "needs you".into();
        updated.push(urgent);

        let (a_tx, _a_rx) = bounded(4);
        let (g_tx, _g_rx) = bounded(4);
        let workers = Workers {
            action_tx: a_tx,
            git_tx: g_tx,
        };

        apply_sync(
            SyncEvent::Snapshot(crate::model::CockpitSnapshot {
                streams: updated,
                projects: st.fleet.projects.clone(),
                ..Default::default()
            }),
            &mut st,
            &workers,
        );

        assert_eq!(
            st.rail_stream_id_at(st.rail_cursor).as_deref(),
            Some("webapp/build"),
            "2s sync refresh shifted hovered rail cursor onto a different row!"
        );
    }

    #[test]
    fn cockpit_renders_arabic_diffs_and_overview_in_visual_bidi_order() {
        let mut st = sample_state();
        st.inspector_tab = InspectorTab::GitDiff;
        st.git_cache.insert(
            "/work/acme".into(),
            GitSnapshot {
                refreshed: None,
                dir: "/work/acme".into(),
                is_repo: true,
                branch: "main".into(),
                ahead: 0,
                behind: 0,
                files: vec![GitFileStatus {
                    xy: "M".into(),
                    path: "offer.test.tsx".into(),
                }],
                diff_lines: vec![
                    r#"+  { id: "s-dip", name: "دبلومة التسويق 3 في 1", price: 500 }"#.into(),
                    r#"+  { id: "s-other", name: "كورس تاني", price: 1000 }"#.into(),
                ],
                commits: vec!["abc1234 fix: دبلومة التسويق".into()],
            },
        );

        let (tx, _rx) = bounded(4);
        let mut pool = PtyPool::new(2, None, tx);
        let mut term = Terminal::new(TestBackend::new(283, 55)).unwrap();
        let mut insp_area = None;
        term.draw(|f| {
            let (areas, _) = ui::draw(f, &mut st, &mut pool);
            // Force unconditional pass in case test env disables auto-bidi.
            if !crate::bidi::is_enabled() {
                crate::bidi::reorder_buffer_always(f.buffer_mut());
            }
            insp_area = areas.inspector;
        })
        .unwrap();

        let insp = insp_area.expect("inspector visible on 283x55");
        let buf = term.backend().buffer();
        let mut insp_text = String::new();
        for y in insp.y..insp.y + insp.height {
            for x in insp.x..insp.x + insp.width {
                insp_text.push_str(buf[(x, y)].symbol());
            }
            insp_text.push('\n');
        }
        assert!(
            insp_text.contains(r#""1 يف 3 قيوستلا ةمولبد""#),
            "Arabic diff line 1 not reordered for visual RTL! insp_text={insp_text}"
        );
        assert!(
            insp_text.contains(r#""ينات سروك""#),
            "Arabic diff line 2 not reordered for visual RTL! insp_text={insp_text}"
        );
        assert!(
            insp_text.contains("abc1234 fix: قيوستلا ةمولبد"),
            "Arabic commit line not reordered! insp_text={insp_text}"
        );
        // Right inspector vertical border must stay intact on every interior row.
        for y in insp.y + 1..insp.y + insp.height - 1 {
            assert_eq!(buf[(insp.x, y)].symbol(), "│");
            assert_eq!(buf[(insp.x + insp.width - 1, y)].symbol(), "│");
        }
    }

    #[test]
    fn mouse_drag_and_multiclick_select_and_extract_logical_text_within_pane_only() {
        let mut st = sample_state();
        st.inspector_tab = InspectorTab::GitDiff;
        st.git_cache.insert(
            "/work/acme".into(),
            GitSnapshot {
                refreshed: None,
                dir: "/work/acme".into(),
                is_repo: true,
                branch: "main".into(),
                ahead: 0,
                behind: 0,
                files: vec![GitFileStatus {
                    xy: "M".into(),
                    path: "src/offer.test.tsx".into(),
                }],
                diff_lines: vec![
                    r#"+  { id: "s-dip", name: "دبلومة التسويق 3 في 1" }"#.into(),
                    r#"+  { id: "s-other", name: "كورس تاني" }"#.into(),
                ],
                commits: vec![],
            },
        );

        let (tx, _rx) = bounded(4);
        let mut pool = PtyPool::new(2, None, tx);
        let mut term = Terminal::new(TestBackend::new(283, 55)).unwrap();
        let mut areas_out = None;
        term.draw(|f| {
            areas_out = Some(ui::draw(f, &mut st, &mut pool).0);
        })
        .unwrap();
        let areas = areas_out.unwrap();
        let insp = areas.inspector.expect("inspector present");

        // Locate the two diff rows inside the logical buffer.
        let logical = st.last_logical_buf.as_ref().expect("logical buffer saved");
        let mut diff_row1 = None;
        let mut diff_row2 = None;
        for y in insp.y + 2..insp.y + insp.height - 1 {
            let mut row_s = String::new();
            for x in insp.x + 1..insp.x + insp.width - 1 {
                row_s.push_str(logical[(x, y)].symbol());
            }
            if row_s.contains("s-dip") {
                diff_row1 = Some(y);
            } else if row_s.contains("s-other") {
                diff_row2 = Some(y);
            }
        }
        let y1 = diff_row1.expect("found diff row 1");
        let y2 = diff_row2.expect("found diff row 2");

        // 1) Drag from start of row 1 past the left border into Stage -> MUST clamp inside Inspector!
        let mk_mouse = |kind, column, row| MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };
        let (a_tx, _a_rx) = bounded(4);
        let (g_tx, _g_rx) = bounded(4);
        let workers = Workers {
            action_tx: a_tx,
            git_tx: g_tx,
        };
        handle_mouse(
            mk_mouse(MouseEventKind::Down(MouseButton::Left), insp.x + 1, y1),
            &mut st,
            &mut pool,
            &workers,
            Some(&areas),
        );
        handle_mouse(
            mk_mouse(MouseEventKind::Drag(MouseButton::Left), insp.x + 48, y2),
            &mut st,
            &mut pool,
            &workers,
            Some(&areas),
        );
        handle_mouse(
            mk_mouse(MouseEventKind::Up(MouseButton::Left), insp.x + 48, y2),
            &mut st,
            &mut pool,
            &workers,
            Some(&areas),
        );

        let sel = st
            .selection
            .as_ref()
            .expect("selection remains highlighted after copy");
        assert!(sel.active && !sel.dragging);
        let extracted = sel.extract_text(st.last_logical_buf.as_ref().unwrap());
        assert!(
            extracted.contains("دبلومة التسويق 3 في 1"),
            "logical Arabic lost: {extracted:?}"
        );
        assert!(
            extracted.contains("كورس تاني"),
            "second line Arabic lost: {extracted:?}"
        );
        assert!(
            !extracted.contains('│'),
            "selection bled across panel border: {extracted:?}"
        );
        assert!(
            st.toast
                .as_ref()
                .is_some_and(|t| t.text.contains("Copied 2 lines")),
            "missing copy toast: {:?}",
            st.toast
        );

        // 2) Re-draw and verify selection cells are visually highlighted while border is untouched.
        term.draw(|f| {
            ui::draw(f, &mut st, &mut pool);
        })
        .unwrap();
        let buf = term.backend().buffer();
        assert_eq!(
            buf[(insp.x + 2, y1)].bg,
            ratatui::style::Color::Rgb(0x2B, 0x4C, 0x7E)
        );
        assert_ne!(
            buf[(insp.x, y1)].bg,
            ratatui::style::Color::Rgb(0x2B, 0x4C, 0x7E)
        );

        // 3) Double-click on "src/offer.test.tsx" selects the exact path word cleanly.
        let mut path_pos = None;
        for y in insp.y + 2..insp.y + insp.height - 1 {
            let mut row_s = String::new();
            for x in insp.x + 1..insp.x + insp.width - 1 {
                row_s.push_str(st.last_logical_buf.as_ref().unwrap()[(x, y)].symbol());
            }
            if let Some(off) = row_s.find("src/offer.test.tsx") {
                path_pos = Some((insp.x + 1 + off as u16 + 4, y));
                break;
            }
        }
        let (px, py) = path_pos.expect("found changed file path");
        st.last_click = None;
        handle_mouse(
            mk_mouse(MouseEventKind::Down(MouseButton::Left), px, py),
            &mut st,
            &mut pool,
            &workers,
            Some(&areas),
        );
        handle_mouse(
            mk_mouse(MouseEventKind::Up(MouseButton::Left), px, py),
            &mut st,
            &mut pool,
            &workers,
            Some(&areas),
        );
        assert!(
            st.selection.is_none(),
            "single plain click must not leave selection active"
        );

        handle_mouse(
            mk_mouse(MouseEventKind::Down(MouseButton::Left), px, py),
            &mut st,
            &mut pool,
            &workers,
            Some(&areas),
        );
        let word = st
            .selection
            .as_ref()
            .unwrap()
            .extract_text(st.last_logical_buf.as_ref().unwrap());
        assert_eq!(word, "src/offer.test.tsx");
    }

    #[test]
    fn rail_cursor_stays_on_attention_item_across_sync_without_snapping_down() {
        let mut st = sample_state();
        st.open_stream("desk/improve");
        st.focus_rail();

        // Move up into the Attention section onto AttentionStream("acme/watch").
        let rows = st.fleet.rail_rows(&st.rail_filter, &st.collapsed_projects);
        let att_idx = rows
            .iter()
            .position(|r| matches!(r, RailRow::AttentionStream(id) if id == "acme/watch"))
            .expect("acme/watch in Attention");
        st.rail_cursor = att_idx;
        assert_eq!(
            st.rail_row_at(st.rail_cursor),
            Some(RailRow::AttentionStream("acme/watch".into()))
        );

        // Trigger a 2-second snapshot sync — cursor MUST stay on AttentionStream("acme/watch"),
        // NOT snap down to the duplicate RailRow::Stream("acme/watch") in the project tree!
        let (a_tx, _a_rx) = bounded(4);
        let (g_tx, _g_rx) = bounded(4);
        let workers = Workers {
            action_tx: a_tx,
            git_tx: g_tx,
        };
        let snap_streams = st.fleet.streams.values().cloned().collect();
        apply_sync(
            SyncEvent::Snapshot(crate::model::CockpitSnapshot {
                streams: snap_streams,
                projects: st.fleet.projects.clone(),
                ..Default::default()
            }),
            &mut st,
            &workers,
        );

        assert_eq!(
            st.rail_row_at(st.rail_cursor),
            Some(RailRow::AttentionStream("acme/watch".into())),
            "2s sync snapped cursor away from AttentionStream!"
        );
        assert_eq!(st.rail_cursor, att_idx);
    }

    #[test]
    fn finished_stream_stays_in_attention_past_10_minutes_until_opened_or_closed() {
        let mut st = sample_state();
        // Currently looking at acme/watch; desk/improve is Working in the background.
        st.open_stream("acme/watch");

        // 1) desk/improve finishes 45 minutes ago (way past old 10-minute 600s cutoff!).
        let forty_five_mins_ago = crate::model::unix_now() - 45 * 60;
        let mut finished = st.fleet.streams.get("desk/improve").unwrap().clone();
        finished.state = "idle".into();
        finished.state_label = "Idle".into();
        finished.finished_epoch = Some(forty_five_mins_ago);
        st.fleet.streams.insert("desk/improve".into(), finished);

        // Must STILL show finished_mins_ago (~45m) and appear in Attention!
        assert!(
            st.fleet.streams["desk/improve"]
                .finished_mins_ago()
                .is_some_and(|m| m >= 44),
            "finished stream expired after 10 minutes!"
        );
        let rows = st.fleet.rail_rows("", &st.collapsed_projects);
        assert!(
            rows.contains(&RailRow::AttentionStream("desk/improve".into())),
            "finished stream missing from Attention!"
        );

        let (a_tx, _a_rx) = bounded(4);
        let (g_tx, _g_rx) = bounded(4);
        let workers = Workers {
            action_tx: a_tx,
            git_tx: g_tx,
        };
        // 2) Subsequent standalone snapshot where tmux @desk aged back to plain "idle"
        // MUST preserve finished_epoch until the user opens the stream!
        let mut aged_idle = st.fleet.streams["desk/improve"].clone();
        aged_idle.finished_epoch = None;
        aged_idle.finished_at = None;
        apply_sync(SyncEvent::StreamChanged(aged_idle), &mut st, &workers);
        assert!(
            st.fleet.streams["desk/improve"]
                .finished_mins_ago()
                .is_some(),
            "stale idle sync wiped unacknowledged finished checkmark!"
        );

        // 3) Opening desk/improve clears the checkmark & removes it from Attention!
        st.open_stream("desk/improve");
        assert_eq!(st.fleet.streams["desk/improve"].finished_mins_ago(), None);
        let rows_after = st.fleet.rail_rows("", &st.collapsed_projects);
        assert!(
            !rows_after.contains(&RailRow::AttentionStream("desk/improve".into())),
            "opened stream stayed stuck in Attention!"
        );
        assert!(st.fleet.pending_seen.contains(&"desk/improve".to_string()));

        // 4) A stale snapshot still carrying the old finished_epoch must NOT resurrect the checkmark!
        let mut stale_finished = st.fleet.streams["desk/improve"].clone();
        stale_finished.finished_epoch = Some(forty_five_mins_ago);
        apply_sync(SyncEvent::StreamChanged(stale_finished), &mut st, &workers);
        assert_eq!(
            st.fleet.streams["desk/improve"].finished_mins_ago(),
            None,
            "stale snapshot resurrected already-seen finished checkmark!"
        );

        // 5) Switching away and starting a NEW Working -> Idle turn puts it back into Attention!
        st.open_stream("acme/watch");
        let mut working = st.fleet.streams["desk/improve"].clone();
        working.state = "busy".into();
        working.state_label = "Working".into();
        apply_sync(SyncEvent::StreamChanged(working), &mut st, &workers);

        let mut done_again = st.fleet.streams["desk/improve"].clone();
        done_again.state = "idle".into();
        done_again.state_label = "Idle".into();
        done_again.finished_epoch = None;
        apply_sync(SyncEvent::StreamChanged(done_again), &mut st, &workers);
        assert!(
            st.fleet.streams["desk/improve"]
                .finished_mins_ago()
                .is_some(),
            "new Working -> Idle turn in background did not re-enter Attention!"
        );
    }

    #[test]
    fn active_focused_stream_finishing_stays_read_and_focus_gained_clears_when_returning() {
        let mut st = sample_state();
        st.open_stream("desk/improve");
        assert_eq!(st.active_stream_id(), Some("desk/improve"));
        assert!(st.terminal_focused);

        let (a_tx, a_rx) = bounded(8);
        let (g_tx, _g_rx) = bounded(4);
        let workers = Workers {
            action_tx: a_tx,
            git_tx: g_tx,
        };
        let (p_tx, _p_rx) = bounded(4);
        let mut pool = PtyPool::new(2, None, p_tx);

        // 1) Active stream finishes while the user is looking right at it -> stays read, NEVER enters ATTENTION!
        let mut done = st.fleet.streams["desk/improve"].clone();
        done.state = "idle".into();
        done.state_label = "Idle".into();
        done.finished_epoch = Some(crate::model::unix_now());
        apply_sync(SyncEvent::StreamChanged(done.clone()), &mut st, &workers);

        assert_eq!(
            st.fleet.streams["desk/improve"].finished_mins_ago(),
            None,
            "already-active focused stream must not jump into ATTENTION as unread!"
        );
        assert!(
            !st.fleet
                .rail_rows("", &st.collapsed_projects)
                .contains(&RailRow::AttentionStream("desk/improve".into()))
        );
        assert!(matches!(
            a_rx.try_recv().ok(),
            Some(ActionCmd::MarkSeen(ref id)) if id == "desk/improve"
        ));

        // 2) If outer terminal lost OS focus (FocusLost), finishing enters ATTENTION until FocusGained!
        handle_input(CEvent::FocusLost, &mut st, &mut pool, &workers, None);
        assert!(!st.terminal_focused);
        let mut working = done.clone();
        working.state = "busy".into();
        working.state_label = "Working".into();
        working.finished_epoch = None;
        apply_sync(SyncEvent::StreamChanged(working), &mut st, &workers);

        let mut done_away = done.clone();
        done_away.finished_epoch = Some(crate::model::unix_now() + 5);
        apply_sync(SyncEvent::StreamChanged(done_away), &mut st, &workers);
        assert!(
            st.fleet.streams["desk/improve"]
                .finished_mins_ago()
                .is_some(),
            "stream finishing while terminal is unfocused should show in ATTENTION until focus returns"
        );

        // Clicking back into the terminal (FocusGained) immediately marks the active stream read!
        handle_input(CEvent::FocusGained, &mut st, &mut pool, &workers, None);
        assert!(st.terminal_focused);
        assert_eq!(st.fleet.streams["desk/improve"].finished_mins_ago(), None);
        assert!(matches!(
            a_rx.try_recv().ok(),
            Some(ActionCmd::MarkSeen(ref id)) if id == "desk/improve"
        ));
    }

    #[test]
    fn leaving_stream_with_unsent_draft_shows_pencil_icon_and_clears_on_enter() {
        let mut st = sample_state();
        st.open_stream("desk/improve");

        // User types unsent text in Stage without hitting Enter.
        track_stage_keystroke_draft(
            KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE),
            "desk/improve",
            &mut st,
        );
        assert!(st.typed_draft_streams.contains("desk/improve"));
        assert!(!st.draft_streams.contains("desk/improve"));

        // User switches away to webapp/build -> refresh_stream_draft marks desk/improve with ✎!
        let (p_tx, _p_rx) = bounded(4);
        let mut pool = PtyPool::new(2, None, p_tx);
        refresh_stream_draft("desk/improve", &mut st, &pool);
        assert!(st.draft_streams.contains("desk/improve"));

        // Verify the rendered Fleet Rail displays the ✎ draft icon on desk/improve.
        let mut term = Terminal::new(TestBackend::new(283, 55)).unwrap();
        let mut rail_area = None;
        term.draw(|f| {
            rail_area = ui::draw(f, &mut st, &mut pool).0.rail;
        })
        .unwrap();
        let rail = rail_area.expect("rail rendered");
        let buf = term.backend().buffer();
        let mut rail_text = String::new();
        for y in rail.y..rail.y + rail.height {
            for x in rail.x..rail.x + rail.width {
                rail_text.push_str(buf[(x, y)].symbol());
            }
            rail_text.push('\n');
        }
        assert!(
            rail_text.contains('✎'),
            "Rail missing ✎ draft icon! rail_text={rail_text}"
        );

        // Returning and hitting unmodified Enter clears the draft immediately!
        track_stage_keystroke_draft(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            "desk/improve",
            &mut st,
        );
        assert!(!st.draft_streams.contains("desk/improve"));
        assert!(!st.typed_draft_streams.contains("desk/improve"));
    }

    #[test]
    fn compact_notification_cannot_create_a_truncated_browser_link() {
        let mut st = sample_state();
        st.toast = Some(Toast::success(
            "Opened in browser: https://example.org/long/destination/path",
        ));
        let (tx, _rx) = bounded(4);
        let mut pool = PtyPool::new(2, None, tx);
        let mut term = Terminal::new(TestBackend::new(57, 35)).unwrap();
        term.draw(|f| {
            ui::draw(f, &mut st, &mut pool);
        })
        .unwrap();
        let bottom: String = (0..57)
            .map(|x| term.backend().buffer()[(x, 34)].symbol())
            .collect();
        assert!(bottom.contains("https://example.org"), "{bottom}");
        assert!((0..57).all(|x| st.link_at(x, 34).is_none()));
    }

    #[test]
    fn clicking_detected_url_opens_in_windows_chrome_and_dragging_border_resizes_sidebars() {
        let mut st = sample_state();
        st.inspector_tab = InspectorTab::GitDiff;
        st.git_cache.insert(
            "/work/acme".into(),
            GitSnapshot {
                refreshed: None,
                dir: "/work/acme".into(),
                is_repo: true,
                branch: "main".into(),
                ahead: 0,
                behind: 0,
                files: vec![],
                diff_lines: vec![
                    "+  • PR: https://github.com/acme/acme/pull/348 (waiting-review)".into(),
                ],
                commits: vec![],
            },
        );

        let (tx, _rx) = bounded(4);
        let mut pool = PtyPool::new(2, None, tx);
        let mut term = Terminal::new(TestBackend::new(283, 55)).unwrap();
        let mut areas_out = None;
        term.draw(|f| {
            areas_out = Some(ui::draw(f, &mut st, &mut pool).0);
        })
        .unwrap();
        let areas = areas_out.unwrap();

        // 1) Auto-detected GitHub PR link is present and underlined!
        assert_eq!(st.link_hits.len(), 1);
        assert_eq!(st.link_hits[0].url, "https://github.com/acme/acme/pull/348");
        let (ly, lx0, _lx1) = st.link_hits[0].spans[0];
        let mk_mouse = |kind, column, row| MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };

        let (a_tx, _a_rx) = bounded(4);
        let (g_tx, _g_rx) = bounded(4);
        let workers = Workers {
            action_tx: a_tx,
            git_tx: g_tx,
        };
        // Plain click (Down + Up without drag) opens link in the host browser!
        handle_mouse(
            mk_mouse(MouseEventKind::Down(MouseButton::Left), lx0 + 5, ly),
            &mut st,
            &mut pool,
            &workers,
            Some(&areas),
        );
        handle_mouse(
            mk_mouse(MouseEventKind::Up(MouseButton::Left), lx0 + 5, ly),
            &mut st,
            &mut pool,
            &workers,
            Some(&areas),
        );
        assert!(
            st.toast
                .as_ref()
                .is_some_and(|t| t.text.contains("https://github.com/acme/acme/pull/348")),
            "Click on GitHub URL did not open it! toast={:?}",
            st.toast
        );

        // 2) Dragging the Left Rail border widens the Left Sidebar live!
        let rail = areas.rail.expect("rail visible");
        let rail_seam = rail.x + rail.width - 1;
        handle_mouse(
            mk_mouse(
                MouseEventKind::Down(MouseButton::Left),
                rail_seam,
                rail.y + 5,
            ),
            &mut st,
            &mut pool,
            &workers,
            Some(&areas),
        );
        assert_eq!(st.resize_drag, Some(ResizeDrag::RailBorder));
        handle_mouse(
            mk_mouse(MouseEventKind::Drag(MouseButton::Left), 51, rail.y + 5),
            &mut st,
            &mut pool,
            &workers,
            Some(&areas),
        );
        handle_mouse(
            mk_mouse(MouseEventKind::Up(MouseButton::Left), 51, rail.y + 5),
            &mut st,
            &mut pool,
            &workers,
            Some(&areas),
        );
        assert_eq!(st.resize_drag, None);
        assert_eq!(st.rail_width, Some(52));

        // 3) Dragging the Right Inspector border widens the Right Sidebar live!
        let insp = areas.inspector.expect("inspector visible");
        handle_mouse(
            mk_mouse(MouseEventKind::Down(MouseButton::Left), insp.x, insp.y + 5),
            &mut st,
            &mut pool,
            &workers,
            Some(&areas),
        );
        assert_eq!(st.resize_drag, Some(ResizeDrag::InspectorBorder));
        handle_mouse(
            mk_mouse(MouseEventKind::Drag(MouseButton::Left), 193, insp.y + 5),
            &mut st,
            &mut pool,
            &workers,
            Some(&areas),
        );
        handle_mouse(
            mk_mouse(MouseEventKind::Up(MouseButton::Left), 193, insp.y + 5),
            &mut st,
            &mut pool,
            &workers,
            Some(&areas),
        );
        assert_eq!(st.inspector_width, Some(283 - 193));

        // 4) Redraw confirms both new widths applied and Stage resized cleanly!
        let mut new_areas = None;
        term.draw(|f| {
            new_areas = Some(ui::draw(f, &mut st, &mut pool).0);
        })
        .unwrap();
        let na = new_areas.unwrap();
        assert_eq!(na.rail.unwrap().width, 52);
        assert_eq!(na.inspector.unwrap().width, 90);
        assert_eq!(na.stage_slots[0].width, 283 - 52 - 90);
    }

    #[test]
    fn broadcast_opens_via_windows_terminal_safe_alt_g_and_ctrl_space_b() {
        let mut st = sample_state();
        let (a_tx, _a_rx) = bounded(4);
        let (g_tx, _g_rx) = bounded(4);
        let workers = Workers {
            action_tx: a_tx,
            git_tx: g_tx,
        };
        let (p_tx, _p_rx) = bounded(4);
        let mut pool = PtyPool::new(2, None, p_tx);

        // 1) Alt+g opens Broadcast Directive modal directly and exposes EVERY project as a target!
        handle_key(
            KeyEvent::new(KeyCode::Char('g'), KeyModifiers::ALT),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        let labels: Vec<String> = match st.modal.as_mut() {
            Some(ModalState::Directive(f)) => {
                let n = f.scopes.len();
                let mut out = Vec::with_capacity(n);
                for _ in 0..n {
                    out.push(f.scope_label());
                    f.cycle_scope(1);
                }
                out
            }
            other => panic!("expected Directive modal, got {other:?}"),
        };
        assert!(
            labels.iter().any(|l| l == "acme/watch"),
            "missing current stream: {labels:?}"
        );
        assert!(
            labels.iter().any(|l| l == "Project: acme"),
            "missing acme: {labels:?}"
        );
        assert!(
            labels.iter().any(|l| l == "Project: desk"),
            "missing desk: {labels:?}"
        );
        assert!(
            labels.iter().any(|l| l == "Project: webapp"),
            "missing webapp: {labels:?}"
        );
        assert!(
            labels.iter().any(|l| l == "All live streams"),
            "missing All: {labels:?}"
        );
        st.modal = None;

        // 2) Ctrl+Space then b opens Broadcast Directive modal too.
        handle_key(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        handle_key(
            KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert!(matches!(st.modal, Some(ModalState::Directive(_))));
    }

    #[test]
    fn wall_skips_bidi_on_claude_tiles_while_reordering_agy_tiles() {
        let mut st = sample_state();
        st.mode = WorkspaceMode::Wall;
        // Make acme/watch (claude) and desk/improve (agy) steerable with captured previews.
        st.fleet.streams.get_mut("acme/watch").unwrap().steerable = true;
        st.fleet.streams.get_mut("desk/improve").unwrap().steerable = true;
        // Claude Code already outputs visual-order Arabic (`ينات سروك`).
        st.wall_tiles.insert(
            "acme/watch".into(),
            parse_ansi_safe("Claude line: ينات سروك"),
        );
        // agy outputs logical UTF-8 Arabic (`كورس تاني`).
        st.wall_tiles.insert(
            "desk/improve".into(),
            parse_ansi_safe("Agy line: كورس تاني"),
        );

        let (tx, _rx) = bounded(4);
        let mut pool = PtyPool::new(2, None, tx);
        let mut term = Terminal::new(TestBackend::new(283, 55)).unwrap();
        term.draw(|f| {
            ui::draw(f, &mut st, &mut pool);
        })
        .unwrap();

        let buf = term.backend().buffer();
        let mut screen = String::new();
        for y in 0..55u16 {
            for x in 0..283u16 {
                screen.push_str(buf[(x, y)].symbol());
            }
            screen.push('\n');
        }
        // Claude tile MUST keep `ينات سروك` untouched (NOT double-reversed back to `كورس تاني`!).
        assert!(
            screen.contains("Claude line: ينات سروك"),
            "Claude Code tile got double-reversed!"
        );
        // agy tile MUST be reordered to `ينات سروك`!
        assert!(
            screen.contains("Agy line: ينات سروك"),
            "agy tile was not BiDi-reordered!"
        );
    }

    #[test]
    fn removing_stopped_agent_exited_stream_always_passes_park_flag() {
        let mut st = sample_state();
        let exited = st.fleet.streams.get_mut("desk/improve").unwrap();
        exited.state = "agent exited".into();
        exited.state_label = "Stopped".into();
        st.open_stream("desk/improve");

        let (a_tx, a_rx) = bounded(4);
        let (g_tx, _g_rx) = bounded(4);
        let workers = Workers {
            action_tx: a_tx,
            git_tx: g_tx,
        };
        let (p_tx, _p_rx) = bounded(4);
        let mut pool = PtyPool::new(2, None, p_tx);

        // Press Alt+x -> d on Stopped ("agent exited") stream whose tmux shell is still open.
        handle_key(
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert!(matches!(st.modal, Some(ModalState::Close(_))));
        handle_key(
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );

        match a_rx.try_recv().expect("RemoveStream dispatched") {
            ActionCmd::RemoveStream { id, park } => {
                assert_eq!(id, "desk/improve");
                assert!(
                    park,
                    "must pass --park so open tmux shell session is cleaned up!"
                );
            }
            other => panic!("expected RemoveStream, got {other:?}"),
        }
    }

    #[test]
    fn new_project_modal_validates_missing_dir_toggles_mkdir_and_dispatches() {
        let mut st = sample_state();
        let (a_tx, a_rx) = bounded(4);
        let (g_tx, _g_rx) = bounded(4);
        let workers = Workers {
            action_tx: a_tx,
            git_tx: g_tx,
        };
        let (p_tx, _p_rx) = bounded(4);
        let mut pool = PtyPool::new(2, None, p_tx);

        // Open via Alt+N.
        handle_key(
            KeyEvent::new(KeyCode::Char('N'), KeyModifiers::ALT),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert!(matches!(st.modal, Some(ModalState::NewProject(_))));

        // Type project name "gamma", Tab to folder, type nonexistent path.
        for c in "gamma".chars() {
            handle_key(
                KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE),
                &mut st,
                &mut pool,
                &workers,
                None,
            );
        }
        handle_key(
            KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        for c in "/tmp/desk-nonexistent-proj-xyz".chars() {
            handle_key(
                KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE),
                &mut st,
                &mut pool,
                &workers,
                None,
            );
        }

        // First Enter on a nonexistent folder arms 2-step confirmation (safety against typos)
        // instead of dispatching immediately.
        handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert!(matches!(
            st.modal,
            Some(ModalState::NewProject(ref f)) if f.create_dir && f.confirm_create_dir && f.error.is_none()
        ));
        assert!(a_rx.try_recv().is_err());

        // Pasting into Folder after confirmation resets the auto-armed mkdir flag.
        if let Some(ref mut modal) = st.modal {
            paste_into_modal(modal, "/extra");
        }
        assert!(matches!(
            st.modal,
            Some(ModalState::NewProject(ref f))
                if !f.create_dir
                    && !f.confirm_create_dir
                    && f.dir == "/tmp/desk-nonexistent-proj-xyz/extra"
        ));
        for _ in 0.."/extra".len() {
            handle_key(
                KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
                &mut st,
                &mut pool,
                &workers,
                None,
            );
        }

        // Alt+m toggles Create dir directly from the Folder field without typing 'm' into dir.
        handle_key(
            KeyEvent::new(KeyCode::Char('m'), KeyModifiers::ALT),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert!(matches!(
            st.modal,
            Some(ModalState::NewProject(ref f)) if f.create_dir && f.dir == "/tmp/desk-nonexistent-proj-xyz"
        ));
        // Alt+m again turns it back off, and Left/Right/Space on Create dir row toggle cleanly.
        handle_key(
            KeyEvent::new(KeyCode::Char('m'), KeyModifiers::ALT),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert!(matches!(st.modal, Some(ModalState::NewProject(ref f)) if !f.create_dir));
        handle_key(
            KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        handle_key(
            KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert!(matches!(st.modal, Some(ModalState::NewProject(ref f)) if f.create_dir));
        handle_key(
            KeyEvent::new(KeyCode::Left, KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert!(matches!(st.modal, Some(ModalState::NewProject(ref f)) if !f.create_dir));

        // Enter twice on a nonexistent folder arms and then dispatches ActionCmd::NewProject!
        handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert!(matches!(
            st.modal,
            Some(ModalState::NewProject(ref f)) if f.create_dir && f.confirm_create_dir
        ));
        assert!(a_rx.try_recv().is_err());
        handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert!(st.modal.is_none());

        match a_rx.try_recv().expect("NewProject dispatched") {
            ActionCmd::NewProject {
                name,
                dir,
                mkdir,
                runner,
            } => {
                assert_eq!(name, "gamma");
                assert_eq!(dir, "/tmp/desk-nonexistent-proj-xyz");
                assert!(mkdir);
                assert_eq!(runner, "tmux");
            }
            other => panic!("expected NewProject, got {other:?}"),
        }

        // ProjectsChanged updates fleet live and renders in the Fleet Rail even with 0 streams.
        let mut updated = st.fleet.projects.clone();
        updated.push(crate::model::ProjectInfo {
            name: "gamma".into(),
            dir: "/tmp/desk-nonexistent-proj-xyz".into(),
        });
        apply_sync(SyncEvent::ProjectsChanged(updated), &mut st, &workers);
        assert!(st.fleet.projects.iter().any(|p| p.name == "gamma"));
        let mut term = Terminal::new(TestBackend::new(160, 45)).unwrap();
        term.draw(|f| {
            ui::draw(f, &mut st, &mut pool);
        })
        .unwrap();
        let buf = term.backend().buffer();
        let mut screen = String::new();
        for y in 0..45 {
            for x in 0..160 {
                screen.push_str(buf[(x, y)].symbol());
            }
            screen.push('\n');
        }
        assert!(screen.contains("+ proj"), "Rail missing + proj button!");
        assert!(
            screen.contains("gamma  0"),
            "New empty project missing from Rail!"
        );
    }

    #[test]
    fn agent_shell_request_opens_companion_shell_sanitizes_cmd_and_marks_background_urgent() {
        let mut st = sample_state();
        st.open_stream("acme/watch");
        let (a_tx, a_rx) = bounded(8);
        let (g_tx, _g_rx) = bounded(4);
        let workers = Workers {
            action_tx: a_tx,
            git_tx: g_tx,
        };
        let (p_tx, _p_rx) = bounded(4);
        let mut pool = PtyPool::new(2, None, p_tx);

        // 1) Request on the ACTIVE stream opens Companion Shell immediately with banner & sanitized cmd.
        let active_req = crate::model::ShellRequest {
            launch: "test".into(),
            id: "req-1".into(),
            stream: "acme/watch".into(),
            cwd: "/tmp".into(),
            cmd: "sudo systemctl restart nginx\r\necho injected".into(),
            note: "Restart nginx".into(),
            focus: true,
            created_at: 100,
            shell: None,
            expect: None,
            on_done: false,
            ..Default::default()
        };
        assert_eq!(
            active_req.sanitized_cmd(),
            "sudo systemctl restart nginx  echo injected"
        );
        assert!(!active_req.sanitized_cmd().contains('\n'));
        assert!(!active_req.sanitized_cmd().contains('\r'));

        apply_sync(
            SyncEvent::ShellRequests(vec![active_req]),
            &mut st,
            &workers,
        );
        assert!(st.is_companion_shell_open());
        assert_eq!(st.focus, FocusTarget::CompanionShell);
        assert!(st.active_shell_banners.contains_key("acme/watch"));
        assert!(st.pending_shell_stage.contains_key("acme/watch"));
        assert!(matches!(
            a_rx.try_recv().ok(),
            Some(ActionCmd::ConsumeShellRequest(ref id)) if id == "req-1"
        ));

        // Render and verify the Agent Request Banner + Paste/Dismiss hit targets appear.
        let mut term = Terminal::new(TestBackend::new(160, 45)).unwrap();
        term.draw(|f| {
            ui::draw(f, &mut st, &mut pool);
        })
        .unwrap();
        let buf = term.backend().buffer();
        let mut screen = String::new();
        for y in 0..45 {
            for x in 0..160 {
                screen.push_str(buf[(x, y)].symbol());
            }
            screen.push('\n');
        }
        assert!(
            screen.contains("Restart nginx"),
            "Companion shell banner missing note!"
        );
        assert!(
            screen.contains("[Paste Alt+y]"),
            "Companion shell banner missing Paste button!"
        );
        assert!(
            screen.contains("[Send Alt+e]"),
            "Companion shell banner missing Send button!"
        );
        assert!(
            st.hit_regions
                .iter()
                .any(|h| matches!(h.target, ClickTarget::ShellPasteCmd))
        );
        assert!(
            st.hit_regions
                .iter()
                .any(|h| matches!(h.target, ClickTarget::ShellSendOutput))
        );
        assert!(
            st.hit_regions
                .iter()
                .any(|h| matches!(h.target, ClickTarget::ShellDismissBanner))
        );

        // 1a-ii) While the user is actively typing or has a draft in Stage, a shell request must
        //        open the drawer and stage its command WITHOUT stealing focus from Stage!
        st.focus = FocusTarget::Stage(0);
        st.open_companion_shells.remove("acme/watch");
        st.active_shell_banners.remove("acme/watch");
        st.pending_shell_stage.remove("acme/watch");
        st.last_stage_input = Some(("acme/watch".into(), Instant::now()));
        let typing_req = crate::model::ShellRequest {
            launch: "test".into(),
            id: "req-typing".into(),
            stream: "acme/watch".into(),
            cwd: "/tmp".into(),
            cmd: "sudo apt update".into(),
            note: "Update packages".into(),
            focus: true,
            created_at: 101,
            shell: None,
            expect: None,
            on_done: false,
            ..Default::default()
        };
        apply_sync(
            SyncEvent::ShellRequests(vec![typing_req]),
            &mut st,
            &workers,
        );
        assert!(st.is_companion_shell_open());
        assert_eq!(
            st.focus,
            FocusTarget::Stage(0),
            "must NOT steal focus while user is actively typing in Stage"
        );
        assert_eq!(
            st.pending_shell_stage
                .get("acme/watch")
                .map(|(c, _)| c.as_str()),
            Some("sudo apt update")
        );
        assert!(
            st.toast
                .as_ref()
                .is_some_and(|t| t.text.contains("Alt+l to focus")),
            "toast should hint Alt+l when focus stayed in Stage"
        );

        // Same guard when recent input aged out (>5s) but an unsent draft sits in the prompt box.
        st.last_stage_input = Some((
            "acme/watch".into(),
            Instant::now() - Duration::from_secs(10),
        ));
        st.typed_draft_streams.insert("acme/watch".into());
        st.active_shell_banners.remove("acme/watch");
        st.pending_shell_stage.remove("acme/watch");
        let draft_req = crate::model::ShellRequest {
            launch: "test".into(),
            id: "req-draft".into(),
            stream: "acme/watch".into(),
            cwd: "/tmp".into(),
            cmd: "gh auth login".into(),
            note: "Login".into(),
            focus: true,
            created_at: 102,
            shell: None,
            expect: None,
            on_done: false,
            ..Default::default()
        };
        apply_sync(SyncEvent::ShellRequests(vec![draft_req]), &mut st, &workers);
        assert_eq!(
            st.focus,
            FocusTarget::Stage(0),
            "must NOT steal focus while an unsent draft exists in Stage"
        );
        assert_eq!(
            st.pending_shell_stage
                .get("acme/watch")
                .map(|(c, _)| c.as_str()),
            Some("gh auth login")
        );
        st.typed_draft_streams.remove("acme/watch");
        st.last_stage_input = None;
        while a_rx.try_recv().is_ok() {}

        // 1b) Request with `--expect` + `--on-done` arms watch, shows badge, and delivers output
        //     back to the stream once the command runs in the companion shell PTY!
        let watch_req = crate::model::ShellRequest {
            launch: "test".into(),
            id: "req-watch".into(),
            stream: "acme/watch".into(),
            cwd: "/tmp".into(),
            cmd: r"printf '\033]133;C\007booting\nREADY_NOW ok\n\033]133;D;0\007'".into(),
            note: "Verify service".into(),
            focus: true,
            created_at: 102,
            shell: None,
            expect: Some("READY_NOW".into()),
            on_done: true,
            ..Default::default()
        };
        st.active_shell_banners.remove("acme/watch");
        apply_sync(SyncEvent::ShellRequests(vec![watch_req]), &mut st, &workers);
        assert!(st.pending_shell_watch.contains_key("acme/watch"));
        // Drain ConsumeShellRequest
        let _ = a_rx.try_recv();

        // Opening a banner cannot capture unrelated output. Pasting arms the watch.
        assert!(st.pending_shell_watch["acme/watch"].is_none());
        assert!(
            pool.get_existing_shell("acme/watch")
                .unwrap()
                .watch_status()
                .is_none()
        );
        pool.get_existing_shell("acme/watch")
            .unwrap()
            .wait_for_test_prompt();
        paste_active_shell_cmd(&mut st, &pool);
        term.draw(|f| {
            ui::draw(f, &mut st, &mut pool);
        })
        .unwrap();
        let buf2 = term.backend().buffer();
        let mut screen2 = String::new();
        for y in 0..45 {
            for x in 0..160 {
                screen2.push_str(buf2[(x, y)].symbol());
            }
            screen2.push('\n');
        }
        assert!(
            screen2.contains("READY_NOW"),
            "Companion shell title should display watch badge!"
        );
        assert!(
            !st.pending_shell_watch.contains_key("acme/watch"),
            "paste should arm pending_shell_watch onto live PTY"
        );
        let shell_pty = pool
            .get_existing_shell("acme/watch")
            .expect("spawned shell");
        shell_pty.notify_enter();
        shell_pty.write_bytes(b"\r");
        let mut delivered = None;
        for _ in 0..40 {
            if sync_and_poll_shell_watches(&mut st, &mut pool, &workers)
                && let Ok(cmd) = a_rx.try_recv()
            {
                delivered = Some(cmd);
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        match delivered {
            Some(ActionCmd::DeliverShellOutput {
                stream_id,
                launch,
                text,
                auto_watch: true,
            }) => {
                assert_eq!(launch.as_deref(), Some("test"));
                assert_eq!(stream_id, "acme/watch");
                assert!(text.contains("matched `READY_NOW`, exit 0"));
                assert!(text.contains("READY_NOW ok"));
            }
            other => panic!("expected DeliverShellOutput, got {other:?}"),
        }
        assert!(
            shell_pty.watch_status().is_none(),
            "watch must disarm after delivery"
        );

        // 1c) Narrow mobile layout (62x40): companion shell header & banner must NEVER overlap
        //     left title/badge with right hint or bleed badge background under right hint.
        let mut mobile_term = Terminal::new(TestBackend::new(62, 40)).unwrap();
        let mobile_req = crate::model::ShellRequest {
            launch: "test".into(),
            id: "req-mob".into(),
            stream: "acme/watch".into(),
            cwd: "/home/devuser/very-long-workspace-name".into(),
            cmd: "sudo systemctl restart earlyoom".into(),
            note: "Install Desk MemoryLow & earlyoom".into(),
            focus: true,
            created_at: 103,
            shell: None,
            expect: None,
            on_done: false,
            ..Default::default()
        };
        apply_sync(
            SyncEvent::ShellRequests(vec![mobile_req]),
            &mut st,
            &workers,
        );
        let _ = a_rx.try_recv();
        mobile_term
            .draw(|f| {
                ui::draw(f, &mut st, &mut pool);
            })
            .unwrap();
        let mbuf = mobile_term.backend().buffer();
        let mut header_row_y = None;
        let mut mobile_screen = String::new();
        for y in 0..40 {
            let mut row_str = String::new();
            for x in 0..62 {
                row_str.push_str(mbuf[(x, y)].symbol());
            }
            if row_str.contains("Shell") && row_str.contains("Alt+t:hide") {
                header_row_y = Some(y);
            }
            mobile_screen.push_str(&row_str);
            mobile_screen.push('\n');
        }
        let hy = header_row_y.expect("mobile companion shell header row not found");
        assert!(
            mobile_screen.contains("⌘ Agent"),
            "mobile header missing compact Agent badge"
        );
        assert!(
            mobile_screen.contains("[Paste]"),
            "mobile banner should use compact [Paste]"
        );
        assert!(
            mobile_screen.contains("[Send]"),
            "mobile banner should use compact [Send]"
        );
        assert!(
            !mobile_screen.contains("[Paste Alt+y]"),
            "mobile banner should not bloat buttons"
        );
        // Verify right-aligned `Alt+t:hide` cells all have GROUND bg (no amber badge bleed!).
        for x in 50..62 {
            assert_eq!(
                mbuf[(x, hy)].bg,
                theme::GROUND,
                "amber badge bled into right hint cell ({x}, {hy})!"
            );
        }

        // Switching to a sibling stream hides acme/watch's companion shell (per-stream scoping!).
        st.open_stream("webapp/build");
        assert!(
            !st.is_companion_shell_open(),
            "companion shell from acme/watch leaked onto webapp/build!"
        );
        // Switching back to acme/watch restores its open companion shell.
        st.open_stream("acme/watch");
        assert!(st.is_companion_shell_open());

        // 2) Request on a BACKGROUND stream does NOT yank focus; adds it to Attention & Alt+a.
        st.set_companion_shell_open("acme/watch", false);
        st.focus = FocusTarget::Stage(0);
        let bg_req = crate::model::ShellRequest {
            launch: "test".into(),
            id: "req-2".into(),
            stream: "desk/improve".into(),
            cwd: "/tmp".into(),
            cmd: "sudo apt update".into(),
            note: "Update apt cache".into(),
            focus: true,
            created_at: 101,
            shell: None,
            expect: None,
            on_done: false,
            ..Default::default()
        };
        apply_sync(SyncEvent::ShellRequests(vec![bg_req]), &mut st, &workers);
        assert!(
            !st.is_companion_shell_open(),
            "background shell request yanked focus!"
        );
        assert_eq!(
            st.fleet.next_urgent(Some("acme/watch")).as_deref(),
            Some("desk/improve")
        );
        let rows = st.fleet.rail_rows("", &st.collapsed_projects);
        assert!(rows.contains(&RailRow::AttentionStream("desk/improve".into())));

        // Pressing Alt+a jumps to desk/improve and automatically pops open its Companion Shell!
        handle_input(
            CEvent::Key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::ALT)),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert_eq!(st.active_stream_id(), Some("desk/improve"));
        assert!(st.is_companion_shell_open());
        assert_eq!(st.focus, FocusTarget::CompanionShell);
        assert!(st.active_shell_banners.contains_key("desk/improve"));

        // Switching back to acme/watch hides desk/improve's companion shell cleanly.
        st.open_stream("acme/watch");
        assert!(
            !st.is_companion_shell_open(),
            "agent-initiated companion shell on desk/improve leaked onto acme/watch!"
        );

        // Alt+t matches Alt+i: closed -> open+focus; open+unfocused -> focus; open+focused -> hide.
        handle_key(
            KeyEvent::new(KeyCode::Char('t'), KeyModifiers::ALT),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert!(st.is_companion_shell_open());
        assert_eq!(st.focus, FocusTarget::CompanionShell);
        // Move focus back to agent via Alt+l (shell stays open).
        handle_key(
            KeyEvent::new(KeyCode::Char('l'), KeyModifiers::ALT),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert!(st.is_companion_shell_open());
        assert_eq!(st.focus, FocusTarget::Stage(0));
        // Alt+t while open+unfocused focuses the shell instead of closing it!
        handle_key(
            KeyEvent::new(KeyCode::Char('t'), KeyModifiers::ALT),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert!(st.is_companion_shell_open());
        assert_eq!(st.focus, FocusTarget::CompanionShell);
        // Second Alt+t while already focused hides it and returns to Stage!
        handle_key(
            KeyEvent::new(KeyCode::Char('t'), KeyModifiers::ALT),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert!(!st.is_companion_shell_open());
        assert_eq!(st.focus, FocusTarget::Stage(0));
    }

    #[test]
    fn usage_modal_top_bar_click_and_inspector_render_per_harness_consumption() {
        let mut st = sample_state();
        st.fleet.usage = crate::model::UsageState {
            plans: vec![
                crate::model::UsagePlan {
                    id: "claude".into(),
                    name: "Claude".into(),
                    read: Some("read 2m ago".into()),
                    windows: vec![crate::model::UsageWindow {
                        name: "7-day".into(),
                        used: Some(84),
                        resets_at: Some("2099-12-05T22:00:00Z".into()),
                        reset: false,
                        detail: None,
                        pace: Some(crate::model::UsagePace {
                            word: Some("Tight".into()),
                            ..Default::default()
                        }),
                    }],
                },
                crate::model::UsagePlan {
                    id: "gemini".into(),
                    name: "Gemini (agy)".into(),
                    read: Some("read 1m ago".into()),
                    windows: vec![crate::model::UsageWindow {
                        name: "5-hour".into(),
                        used: Some(12),
                        resets_at: Some("2099-12-05T16:00:00Z".into()),
                        reset: false,
                        detail: None,
                        pace: Some(crate::model::UsagePace {
                            word: Some("Room to spare".into()),
                            ..Default::default()
                        }),
                    }],
                },
                crate::model::UsagePlan {
                    id: "openrouter".into(),
                    name: "Desk's OpenRouter key".into(),
                    read: Some("read 1m ago".into()),
                    windows: vec![crate::model::UsageWindow {
                        name: "this month".into(),
                        used: Some(1),
                        resets_at: Some("2099-12-31T00:00:00Z".into()),
                        reset: false,
                        detail: Some(
                            "$0.98 of $100 · $0.00 a day · about $1.02 by month end".into(),
                        ),
                        pace: None,
                    }],
                },
            ],
            alerts: vec![crate::model::UsageAlert {
                key: "test".into(),
                text: "Claude 7-day at 84%. Room left: Gemini (agy) (12%).".into(),
                until: 9_999_999_999,
            }],
            harnesses: vec![
                crate::model::HarnessUsageRow {
                    id: "local-gpu".into(),
                    name: "Local GPU".into(),
                    exclusive_slot: Some("gpu".into()),
                    ..Default::default()
                },
                crate::model::HarnessUsageRow {
                    id: "gui".into(),
                    name: "Fast GUI (Helium)".into(),
                    plan_id: Some("gemini".into()),
                    // Stale cached peak_used (0%) must be overridden by live gemini plan peak (12%).
                    peak_used: Some(0),
                    ..Default::default()
                },
            ],
            source: Some("local".into()),
            ..Default::default()
        };

        let (a_tx, a_rx) = bounded(4);
        let (g_tx, _g_rx) = bounded(4);
        let workers = Workers {
            action_tx: a_tx,
            git_tx: g_tx,
        };
        let (p_tx, _p_rx) = bounded(4);
        let mut pool = PtyPool::new(2, None, p_tx);

        // Draw at desktop width (135x45): top bar must show Cl:84% and Gm:12% with clickable TopBarUsage!
        let mut term = Terminal::new(TestBackend::new(135, 45)).unwrap();
        let mut areas_out = None;
        term.draw(|f| {
            areas_out = Some(ui::draw(f, &mut st, &mut pool).0);
        })
        .unwrap();
        let areas = areas_out.unwrap();
        let usage_hit = st
            .hit_regions
            .iter()
            .find(|h| matches!(h.target, ClickTarget::TopBarUsage))
            .expect("TopBarUsage clickable hit region missing at width 135")
            .rect;

        // Clicking top-bar usage meters opens the Usage modal!
        handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: usage_hit.x + 1,
                row: usage_hit.y,
                modifiers: KeyModifiers::NONE,
            },
            &mut st,
            &mut pool,
            &workers,
            Some(&areas),
        );
        assert!(matches!(st.modal, Some(ModalState::Usage)));

        // Render Usage modal and confirm every harness & alert is displayed cleanly.
        term.draw(|f| {
            ui::draw(f, &mut st, &mut pool);
        })
        .unwrap();
        let buf = term.backend().buffer();
        let mut screen = String::new();
        for y in 0..45 {
            for x in 0..135 {
                screen.push_str(buf[(x, y)].symbol());
            }
            screen.push('\n');
        }
        assert!(
            screen.contains("Harness Consumption & Limits"),
            "Usage modal title missing!"
        );
        assert!(screen.contains("84%"), "Claude 84% missing!");
        assert!(screen.contains("Gemini (agy)"), "Gemini missing!");
        assert!(screen.contains("Local GPU"), "Local GPU row missing!");
        assert!(
            screen.lines().any(|l| l.contains("Fast GUI (Helium)")
                && l.contains("shares plan")
                && l.contains("12%")),
            "Shared-plan custom harness row must reflect live gemini plan peak (12%), not stale peak_used!"
        );
        assert!(screen.contains("OpenCode"), "OpenCode row missing!");
        assert!(screen.contains("Room left: Gemini"), "Alert missing!");
        // OpenRouter's row keeps the table's columns and its status stops at a whole phrase.
        let column = |row: &[&str], cell: &str| {
            let line = screen
                .lines()
                .find(|l| row.iter().all(|word| l.contains(word)))
                .unwrap_or_else(|| panic!("row {row:?} missing"));
            line[..line.find(cell).unwrap()].chars().count()
        };
        assert_eq!(
            column(&["OpenRouter", "this month"], "this month"),
            column(&["Claude", "Tight"], "7-day"),
            "OpenRouter's row is out of line with the table"
        );
        assert!(
            screen.contains("$0.98 of $100 "),
            "OpenRouter spend missing"
        );
        assert!(
            !screen.contains("$0.00 a"),
            "OpenRouter status cut mid-phrase"
        );

        // Pressing 'r' inside Usage modal triggers live RefreshUsage!
        handle_key(
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert!(matches!(
            a_rx.try_recv().ok(),
            Some(ActionCmd::RefreshUsage {
                force_refresh: true
            })
        ));
    }

    #[test]
    fn rail_skim_previews_running_stream_with_grey_overlay_returns_on_esc_and_stays_off_on_mobile()
    {
        let mut st = sample_state();
        for s in st.fleet.streams.values_mut() {
            s.steerable = true;
            s.pane = Some(format!("%{}", s.number.unwrap_or(1)));
        }
        // Mark desk/improve as finished so we can verify skimming does NOT clear its finished mark!
        let fin_stream = st.fleet.streams.get_mut("desk/improve").unwrap();
        fin_stream.state = "idle".into();
        fin_stream.state_label = "Idle".into();
        fin_stream.finished_epoch = Some(crate::model::unix_now() - 180);
        st.wall_tiles.insert(
            "desk/improve".into(),
            parse_ansi_safe("\x1b[38;2;244;183;64mSKIM_OUTPUT_LINE\x1b[0m\nReady for review"),
        );

        let (a_tx, _a_rx) = bounded(4);
        let (g_tx, _g_rx) = bounded(4);
        let workers = Workers {
            action_tx: a_tx,
            git_tx: g_tx,
        };
        let (p_tx, _p_rx) = bounded(4);
        let mut pool = PtyPool::new(2, None, p_tx);

        // Active stream starts on acme/watch. Focus Rail via Alt+b -> cursor lands on acme/watch (no skim).
        handle_input(
            CEvent::Key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::ALT)),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert_eq!(st.focus, FocusTarget::Rail);
        assert_eq!(st.active_stream_id(), Some("acme/watch"));
        assert_eq!(st.rail_preview_candidate(), None);

        // Move down in Rail to hover desk/improve -> active stream stays acme/watch!
        handle_input(
            CEvent::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert_eq!(st.active_stream_id(), Some("acme/watch"));
        assert_eq!(st.rail_preview_candidate().as_deref(), Some("desk/improve"));
        assert!(
            st.fleet.streams["desk/improve"]
                .finished_mins_ago()
                .is_some(),
            "skimming must NOT mark the hovered stream seen!"
        );

        // 1) Desktop (160x45): Rail & Stage side-by-side -> renders live skim preview + grey veil + WallPlan.
        let mut desktop = Terminal::new(TestBackend::new(160, 45)).unwrap();
        let mut desktop_areas = None;
        let mut desktop_plan = WallPlan::default();
        desktop
            .draw(|f| {
                let (a, p) = ui::draw(f, &mut st, &mut pool);
                desktop_areas = Some(a);
                desktop_plan = p;
            })
            .unwrap();
        assert!(
            desktop_plan.active,
            "skim preview must poll live pane on desktop"
        );
        assert_eq!(desktop_plan.targets.len(), 1);
        assert_eq!(desktop_plan.targets[0].stream_id, "desk/improve");
        assert!(desktop_plan.targets[0].fast);

        let stage_rect = desktop_areas.unwrap().stage_slots[0];
        let buf = desktop.backend().buffer();
        let mut full_text = String::new();
        for y in 0..45 {
            for x in 0..160 {
                full_text.push_str(buf[(x, y)].symbol());
            }
            full_text.push('\n');
        }
        assert!(
            full_text.contains("SKIM"),
            "Stage header missing SKIM badge!"
        );
        assert!(
            full_text.contains("SKIM_OUTPUT_LINE"),
            "Skimmed stream terminal output missing!"
        );
        assert!(
            full_text.contains("Skimming preview"),
            "Bottom bar missing skimming hint!"
        );

        // Verify frosted grey overlay shifted Stage inner background away from active GROUND (#0F1113).
        let inner_cell = &buf[(stage_rect.x + 2, stage_rect.y + 2)];
        assert_ne!(
            inner_cell.bg,
            theme::GROUND,
            "Skimmed pane must have frosted greyish background overlay!"
        );
        if let ratatui::style::Color::Rgb(r, g, b) = inner_cell.bg {
            assert!(
                r > 0x14 && g > 0x17 && b > 0x1B,
                "expected lifted slate-grey bg, got ({r},{g},{b})"
            );
        } else {
            panic!("expected Rgb frosted grey bg, got {:?}", inner_cell.bg);
        }

        // 2) Mobile / narrow (55x30): Rail hides Stage -> skim MUST NOT activate or poll!
        let mut mobile = Terminal::new(TestBackend::new(55, 30)).unwrap();
        let mut mobile_areas = None;
        let mut mobile_plan = WallPlan::default();
        mobile
            .draw(|f| {
                let (a, p) = ui::draw(f, &mut st, &mut pool);
                mobile_areas = Some(a);
                mobile_plan = p;
            })
            .unwrap();
        assert!(mobile_areas.as_ref().unwrap().stage_slots.is_empty());
        assert!(
            !mobile_plan.active,
            "skim preview must stay disabled on mobile/narrow widths!"
        );
        let mbuf = mobile.backend().buffer();
        let mut mobile_text = String::new();
        for y in 0..30 {
            for x in 0..55 {
                mobile_text.push_str(mbuf[(x, y)].symbol());
            }
            mobile_text.push('\n');
        }
        assert!(
            !mobile_text.contains("Skimming preview"),
            "mobile must not show skimming bar!"
        );

        // 3) Pressing Esc exits Rail and immediately returns to active acme/watch without overlay!
        handle_input(
            CEvent::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert_eq!(st.focus, FocusTarget::Stage(0));
        assert_eq!(st.active_stream_id(), Some("acme/watch"));
        assert_eq!(st.rail_preview_candidate(), None);
        // Set steerable=false before drawing active Stage so test doesn't spawn a real tmux view.
        st.fleet.streams.get_mut("acme/watch").unwrap().steerable = false;
        let mut after_esc_plan = WallPlan::default();
        desktop
            .draw(|f| {
                after_esc_plan = ui::draw(f, &mut st, &mut pool).1;
            })
            .unwrap();
        assert!(
            !after_esc_plan.active,
            "wall poller must return to idle after Esc!"
        );
        assert_eq!(
            desktop.backend().buffer()[(stage_rect.x + 2, stage_rect.y + 2)].bg,
            theme::GROUND,
            "active Stage ground must be restored after Esc!"
        );

        // 4) Re-focus Rail, move to desk/improve, and press Enter -> activates desk/improve for real!
        handle_input(
            CEvent::Key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::ALT)),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        handle_input(
            CEvent::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        handle_input(
            CEvent::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert_eq!(st.focus, FocusTarget::Stage(0));
        assert_eq!(st.active_stream_id(), Some("desk/improve"));
        assert_eq!(st.rail_preview_candidate(), None);
        assert_eq!(
            st.fleet.streams["desk/improve"].finished_mins_ago(),
            None,
            "pressing Enter to open must mark stream seen!"
        );
    }

    #[test]
    fn hidden_background_pty_redraws_do_not_trigger_ui_redraw() {
        let mut st = sample_state();
        let (p_tx, _p_rx) = bounded(4);
        let pool = PtyPool::new(2, None, p_tx);
        st.open_stream("acme/watch");
        // In Focus mode, acme/watch is visible while desk/improve and webapp/build are hidden.
        assert!(handle_pty_notice(
            PtyNotice::Redraw("acme/watch".into()),
            &mut st,
            &pool,
            None
        ));
        assert!(!handle_pty_notice(
            PtyNotice::Redraw("desk/improve".into()),
            &mut st,
            &pool,
            None
        ));
        assert!(!handle_pty_notice(
            PtyNotice::Redraw("webapp/build".into()),
            &mut st,
            &pool,
            None
        ));

        // In Wall mode, PtyPool redraws never trigger UI redraws (Wall uses wall_poller).
        st.mode = WorkspaceMode::Wall;
        assert!(!handle_pty_notice(
            PtyNotice::Redraw("acme/watch".into()),
            &mut st,
            &pool,
            None
        ));
    }

    #[test]
    fn closing_active_stream_focuses_next_rail_item_with_frosted_skim_preview_without_marking_read()
    {
        let mut st = sample_state();
        for s in st.fleet.streams.values_mut() {
            s.steerable = true;
            s.pane = Some(format!("%{}", s.number.unwrap_or(1)));
        }
        // Mark desk/improve (right after acme/watch in the project tree) as unread finished.
        let next_s = st.fleet.streams.get_mut("desk/improve").unwrap();
        next_s.state = "idle".into();
        next_s.state_label = "Idle".into();
        next_s.finished_epoch = Some(crate::model::unix_now() - 120);
        st.wall_tiles.insert(
            "desk/improve".into(),
            parse_ansi_safe("NEXT_STREAM_SKIM_PREVIEW\nAll tests green"),
        );

        let (a_tx, _a_rx) = bounded(4);
        let (g_tx, _g_rx) = bounded(4);
        let workers = Workers {
            action_tx: a_tx,
            git_tx: g_tx,
        };
        let (p_tx, _p_rx) = bounded(4);
        let mut pool = PtyPool::new(2, None, p_tx);

        // Start viewing acme/watch in Stage with its companion shell open.
        st.open_stream("acme/watch");
        st.set_companion_shell_open("acme/watch", true);
        assert_eq!(st.focus, FocusTarget::Stage(0));

        // Press Alt+x -> d (Remove) while viewing acme/watch.
        handle_key(
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        handle_key(
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );

        // Focus jumps immediately to Left Rail on desk/improve (right after acme/watch), with frosted skim!
        assert_eq!(st.focus, FocusTarget::Rail);
        assert_eq!(
            st.rail_stream_id_at(st.rail_cursor).as_deref(),
            Some("desk/improve")
        );
        assert_eq!(st.rail_preview_candidate().as_deref(), Some("desk/improve"));
        assert!(
            !st.open_companion_shells.contains("acme/watch"),
            "closed stream companion shell should close immediately"
        );

        // Simulate acme/watch disappearing from fleet & ensure_slot_populated mounting desk/improve into slot 0.
        apply_sync(
            SyncEvent::StreamGone("acme/watch".into()),
            &mut st,
            &workers,
        );
        st.ensure_slot_populated(None);
        assert_eq!(st.active_stream_id(), Some("desk/improve"));
        assert_eq!(
            st.rail_stream_id_at(st.rail_cursor).as_deref(),
            Some("desk/improve")
        );
        // Even though desk/improve is now in slot 0, frosted skim preview stays active AND unread!
        assert_eq!(st.rail_preview_candidate().as_deref(), Some("desk/improve"));
        assert!(
            st.fleet.streams["desk/improve"]
                .finished_mins_ago()
                .is_some(),
            "post-close frosted skim must NOT mark unread next stream as seen!"
        );

        // Render desktop frame and verify the frosted SKIM badge & preview text appear.
        let mut term = Terminal::new(TestBackend::new(140, 40)).unwrap();
        term.draw(|f| {
            ui::draw(f, &mut st, &mut pool);
        })
        .unwrap();
        let buf = term.backend().buffer();
        let mut screen = String::new();
        for y in 0..40 {
            for x in 0..140 {
                screen.push_str(buf[(x, y)].symbol());
            }
            screen.push('\n');
        }
        assert!(
            screen.contains("👁 SKIM"),
            "post-close frosted SKIM badge missing!"
        );
        assert!(
            screen.contains("NEXT_STREAM_SKIM_PREVIEW"),
            "post-close preview content missing!"
        );

        // Pressing Enter opens desk/improve live, removes frost, and marks it seen!
        handle_input(
            CEvent::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert_eq!(st.focus, FocusTarget::Stage(0));
        assert_eq!(st.rail_preview_candidate(), None);
        assert_eq!(st.fleet.streams["desk/improve"].finished_mins_ago(), None);
    }

    #[test]
    fn custom_harness_health_renders_online_offline_and_switch_form_enforces_gpu_slot() {
        use crate::model::{HarnessHealth, HarnessUsageRow, format_context_len, short_model_name};

        assert_eq!(short_model_name("demo-35b-a3b-ud-q4_k_xl"), "demo-35b-a3b");
        assert_eq!(short_model_name("org/my-coder-q8_0.gguf"), "my-coder");
        assert_eq!(
            format_context_len(Some(262_144)).as_deref(),
            Some("256k ctx")
        );

        let mut st = sample_state();
        st.fleet.usage.harnesses = vec![HarnessUsageRow {
            id: "local-gpu".into(),
            name: "Local GPU".into(),
            plan_id: None,
            peak_used: None,
            streams_live: 0,
            streams_working: 0,
            streams_parked: 0,
            streams_stopped: 0,
            gpu_holder: None,
            exclusive_slot: Some("gpu".into()),
            health: Some(HarnessHealth {
                online: false,
                loaded: None,
                model: None,
                max_context: None,
            }),
        }];

        let render_screen = |st: &mut AppState, w: u16, h: u16| -> String {
            let (p_tx, _p_rx) = bounded(4);
            let mut pool = PtyPool::new(2, None, p_tx);
            let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
            term.draw(|f| {
                ui::draw(f, st, &mut pool);
            })
            .unwrap();
            let buf = term.backend().buffer();
            let mut out = String::new();
            for y in 0..h {
                for x in 0..w {
                    out.push_str(buf[(x, y)].symbol());
                }
                out.push('\n');
            }
            out
        };

        // 1) Offline GPU server: top bar shows GPU:off, Alt+u shows offline + server offline.
        st.modal = Some(ModalState::Usage);
        let off_screen = render_screen(&mut st, 160, 40);
        assert!(
            off_screen.contains("GPU:off"),
            "top bar should show GPU:off when offline:\n{off_screen}"
        );
        assert!(
            off_screen.contains("server offline"),
            "Alt+u should show server offline"
        );

        // 2) Online GPU server with model & 256k context: top bar shows compact model, Alt+u shows full model + 256k ctx.
        st.fleet.usage.harnesses[0].health = Some(HarnessHealth {
            online: true,
            loaded: Some(true),
            model: Some("demo-35b-a3b-ud-q4_k_xl".into()),
            max_context: Some(262_144),
        });
        let on_screen = render_screen(&mut st, 160, 40);
        assert!(
            on_screen.contains("GPU:demo-35b-a3b"),
            "top bar should show compact model name:\n{on_screen}"
        );
        assert!(on_screen.contains("256k ctx"), "Alt+u should show 256k ctx");
        assert!(
            on_screen.contains("demo-35b-a3b-ud-q4_k_xl"),
            "Alt+u should show loaded model name"
        );

        // 3) Alt+n shows live model / offline hint on custom local-gpu agent.
        let mut new_form = NewStreamForm::for_state(&st, None);
        new_form.agents.push("local-gpu".into());
        new_form.agent_idx = new_form.agents.len() - 1;
        st.modal = Some(ModalState::NewStream(new_form));
        let new_on = render_screen(&mut st, 140, 40);
        assert!(
            new_on.contains("GPU free · demo-35b-a3b"),
            "Alt+n should show loaded model hint"
        );

        st.fleet.usage.harnesses[0].health = Some(HarnessHealth {
            online: false,
            loaded: None,
            model: None,
            max_context: None,
        });
        let new_off = render_screen(&mut st, 140, 40);
        assert!(
            new_off.contains("⚠ server offline"),
            "Alt+n should warn when server is offline"
        );

        // 4) SwitchForm supports custom claude_like harnesses and blocks busy GPU target.
        let switchable = vec![
            "claude".into(),
            "codex".into(),
            "agy".into(),
            "local-gpu".into(),
        ];
        let claude_stream = st.fleet.streams["acme/watch"].clone();
        let mut sw = SwitchForm::from_stream_with_agents(&claude_stream, &switchable).unwrap();
        assert!(sw.targets.contains(&"local-gpu".to_string()));
        sw.target_idx = sw.targets.iter().position(|t| t == "local-gpu").unwrap();
        assert!(sw.validate(&st).is_ok());

        st.fleet.usage.gpu_holder = Some("desk/other".into());
        let err = sw.validate(&st).unwrap_err();
        assert!(
            err.contains("desk/other"),
            "SwitchForm should block switching onto busy GPU slot"
        );

        // 5) Server SSE UsageChanged without harness rows preserves probed local health.
        st.fleet.apply_usage(crate::model::UsageState {
            plans: vec![],
            alerts: vec![],
            harnesses: vec![],
            gpu_holder: None,
            source: Some("sse".into()),
            generated_at: None,
        });
        assert!(
            st.fleet.gpu_health().is_some(),
            "SSE usage update without harnesses must preserve probed local health"
        );
    }

    #[test]
    fn sonar_bell_triggers_on_done_and_waiting_transitions_and_respects_mute_and_background_only() {
        let mut st = sample_state();
        st.open_stream("acme/watch");
        let (a_tx, _a_rx) = bounded(8);
        let (g_tx, _g_rx) = bounded(8);
        let workers = Workers {
            action_tx: a_tx,
            git_tx: g_tx,
        };

        // Make desk/improve Working first (transition Idle -> Working produces no bell).
        let mut working = st.fleet.streams["desk/improve"].clone();
        working.state = "busy".into();
        working.state_label = "Working".into();
        assert_eq!(
            apply_sync(SyncEvent::StreamChanged(working.clone()), &mut st, &workers),
            None
        );

        // Working -> Idle triggers Done sonar glide.
        let mut done = working.clone();
        done.state = "idle".into();
        done.state_label = "Idle".into();
        assert_eq!(
            apply_sync(SyncEvent::StreamChanged(done.clone()), &mut st, &workers),
            Some(BellKind::Done)
        );
        // Staying Idle never chimes again.
        assert_eq!(
            apply_sync(SyncEvent::StreamChanged(done), &mut st, &workers),
            None
        );

        // Transitioning into Needs you triggers Waiting double-blip.
        let mut waiting = st.fleet.streams["desk/improve"].clone();
        waiting.state = "needs you".into();
        waiting.state_label = "Needs you".into();
        assert_eq!(
            apply_sync(SyncEvent::StreamChanged(waiting), &mut st, &workers),
            Some(BellKind::Waiting)
        );

        // New agent-requested companion shell also triggers Waiting.
        let req = crate::model::ShellRequest {
            launch: "test".into(),
            id: "bell-shell-1".into(),
            stream: "webapp/build".into(),
            cwd: "/tmp".into(),
            cmd: "sudo echo hi".into(),
            note: "Needs sudo".into(),
            focus: true,
            created_at: 1,
            shell: None,
            expect: None,
            on_done: false,
            ..Default::default()
        };
        assert_eq!(
            apply_sync(SyncEvent::ShellRequests(vec![req]), &mut st, &workers),
            Some(BellKind::Waiting)
        );

        // background_only suppresses active focused stream, but still chimes when terminal unfocused.
        st.sound_background_only = true;
        st.terminal_focused = true;
        let mut active_work = st.fleet.streams["acme/watch"].clone();
        active_work.state = "busy".into();
        active_work.state_label = "Working".into();
        let _ = apply_sync(
            SyncEvent::StreamChanged(active_work.clone()),
            &mut st,
            &workers,
        );
        let mut active_done = active_work.clone();
        active_done.state = "idle".into();
        active_done.state_label = "Idle".into();
        assert_eq!(
            apply_sync(SyncEvent::StreamChanged(active_done), &mut st, &workers),
            None
        );

        // When terminal window loses focus, even active stream chimes.
        st.terminal_focused = false;
        let _ = apply_sync(SyncEvent::StreamChanged(active_work), &mut st, &workers);
        let mut active_done_away = st.fleet.streams["acme/watch"].clone();
        active_done_away.state = "idle".into();
        active_done_away.state_label = "Idle".into();
        assert_eq!(
            apply_sync(
                SyncEvent::StreamChanged(active_done_away),
                &mut st,
                &workers
            ),
            Some(BellKind::Done)
        );

        // Muting via Command Palette suppresses chimes; unmuting queues a Done confirmation blip.
        execute_palette_action(PaletteAction::ToggleSound, &mut st, &workers);
        assert!(st.sound_muted);
        assert_eq!(st.pending_bell, None);
        let mut req_new = crate::model::HeldRequest {
            id: "req-muted".into(),
            stream_id: "desk/improve".into(),
            status: "waiting".into(),
            questions: vec![],
            default_answers: None,
            deadline_at: None,
            waits_because: None,
            second_opinion: None,
            second_agrees: None,
            inserted_at: None,
        };
        assert_eq!(
            apply_sync(
                SyncEvent::RequestChanged(req_new.clone()),
                &mut st,
                &workers
            ),
            None
        );

        execute_palette_action(PaletteAction::ToggleSound, &mut st, &workers);
        assert!(!st.sound_muted);
        assert_eq!(st.pending_bell, Some(BellKind::Done));
        req_new.id = "req-unmuted".into();
        assert_eq!(
            apply_sync(SyncEvent::RequestChanged(req_new), &mut st, &workers),
            Some(BellKind::Waiting)
        );

        // Startup grace period suppresses hydration chimes.
        st.bell_ready_at = Instant::now() + Duration::from_secs(10);
        let req_startup = crate::model::HeldRequest {
            id: "req-startup".into(),
            stream_id: "desk/improve".into(),
            status: "waiting".into(),
            questions: vec![],
            default_answers: None,
            deadline_at: None,
            waits_because: None,
            second_opinion: None,
            second_agrees: None,
            inserted_at: None,
        };
        assert_eq!(
            apply_sync(SyncEvent::RequestChanged(req_startup), &mut st, &workers),
            None
        );

        // Active typing/editing in the focused Stage stream suppresses chimes on THAT stream
        // for 6 seconds (e.g. Esc Esc rewind/edit), while background streams still chime!
        st.bell_ready_at = Instant::now() - Duration::from_secs(1);
        st.sound_background_only = false;
        st.terminal_focused = true;
        st.last_stage_input = Some(("acme/watch".into(), Instant::now()));
        let mut active_wait = st.fleet.streams["acme/watch"].clone();
        active_wait.state = "idle".into();
        active_wait.state_label = "Idle".into();
        let _ = apply_sync(
            SyncEvent::StreamChanged(active_wait.clone()),
            &mut st,
            &workers,
        );
        active_wait.state = "needs you: edit".into();
        active_wait.state_label = "Needs you".into();
        assert_eq!(
            apply_sync(SyncEvent::StreamChanged(active_wait), &mut st, &workers),
            None,
            "recent keystrokes in active focused pane must suppress edit/rewind false chimes"
        );
        // Background stream still chimes immediately while user is typing in acme/watch.
        let mut bg_work = st.fleet.streams["desk/improve"].clone();
        bg_work.state = "busy".into();
        bg_work.state_label = "Working".into();
        let _ = apply_sync(SyncEvent::StreamChanged(bg_work.clone()), &mut st, &workers);
        bg_work.state = "idle".into();
        bg_work.state_label = "Idle".into();
        assert_eq!(
            apply_sync(SyncEvent::StreamChanged(bg_work), &mut st, &workers),
            Some(BellKind::Done)
        );
        // Once hands-off (>6 s since last keystroke), active focused stream chimes normally again.
        st.last_stage_input = Some(("acme/watch".into(), Instant::now() - Duration::from_secs(8)));
        let mut active_long = st.fleet.streams["acme/watch"].clone();
        active_long.state = "busy".into();
        active_long.state_label = "Working".into();
        let _ = apply_sync(
            SyncEvent::StreamChanged(active_long.clone()),
            &mut st,
            &workers,
        );
        active_long.state = "idle".into();
        active_long.state_label = "Idle".into();
        assert_eq!(
            apply_sync(SyncEvent::StreamChanged(active_long), &mut st, &workers),
            Some(BellKind::Done)
        );
        // Manually stopped stream (Esc / Ctrl+C / Park / Reload) must NOT ring a bell even
        // when the user immediately switches away to another stream.
        let mut stopped_bg = st.fleet.streams["desk/improve"].clone();
        stopped_bg.state = "busy".into();
        stopped_bg.state_label = "Working".into();
        let _ = apply_sync(
            SyncEvent::StreamChanged(stopped_bg.clone()),
            &mut st,
            &workers,
        );
        st.manually_stopped
            .insert("desk/improve".into(), Instant::now());
        stopped_bg.state = "idle".into();
        stopped_bg.state_label = "Idle".into();
        assert_eq!(
            apply_sync(SyncEvent::StreamChanged(stopped_bg), &mut st, &workers),
            None,
            "manually stopped stream must never ring a done bell"
        );
    }

    #[test]
    fn switching_a_mid_turn_stream_asks_once_then_interrupts_but_background_commands_do_not_ask() {
        let mut st = sample_state();
        let (a_tx, a_rx) = bounded(8);
        let (g_tx, _g_rx) = bounded(8);
        let workers = Workers {
            action_tx: a_tx,
            git_tx: g_tx,
        };
        let switchable: Vec<String> = vec!["agy".into(), "claude".into()];
        let mut working = StreamInfo {
            id: "acme/gem".into(),
            project: "acme".into(),
            name: "gem".into(),
            agent: "agy".into(),
            state: "busy".into(),
            state_label: "Working".into(),
            in_desk: true,
            ..Default::default()
        };

        let form = SwitchForm::from_stream_with_agents(&working, &switchable).unwrap();
        st.modal = Some(ModalState::SwitchHarness(form));
        handle_modal_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut st,
            &workers,
        );
        assert!(
            a_rx.try_recv().is_err(),
            "first Enter on a mid-turn stream must ask, not fail"
        );
        match &st.modal {
            Some(ModalState::SwitchHarness(f)) => {
                assert!(f.now, "first Enter ticks Interrupt");
                let error = f.error.as_deref().unwrap_or("");
                assert!(error.contains("Enter again interrupts it"), "{error}");
            }
            other => panic!("expected the switch form to stay open, got {other:?}"),
        }
        handle_modal_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut st,
            &workers,
        );
        match a_rx
            .try_recv()
            .expect("second Enter should dispatch SwitchHarness")
        {
            ActionCmd::SwitchHarness { id, to, now, .. } => {
                assert_eq!(
                    (id.as_str(), to.as_str(), now),
                    ("acme/gem", "claude", true)
                );
            }
            other => panic!("expected ActionCmd::SwitchHarness, got {other:?}"),
        }

        working.background = true;
        let form = SwitchForm::from_stream_with_agents(&working, &switchable).unwrap();
        st.modal = Some(ModalState::SwitchHarness(form));
        handle_modal_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut st,
            &workers,
        );
        match a_rx
            .try_recv()
            .expect("background commands alone switch on the first Enter")
        {
            ActionCmd::SwitchHarness { now, .. } => assert!(!now),
            other => panic!("expected ActionCmd::SwitchHarness, got {other:?}"),
        }
    }

    #[test]
    fn gpu_busy_modals_offer_parking_holder_on_enter_for_new_switch_and_restore() {
        use crate::model::HarnessUsageRow;

        let mut st = sample_state();
        st.fleet.usage.harnesses = vec![HarnessUsageRow {
            id: "local-gpu".into(),
            name: "Local GPU".into(),
            plan_id: None,
            peak_used: None,
            streams_live: 1,
            streams_working: 0,
            streams_parked: 0,
            streams_stopped: 0,
            gpu_holder: Some("desk/improve".into()),
            exclusive_slot: Some("gpu".into()),
            health: None,
        }];
        st.fleet.usage.gpu_holder = Some("desk/improve".into());

        let (a_tx, a_rx) = bounded(8);
        let (g_tx, _g_rx) = bounded(8);
        let workers = Workers {
            action_tx: a_tx,
            git_tx: g_tx,
        };
        let (p_tx, _p_rx) = bounded(4);
        let mut pool = PtyPool::new(2, None, p_tx);

        // 1) NewStream: 1st Enter offers parking desk/improve; 2nd Enter dispatches NewStream with park_first.
        let mut form = NewStreamForm::for_state(&st, Some("acme"));
        form.name = "fresh".into();
        form.agents.push("local-gpu".into());
        form.agent_idx = form.agents.len() - 1;
        st.modal = Some(ModalState::NewStream(form));

        handle_modal_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut st,
            &workers,
        );
        assert!(
            a_rx.try_recv().is_err(),
            "first Enter must ask for confirmation, not park immediately"
        );
        match &st.modal {
            Some(ModalState::NewStream(f)) => {
                assert_eq!(f.park_holder_confirm.as_deref(), Some("desk/improve"));
            }
            other => panic!("expected NewStream confirm modal, got {other:?}"),
        }

        // Render modal to verify user-facing offer text appears.
        let mut term = Terminal::new(TestBackend::new(120, 30)).unwrap();
        term.draw(|f| {
            ui::draw(f, &mut st, &mut pool);
        })
        .unwrap();
        let buf = term.backend().buffer();
        let mut screen = String::new();
        for y in 0..30 {
            for x in 0..120 {
                screen.push_str(buf[(x, y)].symbol());
            }
            screen.push('\n');
        }
        assert!(
            screen.contains("press [Enter] to park & start"),
            "missing park offer:\n{screen}"
        );

        handle_modal_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut st,
            &workers,
        );
        assert!(st.modal.is_none());
        match a_rx
            .try_recv()
            .expect("second Enter should dispatch NewStream")
        {
            ActionCmd::NewStream {
                project,
                stream,
                agent,
                park_first,
                ..
            } => {
                assert_eq!(project, "acme");
                assert_eq!(stream, "fresh");
                assert_eq!(agent, "local-gpu");
                assert_eq!(park_first.as_deref(), Some("desk/improve"));
            }
            other => panic!("expected ActionCmd::NewStream, got {other:?}"),
        }

        // 2) SwitchHarness: 1st Enter offers parking desk/improve; 2nd Enter dispatches SwitchHarness with park_first.
        let switchable = vec![
            "claude".into(),
            "codex".into(),
            "agy".into(),
            "local-gpu".into(),
        ];
        let mut sw =
            SwitchForm::from_stream_with_agents(&st.fleet.streams["acme/watch"], &switchable)
                .unwrap();
        sw.target_idx = sw.targets.iter().position(|t| t == "local-gpu").unwrap();
        st.modal = Some(ModalState::SwitchHarness(sw));

        handle_modal_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut st,
            &workers,
        );
        assert!(a_rx.try_recv().is_err());
        // acme/watch waits on a question: the second Enter asks before interrupting it,
        // the third switches.
        handle_modal_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut st,
            &workers,
        );
        assert!(a_rx.try_recv().is_err());
        handle_modal_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut st,
            &workers,
        );
        match a_rx
            .try_recv()
            .expect("third Enter should dispatch SwitchHarness")
        {
            ActionCmd::SwitchHarness {
                id,
                to,
                park_first,
                now,
                ..
            } => {
                assert_eq!(id, "acme/watch");
                assert_eq!(to, "local-gpu");
                assert_eq!(park_first.as_deref(), Some("desk/improve"));
                assert!(now);
            }
            other => panic!("expected ActionCmd::SwitchHarness, got {other:?}"),
        }

        // 3) Restoring a parked local-gpu stream opens ClosePrompt offering Park & Restore.
        let parked_gpu = StreamInfo {
            id: "acme/parked-gpu".into(),
            project: "acme".into(),
            name: "parked-gpu".into(),
            number: Some(9),
            agent: "local-gpu".into(),
            state: "parked".into(),
            state_label: "Parked".into(),
            in_desk: true,
            attached: false,
            touched_at: None,
            finished_at: None,
            dir: Some("/tmp".into()),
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
        st.fleet.streams.insert(parked_gpu.id.clone(), parked_gpu);
        request_restore_stream("acme/parked-gpu".into(), &mut st, &workers);
        match &st.modal {
            Some(ModalState::Close(c)) => {
                assert_eq!(c.gpu_conflict.as_deref(), Some("desk/improve"));
            }
            other => panic!("expected ClosePrompt with gpu_conflict, got {other:?}"),
        }
        handle_modal_key(
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE),
            &mut st,
            &workers,
        );
        match a_rx
            .try_recv()
            .expect("[r] should dispatch RestoreStream with park_first")
        {
            ActionCmd::RestoreStream { id, park_first, .. } => {
                assert_eq!(id, "acme/parked-gpu");
                assert_eq!(park_first.as_deref(), Some("desk/improve"));
            }
            other => panic!("expected ActionCmd::RestoreStream, got {other:?}"),
        }
    }

    #[test]
    fn local_wake_preserves_phoenix_requests_and_merges_only_agy_when_connected() {
        let mut st = sample_state();
        st.fleet.desk_connected = true;
        if let Some(s) = st.fleet.streams.get_mut("acme/watch") {
            s.state = "busy".into();
            s.state_label = "Working".into();
        }
        st.fleet.streams.insert(
            "acme/agy-one".into(),
            StreamInfo {
                id: "acme/agy-one".into(),
                project: "acme".into(),
                name: "agy-one".into(),
                number: Some(4),
                agent: "agy".into(),
                state: "busy".into(),
                state_label: "Working".into(),
                in_desk: true,
                attached: false,
                touched_at: None,
                finished_at: None,
                dir: Some("/tmp".into()),
                title: None,
                doing: Some("running tests".into()),
                limit: None,
                background: false,
                runner: Some("tmux".into()),
                pane: Some("%4".into()),
                steerable: true,
                recent: vec![],
                tmux_session: Some("acme/agy-one".into()),
                worktree: None,
                busy_since: None,
                finished_epoch: None,
                pane_in_mode: false,
                session_created: None,
            },
        );
        // Existing Phoenix-synced held request and busy Claude stream must NOT be clobbered.
        st.fleet.upsert_request(HeldRequest {
            id: "req-1".into(),
            stream_id: "acme/watch".into(),
            status: "waiting".into(),
            questions: vec![QuestionItem {
                question: "Continue?".into(),
                header: Some("Next".into()),
                multi_select: false,
                options: vec![QuestionOption {
                    label: "Yes".into(),
                    description: None,
                }],
            }],
            default_answers: None,
            deadline_at: None,
            waits_because: None,
            second_opinion: None,
            second_agrees: None,
            inserted_at: Some("2026-12-05T17:28:00Z".into()),
        });

        let (a_tx, a_rx) = bounded(8);
        let (g_tx, _g_rx) = bounded(8);
        let workers = Workers {
            action_tx: a_tx,
            git_tx: g_tx,
        };

        // Simulate `desk-agy-hook` wake: local snapshot has empty requests and tmux `@desk=needs you`
        // on the non-agy stream, plus `needs you` on the agy stream.
        let mut fake_claude = st.fleet.streams["acme/watch"].clone();
        fake_claude.state = "needs you".into();
        fake_claude.state_label = "Needs you".into();
        let mut fake_agy = st.fleet.streams["acme/agy-one"].clone();
        fake_agy.state = "needs you: approval".into();
        fake_agy.state_label = "Needs you".into();
        let local_snap = crate::model::CockpitSnapshot {
            streams: vec![fake_claude, fake_agy],
            projects: vec![],
            requests: vec![],
            ..Default::default()
        };

        apply_sync(SyncEvent::LocalWake(local_snap), &mut st, &workers);

        // Phoenix requests preserved; non-agy stream was NOT flipped to Needs you; agy stream DID update.
        assert!(st.fleet.requests.contains_key("req-1"));
        assert_eq!(st.fleet.streams["acme/watch"].normalized_label(), "Working");
        assert_eq!(
            st.fleet.streams["acme/agy-one"].normalized_label(),
            "Needs you"
        );

        // Pressing `x` in Inspector Overview dismisses the active stream's question.
        st.slots = vec!["acme/watch".into()];
        st.active_slot = 0;
        st.focus = FocusTarget::Inspector;
        st.inspector_tab = InspectorTab::Overview;
        handle_inspector_key(
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE),
            &mut st,
            &workers,
            None,
        );
        assert!(st.fleet.request_for_stream("acme/watch").is_none());
        match a_rx.try_recv().expect("x should dispatch DismissRequest") {
            ActionCmd::DismissRequest { req_id, stream_id } => {
                assert_eq!(req_id, "req-1");
                assert_eq!(stream_id, "acme/watch");
            }
            other => panic!("expected ActionCmd::DismissRequest, got {other:?}"),
        }
    }

    #[test]
    fn quiet_linear_rail_renders_clean_left_status_gutter_without_emojis_or_collision_spam() {
        let mut st = sample_state();
        // Add a parked stream + duplicate-dir live stream to verify zero `⏸`/`⚡`/`⚠` noise.
        let mut parked = st.fleet.streams["desk/improve"].clone();
        parked.id = "acme/parked-one".into();
        parked.project = "acme".into();
        parked.name = "parked-one".into();
        parked.state = "parked".into();
        parked.state_label = "Parked".into();
        st.fleet.streams.insert(parked.id.clone(), parked);

        let mut twin = st.fleet.streams["acme/watch"].clone();
        twin.id = "acme/twin".into();
        twin.name = "twin".into();
        twin.state = "idle".into();
        twin.state_label = "Idle".into();
        st.fleet.streams.insert(twin.id.clone(), twin);

        let (p_tx, _p_rx) = bounded(4);
        let mut pool = PtyPool::new(2, None, p_tx);
        let mut term = Terminal::new(TestBackend::new(200, 45)).unwrap();
        term.draw(|f| {
            ui::draw(f, &mut st, &mut pool);
        })
        .unwrap();

        let buf = term.backend().buffer();
        // Extract just the left 38-col rail below top bar.
        let mut rail_text = String::new();
        for y in 1..44 {
            for x in 0..38 {
                rail_text.push_str(buf[(x, y)].symbol());
            }
            rail_text.push('\n');
        }
        assert!(
            rail_text.contains("FLEET ·"),
            "missing FLEET header:\n{rail_text}"
        );
        assert!(
            rail_text.contains("NEEDS YOU · 1"),
            "missing NEEDS YOU section:\n{rail_text}"
        );
        assert!(
            rail_text.contains("+ proj"),
            "missing + proj control:\n{rail_text}"
        );
        assert!(
            rail_text.contains("◌ parked-one"),
            "missing quiet parked glyph:\n{rail_text}"
        );
        assert!(
            rail_text.contains("park"),
            "missing park label:\n{rail_text}"
        );
        assert!(
            !rail_text.contains('⏸'),
            "color emoji ⏸ leaked into rail:\n{rail_text}"
        );
        assert!(
            !rail_text.contains('⚡'),
            "color emoji ⚡ leaked into rail:\n{rail_text}"
        );
        assert!(
            !rail_text.contains('⚠'),
            "shared-checkout ⚠ spam leaked into rail:\n{rail_text}"
        );
        assert!(
            st.hit_regions
                .iter()
                .any(|h| matches!(h.target, ClickTarget::RailNewProject)),
            "RailNewProject hit region missing"
        );
        assert!(
            st.hit_regions
                .iter()
                .any(|h| matches!(h.target, ClickTarget::RailProjectToggle(_))),
            "RailProjectToggle hit region missing"
        );
        assert!(
            st.hit_regions
                .iter()
                .any(|h| matches!(h.target, ClickTarget::RailProjectAdd(_))),
            "RailProjectAdd hit region missing"
        );
    }

    #[test]
    fn resume_chat_modal_opens_filters_renders_and_dispatches_adopt_chat() {
        let mut st = sample_state();
        st.fleet.projects = vec![
            crate::model::ProjectInfo {
                name: "acme".into(),
                dir: "/tmp/acme".into(),
            },
            crate::model::ProjectInfo {
                name: "desk".into(),
                dir: "/tmp/desk".into(),
            },
        ];
        st.slots = vec!["acme/watch".into()];
        st.active_slot = 0;

        let (a_tx, a_rx) = bounded(8);
        let (g_tx, _g_rx) = bounded(8);
        let workers = Workers {
            action_tx: a_tx,
            git_tx: g_tx,
        };
        let (p_tx, _p_rx) = bounded(4);
        let mut pool = PtyPool::new(2, None, p_tx);
        let tmux = TmuxClient::from_env();

        // Press Alt+o to open Resume Past Chat modal (defaults to active project `acme`).
        handle_key(
            KeyEvent::new(KeyCode::Char('o'), KeyModifiers::ALT),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert!(matches!(st.modal, Some(ModalState::ResumeChat(_))));
        assert!(matches!(a_rx.try_recv(), Ok(ActionCmd::LoadSavedChats)));

        // Deliver saved chats from worker.
        let now_ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        apply_action_outcome(
            ActionOutcome {
                ok: true,
                saved_chats: Some(vec![
                    crate::model::SavedChat {
                        id: "11111111-2222-3333-4444-555555555555".into(),
                        agent: "claude".into(),
                        project: "acme".into(),
                        dir: "/tmp/acme".into(),
                        title: "Billing reconciliation audit".into(),
                        preview: "Audit billing reconciliation".into(),
                        suggested_name: "billing-audit".into(),
                        updated_at: now_ts - 600,
                        in_stream: None,
                        live: false,
                    },
                    crate::model::SavedChat {
                        id: "aaaa1111-bbbb-cccc-dddd-eeeeeeeeeeee".into(),
                        agent: "agy".into(),
                        project: "desk".into(),
                        dir: "/tmp/desk".into(),
                        title: "Sidebar typography polish".into(),
                        preview: "Sidebar typography polish".into(),
                        suggested_name: "sidebar-polish".into(),
                        updated_at: now_ts - 120,
                        in_stream: None,
                        live: false,
                    },
                ]),
                ..Default::default()
            },
            &mut st,
            &mut pool,
            &tmux,
            &workers,
        );

        // Modal should still be open, filtered to `acme` (1 item) with suggested stream name.
        let mut term = Terminal::new(TestBackend::new(120, 36)).unwrap();
        term.draw(|f| {
            ui::draw(f, &mut st, &mut pool);
        })
        .unwrap();
        let buf = term.backend().buffer();
        let mut screen = String::new();
        for y in 0..36 {
            for x in 0..120 {
                screen.push_str(buf[(x, y)].symbol());
            }
            screen.push('\n');
        }
        assert!(
            screen.contains("Resume Past Chat into Desk"),
            "modal title missing:\n{screen}"
        );
        assert!(
            screen.contains("Billing reconciliation audit"),
            "filtered acme chat missing:\n{screen}"
        );
        assert!(
            !screen.contains("Sidebar typography polish"),
            "desk chat should be hidden while filtered to acme:\n{screen}"
        );

        // Cycle project filter right (`acme` -> `desk`), verify `agy` chat appears, then press Enter.
        handle_key(
            KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert!(st.modal.is_none(), "modal should close on valid Enter");
        match a_rx.try_recv().expect("Enter should dispatch AdoptChat") {
            ActionCmd::AdoptChat {
                session_id,
                project,
                stream,
                agent,
                dir,
                park_first,
            } => {
                assert_eq!(session_id, "aaaa1111-bbbb-cccc-dddd-eeeeeeeeeeee");
                assert_eq!(project, "desk");
                assert_eq!(stream, "sidebar-polish");
                assert_eq!(agent, "agy");
                assert_eq!(dir.as_deref(), Some("/tmp/desk"));
                assert!(park_first.is_none());
            }
            other => panic!("expected ActionCmd::AdoptChat, got {other:?}"),
        }
    }

    #[test]
    fn inspector_lists_changed_md_docs_as_clickable_links_and_opens_on_click() {
        let tmp = std::env::temp_dir().join(format!("desk-insp-md-click-{}", std::process::id()));
        let drafts = tmp.join("drafts");
        let _ = std::fs::create_dir_all(&drafts);
        let doc = drafts.join("2026-12-05-ask.md");
        std::fs::write(
            &doc,
            "# Draft Ask\n\n| File | Status |\n| --- | --- |\n| `a.md` | Done |\n",
        )
        .unwrap();

        let mut st = sample_state();
        st.slots = vec!["acme/watch".into()];
        st.active_slot = 0;
        st.show_inspector = true;
        st.inspector_tab = InspectorTab::Overview;
        st.fleet.desk_connected = true;
        let dir_str = tmp.to_string_lossy().into_owned();
        if let Some(s) = st.fleet.streams.get_mut("acme/watch") {
            s.dir = Some(dir_str.clone());
        }
        st.git_cache.insert(
            dir_str.clone(),
            GitSnapshot {
                refreshed: None,
                dir: dir_str,
                is_repo: true,
                branch: "main".into(),
                ahead: 0,
                behind: 0,
                files: vec![crate::git::GitFileStatus {
                    xy: " M".into(),
                    path: "drafts/2026-12-05-ask.md".into(),
                }],
                diff_lines: vec![],
                commits: vec![],
            },
        );

        let (p_tx, _p_rx) = bounded(4);
        let mut pool = PtyPool::new(2, None, p_tx);
        let mut term = Terminal::new(TestBackend::new(220, 42)).unwrap();
        let mut areas_out = None;
        term.draw(|f| {
            let (a, _) = ui::draw(f, &mut st, &mut pool);
            areas_out = Some(a);
        })
        .unwrap();

        let canon = std::fs::canonicalize(&doc).unwrap();
        let expected_url = format!("deskfile://{}", canon.display());
        let hit = st
            .link_hits
            .iter()
            .find(|h| h.url == expected_url)
            .cloned()
            .expect("expected clickable deskfile:// link in Inspector CHANGED DOCS");
        let (row, x0, _) = hit.spans[0];

        let (a_tx, _a_rx) = bounded(8);
        let (g_tx, _g_rx) = bounded(8);
        let workers = Workers {
            action_tx: a_tx,
            git_tx: g_tx,
        };
        handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: x0,
                row,
                modifiers: KeyModifiers::CONTROL,
            },
            &mut st,
            &mut pool,
            &workers,
            areas_out.as_ref(),
        );
        let toast_text = st.toast.as_ref().map(|t| t.text.as_str()).unwrap_or("");
        assert!(
            toast_text.contains("Opened 2026-12-05-ask.md") && toast_text.contains("Desk viewer"),
            "unexpected toast: {toast_text:?}"
        );

        // Also verify standalone fallback mode generates an HTML preview without Phoenix.
        st.fleet.desk_connected = false;
        st.toast = None;
        handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: x0,
                row,
                modifiers: KeyModifiers::CONTROL,
            },
            &mut st,
            &mut pool,
            &workers,
            areas_out.as_ref(),
        );
        let toast_text = st.toast.as_ref().map(|t| t.text.as_str()).unwrap_or("");
        assert!(
            toast_text.contains("Opened 2026-12-05-ask.md") && toast_text.contains("HTML preview"),
            "unexpected standalone toast: {toast_text:?}"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn settings_modal_is_responsive_and_hot_applies_default_harness_sound_bidi_harnesses_and_colors()
     {
        // Start from a clean in-memory config and always reset afterwards.
        config::apply_in_memory(config::UserConfig::default());

        let mut st = sample_state();
        st.fleet.projects = vec![
            crate::model::ProjectInfo {
                name: "acme".into(),
                dir: "/tmp/acme".into(),
            },
            crate::model::ProjectInfo {
                name: "desk".into(),
                dir: "/tmp/desk".into(),
            },
        ];
        let (a_tx, _a_rx) = bounded(8);
        let (g_tx, _g_rx) = bounded(8);
        let workers = Workers {
            action_tx: a_tx,
            git_tx: g_tx,
        };
        let (p_tx, _p_rx) = bounded(4);
        let mut pool = PtyPool::new(2, None, p_tx);

        // Open Settings via Alt+,
        handle_key(
            KeyEvent::new(KeyCode::Char(','), KeyModifiers::ALT),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert!(matches!(st.modal, Some(ModalState::Settings(_))));

        // Tab 1 (General): move to row 1 (Default harness), cycle claude -> agy.
        handle_key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        handle_key(
            KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert_eq!(config::default_agent(), "agy");
        let new_form = NewStreamForm::for_state(&st, None);
        assert_eq!(new_form.selected_agent(), "agy");

        // Move to row 4 (Chime volume), decrease volume 100% -> 90%, and trigger [t] test bell.
        for _ in 0..3 {
            handle_key(
                KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
                &mut st,
                &mut pool,
                &workers,
                None,
            );
        }
        handle_key(
            KeyEvent::new(KeyCode::Left, KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert_eq!(st.pending_sound_volume, Some(0.9));
        handle_key(
            KeyEvent::new(KeyCode::Char('t'), KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert_eq!(st.pending_bell, Some(BellKind::Done));
        assert!(st.pending_bell_force);

        // Tab 2 (Interface): cycle BiDi auto -> on -> off, and code opener browser -> editor.
        handle_key(
            KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        for _ in 0..3 {
            handle_key(
                KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
                &mut st,
                &mut pool,
                &workers,
                None,
            );
        }
        handle_key(
            KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert_eq!(config::bidi_mode(), "on");
        handle_key(
            KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert_eq!(config::bidi_mode(), "off");
        handle_key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        handle_key(
            KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert_eq!(config::code_opener(), "editor");

        // Tab 3 (Harnesses): add custom harness `local-ai`, toggle exclusive_slot -> gpu, then delete it.
        handle_key(
            KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        handle_key(
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        for ch in "local-ai".chars() {
            handle_key(
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                &mut st,
                &mut pool,
                &workers,
                None,
            );
        }
        handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert!(config::configured_agents().contains(&"local-ai".to_string()));
        for _ in 0..8 {
            handle_key(
                KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
                &mut st,
                &mut pool,
                &workers,
                None,
            );
        }
        handle_key(
            KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert!(config::harness_is_gpu_slot("local-ai"));

        // Render all 4 tabs across desktop (160x40), compact (88x26), mobile (44x18), and tiny (36x14)!
        for &(w, h) in &[(160u16, 40u16), (88, 26), (44, 18), (36, 14)] {
            for tab_key in ['1', '2', '3', '4'] {
                handle_key(
                    KeyEvent::new(KeyCode::Char(tab_key), KeyModifiers::NONE),
                    &mut st,
                    &mut pool,
                    &workers,
                    None,
                );
                let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
                term.draw(|f| {
                    ui::draw(f, &mut st, &mut pool);
                })
                .unwrap();
                let buf = term.backend().buffer();
                let mut screen = String::new();
                for y in 0..h {
                    for x in 0..w {
                        screen.push_str(buf[(x, y)].symbol());
                    }
                    screen.push('\n');
                }
                assert!(
                    screen.contains("Settings"),
                    "Settings title missing at {w}x{h} tab {tab_key}:\n{screen}"
                );
                if tab_key == '4' && w <= 88 && h >= 14 {
                    assert!(
                        screen.contains("/tmp/acme"),
                        "Selected project path missing in compact detail strip at {w}x{h}:\n{screen}"
                    );
                }
            }
        }

        // Tab 4 (Projects): cycle acme color -> mint.
        handle_key(
            KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert_eq!(config::project_color_override("acme"), Some(theme::MINT));

        // Mouse interactions: render at 100x28, click Tab 1 pill, click row 2 (Default worktree) to select
        // then click again to toggle On, scroll down with wheel, and click outside to close.
        let mut term = Terminal::new(TestBackend::new(100, 28)).unwrap();
        term.draw(|f| {
            ui::draw(f, &mut st, &mut pool);
        })
        .unwrap();
        let tab1_rect = st
            .hit_regions
            .iter()
            .find(|r| matches!(r.target, ClickTarget::SettingsTab(SettingsTab::General)))
            .expect("Tab 1 hit region")
            .rect;
        handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: tab1_rect.x + 1,
                row: tab1_rect.y,
                modifiers: KeyModifiers::NONE,
            },
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert!(matches!(
            &st.modal,
            Some(ModalState::Settings(f)) if f.tab == SettingsTab::General
        ));

        term.draw(|f| {
            ui::draw(f, &mut st, &mut pool);
        })
        .unwrap();
        let row2_rect = st
            .hit_regions
            .iter()
            .find(|r| matches!(r.target, ClickTarget::SettingsRow(2)))
            .expect("Row 2 hit region")
            .rect;
        // First click selects row 2
        handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: row2_rect.x + 4,
                row: row2_rect.y,
                modifiers: KeyModifiers::NONE,
            },
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert!(!config::default_worktree());
        // Second click toggles Default worktree -> On
        handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: row2_rect.x + 4,
                row: row2_rect.y,
                modifiers: KeyModifiers::NONE,
            },
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert!(config::default_worktree());

        // Scroll wheel moves selection down to row 3
        handle_mouse(
            MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: row2_rect.x + 4,
                row: row2_rect.y,
                modifiers: KeyModifiers::NONE,
            },
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert!(matches!(
            &st.modal,
            Some(ModalState::Settings(f)) if f.row == 3
        ));

        // Click outside modal (0, 0) closes Settings cleanly.
        handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            },
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert!(st.modal.is_none());

        // Clicking top-bar ⚙ button reopens Settings.
        term.draw(|f| {
            ui::draw(f, &mut st, &mut pool);
        })
        .unwrap();
        let gear_rect = st
            .hit_regions
            .iter()
            .find(|r| matches!(r.target, ClickTarget::TopBarSettings))
            .expect("TopBarSettings hit region")
            .rect;
        handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: gear_rect.x + 1,
                row: gear_rect.y,
                modifiers: KeyModifiers::NONE,
            },
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert!(matches!(st.modal, Some(ModalState::Settings(_))));

        // Close Settings cleanly with Esc.
        handle_key(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert!(st.modal.is_none());

        // Restore default in-memory config for sibling unit tests.
        config::apply_in_memory(config::UserConfig::default());
    }

    #[test]
    fn settings_modal_preserves_quoted_extra_args_guards_project_delete_and_refuses_corrupt_disk_save()
     {
        let dir =
            std::env::temp_dir().join(format!("desk-settings-ui-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("config.json");
        let proj_path = dir.join("projects.json");
        std::fs::write(&cfg_path, "{\"owner\": \"Alex\"}\n").unwrap();
        std::fs::write(
            &proj_path,
            "{\"desk\": \"/tmp\", \"empty-proj\": \"/tmp\"}\n",
        )
        .unwrap();
        config::set_test_config_path(Some(cfg_path.clone()));
        config::set_test_projects_path(Some(proj_path.clone()));
        config::reload_from_disk().unwrap();

        let mut st = sample_state();
        // sample_state() already has live in-desk streams under "desk"; add an unused "empty-proj"
        // so we can verify both guarded refusal and clean deletion on disk.
        st.fleet.projects = vec![
            crate::model::ProjectInfo {
                name: "desk".into(),
                dir: "/tmp".into(),
            },
            crate::model::ProjectInfo {
                name: "empty-proj".into(),
                dir: "/tmp".into(),
            },
        ];

        let (a_tx, _a_rx) = bounded(8);
        let (g_tx, _g_rx) = bounded(8);
        let workers = Workers {
            action_tx: a_tx,
            git_tx: g_tx,
        };
        let (p_tx, _p_rx) = bounded(4);
        let mut pool = PtyPool::new(2, None, p_tx);

        // 1) Tab 3: edit extra_args with quoted spaces and verify exact disk persistence.
        handle_key(
            KeyEvent::new(KeyCode::Char(','), KeyModifiers::ALT),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        handle_key(
            KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        for _ in 0..4 {
            handle_key(
                KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
                &mut st,
                &mut pool,
                &workers,
                None,
            );
        }
        handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        for ch in "--system \"be terse\"".chars() {
            handle_key(
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                &mut st,
                &mut pool,
                &workers,
                None,
            );
        }
        handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        let disk_cfg =
            config::parse_config_strict(&std::fs::read_to_string(&cfg_path).unwrap()).unwrap();
        assert_eq!(
            disk_cfg.harnesses["claude"].extra_args,
            vec!["--system", "be terse"]
        );
        // Re-opening edit and pressing Enter without changes must NOT split "be terse"!
        handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        let disk_cfg2 =
            config::parse_config_strict(&std::fs::read_to_string(&cfg_path).unwrap()).unwrap();
        assert_eq!(
            disk_cfg2.harnesses["claude"].extra_args,
            vec!["--system", "be terse"]
        );

        // 2) Tab 4: deleting "desk" (has a live stream) must be refused; deleting "empty-proj" succeeds on disk.
        handle_key(
            KeyEvent::new(KeyCode::Char('4'), KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        handle_key(
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        handle_key(
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert!(st.fleet.projects.iter().any(|p| p.name == "desk"));
        handle_key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        handle_key(
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        handle_key(
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert!(!st.fleet.projects.iter().any(|p| p.name == "empty-proj"));
        let disk_projs: std::collections::BTreeMap<String, String> =
            serde_json::from_str(&std::fs::read_to_string(&proj_path).unwrap()).unwrap();
        assert!(!disk_projs.contains_key("empty-proj"));
        assert!(disk_projs.contains_key("desk"));

        // 3) Corrupt config.json on disk: toggling chime mute must fail cleanly without mutating state or clobbering disk!
        let corrupt = "{ \"owner\": \"Alex\", }\n";
        std::fs::write(&cfg_path, corrupt).unwrap();
        handle_key(
            KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        for _ in 0..3 {
            handle_key(
                KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
                &mut st,
                &mut pool,
                &workers,
                None,
            );
        }
        assert!(!st.sound_muted);
        handle_key(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert!(
            !st.sound_muted,
            "sound_muted must stay unchanged when save fails"
        );
        assert_eq!(std::fs::read_to_string(&cfg_path).unwrap(), corrupt);
        assert!(matches!(
            &st.modal,
            Some(ModalState::Settings(f)) if matches!(&f.status_msg, Some((m, true)) if m.contains("Invalid config.json"))
        ));

        config::set_test_config_path(None);
        config::set_test_projects_path(None);
        config::apply_in_memory(config::UserConfig::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn make_stream(
        id: &str,
        proj: &str,
        name: &str,
        agent: &str,
        state: &str,
        attached: bool,
    ) -> StreamInfo {
        StreamInfo {
            id: id.into(),
            project: proj.into(),
            name: name.into(),
            number: None,
            agent: agent.into(),
            state: state.into(),
            state_label: derive_state_label(state).into(),
            in_desk: true,
            attached,
            touched_at: None,
            finished_at: None,
            dir: Some(format!("/work/{proj}")),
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
        }
    }

    #[test]
    fn open_state_is_live_even_when_phoenix_sent_stopped_label() {
        let mut s = make_stream(
            "tests/local-test",
            "tests",
            "local-test",
            "local-gpu",
            "open",
            false,
        );
        // Simulate older Phoenix release sending `state_label: "Stopped"` for `"open"`.
        s.state_label = "Stopped".into();
        assert_eq!(s.normalized_label(), "Idle");
        assert!(
            s.is_open_live(),
            "open stream (e.g. Claude trust prompt) must be live"
        );
        assert_eq!(derive_state_label("open"), "Idle");
    }

    #[test]
    fn rapid_rail_restore_runs_in_background_dedupes_and_never_steals_focus() {
        let mut st = sample_state();
        st.fleet.streams.insert(
            "billing/a".into(),
            make_stream("billing/a", "billing", "a", "agy", "down", false),
        );
        st.fleet.streams.insert(
            "billing/b".into(),
            make_stream("billing/b", "billing", "b", "agy", "down", false),
        );
        st.slots = vec!["acme/watch".into()];
        st.active_slot = 0;
        st.focus = FocusTarget::Rail;
        st.sync_rail_cursor_to(Some("billing/a"));

        let (a_tx, a_rx) = bounded(16);
        let (g_tx, _g_rx) = bounded(8);
        let workers = Workers {
            action_tx: a_tx,
            git_tx: g_tx,
        };
        let (p_tx, _p_rx) = bounded(4);
        let mut pool = PtyPool::new(2, None, p_tx);
        let tmux = TmuxClient {
            socket: Some(format!("desk-nonexistent-test-{}", std::process::id())),
        };

        // Press 'r' on billing/a, press 'r' again (deduped!), move down to billing/b, press 'r'.
        handle_key(
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        handle_key(
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        handle_key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert_eq!(
            st.rail_stream_id_at(st.rail_cursor).as_deref(),
            Some("billing/b")
        );
        handle_key(
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );

        let cmd1 = a_rx.try_recv().expect("first restore queued");
        let cmd2 = a_rx.try_recv().expect("second restore queued");
        assert!(
            a_rx.try_recv().is_err(),
            "duplicate 'r' on billing/a must be ignored"
        );
        match cmd1 {
            ActionCmd::RestoreStream {
                id, open_target, ..
            } => {
                assert_eq!(id, "billing/a");
                assert_eq!(open_target, OpenTarget::Background);
            }
            other => panic!("expected RestoreStream for billing/a, got {other:?}"),
        }
        match cmd2 {
            ActionCmd::RestoreStream {
                id, open_target, ..
            } => {
                assert_eq!(id, "billing/b");
                assert_eq!(open_target, OpenTarget::Background);
            }
            other => panic!("expected RestoreStream for billing/b, got {other:?}"),
        }

        // When billing/a finishes restoring, focus MUST stay in Rail on billing/b and Stage MUST NOT jump!
        apply_action_outcome(
            ActionOutcome {
                ok: true,
                message: "Restored billing/a".into(),
                open_stream: None,
                only_focus_if_still_active: true,
                finished_restores: vec!["billing/a".into()],
                ..Default::default()
            },
            &mut st,
            &mut pool,
            &tmux,
            &workers,
        );
        assert_eq!(st.focus, FocusTarget::Rail);
        assert_eq!(
            st.rail_stream_id_at(st.rail_cursor).as_deref(),
            Some("billing/b")
        );
        assert_eq!(st.active_stream_id(), Some("acme/watch"));
        assert!(!st.restoring_streams.contains("billing/a"));
        assert!(st.restoring_streams.contains("billing/b"));

        // Even a Stage-originated restore (with open_stream = Some) MUST NOT yank focus if user moved away!
        apply_action_outcome(
            ActionOutcome {
                ok: true,
                message: "Restored billing/b".into(),
                open_stream: Some(("billing/b".into(), OpenTarget::Focus)),
                only_focus_if_still_active: true,
                finished_restores: vec!["billing/b".into()],
                ..Default::default()
            },
            &mut st,
            &mut pool,
            &tmux,
            &workers,
        );
        assert_eq!(st.focus, FocusTarget::Rail);
        assert_eq!(st.active_stream_id(), Some("acme/watch"));
        assert!(st.restoring_streams.is_empty());
    }

    #[test]
    fn restore_all_stopped_dispatches_single_batch_and_clears_markers() {
        let mut st = sample_state();
        st.fleet.streams.insert(
            "billing/s1".into(),
            make_stream("billing/s1", "billing", "s1", "agy", "down", false),
        );
        st.fleet.streams.insert(
            "billing/s2".into(),
            make_stream(
                "billing/s2",
                "billing",
                "s2",
                "claude",
                "agent exited",
                false,
            ),
        );
        st.fleet.streams.insert(
            "billing/p1".into(),
            make_stream("billing/p1", "billing", "p1", "claude", "parked", false),
        );
        st.focus = FocusTarget::Rail;

        let (a_tx, a_rx) = bounded(8);
        let (g_tx, _g_rx) = bounded(8);
        let workers = Workers {
            action_tx: a_tx,
            git_tx: g_tx,
        };
        let (p_tx, _p_rx) = bounded(4);
        let mut pool = PtyPool::new(2, None, p_tx);
        let tmux = TmuxClient {
            socket: Some(format!("desk-nonexistent-test2-{}", std::process::id())),
        };

        handle_key(
            KeyEvent::new(KeyCode::Char('A'), KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        let ids = match a_rx.try_recv() {
            Ok(ActionCmd::RestoreAllStopped { ids }) => ids,
            other => panic!("expected RestoreAllStopped, got {other:?}"),
        };
        assert_eq!(
            ids,
            vec!["billing/s1".to_string(), "billing/s2".to_string()]
        );
        assert!(st.restoring_streams.contains("billing/s1"));
        assert!(st.restoring_streams.contains("billing/s2"));
        assert!(
            !st.restoring_streams.contains("billing/p1"),
            "parked stream must not be bulk-restored"
        );

        // An unrelated single-stream restore queued after RestoreAllStopped must keep its marker!
        st.restoring_streams.insert("billing/p1".into());
        apply_action_outcome(
            ActionOutcome {
                ok: true,
                message: "Restored 2 stopped stream(s)".into(),
                finished_restores: ids,
                ..Default::default()
            },
            &mut st,
            &mut pool,
            &tmux,
            &workers,
        );
        assert!(!st.restoring_streams.contains("billing/s1"));
        assert!(!st.restoring_streams.contains("billing/s2"));
        assert!(
            st.restoring_streams.contains("billing/p1"),
            "unrelated restore marker must stay intact"
        );
        assert_eq!(st.focus, FocusTarget::Rail);
    }

    #[test]
    fn move_tab_confirms_busy_and_gpu_conflict_before_dispatching_now_and_park_first() {
        let mut st = sample_state();
        let mut cfg = config::UserConfig::default();
        cfg.harnesses.insert(
            "local-gpu".into(),
            config::HarnessConfig {
                binary: Some("claude-local".into()),
                claude_like: Some(true),
                exclusive_slot: Some("gpu".into()),
                ..Default::default()
            },
        );
        config::apply_in_memory(cfg);

        // Live GPU holder inside Desk + busy outside local-gpu tab.
        st.fleet.streams.insert(
            "acme/gpu-holder".into(),
            make_stream(
                "acme/gpu-holder",
                "acme",
                "gpu-holder",
                "local-gpu",
                "idle",
                false,
            ),
        );
        let mut outside = make_stream("tab-1234", "acme", "tab-1234", "local-gpu", "busy", false);
        outside.in_desk = false;
        st.fleet.streams.insert(outside.id.clone(), outside.clone());

        let (a_tx, a_rx) = bounded(8);
        let (g_tx, _g_rx) = bounded(8);
        let workers = Workers {
            action_tx: a_tx,
            git_tx: g_tx,
        };
        st.modal = Some(ModalState::MoveTab(MoveTabForm::from_stream(&st, &outside)));

        // First Enter requests confirmation without dispatching.
        handle_modal_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut st,
            &workers,
        );
        assert!(a_rx.try_recv().is_err());
        assert!(matches!(
            &st.modal,
            Some(ModalState::MoveTab(f)) if f.confirm_force && f.park_holder_confirm.as_deref() == Some("acme/gpu-holder")
        ));

        // Second Enter dispatches MoveOutsideTab with now=true and park_first=Some("acme/gpu-holder").
        handle_modal_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut st,
            &workers,
        );
        match a_rx
            .try_recv()
            .expect("second Enter should dispatch MoveOutsideTab")
        {
            ActionCmd::MoveOutsideTab {
                session_id,
                now,
                park_first,
                ..
            } => {
                assert_eq!(session_id, "tab-1234");
                assert!(now);
                assert_eq!(park_first.as_deref(), Some("acme/gpu-holder"));
            }
            other => panic!("expected MoveOutsideTab, got {other:?}"),
        }

        // If the GPU holder was parked elsewhere between Enter 1 and Enter 2, do NOT send a stale park_first.
        st.modal = Some(ModalState::MoveTab(MoveTabForm::from_stream(&st, &outside)));
        handle_modal_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut st,
            &workers,
        );
        st.fleet.streams.get_mut("acme/gpu-holder").unwrap().state = "parked".into();
        st.fleet
            .streams
            .get_mut("acme/gpu-holder")
            .unwrap()
            .state_label = "Parked".into();
        handle_modal_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut st,
            &workers,
        );
        match a_rx
            .try_recv()
            .expect("second Enter should dispatch MoveOutsideTab without stale park_first")
        {
            ActionCmd::MoveOutsideTab {
                now, park_first, ..
            } => {
                assert!(now);
                assert_eq!(park_first, None);
            }
            other => panic!("expected MoveOutsideTab, got {other:?}"),
        }
        config::apply_in_memory(config::UserConfig::default());
    }

    #[test]
    fn jumps_to_two_digit_stream_numbers_via_alt_chord_and_leader() {
        let mut st = sample_state();
        for n in 4..=19 {
            let mut s = make_stream(
                &format!("billing/s{n}"),
                "billing",
                &format!("s{n}"),
                "agy",
                "idle",
                false,
            );
            s.number = Some(n);
            st.fleet.streams.insert(s.id.clone(), s);
        }

        let (a_tx, _a_rx) = bounded(8);
        let (g_tx, _g_rx) = bounded(8);
        let workers = Workers {
            action_tx: a_tx,
            git_tx: g_tx,
        };
        let (p_tx, _p_rx) = bounded(4);
        let mut pool = PtyPool::new(2, None, p_tx);

        // 1) Rapid Alt+1 then Alt+9 jumps to #19; Alt+1 then Alt+0 jumps to #10 (without resetting sizes).
        st.rail_width = Some(40);
        handle_key(
            KeyEvent::new(KeyCode::Char('1'), KeyModifiers::ALT),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        handle_key(
            KeyEvent::new(KeyCode::Char('9'), KeyModifiers::ALT),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert_eq!(st.active_stream_id(), Some("billing/s19"));

        handle_key(
            KeyEvent::new(KeyCode::Char('1'), KeyModifiers::ALT),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        handle_key(
            KeyEvent::new(KeyCode::Char('0'), KeyModifiers::ALT),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert_eq!(st.active_stream_id(), Some("billing/s10"));
        assert_eq!(
            st.rail_width,
            Some(40),
            "Alt+1 Alt+0 must jump to #10, not reset pane sizes"
        );

        // 2) Ctrl+Space then 1 then 4 jumps directly to #14 without transiently opening #1.
        handle_key(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        handle_key(
            KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert_eq!(
            st.active_stream_id(),
            Some("billing/s10"),
            "still on #10 while awaiting 2nd digit"
        );
        handle_key(
            KeyEvent::new(KeyCode::Char('4'), KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert_eq!(st.active_stream_id(), Some("billing/s14"));

        // 3) Ctrl+Space then 5 jumps immediately to #5 since no #5x stream exists.
        handle_key(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        handle_key(
            KeyEvent::new(KeyCode::Char('5'), KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert_eq!(st.active_stream_id(), Some("billing/s5"));
    }

    #[test]
    fn rail_x_on_project_header_opens_remove_project_modal_and_guards_active_streams() {
        config::apply_in_memory(config::UserConfig::default());
        let mut st = sample_state();
        st.fleet.projects.push(ProjectInfo {
            name: "empty-proj".into(),
            dir: "/tmp/empty-proj".into(),
        });
        st.fleet
            .projects
            .sort_by(|a, b| config::compare_projects(&a.name, &b.name));
        st.focus = FocusTarget::Rail;

        let rows = st.fleet.rail_rows(&st.rail_filter, &st.collapsed_projects);
        let acme_hdr = rows
            .iter()
            .position(|r| matches!(r, RailRow::ProjectHeader { name, .. } if name == "acme"))
            .expect("acme project header present");
        st.rail_cursor = acme_hdr;

        let (a_tx, a_rx) = bounded(8);
        let (g_tx, _g_rx) = bounded(8);
        let workers = Workers {
            action_tx: a_tx,
            git_tx: g_tx,
        };
        let (p_tx, _p_rx) = bounded(4);
        let mut pool = PtyPool::new(2, None, p_tx);

        // Pressing x on a ProjectHeader opens RemoveProject (NOT ClosePrompt for active Stage stream!).
        handle_key(
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert!(matches!(
            &st.modal,
            Some(ModalState::RemoveProject(f)) if f.selected().map(|(n, _)| n) == Some("acme")
        ));

        // Render blocked state cleanly; pressing Enter must NOT dispatch RemoveProject while acme has streams.
        let mut term = Terminal::new(TestBackend::new(100, 30)).unwrap();
        term.draw(|f| ui::modals::render(f, &mut st)).unwrap();
        handle_modal_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut st,
            &workers,
        );
        assert!(
            a_rx.try_recv().is_err(),
            "cannot remove project with streams"
        );
        assert!(matches!(st.modal, Some(ModalState::RemoveProject(_))));

        // Cycle to empty-proj, render, and press Enter -> dispatches ActionCmd::RemoveProject.
        loop {
            let cur = match &st.modal {
                Some(ModalState::RemoveProject(f)) => f.selected().map(|(n, _)| n.to_string()),
                _ => None,
            };
            if cur.as_deref() == Some("empty-proj") {
                break;
            }
            handle_modal_key(
                KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
                &mut st,
                &workers,
            );
        }
        term.draw(|f| ui::modals::render(f, &mut st)).unwrap();
        handle_modal_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut st,
            &workers,
        );
        match a_rx.try_recv().expect("RemoveProject dispatched") {
            ActionCmd::RemoveProject { name } => assert_eq!(name, "empty-proj"),
            other => panic!("expected RemoveProject, got {other:?}"),
        }
    }

    #[test]
    fn reordering_projects_in_rail_and_settings_persists_order_and_updates_stream_numbers() {
        let dir = std::env::temp_dir().join(format!("desk-proj-order-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("config.json");
        let proj_path = dir.join("projects.json");
        let runners_path = dir.join("runners.json");
        std::fs::write(&cfg_path, "{\"project_colors\": {\"zeta\": \"mint\"}}\n").unwrap();
        std::fs::write(
            &proj_path,
            "{\"acme\": \"/tmp/acme\", \"beta\": \"/tmp/beta\", \"zeta\": \"/tmp/zeta\"}\n",
        )
        .unwrap();
        std::fs::write(&runners_path, "{\"zeta\": \"aoe\", \"acme\": \"tmux\"}\n").unwrap();

        config::set_test_config_path(Some(cfg_path.clone()));
        config::set_test_projects_path(Some(proj_path.clone()));
        let _ = config::reload_from_disk();

        let mut st = sample_state();
        st.fleet.projects = vec![
            ProjectInfo {
                name: "acme".into(),
                dir: "/tmp/acme".into(),
            },
            ProjectInfo {
                name: "beta".into(),
                dir: "/tmp/beta".into(),
            },
            ProjectInfo {
                name: "zeta".into(),
                dir: "/tmp/zeta".into(),
            },
        ];
        let mut beta_s = make_stream("beta/api", "beta", "api", "claude", "idle", false);
        beta_s.number = Some(10);
        st.fleet.streams.insert(beta_s.id.clone(), beta_s);
        st.focus = FocusTarget::Rail;

        let (a_tx, _a_rx) = bounded(8);
        let (g_tx, _g_rx) = bounded(8);
        let workers = Workers {
            action_tx: a_tx,
            git_tx: g_tx,
        };
        let (p_tx, _p_rx) = bounded(4);
        let mut pool = PtyPool::new(2, None, p_tx);

        // Position Rail cursor on `beta` project header and press K (move up above `acme`).
        let rows = st.fleet.rail_rows(&st.rail_filter, &st.collapsed_projects);
        let beta_hdr = rows
            .iter()
            .position(|r| matches!(r, RailRow::ProjectHeader { name, .. } if name == "beta"))
            .unwrap();
        st.rail_cursor = beta_hdr;
        handle_key(
            KeyEvent::new(KeyCode::Char('K'), KeyModifiers::SHIFT),
            &mut st,
            &mut pool,
            &workers,
            None,
        );

        // `beta` is now first in Rail, config.json persisted `project_order`, and `beta/api` became #1!
        let next_rows = st.fleet.rail_rows(&st.rail_filter, &st.collapsed_projects);
        let headers: Vec<&str> = next_rows
            .iter()
            .filter_map(|r| match r {
                RailRow::ProjectHeader { name, .. } => Some(name.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(headers[0], "beta");
        assert!(matches!(
            next_rows.get(st.rail_cursor),
            Some(RailRow::ProjectHeader { name, .. }) if name == "beta"
        ));
        assert_eq!(
            st.fleet.streams.get("beta/api").and_then(|s| s.number),
            Some(1)
        );
        let disk_cfg =
            config::parse_config_strict(&std::fs::read_to_string(&cfg_path).unwrap()).unwrap();
        assert_eq!(disk_cfg.project_order[0], "beta");

        // In Settings -> Projects tab, move `zeta` up via Shift+Up and then delete `zeta` (0 streams) ->
        // removes from projects.json, runners.json, project_colors, and project_order!
        let mut form = SettingsForm::for_state(&st);
        form.switch_tab(SettingsTab::Projects);
        let zeta_row = form.projects.iter().position(|(n, _)| n == "zeta").unwrap();
        form.row = zeta_row;
        assert!(form.move_selected_project(-1).unwrap());
        assert_eq!(
            form.selected_project().map(|(n, _)| n.as_str()),
            Some("zeta")
        );
        let active_projects: Vec<String> = st
            .fleet
            .streams
            .values()
            .filter(|s| s.in_desk)
            .map(|s| s.project.clone())
            .collect();
        assert_eq!(
            form.delete_selected_project(&active_projects).unwrap(),
            "zeta"
        );
        let projects_after: std::collections::BTreeMap<String, String> =
            serde_json::from_str(&std::fs::read_to_string(&proj_path).unwrap()).unwrap();
        assert!(!projects_after.contains_key("zeta"));
        let runners_after: std::collections::BTreeMap<String, String> =
            serde_json::from_str(&std::fs::read_to_string(&runners_path).unwrap()).unwrap();
        assert!(!runners_after.contains_key("zeta"));
        let cfg_after =
            config::parse_config_strict(&std::fs::read_to_string(&cfg_path).unwrap()).unwrap();
        assert!(!cfg_after.project_colors.contains_key("zeta"));
        assert!(!cfg_after.project_order.iter().any(|p| p == "zeta"));
        // Boundary move on top project is a clean no-op returning Ok(None).
        assert_eq!(
            config::move_project_in_order(&["beta".into(), "acme".into()], "beta", -1).unwrap(),
            None
        );

        config::set_test_config_path(None);
        config::set_test_projects_path(None);
        config::apply_in_memory(config::UserConfig::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clear_prompt_multiline_fallback_and_safety_guards() {
        let now = Instant::now();
        let mut pending = crate::model::PendingPromptClear {
            stream_id: "acme/auth".into(),
            session_key: "acme/auth".into(),
            started_at: now,
            last_step_at: now,
            fallback_steps: 0,
            max_fallback_steps: 10,
            moved_to_bottom: false,
            last_hash: None,
            stalled_steps: 0,
        };

        // 1) Cursor on line 1 of a 4-line prompt moves down 2 lines to bottom first (without overshooting).
        let a1 = next_prompt_clear_action(
            vt_render::PromptBoxState {
                has_draft: true,
                inner_lines: 4,
                cursor_line_in_box: Some(1),
                content_hash: 111,
                ..Default::default()
            },
            &mut pending,
        );
        assert_eq!(a1, PromptClearAction::Send(b"\x1b[B\x1b[B".to_vec()));

        // 2) At bottom of multiline prompt (>1 line): sends Ctrl+E + Ctrl+U + Backspace.
        let a2 = next_prompt_clear_action(
            vt_render::PromptBoxState {
                has_draft: true,
                inner_lines: 4,
                cursor_line_in_box: Some(3),
                content_hash: 111,
                ..Default::default()
            },
            &mut pending,
        );
        assert_eq!(a2, PromptClearAction::Send(b"\x05\x15\x7f".to_vec()));

        // 3) Single remaining line sends Ctrl+E + Ctrl+U (no extra Backspace).
        let a3 = next_prompt_clear_action(
            vt_render::PromptBoxState {
                has_draft: true,
                inner_lines: 1,
                cursor_line_in_box: Some(0),
                content_hash: 222,
                ..Default::default()
            },
            &mut pending,
        );
        assert_eq!(a3, PromptClearAction::Send(b"\x05\x15".to_vec()));

        // 4) Once empty, completes immediately.
        let a4 = next_prompt_clear_action(
            vt_render::PromptBoxState {
                has_draft: false,
                inner_lines: 1,
                cursor_line_in_box: Some(0),
                content_hash: 0,
                ..Default::default()
            },
            &mut pending,
        );
        assert_eq!(a4, PromptClearAction::Done);

        // 5) If content hash stalls across consecutive steps, bails out cleanly without looping.
        let mut stalled = crate::model::PendingPromptClear {
            stream_id: "acme/auth".into(),
            session_key: "acme/auth".into(),
            started_at: now,
            last_step_at: now,
            fallback_steps: 0,
            max_fallback_steps: 10,
            moved_to_bottom: true,
            last_hash: None,
            stalled_steps: 0,
        };
        let stuck = vt_render::PromptBoxState {
            has_draft: true,
            inner_lines: 2,
            cursor_line_in_box: Some(1),
            content_hash: 999,
            ..Default::default()
        };
        assert!(matches!(
            next_prompt_clear_action(stuck, &mut stalled),
            PromptClearAction::Send(_)
        ));
        assert!(matches!(
            next_prompt_clear_action(stuck, &mut stalled),
            PromptClearAction::Send(_)
        ));
        assert_eq!(
            next_prompt_clear_action(stuck, &mut stalled),
            PromptClearAction::Stalled
        );

        // 6) Alt+c while agent is Working sends safe Ctrl+E+Ctrl+U (never Ctrl+C!),
        //    and refuses while Needs you (waiting on an interactive dialog).
        let mut st = sample_state();
        st.focus = FocusTarget::Stage(0);
        let active_id = st
            .active_stream_id()
            .expect("sample_state active stream")
            .to_string();
        st.fleet.streams.get_mut(&active_id).unwrap().state = "busy".into();
        st.fleet.streams.get_mut(&active_id).unwrap().state_label = "Working".into();
        assert_eq!(
            clear_prompt_outcome(&mut st, false, None, None, true),
            Some(("stage", b"\x05\x15".to_vec())),
            "Alt+c while Working should clear textbox with Ctrl+E+Ctrl+U without Ctrl+C"
        );
        st.fleet.streams.get_mut(&active_id).unwrap().state_label = "Needs you".into();
        let (a_tx, _a_rx) = bounded(8);
        let (g_tx, _g_rx) = bounded(8);
        let workers = Workers {
            action_tx: a_tx,
            git_tx: g_tx,
        };
        let (p_tx, _p_rx) = bounded(4);
        let mut pool = PtyPool::new(2, None, p_tx);
        handle_key(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::ALT),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert!(st.pending_prompt_clear.is_none());
        assert!(
            st.toast
                .as_ref()
                .is_some_and(|t| t.text.contains("waiting on a dialog")),
            "expected safety toast, got {:?}",
            st.toast
        );

        // 7) Alt+c while focused on Rail does nothing to the Stage stream.
        st.toast = None;
        st.focus = FocusTarget::Rail;
        handle_key(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::ALT),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert!(st.toast.is_none());
        assert!(st.pending_prompt_clear.is_none());

        // 8) Verify exact byte output & safety invariants via clear_prompt_outcome + tick_pending_prompt_clear_with_box.
        let mut st2 = sample_state();
        let active2 = st2.active_stream_id().unwrap().to_string();
        st2.fleet.streams.get_mut(&active2).unwrap().state = "idle".into();
        st2.fleet.streams.get_mut(&active2).unwrap().state_label = "Idle".into();
        st2.focus = FocusTarget::Stage(0);

        // 8a) Empty recognized prompt box -> sends 0 bytes!
        let empty_box = vt_render::PromptBoxState {
            has_draft: false,
            inner_lines: 1,
            cursor_line_in_box: Some(0),
            content_hash: 0,
            ..Default::default()
        };
        assert_eq!(
            clear_prompt_outcome(&mut st2, false, None, Some(empty_box), true),
            None
        );
        assert!(
            st2.toast
                .as_ref()
                .is_some_and(|t| t.text.contains("already empty"))
        );

        // 8b) Unrecognized prompt box (None), EVEN when typed_draft_streams is set -> sends 0 bytes (never blind Ctrl+C!).
        st2.typed_draft_streams.insert(active2.clone());
        assert_eq!(
            clear_prompt_outcome(&mut st2, false, None, None, true),
            None
        );
        assert!(
            st2.toast
                .as_ref()
                .is_some_and(|t| t.text.contains("not detected"))
        );

        // 8c) Recognized non-empty draft -> sends single Ctrl+C (0x03) and arms pending clear;
        // rapid second Alt+c within cooldown sends 0 bytes (no double-tap exit!).
        let draft_box = vt_render::PromptBoxState {
            has_draft: true,
            inner_lines: 3,
            cursor_line_in_box: Some(1),
            content_hash: 4242,
            ..Default::default()
        };
        assert_eq!(
            clear_prompt_outcome(&mut st2, false, None, Some(draft_box), true),
            Some(("stage", b"\x03".to_vec()))
        );
        assert!(st2.pending_prompt_clear.is_some());
        assert_eq!(
            clear_prompt_outcome(&mut st2, false, None, Some(draft_box), true),
            None,
            "repeat Alt+c while clearing must never send a second Ctrl+C"
        );

        // 8d) Tick sees empty box immediately -> finishes & removes draft markers.
        let (dirty, bytes) = tick_pending_prompt_clear_with_box(&mut st2, Some(empty_box));
        assert!(dirty);
        assert_eq!(bytes, None);
        assert!(st2.pending_prompt_clear.is_none());
        assert!(!st2.typed_draft_streams.contains(&active2));
        // Even right after completion, debounce prevents accidental repeat Ctrl+C within 1.2s.
        assert_eq!(
            clear_prompt_outcome(&mut st2, false, None, Some(draft_box), true),
            None
        );

        // 8e) Tick handles vanished prompt box cleanly (clears "Clearing prompt…" toast).
        st2.last_prompt_clear_at = None;
        assert_eq!(
            clear_prompt_outcome(&mut st2, false, None, Some(draft_box), true),
            Some(("stage", b"\x03".to_vec()))
        );
        let (dirty_vanish, bytes_vanish) = tick_pending_prompt_clear_with_box(&mut st2, None);
        assert!(dirty_vanish);
        assert_eq!(bytes_vanish, None);
        assert!(st2.toast.is_none());

        // 8f) Wall mode refuses Alt+c (never touches hidden active-slot stream).
        st2.last_prompt_clear_at = None;
        st2.mode = WorkspaceMode::Wall;
        assert_eq!(
            clear_prompt_outcome(&mut st2, false, None, Some(draft_box), true),
            None
        );
        assert_eq!(
            clear_prompt_outcome(&mut st2, true, None, Some(draft_box), true),
            None
        );
        assert!(
            st2.toast
                .as_ref()
                .is_some_and(|t| t.text.contains("Open a stream first"))
        );

        // 8g) Companion Shell: alt-screen app (vim/nano) refused; normal shell drops pending_shell_stage and sends Ctrl+E+Ctrl+U.
        st2.mode = WorkspaceMode::Focus;
        st2.focus = FocusTarget::CompanionShell;
        let shell_key = st2.active_shell_key();
        st2.pending_shell_stage
            .insert(shell_key.clone(), ("sudo ls".into(), Instant::now()));
        assert_eq!(
            clear_prompt_outcome(&mut st2, false, Some(true), None, false),
            None
        );
        assert!(
            st2.pending_shell_stage.contains_key(&shell_key),
            "alt-screen refusal keeps state"
        );
        assert_eq!(
            clear_prompt_outcome(&mut st2, true, Some(false), None, false),
            Some(("shell", b"\x05\x15".to_vec()))
        );
        assert!(!st2.pending_shell_stage.contains_key(&shell_key));
    }

    #[test]
    fn update_available_badge_renders_in_top_bar_and_settings_toggle_disables_it() {
        let dir = std::env::temp_dir().join(format!("desk-upd-toggle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("config.json");
        std::fs::write(&cfg_path, "{}\n").unwrap();
        config::set_test_config_path(Some(cfg_path.clone()));
        let _ = config::reload_from_disk();

        let mut st = sample_state();
        let (a_tx, _a_rx) = bounded(8);
        let (g_tx, _g_rx) = bounded(8);
        let workers = Workers {
            action_tx: a_tx,
            git_tx: g_tx,
        };
        apply_sync(
            SyncEvent::UpdateAvailable(Some("0.2.0".into())),
            &mut st,
            &workers,
        );
        assert_eq!(st.fleet.update_available.as_deref(), Some("0.2.0"));

        let mut term = Terminal::new(TestBackend::new(130, 1)).unwrap();
        term.draw(|f| {
            ui::top_bar::render(f, f.area(), &mut st);
        })
        .unwrap();
        let top_row: String = (0..130)
            .map(|x| term.backend().buffer()[(x, 0)].symbol())
            .collect();
        assert!(
            top_row.contains("↑ v0.2.0"),
            "expected update pill in top bar, got: {top_row}"
        );

        // Toggle Update check off in Settings -> General row 6 -> persists false and clears badge.
        let mut form = SettingsForm::for_state(&st);
        form.row = 6;
        adjust_setting_row(&mut form, &mut st, 1);
        assert_eq!(st.fleet.update_available, None);
        let disk =
            config::parse_config_strict(&std::fs::read_to_string(&cfg_path).unwrap()).unwrap();
        assert_eq!(disk.update_check, Some(false));

        config::set_test_config_path(None);
        config::apply_in_memory(config::UserConfig::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn queued_directive_renders_rail_badge_inspector_preview_and_x_cancels() {
        let mut st = sample_state();
        let (a_tx, a_rx) = bounded(4);
        let (g_tx, _g_rx) = bounded(4);
        let workers = Workers {
            action_tx: a_tx,
            git_tx: g_tx,
        };
        let (p_tx, _p_rx) = bounded(4);
        let mut pool = PtyPool::new(2, None, p_tx);

        let target_id = st.active_stream_id().unwrap().to_string();
        let q = crate::model::QueuedDirective {
            id: "del-123".into(),
            directive_id: "dir-456".into(),
            stream_id: target_id.clone(),
            from: Some("proj/sender".into()),
            read_only: true,
            hop: Some(1),
            summary: "Exact response schema?".into(),
            text: "(From proj/sender · hop 1/2 · READ-ONLY QUESTION)\nExact response schema?"
                .into(),
            inserted_at: None,
        };
        apply_sync(
            SyncEvent::DirectivesChanged {
                open: 1,
                queued: Some(vec![q]),
            },
            &mut st,
            &workers,
        );
        assert!(st.fleet.has_queued_directive(&target_id));

        // Rail shows subtle ✉ badge and Inspector Overview renders the 2-line preview with `X cancel`.
        let mut term = Terminal::new(TestBackend::new(140, 36)).unwrap();
        term.draw(|f| {
            let chunks = ratatui::layout::Layout::horizontal([
                ratatui::layout::Constraint::Length(34),
                ratatui::layout::Constraint::Fill(1),
            ])
            .split(f.area());
            ui::rail::render(f, chunks[0], &mut st);
            ui::inspector::render(f, chunks[1], &mut st);
        })
        .unwrap();
        let buf = term.backend().buffer();
        let mut screen = String::new();
        for y in 0..36 {
            for x in 0..140 {
                screen.push_str(buf[(x, y)].symbol());
            }
            screen.push('\n');
        }
        assert!(screen.contains("✉ "), "expected Rail ✉ badge in:\n{screen}");
        assert!(
            screen.contains("✉ QUEUED (from proj/sender · ask · hop 1/2) — X cancel"),
            "expected queued preview header in:\n{screen}"
        );
        assert!(screen.contains("Exact response schema?"));

        // Focusing Inspector Overview and pressing `X` (Shift+x) dispatches CancelDirective
        // without colliding with `x` (dismiss Held Question) or losing the badge before Phoenix confirms.
        st.focus = FocusTarget::Inspector;
        st.inspector_tab = InspectorTab::Overview;
        handle_key(
            KeyEvent::new(KeyCode::Char('X'), KeyModifiers::SHIFT),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert!(st.fleet.has_queued_directive(&target_id));
        match a_rx.try_recv().expect("CancelDirective dispatched") {
            ActionCmd::CancelDirective { id, stream_id } => {
                assert_eq!(id, "del-123");
                assert_eq!(stream_id, target_id);
            }
            other => panic!("expected CancelDirective, got {other:?}"),
        }
        // Once Phoenix broadcasts updated empty queue, the badge clears.
        apply_sync(
            SyncEvent::DirectivesChanged {
                open: 0,
                queued: Some(vec![]),
            },
            &mut st,
            &workers,
        );
        assert!(!st.fleet.has_queued_directive(&target_id));
    }

    #[test]
    fn phoenix_stream_changed_preserves_pane_and_evict_stale_views_handles_pane_change_and_missing_tmux()
     {
        let mut st = sample_state();
        let (a_tx, _a_rx) = bounded(4);
        let (g_tx, _g_rx) = bounded(4);
        let workers = Workers {
            action_tx: a_tx,
            git_tx: g_tx,
        };
        let stream_id = st.active_stream_id().unwrap().to_string();
        let sess_name = st.fleet.streams[&stream_id].session_target().unwrap();

        // Set initial pane %10 on the active live stream.
        st.fleet.streams.get_mut(&stream_id).unwrap().pane = Some("%10".into());

        // Phoenix SSE StreamChanged arrives with `pane: None` — `preserve_local_fields` must keep `%10`.
        let mut sse_update = st.fleet.streams[&stream_id].clone();
        sse_update.pane = None;
        sse_update.doing = Some("working".into());
        apply_sync(SyncEvent::StreamChanged(sse_update), &mut st, &workers);
        assert_eq!(st.fleet.streams[&stream_id].pane.as_deref(), Some("%10"));

        // Now test real eviction against a live isolated tmux view when pane changes (%10 -> %25)
        // and when TmuxSessions no longer contains the session.
        let sock = format!("desk-evict-test-{}", std::process::id());
        let _ = std::process::Command::new("tmux")
            .args(["-L", &sock, "kill-server"])
            .output();
        let created = std::process::Command::new("tmux")
            .args([
                "-L",
                &sock,
                "new-session",
                "-d",
                "-s",
                &sess_name,
                "sleep 30",
            ])
            .output()
            .unwrap();
        assert!(created.status.success());

        let (p_tx, _p_rx) = bounded(16);
        let mut pool = PtyPool::new(4, Some(sock.clone()), p_tx);
        let _ = pool
            .get_or_attach(&sess_name, 80, 24, std::slice::from_ref(&sess_name))
            .expect("attach test view");
        assert!(pool.get_existing(&sess_name).is_some());

        // 1) Pane ID changes from %10 -> %25: evict_stale_pty_views must drop the stale cached view.
        let prev_panes = snapshot_stream_panes(&st);
        st.fleet.streams.get_mut(&stream_id).unwrap().pane = Some("%25".into());
        evict_stale_pty_views(&mut pool, &st, &prev_panes, None);
        let kept_after_pane_change = pool.get_existing(&sess_name).is_some();

        // 2) Re-attach, then TmuxSessions arrives without `sess_name`: must evict immediately.
        let _ = pool
            .get_or_attach(&sess_name, 80, 24, std::slice::from_ref(&sess_name))
            .expect("re-attach test view");
        let prev_panes2 = snapshot_stream_panes(&st);
        let empty_tmux = std::collections::HashSet::new();
        evict_stale_pty_views(&mut pool, &st, &prev_panes2, Some(&empty_tmux));
        let kept_after_tmux_gone = pool.get_existing(&sess_name).is_some();

        pool.clear_all();
        let _ = std::process::Command::new("tmux")
            .args(["-L", &sock, "kill-server"])
            .output();

        assert!(
            !kept_after_pane_change,
            "stale view must be evicted when pane ID changes"
        );
        assert!(
            !kept_after_tmux_gone,
            "stale view must be evicted when session vanishes from TmuxSessions"
        );
    }

    #[test]
    fn mobile_borderless_tap_coordinates_and_mid_prompt_cursor_jumps() {
        use alacritty_terminal::Term;
        use alacritty_terminal::event::VoidListener;
        use alacritty_terminal::grid::Dimensions;
        use alacritty_terminal::term::{Config as TermConfig, TermMode};
        use alacritty_terminal::vte::ansi::Processor;

        struct Dims(usize, usize);
        impl Dimensions for Dims {
            fn total_lines(&self) -> usize {
                self.1
            }
            fn screen_lines(&self) -> usize {
                self.1
            }
            fn columns(&self) -> usize {
                self.0
            }
        }

        let mk_mouse = |kind: MouseEventKind, column: u16, row: u16| MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };

        // 1) Render a mobile-width (<85 cols) viewport with `Borders::TOP` and verify clicking
        //    column 0 (leftmost cell) and mid-prompt produce exact 0-based PTY coords with zero off-by-1 shift!
        let mut st = sample_state();
        st.mode = WorkspaceMode::Focus;
        st.focus = FocusTarget::Stage(0);
        let (a_tx, _a_rx) = bounded(8);
        let (g_tx, _g_rx) = bounded(8);
        let workers = Workers {
            action_tx: a_tx,
            git_tx: g_tx,
        };
        let (p_tx, _p_rx) = bounded(8);
        let mut pool = PtyPool::new(2, None, p_tx);

        let mut backend_term = Terminal::new(TestBackend::new(52, 24)).unwrap();
        let mut areas_out = None;
        backend_term
            .draw(|f| {
                let (a, _) = ui::draw(f, &mut st, &mut pool);
                areas_out = Some(a);
            })
            .unwrap();
        let areas = areas_out.expect("layout areas");
        let slot_rect = areas.stage_slots[0];
        let pty_rect = stage_slot_pty_rect(&st, 0, slot_rect);
        assert_eq!(
            pty_rect.x, 0,
            "mobile <85 cols uses Borders::TOP (no left border)"
        );
        assert_eq!(pty_rect.width, 52, "mobile <85 cols spans full 52 columns");
        assert_eq!(
            pty_rect.y,
            slot_rect.y + 1,
            "only top border offsets y by +1"
        );

        // Clicking col 0 inside pty_rect must arm PendingPaneClick::Stage with rx == 0 (not ignored!).
        handle_mouse(
            mk_mouse(MouseEventKind::Down(MouseButton::Left), 0, pty_rect.y + 6),
            &mut st,
            &mut pool,
            &workers,
            Some(&areas),
        );
        match st
            .selection
            .as_ref()
            .and_then(|s| s.pending_stage_click.as_ref())
        {
            Some(PendingPaneClick::Stage { rx, ry, .. }) => {
                assert_eq!((*rx, *ry), (0, 6));
            }
            other => panic!("expected PendingPaneClick::Stage at (0, 6), got {other:?}"),
        }

        // 2) `agy` single-row & multiline wrapped tap -> exact arrow bytes + Phase-2 settle on shorter line.
        let mut p: Processor = Processor::new();
        let rule = "─".repeat(52);
        let mut agy_term = Term::new(TermConfig::default(), &Dims(52, 12), VoidListener);
        let prompt = format!(
            "\x1b[6;1H{rule}\r\n> tap mod\r\n  second longer prompt line\r\n{rule}\x1b[8;28H"
        );
        p.advance(&mut agy_term, prompt.as_bytes());
        let tmux_mouse_mode = TermMode::SHOW_CURSOR | TermMode::MOUSE_MODE | TermMode::SGR_MOUSE;

        // 2a) Same-row tap on row 7 (second line, cursor at col 27): tap 'l' of "longer" (col 9) -> 18x Left.
        let down_same = mk_mouse(MouseEventKind::Down(MouseButton::Left), 9, 8);
        let up_same = mk_mouse(MouseEventKind::Up(MouseButton::Left), 9, 8);
        let (bytes_same, settle_same) = resolve_stage_tap_bytes(
            "agy",
            false,
            &agy_term,
            tmux_mouse_mode,
            (9, 7),
            down_same,
            up_same,
        );
        assert_eq!(settle_same, None);
        assert_eq!(bytes_same, b"\x1b[D".repeat(18));

        // 2b) Cross-row tap onto shorter row 6 (`> tap mod`, tapping 'o' at col 7 -> box line 0):
        //     Phase 1 sends 1x Up and requests settle to (7, box_line 0).
        let down_up = mk_mouse(MouseEventKind::Down(MouseButton::Left), 7, 7);
        let up_up = mk_mouse(MouseEventKind::Up(MouseButton::Left), 7, 7);
        let (bytes_up, settle_up) = resolve_stage_tap_bytes(
            "agy",
            false,
            &agy_term,
            tmux_mouse_mode,
            (7, 6),
            down_up,
            up_up,
        );
        assert_eq!(bytes_up, b"\x1b[A");
        assert_eq!(settle_up, Some((7, 0)));

        // Arm pending_tap_cursor; before redraw lands on box line 0, tick waits cleanly.
        let sess = st.active_stream().unwrap().session_target().unwrap();
        st.pending_tap_cursor = Some(PendingTapCursor {
            session_key: sess.clone(),
            target_col: 7,
            target_box_line: 0,
            deadline: Instant::now() + Duration::from_millis(300),
        });
        let (d0, b0) = tick_pending_tap_cursor_with_settle(&mut st, None, tmux_mouse_mode);
        assert!(!d0 && b0.is_empty() && st.pending_tap_cursor.is_some());

        // Simulate agy redraw moving cursor up onto shorter row 6 (clamped at end col 9):
        // Phase 2 settles Left 2 to col 7 ('o' of "mod") and disarms!
        p.advance(&mut agy_term, b"\x1b[7;10H");
        let delta = vt_render::plan_prompt_horizontal_settle(&agy_term, 7, 0);
        assert_eq!(delta, Some(-2));
        let (d1, b1) = tick_pending_tap_cursor_with_settle(&mut st, delta, tmux_mouse_mode);
        assert!(d1);
        assert_eq!(b1, b"\x1b[D\x1b[D");
        assert!(st.pending_tap_cursor.is_none());

        // Key press cancels any in-flight pending tap settle.
        st.pending_tap_cursor = Some(PendingTapCursor {
            session_key: sess,
            target_col: 7,
            target_box_line: 0,
            deadline: Instant::now() + Duration::from_millis(300),
        });
        handle_key(
            KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            Some(&areas),
        );
        assert!(st.pending_tap_cursor.is_none());

        // 3) `claude` mobile tap forwards exact 1-based SGR mouse coords (rx+1, ry+1) with zero offset.
        let (claude_bytes, claude_settle) = resolve_stage_tap_bytes(
            "claude",
            false,
            &agy_term,
            tmux_mouse_mode,
            (7, 6),
            down_up,
            up_up,
        );
        assert_eq!(claude_settle, None);
        assert_eq!(claude_bytes, b"\x1b[<0;8;7M\x1b[<0;8;7m");

        // 4) Companion shell: plain prompt emits horizontal Left arrows; mouse-tracking app (`vim`) gets SGR.
        let mut sh_term = Term::new(TermConfig::default(), &Dims(52, 6), VoidListener);
        p.advance(&mut sh_term, "\u{276f} echo mod".as_bytes());
        let sh_down = mk_mouse(MouseEventKind::Down(MouseButton::Left), 8, 1);
        let sh_up = mk_mouse(MouseEventKind::Up(MouseButton::Left), 8, 1);
        let sh_bytes =
            resolve_shell_tap_bytes(&sh_term, TermMode::SHOW_CURSOR, 8, 0, sh_down, sh_up);
        assert_eq!(sh_bytes, b"\x1b[D\x1b[D");
        let vim_bytes = resolve_shell_tap_bytes(&sh_term, tmux_mouse_mode, 8, 0, sh_down, sh_up);
        assert_eq!(vim_bytes, b"\x1b[<0;9;1M\x1b[<0;9;1m");
    }

    #[test]
    fn mobile_directives_queue_pill_stage_badge_rail_entry_and_modal_actions() {
        let mk_mouse = |kind: MouseEventKind, column: u16, row: u16| MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };

        let mut st = sample_state();
        st.mode = WorkspaceMode::Focus;
        st.focus = FocusTarget::Stage(0);
        let active_id = st.active_stream_id().unwrap().to_string();
        let other_id = st
            .fleet
            .streams
            .keys()
            .find(|k| k.as_str() != active_id.as_str())
            .cloned()
            .unwrap();

        let (a_tx, a_rx) = bounded(8);
        let (g_tx, _g_rx) = bounded(8);
        let workers = Workers {
            action_tx: a_tx,
            git_tx: g_tx,
        };
        let (p_tx, _p_rx) = bounded(8);
        let mut pool = PtyPool::new(2, None, p_tx);

        // 1) Push 2 queued directives (oldest on `other_id`, second on `active_id`).
        let q1 = crate::model::QueuedDirective {
            id: "del-1".into(),
            directive_id: "dir-1".into(),
            stream_id: other_id.clone(),
            from: Some("desk/investigate".into()),
            read_only: true,
            hop: Some(1),
            summary: "Check status of other stream".into(),
            text: "(From desk/investigate · ask · hop 1/2)\nPlease verify the build status.".into(),
            inserted_at: Some("2026-12-09T22:50:00Z".into()),
        };
        let q2 = crate::model::QueuedDirective {
            id: "del-2".into(),
            directive_id: "dir-2".into(),
            stream_id: active_id.clone(),
            from: None,
            read_only: false,
            hop: None,
            summary: "Run final mobile check".into(),
            text: "Run final mobile check after pause.".into(),
            inserted_at: Some("2026-12-09T22:55:00Z".into()),
        };
        apply_sync(
            SyncEvent::DirectivesChanged {
                open: 12,
                queued: Some(vec![q1, q2]),
            },
            &mut st,
            &workers,
        );

        // 2) Render on narrow mobile viewport (52x24): TopBar has tappable `✉ 2` pill AND
        //    Stage top border has tappable `✉ 1` pill for `active_id` — zero overflow!
        let mut term = Terminal::new(TestBackend::new(52, 24)).unwrap();
        let mut areas_out = None;
        term.draw(|f| {
            let (a, _) = ui::draw(f, &mut st, &mut pool);
            areas_out = Some(a);
        })
        .unwrap();
        let areas = areas_out.take().expect("mobile layout areas");
        let top_bar_row: String = (0..52)
            .map(|x| term.backend().buffer()[(x, 0)].symbol())
            .collect();
        assert!(
            top_bar_row.contains("✉ 2"),
            "expected mobile top bar queue pill `✉ 2`, got: {top_bar_row:?}"
        );
        let top_q_hit = st
            .hit_regions
            .iter()
            .find(|r| matches!(r.target, ClickTarget::TopBarQueue))
            .expect("TopBarQueue hit region");
        assert!(
            top_q_hit.rect.x + top_q_hit.rect.width <= 52,
            "TopBarQueue pill must fit inside 52-col mobile width: {:?}",
            top_q_hit.rect
        );

        let stage_q_hit = st
            .hit_regions
            .iter()
            .find(|r| matches!(&r.target, ClickTarget::StageQueue(id) if id == &active_id))
            .expect("StageQueue hit region for active stream")
            .rect;

        // 3) Tapping Stage header `✉ 1` opens DirectiveQueue pre-selected on `active_id` (index 1)!
        handle_mouse(
            mk_mouse(
                MouseEventKind::Down(MouseButton::Left),
                stage_q_hit.x,
                stage_q_hit.y,
            ),
            &mut st,
            &mut pool,
            &workers,
            Some(&areas),
        );
        match &st.modal {
            Some(ModalState::DirectiveQueue(f)) => {
                assert_eq!(
                    f.selected, 1,
                    "StageQueue tap should pre-select active stream's queued item"
                );
            }
            other => panic!("expected DirectiveQueue modal, got {other:?}"),
        }

        // 4) Render DirectiveQueue modal on 52x24 mobile and verify list, preview, and tappable buttons.
        term.draw(|f| {
            let _ = ui::draw(f, &mut st, &mut pool);
        })
        .unwrap();
        let screen: String = (0..24)
            .map(|y| {
                (0..52)
                    .map(|x| term.backend().buffer()[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            screen.contains("Directives Queue · 2 pending"),
            "missing modal title:\n{screen}"
        );
        assert!(
            screen.contains("Run final mobile check"),
            "missing selected summary:\n{screen}"
        );
        assert!(
            screen.contains("Cancel"),
            "missing Cancel button:\n{screen}"
        );
        assert!(screen.contains("+ New"), "missing + New button:\n{screen}");

        // 5) Tap row 0 (`other_id`) -> switches selection to 0 and shows its preview.
        let row0_rect = st
            .hit_regions
            .iter()
            .find(|r| matches!(r.target, ClickTarget::QueueRow(0)))
            .expect("QueueRow(0) hit region")
            .rect;
        handle_mouse(
            mk_mouse(
                MouseEventKind::Down(MouseButton::Left),
                row0_rect.x + 1,
                row0_rect.y,
            ),
            &mut st,
            &mut pool,
            &workers,
            Some(&areas),
        );
        assert!(matches!(&st.modal, Some(ModalState::DirectiveQueue(f)) if f.selected == 0));

        // 6) Tap `[Cancel]` -> dispatches CancelDirective for `del-1` and prevents double-tap duplicate.
        let cancel_rect = st
            .hit_regions
            .iter()
            .find(|r| matches!(r.target, ClickTarget::QueueCancel))
            .expect("QueueCancel hit region")
            .rect;
        handle_mouse(
            mk_mouse(
                MouseEventKind::Down(MouseButton::Left),
                cancel_rect.x + 1,
                cancel_rect.y,
            ),
            &mut st,
            &mut pool,
            &workers,
            Some(&areas),
        );
        match a_rx.try_recv().expect("CancelDirective dispatched") {
            ActionCmd::CancelDirective { id, stream_id } => {
                assert_eq!(id, "del-1");
                assert_eq!(stream_id, other_id);
            }
            other => panic!("expected CancelDirective, got {other:?}"),
        }
        // Duplicate tap while cancelling_id matches must be ignored.
        handle_mouse(
            mk_mouse(
                MouseEventKind::Down(MouseButton::Left),
                cancel_rect.x + 1,
                cancel_rect.y,
            ),
            &mut st,
            &mut pool,
            &workers,
            Some(&areas),
        );
        assert!(
            a_rx.try_recv().is_err(),
            "duplicate cancel tap must be debounced"
        );

        // 7) Tap `[Open stream]` -> closes modal and mounts `other_id` in Stage!
        let open_rect = st
            .hit_regions
            .iter()
            .find(|r| matches!(r.target, ClickTarget::QueueOpen))
            .expect("QueueOpen hit region")
            .rect;
        handle_mouse(
            mk_mouse(
                MouseEventKind::Down(MouseButton::Left),
                open_rect.x + 1,
                open_rect.y,
            ),
            &mut st,
            &mut pool,
            &workers,
            Some(&areas),
        );
        assert!(st.modal.is_none());
        assert_eq!(st.active_stream_id(), Some(other_id.as_str()));

        // 8) Empty queue state: Rail header still provides tappable `✉ Queue` entry on mobile!
        apply_sync(
            SyncEvent::DirectivesChanged {
                open: 12,
                queued: Some(vec![]),
            },
            &mut st,
            &workers,
        );
        st.focus_rail();
        term.draw(|f| {
            let (a, _) = ui::draw(f, &mut st, &mut pool);
            areas_out = Some(a);
        })
        .unwrap();
        let areas_rail = areas_out.expect("rail layout areas");
        let rail_q_hit = st
            .hit_regions
            .iter()
            .find(|r| matches!(r.target, ClickTarget::TopBarQueue))
            .expect("Rail header Queue hit region when empty")
            .rect;
        handle_mouse(
            mk_mouse(
                MouseEventKind::Down(MouseButton::Left),
                rail_q_hit.x + 1,
                rail_q_hit.y,
            ),
            &mut st,
            &mut pool,
            &workers,
            Some(&areas_rail),
        );
        assert!(matches!(st.modal, Some(ModalState::DirectiveQueue(_))));

        // Empty queue modal renders clean empty copy + tappable `+ Send directive`.
        term.draw(|f| {
            let _ = ui::draw(f, &mut st, &mut pool);
        })
        .unwrap();
        let empty_screen: String = (0..24)
            .map(|y| {
                (0..52)
                    .map(|x| term.backend().buffer()[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            empty_screen.contains("No directives queued."),
            "missing empty copy:\n{empty_screen}"
        );
        let new_rect = st
            .hit_regions
            .iter()
            .find(|r| matches!(r.target, ClickTarget::QueueNew))
            .expect("QueueNew button in empty state")
            .rect;
        handle_mouse(
            mk_mouse(
                MouseEventKind::Down(MouseButton::Left),
                new_rect.x + 1,
                new_rect.y,
            ),
            &mut st,
            &mut pool,
            &workers,
            Some(&areas_rail),
        );
        assert!(matches!(st.modal, Some(ModalState::Directive(_))));
    }

    #[test]
    fn sidebar_scroll_moves_viewport_immediately_and_f7_pulls_screenshot() {
        let mk_mouse = |kind: MouseEventKind, column: u16, row: u16| MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };

        let mut st = sample_state();
        // Add enough streams so the Fleet Rail overflows a 14-row viewport.
        let template = st.fleet.streams.values().next().unwrap().clone();
        for i in 0..16 {
            let id = format!("extra/s{i:02}");
            let mut s = template.clone();
            s.id = id.clone();
            s.project = "extra".into();
            s.name = format!("s{i:02}");
            s.number = Some(20 + i);
            s.state = "idle".into();
            s.state_label = "Idle".into();
            s.steerable = true;
            st.fleet.streams.insert(id, s);
        }
        st.mode = WorkspaceMode::Focus;
        st.focus = FocusTarget::Stage(0);

        let (a_tx, a_rx) = bounded(8);
        let (g_tx, _g_rx) = bounded(8);
        let workers = Workers {
            action_tx: a_tx,
            git_tx: g_tx,
        };
        let (p_tx, _p_rx) = bounded(8);
        let mut pool = PtyPool::new(2, None, p_tx);

        let mut term = Terminal::new(TestBackend::new(120, 14)).unwrap();
        let mut areas_out = None;
        term.draw(|f| {
            let (a, _) = ui::draw(f, &mut st, &mut pool);
            areas_out = Some(a);
        })
        .unwrap();
        let areas = areas_out.take().expect("areas");
        let rail = areas.rail.expect("rail visible at 120 cols");
        let initial_cursor = st.rail_cursor;
        assert_eq!(st.rail_scroll, 0);

        // 1) First ScrollDown over Rail immediately scrolls viewport by 3 rows without moving cursor!
        handle_mouse(
            mk_mouse(MouseEventKind::ScrollDown, rail.x + 2, rail.y + 4),
            &mut st,
            &mut pool,
            &workers,
            Some(&areas),
        );
        assert_eq!(st.rail_scroll, 3);
        assert_eq!(st.rail_cursor, initial_cursor);
        assert!(!st.rail_follow_cursor);

        // Re-drawing MUST NOT snap rail_scroll back to 0 when rail_follow_cursor is false.
        term.draw(|f| {
            let _ = ui::draw(f, &mut st, &mut pool);
        })
        .unwrap();
        assert_eq!(st.rail_scroll, 3);

        // ScrollUp immediately scrolls back up to 0.
        handle_mouse(
            mk_mouse(MouseEventKind::ScrollUp, rail.x + 2, rail.y + 4),
            &mut st,
            &mut pool,
            &workers,
            Some(&areas),
        );
        assert_eq!(st.rail_scroll, 0);

        // 2) Keyboard navigation re-enables rail_follow_cursor cleanly.
        st.focus_rail();
        assert!(st.rail_follow_cursor);
        st.scroll_rail(6, 10);
        assert!(!st.rail_follow_cursor);
        handle_key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            Some(&areas),
        );
        assert!(st.rail_follow_cursor);

        // 3) F7 and Alt+Space v trigger PullMobileScreenshot (bypass Android/HyperOS Alt+v & Ctrl+Space);
        //    Alt+Space m toggles voice dictation on compact keyboards with no F6/F7 row;
        //    Ctrl+] is NOT captured as a leader.
        st.focus = FocusTarget::Stage(0);
        handle_key(
            KeyEvent::new(KeyCode::F(7), KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            Some(&areas),
        );
        assert!(matches!(
            a_rx.try_recv(),
            Ok(ActionCmd::PullMobileScreenshot)
        ));

        handle_key(
            KeyEvent::new(KeyCode::Char(']'), KeyModifiers::CONTROL),
            &mut st,
            &mut pool,
            &workers,
            Some(&areas),
        );
        assert!(st.leader_since.is_none());

        handle_key(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::ALT),
            &mut st,
            &mut pool,
            &workers,
            Some(&areas),
        );
        assert!(st.leader_since.is_some());
        handle_key(
            KeyEvent::new(KeyCode::Char('v'), KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            Some(&areas),
        );
        assert!(st.leader_since.is_none());
        assert!(matches!(
            a_rx.try_recv(),
            Ok(ActionCmd::PullMobileScreenshot)
        ));

        handle_key(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::ALT),
            &mut st,
            &mut pool,
            &workers,
            Some(&areas),
        );
        handle_key(
            KeyEvent::new(KeyCode::Char('m'), KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            Some(&areas),
        );
        assert!(st.pending_voice_toggle);

        // 4) On non-SSH desktop, Alt+v must pass through to the agent (for agy/claude clipboard
        //    image paste) instead of hijacking it for the mobile screenshot bridge.
        if !links::is_ssh_session() {
            handle_key(
                KeyEvent::new(KeyCode::Char('v'), KeyModifiers::ALT),
                &mut st,
                &mut pool,
                &workers,
                Some(&areas),
            );
            assert!(
                a_rx.try_recv().is_err(),
                "Alt+v on desktop must pass through to the focused agent"
            );
        }
    }

    fn sample_switch_proposal() -> crate::model::SwitchProposal {
        crate::model::SwitchProposal {
            stream_id: "webapp/build".into(),
            from: "agy".into(),
            to: "claude".into(),
            why: "Individual quota reached. Resets in 47h.".into(),
            fable_exhausted: true,
            models: vec!["opus".into(), "sonnet".into()],
            created_at: 1,
        }
    }

    #[test]
    fn switch_proposal_joins_attention_asks_once_per_visit_and_sends_the_chosen_model() {
        let mut st = sample_state();
        st.fleet.streams.get_mut("webapp/build").unwrap().agent = "agy".into();
        let (a_tx, a_rx) = bounded(8);
        let (g_tx, _g_rx) = bounded(8);
        let workers = Workers {
            action_tx: a_tx,
            git_tx: g_tx,
        };
        let proposal = sample_switch_proposal();
        let press = |st: &mut AppState, code| {
            handle_modal_key(KeyEvent::new(code, KeyModifiers::NONE), st, &workers)
        };

        apply_sync(
            SyncEvent::SwitchProposals(vec![proposal.clone()]),
            &mut st,
            &workers,
        );
        let rows = st.fleet.rail_rows("", &std::collections::HashSet::new());
        assert!(rows.contains(&RailRow::AttentionStream("webapp/build".into())));
        assert_eq!(st.fleet.next_urgent(None).as_deref(), Some("webapp/build"));

        // Another stream is active: nothing pops up.
        maybe_offer_switch_proposal(&mut st);
        assert!(st.modal.is_none());

        st.open_stream("webapp/build");
        maybe_offer_switch_proposal(&mut st);
        assert!(matches!(st.modal, Some(ModalState::SwitchProposal(_))));

        // Esc means later: the next sync does not ask again while the stream stays active.
        press(&mut st, KeyCode::Esc);
        apply_sync(
            SyncEvent::SwitchProposals(vec![proposal.clone()]),
            &mut st,
            &workers,
        );
        maybe_offer_switch_proposal(&mut st);
        assert!(st.modal.is_none());

        // Coming back to the stream asks again.
        st.open_stream("acme/watch");
        maybe_offer_switch_proposal(&mut st);
        assert!(st.modal.is_none());
        st.open_stream("webapp/build");
        maybe_offer_switch_proposal(&mut st);
        assert!(matches!(st.modal, Some(ModalState::SwitchProposal(_))));

        press(&mut st, KeyCode::Down);
        press(&mut st, KeyCode::Enter);
        assert!(st.modal.is_none());
        assert!(!st.fleet.switch_proposals.contains_key("webapp/build"));
        match a_rx.try_recv().expect("Enter should approve the switch") {
            ActionCmd::ApproveSwitch { stream_id, model } => {
                assert_eq!(stream_id, "webapp/build");
                assert_eq!(model.as_deref(), Some("sonnet"));
            }
            other => panic!("expected ActionCmd::ApproveSwitch, got {other:?}"),
        }
    }

    #[test]
    fn switch_proposal_closes_when_answered_elsewhere_asks_again_and_d_keeps_the_stream() {
        let mut st = sample_state();
        let (a_tx, a_rx) = bounded(8);
        let (g_tx, _g_rx) = bounded(8);
        let workers = Workers {
            action_tx: a_tx,
            git_tx: g_tx,
        };
        let proposal = sample_switch_proposal();

        st.open_stream("webapp/build");
        apply_sync(
            SyncEvent::SwitchProposals(vec![proposal.clone()]),
            &mut st,
            &workers,
        );
        maybe_offer_switch_proposal(&mut st);
        assert!(matches!(st.modal, Some(ModalState::SwitchProposal(_))));

        // Approved from Decide on the phone: the question here goes away.
        apply_sync(SyncEvent::SwitchProposals(vec![]), &mut st, &workers);
        assert!(st.modal.is_none());
        maybe_offer_switch_proposal(&mut st);

        // A later proposal for the same, still active stream asks again.
        let later = crate::model::SwitchProposal {
            created_at: 2,
            ..proposal
        };
        apply_sync(SyncEvent::SwitchProposals(vec![later]), &mut st, &workers);
        maybe_offer_switch_proposal(&mut st);
        assert!(matches!(st.modal, Some(ModalState::SwitchProposal(_))));

        handle_modal_key(
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
            &mut st,
            &workers,
        );
        assert!(st.modal.is_none());
        match a_rx.try_recv().expect("d should dismiss the proposal") {
            ActionCmd::DismissSwitch { stream_id } => assert_eq!(stream_id, "webapp/build"),
            other => panic!("expected ActionCmd::DismissSwitch, got {other:?}"),
        }
    }

    #[test]
    fn switch_proposal_modal_renders_choices_and_taps_pick_one() {
        let mut st = sample_state();
        let (a_tx, a_rx) = bounded(8);
        let (g_tx, _g_rx) = bounded(8);
        let workers = Workers {
            action_tx: a_tx,
            git_tx: g_tx,
        };
        let (p_tx, _p_rx) = bounded(4);
        let mut pool = PtyPool::new(2, None, p_tx);
        st.modal = Some(ModalState::SwitchProposal(SwitchProposalForm::new(
            sample_switch_proposal(),
        )));

        for (w, h) in [(120u16, 30u16), (40, 24)] {
            st.hit_regions.clear();
            let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
            term.draw(|f| {
                ui::draw(f, &mut st, &mut pool);
            })
            .unwrap();
            let buf = term.backend().buffer().clone();
            let mut screen = String::new();
            for y in 0..h {
                for x in 0..w {
                    screen.push_str(buf[(x, y)].symbol());
                }
                screen.push('\n');
            }
            assert!(
                screen.contains("ran out."),
                "{w}x{h} missing header:\n{screen}"
            );
            assert!(
                screen.contains("Opus"),
                "{w}x{h} missing Opus choice:\n{screen}"
            );
            assert!(
                screen.contains("Sonnet"),
                "{w}x{h} missing Sonnet choice:\n{screen}"
            );
        }

        let sonnet = st
            .hit_regions
            .iter()
            .find(|r| matches!(r.target, ClickTarget::SwitchChoice(1)))
            .map(|r| r.rect)
            .expect("Sonnet row should be tappable");
        handle_modal_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: sonnet.x + 2,
                row: sonnet.y,
                modifiers: KeyModifiers::NONE,
            },
            &mut st,
            &workers,
        );
        assert!(st.modal.is_none());
        match a_rx
            .try_recv()
            .expect("tapping Sonnet should approve the switch")
        {
            ActionCmd::ApproveSwitch { model, .. } => assert_eq!(model.as_deref(), Some("sonnet")),
            other => panic!("expected ActionCmd::ApproveSwitch, got {other:?}"),
        }
    }

    #[test]
    fn fork_modal_supports_same_harness_auto_naming_note_carry_on_and_worktree() {
        let mut st = sample_state();
        st.open_stream("acme/watch");
        // Even while the source stream is Working mid-turn, Fork never asks to interrupt it.
        if let Some(s) = st.fleet.streams.get_mut("acme/watch") {
            s.state = "busy".into();
            s.state_label = "Working".into();
        }
        let (a_tx, a_rx) = bounded(8);
        let (g_tx, _g_rx) = bounded(8);
        let workers = Workers {
            action_tx: a_tx,
            git_tx: g_tx,
        };
        let mut pty_pool = PtyPool::new(4, None, bounded(4).0);

        // Open Fork modal via Alt+f.
        handle_key(
            KeyEvent::new(KeyCode::Char('f'), KeyModifiers::ALT),
            &mut st,
            &mut pty_pool,
            &workers,
            None,
        );
        match st.modal.as_ref() {
            Some(ModalState::SwitchHarness(f)) => {
                assert!(f.fork);
                assert!(
                    f.wait_only,
                    "fork without note should default to pause & report"
                );
                assert!(!f.fork_worktree, "fork should default to shared folder");
                assert!(
                    f.targets.contains(&f.from_agent),
                    "fork targets must include same harness"
                );
                assert!(f.fork_name.starts_with("watch-"));
            }
            other => panic!("expected Fork modal, got {other:?}"),
        }

        // Cycle to the last target (same harness) -> default name updates automatically.
        let target_count = match st.modal.as_ref() {
            Some(ModalState::SwitchHarness(f)) => f.targets.len(),
            _ => 0,
        };
        for _ in 0..target_count.saturating_sub(1) {
            handle_key(
                KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
                &mut st,
                &mut pty_pool,
                &workers,
                None,
            );
        }
        let expected_same = match st.modal.as_ref() {
            Some(ModalState::SwitchHarness(f)) => {
                assert_eq!(f.selected_target(), f.from_agent);
                assert_eq!(f.fork_name, format!("watch-{}", f.from_agent));
                f.from_agent.clone()
            }
            _ => unreachable!(),
        };

        // Tab twice to Note (field 2), type a note -> automatically flips wait_only to false (carry on).
        handle_key(
            KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
            &mut st,
            &mut pty_pool,
            &workers,
            None,
        );
        handle_key(
            KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
            &mut st,
            &mut pty_pool,
            &workers,
            None,
        );
        for c in "Try B".chars() {
            handle_key(
                KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE),
                &mut st,
                &mut pty_pool,
                &workers,
                None,
            );
        }
        // Tab to Worktree (field 3) and toggle on with Space.
        handle_key(
            KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
            &mut st,
            &mut pty_pool,
            &workers,
            None,
        );
        handle_key(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE),
            &mut st,
            &mut pty_pool,
            &workers,
            None,
        );

        // Press Enter -> immediately dispatches ActionCmd::ForkStream (no mid-turn interrupt confirm).
        handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut st,
            &mut pty_pool,
            &workers,
            None,
        );
        assert!(st.modal.is_none());
        match a_rx.try_recv().expect("Enter should dispatch ForkStream") {
            ActionCmd::ForkStream {
                id,
                project,
                to,
                name,
                note,
                worktree,
                wait,
                ..
            } => {
                assert_eq!(id, "acme/watch");
                assert_eq!(project, "acme");
                assert_eq!(to, expected_same);
                assert_eq!(name, format!("watch-{expected_same}"));
                assert_eq!(note, "Try B");
                assert!(worktree);
                assert_eq!(wait, Some(false));
            }
            other => panic!("expected ActionCmd::ForkStream, got {other:?}"),
        }

        // Verify toggling Fork -> Switch (Ctrl+f) restores switch wait_only=false instead of leaking fork's wait_only=true!
        handle_key(
            KeyEvent::new(KeyCode::Char('f'), KeyModifiers::ALT),
            &mut st,
            &mut pty_pool,
            &workers,
            None,
        );
        handle_key(
            KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL),
            &mut st,
            &mut pty_pool,
            &workers,
            None,
        );
        match st.modal.as_ref() {
            Some(ModalState::SwitchHarness(f)) => {
                assert!(!f.fork);
                assert!(
                    !f.wait_only,
                    "toggling back to switch must not leak fork wait_only=true"
                );
            }
            other => panic!("expected Switch modal after Ctrl+f toggle, got {other:?}"),
        }
        handle_key(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut st,
            &mut pty_pool,
            &workers,
            None,
        );
    }

    #[test]
    fn park_inactive_and_activate_all_palette_actions_respect_focused_and_busy_streams() {
        let mut st = sample_state();
        st.fleet.streams.clear();
        let make_stream = |id: &str, name: &str, state: &str| StreamInfo {
            id: id.into(),
            project: "acme".into(),
            name: name.into(),
            agent: "claude".into(),
            state: state.into(),
            state_label: String::new(),
            in_desk: true,
            ..Default::default()
        };
        st.fleet.streams.insert(
            "acme/focused".into(),
            make_stream("acme/focused", "focused", "idle"),
        );
        st.fleet
            .streams
            .insert("acme/idle".into(), make_stream("acme/idle", "idle", "idle"));
        st.fleet
            .streams
            .insert("acme/busy".into(), make_stream("acme/busy", "busy", "busy"));
        st.fleet.streams.insert(
            "acme/parked".into(),
            make_stream("acme/parked", "parked", "parked"),
        );
        st.fleet.streams.insert(
            "acme/draft".into(),
            make_stream("acme/draft", "draft", "idle"),
        );
        st.fleet.streams.insert(
            "acme/detected".into(),
            make_stream("acme/detected", "detected", "idle"),
        );
        st.fleet.streams.insert(
            "outside-tab-1".into(),
            StreamInfo {
                id: "outside-tab-1".into(),
                project: "acme".into(),
                name: "outside-tab-1".into(),
                agent: "claude".into(),
                state: "idle".into(),
                in_desk: false,
                ..Default::default()
            },
        );
        st.typed_draft_streams.insert("acme/draft".into());
        st.draft_streams.insert("acme/detected".into());
        st.open_stream("acme/focused");
        st.slots.push("outside-tab-1".into());

        let mut keep_set = st.typed_draft_streams.clone();
        keep_set.extend(st.draft_streams.iter().cloned());
        keep_set.extend(st.slots.iter().cloned());
        assert_eq!(
            st.fleet.inactive_open_ids(st.active_stream_id(), &keep_set),
            vec!["acme/idle".to_string()]
        );
        assert_eq!(
            st.fleet.parked_non_gpu_ids(),
            vec!["acme/parked".to_string()]
        );

        let (a_tx, a_rx) = bounded(4);
        let (g_tx, _g_rx) = bounded(4);
        let workers = Workers {
            action_tx: a_tx,
            git_tx: g_tx,
        };

        request_park_inactive(&mut st, &workers);
        match a_rx.try_recv().expect("ParkInactive should dispatch") {
            ActionCmd::ParkInactive { keep } => assert_eq!(
                keep,
                vec![
                    "acme/detected".to_string(),
                    "acme/draft".to_string(),
                    "acme/focused".to_string(),
                ]
            ),
            other => panic!("expected ActionCmd::ParkInactive, got {other:?}"),
        }

        request_activate_all_parked(&mut st, &workers);
        match a_rx.try_recv().expect("ActivateAllParked should dispatch") {
            ActionCmd::ActivateAllParked { ids } => {
                assert_eq!(ids, vec!["acme/parked".to_string()])
            }
            other => panic!("expected ActionCmd::ActivateAllParked, got {other:?}"),
        }
        assert!(st.restoring_streams.contains("acme/parked"));
    }

    #[test]
    fn zen_mode_and_short_screens_hide_bottom_guides_while_keeping_toast_overlay() {
        let render_screen = |st: &mut AppState, w: u16, h: u16| -> (ShellAreas, String) {
            let (p_tx, _p_rx) = bounded(8);
            let mut pool = PtyPool::new(2, None, p_tx);
            let mut backend_term = Terminal::new(TestBackend::new(w, h)).unwrap();
            let mut areas_out = None;
            backend_term
                .draw(|f| {
                    let (a, _) = ui::draw(f, st, &mut pool);
                    areas_out = Some(a);
                })
                .unwrap();
            let buf = backend_term.backend().buffer();
            let mut text = String::new();
            for y in 0..h {
                for x in 0..w {
                    text.push_str(buf[(x, y)].symbol());
                }
                text.push('\n');
            }
            (areas_out.expect("layout areas"), text)
        };

        // 1) Desktop Zen mode (Alt+z): hides bottom shortcut strip and uses full-bleed Borders::TOP.
        let mut st = sample_state();
        st.mode = WorkspaceMode::Zen;
        st.focus = FocusTarget::Stage(0);
        let (zen_areas, zen_text) = render_screen(&mut st, 140, 42);
        assert_eq!(zen_areas.bottom_bar.height, 0);
        assert_eq!(zen_areas.stage_slots[0].height, 41);
        let zen_pty = stage_slot_pty_rect(&st, 0, zen_areas.stage_slots[0]);
        assert_eq!(zen_pty.width, 140);
        assert_eq!(zen_pty.height, 40);
        assert!(!zen_text.contains("Alt+p:palette"));
        assert!(!zen_text.contains("Zen mode"));
        assert!(zen_text.contains("≡ Streams"));
        assert!(
            st.hit_regions
                .iter()
                .any(|r| matches!(r.target, ClickTarget::TopBarToggleRail)),
            "Zen mode top bar must expose tappable Streams button"
        );

        // Transient toast still renders on the bottom overlay row without shrinking Stage.
        st.toast = Some(Toast::info("Saved cleanly"));
        let (zen_toast_areas, zen_toast_text) = render_screen(&mut st, 140, 42);
        assert_eq!(zen_toast_areas.bottom_bar.height, 0);
        assert_eq!(zen_toast_areas.stage_slots[0].height, 41);
        assert!(zen_toast_text.contains("Saved cleanly"));

        // 2) Short landscape handheld screen (96x22, Breakpoint::M width): hides idle bottom guides
        //    even in Focus mode, uses Borders::TOP, and exposes tappable `≡ Streams` pill in top bar.
        let mut st_short = sample_state();
        st_short.mode = WorkspaceMode::Zen;
        st_short.focus = FocusTarget::Stage(0);
        let (short_areas, short_text) = render_screen(&mut st_short, 96, 22);
        assert_eq!(short_areas.bottom_bar.height, 0);
        assert_eq!(short_areas.stage_slots[0].height, 21);
        let short_pty = stage_slot_pty_rect(&st_short, 0, short_areas.stage_slots[0]);
        assert_eq!(short_pty.height, 20);
        assert!(!short_text.contains("Alt+p:palette"));
        assert!(short_text.contains("≡ Streams"));
        assert!(
            st_short
                .hit_regions
                .iter()
                .any(|r| matches!(r.target, ClickTarget::TopBarToggleRail)),
            "short 96x22 handheld must expose tappable Streams button in top bar"
        );
        st_short.focus_rail();
        assert_eq!(st_short.mode, WorkspaceMode::Focus);
        assert_eq!(st_short.focus, FocusTarget::Rail);
        let (focus_short_areas, focus_short_text) = render_screen(&mut st_short, 96, 22);
        assert_eq!(focus_short_areas.bottom_bar.height, 0);
        assert!(!focus_short_text.contains("Alt+p:palette"));
        assert!(
            !focus_short_text.contains("≡ Streams"),
            "96x22 Focus mode already shows the Rail sidebar, so Streams pill toggles to Zen"
        );
        assert!(focus_short_text.contains("↗ Zen"));
        assert!(
            st_short
                .hit_regions
                .iter()
                .any(|r| matches!(r.target, ClickTarget::TopBarToggleZen)),
            "96x22 Focus mode must expose tappable Zen button in top bar"
        );
        st_short.toggle_zen();
        assert_eq!(st_short.mode, WorkspaceMode::Zen);
        assert_eq!(st_short.focus, FocusTarget::Stage(0));

        // 3) Full desktop Focus mode (140x42) still shows the bottom shortcut strip.
        let mut st_desk = sample_state();
        st_desk.mode = WorkspaceMode::Focus;
        st_desk.focus = FocusTarget::Stage(0);
        let (desk_areas, desk_text) = render_screen(&mut st_desk, 140, 42);
        assert_eq!(desk_areas.bottom_bar.height, 1);
        assert!(desk_text.contains("Alt+p:palette"));
    }

    #[test]
    fn multi_device_idle_tablet_cannot_steal_mark_seen_or_chimes_from_active_pc() {
        let dir = std::env::temp_dir().join(format!(
            "desk-multi-device-sync-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let lease_path = dir.join("active-client.json");

        let mk_stream = |state_str: &str, label: &str, finished_at: Option<i64>| StreamInfo {
            id: "desk/work".into(),
            project: "desk".into(),
            name: "work".into(),
            agent: "claude".into(),
            state: state_str.into(),
            state_label: label.into(),
            finished_at: finished_at.map(|ts| format!("{ts}")),
            in_desk: true,
            steerable: true,
            ..Default::default()
        };

        let mut tablet = sample_state();
        let mut pc = sample_state();
        tablet.active_client_lease_path = Some(lease_path.clone());
        pc.active_client_lease_path = Some(lease_path.clone());
        tablet.sound_muted = false;
        pc.sound_muted = false;
        tablet.sound_background_only = false;
        pc.sound_background_only = false;

        // Both Tablet and PC have the exact same stream `desk/work` open while Working.
        for st in [&mut tablet, &mut pc] {
            st.fleet
                .streams
                .insert("desk/work".into(), mk_stream("busy", "Working", None));
            st.slots = vec!["desk/work".into()];
            st.active_slot = 0;
            st.mode = WorkspaceMode::Focus;
            st.focus = FocusTarget::Stage(0);
        }

        // Tablet was touched earlier and left idle (Termux never emits FocusLost, so terminal_focused=true).
        tablet.terminal_focused = true;
        tablet.record_local_activity(true);
        tablet.last_local_input_ms = persist::unix_now_ms().saturating_sub(120_000);

        // PC is the active device (just focused, then user switched to Chrome -> terminal_focused=false).
        pc.record_local_activity(true);
        pc.terminal_focused = false;

        let (ta_tx, ta_rx) = bounded(8);
        let (tg_tx, _tg_rx) = bounded(8);
        let tablet_workers = Workers {
            action_tx: ta_tx,
            git_tx: tg_tx,
        };
        let (pa_tx, pa_rx) = bounded(8);
        let (pg_tx, _pg_rx) = bounded(8);
        let pc_workers = Workers {
            action_tx: pa_tx,
            git_tx: pg_tx,
        };

        let now_s = model::unix_now();
        let finished = mk_stream("idle", "Idle", Some(now_s));

        // 1) Stream finishes: idle Tablet MUST stay silent and MUST NOT dispatch MarkSeen!
        let tablet_bell = apply_sync(
            SyncEvent::StreamChanged(finished.clone()),
            &mut tablet,
            &tablet_workers,
        );
        assert_eq!(
            tablet_bell, None,
            "idle tablet must not chime while PC holds lease"
        );
        assert!(
            ta_rx.try_recv().is_err(),
            "idle tablet must not steal MarkSeen while PC holds lease"
        );

        // Active PC (in background Chrome) MUST chime and MUST NOT auto-mark seen!
        let pc_bell = apply_sync(SyncEvent::StreamChanged(finished), &mut pc, &pc_workers);
        assert_eq!(
            pc_bell,
            Some(BellKind::Done),
            "active PC must receive the Done chime"
        );
        assert!(
            pa_rx.try_recv().is_err(),
            "unfocused PC must keep stream unread in ATTENTION until user returns"
        );

        // 2) User switches to Tablet and taps/types -> lease moves to Tablet!
        tablet.record_local_activity(true);
        let waiting = mk_stream("waiting", "Needs you", None);
        let pc_bell2 = apply_sync(
            SyncEvent::StreamChanged(waiting.clone()),
            &mut pc,
            &pc_workers,
        );
        let tablet_bell2 = apply_sync(
            SyncEvent::StreamChanged(waiting),
            &mut tablet,
            &tablet_workers,
        );
        assert_eq!(
            pc_bell2, None,
            "PC must stay quiet once Tablet claims the lease"
        );
        assert_eq!(
            tablet_bell2,
            Some(BellKind::Waiting),
            "active Tablet must receive the Needs-you chime"
        );

        // 2b) A transient --popup Desk client MUST NOT steal, chime, or auto-mark seen!
        let mut popup = AppState::new(WorkspaceMode::Focus, true, Some("client1".into()));
        popup.active_client_lease_path = Some(lease_path.clone());
        popup.record_local_activity(true);
        assert_eq!(
            persist::read_active_client_at(&lease_path).map(|l| l.client_id),
            Some(tablet.client_id.clone()),
            "popup_mode client must never steal the active-client lease"
        );
        assert!(
            !popup.is_active_client_for_chime(),
            "popup_mode client must never chime"
        );
        assert!(
            !popup.can_auto_mark_seen(),
            "popup_mode client must never auto-mark seen"
        );

        // 3) Both devices idle for > 3 minutes (walked out the door): lease expires -> Tablet notifies
        //    even when sound_background_only is enabled (idle mobile/SSH stays terminal_focused=true)!
        let expired_ts =
            persist::unix_now_ms().saturating_sub(persist::ACTIVE_CLIENT_LEASE_MS + 5_000);
        persist::write_active_client_at(&lease_path, &pc.client_id, expired_ts);
        tablet.last_local_input_ms = expired_ts;
        tablet.sound_background_only = true;
        tablet
            .fleet
            .streams
            .insert("desk/work".into(), mk_stream("busy", "Working", None));
        let done_away = mk_stream("idle", "Idle", Some(now_s + 200));
        let tablet_bell_away = apply_sync(
            SyncEvent::StreamChanged(done_away),
            &mut tablet,
            &tablet_workers,
        );
        assert_eq!(
            tablet_bell_away,
            Some(BellKind::Done),
            "after 3 min global inactivity, Tablet must fall back to ringing"
        );
        assert!(
            ta_rx.try_recv().is_err(),
            "idle Tablet must still not auto-mark seen after lease expiry"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compact_viewport_rail_resize_supports_forgiving_drag_and_handheld_keys() {
        let mut st = sample_state();
        let (tx, _rx) = bounded(4);
        let mut pool = PtyPool::new(2, None, tx);
        let (a_tx, _a_rx) = bounded(8);
        let (g_tx, _g_rx) = bounded(8);
        let workers = Workers {
            action_tx: a_tx,
            git_tx: g_tx,
        };
        let mk_mouse = |kind, column, row| MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };

        // N900-sized compact viewport (96x22): default M-breakpoint rail is 28 cols (right_edge = 27).
        let mut term = Terminal::new(TestBackend::new(96, 22)).unwrap();
        let mut areas = None;
        term.draw(|f| {
            areas = Some(ui::draw(f, &mut st, &mut pool).0);
        })
        .unwrap();
        let areas = areas.unwrap();
        let rail = areas.rail.expect("rail visible on 96x22");
        let seam = rail.x + rail.width - 1;

        // 1) Forgiving touch drag: starting 2 cols left of the divider promotes on horizontal drag!
        handle_mouse(
            mk_mouse(
                MouseEventKind::Down(MouseButton::Left),
                seam - 2,
                rail.y + 4,
            ),
            &mut st,
            &mut pool,
            &workers,
            Some(&areas),
        );
        assert_eq!(
            st.resize_drag, None,
            "tap down inside rail must not hijack clicks"
        );
        handle_mouse(
            mk_mouse(MouseEventKind::Drag(MouseButton::Left), 21, rail.y + 4),
            &mut st,
            &mut pool,
            &workers,
            Some(&areas),
        );
        assert_eq!(st.resize_drag, Some(ResizeDrag::RailBorder));
        assert_eq!(st.rail_width, Some(22));
        handle_mouse(
            mk_mouse(MouseEventKind::Up(MouseButton::Left), 21, rail.y + 4),
            &mut st,
            &mut pool,
            &workers,
            Some(&areas),
        );
        assert_eq!(st.resize_drag, None);

        // 2) Handheld keyboard: Left/Right and ,/. in Rail focus + Alt+( / Alt+) globally, clamped to 48!
        st.focus = FocusTarget::Rail;
        handle_key(
            KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            Some(&areas),
        );
        assert_eq!(st.rail_width, Some(26));
        handle_key(
            KeyEvent::new(KeyCode::Char(','), KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            Some(&areas),
        );
        assert_eq!(st.rail_width, Some(22));

        st.focus = FocusTarget::Stage(0);
        for _ in 0..10 {
            handle_key(
                KeyEvent::new(KeyCode::Char(')'), KeyModifiers::ALT),
                &mut st,
                &mut pool,
                &workers,
                Some(&areas),
            );
        }
        assert_eq!(
            st.rail_width,
            Some(48),
            "96-col viewport must clamp rail_width at 48 instead of overshooting to 120"
        );
        handle_key(
            KeyEvent::new(KeyCode::Char('('), KeyModifiers::ALT),
            &mut st,
            &mut pool,
            &workers,
            Some(&areas),
        );
        assert_eq!(st.rail_width, Some(44));
    }

    #[test]
    fn consecutive_shell_requests_after_on_done_stage_for_alt_y_without_closing_shell() {
        let mut st = sample_state();
        st.open_stream("acme/watch");
        let (a_tx, a_rx) = bounded(16);
        let (g_tx, _g_rx) = bounded(4);
        let workers = Workers {
            action_tx: a_tx,
            git_tx: g_tx,
        };
        let (p_tx, _p_rx) = bounded(16);
        let mut pool = PtyPool::new(2, None, p_tx);
        let mut term = Terminal::new(TestBackend::new(160, 45)).unwrap();

        // 1) First `desk shell --cmd <cmd1> --on-done` arrives and opens the companion shell.
        let req1 = crate::model::ShellRequest {
            launch: "test".into(),
            id: "req-seq-1".into(),
            stream: "acme/watch".into(),
            cwd: "/tmp".into(),
            cmd: r"printf '\033]133;C\007step1_failed\n\033]133;D;1\007'".into(),
            note: "Run step 1".into(),
            focus: true,
            created_at: 100,
            shell: None,
            expect: None,
            on_done: true,
            ..Default::default()
        };
        apply_sync(SyncEvent::ShellRequests(vec![req1]), &mut st, &workers);
        assert!(matches!(
            a_rx.try_recv().ok(),
            Some(ActionCmd::ConsumeShellRequest(ref id)) if id == "req-seq-1"
        ));
        term.draw(|f| {
            ui::draw(f, &mut st, &mut pool);
        })
        .unwrap();

        // 2) User presses Alt+y + Enter; <cmd1> finishes (exit 1) and delivers --on-done output.
        let shell_pty = pool
            .get_existing_shell("acme/watch")
            .expect("shell spawned");
        shell_pty.wait_for_test_prompt();
        paste_active_shell_cmd(&mut st, &pool);
        shell_pty.notify_enter();
        shell_pty.write_bytes(b"\r");
        let mut got_done1 = false;
        for _ in 0..40 {
            if sync_and_poll_shell_watches(&mut st, &mut pool, &workers)
                && let Ok(ActionCmd::DeliverShellOutput { text, .. }) = a_rx.try_recv()
            {
                assert!(text.contains("exit 1"), "expected exit 1, got: {text}");
                got_done1 = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(got_done1, "first --on-done delivery never arrived");
        assert!(
            st.is_companion_shell_open(),
            "shell stays open after manual --on-done"
        );
        // Simulate delivery ack so inflight map clears cleanly.
        let tmux_seq = TmuxClient {
            socket: Some(format!("desk-seq-test-{}", std::process::id())),
        };
        apply_action_outcome(
            ActionOutcome {
                ok: true,
                shell_delivery_result: Some((
                    "acme/watch".into(),
                    actions::ShellDeliveryStatus::Delivered,
                )),
                ..Default::default()
            },
            &mut st,
            &mut pool,
            &tmux_seq,
            &workers,
        );

        // 3) Agent sends a second `desk shell --cmd <cmd2> --on-done` while companion shell is STILL open.
        let req2 = crate::model::ShellRequest {
            launch: "test".into(),
            id: "req-seq-2".into(),
            stream: "acme/watch".into(),
            cwd: "/tmp".into(),
            cmd: r"printf '\033]133;C\007step2_ok\n\033]133;D;0\007'".into(),
            note: "Run step 2".into(),
            focus: true,
            created_at: 200,
            shell: None,
            expect: None,
            on_done: true,
            ..Default::default()
        };
        apply_sync(SyncEvent::ShellRequests(vec![req2]), &mut st, &workers);
        assert!(matches!(
            a_rx.try_recv().ok(),
            Some(ActionCmd::ConsumeShellRequest(ref id)) if id == "req-seq-2"
        ));
        assert_eq!(
            st.active_shell_banners
                .get("acme/watch")
                .map(|b| b.id.as_str()),
            Some("req-seq-2"),
            "second desk shell request must replace the finished banner immediately"
        );
        assert!(
            st.pending_shell_stage.contains_key("acme/watch"),
            "second command must be staged for Alt+y immediately"
        );

        // 4) User presses Alt+y without closing/reopening the shell: must paste <cmd2>, NOT toast "No new command to paste".
        paste_active_shell_cmd(&mut st, &pool);
        assert!(
            st.toast
                .as_ref()
                .is_some_and(|t| t.text.contains("Pasted command")),
            "Alt+y failed on consecutive request: toast={:?}",
            st.toast
        );
        shell_pty.notify_enter();
        shell_pty.write_bytes(b"\r");
        let mut got_done2 = false;
        for _ in 0..40 {
            if sync_and_poll_shell_watches(&mut st, &mut pool, &workers)
                && let Ok(ActionCmd::DeliverShellOutput { text, .. }) = a_rx.try_recv()
            {
                assert!(text.contains("step2_ok"), "expected step2_ok, got: {text}");
                assert!(text.contains("exit 0"), "expected exit 0, got: {text}");
                got_done2 = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(got_done2, "second --on-done delivery never arrived");
        apply_action_outcome(
            ActionOutcome {
                ok: true,
                shell_delivery_result: Some((
                    "acme/watch".into(),
                    actions::ShellDeliveryStatus::Delivered,
                )),
                ..Default::default()
            },
            &mut st,
            &mut pool,
            &tmux_seq,
            &workers,
        );

        // 5) Bypassed/edited watched banner & missed pure --expect must NOT block subsequent requests;
        //    conversely, hiding an actively running watched shell with Alt+t MUST NOT clobber it!
        let req3 = crate::model::ShellRequest {
            launch: "test".into(),
            id: "req-seq-3".into(),
            stream: "acme/watch".into(),
            cwd: "/tmp".into(),
            cmd: r"printf '\033]133;C\007no_match\n\033]133;D;0\007'".into(),
            note: "Pure expect".into(),
            focus: true,
            created_at: 300,
            expect: Some("EXPECTED_TOKEN".into()),
            on_done: false,
            ..Default::default()
        };
        apply_sync(SyncEvent::ShellRequests(vec![req3]), &mut st, &workers);
        let _ = a_rx.try_recv();
        paste_active_shell_cmd(&mut st, &pool);
        // Hide via Alt+t while actively watching: a new request must queue, NOT clobber req3!
        toggle_shell(&mut st);
        assert!(!st.is_companion_shell_open());
        let req4 = crate::model::ShellRequest {
            launch: "test".into(),
            id: "req-seq-4".into(),
            stream: "acme/watch".into(),
            cwd: "/tmp".into(),
            cmd: "echo after_miss".into(),
            note: "Follow-up".into(),
            focus: true,
            created_at: 400,
            on_done: true,
            ..Default::default()
        };
        apply_sync(SyncEvent::ShellRequests(vec![req4]), &mut st, &workers);
        assert_eq!(
            st.active_shell_banners
                .get("acme/watch")
                .map(|b| b.id.as_str()),
            Some("req-seq-3"),
            "Alt+t hide must not allow a new request to clobber an active watch"
        );
        // Now run req3; it exits without matching -> PTY disarms watch -> req4 activates!
        shell_pty.notify_enter();
        shell_pty.write_bytes(b"\r");
        for _ in 0..40 {
            sync_and_poll_shell_watches(&mut st, &mut pool, &workers);
            if st
                .active_shell_banners
                .get("acme/watch")
                .is_some_and(|b| b.id == "req-seq-4")
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(
            st.active_shell_banners
                .get("acme/watch")
                .map(|b| b.id.as_str()),
            Some("req-seq-4"),
            "disarmed pure --expect must clear stale watch flags and activate queued req4"
        );
        let _ = a_rx.try_recv();

        // Typing directly into CompanionShell bypasses req4's staged command -> clears watch flags -> req5 replaces!
        st.focus = FocusTarget::CompanionShell;
        handle_key(
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        let req5 = crate::model::ShellRequest {
            launch: "test".into(),
            id: "req-seq-5".into(),
            stream: "acme/watch".into(),
            cwd: "/tmp".into(),
            cmd: "echo after_bypass".into(),
            note: "After bypass".into(),
            focus: true,
            created_at: 500,
            on_done: true,
            ..Default::default()
        };
        apply_sync(SyncEvent::ShellRequests(vec![req5]), &mut st, &workers);
        assert_eq!(
            st.active_shell_banners
                .get("acme/watch")
                .map(|b| b.id.as_str()),
            Some("req-seq-5"),
            "bypassed watched banner must not block req5"
        );
    }

    #[test]
    fn shell_request_auto_run_executes_delivers_and_auto_closes_companion_shell() {
        let mut st = sample_state();
        st.open_stream("acme/watch");
        st.focus = FocusTarget::Stage(0);
        // Simulate stream currently busy (agent still finishing its turn when `--run` finishes!).
        st.fleet.streams.get_mut("acme/watch").unwrap().state = "busy".into();
        st.fleet.streams.get_mut("acme/watch").unwrap().state_label = "Working".into();

        let (a_tx, a_rx) = bounded(16);
        let (g_tx, _g_rx) = bounded(4);
        let workers = Workers {
            action_tx: a_tx,
            git_tx: g_tx,
        };
        let (p_tx, p_rx) = bounded(64);
        let mut pool = PtyPool::new(2, None, p_tx);
        let tmux = TmuxClient {
            socket: Some(format!("desk-autorun-test-{}", std::process::id())),
        };
        let mut term = Terminal::new(TestBackend::new(160, 45)).unwrap();

        // 1) `--run --on-done` opens the drawer without stealing focus, auto-runs once prompt is
        //    ready, holds output while stream is `busy`, retries on `AgentBusy`, and auto-closes
        //    ONLY after confirmed delivery!
        let run_req = crate::model::ShellRequest {
            launch: "test".into(),
            id: "req-run-1".into(),
            stream: "acme/watch".into(),
            cwd: "/tmp".into(),
            cmd: r"printf '\033]133;C\007auto_ran_ok\n\033]133;D;0\007'".into(),
            note: "Run verification check".into(),
            focus: true,
            created_at: 300,
            on_done: true,
            auto_run: true,
            close_on_done: true,
            ..Default::default()
        };
        apply_sync(SyncEvent::ShellRequests(vec![run_req]), &mut st, &workers);
        assert!(matches!(
            a_rx.try_recv().ok(),
            Some(ActionCmd::ConsumeShellRequest(ref id)) if id == "req-run-1"
        ));
        assert!(st.is_companion_shell_open());
        assert_eq!(
            st.focus,
            FocusTarget::Stage(0),
            "--run must not steal keyboard focus away from Stage"
        );
        assert!(st.pending_shell_auto_run.contains_key("acme/watch"));

        term.draw(|f| {
            ui::draw(f, &mut st, &mut pool);
        })
        .unwrap();
        let shell_pty = pool
            .get_existing_shell("acme/watch")
            .expect("shell spawned");
        shell_pty.wait_for_test_prompt();

        // Poll while stream is still `busy`: output must be captured and HELD (not dropped, shell stays open).
        for _ in 0..40 {
            sync_and_poll_shell_watches(&mut st, &mut pool, &workers);
            if st.pending_shell_deliveries.contains_key("acme/watch") {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            st.pending_shell_deliveries.contains_key("acme/watch"),
            "fast --run delivery while stream is busy must be queued until idle"
        );
        assert!(
            a_rx.try_recv().is_err(),
            "must not dispatch DeliverShellOutput while stream is busy"
        );
        assert!(
            st.is_companion_shell_open(),
            "shell must remain open until delivery succeeds"
        );

        // Stream finishes its turn (becomes idle) -> queued delivery dispatches immediately!
        st.fleet.streams.get_mut("acme/watch").unwrap().state = "idle".into();
        st.fleet.streams.get_mut("acme/watch").unwrap().state_label = "Idle".into();
        assert!(flush_pending_shell_deliveries(&mut st, &workers));
        match a_rx.try_recv().ok() {
            Some(ActionCmd::DeliverShellOutput {
                stream_id, text, ..
            }) => {
                assert_eq!(stream_id, "acme/watch");
                assert!(text.contains("auto_ran_ok"), "unexpected output: {text}");
                assert!(text.contains("exit 0"), "unexpected exit: {text}");
            }
            other => panic!("expected DeliverShellOutput from --run, got {other:?}"),
        }

        // If `desk send --if-idle` still returned AgentBusy (snapshot lag), it re-queues instead of closing!
        apply_action_outcome(
            ActionOutcome {
                ok: true,
                shell_delivery_result: Some((
                    "acme/watch".into(),
                    actions::ShellDeliveryStatus::AgentBusy,
                )),
                ..Default::default()
            },
            &mut st,
            &mut pool,
            &tmux,
            &workers,
        );
        assert!(st.pending_shell_deliveries.contains_key("acme/watch"));
        assert!(st.is_companion_shell_open());

        // Retry succeeds -> companion shell auto-closes and banner clears!
        st.pending_shell_deliveries
            .get_mut("acme/watch")
            .unwrap()
            .front_mut()
            .unwrap()
            .next_attempt_at = Instant::now() - Duration::from_secs(1);
        assert!(flush_pending_shell_deliveries(&mut st, &workers));
        let _ = a_rx.try_recv();
        apply_action_outcome(
            ActionOutcome {
                ok: true,
                message: "⌘ Sent companion shell output to acme/watch".into(),
                shell_delivery_result: Some((
                    "acme/watch".into(),
                    actions::ShellDeliveryStatus::Delivered,
                )),
                ..Default::default()
            },
            &mut st,
            &mut pool,
            &tmux,
            &workers,
        );
        assert!(
            !st.is_companion_shell_open(),
            "companion shell must auto-close after confirmed --run --on-done delivery"
        );
        assert!(
            !st.active_shell_banners.contains_key("acme/watch"),
            "banner must clear on auto-close"
        );
        assert_eq!(st.focus, FocusTarget::Stage(0));

        // 2) Dirty prompt protection: Alt+y pasting a sensitive command WITHOUT pressing Enter
        //    marks prompt dirty so a follow-up `--run` refuses and NEVER appends + executes it!
        let sens_req = crate::model::ShellRequest {
            launch: "test".into(),
            id: "req-sensitive".into(),
            stream: "acme/watch".into(),
            cwd: "/tmp".into(),
            cmd: "sudo echo sensitive".into(),
            note: "Review first".into(),
            focus: true,
            created_at: 340,
            on_done: false,
            auto_run: false,
            ..Default::default()
        };
        apply_sync(SyncEvent::ShellRequests(vec![sens_req]), &mut st, &workers);
        let _ = a_rx.try_recv();
        paste_active_shell_cmd(&mut st, &pool);
        assert!(
            shell_pty.has_dirty_prompt(),
            "Alt+y paste must mark prompt dirty until Enter/clear"
        );
        let dirty_req = crate::model::ShellRequest {
            launch: "test".into(),
            id: "req-run-dirty".into(),
            stream: "acme/watch".into(),
            cwd: "/tmp".into(),
            cmd: "; echo safe".into(),
            note: "Dirty prompt check".into(),
            focus: true,
            created_at: 350,
            on_done: true,
            auto_run: true,
            close_on_done: true,
            ..Default::default()
        };
        apply_sync(SyncEvent::ShellRequests(vec![dirty_req]), &mut st, &workers);
        let _ = a_rx.try_recv();
        sync_and_poll_shell_watches(&mut st, &mut pool, &workers);
        assert!(
            !st.pending_shell_auto_run.contains_key("acme/watch"),
            "--run must cancel when Alt+y pasted unsent input at the prompt"
        );
        assert!(
            st.pending_shell_stage.contains_key("acme/watch"),
            "staged command must remain available for manual Alt+y"
        );
        // Clear line via Ctrl+U resets dirty flag cleanly.
        shell_pty.write_bytes(b"\x15");
        shell_pty.clear_user_dirty();

        // 2b) Manual Alt+e dispatches auto_watch=false, clears any queued pending_shell_deliveries
        //     (no duplicate send), never corrupts inflight auto deliveries, and dismissing the
        //     banner via `[x]` prevents delayed auto-close from slamming a user-owned shell!
        st.pending_shell_deliveries
            .entry("acme/watch".into())
            .or_default()
            .push_back(crate::model::PendingShellDelivery {
                request_id: "req-queued-dup".into(),
                launch: Some("test".into()),
                text: "dup".into(),
                close_on_done: true,
                created_at: Instant::now(),
                next_attempt_at: Instant::now(),
                retries: 0,
            });
        send_active_shell_output(&mut st, &pool, &workers);
        assert!(
            !st.pending_shell_deliveries.contains_key("acme/watch"),
            "manual Alt+e must clear queued automatic delivery to prevent duplicate sends"
        );
        match a_rx.try_recv().ok() {
            Some(ActionCmd::DeliverShellOutput { auto_watch, .. }) => {
                assert!(!auto_watch, "manual Alt+e must set auto_watch=false");
            }
            other => panic!("expected manual DeliverShellOutput, got {other:?}"),
        }

        // 2c) Multi-line CEvent::Paste into CompanionShell disarms any armed staged watch rather
        //     than letting notify_enter() hijack it!
        let paste_guard_req = crate::model::ShellRequest {
            launch: "test".into(),
            id: "req-paste-guard".into(),
            stream: "acme/watch".into(),
            cwd: "/tmp".into(),
            cmd: "echo staged_only".into(),
            note: "Staged watch".into(),
            focus: true,
            created_at: 360,
            on_done: true,
            auto_run: false,
            ..Default::default()
        };
        apply_sync(
            SyncEvent::ShellRequests(vec![paste_guard_req]),
            &mut st,
            &workers,
        );
        let _ = a_rx.try_recv();
        paste_active_shell_cmd(&mut st, &pool);
        assert!(shell_pty.watch_status().is_some());
        st.focus = FocusTarget::CompanionShell;
        handle_input(
            CEvent::Paste("echo unrelated\n".into()),
            &mut st,
            &mut pool,
            &workers,
            None,
        );
        assert!(
            shell_pty.watch_status().is_none(),
            "CEvent::Paste with newline must disarm an armed staged watch before writing"
        );
        st.inflight_shell_deliveries.insert(
            "acme/watch".into(),
            crate::model::PendingShellDelivery {
                request_id: "req-dismissed".into(),
                launch: Some("test".into()),
                text: "done".into(),
                close_on_done: true,
                created_at: Instant::now(),
                next_attempt_at: Instant::now(),
                retries: 0,
            },
        );
        // User dismissed the banner (removing active_shell_banners) and kept shell open:
        st.active_shell_banners.remove("acme/watch");
        st.open_companion_shells.insert("acme/watch".into());
        apply_action_outcome(
            ActionOutcome {
                ok: true,
                shell_delivery_result: Some((
                    "acme/watch".into(),
                    actions::ShellDeliveryStatus::Delivered,
                )),
                ..Default::default()
            },
            &mut st,
            &mut pool,
            &tmux,
            &workers,
        );
        assert!(
            st.is_companion_shell_open(),
            "auto-close must NOT close a shell whose banner was already dismissed by the user"
        );

        // 3) Manual `--on-done --close` waits for Alt+y + Enter (never auto-runs), then auto-closes!
        let close_req = crate::model::ShellRequest {
            launch: "test".into(),
            id: "req-close-2".into(),
            stream: "acme/watch".into(),
            cwd: "/tmp".into(),
            cmd: r"printf '\033]133;C\007manual_close_ok\n\033]133;D;0\007'".into(),
            note: "Manual confirm with auto-close".into(),
            focus: true,
            created_at: 400,
            on_done: true,
            auto_run: false,
            close_on_done: true,
            ..Default::default()
        };
        apply_sync(SyncEvent::ShellRequests(vec![close_req]), &mut st, &workers);
        let _ = a_rx.try_recv();
        assert!(st.is_companion_shell_open());
        assert_eq!(st.focus, FocusTarget::CompanionShell);
        assert!(!st.pending_shell_auto_run.contains_key("acme/watch"));
        // Polling without Alt+y must NOT execute the command.
        sync_and_poll_shell_watches(&mut st, &mut pool, &workers);
        assert!(st.pending_shell_stage.contains_key("acme/watch"));

        paste_active_shell_cmd(&mut st, &pool);
        shell_pty.notify_enter();
        shell_pty.write_bytes(b"\r");
        let mut delivered2 = false;
        for _ in 0..40 {
            if sync_and_poll_shell_watches(&mut st, &mut pool, &workers)
                && let Ok(ActionCmd::DeliverShellOutput { text, .. }) = a_rx.try_recv()
            {
                assert!(
                    text.contains("manual_close_ok"),
                    "unexpected output: {text}"
                );
                delivered2 = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            delivered2,
            "manual --on-done --close delivery never arrived"
        );
        apply_action_outcome(
            ActionOutcome {
                ok: true,
                shell_delivery_result: Some((
                    "acme/watch".into(),
                    actions::ShellDeliveryStatus::Delivered,
                )),
                ..Default::default()
            },
            &mut st,
            &mut pool,
            &tmux,
            &workers,
        );
        assert!(
            !st.is_companion_shell_open(),
            "companion shell must auto-close after manual --on-done --close delivery succeeds"
        );
        assert_eq!(
            st.focus,
            FocusTarget::Stage(0),
            "focus must return to Stage when companion shell auto-closes"
        );

        // 4) Changed cwd on `--run` closes the mismatched PTY without stale PtyNotice::Exited
        //    wiping the new drawer/banner, respawns in `other_cwd`, executes, and delivers `pwd`!
        let other_dir = std::env::temp_dir().join(format!("desk-cwd-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&other_dir);
        let other_cwd = other_dir.to_string_lossy().to_string();
        let cwd_req = crate::model::ShellRequest {
            launch: "test".into(),
            id: "req-cwd-3".into(),
            stream: "acme/watch".into(),
            cwd: other_cwd.clone(),
            cmd: r"printf '\033]133;C\007'; pwd; printf '\033]133;D;0\007'".into(),
            note: "Different cwd".into(),
            focus: true,
            created_at: 500,
            on_done: true,
            auto_run: true,
            close_on_done: true,
            ..Default::default()
        };
        apply_sync(SyncEvent::ShellRequests(vec![cwd_req]), &mut st, &workers);
        let _ = a_rx.try_recv();
        // Before redraw, flush_pending_shell_auto_runs closes the old `/tmp` PTY instead of running in `/tmp`!
        sync_and_poll_shell_watches(&mut st, &mut pool, &workers);
        // Give old PTY reader thread time to exit and drain ALL PtyNotices through handle_pty_notice!
        std::thread::sleep(Duration::from_millis(80));
        while let Ok(notice) = p_rx.try_recv() {
            handle_pty_notice(notice, &mut st, &pool, None);
        }
        assert!(
            st.is_companion_shell_open(),
            "intentional replacement must not let stale PtyNotice::Exited close the new drawer"
        );
        assert!(
            pool.get_existing_shell("acme/watch").is_none(),
            "mismatched cwd shell must be closed before --run executes"
        );
        assert!(
            st.pending_shell_auto_run.contains_key("acme/watch"),
            "--run must remain pending until the matching cwd shell spawns"
        );
        // Now redraw spawns the new PTY in `other_cwd` and executes `pwd` cleanly!
        term.draw(|f| {
            ui::draw(f, &mut st, &mut pool);
        })
        .unwrap();
        let new_pty = pool
            .get_existing_shell("acme/watch")
            .expect("replacement shell spawned");
        new_pty.wait_for_test_prompt();
        let mut got_cwd = false;
        for _ in 0..40 {
            if sync_and_poll_shell_watches(&mut st, &mut pool, &workers)
                && let Ok(ActionCmd::DeliverShellOutput { text, .. }) = a_rx.try_recv()
            {
                assert!(
                    text.contains(&other_cwd),
                    "expected pwd to run in {other_cwd}, got: {text}"
                );
                got_cwd = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(got_cwd, "replacement cwd --run command never delivered");
        let _ = std::fs::remove_dir_all(&other_dir);
    }
}
