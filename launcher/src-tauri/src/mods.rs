//! Local mod manager: scans `<run folder>/mods`, detects content types and RomFS conflicts,
//! toggles mods via the runtime's `_` / `-` folder prefix, reorders top-level mods with numeric
//! prefixes (`01-`, `02-`, ...), and deletes mods.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::SystemTime;

/// Serializes all in-process mod folder mutations (`toggle`, `reorder`, `delete`, `install`) across page visits.
pub fn write_lock() -> MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(())).lock().unwrap_or_else(|e| e.into_inner())
}

use serde::{Deserialize, Serialize};

use crate::setup::{self, Paths, PROGRAM_ID};

/// Maximum number of conflicting file paths included per conflict group in the UI payload.
const MAX_CONFLICT_FILES: usize = 50;

#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct ConflictGroup {
    /// Relative folder of the other mod involved in the conflict.
    pub mod_folder: String,
    /// Display name of the other mod.
    pub mod_name: String,
    /// Up to `MAX_CONFLICT_FILES` conflicting RomFS paths (`romfs/...`).
    pub files: Vec<String>,
    /// Total number of conflicting files between these two mods.
    pub total_files: usize,
}

/// Maximum thumbnail file size loaded into the UI as a data URI (2 MiB).
const MAX_THUMB_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ModSource {
    /// "gamebanana" or "registry"
    pub kind: String,
    pub id: String,
    #[serde(default)]
    pub gamebanana_id: Option<String>,
    #[serde(default)]
    pub catalog_version: Option<String>,
    #[serde(default)]
    pub page_url: Option<String>,
    #[serde(default)]
    pub file_id: Option<String>,
    #[serde(default)]
    pub updated_at: Option<u64>,
}

#[derive(Serialize, Clone, Debug)]
pub struct ModEntry {
    /// Relative path under `mods/` using forward slashes (e.g. `01-60fps` or `_04-camera`).
    pub folder: String,
    /// Human-friendly display name (from optional `mod.json`, else derived from folder name).
    pub name: String,
    /// Whether the mod is enabled (no path component starts with `-` or `_`).
    pub enabled: bool,
    /// True when the mod sits directly under `mods/` (can be reordered with numeric prefixes).
    pub top_level: bool,
    pub has_romfs: bool,
    pub has_dll: bool,
    pub has_patch: bool,
    pub has_sites: bool,
    pub file_count: u64,
    pub size_bytes: u64,
    /// Optional metadata from `<mod>/mod.json`.
    pub version: Option<String>,
    pub author: Option<String>,
    pub description: Option<String>,
    /// Optional remote catalog origin recorded in `mod.json`.
    pub source: Option<ModSource>,
    /// Local thumbnail (`thumb.{jpg,jpeg,png,webp}` or `icon.*`) encoded as a `data:` URI.
    pub thumb_data_url: Option<String>,
    /// True when this enabled mod has hook sites or ExeFS patches not reflected in the current build.
    pub needs_rebuild: bool,
    /// Validation error from `exefs/*.sites`, if any.
    pub sites_error: Option<String>,
    /// Incompatible emulator-only Switch NSO filenames inside `exefs/` (e.g. `sdk`, `subsdk9`), when Set up would reject the mod.
    pub switch_nso_files: Vec<String>,
    /// Enabled mods that load later and override files in this mod.
    pub overridden_by: Vec<ConflictGroup>,
    /// Earlier enabled mods whose files this mod overrides.
    pub overrides: Vec<ConflictGroup>,
}

#[derive(Serialize, Clone, Debug)]
pub struct ModsSnapshot {
    pub mods_dir: String,
    pub dll_mods: bool,
    pub rebuild_needed: bool,
    pub exe_exists: bool,
    pub mods: Vec<ModEntry>,
}

#[derive(Deserialize, Default)]
struct ModManifest {
    name: Option<String>,
    version: Option<String>,
    author: Option<String>,
    description: Option<String>,
    source: Option<ModSource>,
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 { TABLE[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[(n & 63) as usize] as char } else { '=' });
    }
    out
}

/// Loads `<mod>/thumb.{jpg,jpeg,png,webp}` or `icon.*` as a `data:` URI (capped at `MAX_THUMB_BYTES`).
fn read_thumb_data_url(dir: &Path) -> Option<String> {
    const NAMES: &[(&str, &str)] = &[
        ("thumb.jpg", "image/jpeg"),
        ("thumb.jpeg", "image/jpeg"),
        ("thumb.png", "image/png"),
        ("thumb.webp", "image/webp"),
        ("icon.png", "image/png"),
        ("icon.jpg", "image/jpeg"),
        ("icon.jpeg", "image/jpeg"),
        ("icon.webp", "image/webp"),
    ];
    for (file, mime) in NAMES {
        let p = dir.join(file);
        let Ok(meta) = fs::metadata(&p) else { continue };
        if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_THUMB_BYTES {
            continue;
        }
        if let Ok(bytes) = fs::read(&p) {
            return Some(format!("data:{mime};base64,{}", base64_encode(&bytes)));
        }
    }
    None
}

