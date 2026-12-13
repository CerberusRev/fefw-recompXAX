//! Local mod installer: inspects and installs mods from `.zip`, `.7z`, `.rar` archives or folders
//! into `<run folder>/mods`. `.zip` and `.7z` are extracted in pure Rust; `.rar` delegates to an
//! installed system extractor (`7z`, `unrar`, `unar`, `bsdtar`, or Windows 11's built-in `tar`).

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};

use crate::mods::ModSource;
use crate::setup::{self, PROGRAM_ID};

const MAX_ARCHIVE_FILES: usize = 100_000;
const MAX_ARCHIVE_BYTES: u64 = 8 * 1024 * 1024 * 1024; // 8 GiB
const THUMB_NAMES: &[&str] = &["thumb.jpg", "thumb.jpeg", "thumb.png", "thumb.webp", "icon.png", "icon.jpg", "icon.jpeg", "icon.webp"];

static NEXT_SESSION: AtomicU64 = AtomicU64::new(1);

/// Optional remote metadata attached when installing a mod downloaded from the Browse tab.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct RemoteMeta {
    pub name: String,
    pub version: Option<String>,
    pub author: Option<String>,
    pub description: Option<String>,
    pub source: ModSource,
    /// Optional path to a downloaded thumbnail file (`thumb.<ext>`) to copy into the installed mod.
    pub thumb_path: Option<PathBuf>,
    /// Optional temp directory holding the downloaded archive/thumbnail to delete when the session ends.
    pub download_temp_dir: Option<PathBuf>,
}

#[derive(Serialize, Deserialize, Clone)]
struct StagedSession {
    mods_dir: PathBuf,
    root: PathBuf,
    is_temp: bool,
    /// Map of candidate `id` -> `(candidate_dir, preview_display_name)`.
    candidates: HashMap<String, (PathBuf, String)>,
    remote: Option<RemoteMeta>,
}

fn sessions() -> &'static Mutex<HashMap<String, StagedSession>> {
    static MAP: OnceLock<Mutex<HashMap<String, StagedSession>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn is_valid_session_id(session_id: &str) -> bool {
    !session_id.is_empty() && session_id.len() <= 96 && session_id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn session_file_path(session_id: &str) -> Option<PathBuf> {
    if !is_valid_session_id(session_id) {
        return None;
    }
    Some(std::env::temp_dir().join(format!("fefw-mod-session-{session_id}.json")))
}

fn is_temp_prefix(path: &Path, prefix: &str) -> bool {
    let tmp = std::env::temp_dir();
    path.parent() == Some(tmp.as_path()) && path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(prefix))
}

fn random_session_id() -> String {
    let mut bytes = [0u8; 16];
    let mut filled = false;
    #[cfg(unix)]
    {
        use std::io::Read;
        if let Ok(mut f) = File::open("/dev/urandom") {
            filled = f.read_exact(&mut bytes).is_ok();
        }
    }
    if !filled {
        use std::collections::hash_map::RandomState;
        use std::hash::{BuildHasher, Hasher};
        let a = RandomState::new().build_hasher().finish();
        let b =
            RandomState::new().build_hasher().finish() ^ (std::process::id() as u64) ^ NEXT_SESSION.fetch_add(1, Ordering::Relaxed).rotate_left(17);
        bytes[..8].copy_from_slice(&a.to_le_bytes());
        bytes[8..].copy_from_slice(&b.to_le_bytes());
    }
    let mut out = String::with_capacity(34);
    out.push_str("s-");
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn save_session_file(sess: &StagedSession) -> Result<String, String> {
    use std::io::Write;
    let bytes = serde_json::to_vec(sess).map_err(|e| format!("Could not serialize install session: {e}"))?;
    for _ in 0..8 {
        let session_id = random_session_id();
        let path = session_file_path(&session_id).ok_or_else(|| "Could not create install session path.".to_string())?;
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&path) {
            Ok(mut f) => {
                if let Err(e) = f.write_all(&bytes) {
                    let _ = fs::remove_file(&path);
                    return Err(format!("Could not write install session: {e}"));
                }
                return Ok(session_id);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("Could not create install session file: {e}")),
        }
    }
    Err("Could not allocate a unique install session file.".into())
}

fn remove_session_file(session_id: &str) {
    if let Some(path) = session_file_path(session_id) {
        let _ = fs::remove_file(path);
    }
}

fn take_session(session_id: &str) -> Option<StagedSession> {
    let in_mem = sessions().lock().unwrap().remove(session_id);
    if in_mem.is_some() {
        remove_session_file(session_id);
        return in_mem;
    }
    let path = session_file_path(session_id)?;
    let raw = fs::read(&path).ok()?;
    let _ = fs::remove_file(&path);
    let sess: StagedSession = serde_json::from_slice(&raw).ok()?;
    if sess.is_temp && !is_temp_prefix(&sess.root, "fefw-mod-stage-") {
        return None;
    }
    if let Some(dl_dir) = sess.remote.as_ref().and_then(|r| r.download_temp_dir.as_deref()) {
        if !is_temp_prefix(dl_dir, "fefw-mod-dl-") {
            return None;
        }
    }
    Some(sess)
}

#[derive(Serialize, Clone, Debug)]
pub struct InstallCandidate {
    /// Stable identifier within this install session (relative path or ".").
    pub id: String,
    /// Human-friendly name (from `mod.json`, folder name, or archive stem).
    pub name: String,
    /// Sanitized default folder name (without numeric prefix).
    pub target_name: String,
    /// Existing top-level folder in `mods/` with the same stem, if any.
    pub existing_folder: Option<String>,
    pub has_romfs: bool,
    pub has_dll: bool,
    pub has_patch: bool,
    pub has_sites: bool,
    /// Incompatible Switch NSO filenames in `exefs/` (e.g. `sdk`, `subsdk9`), when Set up would reject the mod.
    pub switch_nso_files: Vec<String>,
    pub file_count: u64,
    pub size_bytes: u64,
    pub version: Option<String>,
    pub author: Option<String>,
    pub description: Option<String>,
}

#[derive(Serialize, Clone, Debug)]
pub struct InstallPreview {
    pub session_id: String,
    pub source_name: String,
    pub has_any_dll: bool,
    pub has_any_switch_nso: bool,
    pub candidates: Vec<InstallCandidate>,
}

#[derive(Deserialize, Clone, Debug)]
pub struct InstallSelection {
    pub id: String,
    pub target_name: String,
    pub replace_existing: bool,
}

#[derive(Deserialize, Default)]
struct ModManifest {
    name: Option<String>,
    version: Option<String>,
    author: Option<String>,
    description: Option<String>,
}

