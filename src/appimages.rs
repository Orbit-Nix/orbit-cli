// OrbitOS — AppImage discovery for `orbit run`
//
// Searches the AppImageHub feed for matching apps and resolves downloadable
// AppImage assets from GitHub releases.

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, SystemTime};

use serde::Deserialize;
use serde::Serialize;

const FEED_URL: &str = "https://appimage.github.io/feed.json";
const CACHE_TTL: Duration = Duration::from_secs(24 * 3600);
const MAX_CANDIDATES: usize = 10;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppImageHit {
    pub name: String,
    pub description: Option<String>,
    pub repo: Option<String>,     // owner/repo
    pub link: Option<String>,     // human link
}

fn cache_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .map(|d| d.join("orbit"))
}

fn apps_cache_path() -> Option<PathBuf> {
    cache_dir().map(|d| d.join("appimages"))
}

fn feed_cache_path() -> Option<PathBuf> {
    cache_dir().map(|d| d.join("appimage-feed.json"))
}

fn fetch_feed() -> Option<Vec<serde_json::Value>> {
    let cache = feed_cache_path()?;
    if let Ok(meta) = fs::metadata(&cache) {
        if let Ok(age) = SystemTime::now().duration_since(meta.modified().unwrap_or(SystemTime::UNIX_EPOCH)) {
            if age <= CACHE_TTL {
                if let Ok(bytes) = fs::read(&cache) {
                    return parse_feed(&bytes);
                }
            }
        }
    }

    let out = Command::new("curl")
        .args(["-sfL", "--max-time", "15", FEED_URL])
        .output()
        .ok()?;
    if !out.status.success() {
        // fall back to stale cache if present
        let bytes = fs::read(&cache).ok()?;
        return parse_feed(&bytes);
    }
    if let Some(dir) = cache.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let _ = fs::write(&cache, &out.stdout);
    parse_feed(&out.stdout)
}

fn parse_feed(bytes: &[u8]) -> Option<Vec<serde_json::Value>> {
    let v: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    if let Some(arr) = v.as_array() {
        return Some(arr.clone());
    }
    if let Some(arr) = v.get("items").and_then(|v| v.as_array()) {
        return Some(arr.clone());
    }
    None
}

fn extract_repo(item: &serde_json::Value) -> Option<String> {
    let links = item.get("links").and_then(|v| v.as_array());
    if let Some(links) = links {
        for l in links {
            let url = l.get("url").and_then(|v| v.as_str()).unwrap_or("");
            if let Some(repo) = repo_from_url(url) {
                return Some(repo);
            }
        }
    }
    // Some feeds put url at top level
    for key in ["url", "github", "repo"] {
        if let Some(url) = item.get(key).and_then(|v| v.as_str()) {
            if let Some(repo) = repo_from_url(url) {
                return Some(repo);
            }
        }
    }
    None
}

fn repo_from_url(url: &str) -> Option<String> {
    let prefixes = [
        "https://github.com/",
        "http://github.com/",
        "github.com/",
    ];
    for p in prefixes {
        if let Some(rest) = url.strip_prefix(p) {
            let rest = rest.trim_end_matches('/').trim_end_matches(".git");
            let mut parts = rest.split('/');
            let owner = parts.next()?;
            let repo = parts.next()?;
            if owner.is_empty() || repo.is_empty() {
                return None;
            }
            return Some(format!("{}/{}", owner, repo));
        }
    }
    // AppImageHub also stores GitHub links as bare "owner/repo".
    let bare = url.trim();
    if !bare.contains(':') && !bare.contains(char::is_whitespace) && bare.matches('/').count() == 1 {
        let (owner, repo) = bare.split_once('/')?;
        if !owner.is_empty() && !repo.is_empty() {
            return Some(format!("{}/{}", owner, repo.trim_end_matches(".git")));
        }
    }
    None
}