struct DiscoveredMod {
    folder: String,
    path: PathBuf,
    enabled: bool,
    top_level: bool,
    sort_key: String,
}

/// Strips a single leading disable marker (`_` or `-`) from a folder segment.
fn strip_disable_prefix(name: &str) -> &str {
    name.strip_prefix('_').or_else(|| name.strip_prefix('-')).unwrap_or(name)
}

/// Strips a leading numeric order prefix like `01-` or `02_` from a folder stem (if something remains).
fn strip_order_prefix(name: &str) -> &str {
    let bytes = name.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i > 0 && i < bytes.len() && matches!(bytes[i], b'-' | b'_') {
        let rest = &name[i + 1..];
        if !rest.is_empty() {
            return rest;
        }
    }
    name
}

/// Derives a display name from a mod's relative folder path when no `mod.json` name is present.
fn display_name_from_folder(folder: &str) -> String {
    let leaf = folder.rsplit('/').next().unwrap_or(folder);
    let cleaned = strip_order_prefix(strip_disable_prefix(leaf));
    if cleaned.is_empty() {
        leaf.to_string()
    } else {
        cleaned.to_string()
    }
}

/// Sort key that ignores a leading `_`/`-` disable prefix on each segment so toggling a mod keeps it in place.
fn sort_key_for(folder: &str) -> String {
    folder.split('/').map(|seg| strip_disable_prefix(seg).to_lowercase()).collect::<Vec<_>>().join("/")
}

fn is_other_title_id(folder: &str) -> bool {
    let check = strip_disable_prefix(folder);
    check.len() == 16 && check.chars().all(|c| c.is_ascii_hexdigit()) && u64::from_str_radix(check, 16).ok() != Some(PROGRAM_ID)
}

fn discover_mods(root: &Path) -> Vec<DiscoveredMod> {
    fn walk(d: &Path, rel: &str, depth: u32, disabled: bool, out: &mut Vec<DiscoveredMod>) {
        if depth > 0 && (d.join("romfs").is_dir() || d.join("exefs").is_dir()) {
            out.push(DiscoveredMod {
                folder: rel.to_string(),
                path: d.to_path_buf(),
                enabled: !disabled,
                top_level: depth == 1,
                sort_key: sort_key_for(rel),
            });
            return;
        }
        if depth >= 4 {
            return;
        }
        let Ok(rd) = fs::read_dir(d) else { return };
        let mut subs: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
        subs.sort();
        for sub in subs {
            let Some(name) = sub.file_name().map(|n| n.to_string_lossy().into_owned()) else { continue };
            if name.is_empty() || name.starts_with('.') {
                continue;
            }
            if is_other_title_id(&name) {
                continue;
            }
            let seg_disabled = disabled || name.starts_with(['-', '_']);
            let joined = if rel.is_empty() { name } else { format!("{rel}/{name}") };
            walk(&sub, &joined, depth + 1, seg_disabled, out);
        }
    }
    let mut out = Vec::new();
    if root.is_dir() {
        walk(root, "", 0, false, &mut out);
    }
    out.sort_by(|a, b| a.sort_key.cmp(&b.sort_key).then_with(|| a.folder.to_lowercase().cmp(&b.folder.to_lowercase())));
    out
}

fn read_manifest(dir: &Path) -> ModManifest {
    let Ok(text) = fs::read_to_string(dir.join("mod.json")) else { return ModManifest::default() };
    serde_json::from_str(&text).unwrap_or_default()
}

