// OrbitOS — Interactive package runner and launcher

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use anyhow::{anyhow, bail, Context, Result};
use colored::Colorize;
use serde::Deserialize;

use crate::appimages;
use crate::flakes;
use crate::util::{print_err, run_interactive, with_loading};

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

fn has_cmd(name: &str) -> bool {
    Command::new("which").arg(name).output().map(|o| o.status.success()).unwrap_or(false)
}

fn is_installed(pkg_name: &str, main_prog: Option<&str>) -> bool {
    if let Some(prog) = main_prog {
        if has_cmd(prog) {
            return true;
        }
    }
    has_cmd(pkg_name)
}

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
        .args(["--quiet", "search", "nixpkgs", query, "--json"])
        .output()
        .context("could not run nix search")?;

    if !nix_out.status.success() {
        bail!("package search failed");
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
//            ENTRY / SOURCE MODEL         #
//=========================================#

#[derive(Debug, Clone)]
enum Source {
    Nixpkg {
        attr: String,
        version: Option<String>,
        main_prog: String,
        installed: bool,
        description: Option<String>,
    },
    Flake {
        flake_ref: String,
        name: String,
        description: Option<String>,
        stars: u64,
        owned: bool,
        alias: bool,
    },
    AppImage {
        name: String,
        description: Option<String>,
        repo: Option<String>,
        link: Option<String>,
    },
}

impl Source {
    fn kind_name(&self) -> &'static str {
        match self {
            Source::Nixpkg { .. } => "nixpkgs",
            Source::Flake { .. } => "flake",
            Source::AppImage { .. } => "appimage",
        }
    }

    fn priority(&self) -> u8 {
        match self {
            Source::Nixpkg { .. } => 0,
            Source::Flake { .. } => 1,
            Source::AppImage { .. } => 2,
        }
    }

    fn is_installed(&self) -> bool {
        match self {
            Source::Nixpkg { installed, .. } => *installed,
            Source::Flake { .. } => false,
            Source::AppImage { name, .. } => appimages::cached_path(name).is_some(),
        }
    }
}

#[derive(Debug, Clone)]
struct Entry {
    display: String,
    description: Option<String>,
    sources: Vec<Source>,
}

/// Error from fetching or building a source. The next source is tried on this error only.
#[derive(Debug)]
struct SourceFailed(String);

impl fmt::Display for SourceFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for SourceFailed {}

fn norm_key(name: &str) -> String {
    name.trim().to_lowercase()
}

fn entry_has_installed(e: &Entry) -> bool {
    e.sources.iter().any(|s| s.is_installed())
}

fn merge_source(entries: &mut Vec<Entry>, index: &mut HashMap<String, usize>, key: String, display: String, desc: Option<String>, source: Source) {
    if let Some(&i) = index.get(&key) {
        let e = &mut entries[i];
        if e.description.is_none() {
            e.description = desc;
        }
        // One nixpkgs source per app: the best-ranked attr wins.
        let both_nixpkgs = matches!(source, Source::Nixpkg { .. })
            && e.sources.iter().any(|s| matches!(s, Source::Nixpkg { .. }));
        let dominated = both_nixpkgs || e.sources.iter().any(|s| same_source(s, &source));
        if !dominated {
            e.sources.push(source);
            e.sources.sort_by_key(|s| s.priority());
        }
    } else {
        let i = entries.len();
        index.insert(key, i);
        entries.push(Entry { display, description: desc, sources: vec![source] });
    }
}

fn same_source(a: &Source, b: &Source) -> bool {
    match (a, b) {
        (Source::Nixpkg { attr: a1, .. }, Source::Nixpkg { attr: b1, .. }) => a1 == b1,
        (Source::Flake { flake_ref: a1, .. }, Source::Flake { flake_ref: b1, .. }) => a1.eq_ignore_ascii_case(b1),
        (Source::AppImage { name: a1, repo: ra, .. }, Source::AppImage { name: b1, repo: rb, .. }) => {
            a1.eq_ignore_ascii_case(b1) || (ra.is_some() && ra == rb)
        }
        _ => false,
    }
}

fn flake_display_name(hit: &flakes::FlakeHit) -> String {
    // use repo basename for grouping, keep full name for display
    hit.name.split('/').last().unwrap_or(&hit.name).to_string()
}

