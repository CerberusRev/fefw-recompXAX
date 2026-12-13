//! Remote mod browser: queries GameBanana's public `apiv11` for Fire Emblem: Fortune's Weave
//! (game ID 26274) and the curated `metrist38/fefw-mods` JSON registry, downloads selected mod
//! archives (with progress events and optional SHA-256 verification) + thumbnails, and hands them
//! off to `mod_install::inspect_source_with_remote`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::mod_install::{self, InstallPreview, RemoteMeta};
use crate::mods::ModSource;
use crate::update::{curl, sha256_file};

pub const GAMEBANANA_GAME_ID: u64 = 26274;
pub const DEFAULT_REGISTRY_URL: &str = "https://raw.githubusercontent.com/metrist38/fefw-mods/main/index.json";
const MAX_THUMB_DOWNLOAD_BYTES: u64 = 2 * 1024 * 1024;
const MAX_ARCHIVE_DOWNLOAD_BYTES: u64 = 4 * 1024 * 1024 * 1024; // 4 GiB
const PER_PAGE: u32 = 15;

static NEXT_DL_DIR: AtomicU64 = AtomicU64::new(1);

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct BrowseModItem {
    /// "registry" or "gamebanana"
    pub source: String,
    pub id: String,
    #[serde(default)]
    pub gamebanana_id: Option<String>,
    pub name: String,
    pub author: String,
    pub version: Option<String>,
    pub category: Option<String>,
    pub summary: String,
    pub thumbnail_url: Option<String>,
    pub page_url: String,
    pub updated_at: u64,
    pub downloads: Option<u64>,
    pub likes: Option<u64>,
    pub views: Option<u64>,
}