fn non_empty(s: Option<String>) -> Option<String> {
    s.map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

struct ExefsInfo {
    has_dll: bool,
    has_patch: bool,
    has_sites: bool,
    newest_patch_mtime: Option<SystemTime>,
    switch_nso_files: Vec<String>,
}

fn inspect_exefs(dir: &Path, main_bid: &str) -> ExefsInfo {
    let mut info = ExefsInfo { has_dll: false, has_patch: false, has_sites: false, newest_patch_mtime: None, switch_nso_files: Vec::new() };
    let Ok(rd) = fs::read_dir(dir.join("exefs")) else { return info };
    let mut has_matching_patch = false;
    let mut nso_files = Vec::new();
    for e in rd.flatten() {
        let p = e.path();
        if !p.is_file() {
            continue;
        }
        let ext = p.extension().and_then(|x| x.to_str()).unwrap_or("").to_ascii_lowercase();
        match ext.as_str() {
            "dll" => info.has_dll = true,
            "ips" | "pchtxt" => {
                info.has_patch = true;
                if setup::patch_matches_build(&p, main_bid) {
                    has_matching_patch = true;
                }
                if let Ok(m) = e.metadata().and_then(|m| m.modified()) {
                    if info.newest_patch_mtime.is_none_or(|cur| m > cur) {
                        info.newest_patch_mtime = Some(m);
                    }
                }
            }
            "sites" => info.has_sites = true,
            _ => {
                if setup::is_switch_nso_file(&p) {
                    if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                        nso_files.push(name.to_string());
                    }
                }
            }
        }
    }
    if !nso_files.is_empty() && (has_matching_patch || !info.has_dll) {
        nso_files.sort_by_key(|s| s.to_ascii_lowercase());
        info.switch_nso_files = nso_files;
    }
    info
}

fn walk_stats_and_romfs(dir: &Path, collect_romfs: bool) -> (u64, u64, Vec<(String, String)>) {
    fn walk(root: &Path, cur: &Path, in_romfs: bool, files: &mut u64, bytes: &mut u64, romfs_paths: &mut Vec<(String, String)>) {
        let Ok(rd) = fs::read_dir(cur) else { return };
        for e in rd.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            let p = e.path();
            if ft.is_dir() {
                walk(root, &p, in_romfs, files, bytes, romfs_paths);
            } else if ft.is_file() {
                *files += 1;
                if let Ok(m) = e.metadata() {
                    *bytes += m.len();
                }
                if in_romfs {
                    if let Ok(rel) = p.strip_prefix(root) {
                        let display = format!("romfs/{}", rel.to_string_lossy().replace('\\', "/"));
                        let key = display.to_ascii_lowercase();
                        romfs_paths.push((key, display));
                    }
                }
            }
        }
    }
    let mut files = 0u64;
    let mut bytes = 0u64;
    let mut romfs_paths = Vec::new();
    let romfs_dir = dir.join("romfs");
    if let Ok(rd) = fs::read_dir(dir) {
        for e in rd.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            let p = e.path();
            if ft.is_dir() {
                let is_romfs = collect_romfs && p == romfs_dir;
                walk(&romfs_dir, &p, is_romfs, &mut files, &mut bytes, &mut romfs_paths);
            } else if ft.is_file() {
                files += 1;
                if let Ok(m) = e.metadata() {
                    bytes += m.len();
                }
            }
        }
    }
    (files, bytes, romfs_paths)
}

/// Reads `[fs] dll_mods` from `<game_dir>/fefw.ini` (defaults to true, matching the runtime).
pub fn read_dll_mods(game_dir: &Path) -> bool {
    let dump = crate::settings::read(game_dir);
    let Some(val) = dump.game.get("fs.dll_mods") else { return true };
    !matches!(val.trim().to_ascii_lowercase().as_str(), "false" | "0" | "no" | "off")
}

/// Writes `[fs] dll_mods` to `<game_dir>/fefw.ini`.
pub fn set_dll_mods(game_dir: &Path, enabled: bool) -> Result<(), String> {
    crate::settings::apply(
        game_dir,
        &[crate::settings::Edit {
            file: "game".into(),
            section: "fs".into(),
            key: "dll_mods".into(),
            value: if enabled { "true" } else { "false" }.into(),
        }],
    )
}