fn collect_entries(query: &str, include_appimages: bool) -> Vec<Entry> {
    let (q1, q2) = (query.to_string(), query.to_string());

    let gh = std::thread::spawn(move || flakes::find(&q1));
    let app = include_appimages.then(|| std::thread::spawn(move || appimages::find(&q2)));
    let nix_results = query_packages(query).unwrap_or_default();
    let flake_results = gh.join().unwrap_or_default();
    let app_results = app.and_then(|h| h.join().ok()).unwrap_or_default();

    let mut entries: Vec<Entry> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();

    // 1. aliases / owned flakes first
    let (top_flakes, rest_flakes): (Vec<_>, Vec<_>) = flake_results.into_iter().partition(|h| h.alias || h.owned);
    for hit in top_flakes {
        let display = flake_display_name(&hit);
        let key = norm_key(&display);
        let desc = hit.description.clone();
        merge_source(&mut entries, &mut index, key, display, desc, Source::Flake {
            flake_ref: hit.flake_ref,
            name: hit.name,
            description: hit.description,
            stars: hit.stars,
            owned: hit.owned,
            alias: hit.alias,
        });
    }

    // 2. nixpkgs
    for pkg in nix_results {
        let attr = pkg.package_attr_name.clone().unwrap_or_else(|| "unknown".to_string());
        let pname = pkg.package_pname.clone().unwrap_or_else(|| attr.clone());
        let key = norm_key(&pname);
        let main_prog = pkg.package_mainProgram.clone().unwrap_or_else(|| attr.clone());
        let installed = is_installed(&attr, pkg.package_mainProgram.as_deref());
        merge_source(&mut entries, &mut index, key, pname.clone(), pkg.package_description.clone(), Source::Nixpkg {
            attr,
            version: pkg.package_pversion,
            main_prog,
            installed,
            description: pkg.package_description,
        });
    }

    // 3. remaining flakes
    for hit in rest_flakes {
        let display = flake_display_name(&hit);
        let key = norm_key(&display);
        let desc = hit.description.clone();
        merge_source(&mut entries, &mut index, key, display, desc, Source::Flake {
            flake_ref: hit.flake_ref,
            name: hit.name,
            description: hit.description,
            stars: hit.stars,
            owned: hit.owned,
            alias: hit.alias,
        });
    }

    // 4. appimages
    for hit in app_results {
        let key = norm_key(&hit.name);
        let desc = hit.description.clone();
        merge_source(&mut entries, &mut index, key, hit.name.clone(), desc, Source::AppImage {
            name: hit.name,
            description: hit.description,
            repo: hit.repo,
            link: hit.link,
        });
    }

    entries
}

fn prompt_line(msg: &str) -> Option<String> {
    print!("{} ", msg.bold());
    let _ = io::stdout().flush();
    let mut input = String::new();
    if io::stdin().read_line(&mut input).is_err() || input.trim().is_empty() {
        return None;
    }
    Some(input.trim().to_string())
}

fn print_entries(entries: &[Entry]) {
    println!();
    for (i, e) in entries.iter().enumerate().rev() {
        let num = format!("{:>3}", i + 1).bold().green();

        let mut kinds: Vec<&str> = Vec::new();
        let mut version = String::new();
        let mut tag = String::new();
        for s in &e.sources {
            let kind = match s {
                Source::Nixpkg { version: v, .. } => {
                    if version.is_empty() {
                        if let Some(v) = v.as_deref().filter(|v| !v.is_empty()) {
                            version = format!(" {}", format!("({})", v).yellow());
                        }
                    }
                    "nixpkgs"
                }
                Source::Flake { owned, alias, .. } => {
                    if *alias {
                        tag = format!(" {}", "alias".magenta());
                    } else if *owned && tag.is_empty() {
                        tag = format!(" {}", "yours".blue());
                    }
                    "flake"
                }
                Source::AppImage { .. } => "appimage",
            };
            if !kinds.contains(&kind) {
                kinds.push(kind);
            }
        }

        let installed = if entry_has_installed(e) { format!("  {}", "installed".green()) } else { String::new() };
        println!(
            "{} {}{} {}{}{}",
            num,
            e.display.bold(),
            version,
            format!("<{}>", kinds.join(", ")).cyan(),
            tag,
            installed
        );
        if let Some(desc) = e.description.as_deref().map(str::trim).filter(|d| !d.is_empty()) {
            println!("      {}", desc.dimmed());
        }
    }
    println!();
}

//=========================================#
//            BUILD / LAUNCH               #
//=========================================#

fn ordered_sources(e: &Entry) -> Vec<Source> {
    let mut sources = e.sources.clone();
    sources.sort_by_key(|s| {
        let installed_boost: u8 = if s.is_installed() { 0 } else { 1 };
        (installed_boost, s.priority())
    });
    sources
}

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

fn last_error_line(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let lines: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    lines
        .iter()
        .find(|l| l.starts_with("error"))
        .or(lines.last())
        .map(|l| l.trim_start_matches("error:").trim().to_string())
        .unwrap_or_else(|| "build failed".to_string())
}