fn non_empty(s: Option<String>) -> Option<String> {
    s.map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

fn strip_disable_prefix(name: &str) -> &str {
    name.strip_prefix('_').or_else(|| name.strip_prefix('-')).unwrap_or(name)
}

fn strip_order_prefix(name: &str) -> &str {
    let mut cur = name;
    loop {
        let bytes = cur.as_bytes();
        let mut i = 0;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i > 0 && i < bytes.len() && matches!(bytes[i], b'-' | b'_') {
            let rest = &cur[i + 1..];
            if !rest.is_empty() {
                cur = rest;
                continue;
            }
        }
        return cur;
    }
}

fn is_hex_title_id(name: &str) -> bool {
    let s = strip_disable_prefix(name);
    s.len() == 16 && s.chars().all(|c| c.is_ascii_hexdigit())
}

fn is_other_title_id(name: &str) -> bool {
    let s = strip_disable_prefix(name);
    is_hex_title_id(s) && u64::from_str_radix(s, 16).ok() != Some(PROGRAM_ID)
}

/// Sanitizes an arbitrary mod name into a safe single folder name (no slashes, control chars, or disable prefixes).
pub fn sanitize_folder_name(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for c in raw.trim().chars() {
        if c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
            out.push('-');
        } else {
            out.push(c);
        }
    }
    let trimmed = out.trim_matches(|c: char| c.is_whitespace() || c == '.' || c == '_' || c == '-');
    let cleaned = strip_order_prefix(trimmed);
    let final_name = if cleaned.is_empty() { trimmed } else { cleaned };
    // Avoid Windows reserved device names.
    let upper = final_name.to_ascii_uppercase();
    let reserved = matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    );
    if final_name.is_empty() || reserved {
        "mod".to_string()
    } else {
        final_name.to_string()
    }
}

/// Finds a child directory matching `target_lower` case-insensitively (e.g. `RomFS` or `romfs`).
fn find_child_dir_ci(dir: &Path, target_lower: &str) -> Option<PathBuf> {
    let Ok(rd) = fs::read_dir(dir) else { return None };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() && p.file_name().is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case(target_lower)) {
            return Some(p);
        }
    }
    None
}

fn make_staging_dir() -> Result<PathBuf, String> {
    let id = NEXT_SESSION.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("fefw-mod-stage-{}-{id}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| format!("Could not create temp staging folder: {e}"))?;
    Ok(dir)
}

fn extract_zip(archive_path: &Path, dest: &Path) -> Result<(), String> {
    let file = File::open(archive_path).map_err(|e| format!("Could not open archive: {e}"))?;
    let mut zip = zip::ZipArchive::new(file).map_err(|e| format!("Invalid .zip archive: {e}"))?;
    if zip.len() > MAX_ARCHIVE_FILES {
        return Err("Archive contains too many files.".into());
    }
    let mut total_bytes = 0u64;
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).map_err(|e| format!("Could not read archive entry: {e}"))?;
        if entry.is_symlink() {
            continue;
        }
        let Some(rel) = entry.enclosed_name() else {
            return Err("Archive contains an unsafe path.".into());
        };
        let out_path = dest.join(rel);
        if entry.is_dir() {
            fs::create_dir_all(&out_path).map_err(|e| format!("Could not create folder: {e}"))?;
        } else {
            total_bytes = total_bytes.saturating_add(entry.size());
            if total_bytes > MAX_ARCHIVE_BYTES {
                return Err("Archive uncompressed size exceeds limit.".into());
            }
            if let Some(parent) = out_path.parent() {
                fs::create_dir_all(parent).map_err(|e| format!("Could not create folder: {e}"))?;
            }
            let mut out = File::create(&out_path).map_err(|e| format!("Could not extract file: {e}"))?;
            io::copy(&mut entry, &mut out).map_err(|e| format!("Could not extract file: {e}"))?;
        }
    }
    Ok(())
}

/// Validates a relative archive entry path (rejects `..`, root/prefix components, and empty paths).
fn safe_archive_rel(name: &str) -> Option<PathBuf> {
    let normalized = name.replace('\\', "/");
    let mut out = PathBuf::new();
    for c in Path::new(&normalized).components() {
        match c {
            Component::Normal(s) => out.push(s),
            Component::CurDir => {}
            _ => return None,
        }
    }
    if out.as_os_str().is_empty() {
        None
    } else {
        Some(out)
    }
}

fn extract_7z(archive_path: &Path, dest: &Path) -> Result<(), String> {
    use std::io::Read;
    let mut file_count = 0usize;
    let mut total_bytes = 0u64;
    let mut limit_err: Option<String> = None;

    let res = sevenz_rust2::decompress_file_with_extract_fn(archive_path, dest, |entry, reader, _| {
        if let Some(err) = &limit_err {
            return Err(sevenz_rust2::Error::Other(err.clone().into()));
        }
        if entry.is_anti_item() {
            return Ok(true);
        }
        let Some(rel) = safe_archive_rel(entry.name()) else {
            let msg = "Archive contains an unsafe path.".to_string();
            limit_err = Some(msg.clone());
            return Err(sevenz_rust2::Error::Other(msg.into()));
        };
        let out_path = dest.join(&rel);
        if entry.is_directory() {
            fs::create_dir_all(&out_path).map_err(|e| sevenz_rust2::Error::Io(e, "".into()))?;
            return Ok(true);
        }
        file_count += 1;
        if file_count > MAX_ARCHIVE_FILES {
            let msg = "Archive contains too many files.".to_string();
            limit_err = Some(msg.clone());
            return Err(sevenz_rust2::Error::Other(msg.into()));
        }
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent).map_err(|e| sevenz_rust2::Error::Io(e, "".into()))?;
        }
        let remaining = MAX_ARCHIVE_BYTES.saturating_sub(total_bytes);
        let mut out = File::create(&out_path).map_err(|e| sevenz_rust2::Error::Io(e, "".into()))?;
        let copied = io::copy(&mut reader.take(remaining.saturating_add(1)), &mut out).map_err(|e| sevenz_rust2::Error::Io(e, "".into()))?;
        total_bytes = total_bytes.saturating_add(copied);
        if total_bytes > MAX_ARCHIVE_BYTES {
            let msg = "Archive uncompressed size exceeds limit.".to_string();
            limit_err = Some(msg.clone());
            return Err(sevenz_rust2::Error::Other(msg.into()));
        }
        Ok(true)
    });

    if let Some(msg) = limit_err {
        return Err(msg);
    }
    res.map_err(|e| format!("Could not extract .7z archive: {e}"))?;
    strip_symlinks(dest);
    Ok(())
}

fn staging_usage(dir: &Path) -> (usize, u64) {
    fn walk(cur: &Path, files: &mut usize, bytes: &mut u64) {
        let Ok(rd) = fs::read_dir(cur) else { return };
        for e in rd.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                walk(&e.path(), files, bytes);
            } else if ft.is_file() {
                *files += 1;
                if let Ok(m) = e.metadata() {
                    *bytes = bytes.saturating_add(m.len());
                }
            }
        }
    }
    let (mut files, mut bytes) = (0, 0);
    walk(dir, &mut files, &mut bytes);
    (files, bytes)
}

fn quiet_cmd(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
}

