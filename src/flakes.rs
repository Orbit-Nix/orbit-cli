// OrbitOS — GitHub flake discovery for `orbit run`
//
// Resolves queries that are not (only) in nixpkgs:
//   * explicit refs:   github:owner/repo[#pkg], owner/repo, https://github.com/owner/repo, git+..., path:...
//   * aliases:         ~/.config/orbit/run-aliases  (`name = flake-ref` per line)
//   * fuzzy search:    GitHub repo search by name, filtered to repos that have a flake.nix

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

const CACHE_TTL: Duration = Duration::from_secs(24 * 3600);
const MAX_CANDIDATES: usize = 10;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlakeHit {
    /// Flake reference passed to nix, e.g. `github:m-uvex/loaf-fm`
    pub flake_ref: String,
    /// Display name, e.g. `m-uvex/loaf-fm`
    pub name: String,
    pub description: Option<String>,
    pub stars: u64,
    /// Owned by the logged-in / configured GitHub user
    pub owned: bool,
    /// Came from the user's alias file
    pub alias: bool,
}

/// Turn an explicit flake-looking query into a flake ref. Returns None for plain names.
pub fn explicit_ref(query: &str) -> Option<String> {
    let q = query.trim();
    if q.contains(char::is_whitespace) || q.is_empty() {
        return None;
    }
    for prefix in ["https://github.com/", "http://github.com/", "github.com/"] {
        if let Some(rest) = q.strip_prefix(prefix) {
            let rest = rest.trim_end_matches('/').trim_end_matches(".git");
            let mut parts = rest.splitn(3, '/');
            let (o, r) = (parts.next()?, parts.next()?);
            return Some(format!("github:{}/{}", o, r));
        }
    }
    if q.contains(':') {
        return Some(q.to_string()); // github:, gitlab:, git+https:, path:, ...
    }
    let (repo_part, _) = q.split_once('#').unwrap_or((q, ""));
    let slashes = repo_part.matches('/').count();
    if slashes == 1 && !repo_part.starts_with('.') && !repo_part.starts_with('/') {
        return Some(format!("github:{}", q));
    }
    if q.starts_with("./") || q.starts_with('/') || q.starts_with("../") {
        return Some(format!("path:{}", q));
    }
    None
}

fn config_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .map(|d| d.join("orbit"))
}

fn cache_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .map(|d| d.join("orbit").join("gh-search"))
}

/// Aliases from ~/.config/orbit/run-aliases. Format: `name = flake-ref`, `#` comments.
fn read_aliases() -> Vec<(String, String)> {
    let Some(path) = config_dir().map(|d| d.join("run-aliases")) else { return Vec::new() };
    let Ok(text) = fs::read_to_string(path) else { return Vec::new() };
    text.lines().filter_map(parse_alias_line).collect()
}

fn parse_alias_line(line: &str) -> Option<(String, String)> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let (name, value) = line.split_once('=')?;
    let name = name.trim().to_string();
    let value = value.trim().trim_matches('"').to_string();
    if name.is_empty() || value.is_empty() {
        return None;
    }
    let flake_ref = explicit_ref(&value).unwrap_or(value);
    Some((name, flake_ref))
}