/// Build the given installables quietly, showing only a loading bar.
fn build_targets(label: &str, targets: Vec<String>) -> Result<()> {
    let result = with_loading(&format!("Installing {}", label), move || -> Result<(), String> {
        for target in &targets {
            let out = Command::new("nix")
                .args(["--quiet", "build", "--no-link"])
                .arg(target)
                .output()
                .map_err(|e| format!("could not run nix: {}", e))?;
            if !out.status.success() {
                return Err(last_error_line(&out.stderr));
            }
        }
        Ok(())
    });
    result.map_err(|msg| anyhow::Error::new(SourceFailed(msg)))
}

fn resolve_flake(flake_ref: &str) -> Result<Option<String>> {
    if flake_ref.contains('#') {
        return Ok(Some(flake_ref.to_string()));
    }
    let fr = flake_ref.to_string();
    let (has_default, names) = with_loading("Inspecting flake", move || flakes::flake_packages(&fr));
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
    let Some(input) = prompt_line("Select (e.g. 1):") else {
        return Ok(None);
    };
    match parse_selection(&input, names.len()).first() {
        Some(&i) => Ok(Some(format!("{}#{}", flake_ref, names[i]))),
        None => {
            print_err("invalid selection.");
            Ok(None)
        }
    }
}

fn nix_quiet() -> Command {
    let mut cmd = Command::new("nix");
    cmd.arg("--quiet");
    cmd
}

fn hint_shell() {
    println!("{}", "Type 'exit' or press Ctrl+D to leave.".dimmed());
}

fn launch_nixpkg(target: &str, prog: &str, is_gui: bool) -> Result<()> {
    let mut cmd = nix_quiet();
    cmd.arg("shell").arg(target);
    if is_gui {
        cmd.arg("--command").arg(prog);
    } else {
        hint_shell();
    }
    run_interactive(&mut cmd)
}

fn launch_flake(flake_ref: &str, is_gui: bool) -> Result<()> {
    let mut cmd = nix_quiet();
    if is_gui {
        cmd.args(["run", flake_ref]);
    } else {
        hint_shell();
        cmd.args(["shell", flake_ref]);
    }
    run_interactive(&mut cmd)
}

fn launch_mixed(targets: &[String], prog: Option<&str>, is_gui: bool) -> Result<()> {
    let mut cmd = nix_quiet();
    cmd.arg("shell").args(targets);
    match (is_gui, prog) {
        (true, Some(p)) => {
            cmd.arg("--command").arg(p);
        }
        (true, None) => {}
        (false, _) => hint_shell(),
    }
    run_interactive(&mut cmd)
}

/// Command that runs an AppImage file, using appimage-run (FUSE-less on NixOS).
fn appimage_runner() -> Result<Command> {
    if has_cmd("appimage-run") {
        return Ok(Command::new("appimage-run"));
    }
    build_targets("appimage-run", vec!["nixpkgs#appimage-run".to_string()])?;
    let mut cmd = nix_quiet();
    cmd.args(["run", "nixpkgs#appimage-run", "--"]);
    Ok(cmd)
}

fn run_appimage_file(path: &Path, is_gui: bool) -> Result<()> {
    if !is_gui {
        bail!("AppImages only run with 'orbit run'.");
    }
    let mut cmd = appimage_runner()?;
    cmd.arg(path);
    run_interactive(&mut cmd)
}

fn fetch_appimage(hit: &appimages::AppImageHit) -> Result<PathBuf> {
    if let Some(path) = appimages::cached_path(&hit.name) {
        return Ok(path);
    }
    let h = hit.clone();
    let result = with_loading(&format!("Downloading {}", hit.name), move || appimages::fetch(&h));
    result.map_err(|msg| anyhow::Error::new(SourceFailed(msg)))
}

/// Build (if needed) and launch one source.
fn run_source(source: &Source, is_gui: bool) -> Result<()> {
    match source {
        Source::Nixpkg { attr, main_prog, .. } => {
            let target = format!("nixpkgs#{}", attr);
            build_targets(attr, vec![target.clone()])?;
            launch_nixpkg(&target, main_prog, is_gui)
        }
        Source::Flake { flake_ref, .. } => {
            let Some(resolved) = resolve_flake(flake_ref)? else {
                return Ok(());
            };
            build_targets(&flake_prog_name(&resolved), vec![resolved.clone()])?;
            launch_flake(&resolved, is_gui)
        }
        Source::AppImage { name, description, repo, link } => {
            let hit = appimages::AppImageHit {
                name: name.clone(),
                description: description.clone(),
                repo: repo.clone(),
                link: link.clone(),
            };
            let path = fetch_appimage(&hit)?;
            run_appimage_file(&path, is_gui)
        }
    }
}

