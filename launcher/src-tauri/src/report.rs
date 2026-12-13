// SPDX-License-Identifier: GPL-3.0-or-later
//! Opt-in, anonymized crash/performance report uploader and daily/per-update version check-in.
//!
//! Runs after `fefw.exe` exits when the player has opted in (`Config::send_reports`). Re-reads the saved preference on exit so
//! opting out while the game runs stops any upload for that run.
//! - **Anonymous check-in (`POST /v1/ping`)**: sent at most once per UTC day per build (and immediately on the first run of a new
//!   build) with only the build version, OS, GPU vendor, and local first-seen/day/week flags — no logs, no hardware model, and no
//!   user/device identifier.
//! - **Issue report (`POST /v1/report`)**: only fires when an issue is detected (fresh crash/freeze/fatal file, non-zero exit code,
//!   heavy hitches, or sustained low FPS), scrubs local paths (including configured `fefw.ini` paths such as `fs.save_dir`),
//!   usernames, hostnames and Steam IDs, saves the exact scrubbed JSON to `fefw_last_report.json` in the run folder so the player
//!   can inspect it, compresses it with zstd, and POSTs it to the configured Cloudflare Worker.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::ini::Ini;
use crate::play::ReportFile;
use crate::settings::GAME_INI;

/// Baked-in report endpoint URL (set `FEFW_REPORT_URL` at build time, or override at runtime via env).
pub const DEFAULT_URL: &str = match option_env!("FEFW_REPORT_URL") {
    Some(u) => u,
    None => "https://fefw-reports.metrist38.workers.dev",
};

const MAX_LOG_HEAD: usize = 64 * 1024;
const MAX_LOG_TAIL: usize = 512 * 1024;
const MAX_CRASH_FILE: usize = 256 * 1024;
const MAX_COMPRESSED_BYTES: usize = 1_572_864; // 1.5 MiB (matches Worker limit)
const DAY_SECS: u64 = 24 * 60 * 60;

// When a run counts as a performance problem. Boot and loading screens stutter on every PC, so only what happens in play counts.
// With these figures 8 of the first 56 "hitch" reports would still be sent.
/// Boot and the first load: nothing before this many seconds counts.
const BOOT_S: f64 = 90.0;
/// A loading screen counts from this long before the runtime saw it (the stall that starts one) to this long after it ended.
const LOAD_LEAD_S: f64 = 2.0;
const LOAD_TAIL_S: f64 = 3.0;
/// No loading screen counts for longer than this (the longest seen took 10 s): one whose end is missing from the log must not hide
/// the rest of the run.
const MAX_LOAD_S: f64 = 60.0;
/// Play it takes to judge stutters, and summary windows (10 s each) to judge the frame rate.
const MIN_PLAY_S: f64 = 120.0;
const MIN_PLAY_WINDOWS: usize = 12;

/// Options passed from `main.rs` into `play::start` for post-exit reporting.
#[derive(Clone, Default)]
pub struct Options {
    pub config_dir: Option<PathBuf>,
    pub dump_dir: String,
    pub launcher_dir: PathBuf,
    pub launcher_version: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SavedPref {
    send_reports: bool,
}

#[derive(Debug, Default, PartialEq)]
struct LogMetrics {
    measured_s: f64,
    mean_fps: Option<f64>,
    low1_fps: Option<f64>,
    worst_ms: Option<f64>,
    hitch_count: u32,
    build_id: String,
    gpu: String,
    gpu_vendor_id: Option<u32>,
    play: PlayMetrics,
}

/// What happened in play: after boot, outside loading screens.
#[derive(Debug, Default, PartialEq)]
struct PlayMetrics {
    /// Seconds the frame summaries cover.
    secs: f64,
    /// Logged stutters (the runtime writes at most one a second) of at least 100 ms, 250 ms and 1 s.
    over_100: u32,
    over_250: u32,
    over_1000: u32,
    /// Summary windows that lie wholly in play, and the medians of their mean and 1% low frame rates.
    windows: usize,
    mean_fps: f64,
    low1_fps: f64,
}

#[derive(Serialize)]
struct HeaderMeta<'a> {
    trigger: &'a str,
    build_id: &'a str,
    launcher_version: &'a str,
    os: &'a str,
    gpu: &'a str,
    exit_code: Option<i32>,
    mean_fps: Option<f64>,
    low1_fps: Option<f64>,
    worst_ms: Option<f64>,
    hitch_count: u32,
    crash_cause: Option<&'a str>,
}

#[derive(Serialize)]
struct ReportBundle<'a> {
    schema: u32,
    trigger: &'a str,
    build_id: &'a str,
    launcher_version: &'a str,
    os: &'a str,
    arch: &'a str,
    gpu: &'a str,
    exit_code: Option<i32>,
    mean_fps: Option<f64>,
    low1_fps: Option<f64>,
    worst_ms: Option<f64>,
    hitch_count: u32,
    crash_cause: Option<&'a str>,
    settings: BTreeMap<String, String>,
    crash_files: BTreeMap<String, String>,
    log: String,
}

#[derive(Serialize)]
struct PingPayload<'a> {
    build_id: &'a str,
    os: &'a str,
    gpu_vendor: &'a str,
    day: &'a str,
    new_build: bool,
    new_day: bool,
    new_week: bool,
}

#[derive(Deserialize)]
struct PingResponse {
    day: Option<String>,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct RateState {
    sent: Vec<SentEntry>,
    ping: PingState,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct PingState {
    seen_builds: Vec<String>,
    last_day: BTreeMap<String, String>,
    last_week: BTreeMap<String, String>,
    /// Set when the Worker clamps a >1-day-wrong local clock; subsequent exits ask `GET /health` for the real UTC day
    /// until the local clock matches again, so rejected local dates never suppress future real days or double-count.
    clock_skewed: bool,
}

const MAX_SEEN_BUILDS: usize = 64;

#[derive(Serialize, Deserialize, Clone)]
struct SentEntry {
    ts: u64,
    trigger: String,
    build_id: String,
    sig: String,
}

fn endpoint_url() -> Option<String> {
    let raw = std::env::var("FEFW_REPORT_URL").ok().filter(|s| !s.trim().is_empty()).unwrap_or_else(|| DEFAULT_URL.to_string());
    let trimmed = raw.trim().trim_end_matches('/').to_string();
    if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
        Some(trimmed)
    } else {
        None
    }
}

/// Re-reads the saved `launcher.json` so opting out while the game runs prevents that run from uploading.
fn is_enabled_on_disk(config_dir: &Path) -> bool {
    fs::read_to_string(config_dir.join("launcher.json")).ok().and_then(|t| serde_json::from_str::<SavedPref>(&t).ok()).is_some_and(|p| p.send_reports)
}

/// How a finished run ended: `Known(code)` when the launcher spawned and waited for the process (`None` = ended by signal),
/// `Stopped(code)` when the player stopped the game from the launcher (so a non-zero or signal exit is expected and does not
/// trigger an `exit_code` report), or `Unknown` when Steam (e.g. SteamOS Game Mode) launched `fefw.exe` directly so no exit
/// status was observed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Exit {
    Known(Option<i32>),
    Stopped(Option<i32>),
    Unknown,
}

/// A self-contained snapshot of a finished run's report data, captured before Play is re-enabled so a fast restart
/// cannot overwrite `fefw.log` or crash files while the background thread compresses and uploads it.
pub struct Prepared {
    config_dir: PathBuf,
    base_url: String,
    now: u64,
    trigger: &'static str,
    build_id: String,
    sig: String,
    json_bytes: Vec<u8>,
    meta_b64: String,
}

impl Prepared {
    pub fn trigger(&self) -> &'static str {
        self.trigger
    }
}

/// A self-contained snapshot of a finished run's anonymous version check-in.
pub struct PreparedPing {
    config_dir: PathBuf,
    base_url: String,
    build_id: String,
    gpu_vendor: &'static str,
}

/// Everything to upload after a finished run: an optional full issue report and/or an optional daily/per-update check-in.
#[derive(Default)]
pub struct PreparedExit {
    pub report: Option<Prepared>,
    pub ping: Option<PreparedPing>,
}

impl PreparedExit {
    pub fn is_empty(&self) -> bool {
        self.report.is_none() && self.ping.is_none()
    }
}

/// Serializes report/check-in uploads within this process and across launcher processes sharing `config_dir`
/// (e.g. rapid restarts or Decky `--report-run`), preventing duplicate sends and concurrent writes to `report_state.json`.
static UPLOAD_LOCK: Mutex<()> = Mutex::new(());

struct UploadGuard {
    _in_process: MutexGuard<'static, ()>,
    _file: Option<File>,
}

impl UploadGuard {
    fn acquire(config_dir: &Path) -> Self {
        let in_process = UPLOAD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(config_dir.join("report.lock"))
            .ok()
            .and_then(|f| f.lock().ok().map(|()| f));
        Self { _in_process: in_process, _file: file }
    }
}

/// Inspects a finished run launched by the launcher and, if opted in, snapshots any due anonymous daily/per-update
/// check-in plus any detected crash/performance report (saving `fefw_last_report.json` when a report is prepared).
pub fn prepare_exit(
    opts: &Options,
    game_dir: &Path,
    code: Option<i32>,
    stopped: bool,
    files: &[ReportFile],
    crash_cause: Option<&str>,
) -> PreparedExit {
    let exit = if stopped { Exit::Stopped(code) } else { Exit::Known(code) };
    prepare_exit_at(opts, game_dir, exit, files, crash_cause, now_unix_s())
}

/// Same as `prepare_exit`, for a run started outside the launcher (such as a Steam shortcut in Game Mode) whose exit code is unknown.
/// Only fresh files written during that run are inspected; a missing exit code does not trigger an `exit_code` report.
pub fn prepare_exit_external(opts: &Options, game_dir: &Path, files: &[ReportFile], crash_cause: Option<&str>) -> PreparedExit {
    prepare_exit_at(opts, game_dir, Exit::Unknown, files, crash_cause, now_unix_s())
}

fn prepare_exit_at(opts: &Options, game_dir: &Path, exit: Exit, files: &[ReportFile], crash_cause: Option<&str>, now: u64) -> PreparedExit {
    let Some(cfg_dir) = opts.config_dir.as_deref() else {
        return PreparedExit::default();
    };
    if !is_enabled_on_disk(cfg_dir) {
        return PreparedExit::default();
    }
    let Some(base_url) = endpoint_url() else {
        return PreparedExit::default();
    };

    if exit == Exit::Unknown && !files.iter().any(|f| f.fresh) {
        return PreparedExit::default();
    }

    let log_raw = if exit == Exit::Unknown && !files.iter().any(|f| f.fresh && f.name == "fefw.log") {
        String::new()
    } else {
        read_log_bounded(&game_dir.join("fefw.log"))
    };
    let metrics = parse_log_metrics(&log_raw);

    // the crash and freeze files of this run: they name the cause and the GPU where the log does not
    let mut found = BTreeMap::new();
    for f in files {
        if f.fresh && f.name != "fefw.log" {
            if let Ok(bytes) = fs::read(game_dir.join(&f.name)) {
                found.insert(f.name.clone(), String::from_utf8_lossy(&bytes[..bytes.len().min(MAX_CRASH_FILE)]).into_owned());
            }
        }
    }

    let state = load_rate_state(cfg_dir, now);

    // Anonymous daily / per-update check-in (version, OS, GPU vendor; no logs, no hardware model, no ID).
    let ping = prepare_ping(cfg_dir, &base_url, now, &state, &metrics, &found, &opts.launcher_version);

    let report = prepare_report(opts, cfg_dir, &base_url, game_dir, exit, files, crash_cause, now, &state, &log_raw, &metrics, found);

    PreparedExit { report, ping }
}