#[derive(Serialize, Clone, Debug)]
pub struct BrowsePage {
    pub items: Vec<BrowseModItem>,
    pub has_more: bool,
    pub page: u32,
    pub registry_error: Option<String>,
    pub gamebanana_error: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct BrowseFile {
    pub id: String,
    pub name: String,
    pub url: String,
    pub size_bytes: u64,
    pub sha256: Option<String>,
    pub description: Option<String>,
    pub added_at: u64,
}

#[derive(Serialize, Clone, Debug)]
pub struct BrowseModDetail {
    pub item: BrowseModItem,
    pub description: String,
    pub screenshots: Vec<String>,
    pub files: Vec<BrowseFile>,
}

#[derive(Serialize, Clone, Debug)]
pub struct DownloadProgress {
    pub file_id: String,
    pub done: u64,
    pub total: u64,
}

#[derive(Deserialize, Default)]
struct RegistryIndex {
    #[serde(default)]
    mods: Vec<RegistryMod>,
}

#[derive(Deserialize, Clone)]
struct RegistryMod {
    #[serde(default)]
    id: String,
    #[serde(default)]
    gamebanana_id: Option<u64>,
    #[serde(default)]
    name: String,
    #[serde(default)]
    author: String,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    category: Option<String>,
    #[serde(default)]
    summary: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    thumbnail_url: Option<String>,
    #[serde(default)]
    screenshots: Vec<String>,
    #[serde(default)]
    page_url: String,
    #[serde(default)]
    updated_at: u64,
    #[serde(default)]
    downloads: Option<u64>,
    #[serde(default)]
    likes: Option<u64>,
    #[serde(default)]
    files: Vec<RegistryFile>,
}

#[derive(Deserialize, Clone)]
struct RegistryFile {
    #[serde(default)]
    id: String,
    name: String,
    url: String,
    #[serde(default)]
    size_bytes: u64,
    #[serde(default)]
    sha256: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    added_at: u64,
}

fn registry_url() -> String {
    std::env::var("FEFW_MOD_REGISTRY_URL").ok().filter(|s| !s.trim().is_empty()).unwrap_or_else(|| DEFAULT_REGISTRY_URL.to_string())
}

fn ensure_https(url: &str) -> Result<&str, String> {
    let trimmed = url.trim();
    if trimmed.starts_with("https://") {
        Ok(trimmed)
    } else {
        Err("Only HTTPS URLs are allowed.".into())
    }
}

fn url_encode_query(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            b' ' => out.push_str("%20"),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn curl_get_text(url: &str, timeout_secs: u32) -> Result<String, String> {
    ensure_https(url)?;
    let mut cmd = curl();
    cmd.args(["--globoff", "--max-time", &timeout_secs.to_string(), "--connect-timeout", "10", url]);
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let out = cmd.output().map_err(|e| format!("Could not run curl: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if err.is_empty() { format!("Request failed ({})", out.status) } else { err });
    }
    String::from_utf8(out.stdout).map_err(|e| format!("Invalid UTF-8 response: {e}"))
}

/// Strips HTML tags and decodes common HTML entities to produce safe plain text for mod descriptions.
pub fn html_to_plain_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut in_tag = false;
    let mut tag_buf = String::new();
    for ch in html.chars() {
        if in_tag {
            if ch == '>' {
                in_tag = false;
                let lower = tag_buf.trim().to_ascii_lowercase();
                if lower.starts_with("br")
                    || lower.starts_with("/p")
                    || lower.starts_with("/div")
                    || lower.starts_with("/li")
                    || lower.starts_with("/h")
                {
                    out.push('\n');
                }
                tag_buf.clear();
            } else if tag_buf.len() < 32 {
                tag_buf.push(ch);
            }
        } else if ch == '<' {
            in_tag = true;
            tag_buf.clear();
        } else {
            out.push(ch);
        }
    }
    // Decode entities with `&amp;` last so double-encoded entities (e.g. `&amp;lt;`) are not decoded twice.
    let decoded = out
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&apos;", "'")
        .replace("&nbsp;", " ")
        .replace("&amp;", "&");

    // Strip any complete `<...>` tag-like sequences introduced by decoding `&lt;`/`&gt;`, while preserving
    // standalone comparisons such as `2 < 3` that have no matching `>`.
    let mut sanitized = String::with_capacity(decoded.len());
    let mut rest = decoded.as_str();
    while let Some(open) = rest.find('<') {
        sanitized.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        if let Some(close) = after.find('>') {
            rest = &after[close + 1..];
        } else {
            sanitized.push('<');
            rest = after;
        }
    }
    sanitized.push_str(rest);

    // Collapse excessive blank lines while preserving paragraphs.
    let mut cleaned = Vec::new();
    let mut blank_run = 0usize;
    for line in sanitized.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            blank_run += 1;
            if blank_run <= 1 && !cleaned.is_empty() {
                cleaned.push("");
            }
        } else {
            blank_run = 0;
            cleaned.push(trimmed);
        }
    }
    cleaned.join("\n").trim().to_string()
}

fn non_empty_str(v: Option<&str>) -> Option<String> {
    v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn gb_image_url(img: &Value, prefer_thumb: bool) -> Option<String> {
    let base = img.get("_sBaseUrl")?.as_str()?;
    let file = if prefer_thumb {
        img.get("_sFile530")
            .and_then(Value::as_str)
            .or_else(|| img.get("_sFile220").and_then(Value::as_str))
            .or_else(|| img.get("_sFile").and_then(Value::as_str))?
    } else {
        img.get("_sFile530").and_then(Value::as_str).or_else(|| img.get("_sFile").and_then(Value::as_str))?
    };
    let url = format!("{}/{}", base.trim_end_matches('/'), file.trim_start_matches('/'));
    if url.starts_with("https://") {
        Some(url)
    } else {
        None
    }
}

fn parse_gb_record(r: &Value) -> Option<BrowseModItem> {
    if r.get("_bIsObsolete").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let id = r.get("_idRow")?.as_u64()?.to_string();
    let name = r.get("_sName")?.as_str()?.trim().to_string();
    if name.is_empty() {
        return None;
    }
    let author = r.get("_aSubmitter").and_then(|s| s.get("_sName")).and_then(Value::as_str).unwrap_or("Unknown").trim().to_string();
    let version = non_empty_str(r.get("_sVersion").and_then(Value::as_str));
    let category = non_empty_str(r.get("_aRootCategory").and_then(|c| c.get("_sName")).and_then(Value::as_str));
    let page_url = r.get("_sProfileUrl").and_then(Value::as_str).unwrap_or("").to_string();
    let updated_at = r
        .get("_tsDateUpdated")
        .and_then(Value::as_u64)
        .filter(|&t| t > 0)
        .or_else(|| r.get("_tsDateModified").and_then(Value::as_u64))
        .or_else(|| r.get("_tsDateAdded").and_then(Value::as_u64))
        .unwrap_or(0);
    let likes = r.get("_nLikeCount").and_then(Value::as_u64);
    let views = r.get("_nViewCount").and_then(Value::as_u64);
    let downloads = r.get("_nDownloadCount").and_then(Value::as_u64);
    let thumbnail_url = r
        .get("_aPreviewMedia")
        .and_then(|m| m.get("_aImages"))
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|img| gb_image_url(img, true));
    let summary = r.get("_sDescription").and_then(Value::as_str).map(html_to_plain_text).unwrap_or_default();

    Some(BrowseModItem {
        source: "gamebanana".into(),
        gamebanana_id: Some(id.clone()),
        id,
        name,
        author,
        version,
        category,
        summary,
        thumbnail_url,
        page_url,
        updated_at,
        downloads,
        likes,
        views,
    })
}

