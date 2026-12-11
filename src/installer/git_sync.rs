// OrbitOS — Git Sync, Fork Management, and Step Persistence Engine

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use anyhow::{bail, Context, Result};
use crate::installer::types::{Account, AccountType, HostConfig, HostType};
use crate::util::get_target_user;

pub fn choose_repo_dir(has_etc_flake: bool, is_root: bool, home_dir: &std::path::Path) -> PathBuf {
    if has_etc_flake || is_root {
        PathBuf::from("/etc/nixos")
    } else {
        home_dir.join("OrbitOS")
    }
}

pub fn get_orbitos_dir() -> PathBuf {
    let user_info = get_target_user();
    let has_etc_flake = std::path::Path::new("/etc/nixos/flake.nix").exists();
    let is_root = std::env::var("USER").map(|u| u == "root").unwrap_or(false);
    choose_repo_dir(has_etc_flake, is_root, &user_info.home_dir)
}

pub fn normalize_fork_url(fork_url: &str) -> String {
    if fork_url.starts_with("http://")
        || fork_url.starts_with("https://")
        || fork_url.starts_with("git@")
    {
        fork_url.to_string()
    } else {
        let trimmed = fork_url.trim_matches('/');
        if trimmed.contains('/') {
            format!("https://github.com/{}.git", trimmed)
        } else {
            format!("https://github.com/{}/OrbitOS.git", trimmed)
        }
    }
}

/// What is already at the repo dir before cloning.
#[derive(Debug, PartialEq)]
pub enum ExistingRepo {
    /// Nothing usable there; safe to clone into.
    Absent,
    /// A working checkout (or a plain flake dir without git); reuse it.
    Usable,
    /// A `.git` whose HEAD does not resolve, e.g. an interrupted clone.
    Broken,
}

