use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use alacritty_terminal::Term;
use alacritty_terminal::event::{Event as TermEvent, EventListener};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::term::{Config as TermConfig, TermMode};
use alacritty_terminal::vte::ansi::{Processor, Rgb};
use crossbeam_channel::Sender;
use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};

static VIEW_SEQ: AtomicU64 = AtomicU64::new(1);
static PTY_INSTANCE_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone)]
pub enum PtyNotice {
    Redraw(String),
    Clipboard(String),
    Exited(String, u64),
    ShellWatchReady,
}

struct GridSize {
    cols: usize,
    rows: usize,
}

impl Dimensions for GridSize {
    fn total_lines(&self) -> usize {
        self.rows
    }
    fn screen_lines(&self) -> usize {
        self.rows
    }
    fn columns(&self) -> usize {
        self.cols
    }
}

#[derive(Clone)]
pub struct PtyEventProxy {
    key: String,
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    notify: Sender<PtyNotice>,
}

impl EventListener for PtyEventProxy {
    fn send_event(&self, event: TermEvent) {
        match event {
            TermEvent::Wakeup => {
                let _ = self.notify.try_send(PtyNotice::Redraw(self.key.clone()));
            }
            TermEvent::PtyWrite(text) => {
                if let Ok(mut w) = self.writer.lock() {
                    let _ = w.write_all(text.as_bytes());
                    let _ = w.flush();
                }
            }
            TermEvent::ColorRequest(index, formatter) => {
                // Reply immediately with Desk's dark theme palette so agents skip light/dark probing delays.
                let rgb = match index {
                    256 => Rgb {
                        r: 0xED,
                        g: 0xEF,
                        b: 0xF2,
                    }, // Foreground
                    257 => Rgb {
                        r: 0x0F,
                        g: 0x11,
                        b: 0x13,
                    }, // Background
                    258 => Rgb {
                        r: 0xF4,
                        g: 0xB7,
                        b: 0x40,
                    }, // Cursor
                    _ => Rgb {
                        r: 0xED,
                        g: 0xEF,
                        b: 0xF2,
                    },
                };
                let reply = formatter(rgb);
                if let Ok(mut w) = self.writer.lock() {
                    let _ = w.write_all(reply.as_bytes());
                    let _ = w.flush();
                }
            }
            TermEvent::ClipboardStore(_, text) => {
                let _ = self.notify.try_send(PtyNotice::Clipboard(text));
            }
            _ => {}
        }
    }
}

const SYNC_UPDATE_TIMEOUT: Duration = Duration::from_millis(50);

pub struct LivePty {
    id: u64,
    pub term: Arc<Mutex<Term<PtyEventProxy>>>,
    parser: Arc<Mutex<Processor>>,
    master: Mutex<Box<dyn MasterPty + Send>>,
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    child: Mutex<Box<dyn portable_pty::Child + Send + Sync>>,
    alive: Arc<AtomicBool>,
    suppress_exit_notice: Arc<AtomicBool>,
    size: Mutex<(u16, u16)>,
    created_at: Instant,
    last_used: Mutex<Instant>,
    sync_deadline: Arc<Mutex<Option<Instant>>>,
    shell_tracker: Option<Arc<Mutex<crate::shell_watch::ShellStreamTracker>>>,
    expects_osc133_prompt: bool,
    is_powershell: bool,
}

#[cfg(test)]
const TEST_SHELL_PROMPT: &str = "desk-test-ready>";

