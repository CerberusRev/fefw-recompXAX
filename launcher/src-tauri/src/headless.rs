// SPDX-License-Identifier: GPL-3.0-or-later
//! The launcher without its window, for a program that drives it, such as a Steam Deck plugin (launcher/README.md): --status,
//! --check-update, --update, --rebuild, --settings, --set, --fetch-upscaler and --add-to-steam. They use the saved settings (launcher.json) as the window does. Every line on stdout is
//! one JSON object: any number with "event": "progress", then one with "event": "end" and "state": "done", "error" or "cancelled".
//! Exit code 0 for "done", else 1. A line "cancel" on stdin stops --update or --rebuild.

use crate::{cpu, fetch, gpu, ini::Ini, lock, manifest, mod_browse, mod_install, mods, play, report, settings, setup, steam, update, Config};
use serde_json::{json, Value};
use std::fs;
use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Goes up when a command or a field a caller relies on changes.
pub const API: u32 = 1;

const GAME_RUNNING: &str = "The game is running. Close it first.";
const TAURI_CONF: &str = include_str!("../tauri.conf.json");

#[derive(Clone, PartialEq, Debug)]
pub enum Command {
    Status,
    CheckUpdate,
    Update,
    Rebuild,
    Settings,
    /// "id=choice"
    Set(String),
    /// the kind, and whether the licence was accepted
    Fetch(String, bool),
    /// `before_setup`: also when fefw.exe is not built yet. `close_steam`: a running Steam may be shut down (and is started again).
    AddToSteam {
        before_setup: bool,
        close_steam: bool,
    },
    ModsList,
    ModsToggle {
        folder: String,
        enable: String,
    },
    ModsReorder(String),
    ModsDelete(String),
    ModsSetDll(String),
    ModsInspect(String),
    ModsInstall {
        session_id: String,
        selections: String,
    },
    ModsCancel(String),
    ModsBrowse {
        source: String,
        sort: String,
        page: String,
        query: String,
    },
    ModsDetail {
        source: String,
        id: String,
    },
    ModsDownload(String),
    SetSendReports(String),
    SetPrerelease(String),
    ReportRun(String),
}

pub fn command(args: &[String]) -> Option<Command> {
    let flag = |name: &str| args.iter().any(|a| a == name);
    let value = |i: usize| args.get(i + 1).cloned().unwrap_or_default();
    let value2 = |i: usize| args.get(i + 2).cloned().unwrap_or_default();
    let value3 = |i: usize| args.get(i + 3).cloned().unwrap_or_default();
    let value4 = |i: usize| args.get(i + 4).cloned().unwrap_or_default();
    args.iter().enumerate().find_map(|(i, a)| match a.as_str() {
        "--status" => Some(Command::Status),
        "--check-update" => Some(Command::CheckUpdate),
        "--update" => Some(Command::Update),
        "--rebuild" => Some(Command::Rebuild),
        "--settings" => Some(Command::Settings),
        "--set" => Some(Command::Set(value(i))),
        "--fetch-upscaler" => Some(Command::Fetch(value(i), flag("--accept-licence"))),
        "--add-to-steam" => Some(Command::AddToSteam { before_setup: flag("--before-setup"), close_steam: flag("--close-steam") }),
        "--mods-list" => Some(Command::ModsList),
        "--mods-toggle" => Some(Command::ModsToggle { folder: value(i), enable: value2(i) }),
        "--mods-reorder" => Some(Command::ModsReorder(value(i))),
        "--mods-delete" => Some(Command::ModsDelete(value(i))),
        "--mods-set-dll" => Some(Command::ModsSetDll(value(i))),
        "--mods-inspect" => Some(Command::ModsInspect(value(i))),
        "--mods-install" => Some(Command::ModsInstall { session_id: value(i), selections: value2(i) }),
        "--mods-cancel" => Some(Command::ModsCancel(value(i))),
        "--mods-browse" => Some(Command::ModsBrowse { source: value(i), sort: value2(i), page: value3(i), query: value4(i) }),
        "--mods-detail" => Some(Command::ModsDetail { source: value(i), id: value2(i) }),
        "--mods-download" => Some(Command::ModsDownload(value(i))),
        "--set-send-reports" => Some(Command::SetSendReports(value(i))),
        "--set-prerelease" => Some(Command::SetPrerelease(value(i))),
        "--report-run" => Some(Command::ReportRun(value(i))),
        _ => None,
    })
}

/// Runs one command, prints its lines and returns the exit code.
pub fn run(cmd: Command) -> i32 {
    let result = saved_config().and_then(|cfg| match cmd {
        Command::Status => Ok(status(&cfg)),
        Command::CheckUpdate => check_update(&cfg),
        Command::Update => run_update(&cfg),
        Command::Rebuild => rebuild(&cfg),
        Command::Settings => list_settings(&cfg),
        Command::Set(pick) => set_setting(&cfg, &pick),
        Command::Fetch(kind, accepted) => fetch_upscaler(&cfg, &kind, accepted),
        Command::AddToSteam { before_setup, close_steam } => add_to_steam(&cfg, before_setup, close_steam),
        Command::ModsList => mods_list(&cfg),
        Command::ModsToggle { folder, enable } => mods_toggle(&cfg, &folder, &enable),
        Command::ModsReorder(folders_json) => mods_reorder(&cfg, &folders_json),
        Command::ModsDelete(folder) => mods_delete(&cfg, &folder),
        Command::ModsSetDll(enabled) => mods_set_dll(&cfg, &enabled),
        Command::ModsInspect(path) => mods_inspect(&cfg, &path),
        Command::ModsInstall { session_id, selections } => mods_install(&cfg, &session_id, &selections),
        Command::ModsCancel(session_id) => mods_cancel(&session_id),
        Command::ModsBrowse { source, sort, page, query } => mods_browse(&source, &sort, &page, &query),
        Command::ModsDetail { source, id } => mods_detail(&source, &id),
        Command::ModsDownload(payload_json) => mods_download(&cfg, &payload_json),
        Command::SetSendReports(enabled) => set_send_reports(cfg, &enabled),
        Command::SetPrerelease(enabled) => set_prerelease(cfg, &enabled),
        Command::ReportRun(started_s) => report_run(&cfg, &started_s),
    });
    let end = result.unwrap_or_else(|message| json!({ "state": "error", "message": message }));
    let code = if end["state"] == "done" { 0 } else { 1 };
    emit("end", end);
    code
}

/// One line: `fields` (an object) with the event and the interface version.
fn emit(event: &str, mut fields: Value) {
    fields["event"] = event.into();
    fields["api"] = API.into();
    crate::out_line(&fields.to_string());
}

fn conf(key: &str) -> String {
    serde_json::from_str::<Value>(TAURI_CONF).ok().and_then(|v| v[key].as_str().map(String::from)).unwrap_or_default()
}

/// The folder Tauri's app_config_dir() is under, found without a running app.
fn config_base(var: impl Fn(&str) -> Option<PathBuf>) -> Option<PathBuf> {
    if cfg!(windows) {
        var("APPDATA")
    } else {
        var("XDG_CONFIG_HOME").filter(|p| p.is_absolute()).or_else(|| var("HOME").map(|h| h.join(".config")))
    }
}

/// launcher.json's folder: as the window has it (crate::recomplauncher_dir() under RecompLauncher).
fn config_dir() -> Result<PathBuf, String> {
    if let Some(d) = crate::recomplauncher_dir() {
        return Ok(d);
    }
    let base = config_base(|k| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from)).ok_or("No settings folder: HOME is not set.")?;
    Ok(base.join(conf("identifier")))
}

/// launcher.json, the settings the window saved. None there yet: the defaults. One that cannot be read is an error, not the defaults.
fn saved_config() -> Result<Config, String> {
    read_config(&config_dir()?.join("launcher.json"))
}

