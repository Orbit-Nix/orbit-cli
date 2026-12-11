// OrbitOS — Git configuration repository synchronization and conflict handler

use std::io::{self, Write};
use std::path::Path;
use std::process::Command;
use anyhow::{bail, Context, Result};
use colored::Colorize;
use crate::util::{
    detect_flake_dir, print_err, print_info, print_step, print_success, print_sync, print_warn,
    run_interactive,
};

// Synchronize the configuration git repository with remote origin
pub fn sync_config(explicit_flake: Option<&Path>) -> Result<()> {
    let config_dir = detect_flake_dir(explicit_flake)?;

    if !config_dir.join(".git").exists() {
        bail!("{} is not a git repository", config_dir.display());
    }

    print_sync(&format!(
        "Syncing {}",
        config_dir.display()
    ));

    // Check git status
    let status_output = Command::new("git")
        .arg("-C")
        .arg(&config_dir)
        .arg("status")
        .arg("--porcelain")
        .output()
        .context("could not read git status")?;

    let dirty = !status_output.stdout.is_empty();

    if dirty {
        print_warn("Local changes in the config directory:");
        println!(
            "{}",
            String::from_utf8_lossy(&status_output.stdout).trim()
        );
        println!();
        print_info("Choose how to continue:");
        println!("  1) {}", "Abort (keep local changes)".bold());
        println!("  2) {}", "Discard local changes (reset to remote)".red().bold());
        println!("  3) {}", "Push local changes (commit and force push)".yellow().bold());
        print!("{} ", "Choose [1/2/3] (default 1):".bold());
        let _ = io::stdout().flush();

        let mut input = String::new();
        let _ = io::stdin().read_line(&mut input);
        let choice = input.trim();

        match choice {
            "2" => {
                print_step("Discarding local changes");
                let mut fetch_cmd = Command::new("git");
                fetch_cmd.arg("-C").arg(&config_dir).arg("fetch");
                run_interactive(&mut fetch_cmd)?;

                let mut reset_cmd = Command::new("git");
                reset_cmd
                    .arg("-C")
                    .arg(&config_dir)
                    .arg("reset")
                    .arg("--hard")
                    .arg("@{u}");
                run_interactive(&mut reset_cmd)?;
                print_success("Local changes discarded");
                return Ok(());
            }
            "3" => {
                print_step("Committing and pushing local changes");
                let mut add_cmd = Command::new("git");
                add_cmd.arg("-C").arg(&config_dir).arg("add").arg("-A");
                run_interactive(&mut add_cmd)?;

                let mut commit_cmd = Command::new("git");
                commit_cmd
                    .arg("-C")
                    .arg(&config_dir)
                    .arg("commit")
                    .arg("-m")
                    .arg("orbit sync: update configuration");
                let _ = commit_cmd.status(); // Ignore if nothing new to commit

                let mut push_cmd = Command::new("git");
                push_cmd
                    .arg("-C")
                    .arg(&config_dir)
                    .arg("push")
                    .arg("--force-with-lease");
                run_interactive(&mut push_cmd)?;
                print_success("Remote updated");
                return Ok(());
            }
            _ => {
                print_info("Aborted. Local changes kept.");
                return Ok(());
            }
        }
    }

    // Safe git pull if working tree is clean
    print_step("Pulling from remote");
    let mut pull_cmd = Command::new("git");
    pull_cmd.arg("-C").arg(&config_dir).arg("pull");
    run_interactive(&mut pull_cmd).context("git pull failed")?;
    print_success("Config synced");
    Ok(())
}