fn build_ping_payload(state: &RateState, build_id: &str, gpu_vendor: &str, day: &str, week: &str) -> Option<(Vec<u8>, bool, bool, bool)> {
    let new_build = !state.ping.seen_builds.iter().any(|b| b == build_id);
    let new_day = state.ping.last_day.get(build_id).map(String::as_str) != Some(day);
    let new_week = state.ping.last_week.get(build_id).map(String::as_str) != Some(week);
    if !(new_build || new_day || new_week) {
        return None;
    }
    let payload = PingPayload { build_id, os: std::env::consts::OS, gpu_vendor, day, new_build, new_day, new_week };
    let bytes = serde_json::to_vec(&payload).ok()?;
    Some((bytes, new_build, new_day, new_week))
}

fn prepare_ping(
    cfg_dir: &Path,
    base_url: &str,
    now: u64,
    state: &RateState,
    metrics: &LogMetrics,
    found: &BTreeMap<String, String>,
    launcher_version: &str,
) -> Option<PreparedPing> {
    let build_id = ping_build_id(&metrics.build_id, crate::update::BUILD_ID, launcher_version);
    let (day, week) = utc_day_and_week(now);
    let vendor_id = metrics.gpu_vendor_id.or_else(|| found.values().find_map(|t| vendor_id_in_report(t)));
    let gpu_name = if metrics.gpu.is_empty() { found.values().find_map(|t| gpu_in_report(t)).unwrap_or_default() } else { metrics.gpu.clone() };
    let gpu_vendor = classify_gpu_vendor(vendor_id, &gpu_name);
    // Fast pre-check so repeat runs on the same day do not even spawn a background thread; when the local clock
    // was previously clamped, always defer to send_ping_locked_at so it can consult the Worker's real UTC day.
    if !state.ping.clock_skewed {
        build_ping_payload(state, &build_id, gpu_vendor, &day, &week)?;
    }

    Some(PreparedPing { config_dir: cfg_dir.to_path_buf(), base_url: base_url.to_string(), build_id, gpu_vendor })
}

#[allow(clippy::too_many_arguments)]
fn prepare_report(
    opts: &Options,
    cfg_dir: &Path,
    base_url: &str,
    game_dir: &Path,
    exit: Exit,
    files: &[ReportFile],
    crash_cause: Option<&str>,
    now: u64,
    state: &RateState,
    log_raw: &str,
    metrics: &LogMetrics,
    found: BTreeMap<String, String>,
) -> Option<Prepared> {
    let trigger = detect_trigger(exit, files, metrics)?;

    let code = match exit {
        Exit::Known(c) | Exit::Stopped(c) => c,
        Exit::Unknown => None,
    };
    let no_run_log = !has_fresh_log(files, log_raw);
    let crash_cause = crash_cause
        .map(str::to_string)
        .or_else(|| known_cause(code, found.get("fefw_crash.txt").map(String::as_str), std::env::consts::OS, no_run_log));

    let build_id =
        if !metrics.build_id.is_empty() { metrics.build_id.clone() } else { crate::update::BUILD_ID.unwrap_or(&opts.launcher_version).to_string() };

    let sig = crash_cause.as_deref().unwrap_or("").chars().take(80).collect::<String>();
    if !allow_by_rate_limit(state, trigger, &build_id, &sig) {
        return None;
    }

    let ini_text = fs::read_to_string(game_dir.join(GAME_INI)).unwrap_or_default();
    let ini = Ini::parse(&ini_text);

    let scrubber = Scrubber::from_env(game_dir, &opts.dump_dir, &opts.launcher_dir, &ini);
    let clean_log = scrubber.scrub(&slice_log(log_raw, MAX_LOG_HEAD, MAX_LOG_TAIL));
    let gpu = {
        let named = if metrics.gpu.is_empty() { found.values().find_map(|t| gpu_in_report(t)).unwrap_or_default() } else { metrics.gpu.clone() };
        let g = scrubber.scrub(&named);
        if g.trim().is_empty() {
            "unknown".to_string()
        } else {
            g
        }
    };
    let clean_cause = crash_cause.map(|c| scrubber.scrub(&c));
    let crash_files: BTreeMap<String, String> = found.into_iter().map(|(name, text)| (name, scrubber.scrub(&text))).collect();

    let settings = safe_ini_settings(&ini);
    let bundle = ReportBundle {
        schema: 1,
        trigger,
        build_id: &build_id,
        launcher_version: &opts.launcher_version,
        os: std::env::consts::OS,
        arch: std::env::consts::ARCH,
        gpu: &gpu,
        exit_code: code,
        mean_fps: metrics.mean_fps,
        low1_fps: metrics.low1_fps,
        worst_ms: metrics.worst_ms,
        hitch_count: metrics.hitch_count,
        crash_cause: clean_cause.as_deref(),
        settings,
        crash_files,
        log: clean_log,
    };

    let json_bytes = serde_json::to_vec_pretty(&bundle).ok()?;
    // Save the exact scrubbed payload locally so the player can inspect what was sent.
    let _ = fs::write(game_dir.join("fefw_last_report.json"), &json_bytes);

    let meta = HeaderMeta {
        trigger,
        build_id: &build_id,
        launcher_version: &opts.launcher_version,
        os: std::env::consts::OS,
        gpu: &gpu,
        exit_code: code,
        mean_fps: metrics.mean_fps,
        low1_fps: metrics.low1_fps,
        worst_ms: metrics.worst_ms,
        hitch_count: metrics.hitch_count,
        crash_cause: clean_cause.as_deref(),
    };
    let meta_json = serde_json::to_vec(&meta).ok()?;
    let meta_b64 = base64_encode(&meta_json);

    Some(Prepared { config_dir: cfg_dir.to_path_buf(), base_url: base_url.to_string(), now, trigger, build_id, sig, json_bytes, meta_b64 })
}

/// Uploads any prepared anonymous check-in and/or issue report under a cross-process lock, re-checking saved state before
/// sending so rapid restarts cannot double-count players or race on `report_state.json`. The tiny check-in runs first so a
/// large issue report upload cannot delay it across UTC midnight. Returns `(report_sent, ping_sent)`.
pub fn send_exit(work: PreparedExit) -> (bool, bool) {
    let Some(cfg_dir) = work.ping.as_ref().map(|p| p.config_dir.clone()).or_else(|| work.report.as_ref().map(|r| r.config_dir.clone())) else {
        return (false, false);
    };
    let _guard = UploadGuard::acquire(&cfg_dir);
    let ping_sent = work.ping.is_some_and(|p| send_ping_locked_at(p, now_unix_s(), fetch_server_day, post_ping_stdin));
    let report_sent = work.report.is_some_and(send_locked);
    (report_sent, ping_sent)
}

/// POSTs `body` directly to `curl` over stdin (`--data-binary @-`) so no temporary files are created in shared temp folders.
fn post_stdin(url: &str, content_type: &str, extra_header: Option<&str>, max_time: &str, body: &[u8]) -> bool {
    let mut cmd = crate::update::curl();
    cmd.args(["--max-time", max_time, "--request", "POST", "--header", &format!("Content-Type: {content_type}")]);
    if let Some(h) = extra_header {
        cmd.args(["--header", h]);
    }
    cmd.args(["--data-binary", "@-", url]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null());
    let Ok(mut child) = cmd.spawn() else {
        return false;
    };
    if let Some(mut stdin) = child.stdin.take() {
        if stdin.write_all(body).is_err() {
            let _ = child.kill();
            let _ = child.wait();
            return false;
        }
    }
    child.wait().map(|s| s.success()).unwrap_or(false)
}

/// Fetches the Worker's current UTC date from `GET /health` (only called after a prior check-in was clock-clamped).
fn fetch_server_day(base_url: &str) -> Option<String> {
    let url = format!("{base_url}/health");
    let out = crate::update::curl().args(["--max-time", "5", &url]).stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
    if !out.status.success() {
        return None;
    }
    serde_json::from_slice::<PingResponse>(&out.stdout).ok().and_then(|r| r.day).filter(|d| parse_ymd(d).is_some())
}

