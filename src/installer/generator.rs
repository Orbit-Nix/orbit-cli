// OrbitOS — Declarative NixOS File and Module Generator

use std::fs;
use std::path::Path;
use anyhow::{Context, Result};
use crate::installer::types::{
    Account, AccountType, CpuType, DesktopShell, GpuType, HostConfig, HostType, RemoteDesktopRole,
};

pub fn write_account_files(repo_dir: &Path, account: &Account) -> Result<()> {
    let user_dir = repo_dir.join("users").join(&account.name);
    fs::create_dir_all(&user_dir)
        .with_context(|| format!("Failed to create user directory: {}", user_dir.display()))?;

    let file_path = user_dir.join("default.nix");

    let content = match account.account_type {
        AccountType::User => format!(
            r#"{{ pkgs, lib, ... }}:

{{
  users.users.{name} = {{
    isNormalUser = true;
    description = "{name}";

    uid = lib.mkDefault 1000;

    extraGroups = [
      "networkmanager"
      "wheel"
      "video"
      "audio"
      "storage"
    ];

    # A readable password so you can log in on the very first boot.
    # Replace it before this machine goes anywhere near a network:
    #   mkpasswd -m sha-512
    # then swap the line above for:
    #   hashedPassword = "<the hash it printed>";
    initialPassword = "nixos";

    # Your public key, so you can log in without typing a password.
    #   ssh-keygen -t ed25519
    #   cat ~/.ssh/id_ed25519.pub
    openssh.authorizedKeys.keys = [
      # "ssh-ed25519 AAAA... you@laptop"
    ];
  }};
}}
"#,
            name = account.name,
        ),
        AccountType::Restricted => format!(
            r#"{{ pkgs, lib, ... }}:

{{
  users.users.{name} = {{
    isNormalUser = true;
    description = "{desc}";
    extraGroups = [
      "networkmanager"
      "video"
      "audio"
    ];
    initialPassword = "nixos";
  }};
}}
"#,
            name = account.name,
            desc = account.description,
        ),
        AccountType::Anonymous => format!(
            r#"{{ config, pkgs, ... }}:

{{
  users.users.{name} = {{
    isNormalUser = true;
    description = "Incognito Session";
    extraGroups = [ "networkmanager" "video" "audio" ];
    hashedPassword = ""; # Passwordless login
  }};

  # Mount ~ strictly in RAM (gets wiped completely on logout/reboot)
  fileSystems."/home/{name}" = {{
    device = "tmpfs";
    fsType = "tmpfs";
    options = [
      "mode=0700"
      "size=4G"
    ];
  }};

  security.pam.services.{name} = {{
    text = ''
      session optional pam_exec.so type=close_session log=/tmp/incognito_cleanup.log ${{pkgs.util-linux}}/bin/umount -l /home/{name}
    '';
  }};
}}
"#,
            name = account.name,
        ),
    };

    fs::write(&file_path, content)
        .with_context(|| format!("Failed to write {}", file_path.display()))?;

    // Home Manager file for normal users (desktop hosts expect it).
    if matches!(account.account_type, AccountType::User) {
        let home_path = user_dir.join("home.nix");
        if !home_path.exists() {
            let home = r#"# Home Manager environment for the primary account.
{
  pkgs,
  inputs,
  osConfig,
  lib,
  ...
}:

{
  home.file."Pictures/Wallpapers" = {
    source = ../../modules/desktop/assets/Wallpapers;
    recursive = true;
  };

  home.packages = with pkgs; [
    whitesur-icon-theme
  ];

  xdg.configFile."gtk-3.0/settings.ini".force = lib.mkForce true;
  xdg.configFile."gtk-4.0/settings.ini".force = lib.mkForce true;

  gtk = {
    enable = true;
    iconTheme = {
      name = "WhiteSur";
      package = pkgs.whitesur-icon-theme;
    };
  };

  qt = {
    enable = true;
    platformTheme.name = "qt6ct";
    style.name = "";
  };

  imports = [
    ../../modules/desktop/shells
    ../../modules/desktop/app-configs.nix
  ];

  orbitos.desktop.shell = lib.mkDefault (osConfig.mySystem.desktop.shell or "end4-pC");

  orbitos = {
    enable = true;
    profile = "orbitos";
  };

  home.stateVersion = "24.05";
}
"#;
            fs::write(&home_path, home)
                .with_context(|| format!("Failed to write {}", home_path.display()))?;
        }
    }

    Ok(())
}

