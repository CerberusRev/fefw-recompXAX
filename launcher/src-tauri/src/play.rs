// SPDX-License-Identifier: GPL-3.0-or-later
//! Starts fefw.exe in the run folder, watches it, and reports how it ended. On Linux fefw.exe (a Windows program) runs through a
//! runner: the launcher's `runner` setting, else Steam's own Proton, else umu-run, else wine.

use serde::Serialize;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};
use tauri::{AppHandle, Emitter, Manager};

/// Files the launcher may open for the player, by name, inside the run folder (the runtime writes the reports next to the log).
pub const REPORT_FILES: [&str; 4] = ["fefw_crash.txt", "fefw_freeze.txt", "fefw_fatal.txt", "fefw.log"];

#[derive(Serialize, Clone, Default)]
pub struct ReportFile {
    pub name: String,
    /// written since this run started
    pub fresh: bool,
}

#[derive(Serialize, Clone)]
pub struct Status {
    /// Monotonic revision so the frontend can ignore any out-of-order event.
    pub seq: u64,
    /// "idle", "running" or "exited"
    pub state: String,
    /// true after the player clicked Stop while the game is still shutting down
    pub stopping: bool,
    /// true when the finished run was stopped from the launcher
    pub stopped: bool,
    pub code: Option<i32>,
    pub crashed: bool,
    pub files: Vec<ReportFile>,
    pub message: String,
}

impl Default for Status {
    fn default() -> Self {
        Status { seq: 0, state: "idle".into(), stopping: false, stopped: false, code: None, crashed: false, files: vec![], message: String::new() }
    }
}

/// How long Stop waits for a clean shutdown (saving controls.ini and flushing the pipeline cache) before force-terminating.
const STOP_GRACE: Duration = Duration::from_secs(5);

/// Per-run environment tag inherited by the runner and its children on Unix so Stop can identify and clean up
/// every process belonging to this run (even if reparented or after the runner exits) without touching other sessions
/// or unrelated processes.
#[cfg(unix)]
const RUN_ENV_KEY: &str = "NXRT_LAUNCHER_RUN_ID";

struct StopTarget {
    run_id: u64,
    pid: u32,
    dirs: Vec<PathBuf>,
    run_tag: String,
}

struct Running {
    run_id: u64,
    pid: Option<u32>,
    dirs: Vec<PathBuf>,
    run_tag: String,
    stop_requested: bool,
    stop_active: bool,
    root_exited: bool,
}

#[derive(Default)]
struct Inner {
    status: Status,
    running: Option<Running>,
    next_run_id: u64,
    seq: u64,
}

impl Inner {
    fn set_status(&mut self, mut status: Status) {
        self.seq += 1;
        status.seq = self.seq;
        self.status = status;
    }
}

#[derive(Default)]
struct Shared {
    inner: Mutex<Inner>,
    /// Serializes `game-status` emissions and tracks the highest published `Status::seq` so out-of-order delivery is impossible.
    emit_mu: Mutex<u64>,
    changed: Condvar,
}

impl Shared {
    fn begin_run(&self, dirs: Vec<PathBuf>) -> Result<(u64, String), String> {
        let mut g = self.inner.lock().unwrap();
        if g.status.state == "running" {
            return Err("The game is already running.".into());
        }
        g.next_run_id += 1;
        let run_id = g.next_run_id;
        let stamp = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let run_tag = format!("{}-{run_id}-{stamp}", std::process::id());
        g.set_status(Status { state: "running".into(), message: "Starting fefw.exe...".into(), ..Default::default() });
        g.running =
            Some(Running { run_id, pid: None, dirs, run_tag: run_tag.clone(), stop_requested: false, stop_active: false, root_exited: false });
        Ok((run_id, run_tag))
    }

    /// Records the spawned child's PID. If Stop was clicked before `spawn()` returned, arms cleanup and returns the target
    /// without clobbering the `stopping` status.
    fn record_spawn(&self, run_id: u64, pid: u32) -> Option<StopTarget> {
        let mut g = self.inner.lock().unwrap();
        let r = g.running.as_mut().filter(|r| r.run_id == run_id)?;
        r.pid = Some(pid);
        if r.stop_requested {
            r.stop_active = true;
            return Some(StopTarget { run_id, pid, dirs: r.dirs.clone(), run_tag: r.run_tag.clone() });
        }
        g.set_status(Status { state: "running".into(), message: format!("fefw.exe started (process {pid})"), ..Default::default() });
        None
    }

    /// Marks the active run as stopping. Returns `(status_changed, target_to_stop_now)`.
    fn request_stop(&self) -> (bool, Option<StopTarget>) {
        let mut g = self.inner.lock().unwrap();
        let Some(r) = g.running.as_mut() else {
            return (false, None);
        };
        if r.root_exited || r.stop_requested {
            return (false, None);
        }
        r.stop_requested = true;
        let target = r.pid.map(|pid| {
            r.stop_active = true;
            StopTarget { run_id: r.run_id, pid, dirs: r.dirs.clone(), run_tag: r.run_tag.clone() }
        });
        g.set_status(Status { state: "running".into(), stopping: true, message: "Stopping fefw.exe...".into(), ..Default::default() });
        (true, target)
    }

    /// Marks the root child process as reaped so stop cleanup never signals a reused root PID again,
    /// while keeping `status.state == "running"` until stop cleanup and post-exit log snapshotting finish.
    fn mark_root_exited(&self, run_id: u64) -> bool {
        let mut g = self.inner.lock().unwrap();
        let mut stopped = false;
        if let Some(r) = g.running.as_mut().filter(|r| r.run_id == run_id) {
            r.root_exited = true;
            r.pid = None;
            stopped = r.stop_requested;
        }
        self.changed.notify_all();
        stopped
    }

    fn mark_stop_done(&self, run_id: u64) {
        let mut g = self.inner.lock().unwrap();
        if let Some(r) = g.running.as_mut().filter(|r| r.run_id == run_id) {
            r.stop_active = false;
        }
        self.changed.notify_all();
    }

    fn wait_for_stop_cleanup(&self, run_id: u64) {
        let mut g = self.inner.lock().unwrap();
        while g.running.as_ref().is_some_and(|r| r.run_id == run_id && r.stop_active) {
            g = self.changed.wait(g).unwrap();
        }
    }

    fn finish_run(&self, run_id: u64, status: Status) {
        let mut g = self.inner.lock().unwrap();
        if g.running.as_ref().is_some_and(|r| r.run_id == run_id) {
            g.running = None;
        }
        g.set_status(status);
        self.changed.notify_all();
    }

    /// Emits the latest status through `emit` strictly in ascending `Status::seq` order without holding `inner` during emission.
    fn publish_with(&self, mut emit: impl FnMut(&Status)) {
        let mut last = self.emit_mu.lock().unwrap();
        loop {
            let current = self.inner.lock().unwrap().status.clone();
            if current.seq <= *last {
                return;
            }
            emit(&current);
            *last = current.seq;
        }
    }

    fn publish_status(&self, app: &AppHandle) {
        self.publish_with(|s| {
            let _ = app.emit("game-status", s);
        });
    }

    #[cfg(unix)]
    fn is_root_alive(&self, run_id: u64) -> bool {
        self.inner.lock().unwrap().running.as_ref().is_some_and(|r| r.run_id == run_id && !r.root_exited)
    }

    /// Waits up to `timeout` for `run_id`'s root child process to exit. Returns `true` if it has exited, `false` if still running.
    fn wait_for_root_exit(&self, run_id: u64, timeout: Duration) -> bool {
        let still_alive = |inner: &Inner| inner.running.as_ref().is_some_and(|r| r.run_id == run_id && !r.root_exited);
        let mut g = self.inner.lock().unwrap();
        if !still_alive(&g) {
            return true;
        }
        if timeout.is_zero() {
            return false;
        }
        let deadline = Instant::now() + timeout;
        while still_alive(&g) {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            if rem.is_zero() {
                return false;
            }
            let (next, res) = self.changed.wait_timeout(g, rem).unwrap();
            g = next;
            if res.timed_out() {
                return !still_alive(&g);
            }
        }
        true
    }
}

#[derive(Clone, Default)]
pub struct PlayState(Arc<Shared>);

impl PlayState {
    pub fn status(&self) -> Status {
        self.0.inner.lock().unwrap().status.clone()
    }

    pub fn is_running(&self) -> bool {
        self.0.inner.lock().unwrap().status.state == "running"
    }
}

pub(crate) fn report_files(dir: &Path, started: SystemTime) -> Vec<ReportFile> {
    REPORT_FILES
        .iter()
        .filter_map(|n| {
            let md = std::fs::metadata(dir.join(n)).ok()?;
            let fresh = md.modified().map(|m| m + Duration::from_secs(2) >= started).unwrap_or(false);
            Some(ReportFile { name: n.to_string(), fresh })
        })
        .collect()
}

