// SPDX-License-Identifier: GPL-3.0-or-later
//! Checks the player's own decrypted dump. Read-only: nothing here writes to the dump.
//!
//! Accepted layouts: a folder with `exefs/` and `romfs/` (one title version, e.g. the update), or a dump root with `base/` and
//! `updates/<version>/`, each holding `exefs/` and `romfs/`. The newest complete candidate whose `main` is a supported build is used.
//! Add-on content (DLC) the player dumped sits in `dlc/<16-hex-digit title id>/romfs` (or `dlc/<id>/<n>/romfs`) of that folder. The
//! runtime is pointed at that `dlc/` folder ([aoc] dir) and serves only what is there.

use serde::Serialize;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

pub const EXEFS_FILES: [&str; 6] = ["main", "sdk", "subsdk0", "subsdk1", "subsdk2", "rtld"];

#[derive(Serialize, Clone)]
pub struct Check {
    pub label: String,
    pub ok: bool,
}

#[derive(Serialize, Clone)]
pub struct Candidate {
    /// "folder", "base" or "update"
    pub kind: String,
    pub version: String,
    pub path: String,
    pub exefs: String,
    pub romfs: String,
    pub ok: bool,
    pub checks: Vec<Check>,
}

#[derive(Serialize, Clone)]
pub struct DumpReport {
    pub path: String,
    pub exists: bool,
    pub errors: Vec<String>,
    pub candidates: Vec<Candidate>,
    pub chosen: Option<Candidate>,
    /// the folder's `dlc/`, when it holds at least one add-on
    pub dlc_dir: Option<String>,
    /// title ids of the add-ons found there (upper-case hex), sorted
    pub dlc: Vec<String>,
}