/// Configured GitHub user: `github_user` in ~/.config/orbit/config, else `gh api user`.
fn github_user() -> Option<String> {
    if let Some(text) = config_dir().and_then(|d| fs::read_to_string(d.join("config")).ok()) {
        for line in text.lines() {
            if let Some((k, v)) = line.split_once('=') {
                if k.trim() == "github_user" {
                    let v = v.trim().trim_matches('"');
                    if !v.is_empty() {
                        return Some(v.to_string());
                    }
                }
            }
        }
    }
    let out = Command::new("gh").args(["api", "user", "--jq", ".login"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let login = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!login.is_empty()).then_some(login)
}

fn gh_available() -> bool {
    Command::new("gh")
        .args(["auth", "status"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// GET a GitHub API path, via `gh api` when logged in (higher rate limit), else curl.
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

/// Does the repo have a flake.nix at the default branch root? Uses raw content (no API quota).
fn has_flake(full_name: &str) -> bool {
    Command::new("curl")
        .args(["-sfI", "-o", "/dev/null", "--max-time", "8"])
        .arg(format!("https://raw.githubusercontent.com/{}/HEAD/flake.nix", full_name))
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn urlencode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{:02X}", b),
        })
        .collect()
}

fn cached(query: &str) -> Option<Vec<FlakeHit>> {
    let path = cache_dir()?.join(format!("{}.json", urlencode(&query.to_lowercase())));
    let meta = fs::metadata(&path).ok()?;
    let age = SystemTime::now().duration_since(meta.modified().ok()?).ok()?;
    if age > CACHE_TTL {
        return None;
    }
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

fn store_cache(query: &str, hits: &[FlakeHit]) {
    let Some(dir) = cache_dir() else { return };
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    if let Ok(bytes) = serde_json::to_vec(hits) {
        let _ = fs::write(dir.join(format!("{}.json", urlencode(&query.to_lowercase()))), bytes);
    }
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

/// Search GitHub for repos whose name matches `query` and that ship a flake.nix.
fn search_github(query: &str) -> Vec<FlakeHit> {
    let variants = query_variants(query);
    let mut all_hits = Vec::new();
    let mut seen_repos = std::collections::HashSet::new();
    
    for variant in variants {
        if let Some(hits) = cached(&variant) {
            for h in hits {
                if seen_repos.insert(h.name.clone()) {
                    all_hits.push(h);
                }
            }
            continue;
        }
        let hits = search_github_single(&variant);
        for h in hits {
            if seen_repos.insert(h.name.clone()) {
                all_hits.push(h);
            }
        }
    }
    
    // Rank: owned > exact repo name > prefix > token match > stars
    let tokens = tokenize(query);
    all_hits.sort_by_key(|h| {
        let repo = h.name.split('/').nth(1).unwrap_or("").to_lowercase();
        let exact = repo == query.to_lowercase();
        let prefix = repo.starts_with(&query.to_lowercase());
        let token_score = tokens.iter().filter(|t| repo.contains(t.as_str())).count();
        (!h.owned, !exact, !prefix, std::cmp::Reverse(token_score), std::cmp::Reverse(h.stars))
    });
    all_hits.truncate(MAX_CANDIDATES);
    all_hits
}

fn search_github_single(query: &str) -> Vec<FlakeHit> {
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

    // The user's own repos first (a separate query, so they are never crowded out).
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

    // Check for flake.nix in parallel.
    let handles: Vec<_> = repos
        .into_iter()
        .map(|r| std::thread::spawn(move || if has_flake(r["full_name"].as_str().unwrap_or("")) { Some(r) } else { None }))
        .collect();

    let ql = query.to_lowercase();
    let mut hits: Vec<FlakeHit> = handles
        .into_iter()
        .filter_map(|h| h.join().ok().flatten())
        .map(|r| {
            let full = r["full_name"].as_str().unwrap_or("").to_string();
            let owner = full.split('/').next().unwrap_or("");
            FlakeHit {
                flake_ref: format!("github:{}", full),
                owned: me.as_deref().map(|m| m.eq_ignore_ascii_case(owner)).unwrap_or(false),
                description: r["description"].as_str().map(str::to_string),
                stars: r["stargazers_count"].as_u64().unwrap_or(0),
                alias: false,
                name: full,
            }
        })
        .collect();

    // Rank: owned > exact repo name > prefix match > stars.
    hits.sort_by_key(|h| {
        let repo = h.name.split('/').nth(1).unwrap_or("").to_lowercase();
        (!h.owned, repo != ql, !repo.starts_with(&ql), std::cmp::Reverse(h.stars))
    });
    hits.truncate(MAX_CANDIDATES);
    store_cache(query, &hits);
    hits
}

/// All flake candidates for a plain-name query: aliases first, then GitHub search.
pub fn find(query: &str) -> Vec<FlakeHit> {
    let tokens = tokenize(query);
    let mut out: Vec<FlakeHit> = read_aliases()
        .into_iter()
        .filter(|(name, _)| tokens_match(&name.to_lowercase(), &tokens))
        .map(|(name, flake_ref)| FlakeHit {
            name: name.clone(),
            flake_ref,
            description: None,
            stars: 0,
            owned: false,
            alias: true,
        })
        .collect();
    out.sort_by_key(|h| {
        let exact = h.name.to_lowercase() == query.to_lowercase();
        let prefix = h.name.to_lowercase().starts_with(&query.to_lowercase());
        (!exact, !prefix, h.name.len())
    });

    for hit in search_github(query) {
        let dup = out.iter().any(|a| a.flake_ref.eq_ignore_ascii_case(&hit.flake_ref));
        if !dup {
            out.push(hit);
        }
    }
    out
}

/// Check if all query tokens are present in haystack (any order).
fn tokens_match(hay: &str, tokens: &[String]) -> bool {
    tokens.iter().all(|t| hay.contains(t.as_str()))
}

/// Exact alias lookup (used for `orbit run <alias>` short-circuit).
pub fn exact_alias(query: &str) -> Option<String> {
    read_aliases()
        .into_iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(query))
        .map(|(_, r)| r)
}

/// Packages a flake exposes for the current system. Empty on failure.
/// Returns (has_default, names).
pub fn flake_packages(flake_ref: &str) -> (bool, Vec<String>) {
    let system = Command::new("nix")
        .args(["eval", "--raw", "--impure", "--expr", "builtins.currentSystem"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|| "x86_64-linux".to_string());

    let Ok(out) = Command::new("nix")
        .args(["--quiet", "flake", "show", "--json", flake_ref])
        .output()
    else {
        return (true, Vec::new());
    };
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(&out.stdout) else {
        return (true, Vec::new());
    };
    let mut names: Vec<String> = v
        .get("packages")
        .and_then(|p| p.get(&system))
        .and_then(|p| p.as_object())
        .map(|o| o.keys().cloned().collect())
        .unwrap_or_default();
    let has_default = names.iter().any(|n| n == "default")
        || v.get("apps").and_then(|a| a.get(&system)).and_then(|a| a.get("default")).is_some();
    names.retain(|n| n != "default");
    names.sort();
    (has_default, names)
}