fn item_name(item: &serde_json::Value) -> Option<String> {
    item.get("name")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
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

/// Check if all query tokens are present in haystack (any order).
fn tokens_match(hay: &str, tokens: &[String]) -> bool {
    let hay = hay.to_lowercase();
    tokens.iter().all(|t| hay.contains(t))
}

pub fn find(query: &str) -> Vec<AppImageHit> {
    let Some(items) = fetch_feed() else { return Vec::new() };
    let tokens = tokenize(query);
    if tokens.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for item in &items {
        let Some(name) = item_name(item) else { continue };
        let desc = item.get("description").and_then(|v| v.as_str()).map(|s| s.to_string());
        let hay = format!("{} {}", name.to_lowercase(), desc.as_deref().unwrap_or("").to_lowercase());
        if !tokens_match(&hay, &tokens) {
            continue;
        }
        let repo = extract_repo(item);
        let link = repo.as_ref().map(|r| format!("https://github.com/{}", r));
        out.push(AppImageHit { name, description: desc, repo, link });
    }
    // rank: exact name > prefix > token match quality > stars (if available)
    out.sort_by_key(|h| {
        let n = h.name.to_lowercase();
        let exact = n == query.to_lowercase();
        let prefix = n.starts_with(&query.to_lowercase());
        let token_score = tokens.iter().filter(|t| n.contains(t.as_str())).count();
        (!exact, !prefix, std::cmp::Reverse(token_score), n)
    });
    out.truncate(MAX_CANDIDATES);
    out
}

#[derive(Debug, Deserialize)]
struct GhRelease {
    assets: Option<Vec<GhAsset>>,
}

#[derive(Debug, Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
}

fn pick_asset(assets: &[GhAsset]) -> Option<&GhAsset> {
    let mut candidates: Vec<&GhAsset> = assets
        .iter()
        .filter(|a| a.name.to_lowercase().ends_with(".appimage"))
        .collect();
    if candidates.is_empty() {
        return None;
    }
    // prefer x86_64/amd64/linux, avoid arm/aarch unless nothing else
    let arch_preferred: Vec<&GhAsset> = candidates
        .iter()
        .copied()
        .filter(|a| {
            let n = a.name.to_lowercase();
            (n.contains("x86_64") || n.contains("amd64") || n.contains("linux")) 
                && !n.contains("aarch64") && !n.contains("arm64") && !n.contains("armv7")
        })
        .collect();
    if !arch_preferred.is_empty() {
        candidates = arch_preferred;
    }
    // prefer non-zsync/update
    candidates.sort_by_key(|a| {
        let n = a.name.to_lowercase();
        (n.contains("zsync") as u8, n.contains(".sha") as u8, n.len())
    });
    candidates.first().copied()
}

/// Resolve a direct AppImage download URL for a hit.
pub fn resolve_download_url(hit: &AppImageHit) -> Option<String> {
    let repo = hit.repo.as_ref()?;
    // Try gh api first, then curl GitHub API.
    let path = format!("repos/{}/releases/latest", repo);
    let out = Command::new("gh")
        .args(["api", "-X", "GET", &path])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .or_else(|| {
            Command::new("curl")
                .args([
                    "-sfL",
                    "-H",
                    "Accept: application/vnd.github+json",
                    &format!("https://api.github.com/{}", path),
                ])
                .output()
                .ok()
                .filter(|o| o.status.success())
        })?;
    let rel: GhRelease = serde_json::from_slice(&out.stdout).ok()?;
    let assets = rel.assets.unwrap_or_default();
    pick_asset(&assets).map(|a| a.browser_download_url.clone())
}

fn app_dir(name: &str) -> Option<PathBuf> {
    apps_cache_path().map(|d| d.join(sanitize_name(&name.to_lowercase())))
}

/// Cached AppImage for an app name, if it was downloaded before.
pub fn cached_path(name: &str) -> Option<PathBuf> {
    let path = app_dir(name)?.join("app.AppImage");
    path.is_file().then_some(path)
}

/// Resolve the release asset and download it (or reuse the cached copy).
pub fn fetch(hit: &AppImageHit) -> Result<PathBuf, String> {
    if let Some(path) = cached_path(&hit.name) {
        return Ok(path);
    }
    let url = resolve_download_url(hit).ok_or_else(|| match &hit.repo {
        Some(repo) => format!("no AppImage release found on GitHub ({})", repo),
        None => "no GitHub source to download from".to_string(),
    })?;
    download(&hit.name, &url)
}

fn sanitize_name(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' { c } else { '_' })
        .collect()
}

/// Download an AppImage into the app's cache directory. Returns the local file.
pub fn download(name: &str, url: &str) -> Result<PathBuf, String> {
    let dir = app_dir(name).ok_or_else(|| "cannot resolve cache dir".to_string())?;
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = dir.join("app.AppImage");
    let tmp = dir.join("app.AppImage.part");

    let out = Command::new("curl")
        .args(["-fsL", "-o"])
        .arg(&tmp)
        .arg(url)
        .output()
        .map_err(|e| format!("could not run curl: {}", e))?;
    if !out.status.success() {
        let _ = fs::remove_file(&tmp);
        return Err("download failed".to_string());
    }
    fs::rename(&tmp, &path).map_err(|e| e.to_string())?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&path).map_err(|e| e.to_string())?.permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).map_err(|e| e.to_string())?;
    }
    Ok(path)
}
