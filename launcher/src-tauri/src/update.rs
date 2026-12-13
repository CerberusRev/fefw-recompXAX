// SPDX-License-Identifier: GPL-3.0-or-later
//! Updates of the release package from inside the launcher: asks GitHub for the latest release, downloads its package for this
//! platform (the -win64.zip, or the -linux-x64.tar.gz) with curl (Windows' own curl.exe), checks it against the SHA-256 digest
//! GitHub lists for the asset, unpacks it with tar (Windows' own tar.exe) and moves the new files over the install folder. Everything the old package had is moved to update/old first and moved back if any step fails.
//! The player's files (fefw.exe, fefw.ini, controls.ini, save/, shader_cache/, build/, logs) are not in the zip and stay as they are.
//! Afterwards the new package's `fefw_build.py --check` says whether fefw.exe has to be built again (Set up).

use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

/// The GitHub repository whose releases the launcher follows. FEFW_UPDATE_REPO at build time: a fork's launcher follows the fork.
pub const REPO: &str = match option_env!("FEFW_UPDATE_REPO") {
    Some(r) => r,
    None => "metrist38/fefw-recomp",
};
/// FEFW_BUILD_ID at build time: the release tag this launcher was built for (a fork tagging its releases by commit). Any other
/// latest release then counts as newer, as tags like that have no order.
pub const BUILD_ID: Option<&str> = option_env!("FEFW_BUILD_ID");
/// The release asset for this platform, and files a downloaded package must have.
#[cfg(windows)]
const PACKAGE: (&str, &str, [&str; 4]) =
    ("-win64.zip", "Windows", ["fefw-launcher.exe", "fefw_rt.dll", "tools/build/fefw_build.py", "tools/python/python.exe"]);
#[cfg(not(windows))]
const PACKAGE: (&str, &str, [&str; 4]) =
    ("-linux-x64.tar.gz", "Linux", ["fefw-launcher.AppImage", "fefw_rt.dll", "tools/build/fefw_build.py", "tools/python/bin/python3"]);
const AGENT: &str = "fefw-launcher";
pub const CANCELLED: &str = "Update cancelled.";
/// What a check or an update answers when RecompLauncher started us: it installs and updates the game itself.
pub const MANAGED: &str = "RecompLauncher installs and updates this game.";
const CURL: &str = if cfg!(windows) { "curl.exe" } else { "curl" };
const TAR: &str = if cfg!(windows) { "tar.exe" } else { "tar" };
/// The launcher's working folder inside the install folder: downloads, the unpacked package, the previous version's files.
const WORK: &str = "update";

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Channel {
    #[default]
    Stable,
    Prerelease,
}

