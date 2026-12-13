// SPDX-License-Identifier: GPL-3.0-or-later
//! Reads and edits the runtime's ini files in the run folder: fefw.ini (every key: runtime/docs/CONFIG.md) and controls.ini (the
//! play-mode file the game writes on its first start). The key schema lives in the frontend; this side moves `section.key` values in
//! and out with the careful line editor in ini.rs, so comments and unknown keys survive.

use crate::ini::Ini;
use crate::setup::Paths;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

pub const GAME_INI: &str = "fefw.ini";
pub const CONTROLS_INI: &str = "controls.ini";

#[derive(Serialize)]
pub struct SettingsDump {
    pub game_dir: String,
    pub game_exists: bool,
    pub controls_exists: bool,
    pub is_package: bool,
    pub game: HashMap<String, String>,
    pub controls: HashMap<String, String>,
}

#[derive(Deserialize)]
pub struct Edit {
    /// "game" (fefw.ini) or "controls" (controls.ini)
    pub file: String,
    pub section: String,
    pub key: String,
    pub value: String,
}

fn load(path: &Path) -> Option<Ini> {
    let bytes = fs::read(path).ok()?;
    Some(Ini::parse(&String::from_utf8_lossy(&bytes)))
}

fn map_of(ini: &Option<Ini>) -> HashMap<String, String> {
    ini.as_ref().map(|i| i.all().into_iter().collect()).unwrap_or_default()
}

fn file_for(dir: &Path, which: &str) -> Result<PathBuf, String> {
    match which {
        "game" => Ok(dir.join(GAME_INI)),
        "controls" => Ok(dir.join(CONTROLS_INI)),
        other => Err(format!("unknown settings file '{other}'")),
    }
}

pub fn read(dir: &Path) -> SettingsDump {
    let game = load(&dir.join(GAME_INI));
    let controls = load(&dir.join(CONTROLS_INI));
    SettingsDump {
        game_dir: crate::dump::fwd(dir),
        game_exists: game.is_some(),
        controls_exists: controls.is_some(),
        is_package: false,
        game: map_of(&game),
        controls: map_of(&controls),
    }
}

pub fn write_atomic(path: &Path, text: &str) -> Result<(), String> {
    if let Some(d) = path.parent() {
        fs::create_dir_all(d).map_err(|e| format!("cannot create {}: {}", d.display(), e))?;
    }
    let tmp = PathBuf::from(format!("{}.tmp", path.display()));
    fs::write(&tmp, text).map_err(|e| format!("cannot write {}: {}", tmp.display(), e))?;
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("cannot replace {}: {}", path.display(), e)
    })
}