/// POSTs a small JSON check-in over stdin and returns `Some(server_day)` on HTTP 2xx (`None` on failure).
fn post_ping_stdin(url: &str, body: &[u8]) -> Option<Option<String>> {
    let mut cmd = crate::update::curl();
    cmd.args(["--max-time", "10", "--request", "POST", "--header", "Content-Type: application/json", "--data-binary", "@-", url])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = cmd.spawn().ok()?;
    if let Some(mut stdin) = child.stdin.take() {
        if stdin.write_all(body).is_err() {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
    }
    let out = child.wait_with_output().ok()?;
    if !out.status.success() {
        return None;
    }
    let server_day = serde_json::from_slice::<PingResponse>(&out.stdout).ok().and_then(|r| r.day).filter(|d| parse_ymd(d).is_some());
    Some(server_day)
}

/// Compresses and uploads a previously snapshotted report (caller holds `UploadGuard`).
fn send_locked(p: Prepared) -> bool {
    if !is_enabled_on_disk(&p.config_dir) {
        return false;
    }
    let state = load_rate_state(&p.config_dir, p.now);
    if !allow_by_rate_limit(&state, p.trigger, &p.build_id, &p.sig) {
        return false;
    }
    let Ok(compressed) = zstd::stream::encode_all(p.json_bytes.as_slice(), 9) else {
        return false;
    };
    if compressed.is_empty() || compressed.len() > MAX_COMPRESSED_BYTES {
        return false;
    }

    let url = format!("{}/v1/report", p.base_url);
    let meta_hdr = format!("X-Report-Meta: {}", p.meta_b64);
    let ok = post_stdin(&url, "application/zstd", Some(&meta_hdr), "20", &compressed);
    if ok {
        record_sent(&p.config_dir, p.now, p.trigger, &p.build_id, &p.sig);
    }
    ok
}

/// Re-checks saved opt-in and ping state under `UploadGuard` at send time `now`, sends the check-in with its UTC `day`,
/// and persists only the Worker-agreed day/week. When a prior check-in was clock-clamped (`clock_skewed`), consults
/// `get_server_day` (`GET /health`) first so rejected local dates never suppress real future days or double-count.
fn send_ping_locked_at<G, F>(p: PreparedPing, now: u64, get_server_day: G, poster: F) -> bool
where
    G: FnOnce(&str) -> Option<String>,
    F: FnOnce(&str, &[u8]) -> Option<Option<String>>,
{
    if !is_enabled_on_disk(&p.config_dir) {
        return false;
    }
    let (local_day, local_week) = utc_day_and_week(now);
    let mut state = load_rate_state(&p.config_dir, now);
    let (day, week) = if state.ping.clock_skewed {
        let Some(srv_day) = get_server_day(&p.base_url).filter(|d| parse_ymd(d).is_some()) else {
            return false;
        };
        let srv_week = iso_week_from_ymd(&srv_day).unwrap_or_else(|| local_week.clone());
        (srv_day, srv_week)
    } else {
        (local_day.clone(), local_week)
    };
    let Some((json_bytes, new_build, new_day, new_week)) = build_ping_payload(&state, &p.build_id, p.gpu_vendor, &day, &week) else {
        if state.ping.clock_skewed && local_day == day {
            state.ping.clock_skewed = false;
            save_rate_state(&p.config_dir, &state);
        }
        return false;
    };
    let url = format!("{}/v1/ping", p.base_url);
    let Some(server_day) = poster(&url, &json_bytes) else {
        return false;
    };
    let agreed_day = server_day.filter(|d| parse_ymd(d).is_some()).unwrap_or(day);
    let agreed_week = iso_week_from_ymd(&agreed_day).unwrap_or(week);
    let clock_skewed = local_day != agreed_day;
    record_ping_sent(
        &p.config_dir,
        now,
        &p.build_id,
        new_build,
        new_day.then_some(agreed_day.as_str()),
        new_week.then_some(agreed_week.as_str()),
        clock_skewed,
    );
    true
}

fn now_unix_s() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Reads a log file; if it is very large (> 8 MiB), keeps the first 128 KiB and last 2 MiB so scanning stays fast.
fn read_log_bounded(path: &Path) -> String {
    let Ok(md) = fs::metadata(path) else {
        return String::new();
    };
    let len = md.len();
    if len <= 8 * 1024 * 1024 {
        return fs::read(path).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
    }
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = fs::File::open(path) else {
        return String::new();
    };
    let head_len = 128 * 1024;
    let tail_len = 2 * 1024 * 1024;
    let mut head = vec![0u8; head_len];
    let n1 = f.read(&mut head).unwrap_or(0);
    head.truncate(n1);
    let mut tail = vec![0u8; tail_len];
    let _ = f.seek(SeekFrom::End(-(tail_len as i64)));
    let n2 = f.read(&mut tail).unwrap_or(0);
    tail.truncate(n2);
    format!(
        "{}\n... [skipped {} bytes] ...\n{}",
        String::from_utf8_lossy(&head),
        len.saturating_sub((n1 + n2) as u64),
        String::from_utf8_lossy(&tail)
    )
}

fn slice_log(text: &str, head_max: usize, tail_max: usize) -> String {
    if text.len() <= head_max + tail_max {
        return text.to_string();
    }
    let head_end = floor_char_boundary(text, head_max);
    let tail_start = ceil_char_boundary(text, text.len().saturating_sub(tail_max));
    let omitted = tail_start.saturating_sub(head_end);
    format!("{}\n... [trimmed {} bytes] ...\n{}", &text[..head_end], omitted, &text[tail_start..])
}

fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn ceil_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx < s.len() && !s.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

fn detect_trigger(exit: Exit, files: &[ReportFile], m: &LogMetrics) -> Option<&'static str> {
    if files.iter().any(|f| f.fresh && f.name == "fefw_crash.txt") {
        return Some("crash");
    }
    if files.iter().any(|f| f.fresh && f.name == "fefw_freeze.txt") {
        return Some("freeze");
    }
    if files.iter().any(|f| f.fresh && f.name == "fefw_fatal.txt") {
        return Some("fatal");
    }
    if let Exit::Known(code) = exit {
        if code != Some(0) {
            return Some("exit_code");
        }
    }
    let p = &m.play;
    if p.secs >= MIN_PLAY_S {
        // often enough for its size: 6 of 100 ms in 10 minutes, 2 of 250 ms, or several that froze the game for a second
        let often = |n: u32, least: u32, per_10_min: f64| n >= least && f64::from(n) * 600.0 / p.secs >= per_10_min;
        if often(p.over_100, 5, 6.0) || often(p.over_250, 3, 2.0) || p.over_1000 >= 3 {
            return Some("hitch");
        }
    }
    if p.windows >= MIN_PLAY_WINDOWS && (p.mean_fps < 28.0 || p.low1_fps < 18.0) {
        return Some("low_fps");
    }
    None
}

/// Whether this run wrote a non-empty `fefw.log` (a stale log left over from an earlier run does not count).
fn has_fresh_log(files: &[ReportFile], log_raw: &str) -> bool {
    !log_raw.is_empty() && files.iter().any(|f| f.name == "fefw.log" && f.fresh)
}

/// A cause the exit code or the crash report shows plainly, for a run the launcher has no explanation of its own for.
fn known_cause(code: Option<i32>, crash_report: Option<&str>, os: &str, no_run_log: bool) -> Option<String> {
    if let Some(report) = crash_report {
        if report.contains("GPU DEVICE LOST") {
            return Some("GPU device lost".to_string());
        }
        if let Some((_, rest)) = report.split_once("HOST EXCEPTION ") {
            let kind = rest.lines().next().unwrap_or("").split(" at host address").next().unwrap_or("").trim();
            if !kind.is_empty() {
                return Some(format!("host exception {kind}"));
            }
        }
    }
    match code.map(|c| c as u32) {
        Some(0xC000_0135) => Some("a DLL was not found (0xC0000135)".to_string()),
        // Wine truncates STATUS_DLL_NOT_FOUND (0xC0000135) to 8-bit POSIX exit status 0x35 (53) before fefw.exe starts.
        Some(53) if os != "windows" && no_run_log => Some("a DLL was not found (0xC0000135)".to_string()),
        Some(0xCFFF_FFFF) => Some("ended while not responding (0xCFFFFFFF)".to_string()),
        _ => None,
    }
}

/// The device's name in a "NAME (vendor 0x..., ..." description.
fn device_name(description: &str) -> Option<String> {
    // older runtimes: "NAME, queue family 0, ..."
    let name = description.split_once(" (vendor ").or_else(|| description.split_once(", queue family "))?.0.trim();
    (!name.is_empty()).then(|| name.chars().take(128).collect())
}

/// The "GPU: NAME (vendor ..." line of a device lost report.
fn gpu_in_report(report: &str) -> Option<String> {
    report.lines().find_map(|l| device_name(l.trim_start().strip_prefix("GPU: ")?))
}

/// Parses `(vendor 0xXXXX` from a GPU device description line.
fn vendor_id_in_text(text: &str) -> Option<u32> {
    let (_, rest) = text.split_once("(vendor ")?;
    let hex = rest.strip_prefix("0x").or_else(|| rest.strip_prefix("0X"))?;
    let digits: String = hex.chars().take_while(|c| c.is_ascii_hexdigit()).collect();
    if digits.is_empty() {
        return None;
    }
    u32::from_str_radix(&digits, 16).ok()
}

fn vendor_id_in_report(report: &str) -> Option<u32> {
    report.lines().find_map(|l| vendor_id_in_text(l.trim_start().strip_prefix("GPU: ")?))
}

/// Maps a PCI vendor ID (preferred) or GPU name string to a coarse vendor bucket (`nvidia`, `amd`, `intel`, `other`, `unknown`).
fn classify_gpu_vendor(vendor_id: Option<u32>, gpu_name: &str) -> &'static str {
    if let Some(id) = vendor_id {
        return match id {
            0x10de => "nvidia",
            0x1002 | 0x1022 => "amd",
            0x8086 => "intel",
            _ => "other",
        };
    }
    let lower = gpu_name.trim().to_ascii_lowercase();
    if lower.is_empty() || lower == "unknown" {
        return "unknown";
    }
    if lower.contains("nvidia") || lower.contains("geforce") || lower.contains("quadro") || lower.contains("rtx ") || lower.contains("gtx ") {
        "nvidia"
    } else if lower.contains("amd")
        || lower.contains("radeon")
        || lower.contains("radv")
        || lower.contains("vangogh")
        || lower.contains("van gogh")
        || lower.contains("custom gpu 0405")
    {
        "amd"
    } else if lower.contains("intel")
        || lower.contains("arc ")
        || lower.contains("uhd graphics")
        || lower.contains("iris")
        || lower.contains("hd graphics")
    {
        "intel"
    } else {
        "other"
    }
}

/// Strips a trailing `git describe` suffix (`-dirty`, `<n>-g<hex>`, `-<n>-g<hex>`) from a pre-release string.
fn strip_git_describe_tail(mut pre: &str) -> &str {
    if let Some(stripped) = pre.strip_suffix("-dirty") {
        pre = stripped;
    } else if pre == "dirty" {
        return "";
    }
    if let Some((before_g, hex)) = pre.rsplit_once("-g") {
        if hex.len() >= 4 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            if !before_g.is_empty() && before_g.bytes().all(|b| b.is_ascii_digit()) {
                return "";
            }
            if let Some((before_n, n)) = before_g.rsplit_once('-') {
                if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) {
                    return before_n;
                }
            }
        }
    }
    pre
}

/// First `digits.digits.digits` (plus optional SemVer pre-release suffix like `-beta.1` or `-1`) in `s`,
/// matching `tools/analyze_reports.py`'s `normalize_version`.
fn extract_semver(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            let mut dots = 0;
            let mut part_len = 0;
            let mut end = i;
            while end < bytes.len() {
                if bytes[end].is_ascii_digit() {
                    part_len += 1;
                    end += 1;
                } else if bytes[end] == b'.' && part_len > 0 && dots < 2 {
                    dots += 1;
                    part_len = 0;
                    end += 1;
                } else {
                    break;
                }
            }
            if dots == 2 && part_len > 0 {
                let core = &s[start..end];
                if end + 1 < bytes.len() && bytes[end] == b'-' && bytes[end + 1].is_ascii_alphanumeric() {
                    let pre_start = end + 1;
                    let mut pre_end = pre_start;
                    while pre_end < bytes.len() {
                        let b = bytes[pre_end];
                        if b.is_ascii_alphanumeric() || b == b'-' || (b == b'.' && pre_end > pre_start && bytes[pre_end - 1] != b'.') {
                            pre_end += 1;
                        } else {
                            break;
                        }
                    }
                    let raw_pre = s[pre_start..pre_end].trim_end_matches(['.', '-']);
                    let pre = strip_git_describe_tail(raw_pre).trim_end_matches(['.', '-']);
                    if !pre.is_empty() {
                        return Some(format!("{core}-{pre}"));
                    }
                }
                return Some(core.to_string());
            }
            i = end.max(i + 1);
        } else {
            i += 1;
        }
    }
    None
}

/// Stable version key for aggregate check-ins matching `tools/analyze_reports.py`'s `Report.version`,
/// so short/pre-log runs, full runs, and fork `FEFW_BUILD_ID` tags all join the same report group.
fn ping_build_id(log_build_id: &str, compile_build_id: Option<&str>, launcher_version: &str) -> String {
    if let Some(v) = extract_semver(log_build_id).or_else(|| compile_build_id.and_then(extract_semver)).or_else(|| extract_semver(launcher_version)) {
        return v;
    }
    let fallback = compile_build_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            let b = log_build_id.trim();
            (!b.is_empty()).then_some(b)
        })
        .or_else(|| {
            let v = launcher_version.trim();
            (!v.is_empty()).then_some(v)
        })
        .unwrap_or("unknown");
    fallback.chars().take(64).collect()
}

