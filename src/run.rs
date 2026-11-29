// OrbitOS — Interactive yay-style imperative package runner and GUI launcher

use std::collections::HashSet;
use std::io::{self, Write};
use std::process::Command;
use anyhow::{bail, Context, Result};
use colored::Colorize;
use serde::Deserialize;

use crate::flakes;
use crate::util::{print_err, print_info, print_step, print_warn, run_interactive};

//=========================================#
//            PACKAGE SEARCH TYPES         #
//=========================================#

#[derive(Debug, Deserialize)]
struct SearchResponse {
    results: Option<Vec<SearchResult>>,
}

#[derive(Debug, Deserialize, Clone)]
struct SearchResult {
    package_attr_name: Option<String>,
    package_pname: Option<String>,
    package_pversion: Option<String>,
    package_description: Option<String>,
    package_mainProgram: Option<String>,
    package_programs: Option<Vec<String>>,
}

// Helper to check if a package or binary is already in PATH
fn is_installed(pkg_name: &str, main_prog: Option<&str>) -> bool {
    if let Some(prog) = main_prog {
        if Command::new("which").arg(prog).output().map(|o| o.status.success()).unwrap_or(false) {
            return true;
        }
    }
    Command::new("which").arg(pkg_name).output().map(|o| o.status.success()).unwrap_or(false)
}

// Query package candidates via nh search or nix search fallback
fn query_packages(query: &str) -> Result<Vec<SearchResult>> {
    // 1. Try nh search packages <query> --json --limit 20
    let nh_out = Command::new("nh")
        .arg("search")
        .arg("packages")
        .arg(query)
        .arg("--json")
        .arg("--limit")
        .arg("20")
        .output();

    if let Ok(out) = nh_out {
        if out.status.success() {
            if let Ok(parsed) = serde_json::from_slice::<SearchResponse>(&out.stdout) {
                if let Some(mut results) = parsed.results {
                    if !results.is_empty() {
                        // Prioritize exact matches to the top
                        results.sort_by(|a, b| {
                            let a_name = a.package_attr_name.as_deref().unwrap_or("");
                            let b_name = b.package_attr_name.as_deref().unwrap_or("");
                            let a_exact = a_name == query;
                            let b_exact = b_name == query;
                            b_exact.cmp(&a_exact)
                        });
                        return Ok(results);
                    }
                }
            }
        }
    }

    // 2. Fallback to nix search nixpkgs <query> --json
    let nix_out = Command::new("nix")
        .arg("search")
        .arg("nixpkgs")
        .arg(query)
        .arg("--json")
        .output()
        .context("Failed to search packages using nix")?;

    if !nix_out.status.success() {
        bail!("Failed to query package repositories.");
    }

    let val: serde_json::Value = serde_json::from_slice(&nix_out.stdout)?;
    let mut results = Vec::new();

    if let Some(obj) = val.as_object() {
        for (key, v) in obj {
            let attr = key.split('.').last().unwrap_or(key).to_string();
            let pname = v.get("pname").and_then(|s| s.as_str()).unwrap_or(&attr).to_string();
            let version = v.get("version").and_then(|s| s.as_str()).map(|s| s.to_string());
            let description = v.get("description").and_then(|s| s.as_str()).map(|s| s.to_string());

            results.push(SearchResult {
                package_attr_name: Some(attr),
                package_pname: Some(pname),
                package_pversion: version,
                package_description: description,
                package_mainProgram: None,
                package_programs: None,
            });
        }
    }

    Ok(results)
}

// Parse selection inputs such as "1", "1 2 3", "1-3, 5"
fn parse_selection(input: &str, max_len: usize) -> Vec<usize> {
    let mut selected_indices = HashSet::new();
    let cleaned = input.replace(',', " ");
    for token in cleaned.split_whitespace() {
        if token.contains('-') {
            let parts: Vec<&str> = token.split('-').collect();
            if parts.len() == 2 {
                if let (Ok(start), Ok(end)) = (parts[0].parse::<usize>(), parts[1].parse::<usize>()) {
                    let (min_idx, max_idx) = if start <= end { (start, end) } else { (end, start) };
                    for idx in min_idx..=max_idx {
                        if idx >= 1 && idx <= max_len {
                            selected_indices.insert(idx - 1);
                        }
                    }
                }
            }
        } else if let Ok(idx) = token.parse::<usize>() {
            if idx >= 1 && idx <= max_len {
                selected_indices.insert(idx - 1);
            }
        }
    }
    let mut list: Vec<usize> = selected_indices.into_iter().collect();
    list.sort();
    list
}