/// Extracts a `.rar` archive using an available system extractor (`7z`, `unrar`, `unar`, `bsdtar`, or `tar`),
/// enforcing `MAX_ARCHIVE_FILES` and `MAX_ARCHIVE_BYTES` while extracting.
fn extract_rar(archive_path: &Path, dest: &Path) -> Result<(), String> {
    let dest_str = dest.to_string_lossy().into_owned();
    let arch_str = archive_path.to_string_lossy().into_owned();

    // Candidate tools in preference order.
    let candidates: Vec<(&str, Vec<String>)> = if cfg!(windows) {
        vec![
            ("tar", vec!["-xf".into(), arch_str.clone(), "-C".into(), dest_str.clone()]),
            ("7z", vec!["x".into(), "-y".into(), format!("-o{dest_str}"), arch_str.clone()]),
            ("C:\\Program Files\\7-Zip\\7z.exe", vec!["x".into(), "-y".into(), format!("-o{dest_str}"), arch_str.clone()]),
            ("unrar", vec!["x".into(), "-o+".into(), "-y".into(), arch_str.clone(), format!("{dest_str}\\")]),
            ("C:\\Program Files\\WinRAR\\UnRAR.exe", vec!["x".into(), "-o+".into(), "-y".into(), arch_str.clone(), format!("{dest_str}\\")]),
        ]
    } else {
        vec![
            ("7z", vec!["x".into(), "-y".into(), format!("-o{dest_str}"), arch_str.clone()]),
            ("7zz", vec!["x".into(), "-y".into(), format!("-o{dest_str}"), arch_str.clone()]),
            ("unrar", vec!["x".into(), "-o+".into(), "-y".into(), arch_str.clone(), format!("{dest_str}/")]),
            ("unar", vec!["-f".into(), "-o".into(), dest_str.clone(), arch_str.clone()]),
            ("bsdtar", vec!["-xf".into(), arch_str.clone(), "-C".into(), dest_str.clone()]),
        ]
    };

    let mut last_err = None;
    let mut found_any = false;
    for (bin, args) in candidates {
        // Start each extractor attempt in a clean staging directory so failed extractors leave no leftovers.
        let _ = fs::remove_dir_all(dest);
        fs::create_dir_all(dest).map_err(|e| format!("Could not prepare staging folder: {e}"))?;

        let mut cmd = Command::new(bin);
        cmd.args(&args);
        quiet_cmd(&mut cmd);
        let mut child = match cmd.spawn() {
            Ok(c) => {
                found_any = true;
                c
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => {
                last_err = Some(format!("{bin}: {e}"));
                continue;
            }
        };

        // Drain stderr on a background thread (capped at 8 KiB) so a noisy extractor can never deadlock on a full pipe.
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

        let status = loop {
            let (files, bytes) = staging_usage(dest);
            if files > MAX_ARCHIVE_FILES {
                let _ = child.kill();
                let _ = child.wait();
                if let Some(h) = stderr_handle {
                    let _ = h.join();
                }
                return Err("Archive contains too many files.".into());
            }
            if bytes > MAX_ARCHIVE_BYTES {
                let _ = child.kill();
                let _ = child.wait();
                if let Some(h) = stderr_handle {
                    let _ = h.join();
                }
                return Err("Archive uncompressed size exceeds limit.".into());
            }
            match child.try_wait() {
                Ok(Some(st)) => break st,
                Ok(None) => std::thread::sleep(std::time::Duration::from_millis(50)),
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    if let Some(h) = stderr_handle {
                        let _ = h.join();
                    }
                    return Err(format!("{bin}: {e}"));
                }
            }
        };

        let stderr = stderr_handle.and_then(|h| h.join().ok()).unwrap_or_default();
        if status.success() {
            let (files, bytes) = staging_usage(dest);
            if files > MAX_ARCHIVE_FILES {
                return Err("Archive contains too many files.".into());
            }
            if bytes > MAX_ARCHIVE_BYTES {
                return Err("Archive uncompressed size exceeds limit.".into());
            }
            strip_symlinks(dest);
            return Ok(());
        }
        last_err = Some(if stderr.is_empty() { format!("{bin} failed to extract the .rar archive.") } else { stderr });
    }

    if !found_any {
        return Err("No .rar extractor found (install 7-Zip or unrar, or extract the .rar first and use Install from folder).".into());
    }
    Err(last_err.unwrap_or_else(|| "Could not extract .rar archive.".into()))
}

/// Removes any symlinks inside an extracted staging directory so nothing can escape during copy.
fn strip_symlinks(dir: &Path) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if let Ok(meta) = fs::symlink_metadata(&p) {
            if meta.file_type().is_symlink() {
                let _ = fs::remove_file(&p).or_else(|_| fs::remove_dir(&p));
            } else if meta.is_dir() {
                strip_symlinks(&p);
            }
        }
    }
}

/// Walks `root` up to depth 5 to find all candidate mod directories (having `romfs/` or `exefs/`).
fn discover_candidates(root: &Path) -> Vec<(String, PathBuf)> {
    fn walk(d: &Path, rel: &str, depth: u32, out: &mut Vec<(String, PathBuf)>) {
        let has_romfs = find_child_dir_ci(d, "romfs").is_some();
        let has_exefs = find_child_dir_ci(d, "exefs").is_some();
        if has_romfs || has_exefs {
            let id = if rel.is_empty() { ".".to_string() } else { rel.to_string() };
            out.push((id, d.to_path_buf()));
            return;
        }
        if depth >= 5 {
            return;
        }
        let Ok(rd) = fs::read_dir(d) else { return };
        let mut subs: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
        subs.sort();
        for sub in subs {
            let Some(name) = sub.file_name().map(|n| n.to_string_lossy().into_owned()) else { continue };
            if name.is_empty() || name.starts_with('.') || name == "__MACOSX" {
                continue;
            }
            if is_other_title_id(&name) {
                continue;
            }
            let joined = if rel.is_empty() { name } else { format!("{rel}/{name}") };
            walk(&sub, &joined, depth + 1, out);
        }
    }
    let mut out = Vec::new();
    walk(root, "", 0, &mut out);
    out
}

/// Chooses a sensible display name for a candidate inside `source_stem`.
/// Avoids generic wrapper names like `"."`, `"atmosphere"`, `"contents"`, `"mods"`, or the 16-hex title ID.
fn candidate_name_from_rel(rel: &str, source_stem: &str) -> String {
    if rel != "." {
        for seg in rel.split('/').rev() {
            let lower = seg.to_ascii_lowercase();
            if lower.is_empty() || matches!(lower.as_str(), "atmosphere" | "contents" | "mods" | "titles" | "load") || is_hex_title_id(seg) {
                continue;
            }
            let cleaned = strip_order_prefix(strip_disable_prefix(seg));
            if !cleaned.is_empty() {
                return cleaned.to_string();
            }
        }
    }
    let cleaned = strip_order_prefix(strip_disable_prefix(source_stem));
    if cleaned.is_empty() {
        source_stem.to_string()
    } else {
        cleaned.to_string()
    }
}