fn read_config(path: &Path) -> Result<Config, String> {
    match fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).map_err(|e| format!("cannot read {}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

fn write_config(path: &Path, cfg: &Config) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    let text = serde_json::to_string_pretty(cfg).map_err(|e| e.to_string())?;
    settings::write_atomic(path, &text).map_err(|e| format!("cannot save launcher settings: {e}"))
}

/// Whether `a` and `b` are one folder, also through links.
fn same_dir(a: &Path, b: &Path) -> bool {
    let real = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    a == b || real(a) == real(b)
}

/// Whether the folder of a Windows path as Wine shows it ("Z:/a/b", "S:/b") is one of `dirs`. Z: is the whole file system. What
/// another letter stands for is the prefix's business, so there the rest of the path has to be the end of the folder's.
fn wine_dir_is(drive: char, rest: &str, dirs: &[PathBuf]) -> bool {
    if drive.eq_ignore_ascii_case(&'z') {
        return dirs.iter().any(|d| same_dir(Path::new(&format!("/{rest}")), d));
    }
    let parts = |s: &str| s.split(['/', '\\']).filter(|x| !x.is_empty()).map(str::to_lowercase).collect::<Vec<_>>();
    let tail = parts(rest);
    dirs.iter().any(|d| {
        let real = fs::canonicalize(d).unwrap_or_else(|_| d.clone());
        [d, &real].iter().any(|d| parts(&d.to_string_lossy()).ends_with(&tail))
    })
}

fn arg_is_game(arg: &[u8], cwd: Option<&Path>, dirs: &[PathBuf]) -> bool {
    let raw = String::from_utf8_lossy(arg);
    let arg = raw.trim().trim_matches('"').replace('\\', "/");
    let (folder, name) = arg.rsplit_once('/').unwrap_or(("", &arg));
    if !name.eq_ignore_ascii_case("fefw.exe") {
        return false;
    }
    let mut chars = folder.chars();
    if let (Some(drive @ ('a'..='z' | 'A'..='Z')), Some(':')) = (chars.next(), chars.next()) {
        return wine_dir_is(drive, chars.as_str().trim_start_matches('/'), dirs);
    }
    let folder = if arg.starts_with('/') {
        Path::new("/").join(folder.trim_start_matches('/'))
    } else {
        match cwd {
            Some(c) => c.join(folder),
            None => return true,
        }
    };
    dirs.iter().any(|d| same_dir(&folder, d))
}

/// Whether a process's command line (/proc/<pid>/cmdline) names the fefw.exe of one of `dirs`: the game itself, or Wine or Proton
/// about to start it. `cwd`: the process's working folder, for a name without a full path; unknown, such a name counts.
fn names_game(cmdline: &[u8], cwd: Option<&Path>, dirs: &[PathBuf]) -> bool {
    cmdline.split(|&b| b == 0).any(|arg| arg_is_game(arg, cwd, dirs))
}

/// Whether a process's argv[0] is itself the fefw.exe of one of `dirs` (the game process under Wine/Proton, not a wrapper script).
#[cfg(target_os = "linux")]
pub(crate) fn is_game_exe(cmdline: &[u8], cwd: Option<&Path>, dirs: &[PathBuf]) -> bool {
    cmdline.split(|&b| b == 0).next().is_some_and(|arg0| arg_is_game(arg0, cwd, dirs))
}

/// Windows: a running program's file cannot be opened for writing (a sharing violation). Nothing is written.
fn in_use(exe: &Path) -> bool {
    const SHARING_VIOLATION: i32 = 32;
    cfg!(windows) && fs::OpenOptions::new().write(true).open(exe).is_err_and(|e| e.raw_os_error() == Some(SHARING_VIOLATION))
}

/// Whether the fefw.exe of one of `dirs` runs, however it was started (Steam, a window of the launcher). Another install's does not
/// count.
pub(crate) fn game_running(dirs: &[PathBuf]) -> bool {
    if cfg!(windows) {
        return dirs.iter().any(|d| in_use(&d.join("fefw.exe")));
    }
    if !cfg!(target_os = "linux") {
        return false;
    }
    let Ok(rd) = fs::read_dir("/proc") else { return false };
    rd.flatten().filter(|e| e.file_name().to_string_lossy().parse::<u32>().is_ok()).any(|e| {
        let cwd = fs::read_link(e.path().join("cwd")).ok();
        fs::read(e.path().join("cmdline")).is_ok_and(|c| names_game(&c, cwd.as_deref(), dirs))
    })
}

/// Where this install's fefw.exe and the files it runs with are: the launcher's folder and the run folder, and in a checkout the
/// build's.
pub(crate) fn install_dirs(cfg: &Config) -> Vec<PathBuf> {
    let mut dirs = vec![crate::exe_dir()];
    if let Some(repo) = crate::repo_of(cfg) {
        dirs.push(crate::game_dir_of(cfg, &repo));
        if crate::package_tools().is_none() {
            dirs.extend(setup::exe_path(&repo).parent().map(Path::to_path_buf));
        }
    }
    dirs
}

fn idle(dirs: &[PathBuf]) -> Result<(), String> {
    if game_running(dirs) {
        Err(GAME_RUNNING.into())
    } else {
        Ok(())
    }
}

/// Calls `stop` when the caller writes "cancel" on stdin. The end of stdin is not a cancel: a caller may give none.
fn on_cancel(stop: impl Fn() + Send + 'static) {
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            match line {
                Ok(l) if l.trim() == "cancel" => stop(),
                Ok(_) => {}
                Err(_) => break,
            }
        }
    });
}

fn status(cfg: &Config) -> Value {
    let install = crate::exe_dir();
    let package = crate::package_tools().is_some();
    let busy = if game_running(&install_dirs(cfg)) {
        Some("game")
    } else if lock::held(&install) {
        Some("job")
    } else {
        None
    };
    let game_dir = crate::repo_of(cfg).map(|r| crate::game_dir_of(cfg, &r));
    let paths = cpu::check().map_or_else(|| crate::paths(cfg), Err);
    let exe = match &paths {
        Ok(p) => Some(p.exe()),
        // without a usable dump the package's exe is still where it is built
        Err(_) => game_dir.as_ref().filter(|_| package).map(|d| d.join("fefw.exe")),
    };
    let (rebuild, reason) = match &game_dir {
        Some(d) if package => update::rebuild_needed(&install, d),
        _ => (None, String::new()),
    };
    let shown = |p: &Path| crate::dump::fwd(p);
    let shortcuts = exe.as_deref().map(crate::steam::shortcut_ids).unwrap_or_default();
    json!({
        "state": "done",
        "version": crate::current_version(conf("version")),
        "package": package,
        "install_dir": shown(&install),
        "game_dir": game_dir.as_deref().map(shown),
        "dump_dir": cfg.dump_dir,
        "busy": busy,
        "exe_exists": exe.is_some_and(|e| e.is_file()),
        "setup_complete": paths.as_ref().is_ok_and(setup::complete),
        "problem": paths.err(),
        "rebuild": rebuild,
        "rebuild_reason": reason,
        "steam_shortcuts": shortcuts,
        "send_reports": cfg.send_reports,
        "prerelease_channel": cfg.prerelease_channel,
    })
}

fn check_update(cfg: &Config) -> Result<Value, String> {
    let channel = update::Channel::from_prerelease(cfg.prerelease_channel);
    let c = update::check(&crate::current_version(conf("version")), channel, crate::package_tools().is_some())?;
    Ok(json!({ "state": "done", "current": c.current, "newer": c.newer, "downgrade": c.downgrade, "package": c.package, "latest": c.latest }))
}