pub fn write_host_files(repo_dir: &Path, host: &HostConfig) -> Result<()> {
    let host_dir = repo_dir.join("hosts").join(&host.hostname);
    fs::create_dir_all(&host_dir)
        .with_context(|| format!("Failed to create host directory: {}", host_dir.display()))?;

    // 1. Create placeholder hardware-configuration.nix if not present
    let hw_file = host_dir.join("hardware-configuration.nix");
    if !hw_file.exists() {
        let hw_content = r#"{ config, lib, pkgs, modulesPath, ... }:

{
  imports = [ (modulesPath + "/installer/scan/not-detected.nix") ];
  boot.initrd.availableKernelModules = [ "nvme" "xhci_pci" "ahci" "usbhid" "usb_storage" "sd_mod" ];
  fileSystems."/" = {
    device = "/dev/disk/by-label/nixos";
    fsType = "ext4";
  };
  fileSystems."/boot" = {
    device = "/dev/disk/by-label/boot";
    fsType = "vfat";
  };
}
"#;
        let _ = fs::write(&hw_file, hw_content);
    }

    // 2. Build default.nix
    let default_file = host_dir.join("default.nix");

    let cpu_import = match host.cpu {
        CpuType::Amd => "../../modules/hardware/amd-cpu.nix",
        CpuType::Intel => "../../modules/hardware/intel-cpu.nix",
        CpuType::Universal => "../../modules/hardware/universal-cpu.nix",
    };

    let gpu_import = match host.gpu {
        GpuType::Amd => "../../modules/hardware/amd-gpu.nix",
        GpuType::NvidiaDesktop => "../../modules/hardware/nvidia-desktop.nix",
        GpuType::NvidiaHybrid => "../../modules/hardware/nvidia-hybrid.nix",
        GpuType::NvidiaLegacy => "../../modules/hardware/nvidia-legacy.nix",
        GpuType::IntelIntegrated => "../../modules/hardware/intel-integrated.nix",
        GpuType::IntelArc => "../../modules/hardware/intel-arc.nix",
        GpuType::Universal => "../../modules/hardware/universal-gpu.nix",
        GpuType::None => "",
    };

    let shell_name = if host.des_and_wms.contains(&"hyprland".to_string()) {
        match host.desktop_shell {
            Some(DesktopShell::End4Pc) => "\"end4-pC\"",
            Some(DesktopShell::Midnight) => "\"midnight\"",
            Some(DesktopShell::Dms) => "\"dms\"",
            Some(DesktopShell::IiVynx) => "\"ii-vynx\"",
            Some(DesktopShell::Noctalia) => "\"noctalia\"",
            _ => "\"none\"",
        }
    } else {
        "\"none\""
    };

    let mut imports = Vec::new();
    imports.push("./hardware-configuration.nix".to_string());
    imports.push("../../modules/hardware/default.nix".to_string());
    if host.zram {
        imports.push("../../modules/hardware/swap.nix".to_string());
    }
    imports.push(cpu_import.to_string());
    if !gpu_import.is_empty() {
        imports.push(gpu_import.to_string());
    }

    // Users
    for user in &host.assigned_users {
        imports.push(format!("../../users/{}", user));
    }

    // Core & modules
    imports.push("../../modules/core".to_string());
    if host.host_type != HostType::Server {
        imports.push("../../modules/desktop".to_string());
        imports.push("../../modules/desktop/apps.nix".to_string());
        imports.push("../../modules/desktop/gaming.nix".to_string());
    } else {
        imports.push("../../modules/roles/server.nix".to_string());
        imports.push("../../modules/services".to_string());
        imports.push("../../modules/services/docker.nix".to_string());
    }

    match host.remote_desktop {
        RemoteDesktopRole::SunshineHost => {
            imports.push("../../modules/desktop/remote-desktop/host.nix".to_string());
        }
        RemoteDesktopRole::MoonlightClient => {
            imports.push("../../modules/desktop/remote-desktop/client.nix".to_string());
        }
        RemoteDesktopRole::None => {}
    }

    if host.enable_syncthing {
        imports.push("../../modules/desktop/syncthing.nix".to_string());
    }
    if host.enable_tty {
        imports.push("../../modules/system/tty.nix".to_string());
    }

    // Format imports
    let imports_str = imports
        .iter()
        .map(|imp| format!("    {}", imp))
        .collect::<Vec<_>>()
        .join("\n");

    let browsers_nix = format_nix_list(&host.browsers);
    let fm_nix = format_nix_list(&host.file_managers);
    let ides_nix = format_nix_list(&host.ides);
    let ais_nix = format_nix_list(&host.ai_tools);

    let (gaming_launchers, gaming_minecraft, gaming_emulators, gaming_tools, gamemode_on) =
        split_gaming(&host.gaming);
    let launchers_nix = format_nix_list(&gaming_launchers);
    let minecraft_nix = format_nix_list(&gaming_minecraft);
    let emulators_nix = format_nix_list(&gaming_emulators);
    let tools_nix = format_nix_list(&gaming_tools);
    let gaming_enabled = !host.gaming.is_empty();
    let optimizations = host.gaming_optimizations || gamemode_on;
    let controllers = host.gaming_controllers;

    let desktop_block = if host.host_type != HostType::Server {
        format!(
            r#"
  mySystem.desktop.shell = {shell};

  mySystem.apps = {{
    enable = true;

    browsers = {browsers};

    fileManagers = {fm};

    ides = {ides};

    ais = {ais};

    messaging = {messaging};
    media = {media};
    sync = {sync};
  }};

  mySystem.gaming = {{
    enable = {gaming_enable};

    optimizations = {optimizations};
    controllers = {controllers};

    launchers = {launchers};

    minecraft = {minecraft};

    emulators = {emulators};

    tools = {tools};
  }};
"#,
            shell = shell_name,
            browsers = browsers_nix,
            fm = fm_nix,
            ides = ides_nix,
            ais = ais_nix,
            messaging = if host.messaging { "true" } else { "false" },
            media = if host.media { "true" } else { "false" },
            sync = if host.sync { "true" } else { "false" },
            gaming_enable = if gaming_enabled { "true" } else { "false" },
            optimizations = if optimizations { "true" } else { "false" },
            controllers = if controllers { "true" } else { "false" },
            launchers = launchers_nix,
            minecraft = minecraft_nix,
            emulators = emulators_nix,
            tools = tools_nix,
        )
    } else {
        String::new()
    };

    let syncthing_block = if host.enable_syncthing {
        let sync_user = host.assigned_users.first().cloned().unwrap_or_else(|| "user".to_string());
        format!("\n  mySystem.syncthing = {{\n    enable = true;\n    user = \"{sync_user}\";\n    # Set devices/folders in modules/desktop/syncthing.nix.\n  }};\n")
    } else {
        String::new()
    };

    let content = format!(
        r#"# OrbitOS Configuration for {hostname}
# Archetype: {archetype}

{{ pkgs, lib, ... }}:

{{
  imports = [
{imports}
  ];

  networking.hostName = "{hostname}";
  system.stateVersion = "24.05";
{desktop_block}{syncthing_block}}}
"#,
        hostname = host.hostname,
        archetype = host.host_type.short_name(),
        imports = imports_str,
        desktop_block = desktop_block,
        syncthing_block = syncthing_block,
    );

    fs::write(&default_file, content)
        .with_context(|| format!("Failed to write {}", default_file.display()))?;

    Ok(())
}