/// The command that starts fefw.exe: the program and its arguments before the exe. On Windows nothing (the exe itself). On Linux
/// `custom` (the runner setting, split into words like a shell does, so `"/path/Proton - Experimental/proton" run` works), else
/// Steam's Proton (in the Steam Linux Runtime, as Steam starts a game), else umu-run, else wine.
pub fn runner(custom: &str) -> Result<Vec<String>, String> {
    if cfg!(windows) {
        return Ok(vec![]);
    }
    let words = words(custom);
    if !words.is_empty() {
        return Ok(words);
    }
    if let Some(w) = steam_proton() {
        return Ok(w);
    }
    for r in ["umu-run", "wine"] {
        if on_path(r) {
            let prefix = wine_prefix(|k| std::env::var_os(k)).map(|p| format!("WINEPREFIX={}", p.to_string_lossy()));
            return Ok(prefix.into_iter().chain([r.to_string()]).collect());
        }
    }
    Err("fefw.exe is a Windows program: on Linux it runs through Proton or Wine. Install Steam and its Proton (Library, Tools, Proton Experimental), umu-launcher (umu-run) or \
         Wine, or set the runner in Settings."
        .into())
}

/// RecompLauncher's data folder for this game (`RECOMPLAUNCHER_DATA`, which it sets for its setup step): the Wine prefix goes
/// there, so nothing is written outside the game's folders. None when not run by it.
fn launcher_data(var: &impl Fn(&str) -> Option<std::ffi::OsString>) -> Option<PathBuf> {
    var("RECOMPLAUNCHER_DATA").map(PathBuf::from).filter(|p| p.is_absolute())
}

/// The prefix for Steam's Proton (STEAM_COMPAT_DATA_PATH): `<RECOMPLAUNCHER_DATA>/proton` under RecompLauncher, else
/// ~/.local/share/fefw-recomp/proton.
fn proton_prefix(var: impl Fn(&str) -> Option<std::ffi::OsString>) -> Option<PathBuf> {
    if let Some(d) = launcher_data(&var) {
        return Some(d.join("proton"));
    }
    let xdg = var("XDG_DATA_HOME").map(PathBuf::from).filter(|p| p.is_absolute());
    let data = xdg.or_else(|| var("HOME").map(|h| PathBuf::from(h).join(".local/share")))?;
    Some(data.join("fefw-recomp/proton"))
}

/// The WINEPREFIX for umu-run and wine: `<RECOMPLAUNCHER_DATA>/wine` under RecompLauncher (unless WINEPREFIX is set), else None
/// (their own default prefix, as before).
fn wine_prefix(var: impl Fn(&str) -> Option<std::ffi::OsString>) -> Option<PathBuf> {
    if var("WINEPREFIX").is_some_and(|p| !p.is_empty()) {
        return None;
    }
    launcher_data(&var).map(|d| d.join("wine"))
}

/// The values of `"key" "value"` lines in a Valve KeyValues file (libraryfolders.vdf, toolmanifest.vdf, appmanifest_*.acf).
fn vdf_values(text: &str, key: &str) -> Vec<String> {
    let quoted = format!("\"{key}\"");
    text.lines()
        .filter_map(|l| l.trim().strip_prefix(quoted.as_str()))
        .filter_map(|rest| rest.trim().strip_prefix('"').and_then(|v| v.strip_suffix('"')))
        .map(|v| v.replace("\\\\", "\\"))
        .collect()
}

/// (Steam root, its library folders) from libraryfolders.vdf. None without Steam.
pub(crate) fn steam_libraries() -> Option<(PathBuf, Vec<PathBuf>)> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    for r in [".local/share/Steam", ".steam/steam", ".steam/root", ".var/app/com.valvesoftware.Steam/.local/share/Steam"] {
        let Ok(root) = std::fs::canonicalize(home.join(r)) else { continue };
        let Ok(text) = std::fs::read_to_string(root.join("steamapps/libraryfolders.vdf")) else { continue };
        let mut libs: Vec<PathBuf> = Vec::new();
        for lib in std::iter::once(root.clone()).chain(vdf_values(&text, "path").into_iter().map(PathBuf::from)) {
            let Ok(lib) = std::fs::canonicalize(lib) else { continue };
            if lib.join("steamapps").is_dir() && !libs.contains(&lib) {
                libs.push(lib);
            }
        }
        return Some((root, libs));
    }
    None
}

/// Proton Experimental, else the newest "Proton N.N" Steam installed. `PROTON_DIR` (a folder with `proton`) overrides it.
fn pick_proton(libs: &[PathBuf]) -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("PROTON_DIR").map(PathBuf::from) {
        return p.join("proton").is_file().then_some(p);
    }
    let rank = |name: &str| -> (u8, Vec<u32>) {
        if name.contains("Experimental") {
            return (2, vec![]);
        }
        let nums: Vec<u32> = name.split(|c: char| !c.is_ascii_digit()).filter_map(|x| x.parse().ok()).collect();
        (u8::from(!nums.is_empty()), nums)
    };
    let mut found: Vec<(String, PathBuf)> = Vec::new();
    for lib in libs {
        let Ok(rd) = std::fs::read_dir(lib.join("steamapps/common")) else { continue };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with("Proton") && e.path().join("proton").is_file() {
                found.push((name, e.path()));
            }
        }
    }
    found.into_iter().max_by_key(|(n, _)| rank(n)).map(|(_, p)| p)
}

/// Steam's Proton as runner words: the Steam Linux Runtime's entry point around it when its toolmanifest.vdf asks for one (as Steam
/// starts a game), and STEAM_COMPAT_* set. The prefix is ~/.local/share/fefw-recomp/proton (`proton_prefix`).
fn steam_proton() -> Option<Vec<String>> {
    let (root, libs) = steam_libraries()?;
    let pdir = pick_proton(&libs)?;
    let s = |p: &Path| p.to_string_lossy().into_owned();
    let data = proton_prefix(|k| std::env::var_os(k))?;
    std::fs::create_dir_all(&data).ok()?;
    let mut w = vec![format!("STEAM_COMPAT_DATA_PATH={}", s(&data)), format!("STEAM_COMPAT_CLIENT_INSTALL_PATH={}", s(&root))];
    let manifest = std::fs::read_to_string(pdir.join("toolmanifest.vdf")).unwrap_or_default();
    if let Some(appid) = vdf_values(&manifest, "require_tool_appid").first() {
        for lib in &libs {
            let acf = std::fs::read_to_string(lib.join(format!("steamapps/appmanifest_{appid}.acf"))).unwrap_or_default();
            let Some(dir) = vdf_values(&acf, "installdir").into_iter().next() else { continue };
            let entry = lib.join("steamapps/common").join(&dir).join("_v2-entry-point");
            if entry.is_file() {
                w.extend([s(&entry), "--verb=waitforexitandrun".into(), "--".into()]);
                break;
            }
        }
    }
    w.extend([s(&pdir.join("proton")), "waitforexitandrun".into()]);
    Some(w)
}

/// Shell-like words: spaces separate them, "..." and '...' group them, a backslash outside quotes takes the next character as is
/// (inside "..." only before " \\ $ `, as in a shell).
fn words(s: &str) -> Vec<String> {
    let (mut out, mut cur, mut any) = (Vec::new(), String::new(), false);
    let mut quote: Option<char> = None;
    let mut it = s.chars();
    while let Some(c) = it.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('\''), c) => cur.push(c),
            (q, '\\') => {
                match it.next() {
                    Some(n) if q.is_none() || matches!(n, '"' | '\\' | '$' | '`') => cur.push(n),
                    Some(n) => {
                        cur.push('\\');
                        cur.push(n);
                    }
                    None => cur.push('\\'),
                }
                any = true;
            }
            (Some(_), c) => cur.push(c),
            (None, '"' | '\'') => {
                quote = Some(c);
                any = true;
            }
            (None, c) if c.is_whitespace() => {
                if any || !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
                any = false;
            }
            (None, c) => cur.push(c),
        }
    }
    if any || !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Whether the runner is umu-run, also behind `env [-u NAME] VAR=...`.
fn is_umu(runner: &[String]) -> bool {
    let mut it = runner.iter();
    let mut in_env = false;
    while let Some(w) = it.next() {
        if !in_env && w == "env" {
            in_env = true;
        } else if in_env && (w == "-u" || w == "--unset") {
            it.next(); // the name it unsets
        } else if !(in_env && w.starts_with('-')) && !w.contains('=') {
            return Path::new(w).file_name().is_some_and(|n| n == "umu-run");
        }
    }
    false
}

fn on_path(name: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(name).is_file()))
}