/// Civil `(year, month, day)` from days since 1970-01-01 (Howard Hinnant's algorithm).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32)
}

/// Days since 1970-01-01 from civil `(year, month, day)`.
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400) as u64;
    let mp = if m > 2 { m - 3 } else { m + 9 } as u64;
    let doy = (153 * mp + 2) / 5 + u64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

/// UTC calendar day (`YYYY-MM-DD`) and ISO-8601 week (`YYYY-Www`) for a Unix timestamp.
fn utc_day_and_week(unix_secs: u64) -> (String, String) {
    let days = (unix_secs / DAY_SECS) as i64;
    let (y, m, d) = civil_from_days(days);
    (format!("{y:04}-{m:02}-{d:02}"), iso_week_from_days(days))
}

fn iso_week_from_days(days: i64) -> String {
    // 1970-01-01 was Thursday (ISO weekday 3 with Monday = 0).
    let dow = (days + 3).rem_euclid(7);
    let thursday = days + (3 - dow);
    let (iso_y, _, _) = civil_from_days(thursday);
    let jan1 = days_from_civil(iso_y, 1, 1);
    let iso_w = (thursday - jan1) / 7 + 1;
    format!("{iso_y:04}-W{iso_w:02}")
}

fn parse_ymd(s: &str) -> Option<(i64, u32, u32)> {
    let bytes = s.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let y: i64 = s[0..4].parse().ok()?;
    let m: u32 = s[5..7].parse().ok()?;
    let d: u32 = s[8..10].parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let days = days_from_civil(y, m, d);
    (civil_from_days(days) == (y, m, d)).then_some((y, m, d))
}

fn iso_week_from_ymd(s: &str) -> Option<String> {
    let (y, m, d) = parse_ymd(s)?;
    Some(iso_week_from_days(days_from_civil(y, m, d)))
}

/// A log line's time in seconds: "[  12.345678 I t1 name] ...".
fn line_time(line: &str) -> Option<f64> {
    line.strip_prefix('[')?.split_whitespace().next()?.parse().ok()
}

/// "... hitch] hitch: frame 8 took 893.5 ms (t=3.5 s); ..." as (time, milliseconds).
fn parse_stutter(line: &str) -> Option<(f64, f64)> {
    let (_, rest) = line.split_once("hitch] hitch: frame ")?;
    let (_, rest) = rest.split_once(" took ")?;
    let (ms, rest) = rest.split_once(" ms (t=")?;
    let (at, _) = rest.split_once(" s)")?;
    Some((at.parse().ok()?, ms.parse().ok()?))
}

/// Seconds of [from, to] inside the spans, which do not overlap.
fn covered(spans: &[(f64, f64)], from: f64, to: f64) -> f64 {
    spans.iter().map(|&(a, b)| (b.min(to) - a.max(from)).max(0.0)).sum()
}

/// 0 for no values; between the two middle ones for an even number.
fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(f64::total_cmp);
    let n = v.len();
    if n == 0 {
        return 0.0;
    }
    (v[(n - 1) / 2] + v[n / 2]) / 2.0
}

/// `windows`: (end, length, mean fps, 1% low) of the frame summaries; `stutters`: (time, ms); `loads`: when a loading screen was up.
fn play_metrics(windows: &[(f64, f64, f64, f64)], stutters: &[(f64, f64)], mut loads: Vec<(f64, f64)>) -> PlayMetrics {
    for load in &mut loads {
        load.1 = load.1.min(load.0 + MAX_LOAD_S);
    }
    loads.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut merged: Vec<(f64, f64)> = Vec::new();
    for (a, b) in loads {
        match merged.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(b),
            _ => merged.push((a, b)),
        }
    }
    let mut p = PlayMetrics::default();
    let (mut means, mut lows) = (Vec::new(), Vec::new());
    for &(end, len, mean, low) in windows {
        let from = (end - len).max(BOOT_S);
        if end <= from {
            continue;
        }
        let loading = covered(&merged, from, end);
        p.secs += end - from - loading;
        if end - len >= BOOT_S && loading == 0.0 {
            means.push(mean);
            lows.push(low);
        }
    }
    for &(at, ms) in stutters {
        // counted where the time is counted: in play, inside a summary window
        if at < BOOT_S || merged.iter().any(|&(a, b)| at >= a && at <= b) || !windows.iter().any(|w| at > w.0 - w.1 && at <= w.0) {
            continue;
        }
        p.over_100 += u32::from(ms >= 100.0);
        p.over_250 += u32::from(ms >= 250.0);
        p.over_1000 += u32::from(ms >= 1000.0);
    }
    p.windows = means.len();
    p.mean_fps = median(means);
    p.low1_fps = median(lows);
    p
}

fn parse_log_metrics(log: &str) -> LogMetrics {
    let mut m = LogMetrics::default();
    let mut weighted_fps = 0.0;
    let mut weight_s = 0.0;
    let (mut windows, mut stutters, mut loads) = (Vec::new(), Vec::new(), Vec::new());
    let mut loading_since = None;
    let mut now = 0.0;

    for line in log.lines() {
        // a long log is read without its middle: a load that began before the gap says nothing about what follows it
        if line.starts_with("... [skipped ") {
            if let Some(since) = loading_since.take() {
                loads.push((since - LOAD_LEAD_S, now + LOAD_TAIL_S));
            }
        }
        let at = line_time(line);
        now = at.unwrap_or(now);
        // `nvn.replay: loading start (present ...)` and `loading end (...)` (nvn_replay.cpp)
        if line.contains(": loading start (present ") {
            loading_since = loading_since.or(at);
        } else if line.contains(": loading end (present ") {
            if let Some(end) = at {
                loads.push((loading_since.take().unwrap_or(end) - LOAD_LEAD_S, end + LOAD_TAIL_S));
            }
        }
        if let Some(s) = parse_stutter(line) {
            stutters.push(s);
        }
        // Hitch warnings from gauge.cpp: `[  12.345 W t123 hitch] ...`
        if line.contains(" W ") && line.contains("hitch") {
            m.hitch_count = m.hitch_count.saturating_add(1);
        }
        // Summary lines from gauge.cpp:
        // `3600 frames in 60.0 s: mean 60.0 fps, 1% low 52.3 fps, worst 28.4 ms, ...`
        if let Some((span_s, mean, low1, worst)) = parse_hitch_summary(line) {
            m.measured_s += span_s;
            weighted_fps += mean * span_s;
            weight_s += span_s;
            m.low1_fps = Some(m.low1_fps.map_or(low1, |prev| prev.min(low1)));
            m.worst_ms = Some(m.worst_ms.map_or(worst, |prev| prev.max(worst)));
            if let Some(end) = at {
                windows.push((end, span_s, mean, low1));
            }
        }
        // Runtime session stamp (runtime/src/core/build_info.cpp):
        // `runtime: session: <app_build>, ABI <N>; gpu <name>; ...`
        if let Some((_, rest)) = line.split_once("runtime: session:") {
            parse_session_stamp(rest, &mut m);
        } else {
            // Startup line (runtime/src/core/runtime.cpp): `runtime: <app_build> starting (ABI ...)`
            if m.build_id.is_empty() {
                if let Some((_, rest)) = line.split_once("runtime: ") {
                    if let Some((head, _)) = rest.split_once(" starting (ABI ") {
                        let head = head.trim();
                        if !head.is_empty() && head != "nxrt" {
                            m.build_id = head.chars().take(64).collect();
                        }
                    }
                }
            }
            // `gfx: device ready: <name> (vendor 0xXXXX, ...)`: there from the start, the session stamp only after a minute
            if let Some((_, rest)) = line.split_once("gfx: device ready: ") {
                if m.gpu_vendor_id.is_none() {
                    m.gpu_vendor_id = vendor_id_in_text(rest);
                }
                if m.gpu.is_empty() {
                    if let Some(name) = device_name(rest) {
                        m.gpu = name;
                    }
                }
            } else if m.gpu.is_empty() {
                if let Some((_, rest)) = line.split_once("Vulkan device:") {
                    let g = rest.split([',', ';', '|']).next().unwrap_or("").trim();
                    if !g.is_empty() {
                        m.gpu = g.chars().take(128).collect();
                    }
                }
            }
        }
    }
    if let Some(since) = loading_since {
        loads.push((since - LOAD_LEAD_S, f64::INFINITY));
    }
    m.play = play_metrics(&windows, &stutters, loads);

    if weight_s > 0.0 {
        m.mean_fps = Some((weighted_fps / weight_s * 10.0).round() / 10.0);
    }
    m
}

fn parse_session_stamp(rest: &str, m: &mut LogMetrics) {
    let mut parts = rest.split(';');
    if let Some(first) = parts.next() {
        let head = first.split(", ABI").next().unwrap_or(first).trim();
        if m.build_id.is_empty() && !head.is_empty() && !head.starts_with("nxrt (no build") {
            m.build_id = head.chars().take(64).collect();
        }
    }
    for part in parts {
        let p = part.trim();
        if let Some(v) = p.strip_prefix("gpu ").or_else(|| p.strip_prefix("GPU ")) {
            let v = v.trim();
            if !v.is_empty() {
                m.gpu = v.chars().take(128).collect();
            }
        }
    }
}

fn parse_hitch_summary(line: &str) -> Option<(f64, f64, f64, f64)> {
    let (_, after_in) = line.split_once("frames in ")?;
    let (span_str, after_s) = after_in.split_once(" s: mean ")?;
    let (mean_str, after_mean) = after_s.split_once(" fps, 1% low ")?;
    let (low1_str, after_low1) = after_mean.split_once(" fps, worst ")?;
    let (worst_str, _) = after_low1.split_once(" ms")?;
    let span: f64 = span_str.trim().parse().ok()?;
    let mean: f64 = mean_str.trim().parse().ok()?;
    let low1: f64 = low1_str.trim().parse().ok()?;
    let worst: f64 = worst_str.trim().parse().ok()?;
    if span > 0.0 && mean.is_finite() && low1.is_finite() && worst.is_finite() {
        Some((span, mean, low1, worst))
    } else {
        None
    }
}

