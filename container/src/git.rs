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
    pub refreshed: Option<Instant>,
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
                if cache.len() >= 16 {
                    cache.retain(|_, (at, _)| at.elapsed() < CACHE_TTL);
                    if cache.len() >= 16 {
                        cache.clear();
                    }
                }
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

    let status = run_git(dir, &["status", "--porcelain=v2", "--branch", "-z"]);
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

    let mut records = status_text.split(char::from(0));
    while let Some(line) = records.next() {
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
        } else if line.starts_with("1 ") || line.starts_with("2 ") || line.starts_with("u ") {
            let count = match line.as_bytes()[0] {
                b'2' => 9,
                b'u' => 10,
                _ => 8,
            };
            let fields: Vec<_> = line[2..].splitn(count, ' ').collect();
            if fields.len() == count {
                files.push(GitFileStatus {
                    xy: fields[0].to_owned(),
                    path: fields[count - 1].to_owned(),
                });
            }
            if count == 9 {
                records.next();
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
        refreshed: Some(Instant::now()),
        branch,
        ahead,
        behind,
        files,
        diff_lines,
        commits,
    }
}

fn run_git(dir: &str, args: &[&str]) -> Option<String> {
    use std::io::Read;
    use std::process::Stdio;
    const CAP: usize = 512 * 1024;
    let mut child = Command::new("git")
        .arg("--no-optional-locks")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let read = stdout.take((CAP + 1) as u64).read_to_end(&mut bytes);
        let _ = tx.send(read.map(|_| bytes));
    });
    let deadline = Instant::now() + Duration::from_secs(3);
    let bytes = rx
        .recv_timeout(Duration::from_secs(3))
        .ok()
        .and_then(Result::ok);
    let truncated = bytes.as_ref().is_some_and(|b| b.len() > CAP);
    let success = loop {
        if let Ok(Some(status)) = child.try_wait() {
            break status.success();
        }
        if truncated || bytes.is_none() || Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break false;
        }
        thread::sleep(Duration::from_millis(5));
    };
    let mut bytes = bytes?;
    if truncated {
        if args.first() == Some(&"status") {
            bytes.truncate(bytes.iter().rposition(|b| *b == 0).map_or(0, |i| i + 1));
            bytes.extend_from_slice(b"? [status truncated]");
        } else {
            bytes.truncate(CAP);
            bytes.extend_from_slice(b"\n[truncated at 512 KiB]");
        }
    } else if !success {
        return None;
    }
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_current_repo_snapshot_cleanly() {
        let dir = std::env::temp_dir().join(format!("desk-git-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.to_string_lossy().to_string();

        assert!(
            Command::new("git")
                .args(["init", "-q", &path])
                .status()
                .unwrap()
                .success()
        );
        std::fs::write(dir.join("hello.txt"), "hi\n").unwrap();
        assert!(
            Command::new("git")
                .args(["-C", &path, "add", "hello.txt"])
                .status()
                .unwrap()
                .success()
        );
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
        let renamed = "new name\twith space";
        assert!(
            Command::new("git")
                .args(["-C", &path, "mv", "hello.txt", renamed])
                .status()
                .unwrap()
                .success()
        );
        let changed = read_git_snapshot(&path);
        assert_eq!(changed.files[0].path, renamed);
        assert_eq!(changed.files[0].xy, "R.");
        std::fs::write(dir.join(renamed), "a".repeat(2_000_000)).unwrap();
        let big = read_git_snapshot(&path);
        assert!(big.diff_lines.join("").contains("truncated"));

        // Build an unmerged index record without changing any user Git config.
        use std::io::Write;
        let oid = run_git(&path, &["rev-parse", "HEAD:hello.txt"]).unwrap();
        let mut index = Command::new("git")
            .args(["-C", &path, "update-index", "--index-info"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = index.stdin.take().unwrap();
        for stage in 1..=3 {
            writeln!(input, "100644 {} {}\tconflict path", oid.trim(), stage).unwrap();
        }
        drop(input);
        assert!(index.wait().unwrap().success());
        let conflict = read_git_snapshot(&path);
        assert!(
            conflict
                .files
                .iter()
                .any(|s| s.xy == "UU" && s.path == "conflict path")
        );
        let _ = std::fs::remove_dir_all(&dir);
        assert!(snap.is_repo);
        assert!(!snap.branch.is_empty());
        assert!(!snap.commits.is_empty());
    }
}