pub fn fwd(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

/// A path as fefw.exe sees it. On Windows that is the path itself. On Linux fefw.exe runs under Wine/Proton, where the host's `/`
/// is drive Z: (every Wine and Proton prefix maps it), so an absolute path becomes `Z:/...`; a relative one stays as it is.
pub fn game_path(p: &Path) -> String {
    let s = fwd(p);
    if cfg!(windows) || !s.starts_with('/') {
        s
    } else {
        format!("Z:{s}")
    }
}

/// The parts of a path written with `/` (a value from fefw.ini or a stamp, or a host path), for comparing places: `.` and empty
/// parts dropped, `..` applied, and on Windows in lower case (its file systems ignore case). On Linux Wine's `Z:` drive is the host's
/// `/`. The first part is `/` for a rooted path; `\\server\share` keeps its `//`.
fn parts(s: &str) -> Vec<String> {
    let raw = spelled_parts(s);
    if cfg!(windows) {
        raw.into_iter().map(|p| p.to_lowercase()).collect()
    } else {
        raw
    }
}

/// `parts` with the case as written.
fn spelled_parts(s: &str) -> Vec<String> {
    let mut s = s.trim().replace('\\', "/");
    if !cfg!(windows) && (s.starts_with("Z:/") || s.starts_with("z:/")) {
        s.replace_range(..2, "");
    }
    let mut out: Vec<String> = Vec::new();
    if s.starts_with("//") {
        out.push("//".into());
    } else if s.starts_with('/') {
        out.push("/".into());
    }
    for part in s.split('/') {
        match part {
            "" | "." => {}
            ".." if out.last().is_some_and(|l| l != ".." && l != "/" && l != "//" && !l.ends_with(':')) => {
                out.pop();
            }
            _ => out.push(part.to_string()),
        }
    }
    out
}

/// Whether a value names a place on its own: rooted (`/x`, `//server`) or on a drive (`C:/x`, `C:x`). Anything else is relative to
/// the folder the game starts in.
fn is_rooted(s: &str) -> bool {
    let b = s.trim().as_bytes();
    b.first().is_some_and(|c| *c == b'/' || *c == b'\\') || (b.len() >= 2 && b[1] == b':' && b[0].is_ascii_alphabetic())
}

/// `p` with `/`, a relative path read against the launcher's working directory (as the launcher itself opens it, e.g. a dump given
/// as `--prepare --game ./dump`).
fn absolute(p: &Path) -> String {
    let s = fwd(p);
    if is_rooted(&s) {
        return s;
    }
    std::env::current_dir().map(|d| fwd(&d.join(p))).unwrap_or(s)
}

/// Whether a path has a `..` part. Shortening it lexically would be wrong where the folder before the `..` is a link (Linux): the
/// file system goes up from the link's target, not from the link.
fn has_parent_part(s: &str) -> bool {
    s.split(['/', '\\']).any(|part| part == "..")
}

/// `p` as `./sub/path` when it is inside `base` (`.` for `base` itself), else None. Both are made absolute first. A path with a `..`
/// part is never shortened (has_parent_part).
fn relative_to(p: &Path, base: &Path) -> Option<String> {
    let (ps, bs) = (absolute(p), absolute(base));
    if has_parent_part(&ps) || has_parent_part(&bs) || !is_rooted(&ps) || !is_rooted(&bs) {
        return None;
    }
    let (pp, bp) = (parts(&ps), parts(&bs));
    if pp.len() < bp.len() || pp[..bp.len()] != bp[..] {
        return None;
    }
    let below = &spelled_parts(&ps)[bp.len()..];
    Some(if below.is_empty() { ".".into() } else { format!("./{}", below.join("/")) })
}

/// A path as fefw.ini holds it. Inside `base` (the run folder, where fefw.exe starts and finds fefw.ini, and against which it reads a
/// relative path) it is `./sub/path`, so the whole folder can be moved; anywhere else it is `game_path` of the absolute path (the
/// game starts in the run folder, not in the launcher's working directory).
pub fn portable_path(p: &Path, base: &Path) -> String {
    relative_to(p, base).unwrap_or_else(|| game_path(Path::new(&absolute(p))))
}

/// A path as a stamp of Set up's (shader_cache/setup.json, the corpus marker) records it: relative to `base`, the folder the stamp
/// belongs to, when it is inside it, so moving that folder keeps the stamp current; anywhere else the absolute host path.
pub fn stamp_path(p: &Path, base: &Path) -> String {
    relative_to(p, base).unwrap_or_else(|| absolute(p))
}

/// Whether `value` (from fefw.ini or a stamp) names the place `want`: a relative value is read against `base`, as the game reads it,
/// and an absolute one, as older launchers wrote, still counts while it points at the same place. Slashes, and on Windows case, do
/// not matter. A relative `want` or `base` (a dump or run folder given relative on the command line) is read against the launcher's
/// working directory, as the launcher opens it.
pub fn same_place(value: &str, want: &Path, base: &Path) -> bool {
    if value.trim().is_empty() {
        return false;
    }
    let have = if is_rooted(value) { parts(value) } else { parts(&format!("{}/{}", absolute(base), value.trim())) };
    have == parts(&absolute(want))
}

/// The builds of main the recomp supports: `BUILDS = { '<40 hex>': '<version>', ... }` in recomp/games/fefw/config.py.
pub fn supported_builds(repo: &Path) -> Vec<(String, String)> {
    let text = fs::read_to_string(repo.join("recomp").join("games").join("fefw").join("config.py")).unwrap_or_default();
    let Some(start) = text.find("BUILDS") else { return vec![] };
    let body = &text[start..];
    let body = &body[..body.find('}').unwrap_or(body.len())];
    let mut out = Vec::new();
    for line in body.lines() {
        let q: Vec<&str> = line.split('\'').collect();
        if q.len() >= 4 && q[1].len() == 40 && q[1].chars().all(|c| c.is_ascii_hexdigit()) {
            out.push((q[1].to_uppercase(), q[3].to_string()));
        }
    }
    out
}

/// Build id of an NSO (20 bytes at 0x40), upper-case hex; None if the file is missing, short or not a decrypted NSO.
fn build_id(main: &Path) -> Option<String> {
    let mut h = [0u8; 0x54];
    fs::File::open(main).ok()?.read_exact(&mut h).ok()?;
    if &h[..4] != b"NSO0" {
        return None;
    }
    Some(h[0x40..0x54].iter().map(|b| format!("{:02X}", b)).collect())
}

fn check_candidate(kind: &str, version: &str, dir: &Path, builds: &[(String, String)]) -> Candidate {
    let exefs = dir.join("exefs");
    let romfs = dir.join("romfs");
    // Uncompressed .nup imports skip unpacking the 29 GB romfs/ tree and write a pointer to the .nup file instead;
    // the runtime (fs_romfs.cpp) and extract_corpus.py read the RomFS straight out of the package.
    let nup_romfs = fs::read_to_string(dir.join("romfs.nup")).ok().map(|s| PathBuf::from(s.trim())).filter(|p| p.is_file());
    let mut checks: Vec<Check> = EXEFS_FILES.iter().map(|f| Check { label: format!("exefs/{f}"), ok: exefs.join(f).is_file() }).collect();
    checks.push(Check { label: "romfs/".into(), ok: romfs.is_dir() || nup_romfs.is_some() });
    if exefs.join("main").is_file() {
        let id = build_id(&exefs.join("main"));
        checks.push(Check { label: "exefs/main is decrypted".into(), ok: id.is_some() });
        if let Some(id) = id {
            if !builds.is_empty() {
                let want = builds.iter().map(|(_, v)| v.as_str()).collect::<Vec<_>>().join(" or ");
                checks.push(Check { label: format!("supported version ({want})"), ok: builds.iter().any(|(b, _)| *b == id) });
            }
        }
    }
    let ok = checks.iter().all(|c| c.ok);
    let romfs_path = if romfs.is_dir() { romfs } else { nup_romfs.unwrap_or(romfs) };
    Candidate { kind: kind.into(), version: version.into(), path: fwd(dir), exefs: fwd(&exefs), romfs: fwd(&romfs_path), ok, checks }
}

fn is_title_id(s: &str) -> bool {
    s.len() == 16 && s.chars().all(|c| c.is_ascii_hexdigit())
}

fn has_romfs(addon: &Path) -> bool {
    if addon.join("romfs").is_dir() {
        return true;
    }
    // one level down, a numbered folder: dlc/<id>/<n>/romfs
    fs::read_dir(addon).is_ok_and(|rd| {
        rd.filter_map(|e| e.ok()).any(|e| {
            let n = e.file_name().to_string_lossy().to_string();
            !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()) && e.path().join("romfs").is_dir()
        })
    })
}