pub fn inspect_existing_repo(dest: &Path) -> ExistingRepo {
    if dest.join(".git").exists() {
        let ok = Command::new("git")
            .arg("-C")
            .arg(dest)
            .args(["rev-parse", "--verify", "--quiet", "HEAD"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok && dest.join("flake.nix").exists() {
            ExistingRepo::Usable
        } else {
            ExistingRepo::Broken
        }
    } else if dest.join("flake.nix").exists() {
        ExistingRepo::Usable
    } else {
        ExistingRepo::Absent
    }
}

pub enum CloneEvent {
    Progress(String),
    Done(std::result::Result<PathBuf, String>),
}

/// A clone running on a background thread so the TUI keeps drawing.
pub struct CloneJob {
    pub rx: Receiver<CloneEvent>,
    pub progress: String,
    pub url: String,
    child: Arc<Mutex<Option<Child>>>,
    dest: PathBuf,
    remove_on_fail: bool,
}

impl CloneJob {
    /// Kill git and drop the partial checkout so the next run starts clean.
    pub fn cancel(&self) {
        if let Ok(mut guard) = self.child.lock() {
            if let Some(child) = guard.as_mut() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        if self.remove_on_fail {
            let _ = fs::remove_dir_all(&self.dest);
        }
    }
}

pub enum CloneStart {
    /// Repo already present and usable, no clone needed.
    Ready(PathBuf),
    Started(CloneJob),
}

// Clone the user's fork or template into the repo dir (/etc/nixos when present
// or root, else ~/OrbitOS) on a background thread. Git never gets a terminal:
// credential and SSH prompts fail fast instead of hanging behind the TUI.
pub fn start_clone(fork_url: &str) -> Result<CloneStart> {
    let dest = get_orbitos_dir();

    match inspect_existing_repo(&dest) {
        ExistingRepo::Usable => return Ok(CloneStart::Ready(dest)),
        ExistingRepo::Broken => bail!(
            "{} contains an incomplete or broken git checkout (likely an interrupted clone).\n\
             Remove it and try again.",
            dest.display()
        ),
        ExistingRepo::Absent => {}
    }

    let remove_on_fail = match fs::read_dir(&dest) {
        Ok(mut entries) => entries.next().is_none(),
        Err(_) => true,
    };
    if let Some(parent) = dest.parent() {
        let _ = fs::create_dir_all(parent);
    }

    let url = normalize_fork_url(fork_url);
    let mut cmd = Command::new("git");
    cmd.args(["clone", "--progress"])
        .arg(&url)
        .arg(&dest)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    if std::env::var_os("GIT_SSH_COMMAND").is_none() {
        cmd.env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes");
    }
    let mut child = cmd
        .spawn()
        .with_context(|| format!("could not run git clone for {}", url))?;
    let stderr = child.stderr.take();
    let child = Arc::new(Mutex::new(Some(child)));

    let (tx, rx) = mpsc::channel();
    let thread_child = Arc::clone(&child);
    let thread_dest = dest.clone();
    std::thread::spawn(move || {
        let mut tail: Vec<String> = Vec::new();
        if let Some(mut err) = stderr {
            let mut buf = [0u8; 4096];
            let mut line = Vec::new();
            loop {
                let n = match err.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                // git rewrites progress lines with \r, so split on both.
                for &b in &buf[..n] {
                    if b == b'\r' || b == b'\n' {
                        let text = String::from_utf8_lossy(&line).trim().to_string();
                        line.clear();
                        if !text.is_empty() {
                            let _ = tx.send(CloneEvent::Progress(text.clone()));
                            if b == b'\n' {
                                tail.push(text);
                                if tail.len() > 8 {
                                    tail.remove(0);
                                }
                            }
                        }
                    } else {
                        line.push(b);
                    }
                }
            }
        }
        let status = thread_child
            .lock()
            .ok()
            .and_then(|mut g| g.as_mut().map(|c| c.wait()));
        let result = match status {
            Some(Ok(s)) if s.success() => Ok(thread_dest),
            _ => {
                if remove_on_fail {
                    let _ = fs::remove_dir_all(&thread_dest);
                }
                Err(format!("git clone failed: {}", tail.join("\n")))
            }
        };
        let _ = tx.send(CloneEvent::Done(result));
    });

    Ok(CloneStart::Started(CloneJob {
        rx,
        progress: "Starting clone...".to_string(),
        url,
        child,
        dest,
        remove_on_fail,
    }))
}

// Commit and push current progress cleanly
pub fn commit_and_push_step(message: &str) -> Result<()> {
    let repo_dir = get_orbitos_dir();
    if !repo_dir.join(".git").exists() {
        return Ok(());
    }

    // git add .
    let _ = Command::new("git")
        .arg("add")
        .arg(".")
        .current_dir(&repo_dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output();

    // git commit -m "orbit: <message>"
    let commit_msg = format!("orbit: {}", message);
    let _ = Command::new("git")
        .arg("commit")
        .arg("-m")
        .arg(&commit_msg)
        .current_dir(&repo_dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output();

    // git push origin HEAD
    let _ = Command::new("git")
        .arg("push")
        .arg("origin")
        .arg("HEAD")
        .current_dir(&repo_dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output();

    Ok(())
}

// Discard local changes and bail out cleanly
pub fn discard_and_bail() -> Result<()> {
    let repo_dir = get_orbitos_dir();
    if repo_dir.join(".git").exists() {
        let _ = Command::new("git")
            .arg("reset")
            .arg("--hard")
            .arg("HEAD")
            .current_dir(&repo_dir)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output();

        let _ = Command::new("git")
            .arg("clean")
            .arg("-fd")
            .current_dir(&repo_dir)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output();
    }
    Ok(())
}

// Scan ~/OrbitOS to resume existing configured accounts and hosts
pub fn scan_existing_repo() -> Option<(Vec<Account>, Vec<HostConfig>)> {
    let repo_dir = get_orbitos_dir();
    if !repo_dir.join("flake.nix").exists() {
        return None;
    }

    let mut accounts = Vec::new();
    let mut hosts = Vec::new();

    let users_dir = repo_dir.join("users");
    if let Ok(entries) = fs::read_dir(users_dir) {
        for entry in entries.flatten() {
            if entry.path().is_dir() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name == "incognito" {
                    accounts.push(Account {
                        name,
                        account_type: AccountType::Anonymous,
                        description: "Incognito RAM-only Session".to_string(),
                    });
                } else if name == "oliver" || name == "dev" {
                    accounts.push(Account {
                        name,
                        account_type: AccountType::Restricted,
                        description: "Restricted User".to_string(),
                    });
                } else {
                    accounts.push(Account {
                        name,
                        account_type: AccountType::User,
                        description: "Primary Administrator".to_string(),
                    });
                }
            }
        }
    }

    let hosts_dir = repo_dir.join("hosts");
    if let Ok(entries) = fs::read_dir(hosts_dir) {
        for entry in entries.flatten() {
            if entry.path().is_dir() {
                let hostname = entry.file_name().to_string_lossy().to_string();
                let lower = hostname.to_lowercase();
                let host_type = if lower.contains("laptop") || lower.contains("lt") {
                    HostType::Laptop
                } else if lower.contains("server") || lower.contains("srv") {
                    HostType::Server
                } else if lower.contains("portable") {
                    HostType::Portable
                } else {
                    HostType::PC
                };

                let mut config = HostConfig::new(hostname, host_type);
                config.assigned_users = accounts.iter().map(|a| a.name.clone()).collect();
                hosts.push(config);
            }
        }
    }

    if !accounts.is_empty() || !hosts.is_empty() {
        Some((accounts, hosts))
    } else {
        None
    }
}

#[cfg(test)]
mod clone_tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) {
        assert!(Command::new("git").arg("-C").arg(dir).args(args).status().unwrap().success());
    }

    #[test]
    fn inspect_existing_repo_states() {
        let base = std::env::temp_dir().join(format!("orbit-inspect-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        assert_eq!(inspect_existing_repo(&base), ExistingRepo::Absent);

        // Interrupted clone: .git present, HEAD unresolvable.
        git(&base, &["init", "-q"]);
        assert_eq!(inspect_existing_repo(&base), ExistingRepo::Broken);

        fs::write(base.join("flake.nix"), "{}").unwrap();
        git(&base, &["add", "flake.nix"]);
        git(&base, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "init"]);
        assert_eq!(inspect_existing_repo(&base), ExistingRepo::Usable);

        fs::remove_dir_all(base.join(".git")).unwrap();
        assert_eq!(inspect_existing_repo(&base), ExistingRepo::Usable);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn normalize_fork_url_forms() {
        assert_eq!(normalize_fork_url("musa"), "https://github.com/musa/OrbitOS.git");
        assert_eq!(normalize_fork_url("/a/b/"), "https://github.com/a/b.git");
        assert_eq!(normalize_fork_url("git@github.com:a/b.git"), "git@github.com:a/b.git");
    }
}