fn fetch_gamebanana_page(page: u32, sort: &str, query: &str) -> Result<(Vec<BrowseModItem>, bool), String> {
    let q = query.trim();
    let url = if !q.is_empty() {
        let order = match sort {
            "updated" | "newest" => "date",
            "downloads" | "popular" => "popularity",
            _ => "best_match",
        };
        format!(
            "https://gamebanana.com/apiv11/Util/Search/Results?_nPerpage={PER_PAGE}&_nPage={page}&_idGameRow={GAMEBANANA_GAME_ID}&_sModelName=Mod&_sOrder={order}&_sSearchString={}",
            url_encode_query(q)
        )
    } else {
        let gb_sort = match sort {
            "updated" => "Generic_LatestModified",
            "newest" => "Generic_Newest",
            "downloads" => "Generic_MostDownloaded",
            _ => "Generic_MostLiked",
        };
        format!(
            "https://gamebanana.com/apiv11/Mod/Index?_nPerpage={PER_PAGE}&_nPage={page}&_aFilters%5BGeneric_Game%5D={GAMEBANANA_GAME_ID}&_sSort={gb_sort}"
        )
    };

    let text = curl_get_text(&url, 15)?;
    let root: Value = serde_json::from_str(&text).map_err(|e| format!("Invalid GameBanana response: {e}"))?;
    let records = root.get("_aRecords").and_then(Value::as_array).cloned().unwrap_or_default();
    let is_complete = root.get("_aMetadata").and_then(|m| m.get("_bIsComplete")).and_then(Value::as_bool).unwrap_or(true);
    let items: Vec<BrowseModItem> = records.iter().filter_map(parse_gb_record).collect();
    Ok((items, !is_complete && !records.is_empty()))
}

fn fetch_registry_mods() -> Result<Vec<RegistryMod>, String> {
    let url = registry_url();
    let text = match curl_get_text(&url, 10) {
        Ok(t) => t,
        Err(e) if e.contains("404") => return Ok(Vec::new()), // repo/index not published yet: degrade quietly
        Err(e) => return Err(e),
    };
    let idx: RegistryIndex = serde_json::from_str(&text).map_err(|e| format!("Invalid mod registry JSON: {e}"))?;
    Ok(idx.mods)
}

fn registry_mod_id(m: &RegistryMod) -> String {
    if !m.id.trim().is_empty() {
        m.id.trim().to_string()
    } else if let Some(gb_id) = m.gamebanana_id {
        format!("gb-{gb_id}")
    } else {
        String::new()
    }
}