impl Channel {
    pub fn from_prerelease(enabled: bool) -> Self {
        if enabled {
            Self::Prerelease
        } else {
            Self::Stable
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Default)]
pub struct Release {
    pub version: String,
    pub name: String,
    pub notes: String,
    pub page: String,
    pub asset_name: String,
    pub asset_url: String,
    pub size: u64,
    /// lowercase hex; empty when GitHub lists no digest (the update then refuses to install)
    pub sha256: String,
    /// true when GitHub marks this release as a pre-release
    #[serde(default)]
    pub prerelease: bool,
}

#[derive(Serialize, Clone, Default)]
pub struct Check {
    pub current: String,
    pub latest: Option<Release>,
    pub newer: bool,
    /// true when on a pre-release build with the channel set back to stable, offering a return to the latest stable release
    pub downgrade: bool,
    /// false when the launcher runs in a checkout of the repository (updates come from git there)
    pub package: bool,
}

#[derive(Serialize, Clone, Default)]
pub struct Status {
    /// idle, running, done, error
    pub state: String,
    /// download, verify, unpack, install, check
    pub phase: String,
    pub done: u64,
    pub total: u64,
    pub message: String,
    pub version: String,
    /// after an install: whether Set up has to build fefw.exe again (None: could not tell)
    pub rebuild: Option<bool>,
    pub rebuild_reason: String,
    /// non-fatal post-install warning (e.g. syncing runtime files into a separate game_dir failed)
    pub warning: String,
}

#[derive(Default)]
pub struct Shared {
    pub status: Mutex<Status>,
    pub cancel: AtomicBool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreId {
    Num(u64),
    Text(String),
}

impl Ord for PreId {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        match (self, other) {
            (PreId::Num(a), PreId::Num(b)) => a.cmp(b),
            (PreId::Num(_), PreId::Text(_)) => Ordering::Less,
            (PreId::Text(_), PreId::Num(_)) => Ordering::Greater,
            (PreId::Text(a), PreId::Text(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for PreId {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Parsed SemVer version with optional pre-release identifiers (0.6.1-beta.2 < 0.6.1-beta.10 < 0.6.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: Vec<PreId>,
}

impl Version {
    pub fn is_prerelease(&self) -> bool {
        !self.pre.is_empty()
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        (self.major, self.minor, self.patch).cmp(&(other.major, other.minor, other.patch)).then_with(|| {
            match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => self.pre.cmp(&other.pre),
            }
        })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Parses "v1.2.3", "1.10", "0.6.1-beta.2", or "0.6.1-rc.1+build" into a SemVer Version.
pub fn parse_version(s: &str) -> Option<Version> {
    let s = s.trim().trim_start_matches(['v', 'V']);
    let s = s.split('+').next().unwrap_or("");
    let (core, pre_str) = match s.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (s, None),
    };
    let mut parts = core.split('.');
    let parse_num = |p: &str| -> Option<u64> {
        if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        p.parse::<u64>().ok()
    };
    let major = parse_num(parts.next()?)?;
    let minor = match parts.next() {
        Some(p) => parse_num(p)?,
        None => 0,
    };
    let patch = match parts.next() {
        Some(p) => parse_num(p)?,
        None => 0,
    };
    if parts.next().is_some() {
        return None;
    }
    let mut pre = Vec::new();
    if let Some(p) = pre_str {
        for seg in p.split('.') {
            if seg.is_empty() || !seg.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
                return None;
            }
            if seg.bytes().all(|b| b.is_ascii_digit()) {
                pre.push(PreId::Num(seg.parse::<u64>().ok()?));
            } else {
                pre.push(PreId::Text(seg.to_string()));
            }
        }
    }
    Some(Version { major, minor, patch, pre })
}

fn system_tool(name: &str) -> PathBuf {
    if !cfg!(windows) {
        return PathBuf::from(name.trim_end_matches(".exe")); // curl and tar from PATH
    }
    let root = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let p = root.join("System32").join(name);
    if p.is_file() {
        p
    } else {
        PathBuf::from(name)
    }
}

pub(crate) fn curl() -> Command {
    let mut c = Command::new(system_tool(CURL));
    c.args(["--fail", "--location", "--silent", "--show-error", "--user-agent", AGENT]);
    crate::setup::quiet(&mut c);
    c
}

/// Ensures an update download URL points at a release asset of `repo` on GitHub over HTTPS.
fn validate_asset_url(url: &str, repo: &str) -> Result<(), String> {
    let prefix = format!("https://github.com/{repo}/releases/download/");
    let Some(rest) = url.strip_prefix(&prefix) else {
        return Err("The release's download URL is not from the expected GitHub repository.".into());
    };
    if rest.is_empty() || rest.bytes().any(|b| b <= 0x20 || b == 0x7f || matches!(b, b'?' | b'#' | b'\\')) {
        return Err("The release's download URL is not valid.".into());
    }
    let segs: Vec<&str> = rest.split('/').collect();
    if segs.len() < 2 || segs.iter().any(|s| s.is_empty() || *s == "." || *s == "..") {
        return Err("The release's download URL is not valid.".into());
    }
    Ok(())
}

fn parse_release_json(v: &serde_json::Value) -> Release {
    let tag = v["tag_name"].as_str().unwrap_or_default();
    let version = tag.trim_start_matches(['v', 'V']).to_string();
    let assets = v["assets"].as_array().cloned().unwrap_or_default();
    let none = serde_json::Value::Null;
    let zip = assets.iter().find(|a| a["name"].as_str().is_some_and(|n| n.starts_with("fefw-recomp-") && n.ends_with(PACKAGE.0))).unwrap_or(&none);
    let digest = zip["digest"].as_str().unwrap_or_default();
    Release {
        name: v["name"].as_str().filter(|s| !s.is_empty()).unwrap_or(tag).to_string(),
        notes: v["body"].as_str().unwrap_or_default().replace("\r\n", "\n"),
        page: v["html_url"].as_str().unwrap_or_default().to_string(),
        asset_name: zip["name"].as_str().unwrap_or_default().to_string(),
        asset_url: zip["browser_download_url"].as_str().unwrap_or_default().to_string(),
        size: zip["size"].as_u64().unwrap_or(0),
        sha256: digest.strip_prefix("sha256:").unwrap_or("").to_ascii_lowercase(),
        prerelease: v["prerelease"].as_bool().unwrap_or(false),
        version,
    }
}

fn select_release_from_list(list: &[serde_json::Value], channel: Channel, by_tag: bool) -> Result<Release, String> {
    let candidates: Vec<Release> = list
        .iter()
        .filter(|v| !v["draft"].as_bool().unwrap_or(false))
        .filter(|v| channel == Channel::Prerelease || !v["prerelease"].as_bool().unwrap_or(false))
        .map(parse_release_json)
        .collect();
    if candidates.is_empty() {
        return Err("No published releases were found.".into());
    }
    if by_tag {
        return Ok(candidates[0].clone());
    }
    let mut best: Option<(Version, &Release)> = None;
    for rel in &candidates {
        if let Some(ver) = parse_version(&rel.version) {
            if best.as_ref().is_none_or(|(b, _)| ver > *b) {
                best = Some((ver, rel));
            }
        }
    }
    Ok(best.map(|(_, r)| r.clone()).unwrap_or_else(|| candidates[0].clone()))
}

fn fetch_json(url: &str) -> Result<serde_json::Value, String> {
    let out = curl()
        .args([
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--retry",
            "2",
            "--retry-all-errors",
            "--max-time",
            "30",
            "--header",
            "Accept: application/vnd.github+json",
            url,
        ])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run {CURL}: {e}"))?;
    if !out.status.success() {
        return Err(format!("Could not reach GitHub: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    serde_json::from_slice(&out.stdout).map_err(|e| format!("GitHub sent an unexpected answer: {e}"))
}

/// The latest published release of REPO for `channel` and its package for this platform. A release without one (Linux, while only
/// the Windows zip is published) comes back with an empty asset: it can be shown, not installed.
pub fn latest(channel: Channel) -> Result<Release, String> {
    match channel {
        Channel::Stable => {
            let url = format!("https://api.github.com/repos/{REPO}/releases/latest");
            let v = fetch_json(&url)?;
            Ok(parse_release_json(&v))
        }
        Channel::Prerelease => {
            let url = format!("https://api.github.com/repos/{REPO}/releases?per_page=10");
            let v = fetch_json(&url)?;
            let list = v.as_array().ok_or_else(|| "GitHub sent an unexpected answer: expected a list of releases.".to_string())?;
            select_release_from_list(list, channel, BUILD_ID.is_some())
        }
    }
}

fn check_against(current: &str, rel: Release, channel: Channel, package: bool, by_tag: bool) -> Check {
    let (newer, downgrade) = if by_tag {
        (!rel.version.is_empty() && rel.version != current.trim_start_matches(['v', 'V']), false)
    } else {
        match (parse_version(&rel.version), parse_version(current)) {
            (Some(a), Some(b)) => {
                let is_newer = a > b;
                let is_downgrade = channel == Channel::Stable && !rel.prerelease && b.is_prerelease() && a <= b;
                (is_newer, is_downgrade)
            }
            _ => (false, false),
        }
    };
    Check { current: current.to_string(), latest: Some(rel), newer, downgrade, package }
}

/// Whether RecompLauncher started us (it sets RECOMPLAUNCHER=1 in what it starts): no update check and no update of our own then.
pub fn managed() -> bool {
    managed_by(std::env::var("RECOMPLAUNCHER").ok().as_deref())
}

fn managed_by(value: Option<&str>) -> bool {
    value == Some("1")
}

pub fn check(current: &str, channel: Channel, package: bool) -> Result<Check, String> {
    if managed() {
        return Err(MANAGED.into());
    }
    let rel = latest(channel)?;
    Ok(check_against(current, rel, channel, package, BUILD_ID.is_some()))
}

pub(crate) fn sha256_file(path: &Path) -> Result<String, String> {
    use sha2::{Digest, Sha256};
    let mut f = fs::File::open(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// Runs one update: download, verify, unpack, install, check. `emit` gets every status change.
pub struct Run<'a> {
    pub shared: &'a Shared,
    pub install: PathBuf,
    pub game_dir: PathBuf,
    pub emit: &'a dyn Fn(Status),
    /// asked just before the files are replaced; Err stops the update there
    pub ready: &'a dyn Fn() -> Result<(), String>,
}

impl Run<'_> {
    fn set(&self, phase: &str, done: u64, total: u64, message: &str) {
        let s = {
            let mut st = self.shared.status.lock().unwrap();
            st.state = "running".into();
            st.phase = phase.into();
            st.done = done;
            st.total = total;
            st.message = message.into();
            st.clone()
        };
        (self.emit)(s);
    }

    fn cancelled(&self) -> Result<(), String> {
        if self.shared.cancel.load(Ordering::SeqCst) {
            Err(CANCELLED.into())
        } else {
            Ok(())
        }
    }

    pub fn run(&self, rel: &Release) -> Result<Status, String> {
        if managed() {
            return Err(MANAGED.into());
        }
        if rel.sha256.len() != 64 {
            return Err(
                "GitHub lists no checksum for this download, so it cannot be verified. Download the package from the release page instead.".into()
            );
        }
        if rel.asset_name.contains(['/', '\\']) || rel.asset_name.contains("..") {
            return Err("The release's file name is not usable.".into());
        }
        validate_asset_url(&rel.asset_url, REPO)?;
        let work = self.install.join(WORK);
        fs::create_dir_all(&work).map_err(|e| format!("cannot create {}: {e}", work.display()))?;
        let zip = self.download(rel, &work)?;
        self.cancelled()?;
        let top = self.unpack(&zip, &work.join("stage"))?;
        self.cancelled()?;
        (self.ready)()?;
        self.set("install", 0, 0, "Installing");
        install(&self.install, &top, &work.join("old"))?;
        let warning = sync_after_install(&self.install, &self.game_dir);
        let _ = fs::remove_file(&zip);
        let _ = fs::remove_dir_all(work.join("stage"));
        self.set("check", 0, 0, "Checking whether the game has to be built again");
        let (rebuild, reason) = rebuild_needed(&self.install, &self.game_dir);
        let st = Status {
            state: "done".into(),
            phase: "done".into(),
            message: format!("Version {} is installed. Restart the launcher to use it.", rel.version),
            version: rel.version.clone(),
            rebuild,
            rebuild_reason: reason,
            warning,
            ..Default::default()
        };
        Ok(st)
    }

    fn download(&self, rel: &Release, work: &Path) -> Result<PathBuf, String> {
        let zip = work.join(&rel.asset_name);
        // a finished download of the same file from an earlier attempt
        if zip.is_file() && fs::metadata(&zip).map(|m| m.len()).unwrap_or(0) == rel.size && sha256_file(&zip)? == rel.sha256 {
            return Ok(zip);
        }
        let part = work.join(format!("{}.part", rel.asset_name));
        let _ = fs::remove_file(&zip);
        let _ = fs::remove_file(&part);
        let mut child = curl()
            .args(["--proto", "=https", "--proto-redir", "=https", "--retry", "3", "--speed-limit", "1024", "--speed-time", "60", "--output"]) // a stalled connection fails after a minute instead of hanging
            .arg(&part)
            .arg(&rel.asset_url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("cannot run {CURL}: {e}"))?;
        let mb = |b: u64| b as f64 / (1024.0 * 1024.0);
        let status = loop {
            if let Some(s) = child.try_wait().map_err(|e| e.to_string())? {
                break s;
            }
            if self.shared.cancel.load(Ordering::SeqCst) {
                let _ = child.kill();
                let _ = child.wait();
                let _ = fs::remove_file(&part);
                return Err(CANCELLED.into());
            }
            let got = fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
            self.set("download", got, rel.size, &format!("Downloading {} ({:.0} of {:.0} MiB)", rel.asset_name, mb(got), mb(rel.size)));
            std::thread::sleep(Duration::from_millis(250));
        };
        if !status.success() {
            let mut err = String::new();
            if let Some(mut e) = child.stderr.take() {
                let _ = e.read_to_string(&mut err);
            }
            let _ = fs::remove_file(&part);
            return Err(format!("The download failed: {}", err.trim()));
        }
        self.set("verify", 0, 0, "Checking the download");
        let got = sha256_file(&part)?;
        if got != rel.sha256 {
            let _ = fs::remove_file(&part);
            return Err(format!("The download is damaged (SHA-256 {got}, expected {}). Try again.", rel.sha256));
        }
        fs::rename(&part, &zip).map_err(|e| format!("cannot rename {}: {e}", part.display()))?;
        Ok(zip)
    }

    /// Unpacks the zip into `stage` and returns its package folder (fefw-recomp-<version>/).
    fn unpack(&self, zip: &Path, stage: &Path) -> Result<PathBuf, String> {
        self.set("unpack", 0, 0, "Unpacking");
        if stage.exists() {
            fs::remove_dir_all(stage).map_err(|e| format!("cannot clear {}: {e}", stage.display()))?;
        }
        fs::create_dir_all(stage).map_err(|e| format!("cannot create {}: {e}", stage.display()))?;
        let mut c = Command::new(system_tool(TAR));
        // -m: do not restore the file times. The files only need to be there; a zip with a time the file system cannot hold
        // ("Can't restore time: Invalid argument", seen on some Windows setups) must not fail the whole update.
        c.arg("-xmf").arg(zip).arg("-C").arg(stage);
        crate::setup::quiet(&mut c);
        let out = c.stdin(Stdio::null()).output().map_err(|e| format!("cannot run {TAR}: {e}"))?;
        if !out.status.success() && !only_time_errors(&String::from_utf8_lossy(&out.stderr)) {
            return Err(format!("Unpacking failed: {}", String::from_utf8_lossy(&out.stderr).trim()));
        }
        let top = single_top_dir(stage)?;
        verify_extracted_tree(&top)?;
        for need in PACKAGE.2 {
            if !top.join(need).is_file() {
                return Err(format!("The package is missing {need}."));
            }
        }
        Ok(top)
    }
}

/// Requires `stage` to contain a single real directory (no stray sibling files or symlinks).
fn single_top_dir(stage: &Path) -> Result<PathBuf, String> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(stage).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let ft = entry.file_type().map_err(|e| e.to_string())?;
        entries.push((entry.path(), ft));
    }
    match entries.as_slice() {
        [(one, ft)] if ft.is_dir() && !ft.is_symlink() => Ok(one.clone()),
        _ => Err("The package does not have the expected layout.".into()),
    }
}

/// Verifies every entry in an unpacked package stays contained within `top`: only regular files, directories, and
/// relative symlinks whose targets do not escape `top` are allowed.
fn verify_extracted_tree(top: &Path) -> Result<(), String> {
    use std::path::Component;
    let canon_top = fs::canonicalize(top).map_err(|e| format!("cannot inspect unpacked package: {e}"))?;
    let mut stack = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        let dir = top.join(&rel);
        for entry in fs::read_dir(&dir).map_err(|e| format!("cannot inspect {}: {e}", dir.display()))? {
            let entry = entry.map_err(|e| format!("cannot inspect {}: {e}", dir.display()))?;
            let ft = entry.file_type().map_err(|e| format!("cannot inspect {}: {e}", entry.path().display()))?;
            let r = rel.join(entry.file_name());
            if ft.is_dir() {
                stack.push(r);
            } else if ft.is_symlink() {
                let path = top.join(&r);
                let target = fs::read_link(&path).map_err(|e| format!("cannot read link {}: {e}", r.display()))?;
                if target.is_absolute() {
                    return Err(format!("The package contains an unsafe link: {}", r.display()));
                }
                let mut depth = rel.components().count();
                for comp in target.components() {
                    match comp {
                        Component::CurDir => {}
                        Component::Normal(_) => depth += 1,
                        Component::ParentDir => {
                            if depth == 0 {
                                return Err(format!("The package contains an unsafe link: {}", r.display()));
                            }
                            depth -= 1;
                        }
                        Component::RootDir | Component::Prefix(_) => {
                            return Err(format!("The package contains an unsafe link: {}", r.display()));
                        }
                    }
                }
                let canon = fs::canonicalize(&path).map_err(|_| format!("The package contains an unresolved link: {}", r.display()))?;
                if !canon.starts_with(&canon_top) {
                    return Err(format!("The package contains an unsafe link: {}", r.display()));
                }
            } else if !ft.is_file() {
                return Err(format!("The package contains an unsupported entry: {}", r.display()));
            }
        }
    }
    Ok(())
}

/// True when every line tar printed is a failure to set a file time (the contents were written). The package check after
/// unpacking still catches a missing file.
fn only_time_errors(stderr: &str) -> bool {
    let mut any = false;
    for l in stderr.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let l = l.to_ascii_lowercase();
        if l.contains("error exit delayed") {
            // bsdtar's closing line after any non-fatal error
            continue;
        }
        if !l.contains("can't restore time") && !l.contains("cannot utime") {
            return false;
        }
        any = true;
    }
    any
}

/// Files of a tree, as paths relative to `root` (sorted).
fn walk(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        let Ok(rd) = fs::read_dir(root.join(&rel)) else { continue };
        for e in rd.flatten() {
            let r = rel.join(e.file_name());
            match e.file_type() {
                Ok(ft) if ft.is_dir() => stack.push(r),
                Ok(_) => out.push(r),
                Err(_) => {}
            }
        }
    }
    out.sort();
    out
}

/// fs::rename with a few retries: antivirus scanners and the search indexer hold new files open for a moment.
pub(crate) fn rename_retry(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut wait = 100;
    loop {
        match fs::rename(from, to) {
            Err(e) if wait <= 1600 && e.kind() == std::io::ErrorKind::PermissionDenied => {
                std::thread::sleep(Duration::from_millis(wait));
                wait *= 2;
            }
            r => return r,
        }
    }
}

/// Puts the new package `top` in place over `install`, file by file (a folder cannot be renamed while anything holds a handle
/// under it, a file can). Each old file goes to `old` first: the files the new package replaces, and in the package's own folders
/// (those the new package has, such as tools/) the files it no longer has. Anything else in the install folder (fefw.exe,
/// fefw.ini, save/, shader_cache/, build/) is left alone. Any failure moves back what was already moved. The running launcher
/// can be moved too (Windows allows renaming a running exe; on Linux the running AppImage keeps its old file until it exits).
pub fn install(install: &Path, top: &Path, old: &Path) -> Result<(), String> {
    if old.exists() {
        fs::remove_dir_all(old).map_err(|e| format!("cannot clear {} (close any program using it): {e}", old.display()))?;
    }
    fs::create_dir_all(old).map_err(|e| format!("cannot create {}: {e}", old.display()))?;
    let new_files = walk(top);
    let new_set: std::collections::HashSet<&PathBuf> = new_files.iter().collect();
    // the package's own folders: their files that the new package does not have are stale
    let mut stale = Vec::new();
    for e in fs::read_dir(top).map_err(|e| e.to_string())?.flatten() {
        if e.path().is_dir() {
            let name = PathBuf::from(e.file_name());
            // locales/ holds the shipped language tables, but the player may have put their own translation there too:
            // a table the package does not ship is not stale, it is theirs.
            if name.to_string_lossy().eq_ignore_ascii_case("locales") {
                continue;
            }
            stale.extend(walk(&install.join(&name)).into_iter().map(|r| name.join(r)).filter(|r| !new_set.contains(r)));
        }
    }
    // (relative path, the old file was moved to old/, a new file was moved in)
    let mut done: Vec<(PathBuf, bool, bool)> = Vec::new();
    let mut step = || -> Result<(), String> {
        let aside = |rel: &Path| -> Result<(), String> {
            let target = install.join(rel);
            let dest = old.join(rel);
            if let Some(d) = dest.parent() {
                fs::create_dir_all(d).map_err(|e| format!("cannot create {}: {e}", d.display()))?;
            }
            rename_retry(&target, &dest)
                .map_err(|e| format!("cannot move {} aside (is the game or another program using it?): {e}", target.display()))
        };
        for rel in &stale {
            aside(rel)?;
            done.push((rel.clone(), true, false));
        }
        for rel in &new_files {
            let target = install.join(rel);
            // symlink_metadata: a symlink (python-build-standalone has them) whose target was moved aside still counts
            let had = fs::symlink_metadata(&target).is_ok();
            // a language file is added, never replaced: the copy in the install folder may be the player's own. The new
            // launcher brings the unedited ones up to date itself (shipped.rs).
            let shared = rel.components().next().is_some_and(|c| c.as_os_str().to_string_lossy().eq_ignore_ascii_case("locales"));
            if had && shared {
                continue;
            }
            if had {
                aside(rel)?;
            }
            done.push((rel.clone(), had, false));
            if let Some(d) = target.parent() {
                fs::create_dir_all(d).map_err(|e| format!("cannot create {}: {e}", d.display()))?;
            }
            rename_retry(&top.join(rel), &target).map_err(|e| format!("cannot put {} in place: {e}", target.display()))?;
            done.last_mut().unwrap().2 = true;
        }
        Ok(())
    };
    if let Err(e) = step() {
        for (rel, had, placed) in done.iter().rev() {
            let target = install.join(rel);
            if *placed {
                let _ = fs::remove_file(&target);
            }
            if *had {
                let _ = rename_retry(&old.join(rel), &target);
            }
        }
        return Err(format!("{e} Nothing was changed."));
    }
    Ok(())
}

/// Brings a separate Run folder's runtime files in step with the newly installed package. Failures are reported as a
/// warning rather than failing the update, because the package itself is already installed and Play / Set up retry the sync.
fn sync_after_install(install: &Path, game_dir: &Path) -> String {
    if !game_dir.is_dir() {
        return String::new();
    }
    match crate::play::sync_runtime_files(install, game_dir) {
        Ok(()) => String::new(),
        Err(e) => format!("Could not update runtime files in {}: {e}", crate::dump::fwd(game_dir)),
    }
}

/// Whether the installed package's tools would rebuild fefw.exe: the package's own `fefw_build.py --check`.
pub fn rebuild_needed(install: &Path, game_dir: &Path) -> (Option<bool>, String) {
    let tools = install.join("tools");
    if !game_dir.join("fefw.exe").is_file() {
        return (Some(true), "fefw.exe is not built yet".into());
    }
    let mut c = Command::new(crate::setup::package_python(&tools));
    c.arg("-I").arg(tools.join("build").join("fefw_build.py")).arg("--check").arg("--game").arg(game_dir);
    if let Some(v) = crate::cpu::build_variant() {
        c.args(["--cpu", v]);
    }
    crate::setup::quiet(&mut c);
    match c.stdin(Stdio::null()).output() {
        Ok(o) => {
            let text = String::from_utf8_lossy(&o.stdout).to_string() + &String::from_utf8_lossy(&o.stderr);
            let last = text.lines().map(str::trim).rfind(|l| !l.is_empty()).unwrap_or_default();
            // --check prints {"current": ..., "reason": "..."}
            let reason = serde_json::from_str::<serde_json::Value>(last)
                .ok()
                .and_then(|v| v["reason"].as_str().map(String::from))
                .unwrap_or_else(|| last.to_string());
            (Some(!o.status.success()), reason)
        }
        Err(e) => (None, format!("cannot run the build check: {e}")),
    }
}

/// At start: removes what an earlier update left behind (the previous version, downloads, the unpacked package).
pub fn cleanup(install: &Path) {
    let work = install.join(WORK);
    if work.is_dir() {
        let _ = fs::remove_dir_all(work.join("old"));
        let _ = fs::remove_dir_all(work.join("stage"));
        if let Ok(rd) = fs::read_dir(&work) {
            for e in rd.flatten() {
                if e.path().extension().is_some_and(|x| x == "part") {
                    let _ = fs::remove_file(e.path());
                }
            }
        }
        let _ = fs::remove_dir(&work); // only when empty: a finished download is kept for a retry
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recomplauncher_updates_the_game_itself() {
        assert!(managed_by(Some("1")));
        assert!(!managed_by(None), "started any other way: as before");
        assert!(!managed_by(Some("")));
        assert!(!managed_by(Some("0")));
    }

    #[test]
    fn validates_asset_urls() {
        let repo = "metrist38/fefw-recomp";
        assert!(validate_asset_url("https://github.com/metrist38/fefw-recomp/releases/download/v0.5.2/fefw-recomp-0.5.2-win64.zip", repo).is_ok());
        assert!(validate_asset_url(
            "https://github.com/metrist38/fefw-recomp/releases/download/release/0.5.2/fefw-recomp-0.5.2-linux-x64.tar.gz",
            repo
        )
        .is_ok());
        assert!(validate_asset_url("http://github.com/metrist38/fefw-recomp/releases/download/v0.5.2/a.zip", repo).is_err());
        assert!(validate_asset_url("https://evil.example/metrist38/fefw-recomp/releases/download/v0.5.2/a.zip", repo).is_err());
        assert!(validate_asset_url("https://github.com/other/fefw-recomp/releases/download/v0.5.2/a.zip", repo).is_err());
        assert!(validate_asset_url("https://github.com/metrist38/fefw-recomp/releases/download/v0.5.2", repo).is_err());
        assert!(validate_asset_url("https://github.com/metrist38/fefw-recomp/releases/download/v0.5.2/../evil/a.zip", repo).is_err());
        assert!(validate_asset_url("https://github.com/metrist38/fefw-recomp/releases/download/v0.5.2/a.zip?x=1", repo).is_err());
        assert!(validate_asset_url("https://github.com/metrist38/fefw-recomp/releases/download/v0.5.2/a.zip#frag", repo).is_err());
        assert!(validate_asset_url("file:///etc/passwd", repo).is_err());
    }

    #[test]
    fn single_top_dir_rejects_stray_entries() {
        let stage = tmp("std1");
        put(stage.join("pkg/fefw_rt.dll"), "dll");
        assert_eq!(single_top_dir(&stage).unwrap(), stage.join("pkg"));

        // Stray sibling file alongside the package directory must be rejected.
        put(stage.join("stray.txt"), "bad");
        assert!(single_top_dir(&stage).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn verify_extracted_tree_checks_symlinks() {
        use std::os::unix::fs::symlink;

        let ok_top = tmp("vt-ok");
        put(ok_top.join("tools/python/bin/python3.12"), "bin");
        fs::create_dir_all(ok_top.join("tools/python/lib")).unwrap();
        symlink("python3.12", ok_top.join("tools/python/bin/python3")).unwrap();
        symlink("../bin/python3.12", ok_top.join("tools/python/lib/python3")).unwrap();
        assert!(verify_extracted_tree(&ok_top).is_ok());

        let esc_top = tmp("vt-esc");
        put(esc_top.join("tools/a.py"), "ok");
        symlink("../../outside", esc_top.join("tools/escape")).unwrap();
        assert!(verify_extracted_tree(&esc_top).is_err());

        let abs_top = tmp("vt-abs");
        put(abs_top.join("tools/a.py"), "ok");
        symlink("/etc/hosts", abs_top.join("tools/abs")).unwrap();
        assert!(verify_extracted_tree(&abs_top).is_err());

        // Chained link escaping through a `.` alias when the final target does not exist must be rejected.
        let chain_top = tmp("vt-chain");
        symlink(".", chain_top.join("a")).unwrap();
        symlink("a/../outside", chain_top.join("b")).unwrap();
        assert!(verify_extracted_tree(&chain_top).is_err());

        let stage_sym = tmp("vt-stage-sym");
        let outside = tmp("vt-outside");
        put(outside.join("fefw_rt.dll"), "dll");
        symlink(&outside, stage_sym.join("pkg")).unwrap();
        assert!(single_top_dir(&stage_sym).is_err());
    }

    #[test]
    fn unpacking_tolerates_only_time_errors() {
        // #129: tar could not set the file times (some Windows file systems); the files themselves were written
        assert!(only_time_errors(
            "fefw-recomp-0.1.7/fefw.exe: Can't restore time: Invalid argument\nfefw-recomp-0.1.7/LEGAL.txt: Can't restore time: Invalid argument\n"
        ));
        assert!(only_time_errors("a: Can't restore time: Invalid argument\ntar.exe: Error exit delayed from previous errors.\n"));
        assert!(!only_time_errors("a: Can't restore time: Invalid argument\ntar: b: Cannot open: Permission denied\n"));
        assert!(!only_time_errors("tar.exe: Error exit delayed from previous errors.\n"));
        assert!(!only_time_errors("fefw-recomp-0.1.7/a: Cannot open: No space left on device"));
        assert!(!only_time_errors(""));
    }

    #[test]
    fn versions() {
        let v = |s: &str| parse_version(s).expect(s);
        assert_eq!(v("v0.1.2"), Version { major: 0, minor: 1, patch: 2, pre: vec![] });
        assert_eq!(v("1.10"), Version { major: 1, minor: 10, patch: 0, pre: vec![] });
        assert_eq!(v("0.2.0-rc1"), Version { major: 0, minor: 2, patch: 0, pre: vec![PreId::Text("rc1".into())] });
        assert!(v("0.1.10") > v("0.1.9"));
        assert!(v("0.6.1-beta.1") > v("0.6.0"));
        assert!(v("0.6.1-beta.2") > v("0.6.1-beta.1"));
        assert!(v("0.6.1-beta.10") > v("0.6.1-beta.2"));
        assert!(v("0.6.1-rc.1") > v("0.6.1-beta.10"));
        assert!(v("0.6.1") > v("0.6.1-rc.1"));
        assert_eq!(v("0.6.1+build.42"), v("0.6.1"));
        assert!(v("0.6.1-beta.1").is_prerelease());
        assert!(!v("0.6.1").is_prerelease());
        assert_eq!(parse_version("dev"), None);
        assert_eq!(parse_version("0.6.1-"), None);
        assert_eq!(parse_version("0.6.1-beta..1"), None);
        assert_eq!(parse_version("1.2.3.4"), None);
    }

    #[test]
    fn prerelease_selection_and_rollback() {
        let releases = vec![
            serde_json::json!({"tag_name": "v0.6.2-beta.1", "draft": true, "prerelease": true, "assets": []}),
            serde_json::json!({"tag_name": "v0.6.1-beta.2", "draft": false, "prerelease": true, "assets": []}),
            serde_json::json!({"tag_name": "v0.6.1-beta.1", "draft": false, "prerelease": true, "assets": []}),
            serde_json::json!({"tag_name": "v0.6.0", "draft": false, "prerelease": false, "assets": []}),
        ];
        // Pre-release channel skips drafts and picks highest SemVer.
        let pre = select_release_from_list(&releases, Channel::Prerelease, false).unwrap();
        assert_eq!(pre.version, "0.6.1-beta.2");
        assert!(pre.prerelease);
        // Stable channel ignores pre-releases.
        let stable = select_release_from_list(&releases, Channel::Stable, false).unwrap();
        assert_eq!(stable.version, "0.6.0");
        assert!(!stable.prerelease);

        // Beta tester on 0.6.1-beta.1 gets 0.6.1-beta.2 on Prerelease channel.
        let c = check_against("0.6.1-beta.1", pre.clone(), Channel::Prerelease, true, false);
        assert!(c.newer && !c.downgrade);

        // Beta tester switching back to Stable while on 0.6.1-beta.1 gets a return-to-stable offer for 0.6.0.
        let c = check_against("0.6.1-beta.1", stable.clone(), Channel::Stable, true, false);
        assert!(!c.newer && c.downgrade);

        // Once final 0.6.1 ships, a beta tester on 0.6.1-beta.2 graduates forward on either channel.
        let final_rel = Release { version: "0.6.1".into(), prerelease: false, ..Default::default() };
        let with_final = vec![
            serde_json::json!({"tag_name": "v0.6.1-beta.2", "draft": false, "prerelease": true, "assets": []}),
            serde_json::json!({"tag_name": "v0.6.1", "draft": false, "prerelease": false, "assets": []}),
        ];
        let picked = select_release_from_list(&with_final, Channel::Prerelease, false).unwrap();
        assert_eq!(picked.version, "0.6.1");
        assert!(!picked.prerelease);
        let c = check_against("0.6.1-beta.2", final_rel.clone(), Channel::Stable, true, false);
        assert!(c.newer && !c.downgrade);
        let c = check_against("0.6.1-beta.2", final_rel, Channel::Prerelease, true, false);
        assert!(c.newer && !c.downgrade);

        // Stable user on 0.6.0 with Stable channel sees neither newer nor downgrade.
        let c = check_against("0.6.0", stable, Channel::Stable, true, false);
        assert!(!c.newer && !c.downgrade);
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("fefw-upd-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }
    fn put(p: PathBuf, s: &str) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, s).unwrap();
    }
    fn get(p: PathBuf) -> String {
        fs::read_to_string(p).unwrap_or_else(|_| "<none>".into())
    }

    #[test]
    fn install_replaces_package_files_only() {
        let (inst, top, old) = (tmp("i1"), tmp("t1"), tmp("o1").join("old"));
        put(inst.join("fefw_rt.dll"), "old dll");
        put(inst.join("tools/a.py"), "old a");
        put(inst.join("tools/gone.py"), "stale");
        put(inst.join("fefw.ini"), "player ini");
        put(inst.join("save/x"), "player save");
        put(top.join("fefw_rt.dll"), "new dll");
        put(top.join("tools/a.py"), "new a");
        put(top.join("tools/sub/b.py"), "new b");
        install(&inst, &top, &old).unwrap();
        assert_eq!(get(inst.join("fefw_rt.dll")), "new dll");
        assert_eq!(get(inst.join("tools/a.py")), "new a");
        assert_eq!(get(inst.join("tools/sub/b.py")), "new b");
        assert!(!inst.join("tools/gone.py").exists());
        assert_eq!(get(inst.join("fefw.ini")), "player ini");
        assert_eq!(get(inst.join("save/x")), "player save");
        assert_eq!(get(old.join("fefw_rt.dll")), "old dll");
        assert_eq!(get(old.join("tools/gone.py")), "stale");
    }

    #[test]
    fn install_adds_language_tables_without_replacing_the_players_own() {
        let (inst, top, old) = (tmp("i3"), tmp("t3"), tmp("o3").join("old"));
        put(inst.join("locales/zh.ini"), "the player's own zh");
        put(inst.join("locales/mine.ini"), "a table the player wrote");
        put(top.join("locales/zh.ini"), "the shipped zh");
        put(top.join("fefw_rt.dll"), "new dll");
        install(&inst, &top, &old).unwrap();
        // the shipped table does not overwrite the copy already there
        assert_eq!(get(inst.join("locales/zh.ini")), "the player's own zh");
        // and a table only the player has is not treated as stale
        assert_eq!(get(inst.join("locales/mine.ini")), "a table the player wrote");
        assert_eq!(get(inst.join("fefw_rt.dll")), "new dll");

        // with no copy there yet, the shipped table is put in place
        let (inst2, top2, old2) = (tmp("i4"), tmp("t4"), tmp("o4").join("old"));
        put(top2.join("locales/zh.ini"), "the shipped zh");
        put(top2.join("fefw_rt.dll"), "new dll");
        install(&inst2, &top2, &old2).unwrap();
        assert_eq!(get(inst2.join("locales/zh.ini")), "the shipped zh");
    }

    #[test]
    fn install_rolls_back_on_failure() {
        let (inst, top, old) = (tmp("i2"), tmp("t2"), tmp("o2").join("old"));
        put(inst.join("fefw_rt.dll"), "old dll");
        put(inst.join("tools/a.py"), "old a");
        put(inst.join("tools/gone.py"), "stale");
        put(inst.join("zz"), "a file where the new package has a folder");
        put(top.join("fefw_rt.dll"), "new dll");
        put(top.join("tools/a.py"), "new a");
        put(top.join("zz/inner"), "cannot go under a file");
        // zz is a file in the install but a folder in the package: zz/inner cannot be created, after the other files moved
        assert!(install(&inst, &top, &old).is_err());
        assert_eq!(get(inst.join("fefw_rt.dll")), "old dll");
        assert_eq!(get(inst.join("tools/a.py")), "old a");
        assert_eq!(get(inst.join("tools/gone.py")), "stale");
        assert_eq!(get(inst.join("zz")), "a file where the new package has a folder");
    }

    #[test]
    fn sync_after_install_reports_failure_as_warning() {
        let (inst, game) = (tmp("si"), tmp("sg"));
        // Missing fefw_rt.dll in install_dir produces a warning rather than failing the update.
        let warn = sync_after_install(&inst, &game);
        assert!(warn.contains("Could not update runtime files"));
        assert!(warn.contains("fefw_rt.dll"));

        // With fefw_rt.dll present, the separate game_dir is updated with no warning.
        put(inst.join("fefw_rt.dll"), "new dll");
        put(game.join("fefw_rt.dll"), "old dll");
        assert_eq!(sync_after_install(&inst, &game), "");
        assert_eq!(get(game.join("fefw_rt.dll")), "new dll");

        // A non-existent game_dir is skipped with no warning.
        assert_eq!(sync_after_install(&inst, &inst.join("does-not-exist")), "");
    }

    /// End to end against GitHub: FEFW_UPDATE_TEST_DIR = an unpacked older package (fefw-recomp-<old>/ contents).
    /// cargo test --release -- --ignored update_end_to_end --nocapture
    #[test]
    #[ignore]
    fn update_end_to_end() {
        let install = PathBuf::from(std::env::var("FEFW_UPDATE_TEST_DIR").expect("FEFW_UPDATE_TEST_DIR"));
        let rel = latest(Channel::Stable).expect("latest");
        println!("latest {} {} {} sha256 {}", rel.version, rel.asset_name, rel.size, rel.sha256);
        let shared = Shared::default();
        let emit = |s: Status| {
            if s.phase != "download" || s.done % (16 << 20) < 200_000 {
                println!("{} {} {}/{} {}", s.state, s.phase, s.done, s.total, s.message)
            }
        };
        let run = Run { shared: &shared, install: install.clone(), game_dir: install.clone(), emit: &emit, ready: &|| Ok(()) };
        let st = run.run(&rel).expect("update");
        println!("done: {} rebuild {:?} ({})", st.message, st.rebuild, st.rebuild_reason);
        assert!(install.join("fefw_rt.dll").is_file() && install.join("tools/build/fefw_build.py").is_file());
        assert!(install.join("update/old/fefw_rt.dll").is_file());
        cleanup(&install);
        assert!(!install.join("update/old").exists());
    }
}
