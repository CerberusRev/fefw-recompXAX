// SPDX-License-Identifier: GPL-3.0-or-later
//! The settings recomplauncher.json describes (RecompLauncher's manifest, in the package): each has choices, and each choice the
//! fefw.ini keys it writes. The Decky plugin reads and picks them through headless.rs, so a new choice needs no new plugin.
//!
//! Two rules of the game come on top, as in the Settings page: 120 fps wins when both frame rate switches are on, and a fixed
//! render size ([fefw] render) would override a picked render scale or preset, so picking one clears it.

use crate::ini::Ini;
use crate::settings::Edit;
use serde_json::Value;
use std::collections::BTreeMap;

pub struct Setting {
    pub id: String,
    pub label: String,
    pub help: String,
    /// the launcher's Settings heading it comes under ("Graphics", "Display", "Frame rate", ...)
    pub group: String,
    /// hidden behind an "Advanced" toggle in callers that separate basic and advanced settings
    pub advanced: bool,
    pub choices: Vec<Choice>,
    /// "section/key" -> the value in force when fefw.ini does not name it
    defaults: BTreeMap<String, String>,
}

pub struct Choice {
    pub label: String,
    /// "section/key" -> value
    pub set: BTreeMap<String, String>,
}

fn pairs(v: &Value) -> BTreeMap<String, String> {
    v.as_object()
        .map(|o| o.iter().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string()))).filter(|(k, _)| k.contains('/')).collect())
        .unwrap_or_default()
}

/// The manifest's settings that are a pick from a list.
pub fn parse(text: &str) -> Result<Vec<Setting>, String> {
    let v: Value = serde_json::from_str(text).map_err(|e| format!("recomplauncher.json cannot be read: {e}"))?;
    let name = |v: &Value, key: &str| v[key].as_str().unwrap_or_default().to_string();
    Ok(v["settings"]
        .as_array()
        .ok_or("recomplauncher.json has no settings.")?
        .iter()
        .filter_map(|s| {
            let choices: Vec<Choice> = s["choices"]
                .as_array()?
                .iter()
                .map(|c| Choice { label: name(c, "label"), set: pairs(&c["set"]) })
                .filter(|c| !c.label.is_empty() && !c.set.is_empty())
                .collect();
            (!choices.is_empty()).then(|| Setting {
                id: name(s, "id"),
                label: name(s, "label"),
                help: name(s, "help"),
                group: name(s, "group"),
                advanced: s["advanced"].as_bool().unwrap_or(false),
                choices,
                defaults: pairs(&s["defaults"]),
            })
        })
        .collect())
}

/// A value as the runtime reads it: switches and numbers by meaning, text without case.
fn meaning(v: &str) -> String {
    let v = v.trim().to_ascii_lowercase();
    match v.as_str() {
        "true" | "yes" | "on" => "1".into(),
        "false" | "no" | "off" => "0".into(),
        _ => v.parse::<f64>().map_or(v.clone(), |n| n.to_string()),
    }
}

/// Whether fefw.ini explicitly requests handheld operation mode.
fn handheld_mode(ini: &Ini) -> bool {
    ini.get("am", "operation_mode").is_some_and(|v| v.trim().eq_ignore_ascii_case("handheld"))
}

/// Normalises equivalent legacy/console values so existing fefw.ini files match the deduplicated choices and presets.
/// When [am] operation_mode = handheld, console-owned output, shadow_size and quality use the handheld config rather than docked,
/// so they are kept distinct from docked values.
fn canonical(key: &str, v: &str, handheld: bool) -> String {
    let m = meaning(v);
    match (key, m.as_str()) {
        ("fefw/output", "console") if !handheld => "1440p".into(),
        ("fefw/output", "4k") => "2160p".into(),
        ("fefw/ultrawide", "1") => "auto".into(),
        ("fefw/ultrawide_hud", "" | "0" | "16_9" | "16x9") => "16:9".into(),
        ("fefw/ultrawide_hud", "21_9" | "21x9") => "21:9".into(),
        ("fefw/ultrawide_hud", "1" | "full" | "auto") => "wide".into(),
        ("fefw/render_ratio", "0") => "0.5".into(),
        ("fefw/shadow_size", "0") if !handheld => "2048".into(),
        ("fefw/quality", "console") if !handheld => "docked".into(),
        ("dlss/upscaler", "fsr" | "fsr4") => "fsr3".into(),
        ("dlss/frame_gen", "1" | "dlssg") => "dlss".into(),
        ("dlss/frame_gen", "3" | "fsr") => "fsr3".into(),
        _ => m,
    }
}

fn split(key: &str) -> (&str, &str) {
    key.split_once('/').unwrap_or(("", key))
}