impl LivePty {
    #[cfg(test)]
    pub fn wait_for_test_prompt(&self) {
        // A redraw alone can be partial startup output. Wait until the interactive
        // test shell has rendered its prompt before feeding it input.
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let screen: String = self
                .term
                .lock()
                .unwrap()
                .renderable_content()
                .display_iter
                .map(|cell| cell.c)
                .collect();
            if screen.contains(TEST_SHELL_PROMPT) {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("interactive test shell did not render {TEST_SHELL_PROMPT} in 5 seconds");
    }

    /// Attach to an existing durable tmux session through an ephemeral zero-chrome grouped view:
    /// `status off` + `destroy-unattached on`.
    pub fn attach_tmux_view(
        key: String,
        target_session: &str,
        tmux_socket: Option<&str>,
        cols: u16,
        rows: u16,
        notify: Sender<PtyNotice>,
    ) -> Result<Self, String> {
        let seq = VIEW_SEQ.fetch_add(1, Ordering::Relaxed);
        let view_name = format!("_desk_v_{}_{}", std::process::id(), seq);

        let mut cmd = CommandBuilder::new("tmux");
        if let Some(sock) = tmux_socket
            && !sock.is_empty()
        {
            cmd.arg("-L");
            cmd.arg(sock);
        }
        let target = format!("={target_session}");
        cmd.args([
            "has-session",
            "-t",
            &target,
            ";",
            "set-option",
            "-sq",
            "terminal-features[99]",
            "xterm*:sync",
            ";",
            "new-session",
            "-t",
            &target,
            "-s",
            &view_name,
            ";",
            "set-option",
            "status",
            "off",
            ";",
            "set-option",
            "mouse",
            "on",
            ";",
            "set-option",
            "destroy-unattached",
            "on",
            ";",
            "set-option",
            "detach-on-destroy",
            "on",
            ";",
            "resize-window",
            "-A",
            ";",
            "set-option",
            "-w",
            "-u",
            "window-size",
            ";",
            "set-option",
            "-w",
            "-u",
            "@desk_fit",
        ]);
        // Critical: strip outer TMUX so launching inside tmux never refuses to nest.
        cmd.env_remove("TMUX");
        cmd.env_remove("TMUX_PANE");
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");

        Self::spawn(key, cmd, cols, rows, notify, false, false, false)
    }

    /// Resolve `powershell.exe` on `PATH` or via standard WSL2 Windows mount paths (needed in SSH
    /// sessions where `sshd` strips `/mnt/c/Windows/...` from `PATH`).
    pub(crate) fn resolve_powershell_exe() -> String {
        resolve_powershell_exe_from(
            std::env::var_os("PATH").as_deref(),
            &[
                "/mnt/c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe",
                "/mnt/c/WINDOWS/System32/WindowsPowerShell/v1.0/powershell.exe",
                "/mnt/c/Program Files/PowerShell/7/pwsh.exe",
            ],
        )
    }

    /// Spawn a per-stream companion interactive shell inside the stream's exact working folder/worktree.
    /// When `shell_kind == Some("powershell")`, spawns native Windows `powershell.exe` (WSL2 interop).
    pub fn spawn_shell(
        key: String,
        cwd: &str,
        shell_kind: Option<&str>,
        cols: u16,
        rows: u16,
        notify: Sender<PtyNotice>,
    ) -> Result<Self, String> {
        // Only arm watches on shells with command boundaries. The PTY test
        // supplies those markers explicitly.
        let mut integrated = cfg!(test) || shell_kind == Some("powershell");
        let mut cmd = if shell_kind == Some("powershell") {
            let ps_exe = Self::resolve_powershell_exe();
            let mut c = CommandBuilder::new(&ps_exe);
            c.arg("-NoLogo");
            c.arg("-NoProfile");
            c.arg("-NoExit");
            c.arg("-Command");
            c.arg(crate::shell_watch::POWERSHELL_OSC133_INIT);
            let needs_interop = std::env::var("WSL_INTEROP")
                .map(|v| v.is_empty() || !std::path::Path::new(&v).exists())
                .unwrap_or(true);
            if needs_interop && let Some(sock) = find_wsl_interop_socket() {
                c.env("WSL_INTEROP", sock);
            }
            if !cwd.is_empty() && std::path::Path::new(cwd).is_dir() {
                c.cwd(cwd);
            } else if std::path::Path::new("/mnt/c").is_dir() {
                c.cwd("/mnt/c");
            }
            c
        } else {
            #[cfg(test)]
            let shell = "/bin/sh".to_string();
            #[cfg(not(test))]
            let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/bash".to_string());
            let shell_base = std::path::Path::new(&shell)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("");
            let mut c = CommandBuilder::new(&shell);
            #[cfg(test)]
            c.env("PS1", TEST_SHELL_PROMPT);
            if !cfg!(test)
                && shell_base == "bash"
                && let Some(rc) = crate::shell_watch::ensure_bash_init_file()
            {
                integrated = true;
                c.arg("--rcfile");
                c.arg(rc);
                c.arg("-i");
            } else if !cfg!(test)
                && shell_base == "zsh"
                && let Some(zdir) = crate::shell_watch::ensure_zsh_init_dir()
            {
                if let Ok(orig) = std::env::var("ZDOTDIR")
                    && !orig.is_empty()
                {
                    c.env("DESK_ORIG_ZDOTDIR", orig);
                }
                integrated = true;
                c.env("ZDOTDIR", zdir);
                c.arg("-i");
            } else {
                c.arg("-i");
            }
            if !cwd.is_empty() && std::path::Path::new(cwd).is_dir() {
                c.cwd(cwd);
            }
            c
        };
        cmd.env_remove("TMUX");
        cmd.env_remove("TMUX_PANE");
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        cmd.env("DISABLE_AUTO_UPDATE", "true");
        cmd.env("DESK_UI", "1");

        let is_powershell = shell_kind == Some("powershell");
        let expects_osc133_prompt = is_powershell || (!cfg!(test) && integrated);
        Self::spawn(
            key,
            cmd,
            cols,
            rows,
            notify,
            integrated,
            expects_osc133_prompt,
            is_powershell,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn(
        key: String,
        cmd: CommandBuilder,
        cols: u16,
        rows: u16,
        notify: Sender<PtyNotice>,
        track_shell_output: bool,
        expects_osc133_prompt: bool,
        is_powershell: bool,
    ) -> Result<Self, String> {
        let cols = cols.max(20);
        let rows = rows.max(5);
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| format!("openpty: {e}"))?;

        let child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| format!("spawn pty command: {e}"))?;
        drop(pair.slave);

        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| format!("clone pty reader: {e}"))?;
        let writer = Arc::new(Mutex::new(
            pair.master
                .take_writer()
                .map_err(|e| format!("take pty writer: {e}"))?,
        ));

        let proxy = PtyEventProxy {
            key: key.clone(),
            writer: Arc::clone(&writer),
            notify: notify.clone(),
        };

        let cfg = TermConfig {
            scrolling_history: 10_000,
            ..TermConfig::default()
        };
        let term = Arc::new(Mutex::new(Term::new(
            cfg,
            &GridSize {
                cols: cols as usize,
                rows: rows as usize,
            },
            proxy,
        )));

        let pty_id = PTY_INSTANCE_SEQ.fetch_add(1, Ordering::Relaxed);
        let alive = Arc::new(AtomicBool::new(true));
        let suppress_exit_notice = Arc::new(AtomicBool::new(false));
        let parser: Arc<Mutex<Processor>> = Arc::new(Mutex::new(Processor::new()));
        let sync_deadline: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
        let shell_tracker = if track_shell_output {
            Some(Arc::new(Mutex::new(
                crate::shell_watch::ShellStreamTracker::default(),
            )))
        } else {
            None
        };
        let term_reader = Arc::clone(&term);
        let parser_reader = Arc::clone(&parser);
        let alive_reader = Arc::clone(&alive);
        let suppress_exit_reader = Arc::clone(&suppress_exit_notice);
        let sync_deadline_reader = Arc::clone(&sync_deadline);
        let shell_tracker_reader = shell_tracker.clone();
        let key_reader = key.clone();

        thread::Builder::new()
            .name(format!("pty-{}", key))
            .spawn(move || {
                let mut buf = [0u8; 16 * 1024];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            let now = Instant::now();
                            let mut should_redraw = true;
                            if let (Ok(mut p), Ok(mut t)) =
                                (parser_reader.lock(), term_reader.lock())
                            {
                                p.advance(&mut *t, &buf[..n]);
                                if let Some(vte_dl) = p.sync_timeout().sync_timeout() {
                                    // Drive DEC 2026 directly from vte's native sync buffer:
                                    // cap the stall deadline at 50ms so a hung app never freezes.
                                    let capped = vte_dl.min(now + SYNC_UPDATE_TIMEOUT);
                                    if let Ok(mut dl) = sync_deadline_reader.lock() {
                                        let effective = dl.unwrap_or(capped);
                                        if now >= effective {
                                            p.stop_sync(&mut *t);
                                            *dl = None;
                                            should_redraw = true;
                                        } else {
                                            *dl = Some(effective);
                                            should_redraw = false;
                                        }
                                    }
                                } else if let Ok(mut dl) = sync_deadline_reader.lock() {
                                    *dl = None;
                                    should_redraw = true;
                                }
                            }
                            if should_redraw {
                                let _ = notify.try_send(PtyNotice::Redraw(key_reader.clone()));
                            }
                            if let Some(ref tracker) = shell_tracker_reader
                                && let Ok(mut tr) = tracker.lock()
                                && tr.feed(&buf[..n], now)
                            {
                                let _ = notify.try_send(PtyNotice::ShellWatchReady);
                            }
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
                if let (Ok(mut p), Ok(mut t)) = (parser_reader.lock(), term_reader.lock())
                    && p.sync_timeout().sync_timeout().is_some()
                {
                    p.stop_sync(&mut *t);
                }
                if let Ok(mut dl) = sync_deadline_reader.lock() {
                    *dl = None;
                }
                alive_reader.store(false, Ordering::SeqCst);
                if !suppress_exit_reader.load(Ordering::SeqCst) {
                    let _ = notify.try_send(PtyNotice::Exited(key_reader, pty_id));
                }
            })
            .map_err(|e| format!("spawn pty reader thread: {e}"))?;

        Ok(Self {
            id: pty_id,
            term,
            parser,
            master: Mutex::new(pair.master),
            writer,
            child: Mutex::new(child),
            alive,
            suppress_exit_notice,
            size: Mutex::new((cols, rows)),
            created_at: Instant::now(),
            last_used: Mutex::new(Instant::now()),
            sync_deadline,
            shell_tracker,
            expects_osc133_prompt,
            is_powershell,
        })
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn is_powershell(&self) -> bool {
        self.is_powershell
    }

    pub fn suppress_exit_notice(&self) {
        self.suppress_exit_notice.store(true, Ordering::SeqCst);
    }

    pub fn age(&self) -> Duration {
        self.created_at.elapsed()
    }

    pub fn supports_auto_run(&self) -> bool {
        self.shell_tracker.is_some()
    }

    pub fn has_dirty_prompt(&self) -> bool {
        self.shell_tracker
            .as_ref()
            .and_then(|t| t.lock().ok())
            .is_some_and(|tr| tr.has_dirty_prompt())
    }

    pub fn mark_user_input(&self) {
        if let Some(ref tracker) = self.shell_tracker
            && let Ok(mut tr) = tracker.lock()
        {
            tr.mark_user_input();
        }
    }

    pub fn clear_user_dirty(&self) {
        if let Some(ref tracker) = self.shell_tracker
            && let Ok(mut tr) = tracker.lock()
        {
            tr.clear_user_dirty();
        }
    }

    pub fn is_prompt_ready(&self) -> bool {
        if !self.is_alive() || self.mode().contains(TermMode::ALT_SCREEN) {
            return false;
        }
        let Some(ref tracker) = self.shell_tracker else {
            return false;
        };
        let Ok(tr) = tracker.lock() else {
            return false;
        };
        if tr.is_in_command() {
            return false;
        }
        if tr.is_prompt_ready() {
            return true;
        }
        if self.expects_osc133_prompt {
            return false;
        }
        if let Ok(t) = self.term.lock()
            && !crate::vt_render::extract_visible_plain_text(&t)
                .trim()
                .is_empty()
        {
            return true;
        }
        false
    }

    /// Execute a non-sensitive `--run` command atomically with watch arming so echo bytes never
    /// disarm or false-match `--expect` / `--on-done`.
    pub fn run_command_with_watch(
        &self,
        cmd: &str,
        spec: Option<crate::shell_watch::ShellWatchSpec>,
    ) {
        if let Some(ref tracker) = self.shell_tracker
            && let Ok(mut tr) = tracker.lock()
        {
            tr.clear_user_dirty();
            if let Some(spec) = spec {
                tr.arm_watch(spec);
            } else {
                tr.disarm_watch();
            }
            tr.notify_enter_auto_run(cmd);
        }
        self.touch();
        self.scroll_bottom();
        if let Ok(mut w) = self.writer.lock() {
            let _ = w.write_all(cmd.as_bytes());
            let _ = w.write_all(b"\r");
            let _ = w.flush();
        }
    }

    pub fn arm_watch(&self, spec: crate::shell_watch::ShellWatchSpec) {
        if let Some(ref tracker) = self.shell_tracker
            && let Ok(mut tr) = tracker.lock()
        {
            tr.arm_watch(spec);
        }
    }

    pub fn disarm_watch(&self) {
        if let Some(ref tracker) = self.shell_tracker
            && let Ok(mut tr) = tracker.lock()
        {
            tr.disarm_watch();
        }
    }

    pub fn watch_status(&self) -> Option<crate::shell_watch::ShellWatchStatus> {
        let tracker = self.shell_tracker.as_ref()?;
        tracker.lock().ok()?.watch_status()
    }

    pub fn notify_enter(&self) {
        if let Some(ref tracker) = self.shell_tracker
            && let Ok(mut tr) = tracker.lock()
        {
            tr.notify_enter();
        }
    }

    pub fn take_ready_watch_delivery(
        &self,
        now: Instant,
    ) -> Option<crate::shell_watch::ShellWatchDelivery> {
        let tracker = self.shell_tracker.as_ref()?;
        tracker.lock().ok()?.take_ready_delivery(now)
    }

    pub fn manual_shell_snapshot(&self) -> Option<(String, Option<i32>)> {
        let tracker = self.shell_tracker.as_ref()?;
        tracker.lock().ok()?.manual_snapshot()
    }

    pub fn touch(&self) {
        if let Ok(mut t) = self.last_used.lock() {
            *t = Instant::now();
        }
    }

    pub fn last_used(&self) -> Instant {
        self.last_used
            .lock()
            .map(|t| *t)
            .unwrap_or_else(|_| Instant::now())
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    fn flush_expired_sync(&self, now: Instant) -> bool {
        let expired = self
            .sync_deadline
            .lock()
            .ok()
            .is_some_and(|dl| dl.is_some_and(|d| now >= d));
        if !expired {
            return false;
        }
        if let (Ok(mut p), Ok(mut t)) = (self.parser.lock(), self.term.lock())
            && p.sync_timeout().sync_timeout().is_some()
        {
            p.stop_sync(&mut *t);
        }
        if let Ok(mut dl) = self.sync_deadline.lock() {
            *dl = None;
        }
        true
    }

    pub fn write_bytes(&self, bytes: &[u8]) {
        if let Some(ref tracker) = self.shell_tracker
            && let Ok(mut tr) = tracker.lock()
        {
            tr.before_input();
        }
        self.touch();
        // Jump back to live bottom when typing.
        self.scroll_bottom();
        if let Ok(mut w) = self.writer.lock() {
            let _ = w.write_all(bytes);
            let _ = w.flush();
        }
    }

    pub fn resize(&self, cols: u16, rows: u16) {
        let cols = cols.max(20);
        let rows = rows.max(5);
        if let Ok(mut cur) = self.size.lock() {
            if *cur == (cols, rows) {
                return;
            }
            *cur = (cols, rows);
        }
        if let Ok(master) = self.master.lock() {
            let _ = master.resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            });
        }
        if let Ok(mut t) = self.term.lock() {
            t.resize(GridSize {
                cols: cols as usize,
                rows: rows as usize,
            });
        }
    }

