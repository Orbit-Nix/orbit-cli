// OrbitOS — Animated 3D Celestial System Fetch
// Renders real-time procedural 3D orbit next to system specifications.

use std::fs;
use std::io::{stdout, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Result;
use ratatui::crossterm::{
    cursor::{Hide, Show},
    event::{self, Event, KeyEventKind},
    execute,
    terminal,
};

use crate::installer::orbit_sim::OrbitSimulation;

pub struct SystemSpecs {
    pub user: String,
    pub host: String,
    pub os: String,
    pub host_model: String,
    pub kernel: String,
    pub uptime: String,
    pub pkgs: String,
    pub shell: String,
    pub wm: String,
    pub cpu: String,
    pub gpu: String,
    pub memory: String,
}

impl SystemSpecs {
    pub fn collect() -> Self {
        let user = std::env::var("USER")
            .or_else(|_| std::env::var("USERNAME"))
            .unwrap_or_else(|_| "user".to_string());

        let host = fs::read_to_string("/etc/hostname")
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|_| "orbitos".to_string());

        // OS Pretty Name
        let mut os = "OrbitOS / NixOS".to_string();
        if let Ok(content) = fs::read_to_string("/etc/os-release") {
            for line in content.lines() {
                if let Some(val) = line.strip_prefix("PRETTY_NAME=") {
                    os = val.trim_matches('"').to_string();
                    break;
                }
            }
        }

        // Host hardware model
        let host_model = fs::read_to_string("/sys/devices/virtual/dmi/id/product_name")
            .or_else(|_| fs::read_to_string("/sys/class/dmi/id/product_name"))
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        let host_model = if host_model.is_empty() || host_model == "System Product Name" || host_model == "None" {
            "Standard PC".to_string()
        } else {
            host_model
        };

        // Kernel
        let kernel = fs::read_to_string("/proc/sys/kernel/osrelease")
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|_| "Linux".to_string());

        // Uptime
        let uptime = if let Ok(s) = fs::read_to_string("/proc/uptime") {
            let secs: f64 = s.split_whitespace().next().and_then(|v| v.parse().ok()).unwrap_or(0.0);
            let total_secs = secs as u64;
            let days = total_secs / 86400;
            let hours = (total_secs % 86400) / 3600;
            let mins = (total_secs % 3600) / 60;
            if days > 0 {
                format!("{}d {}h {}m", days, hours, mins)
            } else if hours > 0 {
                format!("{}h {}m", hours, mins)
            } else {
                format!("{}m", mins)
            }
        } else {
            "unknown".to_string()
        };

        // Packages count in /run/current-system/sw/bin
        let pkgs = if let Ok(entries) = fs::read_dir("/run/current-system/sw/bin") {
            format!("{}", entries.count())
        } else {
            "nix".to_string()
        };

        // Shell
        // Prefer the shell that actually launched us (parent process); $SHELL is
        // only the login shell and is wrong when fish is started by the terminal.
        let parent_shell = fs::read_to_string("/proc/self/stat")
            .ok()
            .and_then(|st| st.rsplit(')').next().and_then(|r| r.split_whitespace().nth(1)).map(str::to_string))
            .and_then(|ppid| fs::read_to_string(format!("/proc/{}/comm", ppid)).ok())
            .map(|c| c.trim().trim_start_matches('-').to_string())
            .filter(|c| matches!(c.as_str(), "fish" | "bash" | "zsh" | "nu" | "sh" | "dash" | "ksh" | "elvish" | "xonsh" | "tcsh"));
        let shell = parent_shell.unwrap_or_else(|| {
            std::env::var("SHELL")
                .map(|p| Path::new(&p).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or(p))
                .unwrap_or_else(|_| "fish".to_string())
        });

        // WM / Desktop
        let wm = if std::env::var("HYPRLAND_INSTANCE_SIGNATURE").is_ok() {
            "Hyprland (Wayland)".to_string()
        } else if let Ok(desk) = std::env::var("XDG_CURRENT_DESKTOP") {
            desk
        } else {
            "Wayland".to_string()
        };

        // CPU
        let mut cpu = "Processor".to_string();
        if let Ok(content) = fs::read_to_string("/proc/cpuinfo") {
            let mut model = String::new();
            let mut count = 0;
            for line in content.lines() {
                if line.starts_with("model name") && model.is_empty() {
                    if let Some(name) = line.split(':').nth(1) {
                        model = name.trim().to_string();
                    }
                }
                if line.starts_with("processor") {
                    count += 1;
                }
            }
            if !model.is_empty() {
                let clean_model = model
                    .replace("(R)", "")
                    .replace("(TM)", "")
                    .replace("CPU ", "")
                    .trim()
                    .to_string();
                cpu = if count > 0 {
                    format!("{} ({})", clean_model, count)
                } else {
                    clean_model
                };
            }
        }

        // GPU
        let mut gpu = String::new();
        if let Ok(output) = std::process::Command::new("lspci").output() {
            let text = String::from_utf8_lossy(&output.stdout);
            let mut gpus = Vec::new();
            for line in text.lines() {
                if line.contains("VGA compatible controller") || line.contains("3D controller") {
                    if let Some(idx) = line.find(": ") {
                        let name = &line[idx + 2..];
                        let short_name = if let Some(bracket_idx) = name.find('[') {
                            if let Some(close_idx) = name.find(']') {
                                &name[bracket_idx + 1..close_idx]
                            } else {
                                name
                            }
                        } else {
                            name
                        };
                        gpus.push(short_name.trim().to_string());
                    }
                }
            }
            if !gpus.is_empty() {
                gpu = gpus.join(" / ");
            }
        }
        if gpu.is_empty() {
            gpu = "Integrated Graphics".to_string();
        }

        // Memory
        let mut memory = String::new();
        if let Ok(content) = fs::read_to_string("/proc/meminfo") {
            let mut total_kb: u64 = 0;
            let mut avail_kb: u64 = 0;
            for line in content.lines() {
                if line.starts_with("MemTotal:") {
                    total_kb = line.split_whitespace().nth(1).and_then(|v| v.parse().ok()).unwrap_or(0);
                } else if line.starts_with("MemAvailable:") {
                    avail_kb = line.split_whitespace().nth(1).and_then(|v| v.parse().ok()).unwrap_or(0);
                }
            }
            if total_kb > 0 {
                let used_kb = total_kb.saturating_sub(avail_kb);
                let used_gib = used_kb as f64 / 1048576.0;
                let total_gib = total_kb as f64 / 1048576.0;
                let pct = (used_kb as f64 / total_kb as f64 * 100.0) as u32;
                memory = format!("{:.1} GiB / {:.1} GiB ({}%)", used_gib, total_gib, pct);
            }
        }
        if memory.is_empty() {
            memory = "Available".to_string();
        }

        Self {
            user,
            host,
            os,
            host_model,
            kernel,
            uptime,
            pkgs,
            shell,
            wm,
            cpu,
            gpu,
            memory,
        }
    }

    pub fn to_lines(&self) -> Vec<String> {
        vec![
            format!("\x1b[1;36m{}\x1b[0m\x1b[1m@\x1b[0m\x1b[1;34m{}\x1b[0m", self.user, self.host),
            "\x1b[2;37m────────────────────────────────────────\x1b[0m".to_string(),
            format!("\x1b[1;36m  os     \x1b[0m {}", self.os),
            format!("\x1b[1;36m󰌢  host   \x1b[0m {}", self.host_model),
            format!("\x1b[1;36m  kernel \x1b[0m {}", self.kernel),
            format!("\x1b[1;36m󰅐  uptime \x1b[0m {}", self.uptime),
            format!("\x1b[1;36m󰏖  pkgs   \x1b[0m {} (nix)", self.pkgs),
            format!("\x1b[1;36m  shell  \x1b[0m {}", self.shell),
            format!("\x1b[1;36m  wm     \x1b[0m {}", self.wm),
            format!("\x1b[1;36m  cpu    \x1b[0m {}", self.cpu),
            format!("\x1b[1;36m󰢮  gpu    \x1b[0m {}", self.gpu),
            format!("\x1b[1;36m󰍛  memory \x1b[0m {}", self.memory),
            "\x1b[30m●  \x1b[31m●  \x1b[32m●  \x1b[33m●  \x1b[34m●  \x1b[35m●  \x1b[36m●  \x1b[37m●\x1b[0m".to_string(),
            "\x1b[90m●  \x1b[91m●  \x1b[92m●  \x1b[93m●  \x1b[94m●  \x1b[95m●  \x1b[96m●  \x1b[97m●\x1b[0m".to_string(),
        ]
    }
}