/// Builds the Command that starts `exe` in `game_dir` through `runner` (the words from `runner()`), with the environment a Linux
/// runner needs: AppImage cleanup (`host_env`), leading `NAME=value` assignments from `runner`, `extra_env`, `STEAM_COMPAT_MOUNTS`
/// for folders outside Steam's container, and `GAMEID=0` for `umu-run`.
pub fn exe_command(exe: &Path, game_dir: &Path, runner: &[String], extra_env: &[(String, String)]) -> Command {
    // leading NAME=value words are environment variables, as in a shell (there is none in between here)
    let n = runner.iter().take_while(|w| w.split_once('=').is_some_and(|(k, _)| !k.is_empty() && !k.contains('/'))).count();
    let (assign, words) = runner.split_at(n);
    let mut cmd = match words.split_first() {
        None => Command::new(exe),
        Some((prog, args)) => {
            let mut c = Command::new(prog);
            c.args(args).arg(exe);
            c
        }
    };
    crate::setup::host_env(&mut cmd);
    cmd.envs(assign.iter().filter_map(|w| w.split_once('=')));
    cmd.envs(extra_env.iter().map(|(k, v)| (k, v)));
    // Steam's Proton (and umu-run) run in a container that does not see a dump outside the home folder, /mnt and /media (#142)
    if !cfg!(windows) && std::env::var_os("STEAM_COMPAT_MOUNTS").is_none() && !assign.iter().any(|w| w.starts_with("STEAM_COMPAT_MOUNTS=")) {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        // and the folder of a file a Vulkan layer is pointed at (LSFG-VK's lsfg-vk.dll, in a Steam library that may be on another drive)
        let mut dirs = ini_dirs(game_dir);
        if let Some(d) = exe.parent() {
            dirs.push(d.to_path_buf());
        }
        dirs.extend(extra_env.iter().filter(|(k, _)| k == "LSFGVK_DLL_PATH").filter_map(|(_, v)| Path::new(v).parent().map(Path::to_path_buf)));
        if let Some(m) = container_mounts(&dirs, home.as_deref()) {
            cmd.env("STEAM_COMPAT_MOUNTS", m);
        }
    }
    // umu-run wants a game id (it picks protonfixes for known games from it); "0" is the generic one its README uses
    if is_umu(runner) && std::env::var_os("GAMEID").is_none() && !assign.iter().any(|w| w.starts_with("GAMEID=")) {
        cmd.env("GAMEID", "0");
    }
    // fefw.exe reads fefw.ini from its working directory: every path comes from there
    cmd.current_dir(game_dir);
    cmd
}

fn same_dir(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

fn files_equal(a: &Path, b: &Path) -> bool {
    use std::io::Read;
    let (Ok(ma), Ok(mb)) = (std::fs::metadata(a), std::fs::metadata(b)) else {
        return false;
    };
    if ma.len() != mb.len() {
        return false;
    }
    let (Ok(mut fa), Ok(mut fb)) = (std::fs::File::open(a), std::fs::File::open(b)) else {
        return false;
    };
    let mut ba = [0u8; 64 * 1024];
    let mut bb = [0u8; 64 * 1024];
    loop {
        let Ok(na) = fa.read(&mut ba) else { return false };
        if na == 0 {
            return true;
        }
        if fb.read_exact(&mut bb[..na]).is_err() || ba[..na] != bb[..na] {
            return false;
        }
    }
}

fn sync_file(src: &Path, dst: &Path) -> Result<(), String> {
    if files_equal(src, dst) {
        return Ok(());
    }
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("cannot create {}: {e}", crate::dump::fwd(parent)))?;
    }
    let name = dst.file_name().and_then(|n| n.to_str()).unwrap_or("runtime");
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = dst.with_file_name(format!(".{name}.{}.{seq}.tmp", std::process::id()));
    std::fs::copy(src, &tmp).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("cannot copy {} to {}: {e}", crate::dump::fwd(src), crate::dump::fwd(dst))
    })?;
    crate::update::rename_retry(&tmp, dst).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("cannot update {} (is the game still running?): {e}", crate::dump::fwd(dst))
    })
}

/// Copies the release package's runtime files (`fefw_rt.dll`, `renhdrum.dll`, any `astcdec-*-shared.dll`, and
/// `fonts/DejaVuSans.ttf`) from `install_dir` into `game_dir` when they are separate folders, so `fefw.exe` in a custom
/// Run folder never runs with a missing or stale `fefw_rt.dll` after an update or zip extraction.
pub fn sync_runtime_files(install_dir: &Path, game_dir: &Path) -> Result<(), String> {
    if same_dir(install_dir, game_dir) {
        return Ok(());
    }
    let rt_src = install_dir.join("fefw_rt.dll");
    if !rt_src.is_file() {
        return Err(format!("fefw_rt.dll was not found in {}. Extract the release package again.", crate::dump::fwd(install_dir)));
    }
    sync_file(&rt_src, &game_dir.join("fefw_rt.dll"))?;

    let renhdrum = install_dir.join("renhdrum.dll");
    if renhdrum.is_file() {
        sync_file(&renhdrum, &game_dir.join("renhdrum.dll"))?;
    }

    if let Ok(rd) = std::fs::read_dir(install_dir) {
        for e in rd.flatten() {
            let p = e.path();
            if !p.is_file() {
                continue;
            }
            let Some(name) = e.file_name().into_string().ok() else { continue };
            let lower = name.to_ascii_lowercase();
            if lower.starts_with("astcdec-") && lower.ends_with("-shared.dll") {
                sync_file(&p, &game_dir.join(&name))?;
            }
        }
    }

    let font = install_dir.join("fonts").join("DejaVuSans.ttf");
    if font.is_file() {
        sync_file(&font, &game_dir.join("fonts").join("DejaVuSans.ttf"))?;
    }
    Ok(())
}

fn check_runtime_dll(exe: &Path, is_package: bool) -> Result<(), String> {
    if !is_package {
        return Ok(());
    }
    if let Some(rt) = exe.parent().map(|d| d.join("fefw_rt.dll")) {
        if !rt.is_file() {
            return Err(format!("fefw_rt.dll was not found at {}. Run Set up again.", crate::dump::fwd(&rt)));
        }
    }
    Ok(())
}

/// `launcher_dir`: the folder the package's upscalers/ is in (the AppImage's folder, not its mount). `lock`: the install's, held
/// until the game's process has been started. `pad_volume`: Linux, raise a DualSense's volume while the game runs, keeping what
/// to put back in this file.
#[allow(clippy::too_many_arguments)]
pub fn start(
    app: &AppHandle,
    exe: &Path,
    game_dir: &Path,
    launcher_dir: &Path,
    minimize: bool,
    runner_setting: &str,
    extra_env: Vec<(String, String)>,
    lock: crate::lock::Lock,
    report_opts: crate::report::Options,
    pad_volume: Option<PathBuf>,
) -> Result<(), String> {
    let play_state = app.state::<PlayState>().inner().clone();
    if play_state.is_running() {
        return Err("The game is already running.".into());
    }
    if !exe.is_file() {
        return Err(format!("fefw.exe was not found at {}. Run Set up first.", crate::dump::fwd(exe)));
    }
    let is_pkg = crate::is_package_dir(launcher_dir);
    if is_pkg {
        if let Some(exe_dir) = exe.parent() {
            sync_runtime_files(launcher_dir, exe_dir)?;
        }
    }
    check_runtime_dll(exe, is_pkg)?;
    let runner = runner(runner_setting)?;
    let app2 = app.clone();
    let dir = game_dir.to_path_buf();
    let exe = exe.to_path_buf();
    let launcher_dir = launcher_dir.to_path_buf();
    let mut dirs = vec![dir.clone()];
    if let Some(exe_dir) = exe.parent() {
        if !dirs.iter().any(|d| same_dir(d, exe_dir)) {
            dirs.push(exe_dir.to_path_buf());
        }
    }
    let shared = Arc::clone(&play_state.0);
    let (run_id, run_tag) = shared.begin_run(dirs)?;
    shared.publish_status(app);
    std::thread::spawn(move || {
        let mut cmd = exe_command(&exe, &dir, &runner, &extra_env);
        // the upscaler DLLs ship next to the launcher (upscalers/fsr, upscalers/streamline), which need not be the run folder
        // (on Linux as fefw.exe sees it under Wine: Z:/...)
        if cfg!(windows) {
            cmd.env("NXRT_LAUNCHER_DIR", &launcher_dir);
        } else {
            cmd.env("NXRT_LAUNCHER_DIR", crate::dump::game_path(&launcher_dir));
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            let _ = &run_tag;
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW: no stray console
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.env(RUN_ENV_KEY, &run_tag);
            // Its own process group so Stop can signal the runner and anything it starts in the group.
            cmd.process_group(0);
        }
        let started = SystemTime::now();
        let spawned = cmd.spawn();
        drop(lock); // an update or a rebuild now finds the process
        let mut child = match spawned {
            Ok(c) => c,
            Err(e) => {
                let what = if runner.is_empty() { String::new() } else { format!(" ({})", runner.join(" ")) };
                shared.finish_run(
                    run_id,
                    Status { state: "exited".into(), crashed: true, message: format!("Could not start fefw.exe: {e}{what}"), ..Default::default() },
                );
                shared.publish_status(&app2);
                return;
            }
        };
        let pid = child.id();
        if let Some(target) = shared.record_spawn(run_id, pid) {
            let shared_stop = Arc::clone(&shared);
            std::thread::spawn(move || stop_process(&shared_stop, &target, STOP_GRACE));
        } else {
            shared.publish_status(&app2);
            if minimize {
                if let Some(w) = app2.get_webview_window("main") {
                    let _ = w.minimize();
                }
            }
        }
        let volume = pad_volume.map(crate::pad_volume::Session::start);
        let (code, wait_err) = match child.wait() {
            Ok(s) => (s.code(), None),
            Err(e) => (None, Some(e.to_string())),
        };
        let stopped = shared.mark_root_exited(run_id);
        if stopped {
            // Wait until Stop finishes terminating any surviving child processes before reporting Stopped or touching logs.
            shared.wait_for_stop_cleanup(run_id);
        }
        if let Some(v) = volume {
            v.finish();
        }
        let files = report_files(&dir, started);
        let crash_file = files.iter().any(|f| f.fresh && f.name != "fefw.log");
        let crashed = crash_file || (!stopped && code != Some(0));
        // Code 11 is the CPU check's exit (code 4 on releases <= 0.5.1, where it collided with the crash handler so a fresh
        // fefw_fatal.txt disambiguated it, #82, #269). fefw_fatal.txt is also written for other problems found before the game
        // starts (the game's files cannot be read, #142): those show its explanation, after its first line.
        let fatal_text = files
            .iter()
            .any(|f| f.fresh && f.name == "fefw_fatal.txt")
            .then(|| std::fs::read_to_string(dir.join("fefw_fatal.txt")).unwrap_or_default());
        let cpu_fatal = is_cpu_fatal(code, fatal_text.as_deref());
        let mut other_fatal = fatal_text.filter(|_| !cpu_fatal).map(|t| fatal_message(&t)).filter(|m| !m.is_empty());
        // a crash report that starts with the cause the game found beforehand (an incomplete dump, #64)
        if other_fatal.is_none() && files.iter().any(|f| f.fresh && f.name == "fefw_crash.txt") {
            other_fatal = likely_cause(&std::fs::read_to_string(dir.join("fefw_crash.txt")).unwrap_or_default());
        }
        // a run that ended badly because the system ran out of memory, which most such ends do not say themselves
        if other_fatal.is_none()
            && !cpu_fatal
            && (!stopped || crash_file)
            && code != Some(0)
            && files.iter().any(|f| f.fresh && f.name == "fefw.log")
            && crate::memory::ran_out(&crate::memory::log_tail(&dir.join("fefw.log")))
        {
            other_fatal = Some(crate::memory::OUT_OF_MEMORY.to_string());
        }
        let message = exit_message(wait_err.as_deref(), code, other_fatal.as_deref(), cpu_fatal, crate::cpu::build_variant().is_some(), stopped);
        // Snapshot the finished run's log, crash files, and any due anonymous check-in before Play becomes available again,
        // so an immediate restart cannot truncate or rotate them before the background upload runs.
        let prepared_exit = crate::report::prepare_exit(&report_opts, &dir, code, stopped, &files, other_fatal.as_deref());
        shared.finish_run(run_id, Status { state: "exited".into(), stopping: false, stopped, code, crashed, files, message, ..Default::default() });
        shared.publish_status(&app2);
        if !prepared_exit.is_empty() {
            std::thread::spawn(move || {
                let _ = crate::report::send_exit(prepared_exit);
            });
        }
        if minimize {
            if let Some(w) = app2.get_webview_window("main") {
                let _ = w.unminimize();
                let _ = w.set_focus();
            }
        }
    });
    Ok(())
}