fn run_update(cfg: &Config) -> Result<Value, String> {
    if crate::package_tools().is_none() {
        return Err("Updates are for the release package. In a checkout, use git.".into());
    }
    let install = crate::exe_dir();
    let _lock = lock::acquire(&install)?;
    let dirs = install_dirs(cfg);
    idle(&dirs)?;
    let game_dir = crate::repo_of(cfg).map(|r| crate::game_dir_of(cfg, &r)).unwrap_or_else(|| install.clone());
    let channel = update::Channel::from_prerelease(cfg.prerelease_channel);
    let check = update::check(&crate::current_version(conf("version")), channel, true)?;
    let release = check.latest.filter(|_| check.newer || check.downgrade);
    let Some(release) = release else {
        // an earlier update may still wait for its rebuild
        let (rebuild, reason) = update::rebuild_needed(&install, &game_dir);
        return Ok(json!({
            "state": "done",
            "updated": false,
            "version": check.current,
            "rebuild": rebuild,
            "rebuild_reason": reason,
            "message": "This is the latest version.",
        }));
    };
    if release.asset_url.is_empty() {
        return Err(format!("Release {} has no package for this system yet.", release.version));
    }
    let shared = Arc::new(update::Shared::default());
    let s = shared.clone();
    on_cancel(move || s.cancel.store(true, Ordering::SeqCst));
    let progress = |s: update::Status| {
        emit("progress", json!({ "phase": s.phase, "done": s.done, "total": s.total, "message": s.message }));
    };
    // the download takes a while: the game may have been started meanwhile
    let ready = || idle(&dirs);
    let job = update::Run { shared: &shared, install, game_dir, emit: &progress, ready: &ready };
    match job.run(&release) {
        Ok(s) => Ok(json!({
            "state": "done",
            "updated": true,
            "version": s.version,
            "rebuild": s.rebuild,
            "rebuild_reason": s.rebuild_reason,
            "warning": s.warning,
            "message": format!("Version {} is installed.", release.version),
        })),
        Err(message) if message == update::CANCELLED => Ok(json!({ "state": "cancelled", "message": message })),
        Err(message) => Err(message),
    }
}

/// The run folder's fefw.ini and the manifest's settings. Before Set up there is no ini to change.
fn settings_and_ini(cfg: &Config) -> Result<(Vec<manifest::Setting>, Ini, PathBuf), String> {
    let repo = crate::need_repo(cfg)?;
    let game_dir = crate::game_dir_of(cfg, &repo);
    // the package ships the manifest beside the launcher, wherever the run folder is; a checkout has it at its root
    let path = if crate::package_tools().is_some() { crate::exe_dir() } else { repo }.join("recomplauncher.json");
    let all = manifest::parse(&fs::read_to_string(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?)?;
    let ini = fs::read(game_dir.join(settings::GAME_INI)).map_err(|_| "The game has no settings yet: run Set up first.".to_string())?;
    Ok((all, Ini::parse(&String::from_utf8_lossy(&ini)), game_dir))
}

/// Whether a caller may offer this value of [dlss] upscaler, and the download that has to come first (--fetch-upscaler).
fn upscaler_choice(value: &str, files: &crate::UpscalerFiles, nvidia: bool) -> (bool, Option<&'static str>) {
    match value {
        "fsr3" => (true, (!files.fsr_upscaling.found).then_some("fsr")),
        "xess" => (true, (!files.xess.found).then_some("xess")),
        // NVIDIA's files are downloaded in the window only
        "dlss" => (nvidia && files.dlss.found, None),
        _ => (true, None),
    }
}

/// Whether a caller may offer this value of [dlss] frame_gen, by the Settings page's rules, and the files to download for it:
/// FSR 3 frame generation runs on any GPU, on Linux too (Proton), with AMD's amd_fidelityfx_vk.dll; DLSS frame generation needs an
/// NVIDIA GPU and Streamline's files.
fn frame_gen_choice(value: &str, fsr_framegen_found: bool, dlss_framegen_found: bool, nvidia: bool) -> (bool, Option<&'static str>) {
    match value {
        "fsr3" => (true, (!fsr_framegen_found).then_some("fsr")),
        "dlss" => (nvidia && dlss_framegen_found, None),
        _ => (true, None),
    }
}

/// A folder (or file) named in fefw.ini, as a path of this system. The game reads it under Windows or Wine: either slash, on Linux
/// drive Z: for the file system's root, and a relative path from the run folder. Another drive is one only the game sees. "" stays.
fn host_path(setting: &str, game_dir: &Path, windows: bool) -> Result<String, String> {
    let s = setting.trim().replace('\\', "/");
    if s.is_empty() {
        return Ok(s);
    }
    let drive = s.chars().next().filter(char::is_ascii_alphabetic).filter(|_| s[1..].starts_with(':'));
    match drive {
        Some(_) if windows => Ok(s),
        Some('z' | 'Z') if s[2..].starts_with('/') => Ok(s[2..].to_string()),
        Some(_) => Err(format!("The folder {s} in fefw.ini is on a drive only the game sees: change it in the launcher's Settings.")),
        None if s.starts_with('/') => Ok(s),
        None => Ok(crate::dump::fwd(&game_dir.join(s))),
    }
}

fn upscaler_files(cfg: &Config, ini: &Ini, game_dir: &Path) -> Result<crate::UpscalerFiles, String> {
    // a folder that cannot be found from here is looked for as written, and so shows as missing: the download then says why
    let dir = |sec: &str, key: &str| {
        let raw = ini.get(sec, key).unwrap_or_default();
        host_path(&raw, game_dir, cfg!(windows)).unwrap_or(raw)
    };
    // [dlss] frame_gen_dll: the game looks there for amd_fidelityfx_vk.dll before the FSR folder
    crate::upscaler_state(
        cfg,
        dir("upscale", "fsr_dll"),
        dir("upscale", "dlss_dll"),
        Some(dir("upscale", "xess_dll")),
        Some(dir("dlss", "frame_gen_dll")),
    )
}

/// Whether `[fefw] output` can be wider than 16:9 (so `[fefw] ultrawide` has an effect).
fn output_allows_ultrawide(raw: &str) -> bool {
    let s = raw.trim().to_ascii_lowercase();
    match s.as_str() {
        "" | "console" | "720p" | "1080p" | "1440p" | "2160p" | "4k" => false,
        "window" => true,
        _ => s
            .split_once('x')
            .and_then(|(w, h)| Some((w.parse::<f64>().ok()?, h.parse::<f64>().ok()?)))
            .is_some_and(|(w, h)| w > 0.0 && h > 0.0 && (w * 9.0 > h * 16.0 * 1.01 || w * 9.0 * 1.01 < h * 16.0)),
    }
}

/// Whether `[fefw] output` can be strictly wider than 16:9 (so `[fefw] ultrawide_hud` has an effect).
fn output_allows_wide_hud(raw: &str) -> bool {
    let s = raw.trim().to_ascii_lowercase();
    match s.as_str() {
        "window" => true,
        _ => s
            .split_once('x')
            .and_then(|(w, h)| Some((w.parse::<f64>().ok()?, h.parse::<f64>().ok()?)))
            .is_some_and(|(w, h)| w > 0.0 && h > 0.0 && w * 9.0 > h * 16.0 * 1.01),
    }
}

fn ultrawide_enabled(ini: &Ini) -> bool {
    !ini.get("fefw", "ultrawide").is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "off" | "0" | "false" | "no"))
}

fn disabled_reason_for(id: &str, cfg: &Config, ini: &Ini) -> Option<&'static str> {
    match id {
        "ultrawide" if !output_allows_ultrawide(&ini.get("fefw", "output").unwrap_or_default()) => {
            Some("Only applies to ultrawide outputs (21:9, 32:9, or a wide window).")
        }
        "ultrawide_hud" if !output_allows_wide_hud(&ini.get("fefw", "output").unwrap_or_default()) || !ultrawide_enabled(ini) => {
            Some("Needs Ultrawide on with an ultrawide output (21:9, 32:9, or a wide window).")
        }
        "frame_gen" if cfg!(target_os = "linux") && cfg.lsfg => {
            Some("Turned off automatically while LSFG-VK frame generation is enabled in the launcher.")
        }
        _ => None,
    }
}

