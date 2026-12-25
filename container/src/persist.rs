use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::desk_api::desk_home;
use crate::model::StreamInfo;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackedRun {
    pub agent: String,
    pub since: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_created: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detected_at: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunningState {
    #[serde(default)]
    pub updated_at: i64,
    #[serde(default)]
    pub active: BTreeMap<String, TrackedRun>,
    #[serde(default)]
    pub interrupted: BTreeMap<String, TrackedRun>,
}

#[cfg(not(test))]
fn running_path() -> PathBuf {
    desk_home().join("running.json")
}

pub fn load_running() -> RunningState {
    #[cfg(test)]
    {
        RunningState::default()
    }
    #[cfg(not(test))]
    {
        std::fs::read_to_string(running_path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }
}

pub fn save_running(state: &RunningState) {
    #[cfg(test)]
    {
        let _ = state;
    }
    #[cfg(not(test))]
    {
        let path = running_path();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let partial = temp_path(&path);
        if let Ok(json) = serde_json::to_string_pretty(state)
            && write_private(&partial, format!("{json}\n").as_bytes()).is_ok()
        {
            let _ = std::fs::rename(&partial, &path);
        }
    }
}

pub fn clear_interrupted(ids: Option<&[String]>) -> RunningState {
    let Ok(_guard) = lock_file(&desk_home().join(".running.lock")) else {
        return load_running();
    };
    let mut rs = load_running();
    match ids {
        Some(list) => {
            for id in list {
                rs.interrupted.remove(id);
            }
        }
        None => rs.interrupted.clear(),
    }
    rs.updated_at = crate::model::unix_now();
    save_running(&rs);
    rs
}

/// Reconcile persisted active/interrupted streams against the live fleet snapshot:
/// - Any stream that was `active` (Working) and is now Stopped/dead, OR whose tmux session was
///   recreated (`session_created > prev.session_created`), is promoted to `interrupted`.
/// - Normal completion (`Working` -> `Idle`/`Needs you` while the same tmux session stays alive)
///   removes the stream from `active` without flagging it interrupted.
/// - Explicitly parked or deleted streams are dropped from both maps.
/// - Resuming an interrupted stream (it becomes `Working` again) clears its `interrupted` marker.
pub fn reconcile_running(
    prev: &RunningState,
    streams: &BTreeMap<String, StreamInfo>,
    now: i64,
) -> (RunningState, Vec<String>) {
    let mut next = RunningState {
        updated_at: prev.updated_at,
        active: BTreeMap::new(),
        interrupted: BTreeMap::new(),
    };
    let mut newly_interrupted = Vec::new();

    // 1) Carry forward previously interrupted streams unless removed, parked, or resumed (Working).
    for (id, entry) in &prev.interrupted {
        let Some(s) = streams.get(id) else {
            continue;
        };
        let lbl = s.normalized_label();
        if lbl == "Parked" || lbl == "Working" {
            continue;
        }
        next.interrupted.insert(id.clone(), entry.clone());
    }

    // 2) Evaluate streams that were actively Working on the previous observation.
    for (id, entry) in &prev.active {
        let Some(s) = streams.get(id) else {
            continue;
        };
        let lbl = s.normalized_label();
        if lbl == "Parked" {
            continue;
        }
        if lbl == "Working" && s.is_open_live() {
            next.active.insert(
                id.clone(),
                TrackedRun {
                    agent: s.agent.clone(),
                    since: entry.since,
                    session_created: entry.session_created.or(s.session_created),
                    detected_at: None,
                },
            );
            continue;
        }
        let session_recreated = match (entry.session_created, s.session_created) {
            (Some(old_c), Some(new_c)) => new_c > old_c,
            _ => false,
        };
        if !s.is_open_live() || session_recreated {
            let mut promoted = entry.clone();
            promoted.agent = s.agent.clone();
            promoted.detected_at = Some(now);
            if !next.interrupted.contains_key(id) {
                newly_interrupted.push(id.clone());
            }
            next.interrupted.insert(id.clone(), promoted);
        }
        // Otherwise: same live session transitioned cleanly to Idle / Needs you -> completed normally.
    }

    // 3) Record any newly Working live streams.
    for (id, s) in streams {
        if !s.in_desk || !s.is_open_live() || s.normalized_label() != "Working" {
            continue;
        }
        next.interrupted.remove(id);
        next.active.entry(id.clone()).or_insert_with(|| TrackedRun {
            agent: s.agent.clone(),
            since: now,
            session_created: s.session_created,
            detected_at: None,
        });
    }

    if next.active != prev.active || next.interrupted != prev.interrupted {
        next.updated_at = now;
    }
    (next, newly_interrupted)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PersistedWorkspace {
    #[serde(default)]
    pub collapsed_projects: Vec<String>,
    #[serde(default)]
    pub wall_cols: Option<usize>,
    #[serde(default = "default_true")]
    pub show_rail: bool,
    #[serde(default = "default_true")]
    pub show_inspector: bool,
    #[serde(default)]
    pub rail_width: Option<u16>,
    #[serde(default)]
    pub inspector_width: Option<u16>,
    #[serde(default)]
    pub shell_height: Option<u16>,
    #[serde(default)]
    pub last_slots: Vec<String>,
}

fn default_true() -> bool {
    true
}

pub fn lock_file(path: &std::path::Path) -> Result<std::fs::File, String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    f.lock().map_err(|e| e.to_string())?;
    Ok(f)
}

pub fn write_private(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)?;
    if let Err(err) = file.write_all(data) {
        let _ = std::fs::remove_file(path);
        return Err(err);
    }
    file.sync_all()
}

fn temp_path(path: &std::path::Path) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    path.with_extension(format!(
        "partial.{}.{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ))
}

/// Exclusive audio-chime lease window (3 minutes): while another Desk client had real human
/// input more recently within this window, idle clients stay silent. Once all clients have been
/// idle for >= 3 minutes (e.g. walking out the door with a tablet/handheld), all connected
/// clients fall back to notifying so urgent completions are never missed.
pub const ACTIVE_CLIENT_LEASE_MS: u64 = 180_000;

/// Maximum local inactivity window (60 seconds) during which a focused, lease-holding client may
/// passively auto-`mark_seen` newly completed turns on the active stream. Prevents idle mobile/SSH
/// terminals (which never emit `FocusLost` when locked) or unattended desktops from silently
/// clearing `ATTENTION` / `Needs you` badges.
pub const AUTO_MARK_SEEN_IDLE_MS: u64 = 60_000;

/// Debounce interval for updating the shared active-client lease file on rapid input.
pub const ACTIVE_CLIENT_TOUCH_DEBOUNCE_MS: u64 = 1_000;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveClientLease {
    pub client_id: String,
    pub updated_at_ms: u64,
}

pub fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn new_client_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static CLIENT_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = CLIENT_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("pid-{}-{}-{seq}", std::process::id(), unix_now_ms())
}

pub fn active_client_path() -> PathBuf {
    desk_home().join("active-client.json")
}

fn write_private_nosync(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)?;
    if let Err(err) = file.write_all(data) {
        let _ = std::fs::remove_file(path);
        return Err(err);
    }
    Ok(())
}

