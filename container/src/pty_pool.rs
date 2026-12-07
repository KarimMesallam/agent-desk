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

#[derive(Debug, Clone)]
pub enum PtyNotice {
    Redraw(String),
    Clipboard(String),
    Exited(String),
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
                    256 => Rgb { r: 0xED, g: 0xEF, b: 0xF2 }, // Foreground
                    257 => Rgb { r: 0x0F, g: 0x11, b: 0x13 }, // Background
                    258 => Rgb { r: 0xF4, g: 0xB7, b: 0x40 }, // Cursor
                    _ => Rgb { r: 0xED, g: 0xEF, b: 0xF2 },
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

const SYNC_BEGIN: &[u8] = b"\x1b[?2026h";
const SYNC_END: &[u8] = b"\x1b[?2026l";
const SYNC_UPDATE_TIMEOUT: Duration = Duration::from_millis(50);

/// Tracks DEC Private Mode 2026 (`\x1b[?2026h` .. `\x1b[?2026l`) synchronized update frames
/// across arbitrary `read()` chunk boundaries so `desk-ui` never paints torn mid-redraw frames.
#[derive(Debug, Default)]
struct SyncUpdateTracker {
    in_sync: bool,
    sync_started: Option<Instant>,
    tail: [u8; 7],
    tail_len: usize,
}

impl SyncUpdateTracker {
    /// Process a chunk of raw PTY bytes at `now` and return `true` if a redraw should be emitted
    /// now, or `false` if redraw should be deferred until `\x1b[?2026l` (or `SYNC_UPDATE_TIMEOUT`).
    fn process(&mut self, chunk: &[u8], now: Instant) -> bool {
        let mut combined = Vec::with_capacity(self.tail_len + chunk.len());
        combined.extend_from_slice(&self.tail[..self.tail_len]);
        combined.extend_from_slice(chunk);

        let mut saw_end = false;
        let mut i = 0;
        while i + SYNC_BEGIN.len() <= combined.len() {
            let slice = &combined[i..i + SYNC_BEGIN.len()];
            if slice == SYNC_BEGIN {
                if !self.in_sync {
                    self.in_sync = true;
                    self.sync_started = Some(now);
                }
                i += SYNC_BEGIN.len();
            } else if slice == SYNC_END {
                self.in_sync = false;
                self.sync_started = None;
                saw_end = true;
                i += SYNC_END.len();
            } else {
                i += 1;
            }
        }

        // Preserve up to 7 trailing bytes so a sequence split across two read() calls still matches.
        let keep = combined.len().min(7);
        self.tail[..keep].copy_from_slice(&combined[combined.len() - keep..]);
        self.tail_len = keep;

        if !self.in_sync {
            return true;
        }
        // Stalled-app safety fallback: if an app opened DEC 2026 and kept streaming >50ms without
        // closing it, flush anyway so the pane never freezes.
        if self
            .sync_started
            .is_some_and(|started| now.saturating_duration_since(started) >= SYNC_UPDATE_TIMEOUT)
        {
            self.in_sync = false;
            self.sync_started = None;
            return true;
        }
        saw_end
    }