fn list_settings(cfg: &Config) -> Result<Value, String> {
    let (all, ini, game_dir) = settings_and_ini(cfg)?;
    let files = upscaler_files(cfg, &ini, &game_dir)?;
    let nvidia = gpu::get().nvidia;
    let shown: Vec<Value> = all
        .iter()
        .map(|s| {
            let choices: Vec<Value> = s
                .choices
                .iter()
                .map(|c| {
                    let (mut available, mut download) = c.set.get("dlss/upscaler").map_or((true, None), |v| upscaler_choice(v, &files, nvidia));
                    if let Some(v) = c.set.get("dlss/frame_gen") {
                        let (ok, fg_download) = frame_gen_choice(v, files.fsr_framegen.found, files.dlss_framegen.found, nvidia);
                        available &= ok;
                        download = download.or(fg_download);
                    }
                    json!({ "label": c.label, "available": available, "download": download })
                })
                .collect();
            json!({
                "id": s.id,
                "label": s.label,
                "help": s.help,
                "group": s.group,
                "advanced": s.advanced,
                "disabled_reason": disabled_reason_for(&s.id, cfg, &ini),
                "current": manifest::current(s, &ini).map(|c| &c.label),
                "choices": choices,
            })
        })
        .collect();
    let consent: serde_json::Map<String, Value> = ["fsr", "xess"].iter().filter_map(|k| Some((k.to_string(), fetch::consent(k)?.into()))).collect();
    Ok(json!({ "state": "done", "settings": shown, "consent": consent }))
}

/// Writes one choice into fefw.ini, as the Settings page does. The game reads these when it starts.
fn set_setting(cfg: &Config, pick: &str) -> Result<Value, String> {
    let (id, label) = pick.split_once('=').ok_or("--set needs id=choice.")?;
    let _lock = lock::acquire(&crate::exe_dir())?;
    let (all, ini, game_dir) = settings_and_ini(cfg)?;
    let setting = all.iter().find(|s| s.id == id).ok_or_else(|| format!("There is no setting \"{id}\"."))?;
    settings::apply(&game_dir, &manifest::edits(setting, label, &ini)?)?;
    Ok(json!({ "state": "done", "message": format!("{}: {label}", setting.label) }))
}

/// The Settings page's Download button, for a caller that showed the player the consent text and had it accepted.
fn fetch_upscaler(cfg: &Config, kind: &str, accepted: bool) -> Result<Value, String> {
    let Some(consent) = fetch::consent(kind) else {
        return Err(format!("\"{kind}\" cannot be downloaded without the window."));
    };
    if !accepted {
        return Err(format!("{consent} Accept it with --accept-licence."));
    }
    let install = crate::exe_dir();
    let _lock = lock::acquire(&install)?;
    let (_, ini, game_dir) = settings_and_ini(cfg)?;
    // into the folder set for this upscaler, as the game looks there first
    let custom = host_path(&ini.get("upscale", &format!("{kind}_dll")).unwrap_or_default(), &game_dir, cfg!(windows))?;
    let shared = Arc::new(fetch::Shared::default());
    let s = shared.clone();
    on_cancel(move || s.cancel.store(true, Ordering::SeqCst));
    let result = std::thread::scope(|scope| {
        let job = scope.spawn(|| fetch::run(&shared, &install, kind, &custom));
        let mut said = String::new();
        while !job.is_finished() {
            let now = shared.lock().clone();
            if !now.message.is_empty() && now.message != said {
                emit("progress", json!({ "phase": "download", "done": now.done, "total": now.total, "message": now.message }));
                said = now.message;
            }
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
        job.join().unwrap_or_else(|_| Err("The download stopped unexpectedly.".into()))
    });
    match result {
        Ok(message) => Ok(json!({ "state": "done", "message": message })),
        Err(message) if message == fetch::CANCELLED => Ok(json!({ "state": "cancelled", "message": message })),
        Err(message) => Err(message),
    }
}

/// The Play page's Add to Steam. An installer may add the game before it is built: Play fails until it is, and Steam need not be
/// closed a second time.
fn add_to_steam(cfg: &Config, before_setup: bool, close_steam: bool) -> Result<Value, String> {
    let repo = crate::need_repo(cfg)?;
    let game_dir = crate::game_dir_of(cfg, &repo);
    let exe = if crate::package_tools().is_some() { game_dir.join("fefw.exe") } else { setup::exe_path(&repo) };
    if !before_setup && !exe.is_file() {
        return Err("fefw.exe is not built yet. Run Set up first.".into());
    }
    let _lock = lock::acquire(&crate::exe_dir())?;
    fs::create_dir_all(&game_dir).map_err(|e| format!("cannot create {}: {e}", game_dir.display()))?;
    if crate::package_tools().is_some() {
        crate::play::sync_runtime_files(&crate::exe_dir(), &game_dir)?;
    }
    let vars = crate::steam_vars(cfg, &game_dir)?;
    // what fefw.ini points the game at, for Flatpak Steam's sandbox; the dump only once one is chosen
    let mut reads = vec![game_dir.clone(), crate::exe_dir()];
    if let Ok(p) = crate::paths(cfg) {
        reads.extend([p.romfs.clone(), p.plain_exefs()]);
        reads.extend(p.dlc);
    }
    let message = steam::add(&exe, &game_dir, &vars, &reads, close_steam)?;
    Ok(json!({ "state": "done", "message": message, "steam_shortcuts": steam::shortcut_ids(&exe) }))
}

fn parse_bool_flag(raw: &str, usage: &str) -> Result<bool, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "1" => Ok(true),
        "off" | "false" | "0" => Ok(false),
        _ => Err(usage.into()),
    }
}

/// Total base64 thumbnail budget for one headless mod snapshot, keeping the JSON line well under the caller's line limit.
const MAX_HEADLESS_THUMB_BYTES: usize = 8 * 1024 * 1024;

fn cap_snapshot_thumbnails(snap: &mut mods::ModsSnapshot, max_bytes: usize) {
    let mut used = 0usize;
    for m in &mut snap.mods {
        if let Some(url) = &m.thumb_data_url {
            if used.saturating_add(url.len()) <= max_bytes {
                used += url.len();
            } else {
                m.thumb_data_url = None;
            }
        }
    }
}

fn mods_snapshot_value(cfg: &Config) -> Result<Value, String> {
    let repo = crate::need_repo(cfg)?;
    let game_dir = crate::game_dir_of(cfg, &repo);
    let setup_paths = crate::paths(cfg).ok();
    let mut snap = mods::list_mods(&game_dir, setup_paths.as_ref());
    cap_snapshot_thumbnails(&mut snap, MAX_HEADLESS_THUMB_BYTES);
    let mut val = serde_json::to_value(snap).map_err(|e| format!("cannot serialize mods: {e}"))?;
    val["state"] = "done".into();
    Ok(val)
}

fn mods_list(cfg: &Config) -> Result<Value, String> {
    mods_snapshot_value(cfg)
}

fn mods_toggle(cfg: &Config, folder: &str, enable: &str) -> Result<Value, String> {
    if folder.is_empty() {
        return Err("--mods-toggle needs <folder> <on|off>.".into());
    }
    let on = parse_bool_flag(enable, "--mods-toggle needs <folder> <on|off>.")?;
    let _lock = lock::acquire(&crate::exe_dir())?;
    let repo = crate::need_repo(cfg)?;
    let game_dir = crate::game_dir_of(cfg, &repo);
    let _guard = mods::write_lock();
    let new_folder = mods::toggle_mod(&game_dir.join("mods"), folder, on)?;
    let mut val = mods_snapshot_value(cfg)?;
    val["renames"] = json!({ folder: new_folder });
    Ok(val)
}