//=========================================#
//            RUN HANDLER                  #
//=========================================#

/// One selectable entry: a nixpkgs attribute or a flake ref.
enum Candidate {
    Nixpkgs(SearchResult),
    Flake(flakes::FlakeHit),
}

/// What the user ended up choosing, ready to hand to nix.
enum Choice {
    Nixpkgs { attr: String, main_prog: String },
    Flake { flake_ref: String, main_prog: String },
}

fn prompt_line(msg: &str) -> Option<String> {
    print!("{}{} {} ", "[🗣? 🚀]".bold(), "⤷".bold(), msg.bold().cyan());
    let _ = io::stdout().flush();
    let mut input = String::new();
    if io::stdin().read_line(&mut input).is_err() || input.trim().is_empty() {
        return None;
    }
    Some(input.trim().to_string())
}

/// For a flake without `#pkg`: use its default, or let the user pick a package.
fn resolve_flake(flake_ref: &str) -> Result<Option<String>> {
    if flake_ref.contains('#') {
        return Ok(Some(flake_ref.to_string()));
    }
    print_step(&format!("Inspecting flake {}...", flake_ref.cyan()));
    let (has_default, names) = flakes::flake_packages(flake_ref);
    if has_default || names.is_empty() {
        return Ok(Some(flake_ref.to_string()));
    }
    if names.len() == 1 {
        return Ok(Some(format!("{}#{}", flake_ref, names[0])));
    }
    println!();
    for (i, n) in names.iter().enumerate().rev() {
        println!("{:>3} {}", (i + 1).to_string().bold().green(), n.bold().white());
    }
    println!();
    let Some(input) = prompt_line("Flake has several packages. Enter n° to use:") else {
        print_info("No selection made. Aborted.");
        return Ok(None);
    };
    match parse_selection(&input, names.len()).first() {
        Some(&i) => Ok(Some(format!("{}#{}", flake_ref, names[i]))),
        None => {
            print_err("Invalid selection. Aborted.");
            Ok(None)
        }
    }
}

/// Best guess at the binary name of a flake ref: `#pkg`, else the repo name.
fn flake_prog_name(flake_ref: &str) -> String {
    if let Some((_, pkg)) = flake_ref.split_once('#') {
        return pkg.rsplit('.').next().unwrap_or(pkg).to_string();
    }
    flake_ref
        .trim_end_matches('/')
        .rsplit(|c| c == '/' || c == ':')
        .next()
        .unwrap_or(flake_ref)
        .to_string()
}

fn print_candidates(cands: &[Candidate]) {
    println!();
    // yay-style: best match (n° 1) sits at the bottom, right above the prompt.
    for (i, c) in cands.iter().enumerate().rev() {
        let num = (i + 1).to_string().bold().green();
        match c {
            Candidate::Nixpkgs(pkg) => {
                let attr_name = pkg.package_attr_name.as_deref().unwrap_or("unknown");
                let version = pkg.package_pversion.as_deref().unwrap_or("");
                let installed = is_installed(attr_name, pkg.package_mainProgram.as_deref());
                let badge = if installed { format!(" [{}]", "installed".bold().green()) } else { String::new() };
                let ver = if version.is_empty() { String::new() } else { format!(" ({})", version.yellow()) };
                println!("{:>3} {} <{}>{}{}", num, attr_name.bold().white(), "nixpkgs".cyan(), ver, badge);
                if let Some(desc) = pkg.package_description.as_deref().map(str::trim).filter(|d| !d.is_empty()) {
                    println!("    {} {}", "⤷".cyan(), desc.dimmed());
                }
            }
            Candidate::Flake(hit) => {
                let src = if hit.alias { "alias".magenta() } else { "github".magenta() };
                let stars = if hit.stars > 0 { format!(" ★{}", hit.stars).yellow().to_string() } else { String::new() };
                let mine = if hit.owned { format!(" [{}]", "yours".bold().blue()) } else { String::new() };
                println!("{:>3} {} <{}>{}{}", num, hit.name.bold().white(), src, stars, mine);
                let desc = hit.description.clone().unwrap_or_else(|| hit.flake_ref.clone());
                if !desc.trim().is_empty() {
                    println!("    {} {}", "⤷".cyan(), desc.trim().dimmed());
                }
            }
        }
    }
    println!();
}