fn dir_stats(dir: &Path) -> (u64, u64) {
    fn walk(cur: &Path, files: &mut u64, bytes: &mut u64) {
        let Ok(rd) = fs::read_dir(cur) else { return };
        for e in rd.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                walk(&e.path(), files, bytes);
            } else if ft.is_file() {
                *files += 1;
                if let Ok(m) = e.metadata() {
                    *bytes += m.len();
                }
            }
        }
    }
    let mut files = 0u64;
    let mut bytes = 0u64;
    walk(dir, &mut files, &mut bytes);
    (files, bytes)
}

fn inspect_exefs_flags(dir: &Path, main_bid: &str) -> (bool, bool, bool, Vec<String>) {
    let Some(exefs) = find_child_dir_ci(dir, "exefs") else { return (false, false, false, Vec::new()) };
    let Ok(rd) = fs::read_dir(exefs) else { return (false, false, false, Vec::new()) };
    let (mut dll, mut patch, mut has_matching_patch, mut sites) = (false, false, false, false);
    let mut nso_files = Vec::new();
    for e in rd.flatten() {
        let p = e.path();
        if !p.is_file() {
            continue;
        }
        let ext = p.extension().and_then(|x| x.to_str()).unwrap_or("").to_ascii_lowercase();
        match ext.as_str() {
            "dll" => dll = true,
            "ips" | "pchtxt" => {
                patch = true;
                if setup::patch_matches_build(&p, main_bid) {
                    has_matching_patch = true;
                }
            }
            "sites" => sites = true,
            _ => {
                if setup::is_switch_nso_file(&p) {
                    if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                        nso_files.push(name.to_string());
                    }
                }
            }
        }
    }
    let switch_nso_files = if !nso_files.is_empty() && (has_matching_patch || !dll) {
        nso_files.sort_by_key(|s| s.to_ascii_lowercase());
        nso_files
    } else {
        Vec::new()
    };
    (dll, patch, sites, switch_nso_files)
}

/// Maps normalized lowercase mod stems in `mods_dir` -> existing top-level mod folder name.
/// Only actual top-level mods (containing `romfs/` or `exefs/`) are matched, sorted deterministically
/// so multi-mod pack directories are never silently targeted for replacement.
fn existing_top_level_stems(mods_dir: &Path) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Ok(rd) = fs::read_dir(mods_dir) else { return map };
    let mut entries: Vec<(String, PathBuf)> = rd
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            if !p.is_dir() {
                return None;
            }
            let name = e.file_name().to_str()?.to_string();
            if name.starts_with('.') {
                return None;
            }
            if find_child_dir_ci(&p, "romfs").is_none() && find_child_dir_ci(&p, "exefs").is_none() {
                return None;
            }
            Some((name, p))
        })
        .collect();
    // Sort by stripped name (matching mods::list_mods order) so duplicate stems pick the same first match as the UI.
    entries.sort_by(|a, b| {
        strip_disable_prefix(&a.0)
            .to_lowercase()
            .cmp(&strip_disable_prefix(&b.0).to_lowercase())
            .then_with(|| a.0.to_lowercase().cmp(&b.0.to_lowercase()))
    });
    for (name, _) in entries {
        let stem = strip_order_prefix(strip_disable_prefix(&name)).to_ascii_lowercase();
        if !stem.is_empty() {
            map.entry(stem).or_insert(name);
        }
    }
    map
}

/// Inspects an archive (`.zip`, `.7z`, `.rar`) or folder and stages it for installation.
#[allow(dead_code)]
pub fn inspect_source(mods_dir: &Path, source: &Path) -> Result<InstallPreview, String> {
    let main_bid = mods_dir.parent().map(|g| setup::main_build_id_for_game(g, None)).unwrap_or_default();
    inspect_source_with_remote(mods_dir, source, None, &main_bid)
}

/// Inspects an archive or folder with an explicit `main` build ID (used by GUI/headless callers that also know dump_hashes.json).
pub fn inspect_source_for_build(mods_dir: &Path, source: &Path, main_bid: &str) -> Result<InstallPreview, String> {
    inspect_source_with_remote(mods_dir, source, None, main_bid)
}

/// Inspects an archive or folder, optionally attaching remote Browse metadata & thumbnail.
pub fn inspect_source_with_remote(mods_dir: &Path, source: &Path, remote: Option<RemoteMeta>, main_bid: &str) -> Result<InstallPreview, String> {
    if !source.exists() {
        return Err(format!("Source not found: {}", source.display()));
    }

    let source_name = remote
        .as_ref()
        .map(|r| r.name.clone())
        .or_else(|| source.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "mod".into());
    let source_stem = if let Some(r) = &remote {
        r.name.clone()
    } else if source.is_dir() {
        source_name.clone()
    } else {
        source.file_stem().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| source_name.clone())
    };

    let (stage_root, is_temp) = if source.is_dir() {
        (source.to_path_buf(), false)
    } else {
        let ext = source.extension().and_then(|x| x.to_str()).unwrap_or("").to_ascii_lowercase();
        let stage = make_staging_dir()?;
        let res = match ext.as_str() {
            "zip" => extract_zip(source, &stage),
            "7z" => extract_7z(source, &stage),
            "rar" => extract_rar(source, &stage),
            _ => Err(format!("Unsupported file type \".{ext}\". Choose a .zip, .7z, .rar archive, or a mod folder.")),
        };
        if let Err(e) = res {
            let _ = fs::remove_dir_all(&stage);
            return Err(e);
        }
        (stage, true)
    };

    let found = discover_candidates(&stage_root);
    if found.is_empty() {
        if is_temp {
            let _ = fs::remove_dir_all(&stage_root);
        }
        return Err("No mod found in this archive or folder (expected a romfs/ or exefs/ directory).".into());
    }

    let existing = existing_top_level_stems(mods_dir);
    let mut cand_map = HashMap::new();
    let mut candidates = Vec::with_capacity(found.len());
    let mut has_any_dll = false;
    let mut has_any_switch_nso = false;

    for (id, dir) in found {
        let manifest: ModManifest = fs::read_to_string(dir.join("mod.json")).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        let fallback_name = candidate_name_from_rel(&id, &source_stem);
        let name = non_empty(manifest.name).unwrap_or(fallback_name);
        let target_name = sanitize_folder_name(&name);
        let existing_folder = existing.get(&target_name.to_ascii_lowercase()).cloned();
        let has_romfs = find_child_dir_ci(&dir, "romfs").is_some();
        let (has_dll, has_patch, has_sites, switch_nso_files) = inspect_exefs_flags(&dir, main_bid);
        if has_dll {
            has_any_dll = true;
        }
        if !switch_nso_files.is_empty() {
            has_any_switch_nso = true;
        }
        let (file_count, size_bytes) = dir_stats(&dir);

        cand_map.insert(id.clone(), (dir, name.clone()));
        candidates.push(InstallCandidate {
            id,
            name,
            target_name,
            existing_folder,
            has_romfs,
            has_dll,
            has_patch,
            has_sites,
            switch_nso_files,
            file_count,
            size_bytes,
            version: non_empty(manifest.version),
            author: non_empty(manifest.author),
            description: non_empty(manifest.description),
        });
    }

    let staged_session = StagedSession {
        mods_dir: fs::canonicalize(mods_dir).unwrap_or_else(|_| mods_dir.to_path_buf()),
        root: stage_root,
        is_temp,
        candidates: cand_map,
        remote,
    };
    let session_id = match save_session_file(&staged_session) {
        Ok(id) => id,
        Err(e) => {
            if staged_session.is_temp {
                let _ = fs::remove_dir_all(&staged_session.root);
            }
            if let Some(dl_dir) = staged_session.remote.and_then(|r| r.download_temp_dir) {
                let _ = fs::remove_dir_all(dl_dir);
            }
            return Err(e);
        }
    };
    sessions().lock().unwrap().insert(session_id.clone(), staged_session);

    Ok(InstallPreview { session_id, source_name, has_any_dll, has_any_switch_nso, candidates })
}