/// Truncate to `max` visible columns, leaving ANSI escape sequences intact.
fn visible_truncate(s: &str, max: usize) -> String {
    let mut out = String::with_capacity(s.len());
    let mut width = 0;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            out.push(c);
            for n in chars.by_ref() {
                out.push(n);
                if n.is_ascii_alphabetic() {
                    break;
                }
            }
            continue;
        }
        if width >= max {
            continue;
        }
        out.push(c);
        width += 1;
    }
    out.push_str("\x1b[0m");
    out
}

fn render_rows(frame: &[Vec<char>], info_lines: &[String], cols: usize, sim_w: usize) -> Vec<String> {
    // "  " + sim + "   " + info; keep every row strictly narrower than the
    // terminal so nothing wraps (wrapping breaks the cursor-up redraw).
    let info_max = cols.saturating_sub(sim_w + 5 + 1);
    frame
        .iter()
        .enumerate()
        .map(|(y, row_chars)| {
            let mut left = String::with_capacity(sim_w * 4);
            left.push_str("\x1b[36m");
            for &ch in row_chars {
                match ch {
                    '.' => left.push_str("\x1b[2;34m.\x1b[0m\x1b[36m"),
                    '[' | ']' | 'v' | '=' | '#' | '0' | 'O' | '@' | '8' | 'X' | 'H' | '%' => {
                        left.push_str("\x1b[1;37m");
                        left.push(ch);
                        left.push_str("\x1b[0m\x1b[36m");
                    }
                    _ => left.push(ch),
                }
            }
            left.push_str("\x1b[0m");
            let right = info_lines.get(y).map(|s| visible_truncate(s, info_max)).unwrap_or_default();
            format!("\r  {}   {}\x1b[K", left, right)
        })
        .collect()
}