fn launch(choices: &[Choice], is_gui: bool) -> Result<()> {
    let names: Vec<&str> = choices
        .iter()
        .map(|c| match c {
            Choice::Nixpkgs { attr, .. } => attr.as_str(),
            Choice::Flake { flake_ref, .. } => flake_ref.as_str(),
        })
        .collect();
    print_step(&format!("Preparing environment with package(s): {}...", names.join(", ").bold().green()));

    let all_nixpkgs = choices.iter().all(|c| matches!(c, Choice::Nixpkgs { .. }));
    let first_prog = match &choices[0] {
        Choice::Nixpkgs { main_prog, .. } | Choice::Flake { main_prog, .. } => main_prog.clone(),
    };

    // Single flake in GUI mode: `nix run` honours the flake's own apps/mainProgram.
    if is_gui && choices.len() == 1 {
        if let Choice::Flake { flake_ref, .. } = &choices[0] {
            print_step(&format!("Launching '{}'...", flake_ref.bold().green()));
            return run_interactive(Command::new("nix").arg("run").arg(flake_ref));
        }
    }

    let mut cmd = if all_nixpkgs {
        // Keep the original channel-based path for plain nixpkgs selections.
        let mut c = Command::new("nix-shell");
        c.arg("-p");
        for ch in choices {
            if let Choice::Nixpkgs { attr, .. } = ch {
                c.arg(attr);
            }
        }
        if is_gui {
            c.arg("--run").arg(&first_prog);
        }
        c
    } else {
        let mut c = Command::new("nix");
        c.arg("shell");
        for ch in choices {
            match ch {
                Choice::Nixpkgs { attr, .. } => c.arg(format!("nixpkgs#{}", attr)),
                Choice::Flake { flake_ref, .. } => c.arg(flake_ref),
            };
        }
        if is_gui {
            c.arg("--command").arg(&first_prog);
        }
        c
    };

    if is_gui {
        print_step(&format!("Launching GUI application '{}'...", first_prog.bold().green()));
    } else {
        print_step("Entering shell environment (type 'exit' or press Ctrl+D to return)...");
    }
    run_interactive(&mut cmd)
}

// Interactive search, selection, and launch runner
pub fn handle_run(query: &str, is_gui: bool) -> Result<()> {
    // 1. Explicit flake refs and exact aliases skip searching entirely.
    if let Some(flake_ref) = flakes::explicit_ref(query).or_else(|| flakes::exact_alias(query)) {
        let Some(flake_ref) = resolve_flake(&flake_ref)? else { return Ok(()) };
        let main_prog = flake_prog_name(&flake_ref);
        return launch(&[Choice::Flake { flake_ref, main_prog }], is_gui);
    }

    // 2. Search nixpkgs and GitHub flakes side by side.
    print_step(&format!("Searching nixpkgs and GitHub flakes for '{}'...", query.cyan()));
    let q = query.to_string();
    let gh = std::thread::spawn(move || flakes::find(&q));
    let nix_results = query_packages(query).unwrap_or_default();
    let flake_results = gh.join().unwrap_or_default();

    let mut cands: Vec<Candidate> = Vec::new();
    // Aliases and your own repos lead; then nixpkgs; then other GitHub flakes.
    let (top, rest): (Vec<_>, Vec<_>) = flake_results.into_iter().partition(|h| h.alias || h.owned);
    cands.extend(top.into_iter().map(Candidate::Flake));
    cands.extend(nix_results.into_iter().map(Candidate::Nixpkgs));
    cands.extend(rest.into_iter().map(Candidate::Flake));

    if cands.is_empty() {
        print_warn(&format!("No packages or flakes found matching '{}'.", query));
        return Ok(());
    }

    print_candidates(&cands);
    let Some(input) = prompt_line("Enter n° of package(s) to run (e.g. 1 2 3, 1-3, or ^C to abort):") else {
        print_info("No selection made. Aborted.");
        return Ok(());
    };
    let selected = parse_selection(&input, cands.len());
    if selected.is_empty() {
        print_err("Invalid selection. Aborted.");
        return Ok(());
    }

    let mut choices = Vec::new();
    for idx in selected {
        match &cands[idx] {
            Candidate::Nixpkgs(pkg) => {
                let attr = pkg.package_attr_name.clone().unwrap_or_else(|| "unknown".to_string());
                let main_prog = pkg.package_mainProgram.clone().unwrap_or_else(|| attr.clone());
                choices.push(Choice::Nixpkgs { attr, main_prog });
            }
            Candidate::Flake(hit) => {
                let Some(flake_ref) = resolve_flake(&hit.flake_ref)? else { return Ok(()) };
                let main_prog = flake_prog_name(&flake_ref);
                choices.push(Choice::Flake { flake_ref, main_prog });
            }
        }
    }
    launch(&choices, is_gui)
}