/// Cancels a staged install session and removes its temporary extraction directory.
pub fn cancel_session(session_id: &str) {
    if let Some(sess) = take_session(session_id) {
        if sess.is_temp {
            let _ = fs::remove_dir_all(&sess.root);
        }
        if let Some(dl_dir) = sess.remote.and_then(|r| r.download_temp_dir) {
            let _ = fs::remove_dir_all(dl_dir);
        }
    }
}

/// Cleans up all open staging sessions (called on launcher shutdown).
pub fn cleanup_all_sessions() {
    let drained: Vec<(String, StagedSession)> = sessions().lock().unwrap().drain().collect();
    for (id, sess) in drained {
        remove_session_file(&id);
        if sess.is_temp {
            let _ = fs::remove_dir_all(&sess.root);
        }
        if let Some(dl_dir) = sess.remote.and_then(|r| r.download_temp_dir) {
            let _ = fs::remove_dir_all(dl_dir);
        }
    }
}

/// Removes abandoned `fefw-mod-stage-*` / `fefw-mod-dl-*` / `fefw-mod-session-*.json` temp items older than 1 hour (called on startup).
pub fn cleanup_abandoned_staging() {
    let cutoff = std::time::Duration::from_secs(3600);
    let Ok(rd) = fs::read_dir(std::env::temp_dir()) else { return };
    for e in rd.flatten() {
        let Some(name) = e.file_name().to_str().map(|s| s.to_string()) else { continue };
        let is_dir_item = name.starts_with("fefw-mod-stage-") || name.starts_with("fefw-mod-dl-");
        let is_session_file = name.starts_with("fefw-mod-session-") && name.ends_with(".json");
        if !is_dir_item && !is_session_file {
            continue;
        }
        let stale = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age >= cutoff);
        if stale {
            if is_session_file {
                let _ = fs::remove_file(e.path());
            } else {
                let _ = fs::remove_dir_all(e.path());
            }
        }
    }
}

/// Returns the next numeric order prefix (`Some(n)`) if any existing top-level mod uses a numeric prefix,
/// else `None` (so we don't needlessly prefix mods in an unnumbered folder).
fn next_order_number(mods_dir: &Path) -> Option<usize> {
    let Ok(rd) = fs::read_dir(mods_dir) else { return None };
    let mut max_num: Option<usize> = None;
    for e in rd.flatten() {
        if !e.path().is_dir() {
            continue;
        }
        let Some(name) = e.file_name().to_str().map(|s| s.to_string()) else { continue };
        let stripped = strip_disable_prefix(&name);
        let bytes = stripped.as_bytes();
        let mut i = 0;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i > 0 && i < bytes.len() && matches!(bytes[i], b'-' | b'_') {
            if let Ok(n) = stripped[..i].parse::<usize>() {
                max_num = Some(max_num.map_or(n, |cur| cur.max(n)));
            }
        }
    }
    max_num.map(|n| n + 1)
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    fs::create_dir_all(dst).map_err(|e| format!("Could not create {}: {e}", dst.display()))?;
    let rd = fs::read_dir(src).map_err(|e| format!("Could not read {}: {e}", src.display()))?;
    for entry in rd {
        let entry = entry.map_err(|e| e.to_string())?;
        let ft = entry.file_type().map_err(|e| e.to_string())?;
        if ft.is_symlink() {
            continue;
        }
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if ft.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else if ft.is_file() {
            fs::copy(&from, &to).map_err(|e| format!("Could not copy {}: {e}", from.display()))?;
        }
    }
    Ok(())
}

/// Copies a candidate mod directory into `dst`, normalizing top-level `RomFS`/`ExeFS` to lowercase
/// and preserving companion files/directories (e.g. `settings.txt`, `mod.json`) while skipping symlinks.
fn copy_mod_candidate(src_dir: &Path, dst: &Path) -> Result<(), String> {
    fs::create_dir_all(dst).map_err(|e| format!("Could not create staging folder: {e}"))?;
    let rd = fs::read_dir(src_dir).map_err(|e| format!("Could not read {}: {e}", src_dir.display()))?;
    for entry in rd {
        let entry = entry.map_err(|e| e.to_string())?;
        let ft = entry.file_type().map_err(|e| e.to_string())?;
        if ft.is_symlink() {
            continue;
        }
        let from = entry.path();
        let raw_name = entry.file_name();
        let name_str = raw_name.to_string_lossy();
        let target_name = if ft.is_dir() && name_str.eq_ignore_ascii_case("romfs") {
            "romfs".to_string()
        } else if ft.is_dir() && name_str.eq_ignore_ascii_case("exefs") {
            "exefs".to_string()
        } else {
            name_str.into_owned()
        };
        let to = dst.join(target_name);
        if ft.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else if ft.is_file() {
            fs::copy(&from, &to).map_err(|e| format!("Could not copy {}: {e}", from.display()))?;
        }
    }
    Ok(())
}
fn validate_target_name(raw: &str) -> Result<String, String> {
    let name = sanitize_folder_name(raw);
    let mut comps = Path::new(&name).components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(_)), None) => Ok(name),
        _ => Err(format!("Invalid mod folder name: {raw}")),
    }
}

fn digit_width(n: usize) -> usize {
    if n >= 1000 {
        4
    } else if n >= 100 {
        3
    } else {
        2
    }
}

/// Re-pads existing numbered top-level folders in `mods_dir` to `target_width` digits so name-sorted
/// load order is preserved when crossing a width boundary (e.g. `99-existing` -> `099-existing` before `100-new`).
fn widen_numbered_prefixes(mods_dir: &Path, target_width: usize) -> Result<(), String> {
    let Ok(rd) = fs::read_dir(mods_dir) else { return Ok(()) };
    let mut renames: Vec<(PathBuf, PathBuf)> = Vec::new();
    for e in rd.flatten() {
        if !e.path().is_dir() {
            continue;
        }
        let Some(name) = e.file_name().to_str().map(|s| s.to_string()) else { continue };
        let disabled = name.starts_with(['_', '-']);
        let dis_char = if disabled { &name[..1] } else { "" };
        let stripped = strip_disable_prefix(&name);
        let bytes = stripped.as_bytes();
        let mut i = 0;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i > 0 && i < target_width && i < bytes.len() && matches!(bytes[i], b'-' | b'_') {
            if let Ok(n) = stripped[..i].parse::<usize>() {
                let sep = &stripped[i..i + 1];
                let rest = &stripped[i + 1..];
                let new_name = format!("{dis_char}{n:0target_width$}{sep}{rest}");
                renames.push((mods_dir.join(&name), mods_dir.join(&new_name)));
            }
        }
    }
    for (from, to) in renames {
        if from != to && !to.exists() {
            fs::rename(&from, &to).map_err(|e| format!("Could not widen prefix for {}: {e}", from.display()))?;
        }
    }
    Ok(())
}