/// Stops the running game: asks it to close cleanly first (so it saves settings and flushes caches), then force-terminates
/// its process tree if it does not exit within [`STOP_GRACE`]. Idempotent when the game is already stopping or has exited.
pub fn stop(app: &AppHandle) -> Result<(), String> {
    let shared = Arc::clone(&app.state::<PlayState>().0);
    let (changed, target) = shared.request_stop();
    if changed {
        shared.publish_status(app);
    }
    if let Some(target) = target {
        std::thread::spawn(move || stop_process(&shared, &target, STOP_GRACE));
    }
    Ok(())
}

struct StopCleanupGuard<'a> {
    shared: &'a Shared,
    run_id: u64,
}

impl Drop for StopCleanupGuard<'_> {
    fn drop(&mut self) {
        self.shared.mark_stop_done(self.run_id);
    }
}

fn stop_process(shared: &Shared, target: &StopTarget, grace: Duration) {
    let _guard = StopCleanupGuard { shared, run_id: target.run_id };
    if target.pid == 0 {
        return;
    }
    #[cfg(windows)]
    {
        let _ = (&target.dirs, &target.run_tag);
        if shared.wait_for_root_exit(target.run_id, Duration::ZERO) {
            return;
        }
        stop_windows(shared, target.run_id, target.pid, grace);
    }
    #[cfg(unix)]
    {
        stop_unix(shared, target, grace);
    }
}

#[cfg(windows)]
fn request_close_windows(pid: u32) -> bool {
    const WM_CLOSE: u32 = 0x0010;
    type Hwnd = *mut std::ffi::c_void;
    type Lparam = isize;
    type Wparam = usize;
    type EnumProc = unsafe extern "system" fn(Hwnd, Lparam) -> i32;

    #[link(name = "user32")]
    extern "system" {
        fn EnumWindows(lp_enum_func: EnumProc, l_param: Lparam) -> i32;
        fn GetWindowThreadProcessId(hwnd: Hwnd, process_id: *mut u32) -> u32;
        fn IsWindowVisible(hwnd: Hwnd) -> i32;
        fn PostMessageW(hwnd: Hwnd, msg: u32, w_param: Wparam, l_param: Lparam) -> i32;
    }

    struct State {
        pid: u32,
        visible: Vec<Hwnd>,
    }

    unsafe extern "system" fn collect(hwnd: Hwnd, l_param: Lparam) -> i32 {
        // SAFETY: l_param points to State on the EnumWindows caller's stack for the duration of EnumWindows.
        let st = &mut *(l_param as *mut State);
        let mut owner_pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, &mut owner_pid);
        if owner_pid == st.pid && IsWindowVisible(hwnd) != 0 {
            st.visible.push(hwnd);
        }
        1
    }

    let mut state = State { pid, visible: Vec::new() };
    // SAFETY: collect and &mut state remain valid while EnumWindows runs synchronously.
    unsafe {
        EnumWindows(collect, std::ptr::from_mut(&mut state) as Lparam);
    }
    let mut sent = false;
    for hwnd in state.visible {
        // SAFETY: hwnd came from EnumWindows; PostMessageW is asynchronous and fails cleanly if the window closed.
        if unsafe { PostMessageW(hwnd, WM_CLOSE, 0, 0) } != 0 {
            sent = true;
        }
    }
    sent
}

#[cfg(windows)]
fn terminate_process_windows(pid: u32) {
    const PROCESS_TERMINATE: u32 = 0x0001;
    type Handle = *mut std::ffi::c_void;

    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(desired_access: u32, inherit_handle: i32, process_id: u32) -> Handle;
        fn TerminateProcess(process: Handle, exit_code: u32) -> i32;
        fn CloseHandle(object: Handle) -> i32;
    }

    // SAFETY: OpenProcess returns null on failure; non-null handles are valid until CloseHandle.
    unsafe {
        let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if !h.is_null() {
            let _ = TerminateProcess(h, 1);
            let _ = CloseHandle(h);
        }
    }
}

#[cfg(windows)]
fn stop_windows(shared: &Shared, run_id: u64, pid: u32, grace: Duration) {
    let deadline = Instant::now() + grace;
    let mut sent = request_close_windows(pid);
    if !sent {
        // The game may still be starting up and about to create its window: poll briefly before force-killing.
        let window_deadline = Instant::now() + Duration::from_millis(1500).min(grace);
        while !sent {
            let Some(rem) = window_deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            if rem.is_zero() {
                break;
            }
            if shared.wait_for_root_exit(run_id, rem.min(Duration::from_millis(300))) {
                return;
            }
            sent = request_close_windows(pid);
        }
    }
    if sent {
        if let Some(rem) = deadline.checked_duration_since(Instant::now()) {
            if shared.wait_for_root_exit(run_id, rem) {
                return;
            }
        }
    }
    if shared.wait_for_root_exit(run_id, Duration::ZERO) {
        return;
    }
    crate::setup::kill_tree(pid);
    terminate_process_windows(pid);
}

#[cfg(unix)]
#[derive(Default)]
struct RunProcesses {
    /// Direct `fefw.exe` processes owned strictly by this run (deepest first).
    exe_pids: Vec<u32>,
    /// All live non-root processes owned strictly by this run (deepest first).
    non_root_pids: Vec<u32>,
}

/// Parses `(ppid, state_char, starttime_ticks)` from `/proc/<pid>/stat`.
#[cfg(target_os = "linux")]
fn parse_proc_stat(stat_text: &str) -> Option<(u32, char, u64)> {
    let after = stat_text.rsplit_once(')')?.1;
    let mut fields = after.split_whitespace();
    let state = fields.next()?.chars().next()?;
    let ppid: u32 = fields.next()?.parse().ok()?;
    // Fields after `)`: 0=state, 1=ppid, ..., 19=starttime (man 5 proc_pid_stat field 22).
    let starttime: u64 = fields.nth(17)?.parse().ok()?;
    Some((ppid, state, starttime))
}

#[cfg(target_os = "linux")]
fn is_live_state(state: char) -> bool {
    !matches!(state, 'Z' | 'X')
}