fn mods_reorder(cfg: &Config, folders_json: &str) -> Result<Value, String> {
    let folders: Vec<String> = serde_json::from_str(folders_json).map_err(|e| format!("--mods-reorder needs a JSON array of folder names: {e}"))?;
    let _lock = lock::acquire(&crate::exe_dir())?;
    let repo = crate::need_repo(cfg)?;
    let game_dir = crate::game_dir_of(cfg, &repo);
    let _guard = mods::write_lock();
    let renames = mods::reorder_top_level_mapped(&game_dir.join("mods"), &folders)?;
    let mut val = mods_snapshot_value(cfg)?;
    val["renames"] = json!(renames);
    Ok(val)
}

fn mods_delete(cfg: &Config, folder: &str) -> Result<Value, String> {
    if folder.is_empty() {
        return Err("--mods-delete needs <folder>.".into());
    }
    let _lock = lock::acquire(&crate::exe_dir())?;
    let repo = crate::need_repo(cfg)?;
    let game_dir = crate::game_dir_of(cfg, &repo);
    let _guard = mods::write_lock();
    mods::delete_mod(&game_dir.join("mods"), folder)?;
    mods_snapshot_value(cfg)
}

fn mods_set_dll(cfg: &Config, enabled: &str) -> Result<Value, String> {
    let on = parse_bool_flag(enabled, "--mods-set-dll needs <on|off>.")?;
    let _lock = lock::acquire(&crate::exe_dir())?;
    let repo = crate::need_repo(cfg)?;
    let game_dir = crate::game_dir_of(cfg, &repo);
    let _guard = mods::write_lock();
    mods::set_dll_mods(&game_dir, on)?;
    mods_snapshot_value(cfg)
}

fn mods_inspect(cfg: &Config, source_path: &str) -> Result<Value, String> {
    if source_path.is_empty() {
        return Err("--mods-inspect needs <path>.".into());
    }
    mod_install::cleanup_abandoned_staging();
    let repo = crate::need_repo(cfg)?;
    let game_dir = crate::game_dir_of(cfg, &repo);
    let setup_paths = crate::paths(cfg).ok();
    let main_bid = setup::main_build_id_for_game(&game_dir, setup_paths.as_ref());
    let preview = mod_install::inspect_source_for_build(&game_dir.join("mods"), Path::new(source_path), &main_bid)?;
    let mut val = serde_json::to_value(preview).map_err(|e| format!("cannot serialize install preview: {e}"))?;
    val["state"] = "done".into();
    Ok(val)
}

fn mods_install(cfg: &Config, session_id: &str, selections_json: &str) -> Result<Value, String> {
    if session_id.is_empty() {
        return Err("--mods-install needs <session_id> <selections_json>.".into());
    }
    let selections: Vec<mod_install::InstallSelection> =
        serde_json::from_str(selections_json).map_err(|e| format!("--mods-install needs a JSON array of selections: {e}"))?;
    let _lock = lock::acquire(&crate::exe_dir())?;
    let repo = crate::need_repo(cfg)?;
    let game_dir = crate::game_dir_of(cfg, &repo);
    let _guard = mods::write_lock();
    let installed = mod_install::install_session(&game_dir.join("mods"), session_id, &selections)?;
    let mut val = mods_snapshot_value(cfg)?;
    val["installed"] = installed.into();
    Ok(val)
}

fn mods_cancel(session_id: &str) -> Result<Value, String> {
    if !session_id.is_empty() {
        mod_install::cancel_session(session_id);
    }
    Ok(json!({ "state": "done" }))
}

fn mods_browse(source: &str, sort: &str, page: &str, query: &str) -> Result<Value, String> {
    let src = if source.is_empty() { "all" } else { source };
    let srt = if sort.is_empty() { "popular" } else { sort };
    let page_num: u32 =
        if page.is_empty() { 1 } else { page.parse::<u32>().map_err(|_| "--mods-browse page must be a positive integer.".to_string())?.max(1) };
    let res = mod_browse::browse_mods(src, srt, query, page_num);
    let mut val = serde_json::to_value(res).map_err(|e| format!("cannot serialize browse page: {e}"))?;
    val["state"] = "done".into();
    Ok(val)
}

fn mods_detail(source: &str, id: &str) -> Result<Value, String> {
    if source.is_empty() || id.is_empty() {
        return Err("--mods-detail needs <source> <id>.".into());
    }
    let detail = mod_browse::fetch_mod_detail(source, id)?;
    let mut val = serde_json::to_value(detail).map_err(|e| format!("cannot serialize mod detail: {e}"))?;
    val["state"] = "done".into();
    Ok(val)
}

#[derive(serde::Deserialize)]
struct ModDownloadPayload {
    item: mod_browse::BrowseModItem,
    file: mod_browse::BrowseFile,
}

fn mods_download(cfg: &Config, payload_json: &str) -> Result<Value, String> {
    let payload: ModDownloadPayload =
        serde_json::from_str(payload_json).map_err(|e| format!("--mods-download needs JSON with item and file: {e}"))?;
    mod_install::cleanup_abandoned_staging();
    let repo = crate::need_repo(cfg)?;
    let game_dir = crate::game_dir_of(cfg, &repo);
    let setup_paths = crate::paths(cfg).ok();
    let main_bid = setup::main_build_id_for_game(&game_dir, setup_paths.as_ref());
    let file_name = payload.file.name.clone();
    let preview = mod_browse::download_and_inspect(&game_dir.join("mods"), &payload.item, &payload.file, &main_bid, |prog| {
        emit(
            "progress",
            json!({
                "phase": "download",
                "file_id": prog.file_id,
                "done": prog.done,
                "total": prog.total,
                "message": format!("Downloading {file_name}"),
            }),
        );
    })?;
    let mut val = serde_json::to_value(preview).map_err(|e| format!("cannot serialize install preview: {e}"))?;
    val["state"] = "done".into();
    Ok(val)
}

/// Saves the opt-in anonymous issue reporting preference in launcher.json (matches the window's set_send_reports).
fn set_send_reports(mut cfg: Config, enabled: &str) -> Result<Value, String> {
    let on = parse_bool_flag(enabled, "--set-send-reports needs <on|off>.")?;
    cfg.send_reports = on;
    cfg.reports_prompted = true;
    write_config(&config_dir()?.join("launcher.json"), &cfg)?;
    Ok(
        json!({ "state": "done", "send_reports": on, "message": if on { "Anonymous issue reports enabled." } else { "Anonymous issue reports disabled." } }),
    )
}

/// Saves the opt-in pre-release update channel preference in launcher.json.
fn set_prerelease(mut cfg: Config, enabled: &str) -> Result<Value, String> {
    let on = parse_bool_flag(enabled, "--set-prerelease needs <on|off>.")?;
    cfg.prerelease_channel = on;
    write_config(&config_dir()?.join("launcher.json"), &cfg)?;
    Ok(json!({
        "state": "done",
        "prerelease_channel": on,
        "message": if on { "Pre-release channel enabled." } else { "Switched back to stable release channel." },
    }))
}

/// Fallback freshness window when a caller (such as a reloaded Decky plugin) did not observe the game's start time.
const UNKNOWN_START_WINDOW: Duration = Duration::from_secs(120);

fn parse_started_at(raw: &str, now: SystemTime) -> Result<SystemTime, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "0" {
        return Ok(now.checked_sub(UNKNOWN_START_WINDOW).unwrap_or(UNIX_EPOCH));
    }
    let secs: u64 = trimmed.parse().map_err(|_| "--report-run started timestamp must be Unix seconds.".to_string())?;
    Ok(UNIX_EPOCH + Duration::from_secs(secs))
}