fn split_gaming(items: &[String]) -> (Vec<String>, Vec<String>, Vec<String>, Vec<String>, bool) {
    let mut launchers = Vec::new();
    let mut minecraft = Vec::new();
    let mut emulators = Vec::new();
    let mut tools = Vec::new();
    let mut gamemode = false;

    for item in items {
        match item.as_str() {
            "steam" | "heroic" | "lutris" | "bottles" | "itch" | "sober" | "roblox" => {
                launchers.push(item.clone())
            }
            "minecraft" | "prism" | "prismlauncher" | "lunar" | "bedrock" | "modrinth"
            | "atlauncher" | "gdlauncher" | "badlion" => minecraft.push(item.clone()),
            "pcsx2" | "rpcs3" | "ryujinx" | "dolphin" | "retroarch" | "ppsspp" => {
                emulators.push(item.clone())
            }
            "mangohud" | "dualsensectl" | "protonup-qt" | "protontricks" | "goverlay" => {
                tools.push(item.clone())
            }
            "gamemode" => {
                gamemode = true;
            }
            _ => {
                launchers.push(item.clone());
            }
        }
    }

    // de-dup while preserving order
    fn dedup(v: Vec<String>) -> Vec<String> {
        let mut out = Vec::new();
        for i in v {
            if !out.contains(&i) {
                out.push(i);
            }
        }
        out
    }

    (dedup(launchers), dedup(minecraft), dedup(emulators), dedup(tools), gamemode)
}

fn format_nix_list(items: &[String]) -> String {
    if items.is_empty() {
        "[]".to_string()
    } else {
        let inside = items
            .iter()
            .map(|i| format!("\"{}\"", i))
            .collect::<Vec<_>>()
            .join(" ");
        format!("[ {} ]", inside)
    }
}