fn resolve_registry_item(m: &RegistryMod) -> Option<BrowseModItem> {
    if let Some(gb_id) = m.gamebanana_id {
        let mut item = fetch_mod_detail("gamebanana", &gb_id.to_string()).ok()?.item;
        item.source = "registry".into();
        item.id = registry_mod_id(m);
        item.gamebanana_id = Some(gb_id.to_string());
        if !m.name.trim().is_empty() {
            item.name = m.name.trim().to_string();
        }
        if !m.summary.trim().is_empty() {
            item.summary = m.summary.trim().to_string();
        }
        if let Some(cat) = non_empty_str(m.category.as_deref()) {
            item.category = Some(cat);
        }
        return Some(item);
    }
    let id = registry_mod_id(m);
    if id.is_empty() || m.name.trim().is_empty() {
        return None;
    }
    Some(BrowseModItem {
        source: "registry".into(),
        id,
        gamebanana_id: None,
        name: m.name.clone(),
        author: if m.author.trim().is_empty() { "FEFW Community".into() } else { m.author.clone() },
        version: non_empty_str(m.version.as_deref()),
        category: non_empty_str(m.category.as_deref()),
        summary: m.summary.clone(),
        thumbnail_url: m.thumbnail_url.clone().filter(|u| u.starts_with("https://")),
        page_url: m.page_url.clone(),
        updated_at: m.updated_at,
        downloads: m.downloads,
        likes: m.likes,
        views: None,
    })
}

/// Fetches a page of mods from the selected source (`"all"`, `"registry"`, or `"gamebanana"`).
pub fn browse_mods(source: &str, sort: &str, query: &str, page: u32) -> BrowsePage {
    let page = page.max(1);
    let mut items = Vec::new();
    let mut has_more = false;
    let mut registry_error = None;
    let mut gamebanana_error = None;
    let mut featured_gb_ids = std::collections::HashSet::new();

    // Featured registry items are only fetched and resolved on page 1 (later pages avoid repeating profile requests;
    // the frontend deduplicates newly appended GameBanana items against page 1 by gamebanana_id).
    if (source == "all" || source == "registry") && page == 1 {
        match fetch_registry_mods() {
            Ok(regs) => {
                let mut resolved: Vec<BrowseModItem> = regs.iter().filter_map(resolve_registry_item).collect();
                let q = query.trim().to_ascii_lowercase();
                if !q.is_empty() {
                    resolved.retain(|m| {
                        m.name.to_ascii_lowercase().contains(&q)
                            || m.summary.to_ascii_lowercase().contains(&q)
                            || m.author.to_ascii_lowercase().contains(&q)
                    });
                }
                match sort {
                    "updated" | "newest" => resolved.sort_by_key(|a| std::cmp::Reverse(a.updated_at)),
                    "downloads" => resolved.sort_by_key(|a| std::cmp::Reverse(a.downloads.unwrap_or(0))),
                    _ => resolved.sort_by_key(|a| std::cmp::Reverse(a.likes.unwrap_or(0))),
                }
                // Only suppress a GameBanana index entry when its featured counterpart is actually included in results.
                for item in &resolved {
                    if let Some(gb_id) = &item.gamebanana_id {
                        featured_gb_ids.insert(gb_id.clone());
                    }
                }
                items.extend(resolved);
            }
            Err(e) => registry_error = Some(e),
        }
    }

    if source == "all" || source == "gamebanana" {
        match fetch_gamebanana_page(page, sort, query) {
            Ok((gb_items, more)) => {
                items.extend(gb_items.into_iter().filter(|it| !featured_gb_ids.contains(&it.id)));
                has_more = more;
            }
            Err(e) => gamebanana_error = Some(e),
        }
    }

    BrowsePage { items, has_more, page, registry_error, gamebanana_error }
}