/// Whether NUL-delimited `/proc/<pid>/environ` bytes contain an exact `key=value` entry.
#[cfg(target_os = "linux")]
fn has_env_entry(environ: &[u8], key: &str, value: &str) -> bool {
    if key.is_empty() || value.is_empty() {
        return false;
    }
    let want = format!("{key}={value}");
    let want = want.as_bytes();
    environ.split(|&b| b == 0).any(|entry| entry == want)
}

/// Descendants of `roots` from `(pid, ppid)` pairs, deepest first (leaves before parents), excluding `exclude_root` and `self_pid`.
/// When `include_roots` is true, each root (except `exclude_root` and `self_pid`) is appended after its own children.
#[cfg(target_os = "linux")]
fn descendants_postorder(roots: &[u32], include_roots: bool, pairs: &[(u32, u32)], exclude_root: u32, self_pid: u32) -> Vec<u32> {
    let mut children: std::collections::HashMap<u32, Vec<u32>> = std::collections::HashMap::new();
    for &(pid, ppid) in pairs {
        if pid != 0 && pid != ppid {
            children.entry(ppid).or_default().push(pid);
        }
    }
    fn walk(
        cur: u32,
        exclude_root: u32,
        self_pid: u32,
        children: &std::collections::HashMap<u32, Vec<u32>>,
        seen: &mut std::collections::HashSet<u32>,
        out: &mut Vec<u32>,
    ) {
        if let Some(kids) = children.get(&cur) {
            for &kid in kids {
                if seen.insert(kid) {
                    walk(kid, exclude_root, self_pid, children, seen, out);
                    if kid != exclude_root && kid != self_pid {
                        out.push(kid);
                    }
                }
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for &r in roots {
        if r == 0 || !seen.insert(r) {
            continue;
        }
        walk(r, exclude_root, self_pid, &children, &mut seen, &mut out);
        if include_roots && r != exclude_root && r != self_pid {
            out.push(r);
        }
    }
    out
}

/// Scans `/proc` for live same-user processes belonging strictly to this run:
/// - descendants of `root_pid` (while `root_alive`),
/// - processes carrying `NXRT_LAUNCHER_RUN_ID=<run_tag>` in `/proc/<pid>/environ` (plus their descendants), and
/// - previously observed descendants still matching their recorded `(pid, starttime)` (plus their descendants), so even
///   an env-stripped child survives runner exit without risking PID reuse.
///
/// Unrelated processes and other sessions of `fefw.exe` are never matched.
#[cfg(target_os = "linux")]
fn scan_run_processes(
    root_pid: u32,
    root_alive: bool,
    run_tag: &str,
    dirs: &[PathBuf],
    tracked: &mut std::collections::HashMap<u32, u64>,
) -> RunProcesses {
    use std::os::unix::fs::MetadataExt;
    let Ok(me) = std::fs::metadata("/proc/self").map(|m| m.uid()) else {
        return RunProcesses::default();
    };
    let Ok(rd) = std::fs::read_dir("/proc") else {
        return RunProcesses::default();
    };
    let self_pid = std::process::id();
    let mut pairs: Vec<(u32, u32)> = Vec::new();
    let mut starttimes: std::collections::HashMap<u32, u64> = std::collections::HashMap::new();
    let mut seeds: Vec<u32> = Vec::new();
    for e in rd.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        if pid == self_pid || !std::fs::metadata(e.path()).is_ok_and(|m| m.uid() == me) {
            continue;
        }
        let Ok(stat) = std::fs::read_to_string(e.path().join("stat")) else {
            continue;
        };
        let Some((ppid, state, starttime)) = parse_proc_stat(&stat) else {
            continue;
        };
        if !is_live_state(state) {
            continue;
        }
        pairs.push((pid, ppid));
        starttimes.insert(pid, starttime);
        let matches_tracked = tracked.get(&pid).is_some_and(|&t| t == starttime);
        let matches_env = !run_tag.is_empty() && std::fs::read(e.path().join("environ")).is_ok_and(|env| has_env_entry(&env, RUN_ENV_KEY, run_tag));
        if (matches_tracked || matches_env) && pid != root_pid {
            seeds.push(pid);
        }
    }

    let mut non_root_pids = Vec::new();
    if root_alive && root_pid != 0 {
        for p in descendants_postorder(&[root_pid], false, &pairs, root_pid, self_pid) {
            if !non_root_pids.contains(&p) {
                non_root_pids.push(p);
            }
        }
    }
    for p in descendants_postorder(&seeds, true, &pairs, root_pid, self_pid) {
        if !non_root_pids.contains(&p) {
            non_root_pids.push(p);
        }
    }

    // Prune exited/reused PIDs and record every live non-root child's immutable starttime for post-runner tracking.
    tracked.retain(|pid, t| starttimes.get(pid).is_some_and(|&cur| cur == *t));
    for &p in &non_root_pids {
        if let Some(&t) = starttimes.get(&p) {
            tracked.insert(p, t);
        }
    }

    let mut exe_pids = Vec::new();
    if !dirs.is_empty() {
        let candidates = non_root_pids.iter().copied().chain((root_alive && root_pid != 0).then_some(root_pid));
        for pid in candidates {
            let proc_dir = PathBuf::from(format!("/proc/{pid}"));
            let Ok(cmdline) = std::fs::read(proc_dir.join("cmdline")) else {
                continue;
            };
            let cwd = std::fs::read_link(proc_dir.join("cwd")).ok();
            if crate::headless::is_game_exe(&cmdline, cwd.as_deref(), dirs) && !exe_pids.contains(&pid) {
                exe_pids.push(pid);
            }
        }
    }

    RunProcesses { exe_pids, non_root_pids }
}

#[cfg(all(unix, not(target_os = "linux")))]
fn scan_run_processes(
    _root_pid: u32,
    _root_alive: bool,
    _run_tag: &str,
    _dirs: &[PathBuf],
    _tracked: &mut std::collections::HashMap<u32, u64>,
) -> RunProcesses {
    RunProcesses::default()
}

#[cfg(unix)]
fn send_signal(sig: &str, pids: &[u32], pgid: Option<u32>) {
    use std::process::Stdio;
    let self_pid = std::process::id();
    let mut unique: Vec<String> = Vec::new();
    for &p in pids {
        if p != 0 && p != self_pid {
            let s = p.to_string();
            if !unique.contains(&s) {
                unique.push(s);
            }
        }
    }
    if !unique.is_empty() {
        let mut cmd = Command::new("kill");
        crate::setup::host_env(&mut cmd);
        cmd.arg(sig).arg("--").args(&unique).stdout(Stdio::null()).stderr(Stdio::null());
        let _ = cmd.status();
    }
    if let Some(g) = pgid.filter(|&g| g != 0 && g != self_pid) {
        let mut cmd = Command::new("kill");
        crate::setup::host_env(&mut cmd);
        cmd.args([sig, "--", &format!("-{g}")]).stdout(Stdio::null()).stderr(Stdio::null());
        let _ = cmd.status();
    }
}

/// Waits up to `timeout` for BOTH the root process and every remaining run-owned process to exit.
#[cfg(unix)]
fn wait_until_all_gone(shared: &Shared, target: &StopTarget, tracked: &mut std::collections::HashMap<u32, u64>, timeout: Duration) -> bool {
    let mut all_gone = || {
        if shared.is_root_alive(target.run_id) {
            return false;
        }
        scan_run_processes(target.pid, false, &target.run_tag, &target.dirs, tracked).non_root_pids.is_empty()
    };
    if all_gone() {
        return true;
    }
    if timeout.is_zero() {
        return false;
    }
    let deadline = Instant::now() + timeout;
    loop {
        if all_gone() {
            return true;
        }
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
            return all_gone();
        };
        if rem.is_zero() {
            return all_gone();
        }
        if shared.is_root_alive(target.run_id) {
            let _ = shared.wait_for_root_exit(target.run_id, rem);
        } else {
            std::thread::sleep(rem.min(Duration::from_millis(50)));
        }
    }
}

#[cfg(unix)]
fn stop_unix(shared: &Shared, target: &StopTarget, grace: Duration) {
    let mut tracked = std::collections::HashMap::new();
    let root_alive = shared.is_root_alive(target.run_id);
    let procs = scan_run_processes(target.pid, root_alive, &target.run_tag, &target.dirs, &mut tracked);
    if !root_alive && procs.non_root_pids.is_empty() {
        return;
    }

    // Under Proton/Wine, signal direct fefw.exe processes belonging to THIS run first so the wrapper
    // (_v2-entry-point / proton / umu-run) sees the game exit and cleans up its container cleanly.
    if !procs.exe_pids.is_empty() {
        send_signal("-TERM", &procs.exe_pids, None);
        let first_wait = grace / 2;
        if wait_until_all_gone(shared, target, &mut tracked, first_wait) {
            return;
        }
        let root_alive = shared.is_root_alive(target.run_id);
        let procs = scan_run_processes(target.pid, root_alive, &target.run_tag, &target.dirs, &mut tracked);
        let rest_wait = grace.saturating_sub(first_wait);
        if procs.exe_pids.is_empty() {
            // fefw.exe exited; ask any lingering runner/children of this run to exit.
            let mut targets = procs.non_root_pids;
            if root_alive {
                targets.push(target.pid);
            }
            send_signal("-TERM", &targets, root_alive.then_some(target.pid));
            if wait_until_all_gone(shared, target, &mut tracked, rest_wait) {
                return;
            }
        } else {
            // fefw.exe ignored SIGTERM: force-kill it before touching the wrapper so it cannot be orphaned.
            send_signal("-KILL", &procs.exe_pids, None);
            if wait_until_all_gone(shared, target, &mut tracked, Duration::from_secs(1).min(rest_wait)) {
                return;
            }
        }
    } else {
        let mut targets = procs.non_root_pids;
        if root_alive {
            targets.push(target.pid);
        }
        send_signal("-TERM", &targets, root_alive.then_some(target.pid));
        if wait_until_all_gone(shared, target, &mut tracked, grace) {
            return;
        }
    }

    if wait_until_all_gone(shared, target, &mut tracked, Duration::ZERO) {
        return;
    }
    let root_alive = shared.is_root_alive(target.run_id);
    let procs = scan_run_processes(target.pid, root_alive, &target.run_tag, &target.dirs, &mut tracked);
    let mut targets = procs.exe_pids;
    targets.extend(procs.non_root_pids);
    if root_alive {
        targets.push(target.pid);
    }
    send_signal("-KILL", &targets, root_alive.then_some(target.pid));
    let _ = wait_until_all_gone(shared, target, &mut tracked, Duration::from_millis(500));
}

/// STEAM_COMPAT_MOUNTS for the folders the game reads (`dirs`, Linux paths) that Steam's container cannot see by itself, or None.
/// Proton 8 and newer run inside the Steam Linux Runtime, which shares only the home folder, /mnt, /media, /run/media and Steam's
/// libraries: a dump in /games or /cracks does not exist inside it, and the game aborts on its first file (#142). Folders inside
/// another one listed are left out; a path holding ':' (the list separator) cannot be passed.
pub fn container_mounts(dirs: &[PathBuf], home: Option<&Path>) -> Option<String> {
    let shared = ["/mnt", "/media", "/run/media"];
    let mut out: Vec<&Path> = vec![];
    for d in dirs {
        let s = d.to_string_lossy();
        if !s.starts_with('/') || s.contains(':') || shared.iter().any(|p| d.starts_with(p)) || home.is_some_and(|h| d.starts_with(h)) {
            continue;
        }
        if !out.iter().any(|k| d.starts_with(k)) {
            out.retain(|k| !k.starts_with(d));
            out.push(d);
        }
    }
    (!out.is_empty()).then(|| out.iter().map(|d| d.to_string_lossy().into_owned()).collect::<Vec<_>>().join(":"))
}

/// The Linux folders fefw.ini in `dir` points the game at ([fs] romfs, exefs, mods, [aoc] dir, [nvn] shader_cache parent and
/// bc7_cache; Z:/x is /x) and the run folder.
fn ini_dirs(dir: &Path) -> Vec<PathBuf> {
    let ini = crate::ini::Ini::parse(&std::fs::read_to_string(dir.join(crate::settings::GAME_INI)).unwrap_or_default());
    let mut v = vec![dir.to_path_buf()];
    for (s, k, parent) in [
        ("fs", "romfs", false),
        ("fs", "exefs", false),
        ("fs", "mods", false),
        ("aoc", "dir", false),
        ("nvn", "shader_cache", true), // programs.bin and prepare.state live beside spirv/
        ("nvn", "bc7_cache", false),
    ] {
        let p = ini.get(s, k).unwrap_or_default().replace('\\', "/");
        let path = if let Some(rest) = p.strip_prefix("Z:").or_else(|| p.strip_prefix("z:")) {
            Some(PathBuf::from(rest))
        } else if p.starts_with('/') {
            Some(PathBuf::from(p))
        } else {
            None
        };
        if let Some(p) = path {
            v.push(if parent { p.parent().map(Path::to_path_buf).unwrap_or(p) } else { p });
        }
    }
    v
}

/// "The game stopped: <cause>" from a crash report whose first line is "LIKELY CAUSE: <cause>" (runtime crash_set_hint), else None.
pub(crate) fn likely_cause(report: &str) -> Option<String> {
    let cause = report.lines().next()?.strip_prefix("LIKELY CAUSE: ")?.trim();
    (!cause.is_empty()).then(|| format!("The game stopped: {cause}"))
}

/// Pre-launch exit codes from fefw_main.cpp (distinct from runtime crash code 4 and memguard code 3).
const EXIT_ABI_MISMATCH: i32 = 10;
const EXIT_CPU_TOO_OLD: i32 = 11;

fn is_cpu_fatal(code: Option<i32>, fatal_text: Option<&str>) -> bool {
    code == Some(EXIT_CPU_TOO_OLD)
        || (code == Some(4) && fatal_text.is_some_and(|t| t.is_empty() || t.starts_with("fefw cannot start on this processor")))
}

fn exit_message(
    wait_err: Option<&str>,
    code: Option<i32>,
    other_fatal: Option<&str>,
    cpu_fatal: bool,
    has_build_variant: bool,
    stopped: bool,
) -> String {
    match (wait_err, code) {
        (Some(e), _) => format!("Lost track of fefw.exe: {e}"),
        (None, _) if other_fatal.is_some() => other_fatal.unwrap_or_default().to_string(),
        (None, _) if stopped => "fefw.exe was stopped from the launcher.".to_string(),
        (None, Some(0)) => "fefw.exe exited normally.".to_string(),
        (None, Some(EXIT_ABI_MISMATCH)) => "fefw.exe and fefw_rt.dll are from different releases. Run Set up again.".to_string(),
        (None, Some(4 | EXIT_CPU_TOO_OLD)) if cpu_fatal => {
            if has_build_variant {
                // fefw.exe was built for another processor (the folder moved, the processor changed): Set up builds the one for this
                "fefw.exe stopped before the game started: it was built for a processor with features this one lacks (fefw_fatal.txt says which). Run Set up again: it builds the version of the game for this processor.".to_string()
            } else {
                "fefw.exe stopped before the game started: this processor lacks CMPXCHG16B, SSE4.2 or POPCNT, which the game needs (an Intel Core i3 / i5 / i7 of 2008 or an AMD FX of 2011, or newer). fefw_fatal.txt says which.".to_string()
            }
        }
        (None, Some(c)) => format!("fefw.exe exited with code {} (0x{:08X}).", c, c as u32),
        (None, None) => "fefw.exe was ended by the system.".to_string(),
    }
}

/// The explanation in fefw_fatal.txt: the text after its first line (a heading), on one line.
pub(crate) fn fatal_message(text: &str) -> String {
    let body = text.split_once('\n').map_or(text, |(_, rest)| rest);
    body.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(windows)]
pub fn open_with_shell(path: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "shell32")]
    extern "system" {
        fn ShellExecuteW(hwnd: isize, op: *const u16, file: *const u16, params: *const u16, dir: *const u16, show: i32) -> isize;
    }
    // ShellExecute, not explorer.exe: folders open in the default file manager, files and links in their default program
    let file: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let op: Vec<u16> = "open\0".encode_utf16().collect();
    // SW_SHOWNORMAL; a result of 32 or less is an error code
    let r = unsafe { ShellExecuteW(0, op.as_ptr(), file.as_ptr(), std::ptr::null(), std::ptr::null(), 1) };
    if r > 32 {
        Ok(())
    } else {
        Err(format!("Could not open {}: {}", path.display(), std::io::Error::last_os_error()))
    }
}