    fn deadline(&self) -> Option<Instant> {
        if self.in_sync {
            self.sync_started.map(|s| s + SYNC_UPDATE_TIMEOUT)
        } else {
            None
        }
    }
}

pub struct LivePty {
    pub term: Arc<Mutex<Term<PtyEventProxy>>>,
    master: Mutex<Box<dyn MasterPty + Send>>,
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    child: Mutex<Box<dyn portable_pty::Child + Send + Sync>>,
    alive: Arc<AtomicBool>,
    size: Mutex<(u16, u16)>,
    last_used: Mutex<Instant>,
    sync_deadline: Arc<Mutex<Option<Instant>>>,
}

impl LivePty {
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
            "destroy-unattached",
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
            ";",
            "set-option",
            "-sq",
            "terminal-features[99]",
            "xterm*:sync",
        ]);
        // Critical: strip outer TMUX so launching inside tmux never refuses to nest.
        cmd.env_remove("TMUX");
        cmd.env_remove("TMUX_PANE");
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");

        Self::spawn(key, cmd, cols, rows, notify)
    }

    /// Spawn a per-stream companion interactive shell inside the stream's exact working folder/worktree.
    pub fn spawn_shell(
        key: String,
        cwd: &str,
        cols: u16,
        rows: u16,
        notify: Sender<PtyNotice>,
    ) -> Result<Self, String> {
        #[cfg(test)]
        let shell = "/bin/sh".to_string();
        #[cfg(not(test))]
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/bash".to_string());
        let mut cmd = CommandBuilder::new(shell);
        cmd.arg("-i");
        if !cwd.is_empty() && std::path::Path::new(cwd).is_dir() {
            cmd.cwd(cwd);
        }
        cmd.env_remove("TMUX");
        cmd.env_remove("TMUX_PANE");
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        cmd.env("DISABLE_AUTO_UPDATE", "true");

        Self::spawn(key, cmd, cols, rows, notify)
    }

    fn spawn(
        key: String,
        cmd: CommandBuilder,
        cols: u16,
        rows: u16,
        notify: Sender<PtyNotice>,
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

        let alive = Arc::new(AtomicBool::new(true));
        let sync_deadline: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
        let term_reader = Arc::clone(&term);
        let alive_reader = Arc::clone(&alive);
        let sync_deadline_reader = Arc::clone(&sync_deadline);
        let key_reader = key.clone();

        thread::Builder::new()
            .name(format!("pty-{}", key))
            .spawn(move || {
                let mut parser: Processor = Processor::new();
                let mut sync_tracker = SyncUpdateTracker::default();
                let mut buf = [0u8; 16 * 1024];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            let now = Instant::now();
                            if let Ok(mut t) = term_reader.lock() {
                                parser.advance(&mut *t, &buf[..n]);
                            }
                            let should_redraw = sync_tracker.process(&buf[..n], now);
                            if let Ok(mut dl) = sync_deadline_reader.lock() {
                                *dl = sync_tracker.deadline();
                            }
                            if should_redraw {
                                let _ = notify.try_send(PtyNotice::Redraw(key_reader.clone()));
                            }
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
                if let Ok(mut dl) = sync_deadline_reader.lock() {
                    *dl = None;
                }
                alive_reader.store(false, Ordering::SeqCst);
                let _ = notify.try_send(PtyNotice::Exited(key_reader));
            })
            .map_err(|e| format!("spawn pty reader thread: {e}"))?;

        Ok(Self {
            term,
            master: Mutex::new(pair.master),
            writer,
            child: Mutex::new(child),
            alive,
            size: Mutex::new((cols, rows)),
            last_used: Mutex::new(Instant::now()),
            sync_deadline,
        })
    }

    pub fn touch(&self) {
        if let Ok(mut t) = self.last_used.lock() {
            *t = Instant::now();
        }
    }

    pub fn last_used(&self) -> Instant {
        self.last_used.lock().map(|t| *t).unwrap_or_else(|_| Instant::now())
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    pub fn write_bytes(&self, bytes: &[u8]) {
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
    shells: HashMap<String, Arc<LivePty>>,
    capacity: usize,
    tmux_socket: Option<String>,
    notify: Sender<PtyNotice>,
}

impl PtyPool {
    pub fn new(capacity: usize, tmux_socket: Option<String>, notify: Sender<PtyNotice>) -> Self {
        Self {
            views: HashMap::new(),
            shells: HashMap::new(),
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
        if let Some(existing) = self.views.get(session_name) {
            if existing.is_alive() {
                existing.touch();
                existing.resize(cols, rows);
                return Ok(Arc::clone(existing));
            }
            self.views.remove(session_name);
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
        self.views.insert(session_name.to_string(), Arc::clone(&live));
        Ok(live)
    }

    pub fn get_existing(&self, session_name: &str) -> Option<Arc<LivePty>> {
        self.views.get(session_name).filter(|v| v.is_alive()).cloned()
    }

    pub fn get_existing_shell(&self, stream_id: &str) -> Option<Arc<LivePty>> {
        self.shells.get(stream_id).filter(|v| v.is_alive()).cloned()
    }

    pub fn detach(&mut self, session_name: &str) {
        self.views.remove(session_name);
    }

    /// Earliest pending DEC 2026 sync-update timeout deadline across all live PTYs.
    pub fn next_sync_deadline(&self) -> Option<Instant> {
        self.views
            .values()
            .chain(self.shells.values())
            .filter_map(|p| p.sync_deadline.lock().ok().and_then(|d| *d))
            .min()
    }

    /// Clear and return PTY keys whose DEC 2026 sync-update deadline has expired so stalled
    /// apps never leave a pane frozen waiting for `\x1b[?2026l`.
    pub fn drain_expired_sync_redraws(&self, now: Instant) -> Vec<String> {
        let mut expired = Vec::new();
        for (key, pty) in &self.views {
            if let Ok(mut dl) = pty.sync_deadline.lock()
                && dl.is_some_and(|d| now >= d)
            {
                *dl = None;
                expired.push(key.clone());
            }
        }
        for (stream_id, pty) in &self.shells {
            if let Ok(mut dl) = pty.sync_deadline.lock()
                && dl.is_some_and(|d| now >= d)
            {
                *dl = None;
                expired.push(format!("shell:{stream_id}"));
            }
        }
        expired
    }

    pub fn get_or_spawn_shell(
        &mut self,
        stream_id: &str,
        cwd: &str,
        cols: u16,
        rows: u16,
    ) -> Result<Arc<LivePty>, String> {
        if let Some(existing) = self.shells.get(stream_id) {
            if existing.is_alive() {
                existing.touch();
                existing.resize(cols, rows);
                return Ok(Arc::clone(existing));
            }
            self.shells.remove(stream_id);
        }
        let live = Arc::new(LivePty::spawn_shell(
            format!("shell:{stream_id}"),
            cwd,
            cols,
            rows,
            self.notify.clone(),
        )?);
        self.shells.insert(stream_id.to_string(), Arc::clone(&live));
        Ok(live)
    }

    pub fn close_shell(&mut self, stream_id: &str) {
        self.shells.remove(stream_id);
    }

    pub fn clear_all(&mut self) {
        self.views.clear();
        self.shells.clear();
    }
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
        assert!(saw_hello, "typed bytes did not roundtrip through grouped view PTY");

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
        assert!(clean, "ephemeral _desk_v_* view was not auto-cleaned on drop");
    }

    #[test]
    fn osc52_clipboard_resize_and_companion_shell_work() {
        let (tx, rx) = crossbeam_channel::bounded(64);
        let mut pool = PtyPool::new(2, None, tx);
        let shell = pool
            .get_or_spawn_shell("desk/test", "/tmp", 90, 24)
            .expect("spawn companion shell");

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
        assert!(tmux(&sock, &["new-session", "-d", "-s", "t/keep", "sleep 30"]).status.success());

        let (tx, _rx) = crossbeam_channel::bounded(32);
        let pty = LivePty::attach_tmux_view(
            "t/keep".into(),
            "t/keep",
            Some(&sock),
            80,
            24,
            tx,
        )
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
        assert!(tmux(&sock, &["new-session", "-d", "-s", "t/fitted", "sleep 30"]).status.success());
        assert!(tmux(&sock, &["set-option", "-t", "t/fitted", "-w", "window-size", "manual"]).status.success());
        assert!(tmux(&sock, &["set-option", "-t", "t/fitted", "-w", "@desk_fit", "1"]).status.success());
        assert!(tmux(&sock, &["resize-window", "-t", "t/fitted", "-x", "300", "-y", "55"]).status.success());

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
                    &["display-message", "-t", "t/fitted", "-p", "#{window_width}x#{window_height}"],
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
        assert!(resized, "subsequent PTY resize did not propagate after attach");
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
            &tmux(&sock, &["list-sessions", "-F", "#{session_name}"])
                .stdout,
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
    fn sync_update_tracker_defers_across_split_chunks_and_flushes_on_end_or_timeout() {
        let mut tr = SyncUpdateTracker::default();
        let t0 = Instant::now();

        // Normal output outside DEC 2026 redraws immediately.
        assert!(tr.process(b"hello", t0));
        assert!(tr.deadline().is_none());

        // Split `\x1b[?2026h` across two chunks -> defers redraw and arms 50ms deadline.
        assert!(tr.process(b"pre\x1b[?20", t0));
        assert!(!tr.process(b"26hpartial frame", t0 + Duration::from_millis(5)));
        assert!(tr.deadline().is_some());

        // Subsequent mid-frame chunks stay deferred before timeout.
        assert!(!tr.process(b"more rows", t0 + Duration::from_millis(20)));

        // Split `\x1b[?2026l` across two chunks -> flushes immediately and clears deadline.
        assert!(!tr.process(b"tail\x1b[?202", t0 + Duration::from_millis(25)));
        assert!(tr.process(b"6l", t0 + Duration::from_millis(26)));
        assert!(tr.deadline().is_none());

        // Stalled app: open DEC 2026 without closing -> flushes once >= 50ms elapses.
        let t1 = t0 + Duration::from_millis(100);
        assert!(!tr.process(b"\x1b[?2026hstalled", t1));
        assert!(tr.deadline().is_some());
        assert!(tr.process(b"still open", t1 + Duration::from_millis(55)));
        assert!(tr.deadline().is_none());
    }
}