/// Checks a finished run launched outside the launcher (e.g. from SteamOS Game Mode) and uploads an anonymized report if opted in
/// and an issue was detected in fresh files from that run.
fn report_run(cfg: &Config, started_raw: &str) -> Result<Value, String> {
    if !cfg.send_reports {
        return Ok(json!({ "state": "done", "sent": false, "reason": "disabled" }));
    }
    if game_running(&install_dirs(cfg)) {
        return Ok(json!({ "state": "done", "sent": false, "reason": "running" }));
    }
    let started = parse_started_at(started_raw, SystemTime::now())?;
    let repo = crate::need_repo(cfg)?;
    let game_dir = crate::game_dir_of(cfg, &repo);
    let files = play::report_files(&game_dir, started);
    let fatal_text =
        files.iter().any(|f| f.fresh && f.name == "fefw_fatal.txt").then(|| fs::read_to_string(game_dir.join("fefw_fatal.txt")).unwrap_or_default());
    let cpu_fatal = fatal_text.as_deref().is_some_and(|t| t.starts_with("fefw cannot start on this processor"));
    let mut cause = fatal_text.filter(|_| !cpu_fatal).map(|t| play::fatal_message(&t)).filter(|m| !m.is_empty());
    if cause.is_none() && files.iter().any(|f| f.fresh && f.name == "fefw_crash.txt") {
        cause = play::likely_cause(&fs::read_to_string(game_dir.join("fefw_crash.txt")).unwrap_or_default());
    }
    let opts = report::Options {
        config_dir: Some(config_dir()?),
        dump_dir: cfg.dump_dir.clone(),
        launcher_dir: crate::exe_dir(),
        launcher_version: env!("CARGO_PKG_VERSION").to_string(),
    };
    let prepared = report::prepare_exit_external(&opts, &game_dir, &files, cause.as_deref());
    let trigger = prepared.report.as_ref().map(report::Prepared::trigger);
    let (sent, ping_sent) = report::send_exit(prepared);
    let mut out = json!({ "state": "done", "sent": sent });
    if let Some(t) = trigger {
        out["trigger"] = json!(t);
    }
    if ping_sent {
        out["ping_sent"] = json!(true);
    }
    Ok(out)
}

/// The parts fefw_build.py runs, in order, each counting from 0 again: the build step's share is split between them, so that a part
/// that cannot count (linking says 0 of 1 until it ends) starts where the one before ended instead of at the step's start.
const BUILD_PARTS: [&str; 5] = ["verify", "lift", "compile", "link", "finish"];

/// How far a whole setup is, from the progress of the step that runs.
pub struct Overall {
    base: f64,
    steps: f64,
    /// the step last seen and how many were
    seen: Mutex<(String, usize)>,
}

impl Overall {
    /// `base`: the share already behind (an unpacked .nup).
    pub fn new(p: &setup::Paths, base: f64) -> Overall {
        Overall::of(counted(&setup::steps(p, None)), base)
    }

    fn of(steps: usize, base: f64) -> Overall {
        Overall { base, steps: steps as f64, seen: Mutex::new((String::new(), 0)) }
    }

    /// 0..1. It goes back when a step starts its next part, which counts from the start again, unless that part is a build part.
    pub fn at(&self, pr: &setup::Progress) -> f64 {
        let mut g = self.seen.lock().unwrap();
        if g.0 != pr.step {
            g.0 = pr.step.clone();
            g.1 += 1;
        }
        let mut within = if pr.total > 0 { (pr.done as f64 / pr.total as f64).min(1.0) } else { 0.0 };
        if pr.step == "build" {
            if let Some(i) = BUILD_PARTS.iter().position(|p| *p == pr.part) {
                within = (i as f64 + within) / BUILD_PARTS.len() as f64;
            }
        }
        (self.base + (1.0 - self.base) * (g.1.saturating_sub(1) as f64 + within) / self.steps).clamp(0.0, 1.0)
    }
}

/// The steps a setup will report: those not done, and the two it runs every time (writing fefw.ini, and the shader preparation,
/// which checks the GPU and driver itself).
fn counted(steps: &[setup::StepState]) -> usize {
    steps.iter().filter(|s| s.state != "done" || matches!(s.id.as_str(), "ini" | "prepare")).count().max(1)
}

