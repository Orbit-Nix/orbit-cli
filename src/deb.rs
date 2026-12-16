// OrbitOS — .deb discovery and local build for `orbit run`
//
// Searches GitHub releases for .deb assets and builds them locally using dpkg + autoPatchelf.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};

const CACHE_TTL: Duration = Duration::from_secs(24 * 3600);
const MAX_CANDIDATES: usize = 10;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DebHit {
    pub name: String,
    pub description: Option<String>,
    pub repo: String,           // owner/repo
    pub asset_name: String,
    pub download_url: String,
}

fn cache_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .map(|d| d.join("orbit"))
}

fn deb_cache_dir() -> Option<PathBuf> {
    cache_dir().map(|d| d.join("debs"))
}

fn deb_search_cache_dir() -> Option<PathBuf> {
    cache_dir().map(|d| d.join("gh-search").join("deb"))
}

fn urlencode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{:02X}", b),
        })
        .collect()
}

fn cached_deb_search(query: &str) -> Option<Vec<DebHit>> {
    let path = deb_search_cache_dir()?.join(format!("{}.json", urlencode(&query.to_lowercase())));
    let meta = fs::metadata(&path).ok()?;
    let age = SystemTime::now().duration_since(meta.modified().ok()?).ok()?;
    if age > CACHE_TTL {
        return None;
    }
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

fn store_deb_cache(query: &str, hits: &[DebHit]) {
    let Some(dir) = deb_search_cache_dir() else { return };
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    if let Ok(bytes) = serde_json::to_vec(hits) {
        let _ = fs::write(dir.join(format!("{}.json", urlencode(&query.to_lowercase()))), bytes);
    }
}

fn deb_app_dir(name: &str) -> Option<PathBuf> {
    deb_cache_dir().map(|d| d.join(sanitize_name(&name.to_lowercase())))
}

/// Cached built .deb result for an app name, if it was built before.
pub fn cached_built_path(name: &str) -> Option<PathBuf> {
    let path = deb_app_dir(name)?.join("result");
    path.is_dir().then_some(path)
}

/// Tokenize query into words for flexible matching.
fn tokenize(query: &str) -> Vec<String> {
    query
        .to_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect()
}

/// Generate query variants for better search coverage.
fn query_variants(query: &str) -> Vec<String> {
    let q = query.trim().to_lowercase();
    let mut variants = vec![q.clone()];
    if q.contains(' ') {
        variants.push(q.replace(' ', "-"));
    }
    if q.contains('-') {
        variants.push(q.replace('-', " "));
    }
    let no_punct: String = q.chars().filter(|c| c.is_ascii_alphanumeric() || c.is_whitespace()).collect();
    if no_punct != q {
        variants.push(no_punct);
    }
    variants.sort();
    variants.dedup();
    variants
}

/// Find .deb assets in GitHub releases for repos matching the query.
pub fn find(query: &str) -> Vec<DebHit> {
    let variants = query_variants(query);
    let mut all_hits = Vec::new();
    let mut seen = std::collections::HashSet::new();
    
    for variant in variants {
        let Some(hits) = cached_deb_search(&variant) else { 
            let hits = search_github(&variant);
            for h in hits {
                if seen.insert(h.repo.clone()) {
                    all_hits.push(h);
                }
            }
            continue;
        };
        for h in hits {
            if seen.insert(h.repo.clone()) {
                all_hits.push(h);
            }
        }
    }
    
    // Sort by relevance: exact repo name match > prefix > token match
    let tokens = tokenize(query);
    all_hits.sort_by_key(|h| {
        let repo = h.repo.split('/').nth(1).unwrap_or("").to_lowercase();
        let exact = repo == query.to_lowercase();
        let prefix = repo.starts_with(&query.to_lowercase());
        let token_score = tokens.iter().filter(|t| repo.contains(t.as_str())).count();
        (!exact, !prefix, std::cmp::Reverse(token_score), repo)
    });
    all_hits.truncate(MAX_CANDIDATES);
    all_hits
}

fn search_github(query: &str) -> Vec<DebHit> {
    let use_gh = gh_available();
    let me = github_user();

    let mut repos: Vec<serde_json::Value> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut push = |items: Option<serde_json::Value>, repos: &mut Vec<serde_json::Value>| {
        if let Some(arr) = items.as_ref().and_then(|v| v.get("items")).and_then(|v| v.as_array()) {
            for r in arr {
                if let Some(n) = r.get("full_name").and_then(|v| v.as_str()) {
                    if seen.insert(n.to_lowercase()) {
                        repos.push(r.clone());
                    }
                }
            }
        }
    };

    // User's own repos first
    if let Some(user) = &me {
        let q = urlencode(&format!("{} in:name user:{}", query, user));
        push(github_get(&format!("search/repositories?q={}&per_page={}", q, MAX_CANDIDATES), use_gh), &mut repos);
    }
    let q = urlencode(&format!("{} in:name", query));
    push(
        github_get(&format!("search/repositories?q={}&sort=stars&per_page={}", q, MAX_CANDIDATES), use_gh),
        &mut repos,
    );
    repos.truncate(MAX_CANDIDATES * 2);

    // Check releases for .deb assets in parallel
    let handles: Vec<_> = repos
        .into_iter()
        .map(|r| {
            let full = r["full_name"].as_str().unwrap_or("").to_string();
            let description = r["description"].as_str().map(str::to_string);
            std::thread::spawn(move || {
                find_deb_in_releases(&full).map(|assets| {
                    assets.into_iter().map(move |(name, url)| DebHit {
                        name: full.split('/').nth(1).unwrap_or(&full).to_string(),
                        description: description.clone(),
                        repo: full.clone(),
                        asset_name: name,
                        download_url: url,
                    })
                })
            })
        })
        .collect();

    let ql = query.to_lowercase();
    let mut hits: Vec<DebHit> = Vec::new();
    for h in handles {
        if let Ok(Some(iter)) = h.join() {
            hits.extend(iter);
        }
    }

    // Rank: owned > exact repo name > prefix match > stars
    hits.sort_by_key(|h| {
        let repo = h.repo.split('/').nth(1).unwrap_or("").to_lowercase();
        let owned = me.as_deref().map(|m| m.eq_ignore_ascii_case(h.repo.split('/').next().unwrap_or(""))).unwrap_or(false);
        (!owned, repo != ql, !repo.starts_with(&ql), std::cmp::Reverse(h.asset_name.len()))
    });
    hits.truncate(MAX_CANDIDATES);
    store_deb_cache(query, &hits);
    hits
}

fn find_deb_in_releases(repo: &str) -> Option<Vec<(String, String)>> {
    // Try gh api first, then curl
    let path = format!("repos/{}/releases", repo);
    let out = Command::new("gh")
        .args(["api", "-X", "GET", &path, "--paginate"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .or_else(|| {
            Command::new("curl")
                .args([
                    "-sfL",
                    "-H",
                    "Accept: application/vnd.github+json",
                    &format!("https://api.github.com/{}?per_page=20", path),
                ])
                .output()
                .ok()
                .filter(|o| o.status.success())
        })?;
    let releases: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    let arr = releases.as_array()?;
    let mut assets = Vec::new();
    for rel in arr {
        if let Some(rel_assets) = rel.get("assets").and_then(|a| a.as_array()) {
            for asset in rel_assets {
                if let Some(name) = asset.get("name").and_then(|v| v.as_str()) {
                    let lname = name.to_lowercase();
                    if lname.ends_with(".deb") && !lname.contains("debug") && !lname.contains("dev_") {
                        if let Some(url) = asset.get("browser_download_url").and_then(|v| v.as_str()) {
                            // prefer amd64/x86_64
                            if lname.contains("amd64") || lname.contains("x86_64") || lname.contains("linux") {
                                assets.insert(0, (name.to_string(), url.to_string()));
                            } else {
                                assets.push((name.to_string(), url.to_string()));
                            }
                        }
                    }
                }
            }
        }
    }
    if assets.is_empty() {
        None
    } else {
        Some(assets)
    }
}

fn github_get(path: &str, use_gh: bool) -> Option<serde_json::Value> {
    let out = if use_gh {
        Command::new("gh").args(["api", "-X", "GET", path]).output().ok()?
    } else {
        Command::new("curl")
            .args(["-sfL", "-H", "Accept: application/vnd.github+json"])
            .arg(format!("https://api.github.com/{}", path))
            .output()
            .ok()?
    };
    if !out.status.success() {
        return None;
    }
    serde_json::from_slice(&out.stdout).ok()
}

fn gh_available() -> bool {
    Command::new("gh")
        .args(["auth", "status"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn github_user() -> Option<String> {
    let out = Command::new("gh").args(["api", "user", "--jq", ".login"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let login = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!login.is_empty()).then_some(login)
}

fn sanitize_name(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' { c } else { '_' })
        .collect()
}

/// Download a .deb file and build it locally using nix.
/// Returns the path to the built derivation's result directory.
pub fn fetch_and_build(hit: &DebHit) -> Result<PathBuf> {
    // Check cache first
    if let Some(path) = cached_built_path(&hit.name) {
        return Ok(path);
    }

    let dir = deb_app_dir(&hit.name).ok_or_else(|| anyhow!("cannot resolve cache dir"))?;
    fs::create_dir_all(&dir).map_err(|e| anyhow!(e))?;

    // Download .deb
    let deb_path = dir.join(&hit.asset_name);
    let tmp = dir.join("download.part");
    download(&hit.download_url, &tmp)?;
    fs::rename(&tmp, &deb_path).map_err(|e| anyhow!(e))?;

    // Build Nix derivation from .deb
    build_from_deb(&deb_path, &hit.name, &dir)
}

fn download(url: &str, path: &Path) -> Result<()> {
    let out = Command::new("curl")
        .args(["-fsL", "-o"])
        .arg(path)
        .arg(url)
        .output()
        .map_err(|e| anyhow!("could not run curl: {}", e))?;
    if !out.status.success() {
        let _ = fs::remove_file(path);
        bail!("download failed");
    }
    Ok(())
}

/// Build a local Nix derivation from a .deb file.
/// Uses dpkg to unpack and autoPatchelf to fix runtime library paths.
fn build_from_deb(deb_path: &Path, name: &str, out_dir: &Path) -> Result<PathBuf> {
    // Create a temporary Nix expression that builds the .deb
    let nix_expr = format!(
        r#"{{ pkgs ? import (builtins.getFlake "nixpkgs") {{}} }}:
pkgs.stdenv.mkDerivation {{
  pname = "{}";
  version = "deb";
  src = ./{};
  nativeBuildInputs = [ pkgs.dpkg pkgs.autoPatchelfHook pkgs.patchelf pkgs.makeWrapper ];
  unpackPhase = "dpkg-deb -x $src .";
  # Collect all ELF binaries and patch them
  patchPhase = ''
    find . -type f -executable -exec file {{}} \\; | grep -E "ELF.*executable|ELF.*shared" | cut -d: -f1 | while read bin; do
      pkgs.autoPatchelfHook.patchELF "$bin" || true
    done
  '';
  installPhase = ''
    mkdir -p $out
    cp -r * $out/
  '';
}}"#,
        name,
        deb_path.file_name().unwrap().to_string_lossy()
    );

    // Write the expression to a temporary file
    let expr_path = out_dir.join("build.nix");
    fs::write(&expr_path, &nix_expr).map_err(|e| anyhow!(e))?;

    // Copy .deb to the build dir (for src)
    let build_deb = out_dir.join(deb_path.file_name().unwrap());
    fs::copy(deb_path, &build_deb).map_err(|e| anyhow!(e))?;

    // Build with nix
    let output = Command::new("nix")
        .args(["--quiet", "build", "--no-link", "--print-out-paths", "--impure", "--expr", &nix_expr])
        .current_dir(out_dir)
        .output()
        .context("could not run nix build")?;

    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        bail!("nix build failed: {}", err.lines().last().unwrap_or("unknown error"));
    }

    let out_path = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let result_dir = PathBuf::from(&out_path);
    Ok(result_dir)
}

/// Find the main executable in a built .deb result directory.
pub fn find_main_executable(result_dir: &Path) -> Option<PathBuf> {
    // Look for common locations
    let candidates = [
        result_dir.join("usr/bin"),
        result_dir.join("opt"),
        result_dir.join("bin"),
    ];
    for c in candidates {
        if c.is_dir() {
            if let Ok(entries) = fs::read_dir(c) {
                for e in entries.flatten() {
                    let p = e.path();
                    if p.is_file() {
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::MetadataExt;
                            if fs::metadata(&p).ok()?.mode() & 0o111 != 0 {
                                return Some(p);
                            }
                        }
                        #[cfg(not(unix))]
                        {
                            return Some(p);
                        }
                    }
                }
            }
        }
    }
    // Fallback: scan recursively
    fn find_exe(dir: &Path) -> Option<PathBuf> {
        if let Ok(entries) = fs::read_dir(dir) {
            for e in entries.flatten() {
                let p = e.path();
                if p.is_dir() {
                    if let Some(found) = find_exe(&p) {
                        return Some(found);
                    }
                } else if p.is_file() {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::MetadataExt;
                        if fs::metadata(&p).ok()?.mode() & 0o111 != 0 {
                            return Some(p);
                        }
                    }
                    #[cfg(not(unix))]
                    {
                        return Some(p);
                    }
                }
            }
        }
        None
    }
    find_exe(result_dir)
}

/// Check if a query string looks like a local .deb path.
pub fn is_deb_path(query: &str) -> bool {
    query.to_lowercase().ends_with(".deb")
}

pub fn run_local_deb(path: &Path, is_gui: bool) -> Result<()> {
    if !is_gui {
        bail!(".deb packages only run with 'orbit run'.");
    }
    let dir = deb_app_dir(path.file_stem().unwrap_or_default().to_string_lossy().as_ref())
        .ok_or_else(|| anyhow!("cannot resolve cache dir"))?;
    fs::create_dir_all(&dir).map_err(|e| anyhow!(e))?;

    // Copy to cache for consistency
    let cached_deb = dir.join(path.file_name().unwrap());
    fs::copy(path, &cached_deb).map_err(|e| anyhow!(e))?;

    let result = build_from_deb(&cached_deb, &path.file_stem().unwrap().to_string_lossy(), &dir)?;
    if let Some(exe) = find_main_executable(&result) {
        Command::new(&exe).status().map_err(|e| anyhow!(e))?;
    } else {
        bail!("no executable found in built .deb");
    }
    Ok(())
}