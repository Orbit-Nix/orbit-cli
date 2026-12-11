// OrbitOS — SSH key archiving, restoration, and permission handlers

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use anyhow::{Context, Result};
use colored::Colorize;

use crate::util::{
    get_target_user, print_err, print_info, print_step, print_success, print_sync, set_permissions,
};

// Resolve default archive path for encrypted SSH keys
pub fn default_ssh_archive(flake_dir: Option<&Path>) -> PathBuf {
    if let Some(f) = flake_dir {
        let flake_secret = f.join("secrets/ssh.tar.age");
        if flake_secret.exists() {
            return flake_secret;
        }
    }

    let orbitos_archive = Path::new("/orbitos/secrets/ssh.tar.age");
    if orbitos_archive.exists() {
        return orbitos_archive.to_path_buf();
    }

    let nixos_archive = Path::new("/etc/nixos/secrets/ssh.tar.age");
    if nixos_archive.exists() {
        return nixos_archive.to_path_buf();
    }

    if Path::new("/orbitos/secrets").is_dir() {
        return orbitos_archive.to_path_buf();
    }

    nixos_archive.to_path_buf()
}

// Check if valid SSH private keys already exist in the user's .ssh directory
pub fn has_ssh_keys(ssh_dir: &Path) -> bool {
    if !ssh_dir.is_dir() {
        return false;
    }

    let candidates = ["id_ed25519", "id_rsa", "id_ecdsa", "id_dsa", "m_uvex"];
    for name in &candidates {
        if ssh_dir.join(name).is_file() {
            return true;
        }
    }

    // Check if any non-.pub file exists in .ssh
    if let Ok(entries) = fs::read_dir(ssh_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() {
                if let Some(ext) = path.extension().and_then(|s| s.to_str()) {
                    if ext == "pub" {
                        continue;
                    }
                }
                let file_name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
                if !file_name.starts_with("known_hosts")
                    && !file_name.starts_with("config")
                    && !file_name.starts_with("authorized_keys")
                {
                    return true;
                }
            }
        }
    }

    false
}

// Decrypt and extract SSH archive into ~/.ssh with strict permissions
pub fn restore_ssh(archive_path: Option<&Path>, custom_home: Option<&Path>) -> Result<()> {
    let user_info = get_target_user();
    let home_dir = custom_home
        .map(|p| p.to_path_buf())
        .unwrap_or(user_info.home_dir);
    let target_user = user_info.username;

    let archive = match archive_path {
        Some(p) => p.to_path_buf(),
        None => default_ssh_archive(None),
    };

    if !archive.is_file() {
        anyhow::bail!("no encrypted SSH archive at {}", archive.display());
    }

    let ssh_dir = home_dir.join(".ssh");
    print_sync(&format!(
        "Restoring SSH keys for {} into {} from {}",
        target_user.bold(),
        ssh_dir.display(),
        archive.display()
    ));

    fs::create_dir_all(&ssh_dir)
        .with_context(|| format!("could not create {}", ssh_dir.display()))?;

    // Pipe: age -d "$ARCHIVE" | tar -xz -C "$TARGET_HOME/"
    let mut age_cmd = Command::new("age")
        .arg("-d")
        .arg(&archive)
        .stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .context("age is not installed or not in PATH")?;

    let age_stdout = age_cmd.stdout.take().context("could not read age output")?;

    let mut tar_cmd = Command::new("tar")
        .arg("-xz")
        .arg("-C")
        .arg(&home_dir)
        .stdin(age_stdout)
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
        .context("tar is not installed or not in PATH")?;

    let tar_status = tar_cmd.wait().context("could not wait for tar")?;
    let age_status = age_cmd.wait().context("could not wait for age")?;

    if !age_status.success() || !tar_status.success() {
        anyhow::bail!("decryption failed (wrong passphrase?)");
    }

    // Set user ownership and POSIX permissions (700 for .ssh, 600 for keys, 644 for .pub)
    let _ = Command::new("chown")
        .arg("-R")
        .arg(format!("{}:users", target_user))
        .arg(&ssh_dir)
        .output();

    let _ = set_permissions(&ssh_dir, 0o700);

    if let Ok(entries) = fs::read_dir(&ssh_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() {
                let is_pub = path.extension().and_then(|s| s.to_str()) == Some("pub");
                let mode = if is_pub { 0o644 } else { 0o600 };
                let _ = set_permissions(&path, mode);
            }
        }
    }

    print_success(&format!(
        "Restored SSH keys to {}",
        ssh_dir.display()
    ));
    Ok(())
}

// Encrypt ~/.ssh directory with age passphrase
pub fn backup_ssh(archive_path: Option<&Path>, custom_home: Option<&Path>) -> Result<()> {
    let user_info = get_target_user();
    let home_dir = custom_home
        .map(|p| p.to_path_buf())
        .unwrap_or(user_info.home_dir);
    let _target_user = user_info.username;

    let archive = match archive_path {
        Some(p) => p.to_path_buf(),
        None => default_ssh_archive(None),
    };

    let ssh_dir = home_dir.join(".ssh");
    if !ssh_dir.is_dir() {
        anyhow::bail!("{} does not exist", ssh_dir.display());
    }

    print_step(&format!("Backing up {} to {}", ssh_dir.display(), archive.display()));
    print_info("Enter an age passphrase when asked.");

    if let Some(parent) = archive.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("could not create {}", parent.display()))?;
    }

    // Pipe: tar -cz -C "$TARGET_HOME" .ssh | age -p -o "$ARCHIVE"
    let mut tar_cmd = Command::new("tar")
        .arg("-cz")
        .arg("-C")
        .arg(&home_dir)
        .arg(".ssh")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .context("tar is not installed or not in PATH")?;

    let tar_stdout = tar_cmd.stdout.take().context("could not read tar output")?;

    let mut age_cmd = Command::new("age")
        .arg("-p")
        .arg("-o")
        .arg(&archive)
        .stdin(tar_stdout)
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
        .context("age is not installed or not in PATH")?;

    let age_status = age_cmd.wait().context("could not wait for age")?;
    let tar_status = tar_cmd.wait().context("could not wait for tar")?;

    if !age_status.success() || !tar_status.success() {
        anyhow::bail!("encryption failed");
    }

    let _ = set_permissions(&archive, 0o644);
    print_success(&format!("Saved encrypted SSH keys to {}", archive.display()));
    Ok(())
}