/// Scans `mods_dir` and returns the full Mod Manager snapshot.
pub fn list_mods(game_dir: &Path, setup_paths: Option<&Paths>) -> ModsSnapshot {
    let mods_dir = game_dir.join("mods");
    let dll_mods = read_dll_mods(game_dir);
    let discovered = discover_mods(&mods_dir);

    let header = setup_paths.and_then(setup::main_header);
    let main_bid = setup::main_build_id_for_game(game_dir, setup_paths);
    let exe_path = setup_paths.map(|p| p.exe());
    let exe_exists = exe_path.as_ref().is_some_and(|p| p.is_file());
    let exe_mtime = exe_path.as_ref().and_then(|p| fs::metadata(p).ok().and_then(|m| m.modified().ok()));
    let lifted_sites: Option<HashSet<(String, u64)>> = exe_path
        .as_ref()
        .filter(|p| p.is_file())
        .and_then(|p| setup::read_site_list(&p.with_extension("sites")))
        .map(|(_, s)| s.into_iter().collect());

    let mut entries = Vec::with_capacity(discovered.len());
    // Per-mod RomFS files for conflict resolution: (mod_index, Vec<(lower_key, display_path)>)
    let mut romfs_by_mod: Vec<(usize, Vec<(String, String)>)> = Vec::new();
    let mut any_enabled_patch_newer = false;
    let mut any_enabled_missing_sites = false;

    for (idx, dm) in discovered.into_iter().enumerate() {
        let has_romfs = dm.path.join("romfs").is_dir();
        let exefs = inspect_exefs(&dm.path, &main_bid);
        let manifest = read_manifest(&dm.path);
        let name = non_empty(manifest.name).unwrap_or_else(|| display_name_from_folder(&dm.folder));

        let (file_count, size_bytes, romfs_paths) = walk_stats_and_romfs(&dm.path, dm.enabled && has_romfs);
        if dm.enabled && !romfs_paths.is_empty() {
            romfs_by_mod.push((idx, romfs_paths));
        }

        let mut sites_error = None;
        let mut needs_rebuild = false;

        if exefs.has_sites {
            match setup::validate_mod_sites_dir(&dm.folder, &dm.path, header.as_ref()) {
                Err(err) => sites_error = Some(err),
                Ok(sites) => {
                    if dm.enabled {
                        if let Some(lifted) = &lifted_sites {
                            if sites.iter().any(|(_, _, kind, addr)| !lifted.contains(&(kind.clone(), *addr))) {
                                needs_rebuild = true;
                                any_enabled_missing_sites = true;
                            }
                        }
                    }
                }
            }
        }

        if dm.enabled && exefs.has_patch && exe_exists {
            if let (Some(pm), Some(em)) = (exefs.newest_patch_mtime, exe_mtime) {
                if pm > em {
                    needs_rebuild = true;
                    any_enabled_patch_newer = true;
                }
            }
        }

        entries.push(ModEntry {
            folder: dm.folder,
            name,
            enabled: dm.enabled,
            top_level: dm.top_level,
            has_romfs,
            has_dll: exefs.has_dll,
            has_patch: exefs.has_patch,
            has_sites: exefs.has_sites,
            file_count,
            size_bytes,
            version: non_empty(manifest.version),
            author: non_empty(manifest.author),
            description: non_empty(manifest.description),
            source: manifest.source,
            thumb_data_url: read_thumb_data_url(&dm.path),
            needs_rebuild,
            sites_error,
            switch_nso_files: exefs.switch_nso_files,
            overridden_by: Vec::new(),
            overrides: Vec::new(),
        });
    }

    // Compute RomFS conflicts across enabled mods (later mod in list wins).
    // Map: lower_key -> Vec<(mod_idx, display_path)> in load order.
    let mut owners: HashMap<String, Vec<(usize, String)>> = HashMap::new();
    for (idx, paths) in romfs_by_mod {
        for (key, display) in paths {
            owners.entry(key).or_default().push((idx, display));
        }
    }

    // (loser_idx, winner_idx) -> Vec<display_path>
    let mut pair_files: BTreeMap<(usize, usize), Vec<String>> = BTreeMap::new();
    for (_, list) in owners {
        if list.len() < 2 {
            continue;
        }
        let &(winner_idx, _) = list.last().unwrap();
        for (loser_idx, display) in &list[..list.len() - 1] {
            if *loser_idx != winner_idx {
                pair_files.entry((*loser_idx, winner_idx)).or_default().push(display.clone());
            }
        }
    }

    for ((loser_idx, winner_idx), mut files) in pair_files {
        files.sort();
        let total_files = files.len();
        files.truncate(MAX_CONFLICT_FILES);

        let winner_folder = entries[winner_idx].folder.clone();
        let winner_name = entries[winner_idx].name.clone();
        let loser_folder = entries[loser_idx].folder.clone();
        let loser_name = entries[loser_idx].name.clone();

        entries[loser_idx].overridden_by.push(ConflictGroup { mod_folder: winner_folder, mod_name: winner_name, files: files.clone(), total_files });
        entries[winner_idx].overrides.push(ConflictGroup { mod_folder: loser_folder, mod_name: loser_name, files, total_files });
    }

    let rebuild_needed = if exe_exists {
        if let Some(p) = setup_paths {
            if p.package.is_some() {
                !setup::package_build_ok(p)
            } else {
                any_enabled_missing_sites || any_enabled_patch_newer || !setup::mods_missing_sites(p).is_empty()
            }
        } else {
            false
        }
    } else {
        false
    };

    ModsSnapshot { mods_dir: crate::dump::fwd(&mods_dir), dll_mods, rebuild_needed, exe_exists, mods: entries }
}