/// Allowlisted non-path keys from `fefw.ini` matching the actual sections/keys written by the launcher.
fn safe_ini_settings(ini: &Ini) -> BTreeMap<String, String> {
    const ALLOW: &[(&str, &str)] = &[
        ("fefw", "output"),
        ("fefw", "ultrawide"),
        ("fefw", "ultrawide_hud"),
        ("fefw", "fps60"),
        ("fefw", "fps120"),
        ("fefw", "smooth_step"),
        ("fefw", "render"),
        ("fefw", "render_ratio"),
        ("fefw", "quality"),
        ("fefw", "shadow_size"),
        ("fefw", "reflections"),
        ("fefw", "ambient_occlusion"),
        ("fefw", "crowd_detail"),
        ("fefw", "scenery_detail"),
        ("display", "window_mode"),
        ("display", "width"),
        ("display", "height"),
        ("dlss", "upscaler"),
        ("dlss", "frame_gen"),
        ("gfx", "texture_detail"),
        ("gfx", "astc_bc"),
        ("log", "level"),
    ];
    let mut out = BTreeMap::new();
    for &(sec, key) in ALLOW {
        if let Some(val) = ini.get(sec, key) {
            let v = val.trim();
            if !v.is_empty() && v.len() <= 64 {
                out.insert(format!("{sec}.{key}"), v.to_string());
            }
        }
    }
    out
}

fn rate_state_path(config_dir: &Path) -> PathBuf {
    config_dir.join("report_state.json")
}