fn try_launch_entry(entry: &Entry, is_gui: bool) -> Result<()> {
    let mut last_err: Option<anyhow::Error> = None;
    for source in ordered_sources(entry) {
        if !is_gui && matches!(source, Source::AppImage { .. }) {
            continue;
        }
        match run_source(&source, is_gui) {
            Ok(()) => return Ok(()),
            Err(e) if e.downcast_ref::<SourceFailed>().is_some() => last_err = Some(e),
            Err(e) => return Err(e),
        }
    }
    Err(match last_err {
        Some(e) => anyhow!("could not install '{}': {}", entry.display, e),
        None => anyhow!("no usable source for '{}' in this mode", entry.display),
    })
}

fn try_launch_multi(entries: &[Entry], is_gui: bool) -> Result<()> {
    let mut nix_targets: Vec<String> = Vec::new();
    let mut names: Vec<String> = Vec::new();
    let mut appimage_hits: Vec<appimages::AppImageHit> = Vec::new();
    let mut gui_prog: Option<String> = None;

    for e in entries {
        let mut picked = false;
        for source in ordered_sources(e) {
            if !is_gui && matches!(source, Source::AppImage { .. }) {
                continue;
            }
            match &source {
                Source::Nixpkg { attr, main_prog, .. } => {
                    gui_prog.get_or_insert_with(|| main_prog.clone());
                    nix_targets.push(format!("nixpkgs#{}", attr));
                    names.push(attr.clone());
                }
                Source::Flake { flake_ref, .. } => {
                    let Some(resolved) = resolve_flake(flake_ref)? else {
                        return Ok(());
                    };
                    gui_prog.get_or_insert_with(|| flake_prog_name(&resolved));
                    names.push(flake_prog_name(&resolved));
                    nix_targets.push(resolved);
                }
                Source::AppImage { name, description, repo, link } => {
                    appimage_hits.push(appimages::AppImageHit {
                        name: name.clone(),
                        description: description.clone(),
                        repo: repo.clone(),
                        link: link.clone(),
                    });
                }
            }
            picked = true;
            break;
        }
        if !picked {
            bail!("no usable source for '{}' in this mode", e.display);
        }
    }

    if !nix_targets.is_empty() {
        build_targets(&names.join(", "), nix_targets.clone())?;
        launch_mixed(&nix_targets, gui_prog.as_deref(), is_gui)?;
    }
    for hit in &appimage_hits {
        let path = fetch_appimage(hit)?;
        run_appimage_file(&path, is_gui)?;
    }
    Ok(())
}

//=========================================#
//            RUN HANDLER                  #
//=========================================#

/// A local AppImage path given as the query (e.g. `./app.appimage`).
fn is_appimage_path(query: &str) -> bool {
    query.to_lowercase().ends_with(".appimage")
}

fn run_query(query: &str, is_gui: bool) -> Result<()> {
    // 0. A downloaded AppImage on disk.
    if is_appimage_path(query) {
        if !is_gui {
            bail!("AppImages only run with 'orbit run'.");
        }
        let path = Path::new(query)
            .canonicalize()
            .with_context(|| format!("no such file: {}", query))?;
        return run_appimage_file(&path, is_gui);
    }

    // 1. Explicit flake refs and exact aliases skip searching entirely.
    if let Some(flake_ref) = flakes::explicit_ref(query).or_else(|| flakes::exact_alias(query)) {
        let Some(flake_ref) = resolve_flake(&flake_ref)? else { return Ok(()) };
        build_targets(&flake_prog_name(&flake_ref), vec![flake_ref.clone()])?;
        return launch_flake(&flake_ref, is_gui);
    }

    // 2. Search nixpkgs, GitHub flakes, and AppImages side by side.
    let q = query.to_string();
    let entries = with_loading(&format!("Searching for '{}'", query), move || {
        collect_entries(&q, is_gui)
    });

    if entries.is_empty() {
        print_err(&format!("no results for '{}'.", query));
        return Ok(());
    }

    print_entries(&entries);
    let Some(input) = prompt_line("Select (e.g. 1 3 5-7):") else {
        return Ok(());
    };
    let selected = parse_selection(&input, entries.len());
    if selected.is_empty() {
        print_err("nothing selected.");
        return Ok(());
    }

    let selected_entries: Vec<Entry> = selected.into_iter().map(|i| entries[i].clone()).collect();
    if selected_entries.len() == 1 {
        return try_launch_entry(&selected_entries[0], is_gui);
    }
    try_launch_multi(&selected_entries, is_gui)
}

pub fn handle_run(query: &str, is_gui: bool) -> Result<()> {
    match run_query(query, is_gui) {
        Ok(()) => Ok(()),
        Err(e) => {
            print_err(&format!("{:#}", e));
            std::process::exit(1);
        }
    }
}