/// Installs the selected candidates from a staged session into `mods_dir` and cleans up the session.
pub fn install_session(mods_dir: &Path, session_id: &str, selections: &[InstallSelection]) -> Result<usize, String> {
    let sess = take_session(session_id).ok_or_else(|| "Install session expired. Please pick the file again.".to_string())?;

    let result = (|| -> Result<usize, String> {
        let req_mods = fs::canonicalize(mods_dir).unwrap_or_else(|_| mods_dir.to_path_buf());
        let sess_mods = fs::canonicalize(&sess.mods_dir).unwrap_or_else(|_| sess.mods_dir.clone());
        if req_mods != sess_mods {
            return Err("This install preview belongs to a different game folder. Please pick the file again.".into());
        }
        if selections.is_empty() {
            return Err("Select at least one mod to install.".into());
        }
        fs::create_dir_all(mods_dir).map_err(|e| format!("Could not create mods folder: {e}"))?;
        let canon_mods = fs::canonicalize(mods_dir).map_err(|e| format!("Could not access mods folder: {e}"))?;
        let mut existing = existing_top_level_stems(mods_dir);
        let mut next_num = next_order_number(mods_dir);

        // Pre-validate selections before staging or mutating anything in mods_dir.
        let mut batch_targets = HashSet::new();
        let mut validated: Vec<(PathBuf, String, String, String)> = Vec::with_capacity(selections.len());

        for sel in selections {
            let (src_dir, preview_name) = sess.candidates.get(&sel.id).ok_or_else(|| format!("Unknown mod entry: {}", sel.id))?;
            let clean_name = validate_target_name(&sel.target_name)?;
            let key = clean_name.to_ascii_lowercase();
            if !batch_targets.insert(key.clone()) {
                return Err(format!("Two selected mods have the same name: \"{clean_name}\"."));
            }
            if let Some(existing_folder) = existing.get(&key) {
                if !sel.replace_existing {
                    return Err(format!(
                        "A mod named \"{clean_name}\" is already installed ({existing_folder}). Choose Replace or pick a different name."
                    ));
                }
                let existing_path = mods_dir.join(existing_folder);
                let canon_existing = fs::canonicalize(&existing_path).map_err(|e| format!("Cannot access existing mod: {e}"))?;
                if !canon_existing.starts_with(&canon_mods) || canon_existing == canon_mods {
                    return Err(format!("Refusing to replace symlinked mod outside mods/: {existing_folder}"));
                }
                let canon_src = fs::canonicalize(src_dir).map_err(|e| format!("Cannot access source mod: {e}"))?;
                if canon_src.starts_with(&canon_existing) {
                    return Err(format!("Cannot replace \"{existing_folder}\" with a source located inside it."));
                }
            }
            validated.push((src_dir.clone(), preview_name.clone(), clean_name, key));
        }

        // Phase 1: copy ALL selected sources into separate staging folders before widening prefixes or replacing anything.
        let pid = std::process::id();
        let batch_id = NEXT_SESSION.fetch_add(1, Ordering::Relaxed);
        let mut staged: Vec<(PathBuf, String, String)> = Vec::with_capacity(validated.len());
        for (idx, (src_dir, preview_name, clean_name, key)) in validated.into_iter().enumerate() {
            let tmp_new = mods_dir.join(format!(".fefw-install-{pid}-{batch_id}-{idx}"));
            let _ = fs::remove_dir_all(&tmp_new);
            let copy_res = (|| -> Result<(), String> {
                copy_mod_candidate(&src_dir, &tmp_new)?;
                if let Some(remote) = &sess.remote {
                    // Merge remote metadata into mod.json (preserving author-supplied fields if present).
                    let mut json_val: serde_json::Map<String, serde_json::Value> =
                        fs::read_to_string(tmp_new.join("mod.json")).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
                    let has_non_empty = |map: &serde_json::Map<String, serde_json::Value>, k: &str| {
                        map.get(k).and_then(|v| v.as_str()).is_some_and(|s| !s.trim().is_empty())
                    };
                    if !has_non_empty(&json_val, "name") {
                        json_val.insert("name".into(), serde_json::Value::String(preview_name.clone()));
                    }
                    if !has_non_empty(&json_val, "version") {
                        if let Some(v) = &remote.version {
                            json_val.insert("version".into(), serde_json::Value::String(v.clone()));
                        }
                    }
                    if !has_non_empty(&json_val, "author") {
                        if let Some(a) = &remote.author {
                            json_val.insert("author".into(), serde_json::Value::String(a.clone()));
                        }
                    }
                    if !has_non_empty(&json_val, "description") {
                        if let Some(d) = &remote.description {
                            json_val.insert("description".into(), serde_json::Value::String(d.clone()));
                        }
                    }
                    if let Ok(src_val) = serde_json::to_value(&remote.source) {
                        json_val.insert("source".into(), src_val);
                    }
                    let text = serde_json::to_string_pretty(&json_val).map_err(|e| format!("Could not serialize mod.json: {e}"))?;
                    fs::write(tmp_new.join("mod.json"), text).map_err(|e| format!("Could not write mod.json: {e}"))?;
                    let has_thumb = THUMB_NAMES.iter().any(|n| tmp_new.join(n).is_file());
                    if !has_thumb {
                        if let Some(tp) = &remote.thumb_path {
                            if tp.is_file() {
                                let ext = tp.extension().and_then(|e| e.to_str()).unwrap_or("jpg");
                                let _ = fs::copy(tp, tmp_new.join(format!("thumb.{ext}")));
                            }
                        }
                    }
                }
                Ok(())
            })();
            if let Err(e) = copy_res {
                let _ = fs::remove_dir_all(&tmp_new);
                for (t, _, _) in staged {
                    let _ = fs::remove_dir_all(&t);
                }
                return Err(e);
            }
            staged.push((tmp_new, clean_name, key));
        }

        // Phase 2: widen existing numbered prefixes if needed (safe now that every source is copied).
        let new_additions = staged.iter().filter(|(_, _, key)| !existing.contains_key(key)).count();
        let prefix_width = if let Some(start) = next_num {
            let max_n = start.saturating_add(new_additions.saturating_sub(1));
            let w = digit_width(max_n);
            if w > 2 {
                if let Err(e) = widen_numbered_prefixes(mods_dir, w) {
                    for (t, _, _) in staged {
                        let _ = fs::remove_dir_all(&t);
                    }
                    return Err(e);
                }
                existing = existing_top_level_stems(mods_dir);
            }
            w
        } else {
            2
        };

        // Phase 3: swap each staged folder into its final destination.
        let mut installed = 0usize;
        let staged_len = staged.len();
        for (idx, (tmp_new, clean_name, key)) in staged.iter().enumerate() {
            let (dest_dir, replace_dir) = if let Some(existing_folder) = existing.get(key) {
                let existing_path = mods_dir.join(existing_folder);
                (existing_path.clone(), Some(existing_path))
            } else if let Some(n) = next_num {
                next_num = Some(n + 1);
                (mods_dir.join(format!("{n:0prefix_width$}-{clean_name}")), None)
            } else {
                (mods_dir.join(clean_name), None)
            };

            let swap_res = if let Some(old) = replace_dir {
                let backup = mods_dir.join(format!(".fefw-backup-{pid}-{batch_id}-{idx}"));
                let _ = fs::remove_dir_all(&backup);
                fs::rename(&old, &backup).map_err(|e| format!("Could not prepare replacement for {}: {e}", old.display())).and_then(|()| {
                    if let Err(e) = fs::rename(tmp_new, &dest_dir) {
                        let _ = fs::rename(&backup, &old);
                        return Err(format!("Could not finalize replacement for {}: {e}", dest_dir.display()));
                    }
                    let _ = fs::remove_dir_all(&backup);
                    Ok(())
                })
            } else if dest_dir.exists() {
                Err(format!("Cannot install: \"{}\" already exists in mods/.", dest_dir.file_name().unwrap_or_default().to_string_lossy()))
            } else {
                fs::rename(tmp_new, &dest_dir).map_err(|e| format!("Could not install {}: {e}", dest_dir.display()))
            };

            if let Err(e) = swap_res {
                for (rem_tmp, _, _) in &staged[idx..staged_len] {
                    let _ = fs::remove_dir_all(rem_tmp);
                }
                return Err(e);
            }
            installed += 1;
        }
        Ok(installed)
    })();

    if sess.is_temp {
        let _ = fs::remove_dir_all(&sess.root);
    }
    if let Some(dl_dir) = sess.remote.and_then(|r| r.download_temp_dir) {
        let _ = fs::remove_dir_all(dl_dir);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn mktemp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("fefw_mod_install_{tag}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("mods")).unwrap();
        dir
    }

    fn write_zip(path: &Path, entries: &[(&str, &[u8])]) {
        let file = File::create(path).unwrap();
        let mut zw = zip::ZipWriter::new(file);
        let opts = zip::write::SimpleFileOptions::default();
        for (name, data) in entries {
            zw.start_file(*name, opts).unwrap();
            zw.write_all(data).unwrap();
        }
        zw.finish().unwrap();
    }

    #[test]
    fn installs_nested_atmosphere_zip_and_normalizes_romfs() {
        let base = mktemp("atmo");
        let mods = base.join("mods");
        let zip_path = base.join("HD-Crests.zip");
        write_zip(
            &zip_path,
            &[
                ("atmosphere/contents/04007EF01F8AE000/RomFS/ui/crest.bin", b"crest-data"),
                ("atmosphere/contents/0100000000010000/romfs/other.bin", b"wrong-title"),
            ],
        );

        let preview = inspect_source(&mods, &zip_path).unwrap();
        assert_eq!(preview.candidates.len(), 1);
        let c = &preview.candidates[0];
        assert_eq!(c.name, "HD-Crests");
        assert!(c.has_romfs && !c.has_dll);

        let count = install_session(
            &mods,
            &preview.session_id,
            &[InstallSelection { id: c.id.clone(), target_name: c.target_name.clone(), replace_existing: false }],
        )
        .unwrap();
        assert_eq!(count, 1);
        assert!(mods.join("HD-Crests/romfs/ui/crest.bin").is_file());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn installs_multi_mod_pack_with_auto_numbering_and_replace() {
        let base = mktemp("multi");
        let mods = base.join("mods");
        fs::create_dir_all(mods.join("01-existing/romfs")).unwrap();
        fs::write(mods.join("01-existing/romfs/old.bin"), b"old").unwrap();

        let zip_path = base.join("pack.zip");
        write_zip(&zip_path, &[("existing/romfs/new.bin", b"new"), ("bonus-dll/exefs/bonus.dll", b"dll")]);

        let preview = inspect_source(&mods, &zip_path).unwrap();
        assert_eq!(preview.candidates.len(), 2);
        assert!(preview.has_any_dll);

        let existing_cand = preview.candidates.iter().find(|c| c.target_name == "existing").unwrap();
        assert_eq!(existing_cand.existing_folder.as_deref(), Some("01-existing"));
        let bonus_cand = preview.candidates.iter().find(|c| c.target_name == "bonus-dll").unwrap();
        assert!(bonus_cand.existing_folder.is_none());

        let count = install_session(
            &mods,
            &preview.session_id,
            &[
                InstallSelection { id: existing_cand.id.clone(), target_name: existing_cand.target_name.clone(), replace_existing: true },
                InstallSelection { id: bonus_cand.id.clone(), target_name: bonus_cand.target_name.clone(), replace_existing: false },
            ],
        )
        .unwrap();
        assert_eq!(count, 2);
        // Replaced mod keeps its numbered slot and old file is gone
        assert!(!mods.join("01-existing/romfs/old.bin").exists());
        assert!(mods.join("01-existing/romfs/new.bin").is_file());
        // New mod gets next sequential number
        assert!(mods.join("02-bonus-dll/exefs/bonus.dll").is_file());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn installs_7z_and_folder_and_rejects_zip_slip() {
        let base = mktemp("7z_and_slip");
        let mods = base.join("mods");

        // Zip-slip rejection
        let bad_zip = base.join("slip.zip");
        write_zip(&bad_zip, &[("../escape.txt", b"bad")]);
        assert!(inspect_source(&mods, &bad_zip).is_err());

        // 7z archive
        let src_7z_dir = base.join("src7z");
        fs::create_dir_all(src_7z_dir.join("my-7z-mod/romfs")).unwrap();
        fs::write(src_7z_dir.join("my-7z-mod/romfs/a.bin"), b"hello").unwrap();
        let archive_7z = base.join("pack.7z");
        sevenz_rust2::compress_to_path(&src_7z_dir, &archive_7z).unwrap();

        let preview = inspect_source(&mods, &archive_7z).unwrap();
        assert_eq!(preview.candidates.len(), 1);
        assert_eq!(preview.candidates[0].target_name, "my-7z-mod");
        install_session(
            &mods,
            &preview.session_id,
            &[InstallSelection {
                id: preview.candidates[0].id.clone(),
                target_name: preview.candidates[0].target_name.clone(),
                replace_existing: false,
            }],
        )
        .unwrap();
        assert!(mods.join("my-7z-mod/romfs/a.bin").is_file());

        // Folder install + cancel
        let preview2 = inspect_source(&mods, &src_7z_dir).unwrap();
        cancel_session(&preview2.session_id);
        assert!(install_session(&mods, &preview2.session_id, &[]).is_err());

        // Idempotent sanitization across repeated order prefixes
        assert_eq!(sanitize_folder_name("01-02-Texture"), "Texture");
        assert_eq!(sanitize_folder_name(&sanitize_folder_name("01-02-Texture")), "Texture");

        // Reject replacing a mod with itself as source
        let existing_mod = mods.join("my-7z-mod");
        let self_prev = inspect_source(&mods, &existing_mod).unwrap();
        assert!(install_session(
            &mods,
            &self_prev.session_id,
            &[InstallSelection { id: self_prev.candidates[0].id.clone(), target_name: "my-7z-mod".into(), replace_existing: true }],
        )
        .is_err());
        assert!(existing_mod.join("romfs/a.bin").is_file());

        // Prefix widening across 99 -> 100 preserves name-sorted order
        let base99 = mktemp("widen99");
        let mods99 = base99.join("mods");
        fs::create_dir_all(mods99.join("99-existing/romfs")).unwrap();
        let new_src = base99.join("new-mod");
        fs::create_dir_all(new_src.join("romfs")).unwrap();
        fs::write(new_src.join("romfs/x.bin"), b"x").unwrap();
        let prev99 = inspect_source(&mods99, &new_src).unwrap();
        install_session(
            &mods99,
            &prev99.session_id,
            &[InstallSelection { id: prev99.candidates[0].id.clone(), target_name: "new-mod".into(), replace_existing: false }],
        )
        .unwrap();
        assert!(mods99.join("099-existing").is_dir());
        assert!(mods99.join("100-new-mod/romfs/x.bin").is_file());
        assert!("099-existing" < "100-new-mod");
        let _ = fs::remove_dir_all(&base99);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn disk_backed_session_survives_across_processes() {
        let base = mktemp("disk-session");
        let mods = base.join("mods");
        fs::create_dir_all(&mods).unwrap();
        let src = base.join("cool-mod");
        fs::create_dir_all(src.join("romfs")).unwrap();
        fs::write(src.join("romfs/data.bin"), b"abc").unwrap();

        let preview = inspect_source(&mods, &src).unwrap();
        // Simulate a separate headless CLI process where the in-memory session map is empty.
        sessions().lock().unwrap().remove(&preview.session_id);
        assert!(session_file_path(&preview.session_id).unwrap().is_file());

        let count = install_session(
            &mods,
            &preview.session_id,
            &[InstallSelection { id: preview.candidates[0].id.clone(), target_name: "cool-mod".into(), replace_existing: false }],
        )
        .unwrap();
        assert_eq!(count, 1);
        assert!(mods.join("cool-mod/romfs/data.bin").is_file());
        assert!(!session_file_path(&preview.session_id).unwrap().exists());
        assert!(!is_valid_session_id("../escape"));

        // Reject installing a session into a different mods folder
        let other_mods = base.join("other-mods");
        fs::create_dir_all(&other_mods).unwrap();
        let preview_other = inspect_source(&mods, &src).unwrap();
        assert!(install_session(
            &other_mods,
            &preview_other.session_id,
            &[InstallSelection { id: preview_other.candidates[0].id.clone(), target_name: "cool-mod".into(), replace_existing: false }],
        )
        .is_err());
        assert!(!other_mods.join("cool-mod").exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn preview_flags_emulator_switch_nso_candidates() {
        let base = mktemp("nso-preview");
        let mods = base.join("mods");
        fs::create_dir_all(&mods).unwrap();
        let main_bid = "DB93B0125F4850601D61C3EDDE012F8EB2ECFE77";
        let mut nonempty_ips = b"IPS32".to_vec();
        nonempty_ips.extend_from_slice(&0x110u32.to_be_bytes());
        nonempty_ips.extend_from_slice(&4u16.to_be_bytes());
        nonempty_ips.extend_from_slice(&0xD503_201Fu32.to_le_bytes());
        nonempty_ips.extend_from_slice(b"EEOF");

        // Emulator mod: exefs/sdk + non-empty matching .ips -> flagged
        let emu = base.join("customizer");
        fs::create_dir_all(emu.join("exefs")).unwrap();
        fs::write(emu.join("exefs/sdk"), b"NSO0").unwrap();
        fs::write(emu.join(format!("exefs/{main_bid}.ips")), &nonempty_ips).unwrap();

        let preview = inspect_source_for_build(&mods, &emu, main_bid).unwrap();
        assert!(preview.has_any_switch_nso);
        assert_eq!(preview.candidates[0].switch_nso_files, vec!["sdk"]);
        cancel_session(&preview.session_id);

        // Dual-format mod (.dll + subsdk9 + patch for another build): NOT flagged
        let dual_other = base.join("dual-other");
        fs::create_dir_all(dual_other.join("exefs")).unwrap();
        fs::write(dual_other.join("exefs/subsdk9"), b"NSO0").unwrap();
        fs::write(dual_other.join("exefs/dual.dll"), b"MZ").unwrap();
        fs::write(dual_other.join("exefs/AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA.ips"), &nonempty_ips).unwrap();

        let dual_other_preview = inspect_source_for_build(&mods, &dual_other, main_bid).unwrap();
        assert!(!dual_other_preview.has_any_switch_nso);
        assert!(dual_other_preview.candidates[0].switch_nso_files.is_empty());
        cancel_session(&dual_other_preview.session_id);

        // Dual-format mod (.dll + subsdk9 + empty matching .ips): NOT flagged
        let dual_empty = base.join("dual-empty");
        fs::create_dir_all(dual_empty.join("exefs")).unwrap();
        fs::write(dual_empty.join("exefs/subsdk9"), b"NSO0").unwrap();
        fs::write(dual_empty.join("exefs/dual.dll"), b"MZ").unwrap();
        fs::write(dual_empty.join(format!("exefs/{main_bid}.ips")), b"IPS32EEOF").unwrap();

        let dual_empty_preview = inspect_source_for_build(&mods, &dual_empty, main_bid).unwrap();
        assert!(!dual_empty_preview.has_any_switch_nso);
        assert!(dual_empty_preview.candidates[0].switch_nso_files.is_empty());
        cancel_session(&dual_empty_preview.session_id);

        // Dual-format mod (.dll + sdk + non-empty matching .ips): FLAGGED
        let dual_bad = base.join("dual-bad");
        fs::create_dir_all(dual_bad.join("exefs")).unwrap();
        fs::write(dual_bad.join("exefs/sdk"), b"NSO0").unwrap();
        fs::write(dual_bad.join("exefs/dual.dll"), b"MZ").unwrap();
        fs::write(dual_bad.join(format!("exefs/{main_bid}.ips")), &nonempty_ips).unwrap();

        let dual_bad_preview = inspect_source_for_build(&mods, &dual_bad, main_bid).unwrap();
        assert!(dual_bad_preview.has_any_switch_nso);
        assert_eq!(dual_bad_preview.candidates[0].switch_nso_files, vec!["sdk"]);
        cancel_session(&dual_bad_preview.session_id);

        let _ = fs::remove_dir_all(&base);
    }
}
