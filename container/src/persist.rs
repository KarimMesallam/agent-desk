use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;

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
}