/// The add-ons in `dlc`: folders named by a title id that hold a `romfs/`. Upper-case ids, sorted.
pub fn scan_dlc(dlc: &Path) -> Vec<String> {
    let mut out: Vec<String> = fs::read_dir(dlc)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter(|e| e.path().is_dir())
                .filter_map(|e| {
                    let name = e.file_name().to_string_lossy().to_string();
                    (is_title_id(&name) && has_romfs(&e.path())).then(|| name.to_uppercase())
                })
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    out
}

fn version_order(a: &str, b: &str) -> std::cmp::Ordering {
    match (a.parse::<u64>(), b.parse::<u64>()) {
        (Ok(x), Ok(y)) => y.cmp(&x),
        (Ok(_), Err(_)) => std::cmp::Ordering::Less,
        (Err(_), Ok(_)) => std::cmp::Ordering::Greater,
        (Err(_), Err(_)) => b.cmp(a),
    }
}

pub fn scan(path: &str, builds: &[(String, String)]) -> DumpReport {
    let root = PathBuf::from(path.trim());
    let mut report =
        DumpReport { path: fwd(&root), exists: root.is_dir(), errors: vec![], candidates: vec![], chosen: None, dlc_dir: None, dlc: vec![] };
    if path.trim().is_empty() {
        report.errors.push("No folder chosen yet.".into());
        return report;
    }
    if !report.exists {
        report.errors.push("That folder does not exist or cannot be read.".into());
        return report;
    }
    if root.join("exefs").is_dir() {
        report.candidates.push(check_candidate("folder", "", &root, builds));
    }
    let updates = root.join("updates");
    if updates.is_dir() {
        let mut versions: Vec<String> = fs::read_dir(&updates)
            .map(|rd| rd.filter_map(|e| e.ok()).filter(|e| e.path().is_dir()).map(|e| e.file_name().to_string_lossy().to_string()).collect())
            .unwrap_or_default();
        versions.sort_by(|a, b| version_order(a, b));
        for v in versions {
            report.candidates.push(check_candidate("update", &v, &updates.join(&v), builds));
        }
    }
    if root.join("base").is_dir() {
        report.candidates.push(check_candidate("base", "", &root.join("base"), builds));
    }
    if report.candidates.is_empty() {
        report.errors.push("This folder has no exefs/ folder, and no base/ or updates/ folder holding one. Pick the folder of your dump that contains exefs/ and romfs/.".into());
        return report;
    }
    report.chosen = report.candidates.iter().find(|c| c.ok).cloned();
    let dlc = root.join("dlc");
    report.dlc = scan_dlc(&dlc);
    if !report.dlc.is_empty() {
        report.dlc_dir = Some(fwd(&dlc));
    }
    if report.chosen.is_none() {
        let wrong = report.candidates.iter().any(|c| c.checks.iter().any(|k| k.label.starts_with("supported version") && !k.ok));
        report.errors.push(if wrong {
            "These game files are a different version from the one this recomp supports. Dump the supported update.".into()
        } else {
            "No usable game files found. The folder needs exefs/ (main, sdk, subsdk0, subsdk1, subsdk2, rtld, decrypted) and romfs/.".into()
        });
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn game_paths_for_wine() {
        assert_eq!(game_path(Path::new("save")), "save");
        if cfg!(windows) {
            assert_eq!(game_path(Path::new(r"C:\games\fefw\exefs")), "C:/games/fefw/exefs");
        } else {
            assert_eq!(game_path(Path::new("/home/deck/fefw/exefs")), "Z:/home/deck/fefw/exefs");
        }
    }

    #[test]
    fn paths_inside_the_run_folder_are_written_relative() {
        let (base, inside, outside) = if cfg!(windows) {
            (r"C:\Games\FEFW", r"C:\Games\FEFW\shader_cache\spirv", r"D:\dumps\romfs")
        } else {
            ("/home/deck/FEFW", "/home/deck/FEFW/shader_cache/spirv", "/mnt/dumps/romfs")
        };
        let base = Path::new(base);
        assert_eq!(portable_path(Path::new(inside), base), "./shader_cache/spirv");
        assert_eq!(stamp_path(Path::new(inside), base), "./shader_cache/spirv");
        assert_eq!(portable_path(base, base), ".");
        assert_eq!(portable_path(Path::new(outside), base), game_path(Path::new(outside)));
        assert_eq!(stamp_path(Path::new(outside), base), fwd(Path::new(outside)));
        // a sibling whose name starts with the folder's is outside it
        let sibling = format!("{}2/exefs", fwd(base));
        assert_eq!(portable_path(Path::new(&sibling), base), game_path(Path::new(&sibling)));
        // a relative path is the launcher's working directory's: written absolute, since the game starts in the run folder
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(portable_path(Path::new("dump/romfs"), base), game_path(&cwd.join("dump").join("romfs")));
        assert_eq!(stamp_path(Path::new("dump/romfs"), base), fwd(&cwd.join("dump").join("romfs")));
        // and shortened when the run folder is given relative too (`--prepare --game ./dump` from the install folder)
        assert_eq!(portable_path(Path::new("./FEFW/dump/romfs"), Path::new("./FEFW")), "./dump/romfs");
        assert_eq!(stamp_path(&cwd.join("FEFW").join("dump"), Path::new("FEFW")), "./dump");
    }

    #[test]
    fn a_path_through_dot_dot_is_never_shortened() {
        // /games/FEFW/link/../dump is not /games/FEFW/dump when `link` is a symbolic link: the path is kept as it was given
        let (base, through) =
            if cfg!(windows) { (r"C:\games\FEFW", r"C:\games\FEFW\link\..\dump\romfs") } else { ("/games/FEFW", "/games/FEFW/link/../dump/romfs") };
        let (base, through) = (Path::new(base), Path::new(through));
        assert_eq!(portable_path(through, base), game_path(through));
        assert_eq!(stamp_path(through, base), fwd(through));
        assert!(portable_path(through, base).contains("/../"));
        // a run folder given with `..` is not shortened against either
        let base_through = base.join("x").join("..");
        assert_eq!(portable_path(&base.join("exefs"), &base_through), game_path(&base.join("exefs")));
        // the stamp written that way still names its place
        assert!(same_place(&stamp_path(through, base), through, base));
    }

    #[test]
    fn a_relative_place_is_read_against_the_working_directory() {
        let cwd = std::env::current_dir().unwrap();
        let base = cwd.join("FEFW");
        // the stamp of a dump given as ./dump/romfs, by any launcher
        for value in [stamp_path(Path::new("./dump/romfs"), &base), fwd(&cwd.join("dump").join("romfs"))] {
            assert!(same_place(&value, Path::new("./dump/romfs"), &base), "{value}");
            assert!(same_place(&value, Path::new("dump/romfs"), &base), "{value}");
            assert!(!same_place(&value, Path::new("other/romfs"), &base), "{value}");
        }
        // a run folder given relative: a relative value is read against it
        assert!(same_place("./dump/romfs", &cwd.join("FEFW").join("dump").join("romfs"), Path::new("FEFW")));
        assert!(same_place("./dump/romfs", Path::new("FEFW/dump/romfs"), Path::new("./FEFW")));
    }

    #[test]
    fn a_value_names_its_place_relative_or_absolute() {
        let (base, want) = if cfg!(windows) {
            (Path::new(r"C:\Games\FEFW"), Path::new(r"C:\Games\FEFW\exefs"))
        } else {
            (Path::new("/home/deck/FEFW"), Path::new("/home/deck/FEFW/exefs"))
        };
        for v in ["./exefs", "exefs", "./exefs/", ".\\exefs", "./x/../exefs"] {
            assert!(same_place(v, want, base), "{v}");
        }
        // as older launchers wrote it
        assert!(same_place(&game_path(want), want, base));
        assert!(same_place(&fwd(want), want, base));
        assert!(!same_place("./romfs", want, base));
        assert!(!same_place("", want, base));
        // the same folder after a move: the relative value follows it, an absolute one still names the old place
        let moved = base.parent().unwrap().join("Moved");
        assert!(same_place("./exefs", &moved.join("exefs"), &moved));
        assert!(!same_place(&game_path(want), &moved.join("exefs"), &moved));
        if cfg!(windows) {
            assert!(same_place(r"c:\games\fefw\EXEFS", want, base), "Windows ignores case");
            assert!(same_place("C:/Games/FEFW/exefs", want, base));
        } else {
            assert!(same_place("Z:/home/deck/FEFW/exefs", want, base));
            assert!(same_place("z:\\home\\deck\\FEFW\\exefs", want, base));
            assert!(!same_place("/home/deck/fefw/exefs", want, base), "Linux file names keep their case");
        }
    }

    #[test]
    fn build_id_of_an_nso_header() {
        let dir = std::env::temp_dir().join(format!("fefw_dump_test_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let mut h = vec![0u8; 0x60];
        h[..4].copy_from_slice(b"NSO0");
        h[0x40] = 0xdb;
        h[0x53] = 0x0e;
        fs::write(dir.join("main"), &h).unwrap();
        assert_eq!(build_id(&dir.join("main")).unwrap(), format!("DB{}0E", "00".repeat(18)));
        h[0] = b'X';
        fs::write(dir.join("main"), &h).unwrap();
        assert_eq!(build_id(&dir.join("main")), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dlc_folders_need_a_title_id_and_a_romfs() {
        let dir = std::env::temp_dir().join(format!("fefw_dlc_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("04007ef01f8af002").join("romfs")).unwrap();
        fs::create_dir_all(dir.join("04007EF01F8AF001").join("0").join("romfs")).unwrap();
        fs::create_dir_all(dir.join("04007EF01F8AF003")).unwrap();
        fs::create_dir_all(dir.join("notes").join("romfs")).unwrap();
        assert_eq!(scan_dlc(&dir), vec!["04007EF01F8AF001".to_string(), "04007EF01F8AF002".to_string()]);
        assert!(scan_dlc(&dir.join("missing")).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }
}