/// Applies edits grouped per file. A missing controls.ini is created with only the edited keys: the runtime merges a file without
/// `[bindings.*]` sections onto its factory defaults and bindings on first start (`play_config.cpp`).
pub fn apply(dir: &Path, edits: &[Edit]) -> Result<(), String> {
    for which in ["game", "controls"] {
        let mine: Vec<&Edit> = edits.iter().filter(|e| e.file == which).collect();
        if mine.is_empty() {
            continue;
        }
        let path = file_for(dir, which)?;
        let mut ini = match fs::read_to_string(&path) {
            Ok(text) => Ini::parse(&text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ini::empty(),
            Err(e) => return Err(format!("cannot read {}: {}", path.display(), e)),
        };
        for e in mine {
            ini.set(&e.section, &e.key, &e.value);
        }
        write_atomic(&path, &ini.to_text())?;
    }
    Ok(())
}

/// The ini values setup owns: where the game code, the romfs, the dumped add-on content, the mods, the shader cache and the texture
/// cache are (None: the value is empty). With no dlc/ in the dump, [aoc] dir is empty: no add-on content.
fn owned(p: &Paths) -> Vec<(&'static str, &'static str, Option<PathBuf>)> {
    vec![
        ("fs", "exefs", Some(p.plain_exefs())),
        ("fs", "main", None),
        ("fs", "romfs", Some(p.romfs.clone())),
        ("fs", "mods", Some(p.mods())),
        ("aoc", "dir", p.dlc.clone()),
        ("nvn", "shader_cache", Some(p.spirv())),
        ("nvn", "bc7_cache", Some(p.bc7())),
    ]
}

/// An owned value as Set up writes it: a place inside the run folder `dir` relative to it (`./exefs`), so the folder can be moved
/// as a whole (fefw.exe starts there and reads relative paths against it); anywhere else absolute.
fn owned_value(dir: &Path, want: &Option<PathBuf>) -> String {
    want.as_deref().map(|w| crate::dump::portable_path(w, dir)).unwrap_or_default()
}

/// Whether fefw.ini's value names the owned place: relative (read against the run folder) or absolute, as older launchers wrote.
fn owned_ok(dir: &Path, have: &str, want: &Option<PathBuf>) -> bool {
    match want {
        None => have.trim().is_empty(),
        Some(w) => crate::dump::same_place(have, w, dir),
    }
}

pub fn play_paths_ok(dir: &Path, p: &Paths) -> bool {
    let Some(ini) = load(&dir.join(GAME_INI)) else { return false };
    owned(p).iter().all(|(s, k, w)| owned_ok(dir, &ini.get(s, k).unwrap_or_default(), w))
}

/// The shipped language tables (`locales\*.ini`), from the package next to the launcher or from the checkout.
fn locale_sources(repo: &Path, package: Option<&Path>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(root) = package.and_then(Path::parent) {
        out.push(root.join("locales"));
    }
    out.push(repo.join("locales"));
    out
}

/// Copies the language tables the package ships into the run folder, where fefw_rt.dll reads them (`locales\<lang>.ini` next to
/// the DLL). Only `.ini` files are copied, and only the ones the run folder does not have yet: a table already there may be the
/// player's own. A shipped table the player never edited is then kept current (shipped.rs).
pub fn install_locales(dir: &Path, repo: &Path, package: Option<&Path>) {
    let target = dir.join("locales");
    for src in locale_sources(repo, package) {
        let Ok(rd) = fs::read_dir(&src) else { continue };
        for e in rd.flatten() {
            let from = e.path();
            let is_ini = from.extension().and_then(|x| x.to_str()).is_some_and(|x| x.eq_ignore_ascii_case("ini"));
            if !is_ini || !from.is_file() {
                continue;
            }
            let Some(name) = from.file_name() else { continue };
            let to = target.join(name);
            if to.exists() {
                continue; // the player's copy, or one this already put there
            }
            let _ = fs::create_dir_all(&target);
            if let Err(e) = fs::copy(&from, &to) {
                eprintln!("[locales] could not copy {} to {}: {e}", from.display(), to.display());
            }
        }
    }
    crate::shipped::refresh(&target);
}

/// Brings the F1 menu's [gfx] ui_language in step with the launcher's picked language (lang.rs). True when `ini` changed.
fn sync_menu_language(dir: &Path, ini: &mut Ini, lang: &str) -> bool {
    let current = ini.get("gfx", "ui_language").unwrap_or_default();
    let has_table = |code: &str| dir.join("locales").join(format!("{code}.ini")).is_file();
    match crate::lang::f1_value(lang, &current, &crate::lang::available(), has_table) {
        Some(v) => {
            ini.set("gfx", "ui_language", &v);
            true
        }
        None => false,
    }
}

/// The same when the launcher opens and on a switch, tables first: the game may be started without Play. A fefw.ini that is not
/// there yet stays so: Set up writes it, with its first defaults.
pub fn apply_menu_language(dir: &Path, repo: &Path, package: Option<&Path>, lang: &str) -> Result<(), String> {
    let path = dir.join(GAME_INI);
    let Some(mut ini) = load(&path) else { return Ok(()) };
    install_locales(dir, repo, package);
    if sync_menu_language(dir, &mut ini, lang) {
        write_atomic(&path, &ini.to_text())?;
    }
    Ok(())
}

/// An update check turned off in the launcher holds for the game's own ([update] check) while fefw.ini says nothing about it; what it
/// says (the switch here, or the F1 menu) stays. True when `ini` changed.
fn sync_update_opt_out(ini: &mut Ini, skip: bool) -> bool {
    if !skip || ini.get("update", "check").is_some() {
        return false;
    }
    ini.set("update", "check", "0");
    true
}

/// The same for a fefw.ini that is there, when the launcher opens: an opt-out made before the game had a check of its own.
pub fn apply_update_opt_out(dir: &Path, skip: bool) -> Result<(), String> {
    let path = dir.join(GAME_INI);
    let Some(mut ini) = load(&path) else { return Ok(()) };
    if sync_update_opt_out(&mut ini, skip) {
        write_atomic(&path, &ini.to_text())?;
    }
    Ok(())
}

/// The launcher's "Check for updates at start (launcher and game)" was switched: [update] check follows. A fefw.ini that is not there
/// yet stays so (Set up writes it, with an opt-out).
pub fn set_update_check(dir: &Path, on: bool) -> Result<(), String> {
    let path = dir.join(GAME_INI);
    let Some(mut ini) = load(&path) else { return Ok(()) };
    ini.set("update", "check", if on { "1" } else { "0" });
    write_atomic(&path, &ini.to_text())
}

/// Writes fefw.ini's paths (kept: every other key, and a save folder the player chose). Used by setup and before every Play.
/// The first time, it also picks an output size for the screen; the answer is then a line for the setup log.
pub fn ensure_play_paths(dir: &Path, p: &Paths) -> Result<Option<String>, String> {
    ensure_play_paths_on(dir, p, crate::screen::size)
}

fn ensure_play_paths_on(dir: &Path, p: &Paths, screen: impl FnOnce() -> Option<(u32, u32)>) -> Result<Option<String>, String> {
    let path = dir.join(GAME_INI);
    let new = !path.exists();
    let mut ini = load(&path).unwrap_or_else(|| {
        Ini::parse(
            "; fefw.ini: settings of fefw.exe. Every key is described in runtime/docs/CONFIG.md. The launcher writes [fs], [aoc] and [nvn] paths.\n",
        )
    });
    let mut changed = new;
    // no [fs] paths yet: Set up has not written here before (Settings saved before it leaves a file with only what was changed)
    let first = ini.get("fs", "exefs").is_none();
    let mut note = None;
    let _ = fs::create_dir_all(p.mods());
    if let Some(install) = p.package.as_deref().and_then(Path::parent) {
        crate::play::sync_runtime_files(install, dir)?;
    }
    install_locales(dir, &p.repo, p.package.as_deref());
    changed |= sync_menu_language(dir, &mut ini, &p.lang);
    changed |= sync_update_opt_out(&mut ini, p.skip_update_check);
    // An absolute value that still names the right place is rewritten as well (relative, when it is inside the run folder), so a
    // folder set up by an older launcher becomes movable on its next Play.
    for (s, k, w) in owned(p) {
        let v = owned_value(dir, &w);
        if ini.get(s, k).unwrap_or_default().replace('\\', "/") != v {
            ini.set(s, k, &v);
            changed = true;
        }
    }
    if ini.get("fs", "save_dir").unwrap_or_default().trim().is_empty() {
        let _ = fs::create_dir_all(dir.join("save"));
        ini.set("fs", "save_dir", "save"); // relative to the run folder
        changed = true;
    }
    // the launcher reads fefw.log (its reports, the cause of a failed run); the runtime's own default is another name. Also for an
    // ini that Settings made before Set up ran. A path the player set stays.
    if ini.get("log", "path").is_none() {
        ini.set("log", "path", "fefw.log");
        changed = true;
    }
    if new {
        // a first ini: the built-in temporal upscaler, the game's own frame rate
        ini.set("log", "level", "info");
        ini.set("boot", "gfx", "window");
        ini.set("dlss", "upscaler", "taau");
        ini.set("fefw", "fps60", "0");
    }
    if first && ini.get("fefw", "output").is_none() {
        // once only, and never over a choice: a screen smaller than the console's 2560x1440 starts at its own class of size
        let screen = screen();
        let output = crate::screen::output_for(screen);
        ini.set("fefw", "output", output);
        changed = true;
        if let Some((w, h)) = screen.filter(|_| output != "console") {
            note = Some(format!("Output resolution set to {output} for the {w}x{h} screen (Settings changes it)"));
        }
    }
    if changed {
        write_atomic(&path, &ini.to_text())?;
    }
    Ok(note)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("fefw-loc-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn paths_with(repo: &Path, game: &Path) -> Paths {
        Paths {
            repo: repo.to_path_buf(),
            exefs: repo.join("exefs"),
            romfs: repo.join("romfs"),
            dlc: None,
            game_dir: game.to_path_buf(),
            package: None,
            lang: String::new(),
            skip_update_check: false,
        }
    }

    fn output_of(game: &Path) -> Option<String> {
        load(&game.join(GAME_INI)).unwrap().get("fefw", "output")
    }

    /// The run folder holds the game code, mods and caches (as the release package does); the dump's romfs is elsewhere.
    fn portable_paths(game: &Path, romfs: &Path) -> Paths {
        Paths { romfs: romfs.to_path_buf(), ..paths_with(game, game) }
    }

    fn fs_value(game: &Path, section: &str, key: &str) -> Option<String> {
        load(&game.join(GAME_INI)).unwrap().get(section, key)
    }

    #[test]
    fn paths_inside_the_run_folder_are_written_relative() {
        let game = tmp("portable-write");
        let dump = tmp("portable-dump");
        let p = portable_paths(&game, &dump.join("romfs"));
        ensure_play_paths_on(&game, &p, || None).unwrap();
        assert_eq!(fs_value(&game, "fs", "exefs").as_deref(), Some("./game/dump/exefs"));
        assert_eq!(fs_value(&game, "fs", "mods").as_deref(), Some("./mods"));
        assert_eq!(fs_value(&game, "nvn", "shader_cache").as_deref(), Some("./work/shaders/spirv"));
        assert_eq!(fs_value(&game, "nvn", "bc7_cache").as_deref(), Some("./work/bc7_cache"));
        // the dump outside the folder stays absolute
        assert_eq!(fs_value(&game, "fs", "romfs"), Some(crate::dump::game_path(&dump.join("romfs"))));
        assert_eq!(fs_value(&game, "aoc", "dir").unwrap_or_default(), "");
        assert!(play_paths_ok(&game, &p));
    }

    #[test]
    fn a_dump_given_relative_is_written_for_the_run_folder() {
        // a dump named relative to the launcher's working directory: the game starts in the run folder, so the ini gets the full path
        let game = tmp("portable-relative-dump");
        let p = portable_paths(&game, Path::new("./some-dump/romfs"));
        ensure_play_paths_on(&game, &p, || None).unwrap();
        let full = std::env::current_dir().unwrap().join("some-dump").join("romfs");
        assert!(crate::dump::same_place(&fs_value(&game, "fs", "romfs").unwrap(), &full, &game));
        assert!(play_paths_ok(&game, &p));
        assert!(play_paths_ok(&game, &Paths { romfs: full, ..p.clone() }));
    }

    #[test]
    fn a_moved_run_folder_is_still_set_up() {
        let old = tmp("portable-old");
        let new = tmp("portable-new");
        let dump = tmp("portable-moved-dump");
        ensure_play_paths_on(&old, &portable_paths(&old, &dump.join("romfs")), || None).unwrap();
        fs::copy(old.join(GAME_INI), new.join(GAME_INI)).unwrap();
        let p = portable_paths(&new, &dump.join("romfs"));
        assert!(play_paths_ok(&new, &p));
        let before = fs::read_to_string(new.join(GAME_INI)).unwrap();
        ensure_play_paths_on(&new, &p, || panic!("asked")).unwrap();
        assert_eq!(fs::read_to_string(new.join(GAME_INI)).unwrap(), before, "nothing to rewrite");

        // the dump moved as well, and Set up found it in its new place: only that value changes
        let p = portable_paths(&new, &new.join("dump").join("romfs"));
        assert!(!play_paths_ok(&new, &p));
        ensure_play_paths_on(&new, &p, || panic!("asked")).unwrap();
        assert_eq!(fs_value(&new, "fs", "romfs").as_deref(), Some("./dump/romfs"));
        assert!(play_paths_ok(&new, &p));
    }

    #[test]
    fn an_absolute_ini_of_an_older_launcher_counts_and_becomes_relative() {
        let game = tmp("portable-absolute");
        let dump = tmp("portable-absolute-dump");
        let p = portable_paths(&game, &dump.join("romfs"));
        // as older launchers wrote it, and with Windows separators
        let abs = |x: &Path| crate::dump::game_path(x).replace('/', if cfg!(windows) { "\\" } else { "/" });
        let text = format!(
            "[fs]\nexefs = {}\nmain =\nromfs = {}\nmods = {}\nsave_dir = save\n[aoc]\ndir =\n[nvn]\nshader_cache = {}\nbc7_cache = {}\n",
            abs(&p.plain_exefs()),
            abs(&p.romfs),
            abs(&p.mods()),
            abs(&p.spirv()),
            abs(&p.bc7())
        );
        fs::write(game.join(GAME_INI), &text).unwrap();
        assert!(play_paths_ok(&game, &p), "an absolute ini that points at the right places is set up");
        // the next Play makes it movable
        ensure_play_paths_on(&game, &p, || panic!("asked")).unwrap();
        assert_eq!(fs_value(&game, "fs", "exefs").as_deref(), Some("./game/dump/exefs"));
        assert_eq!(fs_value(&game, "nvn", "shader_cache").as_deref(), Some("./work/shaders/spirv"));
        // outside the run folder it stays absolute, with the slashes it had
        assert_eq!(fs_value(&game, "fs", "romfs"), Some(abs(&p.romfs)));
        assert!(play_paths_ok(&game, &p));

        // one that points elsewhere (the folder before a move, written by an older launcher) is not
        let elsewhere = text.replace(&abs(&p.mods()), &abs(&dump.join("mods")));
        fs::write(game.join(GAME_INI), elsewhere).unwrap();
        assert!(!play_paths_ok(&game, &p));
        // nor is add-on content the dump does not have
        ensure_play_paths_on(&game, &p, || panic!("asked")).unwrap();
        assert!(play_paths_ok(&game, &p));
        apply(&game, &[Edit { file: "game".into(), section: "aoc".into(), key: "dir".into(), value: "./dlc".into() }]).unwrap();
        assert!(!play_paths_ok(&game, &p));
    }

    #[test]
    fn update_check_follows_the_launcher() {
        let game = tmp("update-check");
        let p = Paths { skip_update_check: true, ..paths_with(&game, &game) };
        let check = || load(&game.join(GAME_INI)).unwrap().get("update", "check");
        // no ini yet: neither the sync nor the switch makes one
        apply_update_opt_out(&game, true).unwrap();
        set_update_check(&game, false).unwrap();
        assert!(!game.join(GAME_INI).exists());
        // Set up writes the opt-out into the first ini
        ensure_play_paths_on(&game, &p, || None).unwrap();
        assert_eq!(check().as_deref(), Some("0"));
        // turned on again in the F1 menu: the launcher's older opt-out does not undo it
        fs::write(game.join(GAME_INI), "[update]\ncheck = 1\n").unwrap();
        apply_update_opt_out(&game, true).unwrap();
        ensure_play_paths_on(&game, &p, || None).unwrap();
        assert_eq!(check().as_deref(), Some("1"));
        // the switch writes either way; with the check on, nothing is added to an ini without the key
        set_update_check(&game, false).unwrap();
        assert_eq!(check().as_deref(), Some("0"));
        set_update_check(&game, true).unwrap();
        assert_eq!(check().as_deref(), Some("1"));
        fs::write(game.join(GAME_INI), "[fs]\nexefs = old\n").unwrap();
        apply_update_opt_out(&game, false).unwrap();
        assert_eq!(check(), None);
    }

    #[test]
    fn the_first_set_up_fits_the_output_to_a_small_screen_once() {
        let repo = tmp("repo-output");
        let game = tmp("game-output");
        let p = paths_with(&repo, &game);

        let note = ensure_play_paths_on(&game, &p, || Some((800, 1280))).unwrap();
        assert_eq!(output_of(&game).as_deref(), Some("720p"));
        assert!(note.unwrap().contains("720p"));

        // the player's later choice stays, and the screen is not asked again
        apply(&game, &[Edit { file: "game".into(), section: "fefw".into(), key: "output".into(), value: "console".into() }]).unwrap();
        assert_eq!(ensure_play_paths_on(&game, &p, || panic!("asked again")).unwrap(), None);
        assert_eq!(output_of(&game).as_deref(), Some("console"));
    }

    #[test]
    fn every_ini_gets_the_log_the_launcher_reads() {
        let repo = tmp("repo-log");
        let game = tmp("game-log");
        let p = paths_with(&repo, &game);
        let log = |key: &str| load(&game.join(GAME_INI)).unwrap().get("log", key);

        ensure_play_paths_on(&game, &p, || None).unwrap();
        assert_eq!((log("path").as_deref(), log("level").as_deref()), (Some("fefw.log"), Some("info")));

        // Settings saved before Set up: the level is the player's, the path still has to be there
        fs::write(game.join(GAME_INI), "[log]\nlevel = warn\n").unwrap();
        ensure_play_paths_on(&game, &p, || None).unwrap();
        assert_eq!((log("path").as_deref(), log("level").as_deref()), (Some("fefw.log"), Some("warn")));

        // an ini Set up has written before, without a path
        fs::write(game.join(GAME_INI), "[fs]\nexefs = old\n").unwrap();
        ensure_play_paths_on(&game, &p, || None).unwrap();
        assert_eq!(log("path").as_deref(), Some("fefw.log"));

        // a path of the player's own stays, also an empty one (no log file)
        for own in ["logs/mine.log", ""] {
            fs::write(game.join(GAME_INI), format!("[log]\npath = {own}\n")).unwrap();
            ensure_play_paths_on(&game, &p, || None).unwrap();
            assert_eq!(log("path").as_deref(), Some(own));
        }
    }

    #[test]
    fn settings_saved_before_set_up_do_not_stop_the_first_defaults() {
        let repo = tmp("repo-early");
        let game = tmp("game-early");
        let p = paths_with(&repo, &game);
        fs::write(game.join(GAME_INI), "[gfx]\nui_language = zh\n").unwrap();
        ensure_play_paths_on(&game, &p, || Some((1920, 1080))).unwrap();
        assert_eq!(output_of(&game).as_deref(), Some("1080p"));

        // an output picked there is the player's
        fs::write(game.join(GAME_INI), "[fefw]\noutput = 1440p\n").unwrap();
        assert_eq!(ensure_play_paths_on(&game, &p, || panic!("asked")).unwrap(), None);
        assert_eq!(output_of(&game).as_deref(), Some("1440p"));
    }

    #[test]
    fn an_ini_set_up_wrote_before_keeps_its_output() {
        let repo = tmp("repo-old");
        let game = tmp("game-old");
        let p = paths_with(&repo, &game);
        fs::write(game.join(GAME_INI), "[fs]\nexefs = old\n").unwrap();
        assert_eq!(ensure_play_paths_on(&game, &p, || panic!("asked")).unwrap(), None);
        assert_eq!(output_of(&game), None);
    }

    #[test]
    fn play_brings_the_menu_language_in_step() {
        let repo = tmp("repo-lang");
        let game = tmp("game-lang");
        let mut p = paths_with(&repo, &game);
        p.lang = "zh".into();
        let menu = |game: &Path| load(&game.join(GAME_INI)).unwrap().get("gfx", "ui_language");

        // a switch before Set up does not create the file
        apply_menu_language(&game, &repo, None, "zh").unwrap();
        assert!(!game.join(GAME_INI).exists());

        // an ini that lost the key, or never had it
        fs::write(game.join(GAME_INI), "[fs]\nexefs = old\n").unwrap();
        ensure_play_paths_on(&game, &p, || panic!("asked")).unwrap();
        assert_eq!(menu(&game).as_deref(), Some("zh"));

        apply_menu_language(&game, &repo, None, "en").unwrap();
        assert_eq!(menu(&game).as_deref(), Some("en"));

        // a table the player named stays
        fs::write(game.join(GAME_INI), "[gfx]\nui_language = mine\n").unwrap();
        ensure_play_paths_on(&game, &p, || Some((1920, 1080))).unwrap();
        assert_eq!(menu(&game).as_deref(), Some("mine"));
    }

    #[test]
    fn a_switch_brings_the_tables_to_a_run_folder_of_its_own() {
        let repo = tmp("repo-switch");
        let game = tmp("game-switch");
        fs::create_dir_all(repo.join("locales")).unwrap();
        fs::write(repo.join("locales").join("de.ini"), "Close = Schliessen\n").unwrap();
        fs::write(game.join(GAME_INI), "[gfx]\nui_language = auto\n").unwrap();

        apply_menu_language(&game, &repo, None, "de").unwrap();

        assert!(game.join("locales").join("de.ini").is_file());
        assert_eq!(load(&game.join(GAME_INI)).unwrap().get("gfx", "ui_language").as_deref(), Some("de"));
    }

    #[test]
    fn install_locales_copies_the_shipped_tables_only_once() {
        let repo = tmp("repo");
        let game = tmp("game");
        fs::create_dir_all(repo.join("locales")).unwrap();
        fs::write(repo.join("locales").join("zh.ini"), "shipped zh").unwrap();
        fs::write(repo.join("locales").join("README.md"), "docs").unwrap();
        let p = paths_with(&repo, &game);

        install_locales(&game, &p.repo, None);
        assert_eq!(fs::read_to_string(game.join("locales").join("zh.ini")).unwrap(), "shipped zh");
        assert!(!game.join("locales").join("README.md").exists(), "only the tables are copied");

        // the player's own copy is never replaced by a later run
        fs::write(game.join("locales").join("zh.ini"), "the player's own").unwrap();
        install_locales(&game, &p.repo, None);
        assert_eq!(fs::read_to_string(game.join("locales").join("zh.ini")).unwrap(), "the player's own");
    }

    #[test]
    fn ensure_play_paths_syncs_package_runtime_into_separate_game_dir() {
        let install = tmp("pkg-install");
        let game = tmp("pkg-game");
        let tools = install.join("tools");
        fs::create_dir_all(&tools).unwrap();
        fs::write(install.join("fefw_rt.dll"), b"0.5.2-dll").unwrap();
        fs::write(game.join("fefw_rt.dll"), b"0.2.13-dll").unwrap();
        let mut p = paths_with(&game, &game);
        p.package = Some(tools);

        ensure_play_paths_on(&game, &p, || None).unwrap();
        assert_eq!(fs::read(game.join("fefw_rt.dll")).unwrap(), b"0.5.2-dll");
    }

    #[test]
    fn controls_ini_can_be_created_before_first_start() {
        let game = tmp("controls-create");
        assert!(!game.join(CONTROLS_INI).exists());
        apply(&game, &[Edit { file: "controls".into(), section: "tweaks".into(), key: "language".into(), value: "Japanese".into() }]).unwrap();
        assert_eq!(load(&game.join(CONTROLS_INI)).unwrap().get("tweaks", "language").as_deref(), Some("Japanese"));
    }

    #[test]
    fn apply_errors_instead_of_replacing_unreadable_ini() {
        let game = tmp("controls-unreadable");
        // A directory at the file path produces a non-NotFound read error on every platform
        fs::create_dir_all(game.join(CONTROLS_INI)).unwrap();
        let err = apply(&game, &[Edit { file: "controls".into(), section: "tweaks".into(), key: "language".into(), value: "Japanese".into() }])
            .unwrap_err();
        assert!(err.contains("cannot read"), "unexpected error: {err}");
        assert!(game.join(CONTROLS_INI).is_dir());
    }
}