#[cfg(not(windows))]
pub fn open_with_shell(path: &Path) -> Result<(), String> {
    let mut c = Command::new("xdg-open");
    crate::setup::host_env(&mut c);
    c.arg(path).spawn().map(|_| ()).map_err(|e| format!("Could not open {}: {}", path.display(), e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fatal_file_gives_its_explanation() {
        let t = "fefw cannot find the game's files.\n\nThe game's files cannot be read:\n  /x/romfs\n\nRun Set up again.\n";
        assert_eq!(fatal_message(t), "The game's files cannot be read: /x/romfs Run Set up again.");
        assert_eq!(fatal_message(""), "");
        assert_eq!(
            likely_cause("LIKELY CAUSE: the files are incomplete.\n\nHOST EXCEPTION").as_deref(),
            Some("The game stopped: the files are incomplete.")
        );
        assert_eq!(likely_cause("HOST EXCEPTION 0xC0000005\n"), None);
    }

    #[test]
    fn exit_codes_tell_crashes_apart_from_prelaunch_errors() {
        let cpu_txt = Some("fefw cannot start on this processor.\n\nMissing AVX.");
        // Code 4 without fefw_fatal.txt is a regular crash, never a CPU error (#269).
        assert!(!is_cpu_fatal(Some(4), None));
        assert_eq!(exit_message(None, Some(4), None, false, true, false), "fefw.exe exited with code 4 (0x00000004).");
        // Legacy builds (<= 0.5.1) still report CPU errors with code 4 + fefw_fatal.txt.
        assert!(is_cpu_fatal(Some(4), cpu_txt));
        assert!(exit_message(None, Some(4), None, true, true, false).contains("features this one lacks"));
        // New builds use dedicated code 11 for CPU errors (even if fefw_fatal.txt could not be written).
        assert!(is_cpu_fatal(Some(EXIT_CPU_TOO_OLD), None));
        assert!(exit_message(None, Some(EXIT_CPU_TOO_OLD), None, true, false, false).contains("CMPXCHG16B"));
        // Dedicated code 10 for release mismatch.
        assert!(exit_message(None, Some(EXIT_ABI_MISMATCH), None, false, true, false).contains("different releases"));
        // Stopped from the launcher reports cleanly regardless of signal / non-zero code, unless a fatal cause exists.
        assert_eq!(exit_message(None, None, None, false, true, true), "fefw.exe was stopped from the launcher.");
        assert_eq!(exit_message(None, Some(1), None, false, true, true), "fefw.exe was stopped from the launcher.");
        assert_eq!(exit_message(None, Some(0), None, false, true, true), "fefw.exe was stopped from the launcher.");
        assert_eq!(exit_message(None, None, Some("The game stopped: incomplete."), false, true, true), "The game stopped: incomplete.");
    }

    #[test]
    fn folders_outside_the_container_are_mounted() {
        let p = |s: &str| PathBuf::from(s);
        let home = p("/home/me");
        let dirs = [
            p("/home/me/fefw"),
            p("/cracks/ROMs/FEFW/romfs"),
            p("/cracks/ROMs/FEFW/exefs"),
            p("/cracks/ROMs"),
            p("/mnt/sd/x"),
            p("/run/media/me/sd"),
        ];
        assert_eq!(container_mounts(&dirs, Some(&home)).as_deref(), Some("/cracks/ROMs"));
        assert_eq!(container_mounts(&[p("/home/me/a"), p("/media/b"), p("/a:b")], Some(&home)), None);
        assert_eq!(container_mounts(&[p("/games/r"), p("/srv/d")], None).as_deref(), Some("/games/r:/srv/d"));
    }

    #[test]
    fn a_runner_setting_is_split_into_words() {
        if cfg!(windows) {
            assert!(runner("wine").unwrap().is_empty());
        } else {
            assert_eq!(runner("  env WINEPREFIX=/p  wine ").unwrap(), ["env", "WINEPREFIX=/p", "wine"]);
            assert_eq!(runner(r#""/s/Proton - Experimental/proton" run"#).unwrap(), ["/s/Proton - Experimental/proton", "run"]);
            assert_eq!(runner(r"/a\ b/wine '' x").unwrap(), ["/a b/wine", "", "x"]);
            assert!(is_umu(&words("env GAMEID=1 /usr/bin/umu-run")));
            assert!(is_umu(&words("env -u WINEPREFIX -i umu-run")));
            assert!(is_umu(&words("PROTONPATH=/p umu-run")));
            assert_eq!(words(r#""C:\games" "a\"b""#), [r"C:\games", r#"a"b"#]);
            assert!(!is_umu(&words("wine")));
            let vdf = "\"path\"\t\t\"/mnt/a b\"\n  \"require_tool_appid\" \"1628350\"\n";
            assert_eq!(vdf_values(vdf, "path"), ["/mnt/a b"]);
            assert_eq!(vdf_values(vdf, "require_tool_appid"), ["1628350"]);
        }
    }

    #[test]
    fn wine_prefix_is_in_recomplauncher_data() {
        fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<std::ffi::OsString> + 'a {
            move |k| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| v.into())
        }
        let d = if cfg!(windows) { r"C:\g\recompdata" } else { "/g/recompdata" };
        let home = [("HOME", "/home/me")];
        assert_eq!(proton_prefix(env(&home)), Some(PathBuf::from("/home/me/.local/share/fefw-recomp/proton")), "as before without the launcher");
        assert_eq!(wine_prefix(env(&home)), None, "umu-run and wine keep their own prefix without the launcher");
        let rl = [("HOME", "/home/me"), ("RECOMPLAUNCHER_DATA", d)];
        assert_eq!(proton_prefix(env(&rl)), Some(Path::new(d).join("proton")));
        assert_eq!(wine_prefix(env(&rl)), Some(Path::new(d).join("wine")));
        assert_eq!(wine_prefix(env(&[("RECOMPLAUNCHER_DATA", d), ("WINEPREFIX", "/p")])), None, "a WINEPREFIX the player set wins");
        assert_eq!(wine_prefix(env(&[("RECOMPLAUNCHER_DATA", "")])), None, "empty is not set");
    }

    #[test]
    fn exe_command_wraps_exe_with_runner_and_assignments() {
        let exe = Path::new("/g/fefw.exe");
        let dir = Path::new("/g");
        let r = words(r#"STEAM_COMPAT_DATA_PATH=/pfx "/s/Proton - Experimental/proton" waitforexitandrun"#);
        let mut cmd = exe_command(exe, dir, &r, &[]);
        cmd.args(["--prepare-shaders", "--if-needed"]);
        assert_eq!(cmd.get_program(), "/s/Proton - Experimental/proton");
        let args: Vec<&std::ffi::OsStr> = cmd.get_args().collect();
        assert_eq!(args, ["waitforexitandrun", "/g/fefw.exe", "--prepare-shaders", "--if-needed"]);
        let envs: Vec<_> = cmd.get_envs().collect();
        assert!(envs.contains(&(std::ffi::OsStr::new("STEAM_COMPAT_DATA_PATH"), Some(std::ffi::OsStr::new("/pfx")))));

        // direct execution when runner is empty (Windows)
        let mut direct = exe_command(exe, dir, &[], &[]);
        direct.arg("--prepare-shaders");
        assert_eq!(direct.get_program(), "/g/fefw.exe");
        assert_eq!(direct.get_args().collect::<Vec<_>>(), ["--prepare-shaders"]);
    }

    #[test]
    fn runtime_dll_required_only_for_package_builds() {
        let dir = std::env::temp_dir().join(format!("fefw_play_rt_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("fefw.exe");
        std::fs::write(&exe, b"").unwrap();

        // Source builds statically link the runtime and do not ship fefw_rt.dll.
        assert!(check_runtime_dll(&exe, false).is_ok());
        // Package builds require fefw_rt.dll alongside fefw.exe.
        assert!(check_runtime_dll(&exe, true).is_err());
        std::fs::write(dir.join("fefw_rt.dll"), b"").unwrap();
        assert!(check_runtime_dll(&exe, true).is_ok());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sync_runtime_files_copies_and_updates_separate_game_dir() {
        let root = std::env::temp_dir().join(format!("fefw_sync_rt_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let install = root.join("install");
        let game = root.join("game");
        std::fs::create_dir_all(install.join("fonts")).unwrap();
        std::fs::create_dir_all(&game).unwrap();

        std::fs::write(install.join("fefw_rt.dll"), b"new-rt-dll").unwrap();
        std::fs::write(install.join("renhdrum.dll"), b"renhdrum-v06").unwrap();
        std::fs::write(install.join("astcdec-avx2-shared.dll"), b"astc-dll").unwrap();
        std::fs::write(install.join("fonts/DejaVuSans.ttf"), b"ttf-bytes").unwrap();
        std::fs::write(install.join("unrelated.dll"), b"skip-me").unwrap();

        // Pre-existing stale runtime DLL and player files in the custom Run folder.
        std::fs::write(game.join("fefw_rt.dll"), b"stale-0213-dll").unwrap();
        std::fs::write(game.join("fefw.ini"), b"[log]\npath = fefw.log\n").unwrap();

        sync_runtime_files(&install, &game).unwrap();
        assert_eq!(std::fs::read(game.join("fefw_rt.dll")).unwrap(), b"new-rt-dll");
        assert_eq!(std::fs::read(game.join("renhdrum.dll")).unwrap(), b"renhdrum-v06");
        assert_eq!(std::fs::read(game.join("astcdec-avx2-shared.dll")).unwrap(), b"astc-dll");
        assert_eq!(std::fs::read(game.join("fonts/DejaVuSans.ttf")).unwrap(), b"ttf-bytes");
        assert!(!game.join("unrelated.dll").exists());
        assert_eq!(std::fs::read(game.join("fefw.ini")).unwrap(), b"[log]\npath = fefw.log\n");

        // Second sync when already up to date is a clean no-op.
        sync_runtime_files(&install, &game).unwrap();
        assert_eq!(std::fs::read(game.join("fefw_rt.dll")).unwrap(), b"new-rt-dll");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn sync_runtime_files_is_noop_when_same_dir() {
        let root = std::env::temp_dir().join(format!("fefw_sync_same_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("fefw_rt.dll"), b"in-place").unwrap();

        sync_runtime_files(&root, &root).unwrap();
        sync_runtime_files(&root, &root.join(".")).unwrap();
        assert_eq!(std::fs::read(root.join("fefw_rt.dll")).unwrap(), b"in-place");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn sync_runtime_files_errors_when_package_dll_missing() {
        let root = std::env::temp_dir().join(format!("fefw_sync_miss_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let install = root.join("install");
        let game = root.join("game");
        std::fs::create_dir_all(&install).unwrap();
        std::fs::create_dir_all(&game).unwrap();

        let err = sync_runtime_files(&install, &game).unwrap_err();
        assert!(err.contains("fefw_rt.dll"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn play_state_tracks_running_stopping_prespawn_stop_and_publish_order() {
        let state = PlayState::default();
        assert!(!state.is_running());
        assert_eq!(state.status().state, "idle");
        assert_eq!(state.status().seq, 0);
        // Stopping while idle is a safe no-op.
        assert!(!state.0.request_stop().0);

        // Start a run and request Stop BEFORE spawn completes (pid not recorded yet).
        let (run_id, run_tag) = state.0.begin_run(vec![PathBuf::from("/game")]).unwrap();
        assert!(!run_tag.is_empty());
        assert!(state.is_running());
        assert_eq!(state.status().state, "running");
        assert_eq!(state.status().seq, 1);
        assert!(!state.status().stopping);
        assert!(state.0.begin_run(vec![]).is_err(), "cannot start twice");

        let (changed, target) = state.0.request_stop();
        assert!(changed);
        assert!(state.status().stopping);
        assert_eq!(state.status().seq, 2);
        assert!(target.is_none(), "no pid yet until spawn completes");
        // Second stop request is idempotent.
        assert!(!state.0.request_stop().0);

        // Spawn completes after Stop was already clicked: returns stop target immediately without clobbering stopping status.
        let target = state.0.record_spawn(run_id, 4242).expect("stop target armed");
        assert_eq!(target.dirs, vec![PathBuf::from("/game")]);
        assert_eq!(target.run_tag, run_tag);
        assert!(state.status().stopping);
        assert_eq!(state.status().seq, 2);

        // Exiting wakes root waiters and reports stopped = true, while keeping state = "running" until stop cleanup & finish_run.
        assert!(!state.0.wait_for_root_exit(run_id, Duration::ZERO));
        assert!(state.0.mark_root_exited(run_id));
        assert!(state.0.wait_for_root_exit(run_id, Duration::ZERO));
        assert!(state.is_running());
        // Stop after exit is a no-op.
        assert!(!state.0.request_stop().0);
        state.0.mark_stop_done(run_id);
        state.0.wait_for_stop_cleanup(run_id);

        // Simulate late publish: finish_run advances seq before stop()'s publish runs, so publish_with only ever emits the latest state.
        state.0.finish_run(run_id, Status { state: "exited".into(), stopped: true, ..Default::default() });
        assert!(!state.is_running());
        assert!(state.status().stopped);
        assert!(!state.status().stopping);
        assert_eq!(state.status().seq, 3);

        let mut emitted = Vec::new();
        state.0.publish_with(|s| emitted.push((s.seq, s.state.clone(), s.stopping, s.stopped)));
        // A second (late) publish call from stop() must emit nothing, never regressing the UI to Stopping.
        state.0.publish_with(|s| emitted.push((s.seq, s.state.clone(), s.stopping, s.stopped)));
        assert_eq!(emitted, vec![(3, "exited".into(), false, true)]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn proc_status_env_and_tree_helpers() {
        let stat_line = "4321 (weird ) comm) S 1234 4321 4321 0 -1 4194304 1 0 0 0 0 0 0 0 20 0 1 0 987654 0 0";
        assert_eq!(parse_proc_stat(stat_line), Some((1234, 'S', 987654)));
        let zombie_line = "4321 (foo) Z 1 4321 4321 0 -1 4194304 1 0 0 0 0 0 0 0 20 0 1 0 111 0 0";
        assert_eq!(parse_proc_stat(zombie_line), Some((1, 'Z', 111)));
        assert_eq!(parse_proc_stat("4321 (foo) S 1"), None);
        assert!(is_live_state('S'));
        assert!(is_live_state('R'));
        assert!(!is_live_state('Z'));
        assert!(!is_live_state('X'));

        let env = b"PATH=/usr/bin\0NXRT_LAUNCHER_RUN_ID=99-1-12345\0HOME=/home/p\0";
        assert!(has_env_entry(env, "NXRT_LAUNCHER_RUN_ID", "99-1-12345"));
        assert!(!has_env_entry(env, "NXRT_LAUNCHER_RUN_ID", "99-1-1234"));
        assert!(!has_env_entry(env, "NXRT_LAUNCHER_RUN_ID", "99-1-123456"));
        assert!(!has_env_entry(env, "NXRT_LAUNCHER_RUN_ID", ""));

        let pairs = [(10, 1), (20, 10), (30, 20), (40, 20), (21, 10), (99, 1)];
        let desc = descendants_postorder(&[10], false, &pairs, 10, 999);
        // Leaves 30 and 40 must appear before their parent 20; unrelated 99 and root 10 are excluded.
        let pos = |p: u32| desc.iter().position(|&x| x == p).expect("present");
        assert!(pos(30) < pos(20));
        assert!(pos(40) < pos(20));
        assert!(desc.contains(&21));
        assert!(!desc.contains(&10));
        assert!(!desc.contains(&99));
        // Self PID is never included.
        assert!(!descendants_postorder(&[10], false, &pairs, 10, 30).contains(&30));
    }

    #[cfg(unix)]
    #[test]
    fn stop_process_terminates_normal_and_sigterm_ignoring_children() {
        use std::os::unix::process::CommandExt;

        let run_case = |script: &str, dirs: Vec<PathBuf>, grace: Duration| {
            let shared = Arc::new(Shared::default());
            let (run_id, run_tag) = shared.begin_run(dirs).unwrap();
            let mut cmd = Command::new("sh");
            cmd.args(["-c", script]).env(RUN_ENV_KEY, &run_tag).process_group(0);
            let mut child = cmd.spawn().unwrap();
            let pid = child.id();
            assert!(shared.record_spawn(run_id, pid).is_none());

            let wait_shared = Arc::clone(&shared);
            let waiter = std::thread::spawn(move || {
                let status = child.wait().unwrap();
                let stopped = wait_shared.mark_root_exited(run_id);
                if stopped {
                    wait_shared.wait_for_stop_cleanup(run_id);
                }
                status
            });

            // Let the shell install any trap / spawn its child before stopping.
            std::thread::sleep(Duration::from_millis(120));
            let (changed, target) = shared.request_stop();
            assert!(changed);
            let target = target.unwrap();
            stop_process(&shared, &target, grace);

            let status = waiter.join().unwrap();
            assert!(!status.success(), "stopped process should not succeed normally");
            assert!(shared.wait_for_root_exit(run_id, Duration::ZERO));
        };

        // 1. Cooperative process (and its child) exits promptly on SIGTERM.
        run_case("sleep 30 & wait", vec![], Duration::from_secs(3));
        // 2. Stubborn process that ignores SIGTERM is force-killed after the grace period.
        run_case("trap '' TERM; sleep 30", vec![], Duration::from_millis(200));

        // 3. Cooperative runner with a SIGTERM-ignoring child AND an unrelated process whose args mention fefw.exe:
        //    the surviving child must be SIGKILLed before stop cleanup finishes, while the unrelated process stays alive.
        #[cfg(target_os = "linux")]
        {
            let dir = std::env::temp_dir().join(format!("fefw_stop_coop_test_{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let child_pid_file = dir.join("child.pid");
            let fake_exe = dir.join("fefw.exe");

            // Unrelated same-user process (no RUN_ENV_KEY) whose arguments name this install's fefw.exe.
            let mut unrelated = Command::new("sh");
            unrelated.args(["-c", "exec sleep 30", "sh", &fake_exe.to_string_lossy()]).process_group(0);
            let mut unrelated_child = unrelated.spawn().unwrap();

            // Even a child that strips its environment (`env -i`) AND ignores SIGTERM under a cooperative runner is cleaned up.
            let env_stripped_pid_file = dir.join("stripped.pid");
            let script = format!(
                "(trap '' TERM; exec sleep 30) & echo $! > '{}'; \
                 (trap '' TERM; exec env -u NXRT_LAUNCHER_RUN_ID sleep 30) & echo $! > '{}'; \
                 wait",
                child_pid_file.display(),
                env_stripped_pid_file.display()
            );
            run_case(&script, vec![dir.clone()], Duration::from_millis(250));

            let is_pid_live = |p: u32| {
                std::fs::read_to_string(format!("/proc/{p}/stat")).ok().and_then(|s| parse_proc_stat(&s)).is_some_and(|(_, st, _)| is_live_state(st))
            };
            // Both stubborn children must be dead (not left running as orphans after the cooperative runner exited).
            let stubborn_pid: u32 = std::fs::read_to_string(&child_pid_file).unwrap().trim().parse().unwrap();
            assert!(!is_pid_live(stubborn_pid), "SIGTERM-ignoring child {stubborn_pid} was left alive after runner exited");
            let stripped_pid: u32 = std::fs::read_to_string(&env_stripped_pid_file).unwrap().trim().parse().unwrap();
            assert!(!is_pid_live(stripped_pid), "env-stripped SIGTERM-ignoring child {stripped_pid} was left alive after runner exited");

            // The unrelated process mentioning fefw.exe must still be running untouched.
            assert!(unrelated_child.try_wait().unwrap().is_none(), "unrelated process mentioning fefw.exe was killed");
            let _ = unrelated_child.kill();
            let _ = unrelated_child.wait();
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
