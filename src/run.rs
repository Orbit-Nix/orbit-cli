// OrbitOS — Interactive package runner and launcher

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};
use anyhow::{anyhow, bail, Context, Result};
use colored::Colorize;
use serde::{Deserialize, Serialize};

use crate::appimages;
use crate::deb;
use crate::flakes;
use crate::util::{print_err, run_interactive, with_loading};

/// Simple URL encoding for cache keys.
fn urlencode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{:02X}", b),
        })
        .collect()
}

//=========================================#
//            PACKAGE SEARCH TYPES         #
//=========================================#

#[derive(Debug, Deserialize)]
struct SearchResponse {
    results: Option<Vec<SearchResult>>,
}

#[derive(Debug, Deserialize, Clone, Serialize)]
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

/// Cache for nixpkgs search results.
fn nixpkgs_cache_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .map(|d| d.join("orbit").join("nixpkgs-search"))
}

fn cache_nixpkgs(query: &str, results: &[SearchResult]) {
    let Some(dir) = nixpkgs_cache_dir() else { return };
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    let path = dir.join(format!("{}.json", urlencode(&query.to_lowercase())));
    if let Ok(bytes) = serde_json::to_vec(results) {
        let _ = fs::write(path, bytes);
    }
}

fn load_nixpkgs_cache(query: &str) -> Option<Vec<SearchResult>> {
    let path = nixpkgs_cache_dir()?.join(format!("{}.json", urlencode(&query.to_lowercase())));
    let meta = fs::metadata(&path).ok()?;
    let age = SystemTime::now().duration_since(meta.modified().ok()?).ok()?;
    if age > Duration::from_secs(24 * 3600) {
        return None;
    }
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

fn query_packages(query: &str) -> Result<Vec<SearchResult>> {
    // Try cache first (stale-while-revalidate would be better but keep simple for now)
    if let Some(cached) = load_nixpkgs_cache(query) {
        if !cached.is_empty() {
            return Ok(cached);
        }
    }

    let variants = query_variants(query);
    let mut all_results = Vec::new();
    let mut seen_attrs = std::collections::HashSet::new();

    for variant in variants {
        // 1. Try nh search packages <variant> --json --limit 30
        let nh_out = Command::new("nh")
            .arg("search")
            .arg("packages")
            .arg(&variant)
            .arg("--json")
            .arg("--limit")
            .arg("30")
            .output();

        if let Ok(out) = nh_out {
            if out.status.success() {
                if let Ok(parsed) = serde_json::from_slice::<SearchResponse>(&out.stdout) {
                    if let Some(mut results) = parsed.results {
                        for r in results {
                            if let Some(attr) = &r.package_attr_name {
                                if seen_attrs.insert(attr.clone()) {
                                    all_results.push(r);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    if !all_results.is_empty() {
        // Sort: exact attr match > exact pname match > prefix > rest
        all_results.sort_by(|a, b| {
            let a_attr = a.package_attr_name.as_deref().unwrap_or("");
            let b_attr = b.package_attr_name.as_deref().unwrap_or("");
            let a_pname = a.package_pname.as_deref().unwrap_or("");
            let b_pname = b.package_pname.as_deref().unwrap_or("");
            let a_exact_attr = a_attr == query;
            let b_exact_attr = b_attr == query;
            let a_exact_pname = a_pname == query;
            let b_exact_pname = b_pname == query;
            let a_prefix = a_attr.starts_with(query) || a_pname.starts_with(query);
            let b_prefix = b_attr.starts_with(query) || b_pname.starts_with(query);
            (
                !a_exact_attr,
                !a_exact_pname,
                !a_prefix,
                a_attr.len(),
            ).cmp(&(
                !b_exact_attr,
                !b_exact_pname,
                !b_prefix,
                b_attr.len(),
            ))
        });
        cache_nixpkgs(query, &all_results);
        return Ok(all_results);
    }

    // 2. Fallback to nix search nixpkgs <query> --json (only first variant to avoid too many calls)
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

    cache_nixpkgs(query, &results);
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
    Deb {
        name: String,
        description: Option<String>,
        repo: String,
        asset_name: String,
        download_url: String,
    },
}

impl Source {
    fn kind_name(&self) -> &'static str {
        match self {
            Source::Nixpkg { .. } => "nixpkgs",
            Source::Flake { .. } => "flake",
            Source::AppImage { .. } => "appimage",
            Source::Deb { .. } => "deb",
        }
    }

    fn priority(&self) -> u8 {
        match self {
            Source::Nixpkg { .. } => 0,
            Source::Flake { .. } => 1,
            Source::AppImage { .. } => 2,
            Source::Deb { .. } => 3,
        }
    }

    fn is_installed(&self) -> bool {
        match self {
            Source::Nixpkg { installed, .. } => *installed,
            Source::Flake { .. } => false,
            Source::AppImage { name, .. } => appimages::cached_path(name).is_some(),
            Source::Deb { name, .. } => deb::cached_built_path(name).is_some(),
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

/// Normalize name for cross-source grouping: strip non-alphanumeric, collapse separators.
fn norm_group_key(name: &str) -> String {
    name.trim()
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect::<String>()
        .split('_')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("_")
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
        (Source::Deb { repo: a1, asset_name: a2, .. }, Source::Deb { repo: b1, asset_name: b2, .. }) => {
            a1.eq_ignore_ascii_case(b1) && a2 == b2
        }
        _ => false,
    }
}

fn flake_display_name(hit: &flakes::FlakeHit) -> String {
    // use repo basename for grouping, keep full name for display
    hit.name.split('/').last().unwrap_or(&hit.name).to_string()
}

/// Normalize query variants for better search coverage.
fn query_variants(query: &str) -> Vec<String> {
    let q = query.trim().to_lowercase();
    let mut variants = vec![q.clone()];
    // space <-> hyphen
    if q.contains(' ') {
        variants.push(q.replace(' ', "-"));
    }
    if q.contains('-') {
        variants.push(q.replace('-', " "));
    }
    // remove punctuation
    let no_punct: String = q.chars().filter(|c| c.is_ascii_alphanumeric() || c.is_whitespace()).collect();
    if no_punct != q {
        variants.push(no_punct);
    }
    variants.sort();
    variants.dedup();
    variants
}

fn collect_entries(query: &str, include_appimages: bool, include_deb: bool) -> Vec<Entry> {
    let q1 = query.to_string();
    let q2 = query.to_string();
    let q3 = query.to_string();

    let gh = std::thread::spawn(move || flakes::find(&q1));
    let app = include_appimages.then(|| std::thread::spawn(move || appimages::find(&q2)));
    let deb = include_deb.then(|| std::thread::spawn(move || deb::find(&q3)));
    let nix_results = query_packages(query).unwrap_or_default();
    let flake_results = gh.join().unwrap_or_default();
    let app_results = app.and_then(|h| h.join().ok()).unwrap_or_default();
    let deb_results = deb.and_then(|h| h.join().ok()).unwrap_or_default();

    let mut entries: Vec<Entry> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();

    // 1. aliases / owned flakes first
    let (top_flakes, rest_flakes): (Vec<_>, Vec<_>) = flake_results.into_iter().partition(|h| h.alias || h.owned);
    for hit in top_flakes {
        let display = flake_display_name(&hit);
        let key = norm_group_key(&display);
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
        let key = norm_group_key(&pname);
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
        let key = norm_group_key(&display);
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
        let key = norm_group_key(&hit.name);
        let desc = hit.description.clone();
        merge_source(&mut entries, &mut index, key, hit.name.clone(), desc, Source::AppImage {
            name: hit.name,
            description: hit.description,
            repo: hit.repo,
            link: hit.link,
        });
    }

    // 5. debs
    for hit in deb_results {
        let key = norm_group_key(&hit.name);
        let desc = hit.description.clone();
        merge_source(&mut entries, &mut index, key, hit.name.clone(), desc, Source::Deb {
            name: hit.name,
            description: hit.description,
            repo: hit.repo,
            asset_name: hit.asset_name,
            download_url: hit.download_url,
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

/// Sanitize description: strip HTML tags, collapse whitespace, truncate to max_len.
fn sanitize_desc(desc: &str, max_len: usize) -> String {
    // Strip HTML tags
    let mut out = String::with_capacity(desc.len());
    let mut in_tag = false;
    for c in desc.chars() {
        match c {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
                continue;
            }
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    // Collapse whitespace
    let collapsed: String = out
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    // Truncate
    if collapsed.chars().count() > max_len {
        format!("{}...", collapsed.chars().take(max_len).collect::<String>())
    } else {
        collapsed
    }
}

fn print_entries(entries: &[Entry]) {
    println!();
    for (i, e) in entries.iter().enumerate().rev() {
        let num = format!("{:>3}", i + 1).bold().green();

        let mut version = String::new();
        let mut tag = String::new();
        let mut source_tags: Vec<String> = Vec::new();
        for s in &e.sources {
            match s {
                Source::Nixpkg { version: v, .. } => {
                    if version.is_empty() {
                        if let Some(v) = v.as_deref().filter(|v| !v.is_empty()) {
                            version = format!(" {}", format!("({})", v).yellow());
                        }
                    }
                    source_tags.push("nixpkgs".cyan().to_string());
                }
                Source::Flake { owned, alias, .. } => {
                    if *alias {
                        tag = format!(" {}", "alias".magenta());
                    } else if *owned && tag.is_empty() {
                        tag = format!(" {}", "yours".blue());
                    }
                    source_tags.push("flake".magenta().to_string());
                }
                Source::AppImage { .. } => {
                    source_tags.push("appimage".yellow().to_string());
                }
                Source::Deb { .. } => {
                    source_tags.push("deb".red().to_string());
                }
            }
        }

        let installed = if entry_has_installed(e) { format!("  {}", "installed".green()) } else { String::new() };
        let tags_display = if source_tags.is_empty() {
            String::new()
        } else {
            format!(" <{}>", source_tags.join("> <"))
        };
        println!(
            "{} {}{} {}{}{}",
            num,
            e.display.bold(),
            version,
            tags_display,
            tag,
            installed
        );
        if let Some(desc) = e.description.as_deref().map(str::trim).filter(|d| !d.is_empty()) {
            println!("      {}", sanitize_desc(desc, 100).dimmed());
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
        Source::Deb { name, description, repo, asset_name, download_url } => {
            if !is_gui {
                bail!(".deb packages only run with 'orbit run'.");
            }
            let hit = deb::DebHit {
                name: name.clone(),
                description: description.clone(),
                repo: repo.clone(),
                asset_name: asset_name.clone(),
                download_url: download_url.clone(),
            };
            let result_dir = deb::fetch_and_build(&hit)?;
            if let Some(exe) = deb::find_main_executable(&result_dir) {
                Command::new(&exe).status().map_err(|e| anyhow!(e))?;
                Ok(())
            } else {
                bail!("no executable found in built .deb for {}", name)
            }
        }
    }
}

fn try_launch_entry(entry: &Entry, is_gui: bool) -> Result<()> {
    let mut last_err: Option<anyhow::Error> = None;
    for source in ordered_sources(entry) {
        if !is_gui && matches!(source, Source::AppImage { .. } | Source::Deb { .. }) {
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
    let mut deb_hits: Vec<deb::DebHit> = Vec::new();
    let mut gui_prog: Option<String> = None;

    for e in entries {
        let mut picked = false;
        for source in ordered_sources(e) {
            if !is_gui && matches!(source, Source::AppImage { .. } | Source::Deb { .. }) {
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
                Source::Deb { name, description, repo, asset_name, download_url } => {
                    deb_hits.push(deb::DebHit {
                        name: name.clone(),
                        description: description.clone(),
                        repo: repo.clone(),
                        asset_name: asset_name.clone(),
                        download_url: download_url.clone(),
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
    for hit in &deb_hits {
        let result_dir = deb::fetch_and_build(hit)?;
        if let Some(exe) = deb::find_main_executable(&result_dir) {
            Command::new(&exe).status().map_err(|e| anyhow!(e))?;
        } else {
            bail!("no executable found in built .deb for {}", hit.name);
        }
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

/// A local .deb path given as the query (e.g. `./app.deb`).
fn is_deb_path(query: &str) -> bool {
    query.to_lowercase().ends_with(".deb")
}

/// Parse sources filter from CLI args.
fn parse_sources(sources: &[String]) -> (bool, bool, bool, bool) {
    if sources.is_empty() {
        return (true, true, true, true); // all enabled by default
    }
    let mut nixpkgs = false;
    let mut flake = false;
    let mut appimage = false;
    let mut deb = false;
    for s in sources {
        let parts: Vec<&str> = s.split(',').collect();
        for p in parts {
            match p.trim().to_lowercase().as_str() {
                "nixpkgs" | "nix" => nixpkgs = true,
                "flake" | "github" => flake = true,
                "appimage" | "appimages" => appimage = true,
                "deb" | "debs" => deb = true,
                "all" => {
                    nixpkgs = true;
                    flake = true;
                    appimage = true;
                    deb = true;
                }
                _ => {}
            }
        }
    }
    (nixpkgs, flake, appimage, deb)
}

fn run_query(query: &str, is_gui: bool, sources: &[String]) -> Result<()> {
    let (enable_nixpkgs, enable_flake, enable_appimage, enable_deb) = parse_sources(sources);

    // 0. A local .deb file on disk.
    if is_deb_path(query) {
        if !is_gui {
            bail!(".deb packages only run with 'orbit run'.");
        }
        if !enable_deb {
            bail!(".deb source is disabled (use --source deb to enable).");
        }
        let path = Path::new(query)
            .canonicalize()
            .with_context(|| format!("no such file: {}", query))?;
        return deb::run_local_deb(&path, is_gui);
    }

    // 0b. A downloaded AppImage on disk.
    if is_appimage_path(query) {
        if !is_gui {
            bail!("AppImages only run with 'orbit run'.");
        }
        if !enable_appimage {
            bail!("AppImage source is disabled (use --source appimage to enable).");
        }
        let path = Path::new(query)
            .canonicalize()
            .with_context(|| format!("no such file: {}", query))?;
        return run_appimage_file(&path, is_gui);
    }

    // 1. Explicit flake refs and exact aliases skip searching entirely.
    if let Some(flake_ref) = flakes::explicit_ref(query).or_else(|| flakes::exact_alias(query)) {
        if !enable_flake {
            bail!("flake source is disabled (use --source flake to enable).");
        }
        let Some(flake_ref) = resolve_flake(&flake_ref)? else { return Ok(()) };
        build_targets(&flake_prog_name(&flake_ref), vec![flake_ref.clone()])?;
        return launch_flake(&flake_ref, is_gui);
    }

    // 2. Search nixpkgs, GitHub flakes, AppImages, and debs side by side.
    let q = query.to_string();
    let entries = with_loading(&format!("Searching for '{}'", query), move || {
        collect_entries(&q, enable_appimage && is_gui, enable_deb && is_gui)
    });

    // Filter entries by enabled sources
    let filtered_entries: Vec<Entry> = entries
        .into_iter()
        .filter_map(|mut e| {
            e.sources.retain(|s| {
                match s {
                    Source::Nixpkg { .. } => enable_nixpkgs,
                    Source::Flake { .. } => enable_flake,
                    Source::AppImage { .. } => enable_appimage,
                    Source::Deb { .. } => enable_deb,
                }
            });
            if e.sources.is_empty() {
                None
            } else {
                Some(e)
            }
        })
        .collect();

    if filtered_entries.is_empty() {
        print_err(&format!("no results for '{}'.", query));
        return Ok(());
    }

    print_entries(&filtered_entries);
    let Some(input) = prompt_line("Select (e.g. 1 3 5-7):") else {
        return Ok(());
    };
    let selected = parse_selection(&input, filtered_entries.len());
    if selected.is_empty() {
        print_err("nothing selected.");
        return Ok(());
    }

    let selected_entries: Vec<Entry> = selected.into_iter().map(|i| filtered_entries[i].clone()).collect();
    if selected_entries.len() == 1 {
        return try_launch_entry(&selected_entries[0], is_gui);
    }
    try_launch_multi(&selected_entries, is_gui)
}

pub fn handle_run(query: &str, is_gui: bool, sources: &[String]) -> Result<()> {
    match run_query(query, is_gui, sources) {
        Ok(()) => Ok(()),
        Err(e) => {
            print_err(&format!("{:#}", e));
            std::process::exit(1);
        }
    }
}