/// Keep flake.nix and the CI build matrix in step with the generated hosts.
/// Best-effort and idempotent: missing files are skipped, existing entries
/// are replaced, missing hosts are appended.
pub fn sync_flake_and_workflow(
    repo_dir: &Path,
    accounts: &[Account],
    hosts: &[HostConfig],
) -> Result<()> {
    sync_flake_username(repo_dir, accounts)?;
    for host in hosts {
        sync_flake_host(repo_dir, host)?;
    }
    sync_workflow_hosts(repo_dir, hosts)?;
    Ok(())
}

fn sync_flake_username(repo_dir: &Path, accounts: &[Account]) -> Result<()> {
    let primary = accounts
        .iter()
        .find(|a| matches!(a.account_type, AccountType::User))
        .map(|a| a.name.clone());
    let Some(primary) = primary else { return Ok(()) };

    let flake_path = repo_dir.join("flake.nix");
    let Ok(content) = fs::read_to_string(&flake_path) else {
        return Ok(());
    };
    let marker = "username = \"";
    let Some(start) = content.find(marker) else {
        return Ok(());
    };
    let rest = &content[start + marker.len()..];
    let Some(end_off) = rest.find('"') else {
        return Ok(());
    };
    if &rest[..end_off] == primary {
        return Ok(());
    }
    let mut updated = String::with_capacity(content.len());
    updated.push_str(&content[..start + marker.len()]);
    updated.push_str(&primary);
    updated.push_str(&rest[end_off..]);
    fs::write(&flake_path, updated)
        .with_context(|| format!("Failed to write {}", flake_path.display()))
}

fn flake_host_line(host: &HostConfig) -> String {
    match host.host_type {
        HostType::Server => format!(
            "        {} = mkHost serverModules ./hosts/{};",
            host.hostname, host.hostname
        ),
        HostType::Portable => format!(
            "        {} = mkHost (guiModules ++ serverModules) ./hosts/{};",
            host.hostname, host.hostname
        ),
        _ => format!(
            "        {} = mkHost guiModules ./hosts/{};",
            host.hostname, host.hostname
        ),
    }
}

fn sync_flake_host(repo_dir: &Path, host: &HostConfig) -> Result<()> {
    let flake_path = repo_dir.join("flake.nix");
    let Ok(content) = fs::read_to_string(&flake_path) else {
        return Ok(());
    };
    let new_line = flake_host_line(host);
    let needle = format!("{} = mkHost", host.hostname);
    let mut lines: Vec<String> = content.lines().map(|l| l.to_string()).collect();
    for line in lines.iter_mut() {
        if line.contains(&needle) {
            *line = new_line.clone();
            let mut out = lines.join("\n");
            out.push('\n');
            return fs::write(&flake_path, out)
                .with_context(|| format!("Failed to write {}", flake_path.display()));
        }
    }
    let Some(start) = lines.iter().position(|l| l.contains("nixosConfigurations")) else {
        return Ok(());
    };
    let mut insert_at = None;
    for (i, line) in lines.iter().enumerate().skip(start + 1) {
        if line.trim() == "};" && i > start + 1 && lines[i - 1].trim().ends_with(';') {
            insert_at = Some(i);
            break;
        }
    }
    let Some(at) = insert_at else { return Ok(()) };
    lines.insert(at, new_line);
    let mut out = lines.join("\n");
    out.push('\n');
    fs::write(&flake_path, out).with_context(|| format!("Failed to write {}", flake_path.display()))
}

fn sync_workflow_hosts(repo_dir: &Path, hosts: &[HostConfig]) -> Result<()> {
    let wf_path = repo_dir.join(".github/workflows/build.yml");
    let Ok(content) = fs::read_to_string(&wf_path) else {
        return Ok(());
    };
    let Some(line_idx) = content.lines().position(|l| l.contains("host: [")) else {
        return Ok(());
    };
    let mut lines: Vec<String> = content.lines().map(|l| l.to_string()).collect();
    let line = lines[line_idx].clone();
    let Some(open) = line.find('[') else { return Ok(()) };
    let Some(close_off) = line[open..].find(']') else {
        return Ok(());
    };
    let close = open + close_off;
    let inner = &line[open + 1..close];
    let mut names: Vec<String> = inner
        .split(',')
        .map(|s| s.trim().trim_matches('"').to_string())
        .filter(|s| !s.is_empty())
        .collect();
    for host in hosts {
        if !names.iter().any(|n| n == &host.hostname) {
            names.push(host.hostname.clone());
        }
    }
    let joined = names.join(", ");
    lines[line_idx] = format!("{}[ {} ]{}", &line[..open], joined, &line[close + 1..]);
    let mut out = lines.join("\n");
    out.push('\n');
    fs::write(&wf_path, out).with_context(|| format!("Failed to write {}", wf_path.display()))
}