pub fn read_active_client_at(path: &Path) -> Option<ActiveClientLease> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<ActiveClientLease>(&s).ok())
        .filter(|l| !l.client_id.is_empty())
}

pub fn write_active_client_at(path: &Path, client_id: &str, now_ms: u64) {
    let lock_path = path.with_extension("lock");
    let Ok(_guard) = lock_file(&lock_path) else {
        return;
    };
    let lease = ActiveClientLease {
        client_id: client_id.to_string(),
        updated_at_ms: now_ms,
    };
    let partial = temp_path(path);
    if let Ok(json) = serde_json::to_string(&lease)
        && write_private_nosync(&partial, format!("{json}\n").as_bytes()).is_ok()
        && std::fs::rename(&partial, path).is_err()
    {
        let _ = std::fs::remove_file(&partial);
    }
}

/// Release the shared active-client lease on clean exit ONLY if `client_id` currently owns it,
/// so closing an idle device never clears another active device's lease.
pub fn release_active_client_at(path: &Path, client_id: &str) {
    let lock_path = path.with_extension("lock");
    let Ok(_guard) = lock_file(&lock_path) else {
        return;
    };
    if read_active_client_at(path).is_some_and(|cur| cur.client_id == client_id) {
        let _ = std::fs::remove_file(path);
    }
}

/// Returns true if `my_id` is allowed to ring notification chimes right now:
/// - No active lease recorded yet, OR
/// - `my_id` holds the lease, OR
/// - The lease holder has been inactive for at least `lease_ms` (fallback to all clients).
pub fn is_active_client_for_chime(
    lease: Option<&ActiveClientLease>,
    my_id: &str,
    now_ms: u64,
    lease_ms: u64,
) -> bool {
    let Some(cur) = lease else {
        return true;
    };
    cur.client_id == my_id || now_ms.saturating_sub(cur.updated_at_ms) >= lease_ms
}

/// Returns true if `my_id` may passively auto-`mark_seen` an incoming completion on its active
/// stream: requires focused terminal, recent local human input (`< seen_idle_ms`), AND that no
/// other client holds a fresher active lease.
pub fn can_auto_mark_seen(
    lease: Option<&ActiveClientLease>,
    my_id: &str,
    last_local_input_ms: u64,
    terminal_focused: bool,
    now_ms: u64,
    lease_ms: u64,
    seen_idle_ms: u64,
) -> bool {
    if !terminal_focused {
        return false;
    }
    if last_local_input_ms == 0 || now_ms.saturating_sub(last_local_input_ms) >= seen_idle_ms {
        return false;
    }
    if let Some(cur) = lease
        && cur.client_id != my_id
        && now_ms.saturating_sub(cur.updated_at_ms) < lease_ms
    {
        return false;
    }
    true
}