/// The window's Set up with the saved settings: after an update it builds what the new version changed.
fn rebuild(cfg: &Config) -> Result<Value, String> {
    if let Some(why) = cpu::check() {
        return Err(why);
    }
    let install = crate::exe_dir();
    let _lock = lock::acquire(&install)?;
    idle(&install_dirs(cfg))?;
    // as the window does when it opens
    if crate::package_tools().is_some() {
        update::cleanup(&install);
    }
    crate::refresh_package_locales();
    if let Err(e) = crate::sync_run_folder(cfg) {
        eprintln!("[run folder] {e}");
    }
    let p = crate::paths(cfg)?;
    let shared = Arc::new(setup::Shared::default());
    *shared.progress.lock().unwrap() =
        setup::Progress { state: "running".into(), step: "python".into(), message: "Starting...".into(), ..Default::default() };
    let s = shared.clone();
    on_cancel(move || {
        s.cancel.store(true, Ordering::SeqCst);
        setup::kill_tree(s.pid.load(Ordering::SeqCst));
    });
    let overall = Overall::new(&p, 0.0);
    let progress = |pr: setup::Progress| {
        let fraction = overall.at(&pr);
        emit(
            "progress",
            json!({ "phase": pr.step, "part": pr.part, "done": pr.done, "total": pr.total, "fraction": fraction, "message": pr.message }),
        );
    };
    let end = setup::run(&shared, &p, crate::jobs_of(cfg), &cfg.runner, &progress, &|_| {});
    if end.state == "cancelled" {
        return Ok(json!({ "state": "cancelled", "message": end.message }));
    }
    if end.state != "done" {
        return Err(if end.message.trim().is_empty() { "Setup did not finish.".into() } else { end.message });
    }
    if !setup::complete(&p) {
        return Err("Setup ended, but the game is not ready. See setup.log.".into());
    }
    settings::ensure_play_paths(&p.game_dir, &p)?;
    // a step skipped at the end (the shader preparation) reports nothing: finish the bar
    emit("progress", json!({ "phase": "done", "done": 1, "total": 1, "fraction": 1.0, "message": "Ready to play." }));
    Ok(json!({ "state": "done", "message": "Ready to play." }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_folder_in_fefw_ini_is_found_from_here() {
        let game = Path::new("/games/run");
        let linux = |s: &str| host_path(s, game, false);
        assert_eq!(linux(""), Ok(String::new()));
        assert_eq!(linux("/opt/fsr"), Ok("/opt/fsr".into()));
        assert_eq!(linux("Z:\\home\\p\\fsr"), Ok("/home/p/fsr".into()));
        assert_eq!(linux("z:/home/p/fsr"), Ok("/home/p/fsr".into()));
        assert_eq!(linux("upscalers\\fsr"), Ok("/games/run/upscalers/fsr".into()));
        assert!(linux("S:\\fsr").is_err());
        assert!(linux("Z:fsr").is_err());
        assert_eq!(host_path("D:\\fsr", game, true), Ok("D:/fsr".into()));
    }

    #[test]
    fn frame_generation_is_offered_as_on_the_settings_page() {
        // FSR 3 frame generation on any GPU and system, with AMD's file to download when it is missing
        assert_eq!(frame_gen_choice("fsr3", true, false, false), (true, None));
        assert_eq!(frame_gen_choice("fsr3", false, false, false), (true, Some("fsr")));
        // DLSS frame generation needs an NVIDIA GPU and its files
        assert_eq!(frame_gen_choice("dlss", false, true, true), (true, None));
        assert_eq!(frame_gen_choice("dlss", false, true, false), (false, None));
        assert_eq!(frame_gen_choice("dlss", false, false, true), (false, None));
        assert_eq!(frame_gen_choice("0", false, false, false), (true, None));
    }

    #[test]
    fn commands() {
        assert_eq!(command(&args(&["--status"])), Some(Command::Status));
        assert_eq!(command(&args(&["--check-update"])), Some(Command::CheckUpdate));
        assert_eq!(command(&args(&["--update"])), Some(Command::Update));
        assert_eq!(command(&args(&["--rebuild"])), Some(Command::Rebuild));
        assert_eq!(command(&args(&["--add-to-steam"])), Some(Command::AddToSteam { before_setup: false, close_steam: false }));
        assert_eq!(
            command(&args(&["--add-to-steam", "--before-setup", "--close-steam"])),
            Some(Command::AddToSteam { before_setup: true, close_steam: true })
        );
        assert_eq!(command(&args(&["--settings"])), Some(Command::Settings));
        assert_eq!(command(&args(&["--set", "output=720p"])), Some(Command::Set("output=720p".into())));
        assert_eq!(command(&args(&["--set"])), Some(Command::Set(String::new())));
        assert_eq!(command(&args(&["--fetch-upscaler", "fsr"])), Some(Command::Fetch("fsr".into(), false)));
        assert_eq!(command(&args(&["--fetch-upscaler", "fsr", "--accept-licence"])), Some(Command::Fetch("fsr".into(), true)));
        assert_eq!(command(&args(&["--mods-list"])), Some(Command::ModsList));
        assert_eq!(
            command(&args(&["--mods-toggle", "-01-camera", "on"])),
            Some(Command::ModsToggle { folder: "-01-camera".into(), enable: "on".into() })
        );
        assert_eq!(command(&args(&["--mods-reorder", r#"["a","b"]"#])), Some(Command::ModsReorder(r#"["a","b"]"#.into())));
        assert_eq!(command(&args(&["--mods-delete", "_02-old"])), Some(Command::ModsDelete("_02-old".into())));
        assert_eq!(command(&args(&["--mods-set-dll", "on"])), Some(Command::ModsSetDll("on".into())));
        assert_eq!(command(&args(&["--mods-inspect", "/tmp/mod.zip"])), Some(Command::ModsInspect("/tmp/mod.zip".into())));
        assert_eq!(
            command(&args(&["--mods-install", "s-1", r#"[{"id":".","target_name":"a","replace_existing":false}]"#])),
            Some(Command::ModsInstall { session_id: "s-1".into(), selections: r#"[{"id":".","target_name":"a","replace_existing":false}]"#.into() })
        );
        assert_eq!(command(&args(&["--mods-cancel", "s-1"])), Some(Command::ModsCancel("s-1".into())));
        assert_eq!(
            command(&args(&["--mods-browse", "gamebanana", "updated", "2", "portraits"])),
            Some(Command::ModsBrowse { source: "gamebanana".into(), sort: "updated".into(), page: "2".into(), query: "portraits".into() })
        );
        assert_eq!(
            command(&args(&["--mods-detail", "registry", "classic-ui"])),
            Some(Command::ModsDetail { source: "registry".into(), id: "classic-ui".into() })
        );
        assert_eq!(command(&args(&["--mods-download", r#"{"item":{},"file":{}}"#])), Some(Command::ModsDownload(r#"{"item":{},"file":{}}"#.into())));
        assert_eq!(command(&args(&["--set-send-reports", "on"])), Some(Command::SetSendReports("on".into())));
        assert_eq!(command(&args(&["--set-prerelease", "on"])), Some(Command::SetPrerelease("on".into())));
        assert_eq!(command(&args(&["--report-run", "1700000000"])), Some(Command::ReportRun("1700000000".into())));
        assert_eq!(command(&args(&["--report-run"])), Some(Command::ReportRun(String::new())));
        assert_eq!(parse_bool_flag("on", "err"), Ok(true));
        assert_eq!(parse_bool_flag("OFF", "err"), Ok(false));
        assert!(parse_bool_flag("maybe", "err").is_err());

        let mut snap = mods::ModsSnapshot {
            mods_dir: "/mods".into(),
            dll_mods: false,
            rebuild_needed: false,
            exe_exists: true,
            mods: (0..3)
                .map(|i| mods::ModEntry {
                    folder: format!("0{i}-m"),
                    name: format!("M{i}"),
                    enabled: true,
                    top_level: true,
                    has_romfs: true,
                    has_dll: false,
                    has_patch: false,
                    has_sites: false,
                    file_count: 1,
                    size_bytes: 1,
                    version: None,
                    author: None,
                    description: None,
                    source: None,
                    thumb_data_url: Some("x".repeat(60)),
                    needs_rebuild: false,
                    sites_error: None,
                    switch_nso_files: vec![],
                    overridden_by: vec![],
                    overrides: vec![],
                })
                .collect(),
        };
        cap_snapshot_thumbnails(&mut snap, 100);
        assert!(snap.mods[0].thumb_data_url.is_some());
        assert!(snap.mods[1].thumb_data_url.is_none());
        assert!(snap.mods[2].thumb_data_url.is_none());
        // the window, and the setup RecompLauncher runs
        assert_eq!(command(&args(&[])), None);
        assert_eq!(command(&args(&["--game", "/dump"])), None);
        assert_eq!(command(&args(&["--prepare", "--game", "/dump", "--dlc="])), None);
    }

    #[test]
    fn overall_progress_follows_the_part_that_runs() {
        let o = Overall::of(2, 0.0);
        let at = |step: &str, done, total| o.at(&setup::Progress { step: step.into(), done, total, ..Default::default() });
        assert_eq!(at("build", 3, 6), 0.25);
        // the step's next part: not held at the furthest point of the one before
        assert_eq!(at("build", 0, 100), 0.0);
        assert_eq!(at("build", 100, 100), 0.5);
        assert_eq!(at("prepare", 0, 0), 0.5);
        assert_eq!(at("prepare", 10, 10), 1.0);
    }

    #[test]
    fn the_build_steps_parts_share_it_in_order() {
        let o = Overall::of(2, 0.0);
        let at = |part: &str, done, total| o.at(&setup::Progress { step: "build".into(), part: part.into(), done, total, ..Default::default() });
        assert_eq!(at("verify", 1, 1), 0.1);
        assert_eq!(at("compile", 50, 100), 0.25);
        // linking cannot count: it starts where compiling ended, not at 0
        assert_eq!(at("link", 0, 1), 0.3);
        assert_eq!(at("finish", 1, 1), 0.5);
    }

    #[test]
    fn the_steps_that_always_run_are_counted() {
        let step = |id: &str, state: &str| setup::StepState { id: id.into(), state: state.into(), ..Default::default() };
        let done: Vec<_> = ["build", "shaders", "ini", "prepare"].iter().map(|id| step(id, "done")).collect();
        assert_eq!(counted(&done), 2);
        assert_eq!(counted(&[step("build", "todo"), step("shaders", "done"), step("ini", "done"), step("prepare", "done")]), 3);
        assert_eq!(counted(&[]), 1);
    }

    #[cfg(windows)]
    #[test]
    fn a_running_program_is_in_use() {
        assert!(in_use(&std::env::current_exe().unwrap()));
        assert!(!in_use(Path::new("no-such-folder/fefw.exe")));
    }

    #[cfg(not(windows))]
    #[test]
    fn the_game_is_found_however_it_was_started() {
        let dirs = [PathBuf::from("/home/p/games/fefw")];
        let runs = |cmdline: &str, cwd: Option<&str>| names_game(cmdline.as_bytes(), cwd.map(Path::new), &dirs);
        // Proton's script and its steam.exe, then the game under the drives Wine shows
        assert!(runs("python3\0/p/proton\0waitforexitandrun\0/home/p/games/fefw/fefw.exe\0", None));
        assert!(runs("c:\\windows\\system32\\steam.exe\0/home/p/games/fefw/fefw.exe\0", None));
        assert!(runs("Z:\\home\\p\\games\\fefw\\fefw.exe\0--prepare-shaders\0", None));
        assert!(runs("S:\\p\\games\\fefw\\FEFW.EXE\0", None));
        assert!(runs("G:\\fefw.exe\0", None));
        // no full path: the working folder says which install
        assert!(runs("umu-run\0./fefw.exe\0", Some("/home/p/games/fefw")));
        assert!(runs("wine\0fefw.exe\0", Some("/home/p/games/fefw")));
        assert!(runs("wine\0fefw.exe\0", None));
        // another install
        assert!(!runs("/home/p/games/other/fefw.exe\0", None));
        assert!(!runs("Z:\\home\\p\\games\\fefw-old\\fefw.exe\0", None));
        assert!(!runs("S:\\p\\other\\fefw\\fefw.exe\0", None));
        assert!(!runs("Z:\\games\\fefw\\fefw.exe\0", None)); // the end of the path, but Z: says where it starts
        assert!(!runs("wine\0./fefw.exe\0", Some("/home/p/games/other")));
        // not the game
        assert!(!runs("/home/p/games/fefw/fefw-launcher.AppImage\0--update\0", None));
        assert!(!runs("less\0/home/p/games/fefw/fefw.log\0", None));
        assert!(!runs("cmake\0--target\0not-fefw.exe\0", None));
        assert!(!runs("", None));
        #[cfg(target_os = "linux")]
        {
            let exe = |cmdline: &str, cwd: Option<&str>| is_game_exe(cmdline.as_bytes(), cwd.map(Path::new), &dirs);
            assert!(exe("Z:\\home\\p\\games\\fefw\\fefw.exe\0", None));
            assert!(exe("\"Z:\\home\\p\\games\\fefw\\fefw.exe\"\0", None));
            assert!(exe("S:\\p\\games\\fefw\\FEFW.EXE\0", None));
            assert!(!exe("python3\0/p/proton\0waitforexitandrun\0/home/p/games/fefw/fefw.exe\0", None));
            assert!(!exe("c:\\windows\\system32\\steam.exe\0/home/p/games/fefw/fefw.exe\0", None));
            assert!(!exe("", None));
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_install_reached_through_a_link_is_the_same_one() {
        let d = std::env::temp_dir().join(format!("fefw-headless-link-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("real")).unwrap();
        std::os::unix::fs::symlink(d.join("real"), d.join("link")).unwrap();
        let linked = format!("{}/fefw.exe", d.join("link").display());
        let dirs = [d.join("real")];
        assert!(names_game(linked.as_bytes(), None, &dirs));
        assert!(names_game(format!("Z:{}", linked.replace('/', "\\")).as_bytes(), None, &dirs));
        let _ = fs::remove_dir_all(&d);
    }

    #[cfg(not(windows))]
    #[test]
    fn settings_are_where_the_window_saves_them() {
        let env = |xdg: &'static str| {
            move |k: &str| match k {
                "XDG_CONFIG_HOME" => (!xdg.is_empty()).then(|| PathBuf::from(xdg)),
                "HOME" => Some(PathBuf::from("/home/p")),
                _ => None,
            }
        };
        assert_eq!(config_base(env("")), Some(PathBuf::from("/home/p/.config")));
        assert_eq!(config_base(env("/x")), Some(PathBuf::from("/x")));
        assert_eq!(config_base(env("relative")), Some(PathBuf::from("/home/p/.config")));
        assert_eq!(conf("identifier"), "io.github.goldoire.fefw-launcher");
        assert!(update::parse_version(&conf("version")).is_some());
    }

    #[test]
    fn a_damaged_settings_file_is_not_the_defaults() {
        let d = std::env::temp_dir().join(format!("fefw-headless-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        let path = d.join("launcher.json");
        assert!(read_config(&path).is_ok_and(|c| c.dump_dir.is_empty()));
        fs::write(&path, r#"{"dump_dir": "/dump", "jobs": 3}"#).unwrap();
        assert!(read_config(&path).is_ok_and(|c| c.dump_dir == "/dump" && c.jobs == 3));
        fs::write(&path, "{").unwrap();
        assert!(read_config(&path).is_err());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn ultrawide_and_frame_gen_disabled_reasons() {
        assert!(!output_allows_ultrawide(""));
        assert!(!output_allows_ultrawide("console"));
        assert!(!output_allows_ultrawide("1440p"));
        assert!(!output_allows_ultrawide("1920x1080"));
        assert!(output_allows_ultrawide("window"));
        assert!(output_allows_ultrawide("1920x1200"));
        assert!(output_allows_ultrawide("2560x1080"));
        assert!(output_allows_ultrawide("3440x1440"));
        assert!(output_allows_ultrawide("5120x1440"));

        let cfg = Config { lsfg: true, ..Config::default() };
        assert!(disabled_reason_for("ultrawide", &cfg, &Ini::parse("[fefw]\noutput = 1440p\n")).is_some());
        assert!(disabled_reason_for("ultrawide", &cfg, &Ini::parse("[fefw]\noutput = 1920x1200\n")).is_none());
        assert!(disabled_reason_for("ultrawide", &cfg, &Ini::parse("[fefw]\noutput = 3440x1440\n")).is_none());
        assert!(disabled_reason_for("ultrawide_hud", &cfg, &Ini::parse("[fefw]\noutput = 1440p\n")).is_some());
        assert!(disabled_reason_for("ultrawide_hud", &cfg, &Ini::parse("[fefw]\noutput = 1920x1200\n")).is_some());
        assert!(disabled_reason_for("ultrawide_hud", &cfg, &Ini::parse("[fefw]\noutput = 3440x1440\nultrawide = off\n")).is_some());
        assert!(disabled_reason_for("ultrawide_hud", &cfg, &Ini::parse("[fefw]\noutput = 3440x1440\nultrawide = 0\n")).is_some());
        assert!(disabled_reason_for("ultrawide_hud", &cfg, &Ini::parse("[fefw]\noutput = 3440x1440\n")).is_none());
        assert!(disabled_reason_for("ultrawide_hud", &cfg, &Ini::parse("[fefw]\noutput = window\n")).is_none());
        assert_eq!(disabled_reason_for("frame_gen", &cfg, &Ini::parse("")).is_some(), cfg!(target_os = "linux"));
        assert!(disabled_reason_for("frame_gen", &Config::default(), &Ini::parse("")).is_none());
    }

    #[test]
    fn write_config_round_trips_send_reports_and_started_at_parses() {
        let d = std::env::temp_dir().join(format!("fefw-headless-cfg-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let path = d.join("nested").join("launcher.json");
        let cfg = Config { dump_dir: "/dump".into(), send_reports: true, reports_prompted: true, prerelease_channel: true, ..Default::default() };
        write_config(&path, &cfg).unwrap();
        let read = read_config(&path).unwrap();
        assert_eq!(read.dump_dir, "/dump");
        assert!(read.send_reports);
        assert!(read.reports_prompted);
        assert!(read.prerelease_channel);
        let _ = fs::remove_dir_all(&d);

        let now = UNIX_EPOCH + Duration::from_secs(1_700_000_500);
        assert_eq!(parse_started_at("1700000123", now).unwrap(), UNIX_EPOCH + Duration::from_secs(1_700_000_123));
        assert_eq!(parse_started_at("", now).unwrap(), now - UNKNOWN_START_WINDOW);
        assert_eq!(parse_started_at("0", now).unwrap(), now - UNKNOWN_START_WINDOW);
        assert!(parse_started_at("not-a-number", now).is_err());
    }
}