fn fixed_render(s: &Setting, ini: &Ini) -> bool {
    s.choices.iter().any(|c| c.set.contains_key("fefw/render_ratio")) && ini.get("fefw", "render").is_some_and(|v| !v.trim().is_empty())
}

/// The choice fefw.ini holds now, None when it holds something else.
pub fn current<'a>(s: &'a Setting, ini: &Ini) -> Option<&'a Choice> {
    if fixed_render(s, ini) {
        return None;
    }
    let handheld = handheld_mode(ini);
    let held = |key: &str| {
        let (section, name) = split(key);
        canonical(key, &ini.get(section, name).or_else(|| s.defaults.get(key).cloned()).unwrap_or_default(), handheld)
    };
    s.choices.iter().find(|c| {
        c.set.iter().all(|(key, value)| {
            let now = if key == "fefw/fps60" && c.set.contains_key("fefw/fps120") && held("fefw/fps120") == "1" { "0".into() } else { held(key) };
            now == canonical(key, value, handheld)
        })
    })
}

/// The fefw.ini edits that pick `label`.
pub fn edits(s: &Setting, label: &str, ini: &Ini) -> Result<Vec<Edit>, String> {
    let choice = s.choices.iter().find(|c| c.label == label).ok_or_else(|| format!("\"{}\" has no choice \"{label}\".", s.label))?;
    let edit = |key: &str, value: &str| {
        let (section, name) = split(key);
        Edit { file: "game".into(), section: section.into(), key: name.into(), value: value.into() }
    };
    let mut out: Vec<Edit> = choice.set.iter().map(|(k, v)| edit(k, v)).collect();
    if fixed_render(s, ini) {
        out.push(edit("fefw/render", ""));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The manifest the packages ship.
    fn shipped() -> Vec<Setting> {
        parse(include_str!("../../../recomplauncher.json")).unwrap()
    }

    fn setting<'a>(all: &'a [Setting], id: &str) -> &'a Setting {
        all.iter().find(|s| s.id == id).unwrap()
    }

    fn pick(s: &Setting, label: &str, ini: &mut Ini) {
        for e in edits(s, label, ini).unwrap() {
            ini.set(&e.section, &e.key, &e.value);
        }
    }

    fn held<'a>(s: &'a Setting, ini: &Ini) -> Option<&'a str> {
        current(s, ini).map(|c| c.label.as_str())
    }

    #[test]
    fn an_empty_ini_holds_the_defaults() {
        let all = shipped();
        let ini = Ini::parse("");
        for (id, label) in [
            ("preset", "Medium (console)"),
            ("output", "1440p (console)"),
            ("ultrawide", "Auto"),
            ("ultrawide_hud", "16:9 (centred, default)"),
            ("fps_target", "30 fps (console)"),
            ("upscaler", "Built-in temporal (TAAU)"),
            ("render_ratio", "50% (Performance / console)"),
            ("shadow_size", "2048 (console)"),
            ("quality", "Docked (console)"),
            ("npc_distance", "Console (1x)"),
        ] {
            assert_eq!(held(setting(&all, id), &ini), Some(label), "{id}");
        }
        assert!(!setting(&all, "preset").advanced);
        assert!(!setting(&all, "output").advanced);
        assert!(setting(&all, "ultrawide").advanced);
        assert!(setting(&all, "ultrawide_hud").advanced);
        assert!(setting(&all, "quality").advanced);
        assert!(setting(&all, "npc_distance").advanced);
    }

    #[test]
    fn every_shipped_choice_is_read_back_once_picked() {
        for s in shipped() {
            let mut ini = Ini::parse("");
            for c in s.choices.iter().chain(s.choices.iter().rev()) {
                pick(&s, &c.label, &mut ini);
                assert_eq!(held(&s, &ini), Some(c.label.as_str()), "{}", s.id);
            }
        }
    }

    #[test]
    fn values_count_by_meaning_and_other_values_are_custom() {
        let all = shipped();
        let preset = setting(&all, "preset");
        assert_eq!(held(preset, &Ini::parse("[fefw]\nrender_ratio = 0.50\nshadow_size=1024\nquality = Handheld\nreflections=reduced\nambient_occlusion = false\ncrowd_detail=reduced\nscenery_detail=reduced\n")), Some("Low"));
        // legacy console defaults match the deduplicated choices and Medium preset
        let legacy = Ini::parse("[fefw]\noutput = console\nrender_ratio = 0\nshadow_size = 0\nquality = console\n");
        assert_eq!(held(preset, &legacy), Some("Medium (console)"));
        assert_eq!(held(setting(&all, "output"), &legacy), Some("1440p (console)"));
        assert_eq!(held(setting(&all, "render_ratio"), &legacy), Some("50% (Performance / console)"));
        assert_eq!(held(setting(&all, "shadow_size"), &legacy), Some("2048 (console)"));
        assert_eq!(held(setting(&all, "quality"), &legacy), Some("Docked (console)"));
        assert_eq!(held(preset, &Ini::parse("[fefw]\nshadow_size = 4096\n")), None);
        // the F1 menu may leave fps60 on under 120
        assert_eq!(held(setting(&all, "fps_target"), &Ini::parse("[fefw]\nfps60 = 1\nfps120 = 1\n")), Some("120 fps"));
        // frame_gen = 2 loads DLSS-G without generating frames, so it must stay distinct from enabled DLSS
        assert_eq!(held(setting(&all, "frame_gen"), &Ini::parse("[dlss]\nframe_gen = 2\n")), None);
        assert_eq!(held(setting(&all, "frame_gen"), &Ini::parse("[dlss]\nframe_gen = 1\n")), Some("NVIDIA DLSS (RTX 40 or newer)"));
        // fsr, fsr3 and fsr4 all resolve to the AMD FSR upscaler choice
        for v in ["fsr", "fsr3", "fsr4"] {
            assert_eq!(held(setting(&all, "upscaler"), &Ini::parse(&format!("[dlss]\nupscaler = {v}\n"))), Some("AMD FSR 3 / 4 (needs AMD's files)"));
        }
        assert_eq!(held(setting(&all, "ultrawide_hud"), &Ini::parse("[fefw]\nultrawide_hud = off\n")), Some("16:9 (centred, default)"));
        assert_eq!(held(setting(&all, "ultrawide_hud"), &Ini::parse("[fefw]\nultrawide_hud = 21x9\n")), Some("21:9"));
        assert_eq!(held(setting(&all, "ultrawide_hud"), &Ini::parse("[fefw]\nultrawide_hud = full\n")), Some("Full width"));
        assert_eq!(held(setting(&all, "ultrawide_hud"), &Ini::parse("[fefw]\nultrawide_hud = 1\n")), Some("Full width"));
        assert_eq!(held(setting(&all, "ultrawide_hud"), &Ini::parse("[fefw]\nultrawide_hud = bogus\n")), None);
        assert!(edits(preset, "No such", &Ini::parse("")).is_err());
    }

    #[test]
    fn a_fixed_render_size_is_cleared_by_a_preset() {
        let all = shipped();
        let preset = setting(&all, "preset");
        let mut ini = Ini::parse("[fefw]\nrender = 1280x720\noutput = 1080p\n");
        assert_eq!(held(preset, &ini), None);
        assert_eq!(held(setting(&all, "output"), &ini), Some("1080p"));
        pick(preset, "High", &mut ini);
        assert_eq!((held(preset, &ini), ini.get("fefw", "render").as_deref()), (Some("High"), Some("")));
        assert_eq!(ini.get("fefw", "output").as_deref(), Some("1080p"));
    }

    #[test]
    fn handheld_operation_mode_keeps_console_values_distinct_from_docked() {
        let all = shipped();
        let mut ini = Ini::parse("[am]\noperation_mode = handheld\n");
        // In handheld mode, unset/console output, shadow_size and quality use handheld configs, not docked overrides
        assert_eq!(held(setting(&all, "output"), &ini), None);
        assert_eq!(held(setting(&all, "shadow_size"), &ini), None);
        assert_eq!(held(setting(&all, "quality"), &ini), None);
        assert_eq!(held(setting(&all, "preset"), &ini), None);
        // Selecting Docked (console) / 1440p / 2048 writes the explicit docked values and reads them back
        pick(setting(&all, "quality"), "Docked (console)", &mut ini);
        assert_eq!(ini.get("fefw", "quality").as_deref(), Some("docked"));
        assert_eq!(held(setting(&all, "quality"), &ini), Some("Docked (console)"));
        pick(setting(&all, "output"), "1440p (console)", &mut ini);
        assert_eq!(ini.get("fefw", "output").as_deref(), Some("1440p"));
        assert_eq!(held(setting(&all, "output"), &ini), Some("1440p (console)"));
        pick(setting(&all, "shadow_size"), "2048 (console)", &mut ini);
        assert_eq!(ini.get("fefw", "shadow_size").as_deref(), Some("2048"));
        assert_eq!(held(setting(&all, "shadow_size"), &ini), Some("2048 (console)"));
    }

    #[test]
    fn exit_codes_do_not_collide_with_runtime_codes() {
        let v: Value = serde_json::from_str(include_str!("../../../recomplauncher.json")).unwrap();
        let codes = v["exit_codes"].as_object().expect("exit_codes object");
        for reserved in ["0", "1", "2", "3", "4", "5", "6", "124", "134"] {
            assert!(!codes.contains_key(reserved), "recomplauncher.json must not claim runtime exit code {reserved}");
        }
        assert!(codes.contains_key("10"), "ABI mismatch exit code 10 missing");
        assert!(codes.contains_key("11"), "CPU feature check exit code 11 missing");
    }
}