fn state_path() -> PathBuf {
    desk_home().join("cockpit.json")
}

pub fn load() -> PersistedWorkspace {
    std::fs::read_to_string(state_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(PersistedWorkspace {
            show_rail: true,
            show_inspector: true,
            ..Default::default()
        })
}

#[allow(clippy::too_many_arguments)]
pub fn save(
    collapsed: &HashSet<String>,
    wall_cols: Option<usize>,
    show_rail: bool,
    show_inspector: bool,
    rail_width: Option<u16>,
    inspector_width: Option<u16>,
    shell_height: Option<u16>,
    slots: &[String],
) {
    let mut col: Vec<String> = collapsed.iter().cloned().collect();
    col.sort();
    let ws = PersistedWorkspace {
        collapsed_projects: col,
        wall_cols,
        show_rail,
        show_inspector,
        rail_width,
        inspector_width,
        shell_height,
        last_slots: slots.to_vec(),
    };
    let path = state_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let partial = temp_path(&path);
    if let Ok(json) = serde_json::to_string_pretty(&ws)
        && write_private(&partial, format!("{json}\n").as_bytes()).is_ok()
    {
        let _ = std::fs::rename(&partial, &path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream(id: &str, state: &str, label: &str, created: Option<i64>) -> StreamInfo {
        StreamInfo {
            id: id.into(),
            project: "acme".into(),
            name: id.split('/').next_back().unwrap_or(id).into(),
            agent: "claude".into(),
            state: state.into(),
            state_label: label.into(),
            in_desk: true,
            session_created: created,
            ..Default::default()
        }
    }

    #[test]
    fn tracks_active_streams_promotes_crashed_or_recreated_and_clears_on_normal_finish_or_resume() {
        let mut streams = BTreeMap::new();
        streams.insert(
            "acme/api".into(),
            stream("acme/api", "busy", "Working", Some(100)),
        );
        streams.insert(
            "acme/web".into(),
            stream("acme/web", "busy", "Working", Some(100)),
        );
        streams.insert(
            "acme/docs".into(),
            stream("acme/docs", "busy", "Working", Some(100)),
        );
        streams.insert(
            "acme/idle".into(),
            stream("acme/idle", "idle", "Idle", Some(100)),
        );

        // 1) Initial observation records the three Working streams.
        let (rs1, newly1) = reconcile_running(&RunningState::default(), &streams, 200);
        assert!(newly1.is_empty());
        assert_eq!(rs1.active.len(), 3);
        assert!(rs1.interrupted.is_empty());

        // 2) acme/api finishes normally (same session_created=100),
        //    acme/web crashes (Stopped),
        //    acme/docs is explicitly Parked.
        streams.insert(
            "acme/api".into(),
            stream("acme/api", "idle", "Idle", Some(100)),
        );
        streams.insert(
            "acme/web".into(),
            stream("acme/web", "stopped", "Stopped", None),
        );
        streams.insert(
            "acme/docs".into(),
            stream("acme/docs", "parked", "Parked", None),
        );
        let (rs2, newly2) = reconcile_running(&rs1, &streams, 300);
        assert_eq!(newly2, vec!["acme/web".to_string()]);
        assert!(rs2.active.is_empty());
        assert!(rs2.interrupted.contains_key("acme/web"));
        assert!(!rs2.interrupted.contains_key("acme/api"));
        assert!(!rs2.interrupted.contains_key("acme/docs"));

        // 3) After `desk restore`, acme/web comes back Idle with a new session_created=305:
        //    it must STAY in `interrupted` so the user still sees it needs to continue.
        streams.insert(
            "acme/web".into(),
            stream("acme/web", "idle", "Idle", Some(305)),
        );
        let (rs3, newly3) = reconcile_running(&rs2, &streams, 310);
        assert!(newly3.is_empty());
        assert!(rs3.interrupted.contains_key("acme/web"));

        // 4) Once resumed (Working again), it moves back to `active` and clears `interrupted`.
        streams.insert(
            "acme/web".into(),
            stream("acme/web", "busy", "Working", Some(305)),
        );
        let (rs4, newly4) = reconcile_running(&rs3, &streams, 320);
        assert!(newly4.is_empty());
        assert!(!rs4.interrupted.contains_key("acme/web"));
        assert!(rs4.active.contains_key("acme/web"));

        // 5) If tmux crashes AND is auto-recreated BEFORE the next reconcile (Idle with
        //    session_created=400 > 305), it is STILL detected as interrupted!
        streams.insert(
            "acme/web".into(),
            stream("acme/web", "idle", "Idle", Some(400)),
        );
        let (rs5, newly5) = reconcile_running(&rs4, &streams, 405);
        assert_eq!(newly5, vec!["acme/web".to_string()]);
        assert!(rs5.interrupted.contains_key("acme/web"));
    }

    #[test]
    fn active_client_lease_routes_chimes_and_blocks_idle_tablet_mark_seen() {
        let dir =
            std::env::temp_dir().join(format!("desk-active-lease-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("active-client.json");

        let t0 = 1_000_000_u64;
        // 1) Tablet attached earlier at t0 - 120s (idle since, mobile terminal stays terminal_focused=true).
        let tablet_last_input = t0 - 120_000;
        write_active_client_at(&path, "tablet", tablet_last_input);

        // 2) Computer receives real input at t0 - 10s -> claims the active lease!
        let pc_last_input = t0 - 10_000;
        write_active_client_at(&path, "pc", pc_last_input);
        let lease = read_active_client_at(&path);
        assert_eq!(lease.as_ref().map(|l| l.client_id.as_str()), Some("pc"));

        // Computer chimes & may auto-mark-seen when focused; idle tablet MUST do neither!
        assert!(is_active_client_for_chime(
            lease.as_ref(),
            "pc",
            t0,
            ACTIVE_CLIENT_LEASE_MS
        ));
        assert!(!is_active_client_for_chime(
            lease.as_ref(),
            "tablet",
            t0,
            ACTIVE_CLIENT_LEASE_MS
        ));
        assert!(can_auto_mark_seen(
            lease.as_ref(),
            "pc",
            pc_last_input,
            true,
            t0,
            ACTIVE_CLIENT_LEASE_MS,
            AUTO_MARK_SEEN_IDLE_MS
        ));
        assert!(!can_auto_mark_seen(
            lease.as_ref(),
            "tablet",
            tablet_last_input,
            true,
            t0,
            ACTIVE_CLIENT_LEASE_MS,
            AUTO_MARK_SEEN_IDLE_MS
        ));
        // Even if tablet WAS touched 20s ago, PC's newer lease at t0-10s blocks tablet from stealing mark_seen!
        assert!(!can_auto_mark_seen(
            lease.as_ref(),
            "tablet",
            t0 - 20_000,
            true,
            t0,
            ACTIVE_CLIENT_LEASE_MS,
            AUTO_MARK_SEEN_IDLE_MS
        ));

        // 3) User switches to Chrome on PC (terminal_focused=false) at t0+5s:
        //    PC still rings chimes, does NOT auto-mark-seen, tablet stays silent!
        let t_chrome = t0 + 5_000;
        assert!(is_active_client_for_chime(
            lease.as_ref(),
            "pc",
            t_chrome,
            ACTIVE_CLIENT_LEASE_MS
        ));
        assert!(!can_auto_mark_seen(
            lease.as_ref(),
            "pc",
            pc_last_input,
            false,
            t_chrome,
            ACTIVE_CLIENT_LEASE_MS,
            AUTO_MARK_SEEN_IDLE_MS
        ));
        assert!(!is_active_client_for_chime(
            lease.as_ref(),
            "tablet",
            t_chrome,
            ACTIVE_CLIENT_LEASE_MS
        ));

        // 4) User walks out the door and > 3 min pass with no input anywhere:
        //    lease expires -> BOTH tablet and PC fall back to chiming, and NEITHER auto-marks seen!
        let t_away = pc_last_input + ACTIVE_CLIENT_LEASE_MS + 1_000;
        assert!(is_active_client_for_chime(
            lease.as_ref(),
            "tablet",
            t_away,
            ACTIVE_CLIENT_LEASE_MS
        ));
        assert!(is_active_client_for_chime(
            lease.as_ref(),
            "pc",
            t_away,
            ACTIVE_CLIENT_LEASE_MS
        ));
        assert!(!can_auto_mark_seen(
            lease.as_ref(),
            "tablet",
            tablet_last_input,
            true,
            t_away,
            ACTIVE_CLIENT_LEASE_MS,
            AUTO_MARK_SEEN_IDLE_MS
        ));
        assert!(!can_auto_mark_seen(
            lease.as_ref(),
            "pc",
            pc_last_input,
            true,
            t_away,
            ACTIVE_CLIENT_LEASE_MS,
            AUTO_MARK_SEEN_IDLE_MS
        ));

        // 5) Closing idle tablet does NOT clear PC's lease; closing PC DOES release PC's lease!
        release_active_client_at(&path, "tablet");
        assert_eq!(
            read_active_client_at(&path).map(|l| l.client_id),
            Some("pc".to_string())
        );
        release_active_client_at(&path, "pc");
        assert_eq!(read_active_client_at(&path), None);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