    pub fn mode(&self) -> TermMode {
        self.term
            .lock()
            .map(|t| *t.mode())
            .unwrap_or_else(|_| TermMode::default())
    }

    pub fn display_offset(&self) -> usize {
        self.term
            .lock()
            .map(|t| t.grid().display_offset())
            .unwrap_or(0)
    }

    pub fn scroll(&self, delta_lines: i32) {
        if let Ok(mut t) = self.term.lock() {
            t.scroll_display(Scroll::Delta(delta_lines));
        }
    }

    pub fn scroll_bottom(&self) {
        if let Ok(mut t) = self.term.lock()
            && t.grid().display_offset() > 0
        {
            t.scroll_display(Scroll::Bottom);
        }
    }
}

impl Drop for LivePty {
    fn drop(&mut self) {
        if let Ok(mut child) = self.child.lock() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Warm LRU pool of live grouped tmux PTYs (max `capacity` hot simultaneously so switching recent
/// streams is <1 ms while unused streams detach cleanly and never block phone `desk fit`).
pub struct PtyPool {
    views: HashMap<String, Arc<LivePty>>,
    shells: HashMap<String, (Option<String>, String, Arc<LivePty>)>,
    /// Cooldown for sessions whose grouped tmux view exited immediately (<500ms, e.g. target was
    /// just parked externally), preventing a 60Hz `tmux` respawn storm until the next sync tick.
    attach_backoff: HashMap<String, Instant>,
    capacity: usize,
    tmux_socket: Option<String>,
    notify: Sender<PtyNotice>,
}

impl PtyPool {
    pub fn new(capacity: usize, tmux_socket: Option<String>, notify: Sender<PtyNotice>) -> Self {
        Self {
            views: HashMap::new(),
            shells: HashMap::new(),
            attach_backoff: HashMap::new(),
            capacity: capacity.max(2),
            tmux_socket,
            notify,
        }
    }

    /// Ensure a live grouped PTY exists for `session_name`, resized to `(cols, rows)`.
    /// `pinned` lists currently visible slot session names that must not be evicted.
    pub fn get_or_attach(
        &mut self,
        session_name: &str,
        cols: u16,
        rows: u16,
        pinned: &[String],
    ) -> Result<Arc<LivePty>, String> {
        let now = Instant::now();
        let mut armed_backoff = false;
        if let Some(existing) = self.views.get(session_name) {
            if existing.is_alive() {
                if existing.created_at.elapsed() >= Duration::from_millis(500) {
                    self.attach_backoff.remove(session_name);
                }
                existing.touch();
                existing.resize(cols, rows);
                return Ok(Arc::clone(existing));
            }
            let exited_immediately = existing.created_at.elapsed() < Duration::from_millis(500);
            self.views.remove(session_name);
            if exited_immediately {
                // First rapid exit may be a legitimate park + immediate recreate; only back off
                // after a consecutive rapid exit (<1.5s) to prevent a 60Hz respawn storm.
                if let Some(&prev) = self.attach_backoff.get(session_name)
                    && now < prev
                {
                    return Err(format!("tmux session '{session_name}' is not running"));
                }
                armed_backoff = true;
            } else {
                self.attach_backoff.remove(session_name);
            }
        }

        if !armed_backoff && let Some(&until) = self.attach_backoff.get(session_name) {
            if now < until {
                return Err(format!("tmux session '{session_name}' is not running"));
            }
            self.attach_backoff.remove(session_name);
        }

        // Evict oldest unpinned view if pool is full.
        while self.views.len() >= self.capacity {
            let victim = self
                .views
                .iter()
                .filter(|(k, _)| !pinned.iter().any(|p| p == *k))
                .min_by_key(|(_, v)| v.last_used())
                .map(|(k, _)| k.clone());
            match victim {
                Some(k) => {
                    self.views.remove(&k);
                }
                None => break,
            }
        }

        let live = Arc::new(LivePty::attach_tmux_view(
            session_name.to_string(),
            session_name,
            self.tmux_socket.as_deref(),
            cols,
            rows,
            self.notify.clone(),
        )?);
        if armed_backoff {
            self.attach_backoff
                .insert(session_name.to_string(), now + Duration::from_millis(1500));
        }
        self.views
            .insert(session_name.to_string(), Arc::clone(&live));
        Ok(live)
    }

    pub fn get_existing(&self, session_name: &str) -> Option<Arc<LivePty>> {
        self.views
            .get(session_name)
            .filter(|v| v.is_alive())
            .cloned()
    }

    pub fn get_existing_shell(&self, stream_id: &str) -> Option<Arc<LivePty>> {
        self.shells
            .get(stream_id)
            .filter(|(_, _, v)| v.is_alive())
            .map(|(_, _, v)| Arc::clone(v))
    }

    pub fn is_current_shell_exit(&self, stream_id: &str, exited_id: u64) -> bool {
        self.shells
            .get(stream_id)
            .is_some_and(|(_, _, pty)| pty.id() == exited_id)
    }

    pub fn shell_matches(
        &self,
        stream_id: &str,
        wanted_kind: Option<&str>,
        wanted_cwd: &str,
    ) -> bool {
        let Some((cur_kind, cur_cwd, v)) = self.shells.get(stream_id) else {
            return false;
        };
        v.is_alive()
            && cur_kind.as_deref() == wanted_kind
            && (wanted_cwd.is_empty() || cur_cwd == wanted_cwd)
    }

    pub fn shell_entries(&self) -> Vec<(String, Arc<LivePty>)> {
        self.shells
            .iter()
            .filter(|(_, (_, _, v))| v.is_alive())
            .map(|(k, (_, _, v))| (k.clone(), Arc::clone(v)))
            .collect()
    }

    pub fn rename_shell(&mut self, old_id: &str, new_id: &str) {
        if let Some(entry) = self.shells.remove(old_id) {
            self.shells.insert(new_id.to_string(), entry);
        }
    }

    pub fn detach(&mut self, session_name: &str) {
        self.views.remove(session_name);
        self.attach_backoff.remove(session_name);
    }

    /// Clear any rapid-exit attach backoff for `session_name` (e.g. once tmux confirms a fresh
    /// session/pane is live).
    pub fn clear_backoff(&mut self, session_name: &str) {
        self.attach_backoff.remove(session_name);
    }

    /// Drop any cached grouped view whose predicate returns `false` (e.g. parked/stopped/removed
    /// externally or recreated with a new tmux pane ID), and prune expired backoff entries.
    pub fn retain_views<F>(&mut self, mut keep: F)
    where
        F: FnMut(&str) -> bool,
    {
        self.views.retain(|sess, _| keep(sess));
        let now = Instant::now();
        self.attach_backoff.retain(|_, until| now < *until);
    }

    /// Earliest pending DEC 2026 sync-update timeout deadline across all live PTYs.
    pub fn next_sync_deadline(&self) -> Option<Instant> {
        self.views
            .values()
            .chain(self.shells.values().map(|(_, _, p)| p))
            .filter_map(|p| p.sync_deadline.lock().ok().and_then(|d| *d))
            .min()
    }

    /// Flush vte's buffered DEC 2026 sync bytes via `Processor::stop_sync` and return PTY keys
    /// whose 50ms sync deadline has expired, so stalled apps never leave a pane frozen.
    pub fn drain_expired_sync_redraws(&self, now: Instant) -> Vec<String> {
        let mut expired = Vec::new();
        for (key, pty) in &self.views {
            if pty.flush_expired_sync(now) {
                expired.push(key.clone());
            }
        }
        for (stream_id, (_, _, pty)) in &self.shells {
            if pty.flush_expired_sync(now) {
                expired.push(format!("shell:{stream_id}"));
            }
        }
        expired
    }

    pub fn get_or_spawn_shell(
        &mut self,
        stream_id: &str,
        cwd: &str,
        shell_kind: Option<&str>,
        cols: u16,
        rows: u16,
    ) -> Result<Arc<LivePty>, String> {
        let wanted = shell_kind.map(str::to_string);
        if let Some((cur_kind, cur_cwd, existing)) = self.shells.get(stream_id) {
            if existing.is_alive() && *cur_kind == wanted && (cwd.is_empty() || cur_cwd == cwd) {
                existing.touch();
                existing.resize(cols, rows);
                return Ok(Arc::clone(existing));
            }
            if let Some((_, _, old)) = self.shells.remove(stream_id) {
                old.suppress_exit_notice();
            }
        }
        let live = Arc::new(LivePty::spawn_shell(
            format!("shell:{stream_id}"),
            cwd,
            shell_kind,
            cols,
            rows,
            self.notify.clone(),
        )?);
        self.shells.insert(
            stream_id.to_string(),
            (wanted, cwd.to_string(), Arc::clone(&live)),
        );
        Ok(live)
    }

    pub fn close_shell(&mut self, stream_id: &str) {
        if let Some((_, _, old)) = self.shells.remove(stream_id) {
            old.suppress_exit_notice();
        }
    }

    pub fn clear_all(&mut self) {
        self.views.clear();
        for (_, (_, _, old)) in self.shells.drain() {
            old.suppress_exit_notice();
        }
        self.attach_backoff.clear();
    }
}

fn resolve_powershell_exe_from(path_env: Option<&std::ffi::OsStr>, fallbacks: &[&str]) -> String {
    if let Some(paths) = path_env {
        for dir in std::env::split_paths(paths) {
            let candidate = dir.join("powershell.exe");
            if candidate.is_file() {
                return candidate.to_string_lossy().to_string();
            }
        }
    }
    for fb in fallbacks {
        if std::path::Path::new(fb).is_file() {
            return (*fb).to_string();
        }
    }
    "powershell.exe".to_string()
}

fn find_wsl_interop_socket() -> Option<String> {
    let entries = std::fs::read_dir("/run/WSL").ok()?;
    let mut best: Option<(std::time::SystemTime, String)> = None;
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.to_string_lossy().ends_with("_interop") {
            continue;
        }
        let path = entry.path();
        let mtime = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        if best.as_ref().is_none_or(|(t, _)| mtime > *t) {
            best = Some((mtime, path.to_string_lossy().to_string()));
        }
    }
    best.map(|(_, p)| p)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::time::Duration;

    fn tmux(socket: &str, args: &[&str]) -> std::process::Output {
        Command::new("tmux")
            .arg("-L")
            .arg(socket)
            .args(args)
            .output()
            .expect("run tmux")
    }

    #[test]
    fn grouped_tmux_view_renders_echoes_keys_and_auto_cleans_on_drop() {
        let sock = format!("desk-vt-test-{}", std::process::id());
        let _ = tmux(&sock, &["kill-server"]);
        let started = tmux(
            &sock,
            &[
                "new-session",
                "-d",
                "-s",
                "t/proto",
                "sh -c 'stty -echo; printf READY\\n; cat'",
            ],
        );
        assert!(started.status.success(), "tmux failed: {:?}", started);

        let (tx, rx) = crossbeam_channel::bounded(64);
        let mut pool = PtyPool::new(3, Some(sock.clone()), tx);
        let pty = pool
            .get_or_attach("t/proto", 80, 24, &["t/proto".to_string()])
            .expect("attach grouped view");

        // Wait for READY to land in alacritty_terminal grid.
        let deadline = Instant::now() + Duration::from_secs(4);
        let mut saw_ready = false;
        while Instant::now() < deadline {
            let _ = rx.recv_timeout(Duration::from_millis(50));
            if let Ok(t) = pty.term.lock() {
                let mut text = String::new();
                for row in 0..24 {
                    let line = &t.grid()[alacritty_terminal::index::Line(row)];
                    for col in 0..80 {
                        text.push(line[alacritty_terminal::index::Column(col)].c);
                    }
                    text.push('\n');
                }
                if text.contains("READY") {
                    saw_ready = true;
                    break;
                }
            }
        }
        assert!(saw_ready, "did not observe READY in embedded VT grid");

        // Verify zero double status bar on grouped view while target keeps status=on.
        let listed = String::from_utf8_lossy(
            &tmux(&sock, &["list-sessions", "-F", "#{session_name}:#{status}"]).stdout,
        )
        .to_string();
        assert!(listed.contains("t/proto:on"), "listed={listed}");
        assert!(listed.contains("_desk_v_"), "listed={listed}");
        assert!(listed.contains(":off"), "listed={listed}");

        // Send typed input and verify roundtrip into the grid.
        pty.write_bytes(b"HELLO_DESK\r");
        let deadline2 = Instant::now() + Duration::from_secs(3);
        let mut saw_hello = false;
        while Instant::now() < deadline2 {
            let _ = rx.recv_timeout(Duration::from_millis(50));
            if let Ok(t) = pty.term.lock() {
                let mut text = String::new();
                for row in 0..24 {
                    let line = &t.grid()[alacritty_terminal::index::Line(row)];
                    for col in 0..80 {
                        text.push(line[alacritty_terminal::index::Column(col)].c);
                    }
                }
                if text.contains("HELLO_DESK") {
                    saw_hello = true;
                    break;
                }
            }
        }
        assert!(
            saw_hello,
            "typed bytes did not roundtrip through grouped view PTY"
        );

        // Drop view and verify tmux auto-destroys _desk_v_* while keeping t/proto alive.
        drop(pty);
        pool.clear_all();
        let cleanup_deadline = Instant::now() + Duration::from_secs(3);
        let mut clean = false;
        while Instant::now() < cleanup_deadline {
            let after = String::from_utf8_lossy(
                &tmux(&sock, &["list-sessions", "-F", "#{session_name}"]).stdout,
            )
            .to_string();
            if after.contains("t/proto") && !after.contains("_desk_v_") {
                clean = true;
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        let _ = tmux(&sock, &["kill-server"]);
        assert!(
            clean,
            "ephemeral _desk_v_* view was not auto-cleaned on drop"
        );
    }

    #[test]
    fn osc52_clipboard_resize_and_companion_shell_work() {
        let (tx, rx) = crossbeam_channel::bounded(64);
        let mut pool = PtyPool::new(2, None, tx);
        let shell = pool
            .get_or_spawn_shell("desk/test", "/tmp", None, 90, 24)
            .expect("spawn companion shell");

        shell.wait_for_test_prompt();

        // Emit OSC 52 ("desk-ok" -> ZGVzay1vaw==) directly from shell into the PTY.
        shell.write_bytes(b"printf '\\033]52;c;ZGVzay1vaw==\\007'\r");
        let deadline = Instant::now() + Duration::from_secs(4);
        let mut got_clip = None;
        while Instant::now() < deadline {
            if let Ok(PtyNotice::Clipboard(text)) = rx.recv_timeout(Duration::from_millis(50)) {
                got_clip = Some(text);
                break;
            }
        }
        assert_eq!(got_clip.as_deref(), Some("desk-ok"));

        // Verify resize updates alacritty_terminal grid dimensions cleanly.
        shell.resize(55, 14);
        let t = shell.term.lock().unwrap();
        assert_eq!(t.columns(), 55);
        assert_eq!(t.screen_lines(), 14);
        drop(t);

        pool.close_shell("desk/test");
    }

    #[test]
    fn sigkill_of_view_client_cleans_up_ephemeral_view_and_keeps_stream_alive() {
        let sock = format!("desk-vt-kill-{}", std::process::id());
        let _ = tmux(&sock, &["kill-server"]);
        assert!(
            tmux(&sock, &["new-session", "-d", "-s", "t/keep", "sleep 30"])
                .status
                .success()
        );

        let (tx, _rx) = crossbeam_channel::bounded(32);
        let pty = LivePty::attach_tmux_view("t/keep".into(), "t/keep", Some(&sock), 80, 24, tx)
            .expect("attach");

        // Wait until the grouped view exists on the server.
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut appeared = false;
        while Instant::now() < deadline {
            let out = String::from_utf8_lossy(
                &tmux(&sock, &["list-sessions", "-F", "#{session_name}"]).stdout,
            )
            .to_string();
            if out.contains("_desk_v_") {
                appeared = true;
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        assert!(appeared, "grouped view never appeared");

        // Hard-kill the tmux client PID (simulating SIGKILL / crash).
        if let Some(pid) = pty.child.lock().unwrap().process_id() {
            let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
        }
        let clean_deadline = Instant::now() + Duration::from_secs(3);
        let mut clean = false;
        while Instant::now() < clean_deadline {
            let out = String::from_utf8_lossy(
                &tmux(&sock, &["list-sessions", "-F", "#{session_name}"]).stdout,
            )
            .to_string();
            if out.contains("t/keep") && !out.contains("_desk_v_") {
                clean = true;
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        drop(pty);
        let _ = tmux(&sock, &["kill-server"]);
        assert!(clean, "_desk_v_* leaked after SIGKILL");
    }

    #[test]
    fn attaching_to_manual_window_size_stream_auto_fits_and_restores_latest() {
        let sock = format!("desk-vt-fit-{}", std::process::id());
        let _ = tmux(&sock, &["kill-server"]);
        assert!(
            tmux(&sock, &["new-session", "-d", "-s", "t/fitted", "sleep 30"])
                .status
                .success()
        );
        assert!(
            tmux(
                &sock,
                &[
                    "set-option",
                    "-t",
                    "t/fitted",
                    "-w",
                    "window-size",
                    "manual"
                ]
            )
            .status
            .success()
        );
        assert!(
            tmux(
                &sock,
                &["set-option", "-t", "t/fitted", "-w", "@desk_fit", "1"]
            )
            .status
            .success()
        );
        assert!(
            tmux(
                &sock,
                &["resize-window", "-t", "t/fitted", "-x", "300", "-y", "55"]
            )
            .status
            .success()
        );

        let (tx, _rx) = crossbeam_channel::bounded(32);
        let mut pool = PtyPool::new(2, Some(sock.clone()), tx);
        let pty = pool
            .get_or_attach("t/fitted", 140, 42, &["t/fitted".to_string()])
            .expect("attach fitted stream");

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut fitted_back = false;
        while Instant::now() < deadline {
            let info = String::from_utf8_lossy(
                &tmux(
                    &sock,
                    &[
                        "display-message",
                        "-t",
                        "t/fitted",
                        "-p",
                        "#{window_width}x#{window_height}:#{window-size}:#{@desk_fit}",
                    ],
                )
                .stdout,
            )
            .trim()
            .to_string();
            if info == "140x42:latest:" {
                fitted_back = true;
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        assert!(fitted_back, "window did not auto-fit back to 140x42:latest");

        // Subsequent PTY resize must continue tracking (not re-locked to manual).
        pty.resize(110, 34);
        let resize_deadline = Instant::now() + Duration::from_secs(3);
        let mut resized = false;
        while Instant::now() < resize_deadline {
            let info = String::from_utf8_lossy(
                &tmux(
                    &sock,
                    &[
                        "display-message",
                        "-t",
                        "t/fitted",
                        "-p",
                        "#{window_width}x#{window_height}",
                    ],
                )
                .stdout,
            )
            .trim()
            .to_string();
            if info == "110x34" {
                resized = true;
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        drop(pty);
        pool.clear_all();
        let _ = tmux(&sock, &["kill-server"]);
        assert!(
            resized,
            "subsequent PTY resize did not propagate after attach"
        );
    }

    #[test]
    fn attach_tmux_view_refuses_missing_session_without_creating_phantom_view() {
        let sock = format!("desk-pty-missing-{}", std::process::id());
        let _ = tmux(&sock, &["kill-server"]);
        let _ = tmux(&sock, &["new-session", "-d", "-s", "t/real", "sleep 30"]);

        let (tx, _rx) = crossbeam_channel::bounded(16);
        let mut pool = PtyPool::new(4, Some(sock.clone()), tx);
        let res = pool.get_or_attach("t/does-not-exist", 80, 24, &[]);
        // Give any spawned tmux client a brief moment to fail and exit cleanly.
        thread::sleep(Duration::from_millis(250));

        let listed = String::from_utf8_lossy(
            &tmux(&sock, &["list-sessions", "-F", "#{session_name}"]).stdout,
        )
        .to_string();
        pool.clear_all();
        let _ = tmux(&sock, &["kill-server"]);

        assert!(
            !listed.contains("_desk_v_"),
            "attaching to missing session created a phantom view: {listed:?} (res ok={})",
            res.is_ok()
        );
    }

    #[test]
    fn grouped_view_detaches_instead_of_migrating_when_detach_on_destroy_is_off() {
        let sock = format!("desk-dod-test-{}", std::process::id());
        let _ = tmux(&sock, &["kill-server"]);
        assert!(
            tmux(&sock, &["new-session", "-d", "-s", "t/other", "sleep 30"])
                .status
                .success()
        );
        // Reproduce user tmux.conf setting `detach-on-destroy off`.
        assert!(
            tmux(&sock, &["set-option", "-g", "detach-on-destroy", "off"])
                .status
                .success()
        );
        assert!(
            tmux(&sock, &["new-session", "-d", "-s", "t/victim", "sleep 30"])
                .status
                .success()
        );

        let (tx, _rx) = crossbeam_channel::bounded(32);
        let mut pool = PtyPool::new(4, Some(sock.clone()), tx);
        let pty = pool
            .get_or_attach("t/victim", 80, 24, &["t/victim".to_string()])
            .expect("attach victim view");

        // Wait for the grouped `_desk_v_*` view to appear.
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut view_name: Option<String> = None;
        while Instant::now() < deadline {
            let out = String::from_utf8_lossy(
                &tmux(&sock, &["list-sessions", "-F", "#{session_name}"]).stdout,
            )
            .to_string();
            if let Some(v) = out.lines().find(|l| l.starts_with("_desk_v_")) {
                view_name = Some(v.to_string());
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        let view_name = view_name.expect("grouped _desk_v_* view created");

        // Simulate `desk park` killing the grouped view and target session while `t/other` survives.
        let _ = tmux(&sock, &["kill-session", "-t", &format!("={view_name}")]);
        let _ = tmux(&sock, &["kill-session", "-t", "=t/victim"]);

        let exit_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < exit_deadline && pty.is_alive() {
            thread::sleep(Duration::from_millis(50));
        }
        let pty_alive_after_kill = pty.is_alive();
        let clients = String::from_utf8_lossy(
            &tmux(&sock, &["list-clients", "-F", "#{session_name}"]).stdout,
        )
        .trim()
        .to_string();

        // Recreate t/victim and verify get_or_attach binds to the new t/victim (not t/other).
        let recreate_ok = tmux(&sock, &["new-session", "-d", "-s", "t/victim", "sleep 30"])
            .status
            .success();
        let pty2 = pool.get_or_attach("t/victim", 80, 24, &["t/victim".to_string()]);
        let re_deadline = Instant::now() + Duration::from_secs(3);
        let mut reattached_group = String::new();
        if pty2.is_ok() {
            while Instant::now() < re_deadline {
                reattached_group = String::from_utf8_lossy(
                    &tmux(&sock, &["list-clients", "-F", "#{session_group}"]).stdout,
                )
                .trim()
                .to_string();
                if reattached_group == "t/victim" {
                    break;
                }
                thread::sleep(Duration::from_millis(50));
            }
        }
        let pty2_alive = pty2.as_ref().is_ok_and(|p| p.is_alive());

        // Tear down isolated tmux server BEFORE asserting so a failure never leaks sleep processes.
        pool.clear_all();
        let _ = tmux(&sock, &["kill-server"]);

        assert!(
            !pty_alive_after_kill,
            "view PTY stayed alive after park instead of detaching (clients: {clients:?})"
        );
        assert!(
            clients.is_empty(),
            "tmux migrated the Desk view client onto another session: {clients:?}"
        );
        assert!(recreate_ok);
        assert!(
            pty2_alive,
            "re-attach recreated victim failed: {:?}",
            pty2.err()
        );
        assert_eq!(reattached_group, "t/victim");
    }

    #[test]
    fn rapid_exit_backoff_blocks_respawn_across_retain_views_until_clear_backoff() {
        let sock = format!("desk-backoff-test-{}", std::process::id());
        let _ = tmux(&sock, &["kill-server"]);
        let _ = tmux(&sock, &["new-session", "-d", "-s", "t/real", "sleep 30"]);

        let (tx, _rx) = crossbeam_channel::bounded(16);
        let mut pool = PtyPool::new(4, Some(sock.clone()), tx);

        // First attach to missing session spawns tmux which exits immediately (<500ms).
        let p1 = pool
            .get_or_attach("t/missing", 80, 24, &[])
            .expect("spawn 1");
        let dl1 = Instant::now() + Duration::from_secs(2);
        while Instant::now() < dl1 && p1.is_alive() {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(!p1.is_alive());

        // Second rapid attach is allowed once and arms the 1.5s backoff window.
        let p2 = pool
            .get_or_attach("t/missing", 80, 24, &[])
            .expect("spawn 2");
        let dl2 = Instant::now() + Duration::from_secs(2);
        while Instant::now() < dl2 && p2.is_alive() {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(!p2.is_alive());

        // Unrelated sync (`retain_views` keeping "t/missing") must NOT erase the active backoff.
        pool.retain_views(|s| s == "t/missing");
        let blocked = pool.get_or_attach("t/missing", 80, 24, &[]);

        // Explicitly clearing backoff (once tmux confirms the session is live) lifts the block.
        let _ = tmux(&sock, &["new-session", "-d", "-s", "t/missing", "sleep 30"]);
        pool.clear_backoff("t/missing");
        let recovered = pool.get_or_attach("t/missing", 80, 24, &[]);
        let recovered_ok = recovered.is_ok();

        pool.clear_all();
        let _ = tmux(&sock, &["kill-server"]);

        assert!(
            blocked.is_err(),
            "consecutive rapid exit must be throttled by attach_backoff"
        );
        assert!(
            recovered_ok,
            "clear_backoff must allow immediate re-attach once session exists"
        );
    }

    #[test]
    fn vte_dec_2026_sync_buffers_until_end_or_stop_sync_flush() {
        use alacritty_terminal::event::VoidListener;
        use alacritty_terminal::index::{Column, Line};

        let mut term = Term::new(
            TermConfig::default(),
            &GridSize { cols: 20, rows: 4 },
            VoidListener,
        );
        let mut parser: Processor = Processor::new();

        // Enter DEC 2026 sync mode (split across two chunks) and write mid-frame content.
        parser.advance(&mut term, b"\x1b[?20");
        parser.advance(&mut term, b"26hhello");
        assert!(
            parser.sync_timeout().sync_timeout().is_some(),
            "vte should report an active DEC 2026 sync timeout"
        );
        // While in sync, vte withholds bytes from the Term grid so no torn frame is visible.
        assert_eq!(term.grid()[Line(0)][Column(0)].c, ' ');

        // Simulating the 50ms stall fallback via `stop_sync` flushes buffered bytes into Term.
        parser.stop_sync(&mut term);
        assert!(parser.sync_timeout().sync_timeout().is_none());
        let row0: String = (0..5).map(|c| term.grid()[Line(0)][Column(c)].c).collect();
        assert_eq!(row0, "hello");

        // Normal `\x1b[?2026l` closes sync and applies the new frame atomically.
        parser.advance(&mut term, b"\x1b[?2026h\rworld\x1b[?2026l");
        assert!(parser.sync_timeout().sync_timeout().is_none());
        let row0_after: String = (0..5).map(|c| term.grid()[Line(0)][Column(c)].c).collect();
        assert_eq!(row0_after, "world");
    }

    #[test]
    fn resolve_powershell_falls_back_when_windows_not_in_path() {
        let tmp = std::env::temp_dir().join(format!("desk-ps-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let fallback_ps = tmp.join("powershell.exe");
        std::fs::write(&fallback_ps, b"").unwrap();

        let fallback_str = fallback_ps.to_string_lossy().to_string();
        let resolved = resolve_powershell_exe_from(
            Some(std::ffi::OsStr::new("/usr/bin:/bin")),
            &["/nonexistent/powershell.exe", &fallback_str],
        );
        assert_eq!(resolved, fallback_str);

        let via_path =
            resolve_powershell_exe_from(Some(tmp.as_os_str()), &["/nonexistent/powershell.exe"]);
        assert_eq!(via_path, fallback_str);

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