/// Fetches full mod details (description, screenshots, downloadable files) for one mod.
pub fn fetch_mod_detail(source: &str, id: &str) -> Result<BrowseModDetail, String> {
    if source == "registry" {
        let regs = fetch_registry_mods()?;
        let m = regs.into_iter().find(|r| registry_mod_id(r) == id).ok_or_else(|| format!("Mod \"{id}\" not found in registry."))?;
        if let Some(gb_id) = m.gamebanana_id {
            let mut detail = fetch_mod_detail("gamebanana", &gb_id.to_string())?;
            detail.item.source = "registry".into();
            detail.item.id = registry_mod_id(&m);
            detail.item.gamebanana_id = Some(gb_id.to_string());
            if !m.name.trim().is_empty() {
                detail.item.name = m.name.trim().to_string();
            }
            if !m.summary.trim().is_empty() {
                detail.item.summary = m.summary.trim().to_string();
            }
            if !m.description.trim().is_empty() {
                detail.description = m.description.trim().to_string();
            }
            if let Some(cat) = non_empty_str(m.category.as_deref()) {
                detail.item.category = Some(cat);
            }
            return Ok(detail);
        }
        let item = resolve_registry_item(&m).ok_or_else(|| format!("Invalid registry entry \"{id}\"."))?;
        let screenshots: Vec<String> = m.screenshots.into_iter().filter(|u| u.starts_with("https://")).collect();
        let files: Vec<BrowseFile> = m
            .files
            .into_iter()
            .enumerate()
            .filter(|(_, f)| f.url.starts_with("https://"))
            .map(|(i, f)| BrowseFile {
                id: if f.id.is_empty() { format!("f-{i}") } else { f.id },
                name: f.name,
                url: f.url,
                size_bytes: f.size_bytes,
                sha256: non_empty_str(f.sha256.as_deref()),
                description: non_empty_str(f.description.as_deref()),
                added_at: f.added_at,
            })
            .collect();
        let description = if m.description.trim().is_empty() { m.summary } else { m.description };
        return Ok(BrowseModDetail { item, description, screenshots, files });
    }

    if !id.chars().all(|c| c.is_ascii_digit()) || id.is_empty() {
        return Err(format!("Invalid GameBanana mod ID: {id}"));
    }
    let url = format!("https://gamebanana.com/apiv11/Mod/{id}/ProfilePage");
    let text = curl_get_text(&url, 15)?;
    let r: Value = serde_json::from_str(&text).map_err(|e| format!("Invalid GameBanana profile response: {e}"))?;
    let mut item = parse_gb_record(&r).ok_or_else(|| "Could not parse GameBanana mod details.".to_string())?;
    let description =
        r.get("_sText").and_then(Value::as_str).map(html_to_plain_text).filter(|s| !s.is_empty()).unwrap_or_else(|| item.summary.clone());
    if item.summary.is_empty() {
        item.summary = description.lines().next().unwrap_or("").chars().take(180).collect();
    }

    let screenshots: Vec<String> = r
        .get("_aPreviewMedia")
        .and_then(|m| m.get("_aImages"))
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(|img| gb_image_url(img, false)).take(6).collect())
        .unwrap_or_default();

    let files: Vec<BrowseFile> = r
        .get("_aFiles")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|f| f.get("_bIsArchived").and_then(Value::as_bool) != Some(true))
                .filter_map(|f| {
                    let fid = f.get("_idRow")?.as_u64()?.to_string();
                    let name = f.get("_sFile")?.as_str()?.to_string();
                    let dl_url = f.get("_sDownloadUrl")?.as_str()?.to_string();
                    if !dl_url.starts_with("https://") {
                        return None;
                    }
                    Some(BrowseFile {
                        id: fid,
                        name,
                        url: dl_url,
                        size_bytes: f.get("_nFilesize").and_then(Value::as_u64).unwrap_or(0),
                        sha256: None,
                        description: non_empty_str(f.get("_sDescription").and_then(Value::as_str)),
                        added_at: f.get("_tsDateAdded").and_then(Value::as_u64).unwrap_or(0),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    Ok(BrowseModDetail { item, description, screenshots, files })
}

fn download_thumb_best_effort(url: &str, dir: &Path) -> Option<PathBuf> {
    if !url.starts_with("https://") {
        return None;
    }
    let ext = url
        .split('?')
        .next()
        .unwrap_or(url)
        .rsplit('.')
        .next()
        .map(|e| e.to_ascii_lowercase())
        .filter(|e| matches!(e.as_str(), "jpg" | "jpeg" | "png" | "webp"))
        .unwrap_or_else(|| "jpg".into());
    let dest = dir.join(format!("thumb.{ext}"));
    let mut cmd = curl();
    cmd.args(["--globoff", "--max-time", "12", "--max-filesize", &MAX_THUMB_DOWNLOAD_BYTES.to_string(), "-o"]);
    cmd.arg(&dest).arg(url);
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    if cmd.status().is_ok_and(|s| s.success()) && fs::metadata(&dest).is_ok_and(|m| m.len() > 0 && m.len() <= MAX_THUMB_DOWNLOAD_BYTES) {
        Some(dest)
    } else {
        let _ = fs::remove_file(&dest);
        None
    }
}

/// Atomically creates a private, uniquely named download directory inside `temp_dir()`.
fn make_private_download_dir() -> Result<PathBuf, String> {
    use std::time::UNIX_EPOCH;
    let base = std::env::temp_dir();
    let pid = std::process::id();
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    for _ in 0..16 {
        let seq = NEXT_DL_DIR.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let dir = base.join(format!("fefw-mod-dl-{pid}-{seq}-{nanos:x}"));
        match builder.create(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("Could not create download folder: {e}")),
        }
    }
    Err("Could not create a unique download folder.".into())
}

/// Downloads a remote mod archive (emitting progress via `on_progress`) + optional thumbnail,
/// verifies `sha256` if supplied, and inspects it into a Phase 2 install session.
pub fn download_and_inspect<F>(
    mods_dir: &Path,
    item: &BrowseModItem,
    file: &BrowseFile,
    main_bid: &str,
    mut on_progress: F,
) -> Result<InstallPreview, String>
where
    F: FnMut(DownloadProgress),
{
    ensure_https(&file.url)?;
    let dl_dir = make_private_download_dir()?;

    let ext = Path::new(&file.name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .filter(|e| matches!(e.as_str(), "zip" | "7z" | "rar"))
        .unwrap_or_else(|| "zip".into());
    let archive_path = dl_dir.join(format!("download.{ext}"));

    let mut cmd = curl();
    cmd.args([
        "--globoff",
        "--connect-timeout",
        "15",
        "--speed-limit",
        "1024",
        "--speed-time",
        "30",
        "--max-filesize",
        &MAX_ARCHIVE_DOWNLOAD_BYTES.to_string(),
        "-o",
    ]);
    cmd.arg(&archive_path).arg(&file.url);
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let _ = fs::remove_dir_all(&dl_dir);
            return Err(format!("Could not start download: {e}"));
        }
    };

    // Drain stderr on a background thread (capped at 8 KiB) so curl can never deadlock on a full pipe.
    let stderr_handle = child.stderr.take().map(|mut pipe| {
        std::thread::spawn(move || {
            use std::io::Read;
            let mut buf = Vec::new();
            let mut chunk = [0u8; 2048];
            while let Ok(n) = pipe.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                let room = 8192usize.saturating_sub(buf.len());
                if room > 0 {
                    buf.extend_from_slice(&chunk[..n.min(room)]);
                }
            }
            String::from_utf8_lossy(&buf).trim().to_string()
        })
    });

    on_progress(DownloadProgress { file_id: file.id.clone(), done: 0, total: file.size_bytes });
    let status = loop {
        let done = fs::metadata(&archive_path).map(|m| m.len()).unwrap_or(0);
        if done > MAX_ARCHIVE_DOWNLOAD_BYTES {
            let _ = child.kill();
            let _ = child.wait();
            if let Some(h) = stderr_handle {
                let _ = h.join();
            }
            let _ = fs::remove_dir_all(&dl_dir);
            return Err("Downloaded file exceeds the maximum allowed size.".into());
        }
        on_progress(DownloadProgress { file_id: file.id.clone(), done, total: file.size_bytes.max(done) });
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => std::thread::sleep(Duration::from_millis(100)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                if let Some(h) = stderr_handle {
                    let _ = h.join();
                }
                let _ = fs::remove_dir_all(&dl_dir);
                return Err(format!("Download error: {e}"));
            }
        }
    };

    let stderr = stderr_handle.and_then(|h| h.join().ok()).unwrap_or_default();
    if !status.success() {
        let _ = fs::remove_dir_all(&dl_dir);
        return Err(if stderr.is_empty() { format!("Download failed ({status})") } else { stderr });
    }

    let final_size = fs::metadata(&archive_path).map(|m| m.len()).unwrap_or(0);
    on_progress(DownloadProgress { file_id: file.id.clone(), done: final_size, total: final_size });

    if let Some(want_sha) = &file.sha256 {
        let got = sha256_file(&archive_path).map_err(|e| {
            let _ = fs::remove_dir_all(&dl_dir);
            format!("Could not verify download checksum: {e}")
        })?;
        if !got.eq_ignore_ascii_case(want_sha.trim()) {
            let _ = fs::remove_dir_all(&dl_dir);
            return Err("Downloaded file failed SHA-256 verification.".into());
        }
    }

    let thumb_path = item.thumbnail_url.as_deref().and_then(|u| download_thumb_best_effort(u, &dl_dir));

    let remote = RemoteMeta {
        name: item.name.clone(),
        version: item.version.clone(),
        author: Some(item.author.clone()),
        description: if item.summary.is_empty() { None } else { Some(item.summary.clone()) },
        source: ModSource {
            kind: item.source.clone(),
            id: item.id.clone(),
            gamebanana_id: item.gamebanana_id.clone(),
            catalog_version: item.version.clone(),
            page_url: if item.page_url.is_empty() { None } else { Some(item.page_url.clone()) },
            file_id: Some(file.id.clone()),
            updated_at: Some(item.updated_at),
        },
        thumb_path,
        download_temp_dir: Some(dl_dir.clone()),
    };

    match mod_install::inspect_source_with_remote(mods_dir, &archive_path, Some(remote), main_bid) {
        Ok(preview) => Ok(preview),
        Err(e) => {
            let _ = fs::remove_dir_all(&dl_dir);
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_html_to_clean_plain_text() {
        let html = "<p>Hello &amp; <b>world</b>!</p><p>Second<br>line &quot;quoted&quot;</p>";
        assert_eq!(html_to_plain_text(html), "Hello & world!\nSecond\nline \"quoted\"");
        assert_eq!(html_to_plain_text("&lt;img src=x onerror=alert(1)&gt; safe"), "safe");
        assert_eq!(html_to_plain_text("2 &lt; 3"), "2 < 3");
    }

    #[test]
    fn parses_gamebanana_record() {
        let sample: Value = serde_json::from_str(
            r#"{
                "_idRow": 739407,
                "_sName": "FEFW Character Editor",
                "_sProfileUrl": "https://gamebanana.com/mods/739407",
                "_sVersion": "1.0",
                "_tsDateUpdated": 1794960048,
                "_nLikeCount": 26,
                "_nViewCount": 5609,
                "_bIsObsolete": false,
                "_aSubmitter": { "_sName": "worldofpain" },
                "_aRootCategory": { "_sName": "Other/Misc" },
                "_aPreviewMedia": {
                    "_aImages": [{
                        "_sBaseUrl": "https://images.gamebanana.com/img/ss/mods",
                        "_sFile530": "530-90_abc.jpg"
                    }]
                }
            }"#,
        )
        .unwrap();
        let item = parse_gb_record(&sample).unwrap();
        assert_eq!(item.source, "gamebanana");
        assert_eq!(item.id, "739407");
        assert_eq!(item.name, "FEFW Character Editor");
        assert_eq!(item.author, "worldofpain");
        assert_eq!(item.version.as_deref(), Some("1.0"));
        assert_eq!(item.thumbnail_url.as_deref(), Some("https://images.gamebanana.com/img/ss/mods/530-90_abc.jpg"));
    }

    #[test]
    fn rejects_non_https_urls() {
        assert!(ensure_https("https://gamebanana.com/dl/1").is_ok());
        assert!(ensure_https("http://gamebanana.com/dl/1").is_err());
        assert!(ensure_https("file:///etc/passwd").is_err());
    }

    #[test]
    fn parses_gamebanana_featured_registry_entry() {
        let idx: RegistryIndex = serde_json::from_str(r#"{"version":1,"mods":[{"gamebanana_id":745602}]}"#).unwrap();
        assert_eq!(idx.mods.len(), 1);
        assert_eq!(idx.mods[0].gamebanana_id, Some(745602));
        assert_eq!(registry_mod_id(&idx.mods[0]), "gb-745602");
    }
}