/// A freshly opened window is often resized by the compositor (tiling) right
/// after the shell starts. Wait briefly for the size to settle.
fn wait_for_stable_size() -> (u16, u16) {
    let deadline = Instant::now() + Duration::from_millis(400);
    let mut last = terminal::size().unwrap_or((80, 24));
    let mut stable_since = Instant::now();
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
        let now = terminal::size().unwrap_or(last);
        if now != last {
            last = now;
            stable_since = Instant::now();
        } else if stable_since.elapsed() >= Duration::from_millis(100) {
            break;
        }
    }
    last
}

pub fn run_fetch(keep_looping: bool) -> Result<()> {
    let specs = SystemSpecs::collect();
    let info_lines = specs.to_lines();
    let sim = OrbitSimulation::new();
    let mut stdout = stdout();

    let interactive = std::io::IsTerminal::is_terminal(&std::io::stdout());
    let (cols, rows) = if interactive { wait_for_stable_size() } else { (100, 24) };
    // Some ptys report 0x0; treat that as a normal-size terminal.
    let cols = if cols == 0 { 100 } else { cols as usize };
    let sim_w: usize = if cols < 65 { 20 } else { 34 };
    let sim_h: usize = 14;

    // Animate only when we can do it safely: a real terminal tall enough that
    // the block never scrolls mid-redraw.
    let animate = interactive && (rows as usize) > sim_h + 1;
    let mut t: f64 = 0.0;

    if animate {
        let raw_enabled = terminal::enable_raw_mode().is_ok();
        let _ = execute!(stdout, Hide);

        // Reserve space (may scroll once, before any redraw happens).
        let _ = write!(stdout, "{}\x1b[{}A\r", "\r\n".repeat(sim_h), sim_h);
        let _ = stdout.flush();

        let start_time = Instant::now();
        let target_duration = Duration::from_millis(2200);
        let start_size = terminal::size().ok();

        loop {
            if event::poll(Duration::from_millis(0)).unwrap_or(false) {
                if let Ok(Event::Key(key)) = event::read() {
                    if key.kind == KeyEventKind::Press {
                        break;
                    }
                }
            }
            if !keep_looping && start_time.elapsed() >= target_duration {
                break;
            }
            // Resized mid-animation: relative cursor math is no longer valid.
            if terminal::size().ok() != start_size {
                break;
            }

            let frame = sim.render(sim_w, sim_h, t);
            let block = render_rows(&frame, &info_lines, cols, sim_w).join("\r\n");
            let _ = write!(stdout, "{}\r\x1b[{}A", block, sim_h - 1);
            let _ = stdout.flush();

            t += 0.06;
            std::thread::sleep(Duration::from_millis(33));
        }

        // Clear whatever the animation left so the final print is the only copy.
        let _ = write!(stdout, "\r\x1b[J");
        let _ = execute!(stdout, Show);
        if raw_enabled {
            let _ = terminal::disable_raw_mode();
        }
    }

    // Final static print, sized to the terminal as it is now.
    let cols = if interactive { terminal::size().ok().filter(|(c, _)| *c > 0).map(|(c, _)| c as usize).unwrap_or(cols) } else { cols };
    let sim_w: usize = if cols < 65 { 20 } else { 34 };
    let frame = sim.render(sim_w, sim_h, t);
    for row in render_rows(&frame, &info_lines, cols, sim_w) {
        let _ = write!(stdout, "{}\r\n", row);
    }
    let _ = writeln!(stdout);
    let _ = stdout.flush();
    Ok(())
}