/// Validates that `folder` is a clean relative path staying inside `mods_dir`.
fn resolve_mod_path(mods_dir: &Path, folder: &str) -> Result<PathBuf, String> {
    if folder.is_empty() {
        return Err("Mod folder name cannot be empty.".into());
    }
    let rel = Path::new(folder);
    let mut clean = PathBuf::new();
    for c in rel.components() {
        match c {
            Component::Normal(s) => clean.push(s),
            _ => return Err(format!("Invalid mod path: {folder}")),
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(format!("Invalid mod path: {folder}"));
    }
    let full = mods_dir.join(&clean);
    if !full.is_dir() {
        return Err(format!("Mod folder not found: {folder}"));
    }
    let canon_root = fs::canonicalize(mods_dir).map_err(|e| format!("Cannot access mods folder: {e}"))?;
    let canon_full = fs::canonicalize(&full).map_err(|e| format!("Cannot access mod folder {folder}: {e}"))?;
    if !canon_full.starts_with(&canon_root) || canon_full == canon_root {
        return Err(format!("Mod path escapes the mods folder: {folder}"));
    }
    Ok(full)
}

/// Toggles a mod on or off by adding/removing a leading `_` (or stripping `-`) on its folder name.
pub fn toggle_mod(mods_dir: &Path, folder: &str, enable: bool) -> Result<String, String> {
    let full = resolve_mod_path(mods_dir, folder)?;
    let parent = full.parent().ok_or_else(|| format!("Invalid mod path: {folder}"))?;
    let leaf = full.file_name().and_then(|n| n.to_str()).ok_or_else(|| format!("Invalid mod folder name: {folder}"))?;

    let new_leaf = if enable {
        let stripped = strip_disable_prefix(leaf);
        if stripped == leaf {
            // If an ancestor was disabled, we cannot enable just the child without renaming the ancestor.
            if folder.split('/').any(|s| s.starts_with(['_', '-'])) {
                return Err("This mod is inside a disabled parent folder. Rename the parent folder in the mods directory to enable it.".into());
            }
            return Ok(folder.to_string());
        }
        stripped.to_string()
    } else if leaf.starts_with(['_', '-']) {
        return Ok(folder.to_string());
    } else {
        format!("_{leaf}")
    };

    let target = parent.join(&new_leaf);
    if target.exists() {
        return Err(format!("Cannot rename: \"{new_leaf}\" already exists."));
    }
    fs::rename(&full, &target).map_err(|e| format!("Could not rename {folder}: {e}"))?;

    let new_rel = match folder.rsplit_once('/') {
        Some((prefix, _)) => format!("{prefix}/{new_leaf}"),
        None => new_leaf,
    };
    Ok(new_rel)
}

/// Reorders top-level mods by applying zero-padded numeric prefixes (`01-`, `02-`, ...) while preserving
/// each mod's enabled/disabled `_` prefix. Uses a two-phase rename to avoid collisions.
pub fn reorder_top_level(mods_dir: &Path, ordered_folders: &[String]) -> Result<(), String> {
    reorder_top_level_mapped(mods_dir, ordered_folders).map(|_| ())
}

/// Same as `reorder_top_level`, returning the old-to-new folder name mapping for every entry in `ordered_folders`.
pub fn reorder_top_level_mapped(mods_dir: &Path, ordered_folders: &[String]) -> Result<BTreeMap<String, String>, String> {
    if ordered_folders.is_empty() {
        return Ok(BTreeMap::new());
    }
    let mut seen = HashSet::new();
    for f in ordered_folders {
        if f.contains('/') || f.contains('\\') {
            return Err(format!("Only top-level mods can be reordered ({f})."));
        }
        if !seen.insert(f.as_str()) {
            return Err(format!("Duplicate mod in reorder list: {f}"));
        }
        resolve_mod_path(mods_dir, f)?;
    }

    let width = if ordered_folders.len() >= 100 { 3 } else { 2 };
    let mut plan: Vec<(PathBuf, PathBuf)> = Vec::with_capacity(ordered_folders.len());
    let mut renames: BTreeMap<String, String> = BTreeMap::new();
    let mut targets_lower = HashSet::new();

    for (i, folder) in ordered_folders.iter().enumerate() {
        let disabled = folder.starts_with(['_', '-']);
        let stem = strip_order_prefix(strip_disable_prefix(folder));
        let stem = if stem.is_empty() { strip_disable_prefix(folder) } else { stem };
        let prefix = if disabled { "_" } else { "" };
        let new_name = format!("{prefix}{:0width$}-{stem}", i + 1);
        if !targets_lower.insert(new_name.to_ascii_lowercase()) {
            return Err(format!("Name collision while reordering: {new_name}"));
        }
        renames.insert(folder.clone(), new_name.clone());
        let from = mods_dir.join(folder);
        let to = mods_dir.join(&new_name);
        if from != to {
            plan.push((from, to));
        }
    }

    if plan.is_empty() {
        return Ok(renames);
    }

    // Check that no target collides with an unrelated directory outside the rename set.
    let sources_lower: HashSet<String> =
        plan.iter().filter_map(|(from, _)| from.file_name().map(|n| n.to_string_lossy().to_ascii_lowercase())).collect();
    for (_, to) in &plan {
        if to.exists() {
            let name_lower = to.file_name().map(|n| n.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
            if !sources_lower.contains(&name_lower) {
                return Err(format!("Cannot reorder: \"{}\" already exists.", to.file_name().unwrap_or_default().to_string_lossy()));
            }
        }
    }

    // Phase 1: move to temporary names so swaps and case-only renames never collide.
    let pid = std::process::id();
    let mut temps: Vec<(PathBuf, PathBuf, PathBuf)> = Vec::with_capacity(plan.len());
    for (idx, (from, to)) in plan.into_iter().enumerate() {
        let tmp = mods_dir.join(format!(".fefw-reorder-{pid}-{idx}"));
        if let Err(e) = fs::rename(&from, &tmp) {
            // Roll back any already-moved temp dirs.
            for (orig, t, _) in temps.into_iter().rev() {
                let _ = fs::rename(&t, &orig);
            }
            return Err(format!("Could not reorder mods: {e}"));
        }
        temps.push((from, tmp, to));
    }

    // Phase 2: move temporary names to their final destinations.
    for (idx, (_, tmp, to)) in temps.iter().enumerate() {
        if let Err(e) = fs::rename(tmp, to) {
            // Move already-completed destinations back to their temporary names first so they cannot
            // block restoring another mod's original name, then restore every original name.
            for (_, t, dst) in temps[..idx].iter().rev() {
                let _ = fs::rename(dst, t);
            }
            for (orig, t, _) in temps.iter().rev() {
                let _ = fs::rename(t, orig);
            }
            return Err(format!("Could not finish reordering mods: {e}"));
        }
    }

    Ok(renames)
}

/// Deletes a mod directory after verifying it is a valid mod inside `mods_dir`.
pub fn delete_mod(mods_dir: &Path, folder: &str) -> Result<(), String> {
    let full = resolve_mod_path(mods_dir, folder)?;
    if !full.join("romfs").is_dir() && !full.join("exefs").is_dir() {
        return Err(format!("\"{folder}\" does not look like a mod folder (missing romfs/ or exefs/)."));
    }
    fs::remove_dir_all(&full).map_err(|e| format!("Could not delete {folder}: {e}"))
}

/// Opens a single mod's folder in the system file manager.
pub fn open_mod_dir(mods_dir: &Path, folder: &str) -> Result<(), String> {
    let full = resolve_mod_path(mods_dir, folder)?;
    crate::play::open_with_shell(&full)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mktemp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("fefw_mods_{tag}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("mods")).unwrap();
        dir
    }

    #[test]
    fn scans_types_conflicts_and_disabled_mods() {
        let base = mktemp("scan");
        let mods = base.join("mods");

        // Mod 1: romfs with two files + mod.json
        fs::create_dir_all(mods.join("01-hd-ui/romfs/ui")).unwrap();
        fs::write(mods.join("01-hd-ui/romfs/ui/a.bin"), b"1234").unwrap();
        fs::write(mods.join("01-hd-ui/romfs/ui/b.bin"), b"5678").unwrap();
        fs::write(mods.join("01-hd-ui/mod.json"), r#"{"name":"HD UI","version":"1.2.0","author":"CrestWorks"}"#).unwrap();

        // Mod 2: romfs overlapping b.bin + dll
        fs::create_dir_all(mods.join("02-combat/romfs/ui")).unwrap();
        fs::create_dir_all(mods.join("02-combat/exefs")).unwrap();
        fs::write(mods.join("02-combat/romfs/ui/b.bin"), b"override").unwrap();
        fs::write(mods.join("02-combat/exefs/combat.dll"), b"dll").unwrap();

        // Mod 3: disabled with invalid .sites
        fs::create_dir_all(mods.join("_03-camera/exefs")).unwrap();
        fs::write(mods.join("_03-camera/exefs/camera.sites"), "bad line without nsobid\n").unwrap();

        // Hidden folder and other title ID should be ignored
        fs::create_dir_all(mods.join(".hidden/romfs")).unwrap();
        fs::create_dir_all(mods.join("0100000000010000/other/romfs")).unwrap();

        let snap = list_mods(&base, None);
        assert_eq!(snap.mods.len(), 3);
        assert!(snap.dll_mods);

        let m0 = &snap.mods[0];
        assert_eq!(m0.name, "HD UI");
        assert_eq!(m0.version.as_deref(), Some("1.2.0"));
        assert!(m0.enabled && m0.has_romfs && !m0.has_dll);
        assert_eq!(m0.overridden_by.len(), 1);
        assert_eq!(m0.overridden_by[0].mod_folder, "02-combat");
        assert_eq!(m0.overridden_by[0].files, vec!["romfs/ui/b.bin"]);

        let m1 = &snap.mods[1];
        assert_eq!(m1.name, "combat");
        assert!(m1.enabled && m1.has_romfs && m1.has_dll);
        assert_eq!(m1.overrides.len(), 1);
        assert_eq!(m1.overrides[0].mod_folder, "01-hd-ui");

        let m2 = &snap.mods[2];
        assert_eq!(m2.name, "camera");
        assert!(!m2.enabled && m2.has_sites);
        assert!(m2.sites_error.is_some());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn toggle_and_reorder_preserve_state() {
        let base = mktemp("reorder");
        let mods = base.join("mods");

        fs::create_dir_all(mods.join("alpha/romfs")).unwrap();
        fs::create_dir_all(mods.join("beta/romfs")).unwrap();
        fs::create_dir_all(mods.join("_gamma/exefs")).unwrap();

        // Toggle alpha off -> _alpha
        let renamed = toggle_mod(&mods, "alpha", false).unwrap();
        assert_eq!(renamed, "_alpha");
        assert!(mods.join("_alpha").is_dir());

        // Toggle _gamma on -> gamma
        let renamed = toggle_mod(&mods, "_gamma", true).unwrap();
        assert_eq!(renamed, "gamma");
        assert!(mods.join("gamma").is_dir());

        // Reorder: gamma, _alpha, beta
        reorder_top_level(&mods, &["gamma".into(), "_alpha".into(), "beta".into()]).unwrap();
        assert!(mods.join("01-gamma").is_dir());
        assert!(mods.join("_02-alpha").is_dir());
        assert!(mods.join("03-beta").is_dir());

        // Swap 01-gamma and 03-beta
        reorder_top_level(&mods, &["03-beta".into(), "_02-alpha".into(), "01-gamma".into()]).unwrap();
        assert!(mods.join("01-beta").is_dir());
        assert!(mods.join("_02-alpha").is_dir());
        assert!(mods.join("03-gamma").is_dir());

        // Delete 03-gamma
        delete_mod(&mods, "03-gamma").unwrap();
        assert!(!mods.join("03-gamma").exists());

        // Reject path traversal
        assert!(delete_mod(&mods, "../mods").is_err());

        // Reject symlinked mod directory escaping mods_dir
        #[cfg(unix)]
        {
            let outside = base.join("outside_mod");
            fs::create_dir_all(outside.join("romfs")).unwrap();
            std::os::unix::fs::symlink(&outside, mods.join("linked_outside")).unwrap();
            assert!(delete_mod(&mods, "linked_outside").is_err());
            assert!(toggle_mod(&mods, "linked_outside", false).is_err());
            assert!(outside.join("romfs").is_dir());
        }

        // Global dll_mods toggle in fefw.ini
        assert!(read_dll_mods(&base));
        set_dll_mods(&base, false).unwrap();
        assert!(!read_dll_mods(&base));
        set_dll_mods(&base, true).unwrap();
        assert!(read_dll_mods(&base));

        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reorder_rolls_back_completely_when_final_rename_fails() {
        let base = mktemp("rollback");
        let mods = base.join("mods");

        // `01-a` will move to `02-a`? No: put `02-short` first so its destination `01-short` succeeds,
        // and put a 255-byte folder second so adding `02-` exceeds NAME_MAX (255) and fails in phase 2.
        let long_name = "x".repeat(255);
        fs::create_dir_all(mods.join("02-short/romfs")).unwrap();
        fs::create_dir_all(mods.join(&long_name).join("romfs")).unwrap();

        let err = reorder_top_level(&mods, &["02-short".into(), long_name.clone()]);
        assert!(err.is_err());

        // Both original directories must be restored and no hidden .fefw-reorder-* folders left behind.
        assert!(mods.join("02-short/romfs").is_dir());
        assert!(mods.join(&long_name).join("romfs").is_dir());
        assert!(!mods.join("01-short").exists());
        let leftovers: Vec<_> =
            fs::read_dir(&mods).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with(".fefw-reorder-")).collect();
        assert!(leftovers.is_empty(), "leftover temp dirs: {leftovers:?}");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn flags_emulator_only_switch_nso_mods() {
        let base = mktemp("switch_nso");
        let mods = base.join("mods");
        // Write a synthetic exefs/main NSO header with build ID DB93B0125F4850601D61C3EDDE012F8EB2ECFE77.
        let main_bid = "DB93B0125F4850601D61C3EDDE012F8EB2ECFE77";
        let mut main_head = vec![0u8; 0x100];
        main_head[0..4].copy_from_slice(b"NSO0");
        let bid_bytes: [u8; 20] =
            [0xDB, 0x93, 0xB0, 0x12, 0x5F, 0x48, 0x50, 0x60, 0x1D, 0x61, 0xC3, 0xED, 0xDE, 0x01, 0x2F, 0x8E, 0xB2, 0xEC, 0xFE, 0x77];
        main_head[0x40..0x54].copy_from_slice(&bid_bytes);
        fs::create_dir_all(base.join("exefs")).unwrap();
        fs::write(base.join("exefs/main"), &main_head).unwrap();

        let mut nonempty_ips = b"IPS32".to_vec();
        nonempty_ips.extend_from_slice(&0x110u32.to_be_bytes());
        nonempty_ips.extend_from_slice(&4u16.to_be_bytes());
        nonempty_ips.extend_from_slice(&0xD503_201Fu32.to_le_bytes());
        nonempty_ips.extend_from_slice(b"EEOF");

        // Emulator mod: exefs/sdk + non-empty matching .ips
        let emu = mods.join("Customizer/exefs");
        fs::create_dir_all(&emu).unwrap();
        fs::write(emu.join("sdk"), b"NSO0").unwrap();
        fs::write(emu.join(format!("{main_bid}.ips")), &nonempty_ips).unwrap();

        // Standalone NSO mod (exefs/subsdk9, no .dll)
        let sky = mods.join("SkylineMod/exefs");
        fs::create_dir_all(&sky).unwrap();
        fs::write(sky.join("subsdk9"), b"NSO0").unwrap();

        // Dual-format mod (.dll + subsdk9 + non-matching build patch): allowed
        let dual_other = mods.join("DualOtherPatch/exefs");
        fs::create_dir_all(&dual_other).unwrap();
        fs::write(dual_other.join("subsdk9"), b"NSO0").unwrap();
        fs::write(dual_other.join("dual.dll"), b"MZ").unwrap();
        fs::write(dual_other.join("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA.ips"), &nonempty_ips).unwrap();

        // Dual-format mod (.dll + subsdk9 + empty matching .ips): allowed
        let dual_empty = mods.join("DualEmptyPatch/exefs");
        fs::create_dir_all(&dual_empty).unwrap();
        fs::write(dual_empty.join("subsdk9"), b"NSO0").unwrap();
        fs::write(dual_empty.join("dual.dll"), b"MZ").unwrap();
        fs::write(dual_empty.join(format!("{main_bid}.ips")), b"IPS32EEOF").unwrap();

        // Dual-format mod (.dll + sdk + non-empty matching .ips): flagged (main patch depends on sdk)
        let dual_bad = mods.join("DualBadPatch/exefs");
        fs::create_dir_all(&dual_bad).unwrap();
        fs::write(dual_bad.join("sdk"), b"NSO0").unwrap();
        fs::write(dual_bad.join("dual.dll"), b"MZ").unwrap();
        fs::write(dual_bad.join(format!("{main_bid}.ips")), &nonempty_ips).unwrap();

        let snap = list_mods(&base, None);
        let by_folder: HashMap<_, _> = snap.mods.iter().map(|m| (m.folder.as_str(), m)).collect();
        assert_eq!(by_folder["Customizer"].switch_nso_files, vec!["sdk"]);
        assert_eq!(by_folder["SkylineMod"].switch_nso_files, vec!["subsdk9"]);
        assert!(by_folder["DualOtherPatch"].switch_nso_files.is_empty());
        assert!(by_folder["DualEmptyPatch"].switch_nso_files.is_empty());
        assert_eq!(by_folder["DualBadPatch"].switch_nso_files, vec!["sdk"]);

        let _ = fs::remove_dir_all(&base);
    }
}