fn load_rate_state(config_dir: &Path, now: u64) -> RateState {
    let mut st: RateState = fs::read_to_string(rate_state_path(config_dir)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
    st.sent.retain(|e| now.saturating_sub(e.ts) < DAY_SECS);
    st
}

fn allow_by_rate_limit(st: &RateState, trigger: &str, build_id: &str, sig: &str) -> bool {
    let is_perf = matches!(trigger, "hitch" | "low_fps");
    if is_perf {
        !st.sent.iter().any(|e| matches!(e.trigger.as_str(), "hitch" | "low_fps") && e.build_id == build_id)
    } else {
        let crash_count = st.sent.iter().filter(|e| !matches!(e.trigger.as_str(), "hitch" | "low_fps")).count();
        if crash_count >= 3 {
            return false;
        }
        !st.sent.iter().any(|e| e.trigger == trigger && e.build_id == build_id && e.sig == sig)
    }
}

fn save_rate_state(config_dir: &Path, st: &RateState) {
    let Ok(bytes) = serde_json::to_vec_pretty(st) else {
        return;
    };
    let path = rate_state_path(config_dir);
    let tmp = config_dir.join(format!(".report_state.{}.tmp", std::process::id()));
    if fs::write(&tmp, &bytes).is_ok() && crate::update::rename_retry(&tmp, &path).is_err() {
        let _ = fs::remove_file(&tmp);
        let _ = fs::write(&path, &bytes);
    }
}

fn record_sent(config_dir: &Path, now: u64, trigger: &str, build_id: &str, sig: &str) {
    let mut st = load_rate_state(config_dir, now);
    st.sent.push(SentEntry { ts: now, trigger: trigger.to_string(), build_id: build_id.to_string(), sig: sig.to_string() });
    save_rate_state(config_dir, &st);
}

fn record_ping_sent(config_dir: &Path, now: u64, build_id: &str, new_build: bool, day: Option<&str>, week: Option<&str>, clock_skewed: bool) {
    let mut st = load_rate_state(config_dir, now);
    if new_build && !st.ping.seen_builds.iter().any(|b| b == build_id) {
        st.ping.seen_builds.push(build_id.to_string());
        if st.ping.seen_builds.len() > MAX_SEEN_BUILDS {
            let excess = st.ping.seen_builds.len() - MAX_SEEN_BUILDS;
            st.ping.seen_builds.drain(0..excess);
        }
    }
    if let Some(d) = day {
        st.ping.last_day.insert(build_id.to_string(), d.to_string());
        st.ping.last_day.retain(|_, v| v == d);
    }
    if let Some(w) = week {
        st.ping.last_week.insert(build_id.to_string(), w.to_string());
        st.ping.last_week.retain(|_, v| v == w);
    }
    st.ping.clock_skewed = clock_skewed;
    save_rate_state(config_dir, &st);
}

struct Scrubber {
    /// Exact literal replacements, longest first.
    literals: Vec<(String, &'static str)>,
}

impl Scrubber {
    fn from_env(game_dir: &Path, dump_dir: &str, launcher_dir: &Path, ini: &Ini) -> Self {
        let mut s = Self { literals: Vec::new() };
        s.add_path(&game_dir.to_string_lossy(), "<GAME_DIR>");
        if !dump_dir.trim().is_empty() {
            s.add_path(dump_dir.trim(), "<DUMP_DIR>");
        }
        s.add_path(&launcher_dir.to_string_lossy(), "<LAUNCHER_DIR>");
        // Include all configured paths from fefw.ini (e.g. custom save_dir, mods, dump, caches, upscaler DLLs).
        for (sec, key, token) in [
            ("fs", "save_dir", "<SAVE_DIR>"),
            ("fs", "romfs", "<ROMFS_DIR>"),
            ("fs", "exefs", "<EXEFS_DIR>"),
            ("fs", "mods", "<MODS_DIR>"),
            ("aoc", "dir", "<AOC_DIR>"),
            ("nvn", "shader_cache", "<SHADER_CACHE>"),
            ("nvn", "bc7_cache", "<BC7_CACHE>"),
            ("upscale", "fsr_dll", "<UPSCALER_PATH>"),
            ("upscale", "dlss_dll", "<UPSCALER_PATH>"),
            ("upscale", "xess_dll", "<UPSCALER_PATH>"),
            ("dlss", "frame_gen_dll", "<UPSCALER_PATH>"),
        ] {
            if let Some(val) = ini.get(sec, key) {
                s.add_path(&val, token);
            }
        }
        for var in ["HOME", "USERPROFILE"] {
            if let Ok(v) = std::env::var(var) {
                s.add_path(&v, "<HOME>");
            }
        }
        for var in ["COMPUTERNAME", "HOSTNAME"] {
            if let Ok(v) = std::env::var(var) {
                let v = v.trim();
                if v.len() >= 4 {
                    s.literals.push((v.to_string(), "<HOST>"));
                }
            }
        }
        s.literals.sort_by_key(|a| std::cmp::Reverse(a.0.len()));
        s.literals.dedup_by(|a, b| a.0 == b.0);
        s
    }

    fn add_path(&mut self, raw: &str, token: &'static str) {
        let trimmed = raw.trim().trim_matches('"').trim_end_matches(['/', '\\']);
        if trimmed.len() < 4 {
            return;
        }
        let fwd = trimmed.replace('\\', "/");
        let bwd = trimmed.replace('/', "\\");
        self.literals.push((fwd.clone(), token));
        if bwd != fwd {
            self.literals.push((bwd, token));
        }
        if let Some(stripped) = fwd.strip_prefix("Z:").or_else(|| fwd.strip_prefix("z:")) {
            if stripped.starts_with('/') && stripped.len() >= 4 {
                self.literals.push((stripped.to_string(), token));
            }
        } else if fwd.starts_with('/') {
            self.literals.push((format!("Z:{fwd}"), token));
            self.literals.push((format!("z:{fwd}"), token));
            self.literals.push((format!("Z:{}", fwd.replace('/', "\\")), token));
            self.literals.push((format!("z:{}", fwd.replace('/', "\\")), token));
        }
    }

    fn scrub(&self, input: &str) -> String {
        let mut out = input.to_string();
        for (needle, repl) in &self.literals {
            if !needle.is_empty() && out.contains(needle.as_str()) {
                out = out.replace(needle.as_str(), repl);
            }
        }
        out = scrub_user_segments(&out);
        scrub_steam64_ids(&out)
    }
}

/// Replaces usernames following common home-directory prefixes (`/home/<user>`, `/Users/<user>`, `Users\<user>`, `Users/<user>`).
fn scrub_user_segments(input: &str) -> String {
    const PREFIXES: &[&str] = &["/home/", "/Users/", "Users\\", "Users/", "users\\", "users/"];
    let mut out = input.to_string();
    for prefix in PREFIXES {
        let mut next = String::with_capacity(out.len());
        let mut rest = out.as_str();
        while let Some(pos) = rest.find(prefix) {
            let start = pos + prefix.len();
            next.push_str(&rest[..start]);
            let after = &rest[start..];
            let seg_len = after.find(['/', '\\', ' ', '\t', '\r', '\n', '"', '\'', ',', ';', ':', ')', ']']).unwrap_or(after.len());
            let seg = &after[..seg_len];
            if !seg.is_empty() && seg != "<USER>" && seg != "<HOME>" {
                next.push_str("<USER>");
            } else {
                next.push_str(seg);
            }
            rest = &after[seg_len..];
        }
        next.push_str(rest);
        out = next;
    }
    out
}

/// Redacts 17-digit Steam64 IDs (`7656119xxxxxxxxxx`).
fn scrub_steam64_ids(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if i + 17 <= bytes.len()
            && &bytes[i..i + 7] == b"7656119"
            && bytes[i + 7..i + 17].iter().all(|b| b.is_ascii_digit())
            && (i == 0 || !bytes[i - 1].is_ascii_digit())
            && (i + 17 == bytes.len() || !bytes[i + 17].is_ascii_digit())
        {
            out.push_str("<STEAM_ID>");
            i += 17;
        } else {
            let ch = input[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 { TABLE[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[(n & 63) as usize] as char } else { '=' });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrubs_paths_save_dir_usernames_and_steam_ids() {
        let ini = Ini::parse("[fs]\nsave_dir = D:/Alice Backups/FEFW\nmods = Z:/mnt/alice_mods/fefw\n");
        let mut s = Scrubber::from_env(Path::new("/home/alice/Games/fefw"), "", Path::new("/opt/launcher"), &ini);
        s.literals.push(("ALICE-PC".into(), "<HOST>"));
        s.literals.sort_by_key(|a| std::cmp::Reverse(a.0.len()));
        let sample = "save=D:/Alice Backups/FEFW/slot0 mods=/mnt/alice_mods/fefw Loaded Z:\\home\\alice\\Games\\fefw\\fefw.ini on ALICE-PC from C:\\Users\\bob\\dump and /home/charlie/test steam=76561198012345678";
        let clean = s.scrub(sample);
        assert!(!clean.contains("Alice Backups"));
        assert!(!clean.contains("alice_mods"));
        assert!(!clean.contains("alice"));
        assert!(!clean.contains("bob"));
        assert!(!clean.contains("charlie"));
        assert!(!clean.contains("ALICE-PC"));
        assert!(!clean.contains("76561198012345678"));
        assert!(clean.contains("<SAVE_DIR>"));
        assert!(clean.contains("<MODS_DIR>"));
        assert!(clean.contains("<GAME_DIR>"));
        assert!(clean.contains("<USER>"));
        assert!(clean.contains("<HOST>"));
        assert!(clean.contains("<STEAM_ID>"));
    }

    #[test]
    fn parses_real_session_stamp_and_ignores_bc_gpu_line() {
        let log = "\
[  0.100 I t1 gfx] texture compression on this GPU: BC yes, ASTC no\n\
[  1.000 I t1 runtime] runtime: session: fefw 0.3.1 (abc1234), ABI 4; gpu AMD Radeon RX 7800 XT; wine 9.0\n\
[ 60.000 I t2 hitch] 1500 frames in 60.0 s: mean 25.0 fps, 1% low 16.5 fps, worst 80.0 ms, 4 over 2x the median (40.0 ms)\n\
[120.000 I t2 hitch] 1560 frames in 60.0 s: mean 26.0 fps, 1% low 17.0 fps, worst 90.0 ms, 2 over 2x the median (38.5 ms)\n";
        let m = parse_log_metrics(log);
        assert_eq!(m.build_id, "fefw 0.3.1 (abc1234)");
        assert_eq!(m.gpu, "AMD Radeon RX 7800 XT");
        assert_eq!(m.mean_fps, Some(25.5));
        assert_eq!(m.low1_fps, Some(16.5));
        assert_eq!(m.worst_ms, Some(90.0));
    }

    /// A log of `secs` seconds: a summary every 10 s at `fps` (1% low `low`), then `extra`.
    fn log_of(secs: u32, fps: f64, low: f64, extra: &str) -> String {
        let mut log: String = (1..=secs / 10)
            .map(|i| format!("[{}.000 I t2 hitch] hitch: 600 frames in 10.0 s: mean {fps} fps, 1% low {low} fps, worst 40.0 ms, 0 over 2x the median (16.7 ms)\n", i * 10))
            .collect();
        log.push_str(extra);
        log
    }

    fn stutter(at: f64, ms: f64) -> String {
        format!("[{:.3} W t2 hitch] hitch: frame 8 took {ms:.1} ms (t={at:.1} s); nothing tracked changed in it\n", at + 0.2)
    }

    fn trigger(log: &str) -> Option<&'static str> {
        detect_trigger(Exit::Known(Some(0)), &[], &parse_log_metrics(log))
    }

    #[test]
    fn stutters_at_boot_and_in_loading_screens_do_not_make_a_report() {
        let boot: String = (1..=40).map(|i| stutter(f64::from(i) * 2.0, 900.0)).collect();
        assert_eq!(trigger(&log_of(600, 60.0, 55.0, &boot)), None);

        let loads: String = (0..6)
            .map(|i| {
                let t = 150.0 + f64::from(i) * 60.0;
                format!("[{t:.3} I t1 nvn-render] nvn.replay: loading start (present 1, 1 draws)\n{}{}[{:.3} I t1 nvn-render] nvn.replay: loading end (present 9, 40 draws)\n",
                        stutter(t - 1.0, 1500.0), stutter(t + 4.0, 1500.0), t + 8.0)
            })
            .collect();
        assert_eq!(trigger(&log_of(600, 60.0, 55.0, &loads)), None);
        // the same stutters with no loading screen around them
        let bare: String = (0..6).map(|i| stutter(150.0 + f64::from(i) * 60.0, 1500.0)).collect();
        assert_eq!(trigger(&log_of(600, 60.0, 55.0, &bare)), Some("hitch"));
    }

    #[test]
    fn stutters_in_play_count_by_size_and_rate() {
        let many = |n: u32, ms: f64| -> String { (0..n).map(|i| stutter(100.0 + f64::from(i) * 20.0, ms)).collect() };
        assert_eq!(trigger(&log_of(480, 60.0, 55.0, &many(5, 120.0))), Some("hitch"), "5 of 100 ms in 6.5 minutes");
        assert_eq!(trigger(&log_of(480, 60.0, 55.0, &many(4, 120.0))), None);
        assert_eq!(trigger(&log_of(600, 60.0, 55.0, &many(5, 120.0))), None, "5 of 100 ms in 8.5 minutes");
        assert_eq!(trigger(&log_of(3600, 60.0, 55.0, &many(20, 120.0))), None, "20 of 100 ms in an hour");
        assert_eq!(trigger(&log_of(600, 60.0, 55.0, &many(3, 300.0))), Some("hitch"));
        assert_eq!(trigger(&log_of(600, 60.0, 55.0, &many(2, 1200.0))), None);
        assert_eq!(trigger(&log_of(600, 60.0, 55.0, &many(3, 1200.0))), Some("hitch"));
        assert_eq!(trigger(&log_of(200, 60.0, 55.0, &many(5, 400.0))), None, "too little play to judge");
        let after_end: String = (0..9).map(|i| stutter(601.0 + f64::from(i), 400.0)).collect();
        assert_eq!(trigger(&log_of(600, 60.0, 55.0, &after_end)), None, "outside any summary window");
    }

    #[test]
    fn a_low_frame_rate_counts_when_it_lasts() {
        assert_eq!(trigger(&log_of(600, 25.0, 22.0, "")), Some("low_fps"));
        assert_eq!(trigger(&log_of(600, 30.0, 12.0, "")), Some("low_fps"));
        assert_eq!(trigger(&log_of(600, 30.0, 27.0, "")), None);
        assert_eq!(trigger(&log_of(190, 20.0, 10.0, "")), None, "ten windows after boot");
        // half the windows at 20 fps, half at 30: the middle is 25
        let half = log_of(210, 30.0, 22.0, "").replacen("mean 30 fps", "mean 20 fps", 15);
        assert_eq!(parse_log_metrics(&half).play.windows, 12);
        assert_eq!(parse_log_metrics(&half).play.mean_fps, 25.0);
        assert_eq!(trigger(&half), Some("low_fps"));
        // a few bad windows among many good ones
        let mut log = log_of(600, 60.0, 55.0, "");
        log = log.replacen("1% low 55 fps", "1% low 3 fps", 20);
        assert_eq!(trigger(&log), None);
    }

    #[test]
    fn a_load_cut_off_by_the_skipped_middle_does_not_swallow_the_rest() {
        let head = "[ 95.000 I t1 nvn-render] nvn.replay: loading start (present 1, 1 draws)\n... [skipped 9000000 bytes] ...\n";
        let tail: String = (0..5).map(|i| stutter(200.0 + f64::from(i) * 20.0, 400.0)).collect();
        assert_eq!(trigger(&format!("{head}{}", log_of(600, 60.0, 55.0, &tail))), Some("hitch"));
    }

    #[test]
    fn a_load_that_never_ends_hides_a_minute_not_the_run() {
        let start = "[ 95.000 I t1 nvn-render] nvn.replay: loading start (present 1, 1 draws)\n";
        let late: String = (0..5).map(|i| stutter(300.0 + f64::from(i) * 20.0, 400.0)).collect();
        assert_eq!(trigger(&format!("{start}{}", log_of(600, 60.0, 55.0, &late))), Some("hitch"));
        let early: String = (0..5).map(|i| stutter(100.0 + f64::from(i) * 20.0, 400.0)).collect();
        assert_eq!(trigger(&format!("{start}{}", log_of(600, 60.0, 55.0, &early))), None);
    }

    #[test]
    fn names_the_gpu_from_the_log_or_a_crash_report() {
        let log = "[ 0.281 I t1 -] gfx: device ready: AMD Radeon RX 7900 XTX (vendor 0x1002, device 0x744c, Vulkan 1.4.359), queue family 0\n";
        assert_eq!(parse_log_metrics(log).gpu, "AMD Radeon RX 7900 XTX");
        let old = "[ 0.592 I t1 -] gfx: device ready: NVIDIA GeForce RTX 3050, queue family 0, validation off, window surface\n";
        assert_eq!(parse_log_metrics(old).gpu, "NVIDIA GeForce RTX 3050");
        let report = "GPU DEVICE LOST (reason: VK_ERROR_DEVICE_LOST)\n  GPU: NVIDIA GeForce RTX 4070 Ti (vendor 0x10de, device 0x2782, discrete)\n";
        assert_eq!(gpu_in_report(report).as_deref(), Some("NVIDIA GeForce RTX 4070 Ti"));
        assert_eq!(gpu_in_report("HOST EXCEPTION 0xC0000005\n"), None);
    }

    #[test]
    fn names_the_causes_it_can_tell() {
        assert_eq!(known_cause(Some(5), Some("GPU DEVICE LOST (reason: x)\n"), "windows", false).as_deref(), Some("GPU device lost"));
        let host = "HOST EXCEPTION 0xE0000003 (GUEST BREAK (svcBreak)) at host address 0x7fff2c15cf19 on thread main (tid 30488)\n  in x.dll\n";
        assert_eq!(known_cause(Some(4), Some(host), "windows", false).as_deref(), Some("host exception 0xE0000003 (GUEST BREAK (svcBreak))"));
        assert_eq!(known_cause(Some(-1073741515), None, "windows", true).as_deref(), Some("a DLL was not found (0xC0000135)"));
        assert_eq!(known_cause(Some(53), None, "linux", true).as_deref(), Some("a DLL was not found (0xC0000135)"));
        assert_eq!(known_cause(Some(53), None, "linux", false), None);
        assert_eq!(known_cause(Some(53), None, "windows", true), None);
        // A stale fefw.log from an earlier run must not mask a pre-startup exit 53.
        let stale = [ReportFile { name: "fefw.log".into(), fresh: false }];
        let fresh = [ReportFile { name: "fefw.log".into(), fresh: true }];
        assert_eq!(known_cause(Some(53), None, "linux", !has_fresh_log(&stale, "old log\n")).as_deref(), Some("a DLL was not found (0xC0000135)"));
        assert_eq!(known_cause(Some(53), None, "linux", !has_fresh_log(&fresh, "this run\n")), None);
        assert_eq!(known_cause(Some(53), None, "linux", !has_fresh_log(&fresh, "")).as_deref(), Some("a DLL was not found (0xC0000135)"));
        assert_eq!(known_cause(Some(-805306369), None, "windows", false).as_deref(), Some("ended while not responding (0xCFFFFFFF)"));
        assert_eq!(known_cause(Some(1), None, "windows", false), None);
        assert_eq!(known_cause(None, None, "windows", false), None);
    }

    #[test]
    fn extracts_actual_launcher_ini_keys_and_skips_paths() {
        let ini = Ini::parse("[fefw]\nfps60 = 1\nfps120 = 0\noutput = 1080p\n[dlss]\nupscaler = fsr\nframe_gen = 1\n[fs]\nsave_dir = D:/Secret\n");
        let s = safe_ini_settings(&ini);
        assert_eq!(s.get("fefw.fps60").map(String::as_str), Some("1"));
        assert_eq!(s.get("fefw.fps120").map(String::as_str), Some("0"));
        assert_eq!(s.get("dlss.upscaler").map(String::as_str), Some("fsr"));
        assert_eq!(s.get("dlss.frame_gen").map(String::as_str), Some("1"));
        assert!(!s.contains_key("fs.save_dir"));
    }

    #[test]
    fn rechecks_saved_opt_out_on_disk() {
        let dir = std::env::temp_dir().join(format!("fefw-report-pref-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        assert!(!is_enabled_on_disk(&dir));
        fs::write(dir.join("launcher.json"), r#"{"send_reports": true}"#).unwrap();
        assert!(is_enabled_on_disk(&dir));
        fs::write(dir.join("launcher.json"), r#"{"send_reports": false}"#).unwrap();
        assert!(!is_enabled_on_disk(&dir));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn base64_encodes_ascii_and_utf8() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"{\"ok\":true}"), "eyJvayI6dHJ1ZX0=");
    }

    #[test]
    fn slices_long_log_keeping_head_and_tail() {
        let log = format!("{}{}", "A".repeat(100), "B".repeat(100));
        let sliced = slice_log(&log, 20, 20);
        assert!(sliced.starts_with(&"A".repeat(20)));
        assert!(sliced.ends_with(&"B".repeat(20)));
        assert!(sliced.contains("trimmed 160 bytes"));
    }

    #[test]
    fn external_runs_only_report_fresh_issues_and_skip_unknown_exit_code() {
        let root = std::env::temp_dir().join(format!("fefw-report-ext-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let cfg_dir = root.join("cfg");
        let game_dir = root.join("game");
        fs::create_dir_all(&cfg_dir).unwrap();
        fs::create_dir_all(&game_dir).unwrap();
        fs::write(cfg_dir.join("launcher.json"), r#"{"send_reports": true}"#).unwrap();

        let opts =
            Options { config_dir: Some(cfg_dir.clone()), dump_dir: String::new(), launcher_dir: root.clone(), launcher_version: "0.5.2".into() };

        // Normal run with fresh healthy log: unknown exit code must NOT trigger an exit_code report,
        // while the daily/per-update anonymous check-in still prepares (and does not write fefw_last_report.json).
        fs::write(game_dir.join("fefw.log"), log_of(300, 60.0, 55.0, "")).unwrap();
        let fresh_log = [ReportFile { name: "fefw.log".into(), fresh: true }];
        let healthy = prepare_exit_external(&opts, &game_dir, &fresh_log, None);
        assert!(healthy.report.is_none());
        assert!(healthy.ping.is_some());
        assert!(!game_dir.join("fefw_last_report.json").exists());

        // Stale low-FPS log (not fresh): must trigger neither a report nor a check-in.
        fs::write(game_dir.join("fefw.log"), log_of(600, 20.0, 14.0, "")).unwrap();
        let stale_log = [ReportFile { name: "fefw.log".into(), fresh: false }];
        let stale = prepare_exit_external(&opts, &game_dir, &stale_log, None);
        assert!(stale.is_empty());

        // Fresh low-FPS log: triggers low_fps with exit_code: null.
        let low = prepare_exit_external(&opts, &game_dir, &fresh_log, None).report.expect("fresh low_fps should prepare");
        assert_eq!(low.trigger(), "low_fps");
        let saved: serde_json::Value = serde_json::from_slice(&fs::read(game_dir.join("fefw_last_report.json")).unwrap()).unwrap();
        assert_eq!(saved["trigger"], "low_fps");
        assert!(saved["exit_code"].is_null());

        // Fresh crash file with stale fefw.log: triggers crash, omits the unrelated stale log, and extracts AMD vendor from the crash file.
        fs::write(game_dir.join("fefw_crash.txt"), "GPU DEVICE LOST (reason: VK_ERROR_DEVICE_LOST)\n  GPU: AMD Custom GPU 0405 (vendor 0x1002)\n")
            .unwrap();
        let crash_files = [ReportFile { name: "fefw_crash.txt".into(), fresh: true }, ReportFile { name: "fefw.log".into(), fresh: false }];
        let crash_exit = prepare_exit_external(&opts, &game_dir, &crash_files, None);
        let crash = crash_exit.report.expect("fresh crash should prepare");
        assert_eq!(crash.trigger(), "crash");
        assert_eq!(crash_exit.ping.expect("ping").gpu_vendor, "amd");
        let saved: serde_json::Value = serde_json::from_slice(&fs::read(game_dir.join("fefw_last_report.json")).unwrap()).unwrap();
        assert_eq!(saved["trigger"], "crash");
        assert_eq!(saved["gpu"], "AMD Custom GPU 0405");
        assert_eq!(saved["crash_cause"], "GPU device lost");
        assert_eq!(saved["log"], "");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn stopped_run_skips_exit_code_report_but_keeps_freeze_and_ping() {
        let root = std::env::temp_dir().join(format!("fefw_report_stopped_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let cfg_dir = root.join("cfg");
        let game_dir = root.join("game");
        fs::create_dir_all(&cfg_dir).unwrap();
        fs::create_dir_all(&game_dir).unwrap();
        fs::write(cfg_dir.join("launcher.json"), r#"{"send_reports": true}"#).unwrap();
        fs::write(game_dir.join("fefw.log"), log_of(300, 60.0, 55.0, "")).unwrap();

        let opts =
            Options { config_dir: Some(cfg_dir.clone()), dump_dir: String::new(), launcher_dir: root.clone(), launcher_version: "0.6.1".into() };
        let fresh_log = [ReportFile { name: "fefw.log".into(), fresh: true }];

        // Stopped by user with signal (None) or non-zero exit code: no exit_code crash report, ping still prepares.
        let sig_stop = prepare_exit(&opts, &game_dir, None, true, &fresh_log, None);
        assert!(sig_stop.report.is_none());
        assert!(sig_stop.ping.is_some());
        let nonzero_stop = prepare_exit(&opts, &game_dir, Some(1), true, &fresh_log, None);
        assert!(nonzero_stop.report.is_none());

        // Same exit code WITHOUT user stop still triggers exit_code.
        let unrequested = prepare_exit(&opts, &game_dir, Some(1), false, &fresh_log, None);
        assert_eq!(unrequested.report.expect("unrequested non-zero should report").trigger(), "exit_code");

        // Stopped by user AFTER a freeze file was written: freeze report still prepares with the observed exit code.
        fs::write(game_dir.join("fefw_freeze.txt"), "FREEZE WATCHDOG\n").unwrap();
        let freeze_files = [ReportFile { name: "fefw_freeze.txt".into(), fresh: true }, ReportFile { name: "fefw.log".into(), fresh: true }];
        let freeze_stop = prepare_exit(&opts, &game_dir, Some(1), true, &freeze_files, None);
        assert_eq!(freeze_stop.report.expect("fresh freeze should still report").trigger(), "freeze");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn utc_day_and_iso_week_handle_year_boundaries() {
        let ts = |y, m, d| (days_from_civil(y, m, d) as u64) * DAY_SECS + 12 * 3600;
        assert_eq!(utc_day_and_week(ts(1970, 1, 1)), ("1970-01-01".into(), "1970-W01".into()));
        assert_eq!(utc_day_and_week(ts(2020, 12, 31)), ("2020-12-31".into(), "2020-W53".into()));
        assert_eq!(utc_day_and_week(ts(2021, 1, 1)), ("2021-01-01".into(), "2020-W53".into()));
        assert_eq!(utc_day_and_week(ts(2021, 1, 4)), ("2021-01-04".into(), "2021-W01".into()));
        assert_eq!(utc_day_and_week(ts(2024, 12, 30)), ("2024-12-30".into(), "2025-W01".into()));
        assert_eq!(utc_day_and_week(ts(2026, 11, 30)), ("2026-11-30".into(), "2026-W49".into()));
    }

    #[test]
    fn classifies_gpu_vendors_and_parses_startup_build_id() {
        let log = "\
[  0.001 I t1 -] runtime: fefw 0.6.0 (v0.5.3-42-gabcdef0) starting (ABI recomp/include/nxrecomp/ctx.h, ABI version 4)\n\
[  0.281 I t1 -] gfx: device ready: NVIDIA GeForce RTX 4070 (vendor 0x10de, device 0x2786, Vulkan 1.4.303)\n";
        let m = parse_log_metrics(log);
        assert_eq!(m.build_id, "fefw 0.6.0 (v0.5.3-42-gabcdef0)");
        assert_eq!(m.gpu, "NVIDIA GeForce RTX 4070");
        assert_eq!(m.gpu_vendor_id, Some(0x10de));
        assert_eq!(classify_gpu_vendor(m.gpu_vendor_id, &m.gpu), "nvidia");

        assert_eq!(classify_gpu_vendor(Some(0x1002), "Anything"), "amd");
        assert_eq!(classify_gpu_vendor(Some(0x1022), "Anything"), "amd");
        assert_eq!(classify_gpu_vendor(Some(0x8086), "Anything"), "intel");
        assert_eq!(classify_gpu_vendor(Some(0x106b), "Apple M3"), "other");
        assert_eq!(classify_gpu_vendor(None, "AMD Custom GPU 0405"), "amd");
        assert_eq!(classify_gpu_vendor(None, "Intel(R) Arc(TM) B580"), "intel");
        assert_eq!(classify_gpu_vendor(None, "NVIDIA GeForce RTX 3050"), "nvidia");
        assert_eq!(classify_gpu_vendor(None, "llvmpipe"), "other");
        assert_eq!(classify_gpu_vendor(None, ""), "unknown");
        assert_eq!(classify_gpu_vendor(None, "unknown"), "unknown");

        assert_eq!(ping_build_id("fefw 0.6.0 (v0.5.3-42-gabcdef0)", None, "0.6.0"), "0.6.0");
        assert_eq!(ping_build_id("", None, "0.6.0"), "0.6.0");
        assert_eq!(ping_build_id("fefw 0.6.1 (v0.6.1)", None, "0.6.0"), "0.6.1");
        assert_eq!(ping_build_id("fefw 0.6.1-beta.1 (v0.6.0-12-gabcdef0)", None, "0.6.1-beta.1"), "0.6.1-beta.1");
        assert_eq!(ping_build_id("fefw 0.6.1-1 (v0.6.0-12-gabcdef0)", None, "0.6.1-1"), "0.6.1-1");
        assert_eq!(ping_build_id("", None, "0.6.1-1.2"), "0.6.1-1.2");
        assert_eq!(ping_build_id("v0.6.1-1-3-gabcdef0-dirty", None, "dev"), "0.6.1-1");
        assert_eq!(ping_build_id("", None, "0.6.1-rc.2"), "0.6.1-rc.2");
        assert_eq!(ping_build_id("v0.6.1-beta.1-3-gabcdef0-dirty", None, "dev"), "0.6.1-beta.1");
        assert_eq!(ping_build_id("v0.6.0-42-gabcdef0", None, "dev"), "0.6.0");
        assert_eq!(ping_build_id("v0.6.0-42-gabcdef0-dirty", None, "dev"), "0.6.0");
        assert_eq!(ping_build_id("v0.6.0-dirty", None, "dev"), "0.6.0");
        assert_eq!(ping_build_id("fefw 0.6.0 (fork-abc1234)", Some("fork-abc1234"), "0.6.0"), "0.6.0");
        assert_eq!(ping_build_id("", Some("fork-abc1234"), "0.6.0"), "0.6.0");
        assert_eq!(ping_build_id("", Some("fork-abc1234"), "dev"), "fork-abc1234");
    }

    #[test]
    fn ping_flags_deduplicate_per_build_day_and_week_and_across_retries() {
        let root = std::env::temp_dir().join(format!("fefw-report-ping-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let cfg_dir = root.join("cfg");
        let game_dir = root.join("game");
        fs::create_dir_all(&cfg_dir).unwrap();
        fs::create_dir_all(&game_dir).unwrap();
        fs::write(cfg_dir.join("launcher.json"), r#"{"send_reports": true}"#).unwrap();
        // Legacy report_state.json without a "ping" field must still deserialize cleanly.
        fs::write(cfg_dir.join("report_state.json"), r#"{"sent":[]}"#).unwrap();

        let opts =
            Options { config_dir: Some(cfg_dir.clone()), dump_dir: String::new(), launcher_dir: root.clone(), launcher_version: "0.6.0".into() };
        let log_v1 = "\
[  0.001 I t1 -] runtime: fefw 0.6.0 (v0.6.0) starting (ABI x)\n\
[  0.200 I t1 -] gfx: device ready: NVIDIA GeForce RTX 4070 (vendor 0x10de, device 0x2786)\n";
        fs::write(game_dir.join("fefw.log"), log_v1).unwrap();
        let files = [ReportFile { name: "fefw.log".into(), fresh: true }];

        let send_capture = |p: PreparedPing, at: u64, health_day: Option<&str>, server_day: Option<&str>| -> Option<serde_json::Value> {
            let _guard = UploadGuard::acquire(&p.config_dir);
            let mut captured = None;
            let health = health_day.map(str::to_string);
            let reply = server_day.map(str::to_string);
            let sent = send_ping_locked_at(
                p,
                at,
                |_| health,
                |_, body| {
                    captured = serde_json::from_slice(body).ok();
                    Some(reply)
                },
            );
            assert_eq!(sent, captured.is_some());
            captured
        };

        let mon = (days_from_civil(2026, 11, 30) as u64) * DAY_SECS + 3600; // 2026-11-30, 2026-W49
        let tue = mon + DAY_SECS; // 2026-12-01, 2026-W49
        let wed = tue + DAY_SECS; // 2026-12-02, 2026-W49
        let next_mon = mon + 7 * DAY_SECS; // 2026-12-07, 2026-W50

        // Simulate two rapid startup crashes preparing before either finishes uploading:
        // only the first send_ping_locked_at must actually POST; the second must skip after re-reading state.
        let p1 = prepare_exit_at(&opts, &game_dir, Exit::Known(Some(1)), &files, None, mon).ping.expect("first ping");
        let p1_retry = prepare_exit_at(&opts, &game_dir, Exit::Known(Some(1)), &files, None, mon + 5).ping.expect("overlapping retry ping");
        let v1 = send_capture(p1, mon + 1, None, Some("2026-11-30")).expect("first ping sends");
        assert_eq!(v1["build_id"], "0.6.0");
        assert_eq!(v1["gpu_vendor"], "nvidia");
        assert_eq!(v1["day"], "2026-11-30");
        assert_eq!(v1["new_build"], true);
        assert_eq!(v1["new_day"], true);
        assert_eq!(v1["new_week"], true);
        assert!(send_capture(p1_retry, mon + 6, None, Some("2026-11-30")).is_none(), "overlapping retry must not double-count");

        // Second run on 0.6.0 later on Monday: no ping prepared at all.
        assert!(prepare_exit_at(&opts, &game_dir, Exit::Known(Some(0)), &files, None, mon + 600).ping.is_none());

        // Update to 0.6.1 on Monday, plus an overlapping Tuesday ping prepared before Monday finishes uploading:
        // Monday counts new_build + new_day + new_week; Tuesday re-checks under the lock and sends only new_day=true.
        let log_v2 = "\
[  0.001 I t1 -] runtime: fefw 0.6.1 (v0.6.1) starting (ABI x)\n\
[  0.200 I t1 -] gfx: device ready: NVIDIA GeForce RTX 4070 (vendor 0x10de, device 0x2786)\n";
        fs::write(game_dir.join("fefw.log"), log_v2).unwrap();
        let p2 = prepare_exit_at(&opts, &game_dir, Exit::Known(Some(0)), &files, None, mon + 1200).ping.expect("new build ping");
        let p3_overlap = prepare_exit_at(&opts, &game_dir, Exit::Known(Some(0)), &files, None, tue).ping.expect("overlapping next day ping");
        let v2 = send_capture(p2, mon + 1201, None, Some("2026-11-30")).expect("new build sends");
        assert_eq!(v2["build_id"], "0.6.1");
        assert_eq!(v2["day"], "2026-11-30");
        assert_eq!(v2["new_build"], true);
        assert_eq!(v2["new_day"], true);
        assert_eq!(v2["new_week"], true);

        // Prepared just before midnight on Tuesday, sent after UTC midnight into Wednesday:
        // send_ping_locked_at uses send time (Wednesday) and persists the Worker-agreed day so Wednesday is not double-counted.
        let v3 = send_capture(p3_overlap, wed, None, Some("2026-12-02")).expect("cross-midnight send uses send-time day");
        assert_eq!(v3["day"], "2026-12-02");
        assert_eq!(v3["new_build"], false);
        assert_eq!(v3["new_day"], true);
        assert_eq!(v3["new_week"], false);
        assert!(prepare_exit_at(&opts, &game_dir, Exit::Known(Some(0)), &files, None, wed + 60).ping.is_none());

        // Slow clock (2020-01-01 locally, Worker clamps to 2026-12-04): repeat runs on 2026-12-04 consult /health
        // and skip without double-counting; fixing the clock back to 2026-12-04 clears clock_skewed.
        let slow_clock = (days_from_civil(2020, 1, 1) as u64) * DAY_SECS + 3600;
        let p_slow = prepare_exit_at(&opts, &game_dir, Exit::Known(Some(0)), &files, None, slow_clock).ping.expect("slow clock ping");
        let v_slow = send_capture(p_slow, slow_clock, None, Some("2026-12-04")).expect("slow clock ping sends");
        assert_eq!(v_slow["day"], "2020-01-01");
        let p_slow_repeat = prepare_exit_at(&opts, &game_dir, Exit::Known(Some(0)), &files, None, slow_clock + 300).ping.expect("checks /health");
        assert!(send_capture(p_slow_repeat, slow_clock + 300, Some("2026-12-04"), Some("2026-12-04")).is_none());
        let fixed_fri = (days_from_civil(2026, 12, 4) as u64) * DAY_SECS + 7200;
        let p_fixed_same_day = prepare_exit_at(&opts, &game_dir, Exit::Known(Some(0)), &files, None, fixed_fri).ping.expect("verifies fixed clock");
        assert!(send_capture(p_fixed_same_day, fixed_fri, Some("2026-12-04"), Some("2026-12-04")).is_none());
        assert!(prepare_exit_at(&opts, &game_dir, Exit::Known(Some(0)), &files, None, fixed_fri + 60).ping.is_none());

        // Next Monday (new ISO week) on 0.6.1: new_day and new_week are true, new_build stays false.
        let p4 = prepare_exit_at(&opts, &game_dir, Exit::Known(Some(0)), &files, None, next_mon).ping.expect("next week ping");
        let p4_optout = prepare_exit_at(&opts, &game_dir, Exit::Known(Some(0)), &files, None, next_mon + 10).ping.expect("prepared before opt-out");
        let v4 = send_capture(p4, next_mon, None, Some("2026-12-07")).expect("next week sends");
        assert_eq!(v4["day"], "2026-12-07");
        assert_eq!(v4["new_build"], false);
        assert_eq!(v4["new_day"], true);
        assert_eq!(v4["new_week"], true);

        // Opting out stops both new prepares and any already-prepared ping before upload.
        fs::write(cfg_dir.join("launcher.json"), r#"{"send_reports": false}"#).unwrap();
        assert!(send_capture(p4_optout, next_mon + 15, None, Some("2026-12-07")).is_none());
        assert!(prepare_exit_at(&opts, &game_dir, Exit::Known(Some(0)), &files, None, next_mon + DAY_SECS).is_empty());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn fast_clock_clamped_date_does_not_suppress_real_future_day() {
        let root = std::env::temp_dir().join(format!("fefw-report-fastclock-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let cfg_dir = root.join("cfg");
        let game_dir = root.join("game");
        fs::create_dir_all(&cfg_dir).unwrap();
        fs::create_dir_all(&game_dir).unwrap();
        fs::write(cfg_dir.join("launcher.json"), r#"{"send_reports": true}"#).unwrap();

        let opts =
            Options { config_dir: Some(cfg_dir.clone()), dump_dir: String::new(), launcher_dir: root.clone(), launcher_version: "0.6.1".into() };
        fs::write(game_dir.join("fefw.log"), "[  0.001 I t1 -] runtime: fefw 0.6.1 (v0.6.1) starting (ABI x)\n").unwrap();
        let files = [ReportFile { name: "fefw.log".into(), fresh: true }];

        let send_capture = |p: PreparedPing, at: u64, health_day: Option<&str>, server_day: Option<&str>| -> Option<serde_json::Value> {
            let _guard = UploadGuard::acquire(&p.config_dir);
            let mut captured = None;
            let health = health_day.map(str::to_string);
            let reply = server_day.map(str::to_string);
            let sent = send_ping_locked_at(
                p,
                at,
                |_| health,
                |_, body| {
                    captured = serde_json::from_slice(body).ok();
                    Some(reply)
                },
            );
            assert_eq!(sent, captured.is_some());
            captured
        };

        let dec7 = (days_from_civil(2026, 12, 7) as u64) * DAY_SECS + 3600; // 2026-12-07, 2026-W50

        // Run 1: Real date is Dec 4 (2026-W49), PC clock is fast at Dec 7 (2026-W50).
        // Worker clamps to Dec 4; client must record ONLY Dec 4 / 2026-W49 and mark clock_skewed.
        let p1 = prepare_exit_at(&opts, &game_dir, Exit::Known(Some(0)), &files, None, dec7).ping.expect("initial fast-clock ping");
        let v1 = send_capture(p1, dec7, None, Some("2026-12-04")).expect("initial ping sends");
        assert_eq!(v1["day"], "2026-12-07");
        assert_eq!(v1["new_build"], true);
        assert_eq!(v1["new_day"], true);
        assert_eq!(v1["new_week"], true);

        // Run 2 (5 min later on real Dec 4, clock still fast at Dec 7): /health returns Dec 4 -> skipped, no double-count.
        let p2 = prepare_exit_at(&opts, &game_dir, Exit::Known(Some(0)), &files, None, dec7 + 300).ping.expect("checks /health");
        assert!(send_capture(p2, dec7 + 300, Some("2026-12-04"), Some("2026-12-04")).is_none());

        // Run 3: Clock fixed on Dec 4, player skips Dec 5-6 and next plays on REAL Dec 7 (2026-W50).
        // Rejected Dec 7 from Run 1 must NOT suppress real Dec 7 or 2026-W50!
        let p3 = prepare_exit_at(&opts, &game_dir, Exit::Known(Some(0)), &files, None, dec7 + 7200).ping.expect("real Dec 7 ping");
        let v3 = send_capture(p3, dec7 + 7200, Some("2026-12-07"), Some("2026-12-07")).expect("real Dec 7 must send");
        assert_eq!(v3["day"], "2026-12-07");
        assert_eq!(v3["new_build"], false);
        assert_eq!(v3["new_day"], true);
        assert_eq!(v3["new_week"], true);

        // clock_skewed is now cleared because local_day == agreed_day ("2026-12-07"), so repeat run on Dec 7 skips locally.
        assert!(prepare_exit_at(&opts, &game_dir, Exit::Known(Some(0)), &files, None, dec7 + 7500).ping.is_none());

        let _ = fs::remove_dir_all(&root);
    }
}
