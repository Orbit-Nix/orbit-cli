// OrbitOS — Encrypted secrets management (age/tar archive store and restore)

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use anyhow::{bail, Context, Result};
use colored::Colorize;
use crate::cli::SecretsCommands;
use crate::ssh::default_ssh_archive;
use crate::util::{
    get_target_user, print_err, print_info, print_step, print_success, print_sync, set_permissions,
};

// Dispatch secret subcommands (store / restore)
pub fn handle_secrets_command(cmd: SecretsCommands, explicit_flake: Option<&Path>) -> Result<()> {
    match cmd {
        SecretsCommands::Store { secret_type, encryption } => {
            let st = secret_type.as_deref().unwrap_or("ssh");
            let enc = encryption.as_deref().unwrap_or("pass");
            store_secret(st, enc, explicit_flake)?;
        }
        SecretsCommands::Restore { secret_type, encryption, archive } => {
            let st = secret_type.as_deref().unwrap_or("ssh");
            let enc = encryption.as_deref().unwrap_or("pass");
            restore_secret(st, enc, archive.as_deref(), explicit_flake)?;
        }
    }
    Ok(())
}

// Encrypt and archive user secrets into age file
pub fn store_secret(secret_type: &str, encryption: &str, explicit_flake: Option<&Path>) -> Result<()> {
    let user_info = get_target_user();
    let home_dir = &user_info.home_dir;

    match secret_type {
        "ssh" => {
            let archive = default_ssh_archive(explicit_flake);
            let ssh_dir = home_dir.join(".ssh");

            if !ssh_dir.is_dir() {
                bail!("{} does not exist", ssh_dir.display());
            }

            if let Some(parent) = archive.parent() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("could not create {}", parent.display()))?;
            }

            print_step(&format!(
                "Backing up {} to {}",
                ssh_dir.display(),
                archive.display()
            ));
            print_info("Enter an age passphrase when asked.");

            let mut tar_cmd = Command::new("tar")
                .arg("-cz")
                .arg("-C")
                .arg(home_dir)
                .arg(".ssh")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .spawn()
                .context("tar is not installed or not in PATH")?;

            let tar_stdout = tar_cmd.stdout.take().context("could not read tar output")?;

            let mut age_cmd = Command::new("age");
            if encryption == "ssh" {
                // Check if id_ed25519.pub exists for public key encryption
                let pub_key_path = ssh_dir.join("id_ed25519.pub");
                if pub_key_path.exists() {
                    age_cmd.arg("-R").arg(&pub_key_path);
                } else {
                    print_info("No id_ed25519.pub found, using a passphrase");
                    age_cmd.arg("-p");
                }
            } else {
                age_cmd.arg("-p");
            }

            age_cmd
                .arg("-o")
                .arg(&archive)
                .stdin(tar_stdout)
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit());

            let mut age_child = age_cmd.spawn().context("age is not installed or not in PATH")?;
            let age_status = age_child.wait().context("could not wait for age")?;
            let tar_status = tar_cmd.wait().context("could not wait for tar")?;

            if !age_status.success() || !tar_status.success() {
                bail!("encryption failed");
            }

            let _ = set_permissions(&archive, 0o644);
            print_success(&format!("Saved encrypted SSH keys to {}", archive.display()));
        }
        "wifi" => {
            print_info("WiFi secrets are not supported yet.");
        }
        other => {
            bail!("unknown secret type '{}'. available: ssh, wifi", other);
        }
    }
    Ok(())
}

// Decrypt and restore secrets from age archive
pub fn restore_secret(
    secret_type: &str,
    _encryption: &str,
    archive_path: Option<&Path>,
    explicit_flake: Option<&Path>,
) -> Result<()> {
    let user_info = get_target_user();
    let home_dir = &user_info.home_dir;
    let target_user = &user_info.username;

    match secret_type {
        "ssh" => {
            let archive = archive_path
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| default_ssh_archive(explicit_flake));

            if !archive.is_file() {
                bail!("no encrypted SSH archive at {}", archive.display());
            }

            let ssh_dir = home_dir.join(".ssh");
            print_sync(&format!(
                "Restoring SSH keys for {} into {} from {}",
                target_user.bold(),
                ssh_dir.display(),
                archive.display()
            ));

            fs::create_dir_all(&ssh_dir)?;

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
                .arg(home_dir)
                .stdin(age_stdout)
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .spawn()
                .context("tar is not installed or not in PATH")?;

            let tar_status = tar_cmd.wait().context("could not wait for tar")?;
            let age_status = age_cmd.wait().context("could not wait for age")?;

            if !age_status.success() || !tar_status.success() {
                bail!("decryption failed (wrong passphrase?)");
            }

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

            print_success(&format!("Restored SSH keys to {}", ssh_dir.display()));
        }
        "wifi" => {
            print_info("WiFi secrets are not supported yet.");
        }
        other => {
            bail!("unknown secret type '{}'. available: ssh, wifi", other);
        }
    }
    Ok(())
}
