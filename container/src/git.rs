use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender};

#[derive(Debug, Clone)]
pub struct GitFileStatus {
    pub xy: String,
    pub path: String,
}

#[derive(Debug, Clone, Default)]
pub struct GitSnapshot {
    pub dir: String,
    pub is_repo: bool,
    pub branch: String,
    pub ahead: u32,
    pub behind: u32,
    pub files: Vec<GitFileStatus>,
    pub diff_lines: Vec<String>,
    pub commits: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct GitQuery {
    pub dir: String,
    pub force: bool,
}

const MAX_DIFF_LINES: usize = 350;
const CACHE_TTL: Duration = Duration::from_secs(3);

/// Background Git status/diff worker with 3-second per-directory TTL cache so the UI never blocks.
pub fn spawn_git_worker(req_rx: Receiver<GitQuery>, out_tx: Sender<GitSnapshot>) {
    let _ = thread::Builder::new()
        .name("git-worker".into())
        .spawn(move || {
            let mut cache: HashMap<String, (Instant, GitSnapshot)> = HashMap::new();
            while let Ok(mut query) = req_rx.recv() {
                // Coalesce burst of directory switches to the newest request.
                while let Ok(newer) = req_rx.try_recv() {
                    query = newer;
                }
                if query.dir.is_empty() {
                    continue;
                }
                if !query.force
                    && let Some((at, snap)) = cache.get(&query.dir)
                    && at.elapsed() < CACHE_TTL
                {
                    if out_tx.send(snap.clone()).is_err() {
                        break;
                    }
                    continue;
                }
                let snap = read_git_snapshot(&query.dir);
                cache.insert(query.dir.clone(), (Instant::now(), snap.clone()));
                if out_tx.send(snap).is_err() {
                    break;
                }
            }
        });
}

pub fn read_git_snapshot(dir: &str) -> GitSnapshot {
    if !Path::new(dir).is_dir() {
        return GitSnapshot {
            dir: dir.to_string(),
            is_repo: false,
            ..Default::default()
        };
    }

    let status = run_git(dir, &["status", "--porcelain=v2", "--branch"]);
    let Some(status_text) = status else {
        return GitSnapshot {
            dir: dir.to_string(),
            is_repo: false,
            ..Default::default()
        };
    };

    let mut branch = String::from("HEAD");
    let mut ahead = 0u32;
    let mut behind = 0u32;
    let mut files = Vec::new();

    for line in status_text.lines() {
        if let Some(rest) = line.strip_prefix("# branch.head ") {
            branch = rest.trim().to_string();
        } else if let Some(rest) = line.strip_prefix("# branch.ab ") {
            for part in rest.split_whitespace() {
                if let Some(a) = part.strip_prefix('+') {
                    ahead = a.parse().unwrap_or(0);
                } else if let Some(b) = part.strip_prefix('-') {
                    behind = b.parse().unwrap_or(0);
                }
            }
        } else if let Some(rest) = line.strip_prefix("1 ").or_else(|| line.strip_prefix("2 ")) {
            let parts: Vec<&str> = rest.splitn(8, ' ').collect();
            if parts.len() >= 8 {
                let xy = parts[0].to_string();
                let path = parts[7].split('\t').next().unwrap_or(parts[7]).to_string();
                files.push(GitFileStatus { xy, path });
            }
        } else if let Some(rest) = line.strip_prefix("? ") {
            files.push(GitFileStatus {
                xy: "??".to_string(),
                path: rest.to_string(),
            });
        }
    }

    let diff_raw = run_git(dir, &["diff", "--no-color", "HEAD"])
        .or_else(|| run_git(dir, &["diff", "--no-color"]))
        .unwrap_or_default();
    let mut diff_lines: Vec<String> = diff_raw
        .lines()
        .take(MAX_DIFF_LINES)
        .map(|l| l.replace('\t', "    "))
        .collect();
    if diff_raw.lines().count() > MAX_DIFF_LINES {
        diff_lines.push(format!("... (truncated at {MAX_DIFF_LINES} lines)"));
    }

    let commits = run_git(dir, &["log", "-n", "8", "--oneline"])
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect();

    GitSnapshot {
        dir: dir.to_string(),
        is_repo: true,
        branch,
        ahead,
        behind,
        files,
        diff_lines,
        commits,
    }
}

fn run_git(dir: &str, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).to_string())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_current_repo_snapshot_cleanly() {
        let dir = std::env::temp_dir().join(format!(
            "desk-git-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.to_string_lossy().to_string();

        assert!(Command::new("git").args(["init", "-q", &path]).status().unwrap().success());
        std::fs::write(dir.join("hello.txt"), "hi\n").unwrap();
        assert!(Command::new("git").args(["-C", &path, "add", "hello.txt"]).status().unwrap().success());
        assert!(
            Command::new("git")
                .args([
                    "-C",
                    &path,
                    "-c",
                    "user.email=test@example.com",
                    "-c",
                    "user.name=Test",
                    "commit",
                    "-qm",
                    "init",
                ])
                .status()
                .unwrap()
                .success()
        );

        let snap = read_git_snapshot(&path);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(snap.is_repo);
        assert!(!snap.branch.is_empty());
        assert!(!snap.commits.is_empty());
    }
}
