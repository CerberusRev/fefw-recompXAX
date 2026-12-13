// SPDX-License-Identifier: GPL-3.0-or-later
// Fire Emblem: Fortune's Weave: the F1 menu (GamePlay::settings_menu, in place of the base settings page and the Diagnostics window).
// notes/menu.md has the design and how it was tested.
//
// One window over the dimmed game, tabs Display, Graphics, Frame rate, Audio, Controls, Game and Debug. F1 or Minus + Plus on the pad open
// and close it ([gfx] overlay_key, [gfx] overlay_pad); while it is open the game gets no input (play.cpp holds the keyboard, the mouse and
// the pad back). The mouse clicks and drags as usual; the pad navigates: the d-pad or the left stick moves, left / right change the value of
// the focused row, A opens a list or holds a slider, B goes back (and closes the menu when nothing is open), L / R switch tabs.
//
// Every change is applied at once and saved at once:
//   controls.ini (play mode's settings: window, vsync, frame limit, counter, audio, pad, HDR, picture) goes through UiHost::apply, which the
//   main thread applies at its next frame and writes back (play_config.cpp keeps the file's comments and unknown keys, nxrt::ini_merge);
//   fefw.ini (the game's [fefw] [dlss] [media] ... keys) is written with nxrt::config_write, which changes the value in place and keeps the
//   rest of the file as it is.
// What the runtime can change while running is live. What is read once at start (the game picks its render config once, the upscaler and
// frame generation are set up once, the frame-rate hooks are installed at start) says "restart", and the row shows the value in force until
// then; nothing pretends to be live. A key set by an environment variable (NXRT_...) wins over the file: the row says so and is locked.
#include "fefw_game.h"
#include "fefw_presets.h"

#include <algorithm>
#include <array>
#include <atomic>
#include <cctype>
#include <cfloat>
#include <cmath>
#include <cstdio>
#include <cstring>
#include <iterator>
#include <map>
#include <string>
#include <vector>

#include "imgui.h"
#include "imgui_internal.h"   // NavMoveRequestCancel: left / right change a value instead of moving the cursor
#include "extras/framegen.h"
#include "extras/framegen_ffx.h"
#include "extras/temporal.h"
#include "nxrt/audio_sink.h"
#include "nxrt/config.h"
#include "nxrt/cpu_info.h"
#include "nxrt/extras.h"
#include "nxrt/frame_limiter.h"
#include "nxrt/gauge.h"
#include "nxrt/gfx.h"
#include "nxrt/input_source.h"
#include "nxrt/jc2_mouse.h"
#include "nxrt/kernel.h"
#include "nxrt/log.h"
#include "nxrt/lowlat.h"
#include "nxrt/overlay.h"
#include "nxrt/menu_i18n.h"
#include "nxrt/haptic.h"
#include "nxrt/platform.h"
#include "nxrt/play.h"
#include "nxrt/render_status.h"
#include "nxrt/update_check.h"
#include "play_selftest.h"   // play::exit_process (Quit game)
#include "play_types.h"
#include "play_ui.h"

namespace nxrt::nvn::be {
const char* dlss_upscaler_in_use();   // nvn/api_dlss_replay.cpp
}

namespace nxrt::games::fefw {

namespace {

constexpr const char* kTag = "menu";
namespace hid = nxrt::hid;
namespace haptic = nxrt::gfx::haptic;
using nxrt::gfx::tr;
using play::UiHost;

const ImVec4 kOrange(1.0f, 0.66f, 0.26f, 1.0f);
const ImVec4 kRestartTag(0.88f, 0.73f, 0.46f, 1.0f);
const ImVec4 kGreen(0.55f, 0.86f, 0.55f, 1.0f);
const ImVec4 kRed(1.0f, 0.42f, 0.38f, 1.0f);
constexpr ImVec4 menu_color(unsigned rgb, float alpha = 1.0f) {
    return ImVec4(float((rgb >> 16) & 255) / 255.0f, float((rgb >> 8) & 255) / 255.0f, float(rgb & 255) / 255.0f, alpha);
}
constexpr ImVec4 kAccent = menu_color(0xf0d79e);
constexpr ImU32 kMenuScrim = IM_COL32(11, 22, 31, 124);
constexpr float kMenuTextSize = 22.0f;

enum Tab { kTabDisplay, kTabGraphics, kTabFrameRate, kTabAudio, kTabControls, kTabGame, kTabDebug, kTabMods, kTabCount };   // kTabMods stays last: shown only with a panel
constexpr const char* kTabNames[kTabCount] = {"Display", "Graphics", "Frame rate", "Audio", "Controls", "Game", "Debug", "Mods"};

// ---- the fefw.ini keys the menu edits -------------------------------------------------------------------------------------------------
// The value read at start is kept (boot) so a restart-only row can show what is in force and the bottom bar can list what waits.
enum class Norm { Text, Bool, Number };
struct IniKey {
    const char* sec;
    const char* key;
    const char* def;     // the default the runtime uses when the key is missing
    Norm norm;
    bool restart;        // read once at start
    const char* label;   // for the "waits for a restart" list
};
constexpr IniKey kIni[] = {
    {"fefw", "output", "console", Norm::Text, true, "output resolution"},
    {"fefw", "ultrawide", "auto", Norm::Text, true, "ultrawide"},
    {"fefw", "ultrawide_hud", "16:9", Norm::Text, true, "ultrawide HUD"},
    {"fefw", "render_ratio", "0", Norm::Number, true, "render scale"},
    {"fefw", "render", "", Norm::Text, true, "fixed render size"},
    {"fefw", "shadow_size", "0", Norm::Number, true, "shadow resolution"},
    {"fefw", "quality", "console", Norm::Text, true, "effect profile"},
    {"fefw", "reflections", "full", Norm::Text, true, "reflections"},
    {"fefw", "ambient_occlusion", "1", Norm::Bool, true, "ambient occlusion"},
    {"fefw", "crowd_detail", "full", Norm::Text, true, "crowd detail"},
    {"fefw", "scenery_detail", "full", Norm::Text, true, "scenery detail"},
    {"fefw", "npc_distance", "1", Norm::Number, true, "hub NPC draw distance"},
    {"fefw", "fps60", "0", Norm::Bool, true, "60 fps"},
    {"fefw", "fps120", "0", Norm::Bool, true, "120 fps"},
    {"fefw", "frame_fixes", "1", Norm::Bool, false, "frame-rate fixes"},
    {"fefw", "clock_log", "10", Norm::Number, false, "game clock log"},
    {"dlss", "upscaler", "taau", Norm::Text, true, "upscaler"},
    {"dlss", "frame_gen", "0", Norm::Text, true, "frame generation"},
    {"dlss", "preset", "default", Norm::Text, false, "DLSS model"},
    {"dlss", "sharpness", "0", Norm::Number, true, "FSR sharpening"},
    {"dlss", "history_weight", "12", Norm::Number, true, "TAAU history"},
    {"media", "movies", "host", Norm::Text, true, "movies"},
    {"log", "level", "info", Norm::Text, false, "log level"},
    {"gfx", "log_fps", "0", Norm::Bool, true, "frame rate log"},
    {"play", "log_status", "0", Norm::Bool, true, "play status log"},
    {"input", "jc2_mouse", "auto", Norm::Text, false, "mouse controls"},
    {"fefw", "mouse_style", "pc", Norm::Text, true, "mouse style"},
    {"fefw", "menu_pointer_commands", "0", Norm::Bool, true, "battle commands"},
    {"diag", "hitch_summary_s", "10", Norm::Number, true, "frame summary log"},
    {"update", "check", "1", Norm::Bool, false, "update check"},
};

const IniKey* ini_key(const char* sec, const char* key) {
    for (const IniKey& k : kIni)
        if (!std::strcmp(k.sec, sec) && !std::strcmp(k.key, key)) return &k;
    return nullptr;
}

std::string lower(std::string s) {
    for (char& c : s) c = static_cast<char>(std::tolower(static_cast<unsigned char>(c)));
    return s;
}

bool handheld_mode() { return lower(config_get_str("am", "operation_mode", "docked")) == "handheld"; }

// The value as it compares: booleans and numbers by meaning, text case-insensitively.
std::string normalized(const IniKey& k, const std::string& v) {
    const std::string l = lower(v);
    switch (k.norm) {
        case Norm::Bool: return (l == "1" || l == "true" || l == "yes" || l == "on") ? "1" : "0";
        case Norm::Number: {
            char buf[32];
            std::snprintf(buf, sizeof buf, "%g", std::atof(l.c_str()));
            return buf;
        }
        default: return l;
    }
}

// Canonical value matching the deduplicated choices (keeping handheld console values and frame_gen = 2 distinct).
std::string canonical_ini(const IniKey& k, const std::string& v) {
    const std::string n = normalized(k, v);
    const bool hh = handheld_mode();
    if (!std::strcmp(k.sec, "fefw")) {
        if (!std::strcmp(k.key, "output")) {
            if (n == "4k") return "2160p";
            if ((n == "console" || n.empty()) && !hh) return "1440p";
        } else if (!std::strcmp(k.key, "ultrawide")) {
            if (n == "0" || n == "false" || n == "no") return "off";
            if (n == "1" || n == "true" || n == "yes" || n == "on" || n.empty()) return "auto";
        } else if (!std::strcmp(k.key, "ultrawide_hud")) {
            if (n.empty() || n == "off" || n == "0" || n == "false" || n == "no" || n == "16_9" || n == "16x9") return "16:9";
            if (n == "21_9" || n == "21x9") return "21:9";
            if (n == "full" || n == "auto" || n == "on" || n == "1" || n == "true" || n == "yes") return "wide";
        } else if (!std::strcmp(k.key, "render_ratio")) {
            const double d = std::atof(n.c_str());
            if (d == 0.0) return "0.5";
            if (std::fabs(d - 1.0 / 3.0) < 0.006) return "0.33";
            if (std::fabs(d - 2.0 / 3.0) < 0.006) return "0.67";
        } else if (!std::strcmp(k.key, "shadow_size")) {
            if (n == "0" && !hh) return "2048";
        } else if (!std::strcmp(k.key, "quality")) {
            if ((n == "console" || n.empty()) && !hh) return "docked";
        }
    } else if (!std::strcmp(k.sec, "dlss")) {
        if (!std::strcmp(k.key, "upscaler") && (n == "fsr" || n == "fsr4")) return "fsr3";
        if (!std::strcmp(k.key, "frame_gen")) {
            if (n == "off" || n == "false" || n == "none" || n.empty()) return "0";
            if (n == "1" || n == "dlssg" || n == "on") return "dlss";
            if (n == "3" || n == "fsr") return "fsr3";
        }
    }
    return n;
}

// Whether an [fefw] output value differs from 16:9 (wider, narrower, or dynamic window), so [fefw] ultrawide affects it.
bool output_allows_ultrawide(const std::string& raw) {
    const std::string o = lower(raw);
    if (o.empty() || o == "console" || o == "720p" || o == "1080p" || o == "1440p" || o == "2160p" || o == "4k") return false;
    if (o == "window") return true;
    int w = 0, h = 0;
    if (std::sscanf(o.c_str(), "%dx%d", &w, &h) != 2 || w <= 0 || h <= 0) return false;
    return wide_aspect(w, h) || static_cast<double>(w) * 9.0 * 1.01 < static_cast<double>(h) * 16.0;
}

bool output_allows_wide_hud(const std::string& raw) {
    const std::string o = lower(raw);
    if (o == "window") return true;
    int w = 0, h = 0;
    if (std::sscanf(o.c_str(), "%dx%d", &w, &h) != 2 || w <= 0 || h <= 0) return false;
    return wide_aspect(w, h);
}

// ---- the menu's state (one per process; the presenting thread only) --------------------------------------------------------------------
struct Menu {
    bool loaded = false;
    play::Settings edit;          // the working copy of controls.ini's settings: resynced from the host whenever no widget is held
    play::Settings boot;          // in force since the start: what the restart-only rows compare against
    std::map<std::string, std::string> boot_ini;   // "sec.key" -> the value at start (kIni)
    int tab = kTabDisplay, tab_request = -1;
    bool focus_first = false;     // the first row of focus_tab takes the gamepad cursor (a tab switched by L / R)
    int focus_tab = -1;
    int last_frame = -100;        // ImGui frame of the last draw: a gap means the menu was just opened
    bool busy_last = false;       // a popup was open or a widget held at the end of the last frame (B / Escape belonged to it)
    std::string row_help;         // the current row's description
    std::string help;             // the focused or hovered row's description (bottom bar)
    std::string notice;
    bool notice_err = false;
    double notice_until = 0;
    std::vector<std::string> monitors;
    double monitors_at = -1e9;
    std::vector<std::string> audio_devices;
    bool audio_loaded = false;
    // Debug page
    double phase_prev[kHpCount] = {}, phase_ms[kHpCount] = {};
    uint64_t frames_prev = 0;
    double sample_at = -1, frame_ms_avg = 0;
    // Debug page, CPU: sampled twice a second while the page is open
    cpu::Load cpu_load;
    std::vector<cpu::ThreadLoad> cpu_threads;
    double cpu_at = -1;
};

Menu& menu() {
    static Menu m;
    return m;
}

float px(float v) { return v * ImGui::GetFontSize() / kMenuTextSize; }

class MenuStyle {
public:
    explicit MenuStyle(gfx::Overlay& overlay) {
        // The overlay already applies display scaling above 1080p. Keep the larger text at 720p and ease it down for smaller windows.
        const float height = ImGui::GetIO().DisplaySize.y;
        ImGui::PushFont(overlay.menu_font(), std::clamp(kMenuTextSize * height / 720.0f, 16.0f, kMenuTextSize));
        for (const auto& entry : colors) ImGui::PushStyleColor(entry.index, entry.color);
        ImGui::PushStyleVar(ImGuiStyleVar_WindowBorderSize, std::max(1.0f, px(1.0f)));
        ImGui::PushStyleVar(ImGuiStyleVar_FrameBorderSize, std::max(1.0f, px(1.0f)));
        ImGui::PushStyleVar(ImGuiStyleVar_FramePadding, ImVec2(px(9), px(5)));
    }

    ~MenuStyle() {
        ImGui::PopStyleVar(3);
        ImGui::PopStyleColor(static_cast<int>(std::size(colors)));
        ImGui::PopFont();
    }

private:
    struct Entry { ImGuiCol index; ImVec4 color; };
    static constexpr Entry colors[] = {
        {ImGuiCol_Text, menu_color(0xf4ead2)},
        {ImGuiCol_TextDisabled, menu_color(0xbac9cd)},
        {ImGuiCol_WindowBg, menu_color(0x142b39, 0.98f)},
        {ImGuiCol_PopupBg, menu_color(0x162f3c)},
        {ImGuiCol_Border, menu_color(0x657f8a)},
        {ImGuiCol_FrameBg, menu_color(0x203f50)},
        {ImGuiCol_FrameBgHovered, menu_color(0x2e5364)},
        {ImGuiCol_FrameBgActive, menu_color(0x375f70)},
        {ImGuiCol_Button, menu_color(0x284b5d)},
        {ImGuiCol_ButtonHovered, menu_color(0x395e70)},
        {ImGuiCol_ButtonActive, menu_color(0x456e7d)},
        {ImGuiCol_Header, menu_color(0x274756)},
        {ImGuiCol_HeaderHovered, menu_color(0x375d69)},
        {ImGuiCol_HeaderActive, menu_color(0x456e7d)},
        {ImGuiCol_Tab, menu_color(0x203c4c)},
        {ImGuiCol_TabHovered, menu_color(0x375d69)},
        {ImGuiCol_TabSelected, menu_color(0x345568)},
        {ImGuiCol_TabSelectedOverline, kAccent},
        {ImGuiCol_TabDimmed, menu_color(0x1e3a49)},
        {ImGuiCol_TabDimmedSelected, menu_color(0x2c4b5a)},
        {ImGuiCol_TabDimmedSelectedOverline, menu_color(0xb59c68)},
        {ImGuiCol_Separator, menu_color(0x536f7a)},
        {ImGuiCol_CheckMark, kAccent},
        {ImGuiCol_SliderGrab, menu_color(0xc9ab70)},
        {ImGuiCol_SliderGrabActive, kAccent},
        {ImGuiCol_NavCursor, kAccent},
        {ImGuiCol_TextSelectedBg, menu_color(0x436d7d, 0.9f)},
        {ImGuiCol_ScrollbarBg, menu_color(0x132936)},
        {ImGuiCol_ScrollbarGrab, menu_color(0x496773)},
        {ImGuiCol_ScrollbarGrabHovered, menu_color(0x587a87)},
        {ImGuiCol_ScrollbarGrabActive, menu_color(0x728e96)},
    };
};

void notify(Menu& m, const std::string& text, bool err = false) {
    m.notice = tr(text.c_str());
    m.notice_err = err;
    m.notice_until = ImGui::GetTime() + (err ? 8.0 : 4.0);
}

std::string ini_now(const IniKey& k) { return config_get_str(k.sec, k.key, k.def); }
bool ini_env(const IniKey& k) { return std::strcmp(config_source(k.sec, k.key), "env") == 0; }
const std::string& ini_boot(Menu& m, const IniKey& k) {
    const std::string id = std::string(k.sec) + "." + k.key;
    auto it = m.boot_ini.find(id);
    if (it == m.boot_ini.end()) it = m.boot_ini.emplace(id, ini_now(k)).first;
    return it->second;
}
bool ini_pending(Menu& m, const IniKey& k) { return k.restart && canonical_ini(k, ini_now(k)) != canonical_ini(k, ini_boot(m, k)); }

void ini_put(Menu& m, const IniKey& k, const std::string& value) {
    ini_boot(m, k);   // the value in force is known before the first write
    std::string err;
    if (config_write(k.sec, k.key, value, &err)) {
        NXLOG_I(kTag, "[%s] %s = %s written to %s%s", k.sec, k.key, value.c_str(), config_file_path().c_str(),
                k.restart ? " (applies on restart)" : "");
        notify(m, std::string(tr("Saved")) + " [" + k.sec + "] " + k.key + " = " + value +
                      (k.restart ? std::string("  ") + tr("(applies on restart)") : std::string()));
    } else {
        NXLOG_W(kTag, "cannot write [%s] %s: %s", k.sec, k.key, err.c_str());
        notify(m, std::string(tr("Could not save")) + " [" + k.sec + "] " + k.key + ": " + err, true);
    }
}

void apply(UiHost& host, Menu& m) { host.apply(m.edit); }

// ---- widgets: a two-column table of rows, label left, the control right ----------------------------------------------------------------
enum class When { Live, Restart, Info };

// ImGui reads a key's state at io.KeysData[key - ImGuiKey_NamedKey_BEGIN] without a range check (asserts are off in this build), so
// ImGuiKey_None must never reach IsKeyPressed: it read 8 KiB before the ImGui context, and crashed when that page was not mapped.
bool pressed(ImGuiKey a, ImGuiKey b) { return ImGui::IsKeyPressed(a, true) || ImGui::IsKeyPressed(b, true); }

// Left / right on the focused, not held, row: -1 / +1, and the cursor stays where it is.
int step_dir() {
    if (!ImGui::IsItemFocused() || ImGui::IsItemActive()) return 0;
    int d = 0;
    if (pressed(ImGuiKey_GamepadDpadLeft, ImGuiKey_LeftArrow)) d = -1;
    else if (pressed(ImGuiKey_GamepadDpadRight, ImGuiKey_RightArrow)) d = 1;
    if (d) ImGui::NavMoveRequestCancel();
    return d;
}

// Called after each row's control.
void after_item(Menu& m) {
    // The first control of a tab switched to with L / R takes the gamepad cursor. FocusItem only moves the cursor there:
    // SetKeyboardFocusHere would also activate it, which turns a slider into a text box, and L / R wait while a control is active.
    if (m.focus_first && m.tab == m.focus_tab && !(ImGui::GetItemFlags() & ImGuiItemFlags_Disabled)) {
        ImGui::FocusItem();
        ImGui::SetNavCursorVisible(true);   // A acts on the focused row only while the cursor shows
        m.focus_first = false;
    }
    if (ImGui::IsItemHovered(ImGuiHoveredFlags_AllowWhenDisabled) || ImGui::IsItemFocused()) m.help = m.row_help;
}

bool begin_rows(const char* id) {
    if (!ImGui::BeginTable(id, 2, ImGuiTableFlags_SizingStretchProp | ImGuiTableFlags_PadOuterX)) return false;
    ImGui::TableSetupColumn("##label", ImGuiTableColumnFlags_WidthStretch, 0.42f);
    ImGui::TableSetupColumn("##value", ImGuiTableColumnFlags_WidthStretch, 0.58f);
    return true;
}
void end_rows() { ImGui::EndTable(); }

void section(const char* title) {
    ImGui::Spacing();
    ImGui::PushStyleColor(ImGuiCol_Text, kAccent);
    ImGui::SeparatorText(tr(title));
    ImGui::PopStyleColor();
}

// A collapsible section header. Pass tr("Title") so check_menu_translations.py tracks every title.
bool collapsible_section(Menu& m, const char* translated_title, const char* id, bool default_open = false) {
    ImGui::Spacing();
    ImGui::PushStyleColor(ImGuiCol_Text, kAccent);
    char buf[128];
    std::snprintf(buf, sizeof buf, "%s###%s", translated_title, id);
    const bool open = ImGui::CollapsingHeader(buf, default_open ? ImGuiTreeNodeFlags_DefaultOpen : 0);
    ImGui::PopStyleColor();
    m.row_help.clear();
    after_item(m);
    return open;
}

// Starts a row: the label (with a "restart" tag for what applies at the next start), then the control's cell, full width.
void row(Menu& m, const char* label, When when, const char* help) {
    ImGui::TableNextRow();
    ImGui::TableSetColumnIndex(0);
    ImGui::AlignTextToFramePadding();
    const char* text = tr(label);
    const float label_width = ImGui::GetContentRegionAvail().x;
    nxrt::gfx::text_wrapped("%s", text);
    if (when == When::Restart) {
        const char* restart = tr("restart");
        if (ImGui::CalcTextSize(text).x + ImGui::GetStyle().ItemSpacing.x + ImGui::CalcTextSize(restart).x <= label_width) ImGui::SameLine();
        ImGui::TextColored(kRestartTag, "%s", restart);
        if (ImGui::IsItemHovered()) ImGui::SetTooltip("%s", tr("Applies on restart: the game reads this once, when it starts."));
    }
    ImGui::TableSetColumnIndex(1);
    ImGui::SetNextItemWidth(-FLT_MIN);
    m.row_help = help ? help : "";
}

// Under a restart-only control: what runs until the restart.
void pending_note(bool pending, const std::string& running) {
    if (!pending) return;
    ImGui::TextColored(kOrange, tr("Applies on restart (running: %s)"), running.empty() ? tr("default") : tr(running.c_str()));
}

// A value row that is set by an environment variable: shown, locked.
bool env_locked(const IniKey& k) {
    if (!ini_env(k)) return false;
    ImGui::TextDisabled(tr("%s (set by %s)"), ini_now(k).c_str(), config_env_name(k.sec, k.key).c_str());
    return true;
}

// A list. *idx may be -1 (a value no entry holds): `other` is shown then. Left / right step through the entries.
bool combo(Menu& m, const char* id, int* idx, const char* const* names, int n, const char* other = "Custom",
           bool other_is_text = false) {  // tr() at the sites
    bool changed = false;
    const char* preview = *idx >= 0 && *idx < n ? tr(names[*idx]) : other_is_text ? other : tr(other);
    if (ImGui::BeginCombo(id, preview, ImGuiComboFlags_HeightLarge)) {
        for (int i = 0; i < n; ++i) {
            const bool sel = i == *idx;
            if (ImGui::Selectable(tr(names[i]), sel) && !sel) {
                *idx = i;
                changed = true;
            }
            if (sel) ImGui::SetItemDefaultFocus();
        }
        ImGui::EndCombo();
    }
    after_item(m);
    if (const int d = step_dir()) {
        const int to = std::clamp((*idx < 0 ? 0 : *idx) + d, 0, n - 1);
        if (to != *idx) {
            *idx = to;
            changed = true;
        }
    }
    return changed;
}

bool check(Menu& m, const char* id, bool* v) {
    bool changed = ImGui::Checkbox(id, v);
    after_item(m);
    if (const int d = step_dir()) {
        const bool to = d > 0;
        if (to != *v) {
            *v = to;
            changed = true;
        }
    }
    return changed;
}

// A slider; true when the value is to be applied (released after a drag, or stepped with left / right). *dragging: it moved this frame.
bool slider(Menu& m, const char* id, double* v, double lo, double hi, double step, const char* fmt, bool* dragging = nullptr,
            ImGuiSliderFlags flags = 0) {
    float f = static_cast<float>(*v);
    const bool moved = ImGui::SliderFloat(id, &f, static_cast<float>(lo), static_cast<float>(hi), fmt, flags | ImGuiSliderFlags_AlwaysClamp);
    after_item(m);
    if (moved) *v = f;
    bool commit = ImGui::IsItemDeactivatedAfterEdit();
    if (const int d = step_dir()) {
        const double to = std::clamp(std::round((*v + d * step) / step) * step, lo, hi);
        if (to != *v) {
            *v = to;
            commit = true;
        }
    }
    if (dragging) *dragging = moved;
    return commit;
}

// A slider whose 0 means "auto" (zero_label) and whose other values start at lo: 1 .. lo-1 becomes lo, except when the value came down
// from lo or above (a step left from the minimum), which goes to 0, so 0 is reachable with a gamepad or the keyboard too.
bool zero_or_min_slider(Menu& m, const char* id, double* v, double lo, double hi, double step, const char* zero_label) {
    const double before = *v;
    if (!slider(m, id, v, 0, hi, step, *v <= 0 ? tr(zero_label) : tr("%.0f nits"))) return false;
    if (*v > 0 && *v < lo) *v = before >= lo && *v < before ? 0 : lo;
    return true;
}

bool islider(Menu& m, const char* id, int* v, int lo, int hi, int step, const char* fmt) {
    int x = *v;
    const bool moved = ImGui::SliderInt(id, &x, lo, hi, fmt, ImGuiSliderFlags_AlwaysClamp);
    after_item(m);
    if (moved) *v = x;
    bool commit = ImGui::IsItemDeactivatedAfterEdit();
    if (const int d = step_dir()) {
        const int to = std::clamp(*v + d * step, lo, hi);
        if (to != *v) {
            *v = to;
            commit = true;
        }
    }
    return commit;
}

bool button(Menu& m, const char* label) {
    const bool b = ImGui::Button(tr(label));
    after_item(m);
    return b;
}

// A fefw.ini list row: the entries' values in `vals`, the label of the running value when it is pending. Returns true when changed.
bool ini_combo_row(Menu& m, const IniKey& k, const char* label, const char* help, const char* const* names, const char* const* vals, int n,
                   const char* other = "Custom (set in the ini)") {
    row(m, label, k.restart ? When::Restart : When::Live, help);
    if (env_locked(k)) return false;
    const std::string now = canonical_ini(k, ini_now(k));
    int idx = -1;
    for (int i = 0; i < n; ++i)
        if (canonical_ini(k, vals[i]) == now) idx = i;
    ImGui::PushID(k.key);
    const bool changed = combo(m, "##v", &idx, names, n, other);
    if (changed) ini_put(m, k, vals[idx]);
    ImGui::PopID();
    if (k.restart && ini_pending(m, k)) {
        const std::string boot = canonical_ini(k, ini_boot(m, k));
        std::string running = ini_boot(m, k);
        for (int i = 0; i < n; ++i)
            if (canonical_ini(k, vals[i]) == boot) running = names[i];
        pending_note(true, running);
    }
    return changed;
}

// ---- Display ----------------------------------------------------------------------------------------------------------------------------
constexpr const char* kWindowModeNames[] = {"Borderless fullscreen", "Windowed", "Exclusive fullscreen"};
constexpr const char* kWindowModeKeys[] = {"borderless", "windowed", "exclusive"};
constexpr int kSizes[][2] = {{1280, 720}, {1600, 900}, {1920, 1080}, {2560, 1440}, {3840, 2160}, {2560, 1080}, {3440, 1440}, {5120, 1440}};
constexpr const char* kSizeNames[] = {"1280 x 720",          "1600 x 900",          "1920 x 1080",         "2560 x 1440",
                                      "3840 x 2160",         "2560 x 1080 (21:9)",  "3440 x 1440 (21:9)",  "5120 x 1440 (32:9)"};
constexpr int kSizeCount = static_cast<int>(std::size(kSizeNames));
constexpr const char* kCornerNames[] = {"Top left", "Top right", "Bottom left", "Bottom right"};
constexpr const char* kDetailNames[] = {"Frame rate", "Frame rate and frame time", "Plus 1% low and the worst frame"};
constexpr const char* kScaleNames[] = {"Bilinear (plain)", "FSR 1 (AMD, sharpened)", "NIS (NVIDIA Image Scaling)"};
constexpr extras::UpscaleMode kScaleModes[] = {extras::UpscaleMode::Off, extras::UpscaleMode::Fsr1, extras::UpscaleMode::Nis};

constexpr const char* kOutputNames[] = {"1280 x 720",        "1920 x 1080",       "2560 x 1440 (console)", "3840 x 2160 (4K)",
                                        "2560 x 1080 (21:9)", "3440 x 1440 (21:9)", "5120 x 1440 (32:9)",    "Window size at start"};
constexpr const char* kOutputVals[] = {"720p", "1080p", "1440p", "2160p", "2560x1080", "3440x1440", "5120x1440", "window"};
constexpr int kOutputCount = static_cast<int>(std::size(kOutputVals));
constexpr const char* kWideNames[] = {"Auto (non-16:9 outputs)", "Off (stretch 16:9)"};
constexpr const char* kWideVals[] = {"auto", "off"};
constexpr const char* kWideHudNames[] = {"16:9 (centred, default)", "21:9", "Full width"};
constexpr const char* kWideHudVals[] = {"16:9", "21:9", "wide"};

void refresh_monitors(Menu& m) {
    const double now = ImGui::GetTime();
    if (now - m.monitors_at < 2.0) return;
    m.monitors_at = now;
    m.monitors.clear();
    const int n = platform::display_count();
    for (int i = 1; i <= n; ++i) {
        char buf[192];
        if (platform::display_name(i, buf, sizeof buf)) m.monitors.emplace_back(buf);
    }
}

void display_page(UiHost& host, Menu& m, const play::LiveStatus& live) {
    play::DisplaySettings& d = m.edit.display;
    section("Window");
    if (begin_rows("win")) {
        row(m, "Window mode", When::Live, "Borderless fullscreen keeps the desktop resolution and switches at once; exclusive takes over the display. Alt+Enter flips windowed and fullscreen.");
        int mode = 0;
        for (int i = 0; i < 3; ++i)
            if (d.window_mode == kWindowModeKeys[i]) mode = i;
        if (combo(m, "##wm", &mode, kWindowModeNames, 3)) {
            d.window_mode = kWindowModeKeys[mode];
            apply(host, m);
        }

        refresh_monitors(m);
        row(m, "Monitor", When::Live, "The display the window moves to; the fullscreen modes use it.");
        {
            std::vector<const char*> names = {"Automatic (where the window is)"};
            for (const std::string& s : m.monitors) names.push_back(s.c_str());
            int idx = d.monitor <= static_cast<int>(m.monitors.size()) ? d.monitor : -1;
            if (combo(m, "##mon", &idx, names.data(), static_cast<int>(names.size()), "Not connected")) {
                d.monitor = idx;
                apply(host, m);
            }
        }

        row(m, "Window size", When::Live, "The client size in windowed mode. It changes at once while windowed; in fullscreen it is the size the window goes back to.");
        int sz = -1;
        for (int i = 0; i < kSizeCount; ++i)
            if (kSizes[i][0] == d.width && kSizes[i][1] == d.height) sz = i;
        char custom[48];
        std::snprintf(custom, sizeof custom, "%d x %d", d.width, d.height);
        if (combo(m, "##ws", &sz, kSizeNames, kSizeCount, custom, true)) {
            d.width = kSizes[sz][0];
            d.height = kSizes[sz][1];
            apply(host, m);
        }

        row(m, "Keep aspect ratio (letterbox)", When::Live, "Preserves the game's aspect ratio with letterboxing. Off stretches the picture to fill the window.");
        if (check(m, "##ka", &d.keep_aspect)) apply(host, m);
        end_rows();
    }
    ImGui::TextDisabled(tr("Now: %s, %d x %d, %.2f Hz display, present mode %s"), tr(live.window_mode), live.width, live.height,
                        static_cast<double>(live.refresh_hz), live.present_mode);

    section("Resolution");
    if (begin_rows("res")) {
        const IniKey& out = *ini_key("fefw", "output");
        {
            const std::string cur = canonical_ini(out, ini_now(out));
            row(m, "Output resolution", When::Restart,
                "The size the game renders its picture, UI and post effects at (its DLSS output). Up to 3840 x 2160 at 16:9, or "
                "5120 x 2160 for wider shapes, which need Ultrawide. The window scales it (Display > Scaling to the window).");
            if (!env_locked(out)) {
                int idx = -1;
                for (int i = 0; i < kOutputCount; ++i)
                    if (cur == kOutputVals[i]) idx = i;
                const std::string other = std::string(tr("Custom")) + ": " + ini_now(out);
                if (combo(m, "##out", &idx, kOutputNames, kOutputCount, other.c_str(), true)) ini_put(m, out, kOutputVals[idx]);
                if (ini_pending(m, out)) {
                    const std::string boot = canonical_ini(out, ini_boot(m, out));
                    std::string running = ini_boot(m, out);
                    for (int i = 0; i < kOutputCount; ++i)
                        if (boot == kOutputVals[i]) running = kOutputNames[i];
                    pending_note(true, running);
                }
            }
        }
        const bool uw_allowed = output_allows_ultrawide(ini_now(out));
        const IniKey& uw = *ini_key("fefw", "ultrawide");
        ImGui::BeginDisabled(!uw_allowed);
        ini_combo_row(m, uw, "Ultrawide",
                      uw_allowed
                          ? "An output wider than 16:9 (21:9, 32:9, or a wide window with Output resolution = Window size at start) widens the 3D view and "
                            "keeps the menus, HUD, text and movies in the centred 16:9 area, after Kompas9's ultrawide patch. A narrower output "
                            "(16:10) gets the 16:9 picture letterboxed. Off: the game's 16:9 picture is stretched to a wide output."
                          : "Only applies to non-16:9 outputs (21:9, 32:9, 16:10, or Window size at start).",
                      kWideNames, kWideVals, 2);
        ImGui::EndDisabled();
        const bool hud_allowed = output_allows_wide_hud(ini_now(out)) && canonical_ini(uw, ini_now(uw)) != "off";
        ImGui::BeginDisabled(!hud_allowed);
        ini_combo_row(m, *ini_key("fefw", "ultrawide_hud"), "Ultrawide HUD",
                      hud_allowed
                          ? "How wide the gameplay HUD (minimap, date, controls, battle and world-map corner widgets) spreads on an ultrawide output. "
                            "16:9 keeps everything centred (required for mouse-clicking corner HUD items). 21:9 reaches the edges on 21:9 screens and "
                            "caps 32:9 HUDs to 21:9. Full width pushes HUD corners to the edges of any ultrawide output. Menus, dialogue and movies stay 16:9."
                          : "Needs Ultrawide on with a wide output.",
                      kWideHudNames, kWideHudVals, 3);
        ImGui::EndDisabled();
        end_rows();
    }
    const WideInfo wi = wide_info();
    if (wi.active) {
        const int ui_w = static_cast<int>(std::lround(wi.out_h * 16.0 / 9.0));
        if (wi.hud_k > 1.001f) {
            const int hud_w = static_cast<int>(std::lround(wi.out_h * 16.0 / 9.0 * static_cast<double>(wi.hud_k)));
            ImGui::TextDisabled(tr("Ultrawide now: %d x %d, %.2fx a 16:9 picture's width; menus in %d x %d, HUD in %d x %d"), wi.out_w, wi.out_h,
                                static_cast<double>(wi.k), ui_w, wi.out_h, hud_w, wi.out_h);
        } else {
            ImGui::TextDisabled(tr("Ultrawide now: %d x %d, %.2fx a 16:9 picture's width; UI in the centred %d x %d"), wi.out_w, wi.out_h,
                                static_cast<double>(wi.k), ui_w, wi.out_h);
        }
    }

    section("Scaling to the window");
    if (begin_rows("scale")) {
        extras::UpscaleSettings& u = m.edit.extras.upscale;
        row(m, "Filter", When::Live,
            "How the game's output (Display > Output resolution) is scaled to the window when they differ. FSR 1 and NIS sharpen while they enlarge; "
            "a smaller window is always averaged.");
        int idx = -1;
        for (int i = 0; i < 3; ++i)
            if (u.mode == kScaleModes[i]) idx = i;
        if (combo(m, "##flt", &idx, kScaleNames, 3, "Other (set in controls.ini)")) {
            u.mode = kScaleModes[idx];
            apply(host, m);
        }
        if (u.mode == extras::UpscaleMode::Fsr1 || u.mode == extras::UpscaleMode::Nis) {
            row(m, "Sharpness", When::Live, "1 is the sharpest.");
            if (slider(m, "##shp", &u.sharpness, 0.0, 1.0, 0.05, "%.2f")) apply(host, m);
        }
        end_rows();
    }
}

// ---- Graphics ---------------------------------------------------------------------------------------------------------------------------
constexpr const char* kRatioNames[] = {"33% (ultra performance)", "50% (performance / console)", "59% (balanced)", "67% (quality)",
                                       "75%",                     "85%",                         "100% (native, sharpest)"};
constexpr const char* kRatioVals[] = {"0.33", "0.5", "0.59", "0.67", "0.75", "0.85", "1.0"};
constexpr int kRatioCount = static_cast<int>(std::size(kRatioVals));
constexpr const char* kShadowNames[] = {"1024", "1536", "2048 (console)", "3072", "4096", "6144", "8192"};
constexpr const char* kShadowVals[] = {"1024", "1536", "2048", "3072", "4096", "6144", "8192"};
constexpr int kShadowCount = static_cast<int>(std::size(kShadowVals));
constexpr const char* kQualityNames[] = {"Docked (console)", "Handheld (lighter)"};
constexpr const char* kQualityVals[] = {"docked", "handheld"};
constexpr const char* kReflectionNames[] = {"Full", "Reduced (8 rays, a little grainier)", "Off"};
constexpr const char* kReflectionVals[] = {"full", "reduced", "off"};
constexpr const char* kDetailOnOffNames[] = {"On", "Off"};
constexpr const char* kDetailOnOffVals[] = {"1", "0"};
constexpr const char* kDetailLevelNames[] = {"Full", "Reduced"};
constexpr const char* kDetailLevelVals[] = {"full", "reduced"};
constexpr const char* kPresetNames[] = {"Low", "Medium (console)", "High", "Ultra"};
static_assert(std::size(kPresetNames) == kGraphicsPresetCount);
constexpr const char* kUpscalerNames[] = {"TAAU (built in, temporal)", "NVIDIA DLSS (RTX, Streamline)", "AMD FSR (3 / 4, FidelityFX)",
                                          "Intel XeSS (DP4a)", "Auto (DLSS, XeSS, FSR, TAAU)"};
constexpr const char* kUpscalerVals[] = {"taau", "dlss", "fsr3", "xess", "auto"};
constexpr int kUpscalerCount = static_cast<int>(std::size(kUpscalerVals));
constexpr const char* kFgNames[] = {"Off", "NVIDIA DLSS Frame Generation (RTX 40 or newer)", "AMD FSR 3 frame generation"};
constexpr const char* kFgVals[] = {"0", "dlss", "fsr3"};
constexpr const char* kHdrModeNames[] = {"Off", "Auto", "On", "Native"};
constexpr const char* kHdrFormatNames[] = {"Auto", "HDR10", "scRGB"};

// The output size an [fefw] output value means (0 x 0: handheld config's own), as fefw_res.cpp works it out: a window is fitted to 16:9 unless
// it is wider and ultrawide is on; with ultrawide on a narrower size gets 16:9 inside it.
void output_size(const std::string& v, bool wide, int* w, int* h) {
    *w = *h = 0;
    const std::string o = lower(v);
    if (o == "720p") *w = 1280, *h = 720;
    else if (o == "1080p") *w = 1920, *h = 1080;
    else if (o == "1440p" || ((o == "console" || o.empty()) && !handheld_mode())) *w = 2560, *h = 1440;
    else if (o == "2160p" || o == "4k") *w = 3840, *h = 2160;
    else if (o == "window") {
        platform::pixel_size(w, h);
        if (*w > 0 && *h > 0 && !(wide && wide_aspect(*w, *h))) {
            const int fw = std::min(*w, *h * 16 / 9);
            *w = fw & ~1;
            *h = (fw * 9 / 16) & ~1;
        }
    } else std::sscanf(o.c_str(), "%dx%d", w, h);
    if (wide && *w > 0 && *h > 0 && static_cast<double>(*w) * 9.0 * 1.01 < static_cast<double>(*h) * 16.0) *h = (*w * 9 / 16) & ~1;
    res_fit_output(w, h, wide);
}

void upscaling_group(Menu& m) {
    section("Upscaling");
    if (begin_rows("ups")) {
        const IniKey& up = *ini_key("dlss", "upscaler");
        ini_combo_row(m, up, "Upscaler",
                      "What answers the game's DLSS calls. TAAU needs nothing; DLSS needs an RTX GPU and the Streamline DLLs ([upscale] dlss_dll); "
                      "FSR runs on any GPU with AMD's FidelityFX DLLs (upscalers\\fsr next to the launcher, or [upscale] fsr_dll; uses FSR 4 on supported AMD GPUs and FSR 3 elsewhere); "
                      "XeSS runs on any GPU with DP4a (best on Intel Arc) and needs libxess.dll (upscalers\\xess next to the launcher, or "
                      "[upscale] xess_dll). One that cannot run falls back to TAAU and the log names the missing file.",
                      kUpscalerNames, kUpscalerVals, kUpscalerCount);
        const std::string u = canonical_ini(up, ini_now(up));
        if (u == "dlss" || u == "auto") {
            const IniKey& pk = *ini_key("dlss", "preset");
            if (ini_combo_row(m, pk, "DLSS model",
                              "The neural network DLSS runs. The transformer models (K, J, L, M) look best; L and M are the second generation, M the faster "
                              "of them. Default lets the DLSS file decide (K at full render size). A DLSS file without the chosen model uses its default. "
                              "Applies at once.",
                              std::array<const char*, 5>{"Default (the DLSS file decides)", "K (transformer)", "J (transformer)", "L (transformer, 2nd generation)",
                                                         "M (transformer, 2nd generation, faster)"}.data(),
                              std::array<const char*, 5>{"default", "k", "j", "l", "m"}.data(), 5)) {
                extras::set_dlss_preset(std::max(0, extras::dlss_preset_from_word(ini_now(pk))));
            }
        }
        if (u == "fsr3")
            ini_combo_row(m, *ini_key("dlss", "sharpness"), "FSR sharpening", nullptr,
                          std::array<const char*, 5>{"Off", "0.25", "0.5", "0.75", "1 (sharpest)"}.data(),
                          std::array<const char*, 5>{"0", "0.25", "0.5", "0.75", "1"}.data(), 5);
        if (u == "taau" || u.empty())
            ini_combo_row(m, *ini_key("dlss", "history_weight"), "TAAU history",
                          "How much of the history TAAU keeps: higher is smoother and slower to follow change.",
                          std::array<const char*, 5>{"6 (sharper in motion)", "8", "12 (default)", "16", "24 (smoother)"}.data(),
                          std::array<const char*, 5>{"6", "8", "12", "16", "24"}.data(), 5);

        ini_combo_row(m, *ini_key("fefw", "render_ratio"), "Render scale",
                      "The 3D render size per side as a share of the output resolution (Display > Output resolution); the upscaler fills the rest. "
                      "100% renders at the output size and only anti-aliases.",
                      kRatioNames, kRatioVals, kRatioCount);
        const IniKey& fixed = *ini_key("fefw", "render");
        if (!ini_now(fixed).empty() || ini_pending(m, fixed)) {
            row(m, "Fixed render size", When::Restart, "[fefw] render = WxH wins over the render scale. Clear it to use the scale.");
            if (!env_locked(fixed)) {
                ImGui::AlignTextToFramePadding();
                ImGui::TextUnformatted(ini_now(fixed).empty() ? tr("(cleared)") : ini_now(fixed).c_str());
                if (!ini_now(fixed).empty()) {
                    ImGui::SameLine();
                    if (button(m, "Clear##render")) ini_put(m, fixed, "");
                }
                pending_note(ini_pending(m, fixed), ini_boot(m, fixed));
            }
        }
        end_rows();
    }
    // Live internal -> output resolution preview (matches fefw_res.cpp thirds snapping and pool cap)
    int ow = 0, oh = 0;
    const bool wide_next = lower(ini_now(*ini_key("fefw", "ultrawide"))) != "off";
    output_size(ini_now(*ini_key("fefw", "output")), wide_next, &ow, &oh);
    double ratio = std::atof(ini_now(*ini_key("fefw", "render_ratio")).c_str());
    for (const double f : {1.0 / 3.0, 2.0 / 3.0})
        if (std::fabs(ratio - f) < 0.006) ratio = f;
    if (ow > 0 && oh > 0 && ini_now(*ini_key("fefw", "render")).empty()) {
        int rw = ratio > 0 ? std::clamp(2 * static_cast<int>(std::lround(ow * std::clamp(ratio, 0.25, 1.0) / 2)), 64, ow) : (ow + 1) / 2;
        int rh = ratio > 0 ? std::clamp(2 * static_cast<int>(std::lround(oh * std::clamp(ratio, 0.25, 1.0) / 2)), 64, oh) : (oh + 1) / 2;
        const bool capped = !res_rt_pool_extended() && static_cast<int64_t>(ow) * oh > 2560 * 1440 && (rw > (ow + 1) / 2 || rh > (oh + 1) / 2);
        if (capped) rw = (ow + 1) / 2, rh = (oh + 1) / 2;
        ImGui::TextDisabled(tr("Next start: %d x %d rendered into %d x %d%s%s"), rw, rh, ow, oh,
                            capped ? (std::string(" ") + tr("(above 1440p the game's render-target pool holds half per side at most)")).c_str() : "",
                            wide_next && wide_aspect(ow, oh) ? tr(", ultrawide") : "");
    }
    const render_status::Snapshot rs = render_status::snapshot();
    const char* in_use = rs.seen && rs.detail[0] ? rs.detail : nvn::be::dlss_upscaler_in_use();
    ImGui::TextDisabled(tr("Running: %s. Files found: DLSS %s, FSR %s, XeSS %s."), in_use ? in_use : tr("no DLSS call yet"),
                        extras::temporal_dlss_available() ? tr("yes") : tr("no"), extras::temporal_ffx_available() ? tr("yes") : tr("no"),
                        extras::temporal_xess_available() ? tr("yes") : tr("no"));
}

void hdr_group(UiHost& host, Menu& m) {
    extras::HdrSettings& h = m.edit.extras.hdr;
    section("HDR");
    if (begin_rows("hdr")) {
        row(m, "HDR output", When::Restart, "Off keeps SDR; Auto uses HDR when the display and system offer it; On runs the HDR pipeline anyway; Native uses the levels the game declares for an HDR TV.");
        int mode = static_cast<int>(h.mode);
        if (combo(m, "##hm", &mode, kHdrModeNames, 4)) {
            h.mode = static_cast<extras::HdrMode>(mode);
            apply(host, m);
        }
        pending_note(h.mode != m.boot.extras.hdr.mode, kHdrModeNames[static_cast<int>(m.boot.extras.hdr.mode)]);
        if (h.mode == extras::HdrMode::Off) {   // HDR off: only the switch itself; the rest shows again once it is picked
            end_rows();
            return;
        }
        row(m, "Signal", When::Restart, "HDR10 or scRGB; Auto picks HDR10 when the display offers it.");
        int fmt = static_cast<int>(h.format);
        if (combo(m, "##hf", &fmt, kHdrFormatNames, 3)) {
            h.format = static_cast<extras::HdrFormat>(fmt);
            apply(host, m);
        }
        pending_note(h.format != m.boot.extras.hdr.format, kHdrFormatNames[static_cast<int>(m.boot.extras.hdr.format)]);
        row(m, "Peak brightness", When::Live, "Nits of the brightest highlights; 0 = what the display reports.");
        if (zero_or_min_slider(m, "##pk", &h.peak_nits, 200, 4000, 50, "auto")) apply(host, m);
        row(m, "Game brightness", When::Live, "Nits of ordinary white; 0 = system SDR content brightness (203 without it).");
        if (zero_or_min_slider(m, "##pw", &h.paper_white_nits, 80, 500, 10, "auto")) apply(host, m);
        row(m, "Highlight boost", When::Live, "0 keeps the SDR look, 1 lets highlights reach the peak, 2 pushes them further.");
        if (slider(m, "##hb", &h.highlight_boost, 0.0, 2.0, 0.1, "%.2f")) apply(host, m);
        row(m, "UI brightness", When::Live, "Nits of white in menus, text and the HUD. Set to 0 to match game brightness. HDR output only.");
        if (zero_or_min_slider(m, "##ui", &h.ui_nits, 40, 500, 10, "same as game brightness")) apply(host, m);
        row(m, "Highlight saturation", When::Live, "0 = the game's highlights, which turn white as they brighten; higher keeps the scene's own colour in bright highlights (fire, magic, sunsets). Colours below game brightness stay the same.");
        if (slider(m, "##hs", &h.highlight_saturation, 0.0, 1.0, 0.05, "%.2f")) apply(host, m);
        row(m, "Hue preservation", When::Live, "0 = the game's tone curve, which shifts strong colours as they brighten (orange toward yellow, deep blue toward cyan). Higher keeps the scene's own hues through the whole range. HDR.");
        if (slider(m, "##hp", &h.hue_preserve, 0.0, 1.0, 0.05, "%.2f")) apply(host, m);
        row(m, "Wide colour", When::Restart, "HDR enhancement: keeps the colours the game itself renders beyond the standard range (it lights the scene in BT.2020), which SDR has to clip. Everything inside the standard range stays as in SDR. Off = SDR colours exactly.");
        if (check(m, "##wg", &h.wide_gamut)) apply(host, m);
        pending_note(h.wide_gamut != m.boot.extras.hdr.wide_gamut, m.boot.extras.hdr.wide_gamut ? "on" : "off");
        row(m, "Dither output", When::Live, "Adds very fine noise before the picture goes to the display, hiding faint steps in smooth dark gradients (night skies, fades).");
        if (check(m, "##dt", &h.dither)) apply(host, m);
        row(m, "Colour expansion", When::Live, "0 keeps the game's SDR colours exactly; higher pushes strongly saturated colours into the wider HDR range. Taste, not accuracy.");
        if (slider(m, "##ge", &h.gamut_expand, 0.0, 1.0, 0.05, "%.2f")) apply(host, m);
        end_rows();
    }
    const extras::HdrState hs = extras::hdr_state();
    ImGui::TextDisabled(tr("Now: HDR scene %s, swapchain %s, game brightness %.0f, peak %.0f nits; the display reports HDR: %s"), hs.scene_hdr ? tr("on") : tr("off"),
                        extras::output_kind_name(hs.output), static_cast<double>(hs.paper_white_nits), static_cast<double>(hs.peak_nits),
                        hs.display_hdr ? tr("yes") : tr("no"));
}

void grading_group(UiHost& host, Menu& m) {
    extras::HdrSettings& h = m.edit.extras.hdr;
    // The grade runs in the replacement HDR tone map only, so it shows with the HDR scene; in SDR Picture takes its place.
    if (extras::hdr_scene_active()) section("Scene grading");
    if (extras::hdr_scene_active() && begin_rows("grade")) {
        row(m, "Exposure", When::Live, "Brightness of the 3D scene before the tone map, in stops. 0 = the game's.");
        if (slider(m, "##ge", &h.grade_exposure, -2.0, 2.0, 0.1, "%+.1f")) apply(host, m);
        row(m, "Contrast", When::Live, "Scene contrast around mid grey, before the tone map. 1 = the game's.");
        if (slider(m, "##gc", &h.grade_contrast, 0.5, 1.5, 0.05, "%.2f")) apply(host, m);
        row(m, "Shadows", When::Live, "Above 1 lifts the scene below mid grey, below 1 deepens it. 1 = the game's.");
        if (slider(m, "##gsh", &h.grade_shadows, 0.5, 1.5, 0.05, "%.2f")) apply(host, m);
        row(m, "Highlights", When::Live, "Above 1 brightens the scene above mid grey, below 1 tames it. 1 = the game's.");
        if (slider(m, "##ghl", &h.grade_highlights, 0.5, 1.5, 0.05, "%.2f")) apply(host, m);
        row(m, "Saturation", When::Live, "Scene colour intensity before the tone map (the UI is not touched). 1 = the game's.");
        if (slider(m, "##gsa", &h.grade_saturation, 0.0, 2.0, 0.05, "%.2f")) apply(host, m);
        end_rows();
    }
    section("Post effects");
    if (begin_rows("post")) {
        row(m, "Bloom", When::Live, "Strength of the game's glow around bright lights. 1 = the game's, 0 = none. SDR and HDR.");
        if (slider(m, "##bl", &h.bloom, 0.0, 4.0, 0.05, "%.2f")) apply(host, m);
        row(m, "Sharpening", When::Live, "Strength of the game's own sharpening of the finished picture. 1 = the game's, 0 = none. SDR and HDR.");
        if (slider(m, "##sp", &h.sharpen, 0.0, 3.0, 0.05, "%.2f")) apply(host, m);
        row(m, "Motion blur", When::Live, "Strength of the game's camera motion blur. 1 = the game's, 0 = none, 2 = twice the blur length. SDR and HDR.");
        if (slider(m, "##mb", &h.motion_blur, 0.0, 2.0, 0.05, "%.2f")) apply(host, m);
        row(m, "Depth of field", When::Live, "Strength of the game's out-of-focus blur. 1 = the game's, 0 = everything sharp, 2 = a wider aperture: more blur, starting closer to the focus. SDR and HDR.");
        if (slider(m, "##df", &h.depth_of_field, 0.0, 2.0, 0.05, "%.2f")) apply(host, m);
        row(m, "Vignette", When::Live, "Strength of the darkened screen edges in the scenes that have one (the world map, some story scenes). 1 = the game's, 0 = none. SDR and HDR.");
        if (slider(m, "##vg", &h.vignette, 0.0, 2.0, 0.05, "%.2f")) apply(host, m);
        row(m, "Compare with the game", When::Live, "Testing aid: the left half of the screen as the game draws it, the right half with your scene grading, highlight saturation and sharpening (HDR needed for grading and highlight saturation).");
        if (check(m, "##cmp", &h.compare)) apply(host, m);
        end_rows();
    }
}

void picture_group(UiHost& host, Menu& m) {
    extras::PictureSettings& c = m.edit.extras.picture;
    section("Picture");
    if (begin_rows("pic")) {
        row(m, "Preset", When::Live, "Neutral is the game's own picture; Vivid adds a little contrast and colour.");
        int preset = c.neutral() ? 0 : -1;
        extras::PictureSettings vivid;
        extras::picture_preset("vivid", &vivid);
        if (c.contrast == vivid.contrast && c.saturation == vivid.saturation && c.black == vivid.black && c.gamma == vivid.gamma) preset = 1;
        constexpr const char* kPresets[] = {"Neutral", "Vivid"};
        if (combo(m, "##pp", &preset, kPresets, 2, "Custom")) {
            extras::picture_preset(preset == 0 ? "neutral" : "vivid", &c);
            extras::set_picture_live(c);
            apply(host, m);
        }
        struct S { const char* label; const char* id; double* v; double lo, hi, step; const char* fmt; const char* help; };
        const S rows[] = {{"Contrast", "##ct", &c.contrast, 0.5, 1.5, 0.05, "%.2f", "Spreads the tones from mid grey; 1 is the game's own."},
                          {"Saturation", "##sa", &c.saturation, 0.0, 2.0, 0.05, "%.2f", "Colour intensity; 0 is grey, 1 the game's own."},
                          {"Black level", "##bl", &c.black, -0.5, 0.25, 0.01, "%.2f", "Below 0 pulls dark tones to black, above 0 lifts them."},
                          {"Gamma", "##gm", &c.gamma, 0.5, 2.0, 0.05, "%.2f", "Mid-tone brightness: above 1 brightens."}};
        for (const S& s : rows) {
            row(m, s.label, When::Live, s.help);
            bool d = false;
            const bool commit = slider(m, s.id, s.v, s.lo, s.hi, s.step, s.fmt, &d);
            if (d || commit) extras::set_picture_live(c);   // shows while dragged
            if (commit) apply(host, m);
        }
        end_rows();
    }
}

// The tier a running render scale reads as, named the way the ratio list names it. The percent comes from the pass's own extents, so a
// hand-written render_ratio (0.7) or a resolution the game picked itself shows its nearest tier beside the exact percent.
const char* live_tier_name(int percent) {
    if (percent <= 0) return "unknown";
    if (percent >= 99) return "native (DLAA)";
    if (percent >= 67) return "quality";
    if (percent >= 59) return "balanced";
    if (percent >= 50) return "performance";
    if (percent >= 33) return "ultra performance";
    return "below ultra performance";
}

// Debug > Live render state (render_status.h): what ran, at which sizes, and whether frame generation really inserts frames. Read only:
// no row writes anything, and the snapshot is a plain copy taken here (the render thread publishes at most four times a second).
void live_status_group() {
    const render_status::Snapshot s = render_status::snapshot();
    // The same numbers in the log, once a second, while the page is open: what the rows say can be checked against the render thread's own
    // lines (nvn.dlss: network 2: first evaluation ...) without a screenshot.
    if (nxrt::log_enabled(nxrt::LogLevel::Debug)) {
        static uint64_t last = 0;
        const uint64_t now = FrameLimiter::now_ns();
        if (!last || now - last >= 1000000000ull) {
            last = now;
            const char* actual_raw = s.detail[0] ? s.detail : render_status::backend_name(s.actual);
            NXLOG_D(kTag,
                    "live render state: seen %d, upscaler %s -> %s (fallback %d)%s%s, render %dx%d -> %dx%d (%d%%), screen %dx%d, "
                    "frame generation %s (dlss %d, fsr3 %d), pause %s, status %u, %u game frames, %u shown, %u generated (%.1f -> %.1f fps), measured %d",
                    s.seen ? 1 : 0, render_status::backend_name(s.configured), actual_raw, s.fallback ? 1 : 0,
                    s.reason[0] ? ", reason: " : "", s.reason, s.render_w, s.render_h, s.output_w, s.output_h, s.percent, s.screen_w, s.screen_h,
                    render_status::framegen_name(s.fg), s.fg_dlss ? 1 : 0, s.fg_ffx ? 1 : 0, render_status::pause_name(s.pause), s.status,
                    s.game_frames, s.shown_frames, s.generated, s.game_fps, s.shown_fps, s.measured ? 1 : 0);
        }
    }
    section("Live render state");
    if (!s.seen && s.fg == render_status::FrameGen::Unknown) {
        ImGui::TextDisabled("%s", tr("Nothing has been rendered yet."));
        return;
    }
    if (s.seen) {
        // The backend that really ran, and the one the configuration asked for when they differ.
        const char* actual_label = s.detail[0] ? s.detail : tr(render_status::backend_name(s.actual));
        if (s.fallback)
            ImGui::Text(tr("Upscaler: %s -> %s (fell back)"), tr(render_status::backend_name(s.configured)), actual_label);
        else
            ImGui::Text(tr("Upscaler: %s (%s)"), actual_label,
                        s.configured == render_status::Backend::Auto ? tr("chosen by Auto") : tr("as configured"));
        if (s.fallback && s.reason[0]) nxrt::gfx::text_wrapped("%s", s.reason);
        // The pass's own extents: the input it upscaled and the output it wrote.
        if (s.output_w > 0)
            ImGui::Text(tr("Render %d x %d -> %d x %d (%d%%, %s)"), s.render_w, s.render_h, s.output_w, s.output_h, s.percent,
                        tr(live_tier_name(s.percent)));
        if (s.screen_w > 0 && (s.screen_w != s.output_w || s.screen_h != s.output_h))
            ImGui::Text(tr("Screen %d x %d"), s.screen_w, s.screen_h);
    }
    // Frame generation: the backend, its lifecycle, and the presents it counted in the last window.
    const char* backend = s.fg_dlss ? "DLSS Frame Generation" : s.fg_ffx ? tr("FSR 3 frame generation") : tr("none");
    ImGui::Text(tr("Frame generation: %s (%s)"), tr(render_status::framegen_name(s.fg)), backend);
    if (s.fg == render_status::FrameGen::Paused && s.pause != render_status::Pause::None)
        nxrt::gfx::text_wrapped(tr("Why it is paused: %s"), tr(render_status::pause_name(s.pause)));
    if (s.measured && s.game_frames > 0) {
        // Three separate numbers, because the backend's own count covers every present: the game's frames, what reached the display, and
        // the extra frames the difference proves.
        ImGui::Text(tr("Last window: %u game frames, %u frames shown, %u generated (%.1f -> %.1f fps)"), s.game_frames, s.shown_frames, s.generated,
                    s.game_fps, s.shown_fps);
        if (s.fg == render_status::FrameGen::Generating && s.generated == 0)
            ImGui::TextColored(kOrange, "%s", tr("Set up, but no extra frame was presented in the last window: not confirmed to be inserting frames."));
    } else if (s.fg == render_status::FrameGen::Ready) {
        ImGui::TextColored(kOrange, "%s", tr("Set up, actual frame insertion not confirmed yet."));
    }
    if (s.fg_dlss && s.status) ImGui::TextDisabled(tr("Streamline status %u"), s.status);
}

// Graphics preset: the seven keys of fefw_presets.h together; Custom when they hold anything else.
void preset_group(Menu& m) {
    section("Preset");
    if (!begin_rows("preset")) return;
    row(m, "Graphics preset", When::Restart,
        "Sets Render scale, the five Graphics detail settings below, and Effect profile (under Advanced) together. Low is for a slower GPU or a handheld PC; "
        "Medium is the console's picture; High and Ultra render sharper. Output resolution and the upscaler are not changed; a fixed render size is cleared.");
    int idx = graphics_preset_current();
    const IniKey& fixed = *ini_key("fefw", "render");
    // a key set by an environment variable wins over the file: a preset could not apply, so the row is locked and says which one
    const IniKey* locked = ini_env(fixed) ? &fixed : nullptr;
    for (int k = 0; k < kPresetKeyCount && !locked; ++k)
        if (ini_env(*ini_key("fefw", kPresetKeys[k]))) locked = ini_key("fefw", kPresetKeys[k]);
    if (locked) {
        ImGui::AlignTextToFramePadding();
        ImGui::TextDisabled(tr("%s ([fefw] %s is set by %s)"), tr(idx >= 0 ? kPresetNames[idx] : "Custom"), locked->key,
                            config_env_name(locked->sec, locked->key).c_str());
    } else if (combo(m, "##preset", &idx, kPresetNames, kGraphicsPresetCount)) {
        const GraphicsPreset& p = kGraphicsPresets[idx];
        const bool hh = handheld_mode();
        if (!ini_now(fixed).empty()) ini_put(m, fixed, "");
        for (int k = 0; k < kPresetKeyCount; ++k) {
            const IniKey& key = *ini_key("fefw", kPresetKeys[k]);
            if (!preset_detail::same(k, ini_now(key), p.values[k], hh)) ini_put(m, key, p.values[k]);
        }
        NXLOG_I(kTag, "graphics preset %s", p.name);
    }
    end_rows();
}

// [fefw] npc_distance (fefw_crowd.cpp): the hub crowd's model limit, display distance and draw budget
constexpr const char* kNpcNames[] = {"Console (1x)", "1.5x", "2x", "3x", "4x"};
constexpr const char* kNpcVals[] = {"1", "1.5", "2", "3", "4"};

void detail_group(Menu& m) {
    section("Graphics detail");
    if (!begin_rows("detail")) return;
    ini_combo_row(m, *ini_key("fefw", "shadow_size"), "Shadow resolution",
                  "Base resolution of the game's shadow maps. Larger is sharper and costs GPU time and video memory (2048 matches the docked console; 8192 uses about 1.3 GB extra).",
                  kShadowNames, kShadowVals, kShadowCount);
    ini_combo_row(m, *ini_key("fefw", "reflections"), "Reflections",
                  "Screen-space reflections on floors and water. Reduced takes 8 rays instead of 32 and mostly helps in the hubs.",
                  kReflectionNames, kReflectionVals, 3);
    ini_combo_row(m, *ini_key("fefw", "ambient_occlusion"), "Ambient occlusion",
                  "The soft shading in corners. Off saves GPU time everywhere, with flatter lighting.", kDetailOnOffNames, kDetailOnOffVals, 2);
    ini_combo_row(m, *ini_key("fefw", "crowd_detail"), "Crowd detail",
                  "Reduced: crowd characters switch to their simpler models twice as soon, lightening busy towns and battles.",
                  kDetailLevelNames, kDetailLevelVals, 2);
    ini_combo_row(m, *ini_key("fefw", "scenery_detail"), "Scenery detail",
                  "Reduced: scenery switches to its simpler versions at 60% of the distance (50 m becomes 30 m).", kDetailLevelNames,
                  kDetailLevelVals, 2);
    end_rows();
}

void graphics_advanced_group(Menu& m) {
    const IniKey& qk = *ini_key("fefw", "quality");
    const IniKey& nk = *ini_key("fefw", "npc_distance");
    const bool open_default = canonical_ini(qk, ini_now(qk)) != "docked" || canonical_ini(nk, ini_now(nk)) != "1";
    if (!collapsible_section(m, tr("Advanced"), "gfx_adv", open_default)) return;
    if (!begin_rows("gfx_adv_rows")) return;
    ini_combo_row(m, qk, "Effect profile",
                  "Chooses the game's docked or handheld effect profile. Handheld uses lighter post-processing effects for slower GPUs and is set automatically by the Low preset.",
                  kQualityNames, kQualityVals, 2);
    ini_combo_row(m, nk, "Hub NPC draw distance",
                  "Multiplies hub townspeople model limit (70), display distance (80 m), and draw budget (1x is the game default). Higher values reduce pop-in in towns at the cost of more CPU and memory.",
                  kNpcNames, kNpcVals, 5);
    end_rows();
}

void graphics_page(UiHost& host, Menu& m) {
    preset_group(m);
    upscaling_group(m);
    detail_group(m);
    graphics_advanced_group(m);
    hdr_group(host, m);
    grading_group(host, m);
    if (!extras::hdr_scene_active()) picture_group(host, m);   // SDR only: with HDR on, Scene grading takes its place
}

// ---- Frame rate -------------------------------------------------------------------------------------------------------------------------
constexpr int kFpsChoices[] = {-1, 0, 30, 60, 72, 90, 120, 144, 165, 240};
constexpr const char* kLatencyNames[] = {"Off", "Auto", "On", "Boost"};

void fps_name(int v, char* buf, size_t n) {
    if (v < 0) std::snprintf(buf, n, "%s", tr("Auto (refresh rate)"));
    else if (v == 0) std::snprintf(buf, n, "%s", tr("Unlimited"));
    else std::snprintf(buf, n, "%d fps", v);
}

void framerate_page(UiHost& host, Menu& m, const play::LiveStatus& live, gfx::Overlay& ov) {
    const ClockInfo ck = clock_info();
    play::DisplaySettings& d = m.edit.display;
    section("The game's frame rate");
    nxrt::gfx::text_wrapped("%s", tr("The game steps its world by its own frame rate; the hooks that change it are installed at start."));
    const IniKey& fg = *ini_key("dlss", "frame_gen");
    if (begin_rows("game")) {
        const IniKey& k60 = *ini_key("fefw", "fps60");
        const IniKey& k120 = *ini_key("fefw", "fps120");
        row(m, "Gameplay frame rate", When::Restart,
            "Real frames per second the game simulates and renders. 30 matches the console; 60 is smoother; 120 needs a fast CPU and a 120 Hz or higher display. "
            "With frame generation on, extra frames are inserted between these, so the displayed frame rate is higher.");
        if (!(ini_env(k60) || ini_env(k120))) {
            const auto is_on = [](const IniKey& k) { return normalized(k, ini_now(k)) == "1"; };
            int idx = is_on(k120) ? 2 : is_on(k60) ? 1 : 0;
            constexpr const char* kRateNames[] = {"30 fps (console)", "60 fps", "120 fps"};
            if (combo(m, "##rate", &idx, kRateNames, 3)) {
                if (idx == 2) ini_put(m, k120, "1");
                else {
                    ini_put(m, k60, idx == 1 ? "1" : "0");
                    if (is_on(k120)) ini_put(m, k120, "0");
                }
            }
            const int running = ck.fps120 ? 2 : ck.fps60 ? 1 : 0;   // the hooks installed at start
            pending_note(idx != running, kRateNames[running]);
        } else {
            ImGui::TextDisabled(tr("set by the environment (%s / %s)"), config_env_name("fefw", "fps60").c_str(), config_env_name("fefw", "fps120").c_str());
        }

        row(m, "Frame generation", When::Restart,
            "One generated frame per rendered frame; the HUD is taken from the real frame. Keep VSync and low latency off. DLSS-G needs "
            "an RTX 40 or newer GPU, the Streamline DLLs (with the five frame generation adds) and hardware-accelerated GPU "
            "scheduling; FSR 3 runs on any GPU and needs amd_fidelityfx_vk.dll v1.1.4 (in upscalers\\fsr next to the launcher).");
        if (!env_locked(fg)) {
            const std::string v = canonical_ini(fg, ini_now(fg));
            int idx = -1;
            for (int i = 0; i < 3; ++i)
                if (v == kFgVals[i]) idx = i;
            if (combo(m, "##fg", &idx, kFgNames, 3, (std::string(tr("Other")) + ": " + ini_now(fg)).c_str(), true)) ini_put(m, fg, kFgVals[idx]);
            if (ini_pending(m, fg)) {
                const std::string boot = canonical_ini(fg, ini_boot(m, fg));
                std::string running = ini_boot(m, fg);
                for (int i = 0; i < 3; ++i)
                    if (boot == kFgVals[i]) running = kFgNames[i];
                pending_note(true, running);
            }
        }
        end_rows();
    }
    const std::string fg_cur = canonical_ini(fg, ini_now(fg));
    const bool fg_wanted = fg_cur == "dlss" || fg_cur == "fsr3" || fg_cur == "2";
    if ((extras::framegen_requested() || fg_wanted) && (d.vsync || m.edit.extras.latency.mode != extras::LatencyMode::Off))
        ImGui::TextColored(kOrange, "%s", tr("Frame generation works best with VSync and low latency off below. With VSync on, the game "
                                             "renders at most half the display's refresh rate."));
    ImGui::TextDisabled(tr("Frame generation: %s. Files found: DLSS-G %s, FSR 3 %s."),
                        extras::framegen_vsync_paused() ? tr("paused: VSync is on and the display is under twice the game's frame rate")
                        : extras::framegen_running()    ? tr("on")
                        : extras::framegen_requested()  ? tr("asked for, not running (see the log)")
                                                        : tr("off"),
                        extras::streamline_framegen_files() ? tr("yes") : tr("no"), extras::ffx_fg_files() ? tr("yes") : tr("no"));
    if (ck.valid)
        ImGui::TextDisabled(tr("Game clock %.3fx real time over %d s (1.000 is right), target %d fps, display rate %d, step %.2f frames"), ck.rate,
                            ck.window_s, ck.target, ck.display, static_cast<double>(ck.step));
    else
        ImGui::TextDisabled("%s", tr("Game clock: not running yet (title or loading)"));

    section("Presentation");
    if (begin_rows("pres")) {
        row(m, "VSync", When::Live, "Off: no forced VSync, the lowest latency; works best with G-Sync / FreeSync and frame generation. On: the display paces.");
        if (check(m, "##vs", &d.vsync)) apply(host, m);
        row(m, "Frame limit", When::Live, "Auto follows the display's refresh rate. The game's own pace (30 / 60 / 120) still holds under it.");
        std::vector<std::string> names;
        int idx = -1;
        for (int i = 0; i < static_cast<int>(std::size(kFpsChoices)); ++i) {
            char b[48];
            fps_name(kFpsChoices[i], b, sizeof b);
            names.emplace_back(b);
            if (kFpsChoices[i] == d.fps_cap) idx = i;
        }
        std::vector<const char*> ptrs;
        for (const std::string& s : names) ptrs.push_back(s.c_str());
        char cur[48];
        fps_name(d.fps_cap, cur, sizeof cur);
        if (combo(m, "##cap", &idx, ptrs.data(), static_cast<int>(ptrs.size()), cur, true)) {
            d.fps_cap = kFpsChoices[idx];
            apply(host, m);
        }
        {
            const int want = ck.fps120 ? 120 : ck.fps60 ? 60 : 0;      // the gameplay rate the hooks installed at start run at
            const FrameLimiter* l = ov.context().limiter;
            if (want > 0 && d.fps_cap > 0 && d.fps_cap < want)
                ImGui::TextColored(kOrange, tr("%d fps gameplay raises this limit to %d fps while it is on (the setting itself stays %d)."), want, want, d.fps_cap);
            else if (want > 0 && l && l->target_fps() > 0 && l->target_fps() < want - 1)
                ImGui::TextColored(kOrange, tr("%d fps gameplay is held to %.0f fps by %s: use a faster display, or turn VSync off and set a limit of %d or more."),
                                   want, l->target_fps(), d.vsync ? tr("VSync and the display's refresh rate") : tr("the display's refresh rate (limit: Auto)"), want);
        }
        row(m, "Low latency", When::Restart, "NVIDIA Reflex or AMD Anti-Lag 2, whichever the GPU has. Keep it off with frame generation.");
        int lat = static_cast<int>(m.edit.extras.latency.mode);
        if (combo(m, "##lat", &lat, kLatencyNames, 4)) {
            m.edit.extras.latency.mode = static_cast<extras::LatencyMode>(lat);
            apply(host, m);
        }
        pending_note(m.edit.extras.latency.mode != m.boot.extras.latency.mode, kLatencyNames[static_cast<int>(m.boot.extras.latency.mode)]);
        end_rows();
    }
    const FrameLimiter* lim = ov.context().limiter;
    ImGui::TextDisabled(tr("Now: %.1f fps presented; frame limit %.1f, pacing to %.1f fps (the lower of the limit and the game's rate); present mode %s"),
                        live.fps, lim ? lim->target_fps() : 0.0, lim ? lim->effective_fps() : 0.0, live.present_mode);

    section("Frame rate counter");
    if (begin_rows("fps")) {
        play::FpsSettings& f = m.edit.fps;
        row(m, "Show the counter", When::Live, "A small frame rate counter in a corner. The hotkey flips it in the game.");
        if (check(m, "##show", &f.show)) apply(host, m);
        row(m, "Corner", When::Live, nullptr);
        int corner = static_cast<int>(f.corner);
        if (combo(m, "##corner", &corner, kCornerNames, 4)) {
            f.corner = static_cast<play::Corner>(corner);
            apply(host, m);
        }
        row(m, "Detail", When::Live, nullptr);
        int detail = std::clamp(f.detail, 0, 2);
        if (combo(m, "##detail", &detail, kDetailNames, 3)) {
            f.detail = detail;
            apply(host, m);
        }
        row(m, "Also in screenshots", When::Live, "Screenshots leave the counter out unless this is on.");
        if (check(m, "##shots", &f.in_screenshots)) apply(host, m);
        row(m, "Hotkey", When::Info, "[fps] key in controls.ini.");
        const std::string key = play::input_name(f.key);
        ImGui::AlignTextToFramePadding();
        ImGui::TextUnformatted(key.empty() ? tr("none") : key.c_str());
        end_rows();
    }
}

// ---- Audio ------------------------------------------------------------------------------------------------------------------------------
void audio_page(UiHost& host, Menu& m) {
    play::AudioSettings& a = m.edit.audio;
    section("Sound");
    if (begin_rows("aud")) {
        row(m, "Master volume", When::Live, "Everything the game plays.");
        double pct = a.volume * 100.0;
        bool drag = false;
        const bool commit = slider(m, "##vol", &pct, 0, 200, 5, "%.0f%%", &drag);   // 0 to audio::kMaxVolume (200%)
        if (drag || commit) {
            a.volume = std::clamp(pct / 100.0, 0.0, 2.0);
            audio::set_master_volume(static_cast<float>(a.volume));   // heard while dragged
        }
        if (commit) apply(host, m);
        row(m, "Mute in the background", When::Live, "Silent while the window is not in focus.");
        if (check(m, "##mute", &a.mute_unfocused)) apply(host, m);

        if (!m.audio_loaded) {
            m.audio_devices.clear();
            for (const audio::OutputDevice& dev : audio::list_output_devices())
                if (!dev.name.empty()) m.audio_devices.push_back(dev.name);
            m.audio_loaded = true;
        }
        row(m, "Output device", When::Restart, "The game opens its audio device once.");
        std::vector<const char*> names = {"System default"};
        for (const std::string& s : m.audio_devices) names.push_back(s.c_str());
        int idx = a.device.empty() || a.device == "default" ? 0 : -1;
        for (size_t i = 0; i < m.audio_devices.size(); ++i)
            if (a.device == m.audio_devices[i]) idx = static_cast<int>(i) + 1;
        if (combo(m, "##dev", &idx, names.data(), static_cast<int>(names.size()), a.device.c_str(), true)) {
            a.device = idx == 0 ? "default" : m.audio_devices[static_cast<size_t>(idx - 1)];
            apply(host, m);
        }
        pending_note(a.device != m.boot.audio.device, m.boot.audio.device);
        row(m, "Speakers", When::Restart,
            "Stereo, or 5.1 surround (front left and right, centre, LFE, rear left and right). Pick 5.1 only when your system sound settings are "
            "configured for 5.1 or 7.1 speakers; on a stereo device it will be downmixed. [audio] channels in fefw.ini or NXRT_AUDIO_CHANNELS wins over this.");
        const char* const kSpeakerNames[] = {"Stereo", "5.1 surround"};
        int spk = a.channels == 6 ? 1 : 0;
        if (combo(m, "##spk", &spk, kSpeakerNames, 2)) {
            a.channels = spk == 1 ? 6 : 2;
            apply(host, m);
        }
        pending_note(a.channels != m.boot.audio.channels, m.boot.audio.channels == 6 ? "5.1 surround" : "Stereo");
        end_rows();
    }
}

// ---- Controls ---------------------------------------------------------------------------------------------------------------------------
constexpr const char* kPadSrcLabels[play::kPadSrcCount] = {
    "A / Cross (bottom)", "B / Circle (right)", "X / Square (left)", "Y / Triangle (top)", "LB / L1", "RB / R1", "LT / L2", "RT / R2",
    "Menu / Options", "View / Create", "Left stick click", "Right stick click", "D-pad up", "D-pad down", "D-pad left", "D-pad right"};
constexpr const char* kPadChoiceNames[] = {"Default", "Nothing", "A", "B", "X", "Y", "L", "R", "ZL", "ZR", "Plus", "Minus",
                                           "D-pad up", "D-pad down", "D-pad left", "D-pad right", "Left stick click", "Right stick click"};
constexpr hid::NpadButtonBit kPadChoiceBits[] = {hid::kBtnA,    hid::kBtnB,    hid::kBtnX,    hid::kBtnY,     hid::kBtnL,
                                                 hid::kBtnR,    hid::kBtnZL,   hid::kBtnZR,   hid::kBtnPlus,  hid::kBtnMinus,
                                                 hid::kBtnUp,   hid::kBtnDown, hid::kBtnLeft, hid::kBtnRight, hid::kBtnStickL,
                                                 hid::kBtnStickR};
constexpr int kPadChoiceCount = 18;
constexpr const char* kPromptNames[] = {"Switch (the game's own)", "Xbox", "PlayStation", "Keyboard and mouse", "Auto (the last device used)"};

uint64_t pad_choice_value(int c) { return c == 0 ? play::kPadDefault : c == 1 ? 0 : static_cast<uint64_t>(hid::btn(kPadChoiceBits[c - 2])); }

// The keys of controls.ini's [bindings.*] sections, by the Switch button or stick they drive (read only: they are changed in the file).
struct KeyRowName {
    play::Act act;
    const char* label;
};
constexpr KeyRowName kKeyRows[] = {
    {play::Act::MoveForward, "Move up (left stick)"},  {play::Act::MoveBack, "Move down (left stick)"},
    {play::Act::MoveLeft, "Move left (left stick)"},   {play::Act::MoveRight, "Move right (left stick)"},
    {play::Act::LookUp, "Camera up (right stick)"},    {play::Act::LookDown, "Camera down (right stick)"},
    {play::Act::LookLeft, "Camera left (right stick)"}, {play::Act::LookRight, "Camera right (right stick)"},
    {play::Act::BtnA, "A"}, {play::Act::Confirm, "A"}, {play::Act::BtnB, "B"}, {play::Act::Back, "B"}, {play::Act::BtnX, "X"},
    {play::Act::BtnY, "Y"}, {play::Act::BtnL, "L"}, {play::Act::BtnR, "R"}, {play::Act::BtnZL, "ZL"}, {play::Act::BtnZR, "ZR"},
    {play::Act::BtnPlus, "+ (menu)"}, {play::Act::BtnMinus, "-"}, {play::Act::DpadUp, "D-pad up"}, {play::Act::DpadDown, "D-pad down"},
    {play::Act::DpadLeft, "D-pad left"}, {play::Act::DpadRight, "D-pad right"}, {play::Act::BtnLStick, "Left stick click"},
    {play::Act::BtnRStick, "Right stick click"},
};

void keyboard_section(Menu& m) {
    if (!collapsible_section(m, tr("Keyboard"), "ctrl_keys", false)) return;
    nxrt::gfx::text_wrapped("%s", tr("The keys each Switch button or stick has. To change them, close the game and edit [bindings.all] in controls.ini."));
    if (!begin_rows("keys")) return;
    std::vector<std::pair<std::string, std::string>> rows;   // label, keys
    auto add = [&](const std::string& label, const std::string& key) {
        for (auto& r : rows)
            if (r.first == label) {
                r.second += ", " + key;
                return;
            }
        rows.push_back({label, key});
    };
    for (const KeyRowName& k : kKeyRows)
        for (const play::Binding& b : m.edit.bindings)
            if (b.act == k.act) {
                std::string key = play::input_name(b.in);
                if (b.ctx != play::Ctx::All) key += std::string(" (") + play::ctx_name(b.ctx) + ")";
                add(k.label, key);
            }
    for (const play::Binding& b : m.edit.bindings) {   // anything else bound (by its settings-file name)
        bool listed = b.act == play::Act::None;
        for (const KeyRowName& k : kKeyRows) listed |= k.act == b.act;
        if (!listed) add(play::act_info(b.act).name, play::input_name(b.in));
    }
    for (const auto& [label, keys] : rows) {
        row(m, label.c_str(), When::Info, nullptr);
        ImGui::AlignTextToFramePadding();
        ImGui::TextUnformatted(keys.c_str());
    }
    if (rows.empty()) {
        row(m, "No keys bound", When::Info, nullptr);
        ImGui::AlignTextToFramePadding();
        ImGui::TextUnformatted(tr("[bindings.all] in controls.ini"));
    }
    end_rows();
}

// The mouse is the game's own Joy-Con 2 mouse (hid jc2_mouse.h): the game runs its mouse controls with its own settings, and these rows
// set what the PC mouse sends it.
void mouse_section(UiHost& host, Menu& m) {
    section("Mouse");
    nxrt::gfx::text_wrapped("%s", tr("The mouse works as the game's Joy-Con 2 mouse: move it and the game switches to its mouse controls (camera in "
                                "bases and dungeons, map cursor in battle, selection in menus); press a key or use the controller and it switches back. "
                                "The game's own speeds are the (Mouse) rows of its System > Settings; System > Mouse Controls lists every button."));
    play::MouseSettings& ms = m.edit.mouse;
    if (begin_rows("mouse")) {
        constexpr const char* kMouseNames[] = {"Automatic (the last device used)", "Always the mouse", "Off"};
        constexpr const char* kVals[] = {"auto", "on", "off"};
        const IniKey& k = *ini_key("input", "jc2_mouse");
        ini_combo_row(m, k, "Mouse controls", "Automatic: moving or clicking the mouse switches the game to its mouse controls, a key or "
                      "the controller switches back. Always: the game stays in its mouse controls. Off: the game never sees a mouse.",
                      kMouseNames, kVals, 3);
        const std::string v = lower(ini_now(k));
        const hid::Jc2MouseMode want = v == "off" ? hid::Jc2MouseMode::Off : v == "on" ? hid::Jc2MouseMode::On : hid::Jc2MouseMode::Auto;
        if (want != hid::jc2_mouse_mode()) hid::jc2_mouse_set_mode(want);
        const bool mouse_off = want == hid::Jc2MouseMode::Off;
        ImGui::BeginDisabled(mouse_off);
        row(m, "Mouse speed", When::Live, "How far the game's cursor and camera move per mouse count, before the game's own speed settings.");
        if (slider(m, "##jc2s", &ms.jc2_speed, 0.25, 4.0, 0.05, "%.2fx", nullptr, ImGuiSliderFlags_Logarithmic)) apply(host, m);
        ImGui::EndDisabled();
        ImGui::BeginDisabled(want != hid::Jc2MouseMode::Auto);
        row(m, "Wake distance", When::Live, "How far the mouse must move (counts, within a quarter second) to switch to mouse controls (Automatic mode only).");
        if (slider(m, "##jc2w", &ms.jc2_wake, 0.0, 100.0, 1.0, "%.0f")) apply(host, m);
        ImGui::EndDisabled();
        ImGui::BeginDisabled(mouse_off);
        row(m, "Capture the mouse", When::Live, "While the game is in its mouse controls the system pointer is hidden and held in the "
            "window (the game draws its own cursor). A key, the controller, Alt+Tab or F1 frees it.");
        if (check(m, "##jc2c", &ms.jc2_capture)) apply(host, m);
        ImGui::EndDisabled();
        // [fefw] mouse_style: point and click with the Windows pointer, or the game's own mouse controls (fefw_game.h pc_mouse_style)
        constexpr const char* kStyleNames[] = {"PC mouse (point and click)", "The game's Joy-Con 2 mouse"};
        constexpr const char* kStyleVals[] = {"pc", "game"};
        ImGui::BeginDisabled(mouse_off);
        ini_combo_row(m, *ini_key("fefw", "mouse_style"), "Mouse style",
                      "PC mouse: the Windows pointer stays visible; the map cursor goes to the space under it, menus select what it points at, "
                      "the wheel steps through lists and the camera in bases and dungeons turns with the mouse itself. The game's Joy-Con 2 "
                      "mouse: the game's own mouse controls, where moving the mouse works like a stick.",
                      kStyleNames, kStyleVals, 2);
        constexpr const char* kCommandNames[] = {"Wheel only", "Point and click"};
        constexpr const char* kCommandVals[] = {"0", "1"};
        ImGui::BeginDisabled(lower(ini_now(*ini_key("fefw", "mouse_style"))) == "game");
        ini_combo_row(m, *ini_key("fefw", "menu_pointer_commands"), "Battle commands",
                      "The unit command menu in battle (Attack, Items, Wait...) sits beside the map cursor, where the pointer passes on its way. "
                      "Wheel only: the wheel moves its selection and a click picks it. Point and click: it follows the pointer like other menus.",
                      kCommandNames, kCommandVals, 2);
        ImGui::EndDisabled();
        ImGui::EndDisabled();
        const MouseInfo mi = mouse_info();
        const hid::Jc2Stats js = hid::jc2_mouse_stats();
        row(m, "Now", When::Info, nullptr);
        ImGui::AlignTextToFramePadding();
        if (!mi.valid) ImGui::TextDisabled("%s", tr("the game has not set up its mouse yet"));
        else ImGui::Text(tr("%s (mouse used %llu times)"), mi.mode ? tr("mouse controls") : tr("buttons"), static_cast<unsigned long long>(js.engages));
        end_rows();
    }
}

// ---- Vibration & haptics ----------------------------------------------------------------------------------------------------------------
// How the game's HD Rumble value reaches the pad. The backends live in gfx/haptic.cpp: the standard two-motor rumble always
// works, the DualSense gets real haptics, a Switch Pro Controller gets HD Rumble packets (a Switch 2 Pro Controller its HD Rumble 2
// reports), an Xbox pad its four motors. The state line reports
// what is actually driving the pad, not what was asked for.
constexpr const char* kHapticNames[] = {"Automatic", "Off", "Standard rumble"};
constexpr int kHapticCount = 3;

void vibration_group(UiHost& host, Menu& m) {
    play::PadSettings& p = m.edit.pad;
    const haptic::Status st = haptic::status();
    section("Vibration");
    if (begin_rows("haptic")) {
        row(m, "Vibration", When::Live,
            "Automatic: DualSense haptics (cable or Bluetooth), HD Rumble for a Switch Pro Controller, all four motors of "
            "an Xbox pad, the standard rumble for anything else. A mode change applies at once; if a backend cannot start, "
            "the standard rumble takes over.");
        int mode = std::clamp(p.haptic, 0, kHapticCount - 1);
        if (combo(m, "##hap", &mode, kHapticNames, kHapticCount)) {
            p.haptic = mode;
            if (mode != 1) p.rumble = true;
            apply(host, m);
        }
        const bool vib_off = p.haptic == 1 || !p.rumble;
        ImGui::BeginDisabled(vib_off);
        row(m, "Vibration strength", When::Live,
            "Overall vibration strength from 0% to 200% for both HD haptics and standard rumble.");
        double pct = std::clamp(p.rumble_scale, 0.0, 2.0) * 100.0;
        bool drag = false;
        const bool commit = slider(m, "##rums", &pct, 0.0, 200.0, 5.0, "%.0f%%", &drag);
        if (drag || commit) p.rumble_scale = std::clamp(pct / 100.0, 0.0, 2.0);
        if (commit) apply(host, m);
        ImGui::EndDisabled();
        if (st.backend == haptic::Backend::DualSenseUsb || st.backend == haptic::Backend::DualSenseBt) {
            ImGui::BeginDisabled(p.haptic != 0 || !p.rumble);
            row(m, "DualSense speaker taps", When::Live,
                "A DualSense also plays taps on its own speaker, in time with the vibration. Works over a cable and Bluetooth in Automatic mode.");
            if (check(m, "##hdhap", &p.hd_haptics)) apply(host, m);
            ImGui::EndDisabled();
        }
        if (st.backend == haptic::Backend::DualSenseUsb) {
            row(m, "DualSense full volume over USB", When::Live,
                "Over a cable, vibration and speaker strength follow the controller's volume. This raises it to 100% while you play and puts it back afterwards. On Linux the launcher does it, from the next start with Play.");
            if (check(m, "##dsvol", &p.dualsense_full_volume)) apply(host, m);
        }
        row(m, "Test", When::Info, nullptr);
        const bool can_test = st.running && st.requested != haptic::Mode::Off && p.rumble;
        ImGui::BeginDisabled(!can_test);
        if (button(m, "Buzz once")) haptic::test_start();
        ImGui::EndDisabled();
        end_rows();
    }
    if (!p.rumble && p.haptic != 1) {
        ImGui::TextColored(kOrange, "%s", tr("Rumble is turned off in controls.ini, so no vibration will play until enabled."));
        ImGui::SameLine();
        if (button(m, "Enable rumble")) {
            p.rumble = true;
            apply(host, m);
        }
    }
    if (p.haptic_strength >= 0) {
        ImGui::TextColored(kOrange, tr("Separate HD haptic strength (%d%%) is set in controls.ini."), p.haptic_strength);
        ImGui::SameLine();
        if (button(m, "Follow Vibration strength")) {
            p.haptic_strength = -1;
            apply(host, m);
        }
    }
    if (st.backend == haptic::Backend::DualSenseUsb)
        nxrt::gfx::text_wrapped("%s", tr("Weak vibration over USB? Raise the controller's volume in your system sound settings."));
    if (!st.dll) ImGui::TextDisabled("%s", tr("renhdrum.dll is not next to the game: the standard rumble only."));
    if (st.device[0] == 0) {
        ImGui::TextDisabled("%s", tr("No pad for the haptics yet."));
    } else {
        ImGui::TextDisabled(tr("%s: %s, %s"), st.device, tr(haptic::backend_name(st.backend)), tr(st.wired ? "on a cable" : "wireless"));
        if (st.detail[0]) nxrt::gfx::text_wrapped("%s", tr(st.detail));
        ImGui::TextDisabled(tr("Live: %s; %llu values from the game, %llu packets sent."), st.running ? tr("yes") : tr("no"),
                            static_cast<unsigned long long>(st.pushes), static_cast<unsigned long long>(st.packets));
    }
}

void controls_page(UiHost& host, Menu& m, const play::LiveStatus& live) {
    play::PadSettings& p = m.edit.pad;
    section("Controller");
    if (begin_rows("pad")) {
        row(m, "Face buttons", When::Live,
            "By label: the button printed A is the Switch A (Xbox layout). By position: the bottom button is the Switch B, as on a Switch pad.");
        int lay = p.label_abxy ? 0 : 1;
        constexpr const char* kLayoutNames[] = {"By label (Xbox A = Switch A)", "By position (bottom = Switch B)"};
        if (combo(m, "##lay", &lay, kLayoutNames, 2)) {
            p.label_abxy = lay == 0;
            apply(host, m);
        }
        row(m, "Button prompts", When::Live, "Which button icons the game shows ([prompts] style).");
        int ps = static_cast<int>(m.edit.prompts.style);
        if (combo(m, "##pr", &ps, kPromptNames, play::kPromptStyleCount)) {
            m.edit.prompts.style = static_cast<play::PromptStyle>(ps);
            apply(host, m);
        }
        row(m, "Left stick dead zone", When::Live, "How far the stick moves before it counts, as a share of its travel.");
        if (slider(m, "##dz", &p.stick_deadzone, 0.0, 0.5, 0.01, "%.2f")) apply(host, m);
        row(m, "Right stick dead zone", When::Live, "The same for the right stick (the camera).");
        if (slider(m, "##rdz", &p.right_deadzone, 0.0, 0.5, 0.01, "%.2f")) apply(host, m);
        row(m, "Left stick full tilt at", When::Live, "Lower it if the stick never reaches full speed (it tops out early).");
        if (slider(m, "##smax", &p.stick_max, 0.5, 1.0, 0.01, "%.2f")) apply(host, m);
        row(m, "Trigger threshold", When::Live, "Analog trigger travel that counts as ZL / ZR pressed.");
        if (slider(m, "##trig", &p.trigger_threshold, 0.05, 1.0, 0.05, "%.2f")) apply(host, m);
        end_rows();
    }
    if (live.pads == 0) ImGui::TextDisabled("%s", tr("No controller connected."));
    else ImGui::TextDisabled(tr("%d connected: %s (rumble %s)"), live.pads, live.pad_name.c_str(), live.pad_rumble ? tr("yes") : tr("no"));
    vibration_group(host, m);
    mouse_section(host, m);

    if (collapsible_section(m, tr("Button mapping"), "ctrl_map", false)) {
        nxrt::gfx::text_wrapped("%s", tr("What each controller button presses on the Switch pad. Default keeps the layout above."));
        if (begin_rows("map")) {
            for (int i = 0; i < play::kPadSrcCount; ++i) {
                uint64_t& v = p.remap[i];
                int sel = -1;
                for (int c = 0; c < kPadChoiceCount; ++c)
                    if (pad_choice_value(c) == v) sel = c;
                ImGui::PushID(i);
                row(m, kPadSrcLabels[i], When::Live, "Left / right or A to change.");
                if (combo(m, "##map", &sel, kPadChoiceNames, kPadChoiceCount, "Custom (set in controls.ini)")) {
                    v = pad_choice_value(sel);
                    apply(host, m);
                }
                ImGui::PopID();
            }
            end_rows();
        }
        if (button(m, "Reset the mapping")) {
            for (uint64_t& v : p.remap) v = play::kPadDefault;
            apply(host, m);
        }
    }
    keyboard_section(m);
    ImGui::Spacing();
    ImGui::TextDisabled("%s", tr("This menu: F1, or Minus and Plus together on the pad. The game gets no input while it is open."));
}

// ---- Game -------------------------------------------------------------------------------------------------------------------------------
// The languages the game ships (games/fefw/fefw_data.cpp), by the names the settings service reads (services/common.cpp). "" is Automatic.
// The names are keys of the menu's translation tables.
constexpr const char* kLangNames[] = {"Automatic (system language)", "English (US)",   "English (UK)",           "Japanese",
                                      "French",                       "French (Canada)", "German",                 "Italian",
                                      "Spanish (Spain)",              "Spanish (Latin America)", "Korean",         "Chinese (Simplified)",
                                      "Chinese (Traditional)"};
constexpr const char* kLangVals[] = {"",       "AmericanEnglish", "BritishEnglish", "Japanese", "French", "CanadianFrench", "German",
                                     "Italian", "Spanish",        "LatinAmericanSpanish", "Korean", "SimplifiedChinese", "TraditionalChinese"};
constexpr int kLangCount = 13;

void game_page(UiHost& host, Menu& m) {
    section("Language");
    if (begin_rows("lang")) {
        row(m, "Game language", When::Restart,
            "The language of the game's text and voices. Automatic uses your system display language when the game has it, else English. "
            "It applies the next time the game starts. [tweaks] language in controls.ini; [system] language in fefw.ini wins over it.");
        std::string& lang = m.edit.fastboot.language;
        const auto lang_index = [](const std::string& s) {
            const std::string l = lower(s);
            for (int i = 0; i < kLangCount; ++i)
                if (lower(kLangVals[i]) == l) return i;
            return -1;
        };
        int sel = lang_index(lang);
        if (combo(m, "##lang", &sel, kLangNames, kLangCount, lang.c_str(), true)) {
            lang = kLangVals[sel];
            apply(host, m);
        }
        if (lower(lang) != lower(m.boot.fastboot.language)) {
            const int boot_i = lang_index(m.boot.fastboot.language);
            pending_note(true, boot_i >= 0 ? kLangNames[boot_i] : m.boot.fastboot.language);
        }
        end_rows();
    }
    section("Pause");
    if (begin_rows("pause")) {
        row(m, "Pause while this menu is open", When::Live,
            "Freezes the game, cutscenes, movies and audio while the F1 menu is open. [tweaks] pause_in_menu in controls.ini.");
        if (check(m, "##pause_menu", &m.edit.fastboot.pause_in_menu)) apply(host, m);
        row(m, "Pause in the background", When::Live,
            "Freezes the game, cutscenes, movies and audio while the window is not in focus (Alt+Tab, Steam menu, Quick Access). [tweaks] pause_unfocused in controls.ini.");
        if (check(m, "##pause_bg", &m.edit.fastboot.pause_unfocused)) apply(host, m);
        end_rows();
    }
    section("Movies");
    if (begin_rows("mov")) {
        constexpr const char* kMovieNames[] = {"Play them (AV1 on the CPU)", "Skip them"};
        constexpr const char* kVals[] = {"host", "skip"};
        ini_combo_row(m, *ini_key("media", "movies"), "Movies", "The game's movies are decoded on the CPU (dav1d). Skip makes each one end at once, as a skip does.",
                      kMovieNames, kVals, 2);
        end_rows();
    }
    if (!update::current_version().empty()) {   // a release package; a build from source never checks
        section("Updates");
        if (begin_rows("upd")) {
            constexpr const char* kNames[] = {"Off", "On"};
            constexpr const char* kVals[] = {"0", "1"};
            ini_combo_row(m, *ini_key("update", "check"), "Check for updates",
                          "Asks GitHub once at start whether a newer release is out, and says so. Nothing is downloaded: the launcher installs updates.",
                          kNames, kVals, 2);
            end_rows();
        }
        update::start();   // turned on just now (it runs once, and not at all while off)
    }
    section("Files");
    ImGui::TextDisabled(tr("Game settings: %s"), config_file_path().empty() ? tr("(none)") : config_file_path().c_str());
    ImGui::TextDisabled(tr("Controls and display: %s"), host.settings_path().c_str());
    ImGui::TextDisabled("%s", tr("Every key: runtime/docs/CONFIG.md"));
    section("About");
    play::draw_about_page(host.settings_path());
}

// ---- Debug ------------------------------------------------------------------------------------------------------------------------------
constexpr const char* kLevelNames[] = {"Errors", "Warnings", "Info (default)", "Debug", "Trace"};
constexpr const char* kLevelVals[] = {"error", "warn", "info", "debug", "trace"};

struct PhaseRow { int phase; const char* name; int depth; };
constexpr PhaseRow kPhases[] = {
    {kHpRenderReplay, "Render thread: replay (record and submit)", 0},
    {kHpRenderGpuWait, "waiting for a GPU slot", 1},
    {kHpRenderSubmit, "queue submit", 1},
    {kHpRenderUpload, "texture uploads", 1},
    {kHpRenderPipeline, "pipeline creation", 1},
    {kHpRenderLockWait, "waits on other threads", 1},
    {kHpRenderPresent, "Render thread: present", 0},
    {kHpRenderLimiter, "frame limiter wait", 1},
    {kHpRenderAcquire, "swapchain acquire", 1},
    {kHpRenderPresentEnd, "submit and vkQueuePresent", 1},
    {kHpRenderIdle, "Render thread: idle (waiting for the game)", 0},
    {kHpGameBackpressure, "Game: waiting for the render thread", 0},
    {kHpGameSyncWait, "Game: GPU sync waits", 0},
    {kHpGameSvc, "Game thread: system calls", 0},
    {kHpGameIpc, "service requests", 1},
    {kHpGameWait, "waits and sleeps", 1},
    {kHpGameGuestSync, "Game thread: guest sync / spin waits", 0},
    {kHpFaults, "Write-watch faults (all threads)", 0},
    {kHpPoolImport, "Memory pool imports", 0},
};

void sample_timings(Menu& m, gfx::Renderer* r) {
    const double now = ImGui::GetTime();
    if (m.sample_at >= 0 && now - m.sample_at < 0.5) return;
    const uint64_t frames = r ? r->stats().frames : 0;
    const uint64_t df = frames - m.frames_prev;
    for (int i = 0; i < kHpCount; ++i) {
        const double t = hitch_phase_total_ms(i);
        if (m.sample_at >= 0 && df > 0) m.phase_ms[i] = (t - m.phase_prev[i]) / static_cast<double>(df);
        m.phase_prev[i] = t;
    }
    if (m.sample_at >= 0 && df > 0) m.frame_ms_avg = (now - m.sample_at) * 1000.0 / static_cast<double>(df);
    m.frames_prev = frames;
    m.sample_at = now;
}

// Debug > CPU: the processor (read once), the game's console cores on it, and the load twice a second: the process, every program, memory, and
// the busiest threads (percent of one hardware thread). nxrt/cpu_info.h.
std::string processor_list(uint64_t mask) {
    std::string t;
    for (int b = 0; b < 64; ++b)
        if (mask >> b & 1) t += (t.empty() ? "" : ", ") + std::to_string(b);
    return t;
}

void cpu_log(const Menu& m) {
    std::string lines = "CPU (F1 menu): " + cpu::summary_line();
    if (const char* b = cpu::game_build()) lines += std::string("; game code build ") + b;
    char buf[256];
    std::snprintf(buf, sizeof buf, "\n  load: process %.1f%% (%.2f threads), all programs %.1f%%; working set %.2f GB, committed %.2f GB, RAM free %.2f GB",
                  m.cpu_load.process_pct, m.cpu_load.process_threads, m.cpu_load.system_pct, m.cpu_load.working_set / 1073741824.0,
                  m.cpu_load.committed / 1073741824.0, m.cpu_load.ram_avail / 1073741824.0);
    lines += buf;
    for (const cpu::ThreadLoad& t : m.cpu_threads) {
        std::snprintf(buf, sizeof buf, "\n  %-24s tid %-6u %5.1f%% of a thread, ideal processor %d", t.name.c_str(), t.tid, t.pct, t.ideal);
        lines += buf;
    }
    NXLOG_I(kTag, "%s", lines.c_str());
}

void cpu_group(Menu& m) {
    section("CPU");
    const cpu::Static& c = cpu::info();
    const double now = ImGui::GetTime();
    if (m.cpu_at < 0 || now - m.cpu_at >= 0.5) {
        m.cpu_load = cpu::sample();
        m.cpu_threads = cpu::thread_loads(10);
        m.cpu_at = now;
    }
    ImGui::TextUnformatted(c.brand.empty() ? tr("Unknown processor") : c.brand.c_str());
    char split[96] = "";
    if (c.perf_cores || c.eff_cores) {
        split[0] = ' ';
        std::snprintf(split + 1, sizeof split - 1, tr("(%d performance with %d threads, %d efficiency)"), c.perf_cores, c.perf_threads, c.eff_cores);
    }
    ImGui::TextDisabled(tr("%d cores%s, %d threads; base clock %.2f GHz; L2 %.1f MB, L3 %.1f MB; %.1f GB of memory"), c.cores, split, c.logical,
                        c.base_mhz / 1000.0, c.l2_kb / 1024.0, c.l3_kb / 1024.0, static_cast<double>(c.ram_total) / 1073741824.0);
    const char* build = cpu::game_build();
    ImGui::TextDisabled(tr("Instruction sets: %s. Game code build: %s."), cpu::features_text(c).c_str(), build ? build : tr("not reported"));
    const kernel::SchedInfo si = kernel::sched_info();
    if (si.active) {
        uint64_t used = 0;
        for (int i = 0; i < si.cores && i < 16; ++i) used |= si.host_masks[i];
        ImGui::TextDisabled(tr("The game's %d console cores: hardware threads %s (%s)"), si.cores, processor_list(used).c_str(),
                            si.soft ? tr("preferred, may move") : tr("pinned"));
    } else {
        ImGui::TextDisabled("%s", tr("The game's console cores: not pinned (fewer hardware threads than console cores, or [sched] console_cores = 0)."));
    }
    const cpu::Load& l = m.cpu_load;
    if (l.valid) {
        ImGui::Text(tr("Load: the game %.0f%% of the CPU (%.1f threads busy), all programs %.0f%%"), l.process_pct, l.process_threads, l.system_pct);
        ImGui::Text(tr("Memory: the game %.2f GB in use, %.2f GB committed; %.1f of %.1f GB free"), l.working_set / 1073741824.0,
                    l.committed / 1073741824.0, l.ram_avail / 1073741824.0, static_cast<double>(c.ram_total) / 1073741824.0);
    } else {
        ImGui::TextDisabled("%s", tr("Load: measuring..."));
    }
    if (!m.cpu_threads.empty() &&
        ImGui::BeginTable("cputhreads", 3, ImGuiTableFlags_RowBg | ImGuiTableFlags_SizingStretchProp | ImGuiTableFlags_BordersInnerV)) {
        ImGui::TableSetupColumn(tr("Busiest threads"), ImGuiTableColumnFlags_WidthStretch, 0.56f);
        ImGui::TableSetupColumn(tr("% of one thread"), ImGuiTableColumnFlags_WidthStretch, 0.22f);
        ImGui::TableSetupColumn(tr("Ideal processor"), ImGuiTableColumnFlags_WidthStretch, 0.22f);
        ImGui::TableHeadersRow();
        for (const cpu::ThreadLoad& t : m.cpu_threads) {
            ImGui::TableNextRow();
            ImGui::TableSetColumnIndex(0);
            ImGui::TextUnformatted(t.name.c_str());
            ImGui::TableSetColumnIndex(1);
            if (t.pct >= 90.0) ImGui::TextColored(kOrange, "%.0f%%", t.pct);   // a thread that has a hardware thread to itself and still wants more
            else ImGui::Text("%.0f%%", t.pct);
            ImGui::TableSetColumnIndex(2);
            if (t.ideal >= 0) ImGui::Text("%d", t.ideal);
            else ImGui::TextDisabled("-");
        }
        ImGui::EndTable();
        ImGui::TextDisabled("%s", tr("A thread near 100% is busy all the time: it sets the frame rate whatever the GPU does."));
    }
    if (button(m, "Write the CPU details to the log")) {
        cpu_log(m);
        notify(m, "CPU details written to the log.");
    }
}

void debug_page(UiHost& host, Menu& m, gfx::Overlay& ov) {
    gfx::Renderer* r = ov.context().renderer;
    section("Frame times");
    {
        static float ft[300];
        const size_t n = frame_times_recent(ft, 300);
        float mx = 0, sum = 0;
        for (size_t i = 0; i < n; ++i) {
            mx = std::max(mx, ft[i]);
            sum += ft[i];
        }
        std::vector<float> sorted(ft, ft + n);
        std::sort(sorted.begin(), sorted.end());
        const float p99 = n ? sorted[std::min(n - 1, static_cast<size_t>(static_cast<double>(n) * 0.99))] : 0.f;
        const float avg = n ? sum / static_cast<float>(n) : 0.f;
        char overlay[128];
        std::snprintf(overlay, sizeof overlay, tr("avg %.2f ms (%.1f fps)  99%% %.1f ms  worst %.1f ms"), avg, avg > 0 ? 1000.0 / avg : 0.0, p99, mx);
        const float top = std::max(34.f, std::ceil(mx / 8.33f) * 8.33f);
        ImGui::PlotLines("##ft", ft, static_cast<int>(n), 0, overlay, 0.f, top, ImVec2(-FLT_MIN, px(110)));
        ImGui::TextDisabled(tr("The last %d presented frames; the scale tops out at %.0f ms (16.7 ms = 60 fps, 33.3 ms = 30 fps)."), static_cast<int>(n),
                            static_cast<double>(top));
    }

    section("Where the frame goes (ms per presented frame, last half second)");
    sample_timings(m, r);
    if (ImGui::BeginTable("phases", 3, ImGuiTableFlags_RowBg | ImGuiTableFlags_SizingStretchProp | ImGuiTableFlags_BordersInnerV)) {
        ImGui::TableSetupColumn(tr("Phase"), ImGuiTableColumnFlags_WidthStretch, 0.62f);
        ImGui::TableSetupColumn(tr("ms / frame"), ImGuiTableColumnFlags_WidthStretch, 0.19f);
        ImGui::TableSetupColumn(tr("share of the frame"), ImGuiTableColumnFlags_WidthStretch, 0.19f);
        ImGui::TableHeadersRow();
        for (const PhaseRow& p : kPhases) {
            ImGui::TableNextRow();
            ImGui::TableSetColumnIndex(0);
            if (p.depth) ImGui::Indent(px(18));
            ImGui::TextUnformatted(tr(p.name));
            if (p.depth) ImGui::Unindent(px(18));
            ImGui::TableSetColumnIndex(1);
            ImGui::Text("%.2f", m.phase_ms[p.phase]);
            ImGui::TableSetColumnIndex(2);
            if (m.frame_ms_avg > 0) ImGui::Text(tr("%.0f%%"), 100.0 * m.phase_ms[p.phase] / m.frame_ms_avg);
        }
        ImGui::EndTable();
    }
    if (r) {
        const gfx::RendererStats rs = r->stats();
        ImGui::Text(tr("Frame %.2f ms on average. GPU, the present pass (output, scaling, this menu): %.2f ms (avg %.2f)."), m.frame_ms_avg,
                    static_cast<double>(rs.gpu_ms_last), static_cast<double>(rs.gpu_ms_avg));
        const VkExtent2D e = r->extent();
        ImGui::TextDisabled(tr("GPU %s; swapchain %u x %u, %u images, present mode %s; %llu frames, %llu swapchains"), ov.context().device->gpu().name.c_str(),
                            e.width, e.height, r->image_count(), gfx::present_mode_name(r->present_mode()),
                            static_cast<unsigned long long>(rs.frames), static_cast<unsigned long long>(rs.swapchain_creates));
    }
    if (const extras::LowLatency* ll = extras::lowlat(); ll && ll->stats().enabled) {
        const extras::LowLatency::Stats st = ll->stats();
        ImGui::TextDisabled(tr("%s: input to present %.2f ms, input to GPU end %.2f ms, sleep %.2f ms"), ll->backend_name(), st.input_to_present_ms,
                            st.input_to_gpu_ms, st.sleep_ms_avg);
    }
    if (const int left = gfx::shader_backlog(); left > 0) ImGui::TextColored(kOrange, tr("Preparing shaders: %d left"), left);
    if (button(m, "Write the last 30 s of frame times to the log")) {
        NXLOG_I(kTag, "frame times (F1 menu):\n%s", frame_times_summary(30.0).c_str());
        notify(m, "Frame time summary written to the log.");
    }

    cpu_group(m);

    live_status_group();

    section("Game clock");
    const ClockInfo ck = clock_info();
    if (ck.valid)
        ImGui::Text(tr("%.3fx real time over %d s (1.000 is right); target %d fps, display rate %d, step %.2f frames"), ck.rate, ck.window_s, ck.target,
                    ck.display, static_cast<double>(ck.step));
    else
        ImGui::TextDisabled("%s", tr("Not running yet (title or loading)."));
    ImGui::TextDisabled(tr("Hooks at start: fps60 %s, fps120 %s, smooth step %s"), ck.fps60 ? tr("on") : tr("off"), ck.fps120 ? tr("on") : tr("off"), ck.smooth ? tr("on") : tr("off"));
    if (begin_rows("clk_dbg")) {
        const IniKey& kfix = *ini_key("fefw", "frame_fixes");
        row(m, "Frame-rate fixes", When::Live,
            "At 60 and 120 fps: physics, capes and hair, cutscene shakes, map markers, menu animations and dialogue typing that count frames move at "
            "their 30 fps speed. [fefw] frame_fixes_skip in the ini turns single groups off.");
        if (!env_locked(kfix)) {
            constexpr const char* kFix[] = {"On", "Off"};
            int fidx = normalized(kfix, ini_now(kfix)) == "1" ? 0 : 1;
            if (combo(m, "##fix", &fidx, kFix, 2)) {
                frame_set_enabled(fidx == 0);   // applies at once (fefw_frame.cpp)
                ini_put(m, kfix, fidx == 0 ? "1" : "0");
            }
        }
        end_rows();
    }

    section("Ultrawide");
    const WideInfo wi = wide_info();
    if (!wi.active) {
        ImGui::TextDisabled("%s", tr("Not installed: the output is 16:9 or narrower, or [fefw] ultrawide = off."));
    } else {
        ImGui::Text(tr("Output %d x %d (%.4fx 16:9). Times each hook changed something:"), wi.out_w, wi.out_h, static_cast<double>(wi.k));
        for (int n = 0; n < WideInfo::kCounters; ++n) {
            ImGui::TextDisabled(tr("%s %llu"), wi.names[n] ? wi.names[n] : "?", static_cast<unsigned long long>(wi.counts[n]));
            if (n % 5 != 4 && n + 1 < WideInfo::kCounters) ImGui::SameLine(0, 18);
        }
    }

    section("Logging");
    if (begin_rows("log")) {
        const IniKey& clk = *ini_key("fefw", "clock_log");
        row(m, "Game clock log", When::Live, "A log line with the game clock's speed every this many seconds ([fefw] clock_log); 0 is off.");
        if (!env_locked(clk)) {
            int period = ck.period_s;
            if (islider(m, "##clk", &period, 0, 60, 5, period ? tr("every %d s") : tr("off"))) {
                set_clock_log(period);
                ini_put(m, clk, std::to_string(period));
            }
        }
        const IniKey& lvl = *ini_key("log", "level");
        row(m, "Log level", When::Live, "The lowest level written to the log ([log] level).");
        if (!env_locked(lvl)) {
            int idx = static_cast<int>(log_level());
            if (combo(m, "##lvl", &idx, kLevelNames, 5)) {
                log_set_level(static_cast<LogLevel>(idx));
                ini_put(m, lvl, kLevelVals[idx]);
            }
        }
        constexpr const char* kOnOff[] = {"Off", "On"};
        constexpr const char* kOnOffVals[] = {"0", "1"};
        ini_combo_row(m, *ini_key("gfx", "log_fps"), "Frame rate log", "One line a second with the presented frame rate and the present pass's GPU time ([gfx] log_fps).",
                      kOnOff, kOnOffVals, 2);
        ini_combo_row(m, *ini_key("play", "log_status"), "Play status log", "One line a second with play mode's input state ([play] log_status).", kOnOff,
                      kOnOffVals, 2);
        constexpr const char* kSum[] = {"Off", "Every 5 s", "Every 10 s (default)", "Every 30 s", "Every 60 s"};
        constexpr const char* kSumVals[] = {"0", "5", "10", "30", "60"};
        ini_combo_row(m, *ini_key("diag", "hitch_summary_s"), "Frame summary log", "Frames, mean and 1% low fps, worst frame ([diag] hitch_summary_s).", kSum,
                      kSumVals, 5);
        row(m, "Low latency timings", When::Restart, "One line of Reflex / Anti-Lag timings a second ([latency] log_timings in controls.ini).");
        bool lt = m.edit.extras.latency.log_timings;
        if (check(m, "##lt", &lt)) {
            m.edit.extras.latency.log_timings = lt;
            apply(host, m);
        }
        pending_note(lt != m.boot.extras.latency.log_timings, m.boot.extras.latency.log_timings ? "on" : "off");
        end_rows();
    }
    ImGui::TextDisabled(tr("Log: %llu errors, %llu warnings so far"), static_cast<unsigned long long>(log_count(LogLevel::Error)),
                        static_cast<unsigned long long>(log_count(LogLevel::Warn)));
}

// ---- code mods' own settings (mod API version 4, add_panel) ---------------------------------------------------------------------------
void mods_page(Menu& m) {
    m.help = "Settings from your code mods.";
    if (m.focus_first && m.tab == m.focus_tab) {   // the gamepad cursor starts on the first panel
        ImGui::SetKeyboardFocusHere();
        ImGui::SetNavCursorVisible(true);
        m.focus_first = false;
    }
    ImGui::PushItemWidth(ImGui::GetContentRegionAvail().x * 0.55f);   // a mod's widgets carry their labels to the right
    gfx::draw_mod_panels();
    ImGui::PopItemWidth();
}

// ---- what waits for a restart -----------------------------------------------------------------------------------------------------------
std::string pending_list(Menu& m) {
    std::string s;
    auto add = [&](const char* what) { s += (s.empty() ? "" : ", ") + std::string(tr(what)); };
    for (const IniKey& k : kIni)
        if (ini_pending(m, k)) add(k.label);
    const play::Settings& e = m.edit;
    const play::Settings& b = m.boot;
    if (e.extras.hdr.mode != b.extras.hdr.mode) add("HDR output");
    if (e.extras.hdr.format != b.extras.hdr.format) add("HDR signal");
    if (e.extras.hdr.wide_gamut != b.extras.hdr.wide_gamut) add("wide colour");
    if (e.extras.latency.mode != b.extras.latency.mode) add("low latency");
    if (e.extras.latency.log_timings != b.extras.latency.log_timings) add("latency log");
    if (e.audio.device != b.audio.device) add("audio device");
    if (e.audio.channels != b.audio.channels) add("speakers");
    if (lower(e.fastboot.language) != lower(b.fastboot.language)) add("game language");
    return s;
}

// Only the overlay opening requested by the System menu may show this prompt.
std::atomic<uint64_t> g_quit_opening{0};

void draw_quit_prompt(gfx::Overlay& ov, uint64_t opening) {
    static uint64_t last_opening = 0;
    static bool can_confirm = false;
    const bool opened = opening != last_opening;
    last_opening = opening;
    if (opened) can_confirm = false;
    if (!opened && !ImGui::IsKeyDown(ImGuiKey_GamepadFaceDown) && !ImGui::IsKeyDown(ImGuiKey_Enter) &&
        !ImGui::IsKeyDown(ImGuiKey_KeypadEnter) && !ImGui::IsKeyDown(ImGuiKey_Space) && !ImGui::IsMouseDown(ImGuiMouseButton_Left)) {
        can_confirm = true;
    }
    if (!opened && (ImGui::IsKeyPressed(ImGuiKey_GamepadFaceRight, false) || ImGui::IsKeyPressed(ImGuiKey_Escape, false))) {
        ov.request_hide();
        return;
    }

    const ImVec2 display = ImGui::GetIO().DisplaySize;
    ImGui::GetBackgroundDrawList()->AddRectFilled(ImVec2(0, 0), display, kMenuScrim);
    ImGui::SetNextWindowPos(ImVec2(display.x * 0.5f, display.y * 0.5f), ImGuiCond_Always, ImVec2(0.5f, 0.5f));
    ImGui::SetNextWindowSize(ImVec2(std::min(px(580), display.x * 0.9f), 0), ImGuiCond_Always);
    if (opened) ImGui::SetNextWindowFocus();
    ImGui::PushStyleVar(ImGuiStyleVar_WindowPadding, ImVec2(px(24), px(20)));
    ImGui::PushStyleVar(ImGuiStyleVar_WindowRounding, px(10));
    constexpr ImGuiWindowFlags flags = ImGuiWindowFlags_NoDecoration | ImGuiWindowFlags_NoMove |
                                       ImGuiWindowFlags_NoSavedSettings | ImGuiWindowFlags_AlwaysAutoResize;
    if (ImGui::Begin("##fefw_system_quit", nullptr, flags)) {
        ImGui::TextColored(kAccent, "%s", tr("Quit the game?"));
        nxrt::gfx::text_wrapped("%s", tr("Progress since your last save will be lost."));
        ImGui::Spacing();
        if (opened) ImGui::SetKeyboardFocusHere();
        if (ImGui::Button(tr("Cancel"))) ov.request_hide();
        ImGui::SetItemDefaultFocus();
        ImGui::SameLine();
        ImGui::BeginDisabled(!can_confirm);
        if (ImGui::Button(tr("Quit game"))) play::request_menu_exit();
        ImGui::EndDisabled();
    }
    ImGui::End();
    ImGui::PopStyleVar(2);
}

}  // namespace

bool menu_ask_quit() {
    const uint64_t opening = play::open_settings_menu();
    if (!opening) return false;
    g_quit_opening.store(opening);
    return true;
}

// ---- the window -------------------------------------------------------------------------------------------------------------------------
void settings_menu(play::UiHost& host, gfx::Overlay& ov) {
    const MenuStyle style(ov);
    const uint64_t opening = ov.opening_id();
    if (opening && opening == g_quit_opening.load()) {
        draw_quit_prompt(ov, opening);
        return;
    }
    Menu& m = menu();
    if (!m.loaded) {
        m.boot = host.settings();
        for (const IniKey& k : kIni) ini_boot(m, k);
        m.loaded = true;
    }

    const int frame = ImGui::GetFrameCount();
    const bool opened = frame != m.last_frame + 1;
    m.last_frame = frame;
    if (opened) {   // the gamepad cursor starts on the first row of the page shown, so A and the d-pad work at once
        m.focus_first = true;
        m.focus_tab = m.tab;
    }
    if (!ImGui::IsAnyItemActive()) m.edit = host.settings();   // the working copy follows the game (the counter hotkey, Alt+Enter)
    const play::LiveStatus live = host.status();

    const int tabs = gfx::has_mod_panels() ? kTabCount : kTabMods;   // no Mods tab without a mod that has a panel
    // B or Escape go back; with nothing open or held they close the menu
    const bool back = ImGui::IsKeyPressed(ImGuiKey_GamepadFaceRight, false) || ImGui::IsKeyPressed(ImGuiKey_Escape, false);
    if (back && !m.busy_last && !opened) ov.request_hide();
    // L / R switch tabs (not while a widget is held: L / R then tweak its speed)
    if (!ImGui::IsAnyItemActive() && !ImGui::IsPopupOpen("", ImGuiPopupFlags_AnyPopup)) {
        int step = ImGui::IsKeyPressed(ImGuiKey_GamepadR1, false) ? 1 : ImGui::IsKeyPressed(ImGuiKey_GamepadL1, false) ? -1 : 0;
        if (step) {
            m.tab_request = (m.tab + step + tabs) % tabs;
            m.focus_tab = m.tab_request;
            m.focus_first = true;
        }
    }

    const ImVec2 disp = ImGui::GetIO().DisplaySize;
    ImGui::GetBackgroundDrawList()->AddRectFilled(ImVec2(0, 0), disp, kMenuScrim);
    const float w = std::min(px(1440), disp.x * 0.92f);
    const float h = std::min(px(930), disp.y * 0.92f);
    ImGui::SetNextWindowPos(ImVec2(disp.x * 0.5f, disp.y * 0.5f), ImGuiCond_Always, ImVec2(0.5f, 0.5f));
    ImGui::SetNextWindowSize(ImVec2(w, h), ImGuiCond_Always);
    if (opened) ImGui::SetNextWindowFocus();
    ImGui::PushStyleVar(ImGuiStyleVar_WindowRounding, px(10));
    ImGui::PushStyleVar(ImGuiStyleVar_FrameRounding, px(5));
    ImGui::PushStyleVar(ImGuiStyleVar_CellPadding, ImVec2(px(8), px(4)));
    ImGui::PushStyleVar(ImGuiStyleVar_WindowPadding, ImVec2(px(18), px(14)));
    const ImGuiWindowFlags wf = ImGuiWindowFlags_NoDecoration | ImGuiWindowFlags_NoMove | ImGuiWindowFlags_NoSavedSettings;
    if (ImGui::Begin("##fefw_menu", nullptr, wf)) {
        ImGui::TextColored(kAccent, "%s", tr("Fire Emblem: Fortune's Weave"));
        ImGui::SameLine();
        ImGui::TextDisabled(" %s", tr("settings"));
        const char* hint = tr("L / R tabs   A select   B close");
        const float hint_width = ImGui::CalcTextSize(hint).x;
        const ImGuiStyle& imgui_style = ImGui::GetStyle();
        const float hint_x = ImGui::GetWindowWidth() - imgui_style.WindowPadding.x - hint_width;
        const float heading_end = ImGui::GetItemRectMax().x - ImGui::GetWindowPos().x;
        if (hint_x >= heading_end + imgui_style.ItemSpacing.x) ImGui::SameLine(hint_x);
        nxrt::gfx::text_wrapped_disabled("%s", hint);

        m.help.clear();
        const float bottom = ImGui::GetTextLineHeightWithSpacing() * 3 + ImGui::GetFrameHeightWithSpacing() + imgui_style.ItemSpacing.y * 2;
        if (ImGui::BeginTabBar("##tabs", ImGuiTabBarFlags_FittingPolicyScroll)) {
            for (int t = 0; t < tabs; ++t) {
                const std::string label = std::string(tr(kTabNames[t])) + "###tab" + std::to_string(t);
                if (!ImGui::BeginTabItem(label.c_str(), nullptr, m.tab_request == t ? ImGuiTabItemFlags_SetSelected : 0)) continue;
                m.tab = t;
                ImGui::BeginChild("##page", ImVec2(0, -bottom), ImGuiChildFlags_NavFlattened);
                ImGui::PushItemWidth(-FLT_MIN);
                switch (t) {
                    case kTabDisplay: display_page(host, m, live); break;
                    case kTabGraphics: graphics_page(host, m); break;
                    case kTabFrameRate: framerate_page(host, m, live, ov); break;
                    case kTabAudio: audio_page(host, m); break;
                    case kTabControls: controls_page(host, m, live); break;
                    case kTabGame: game_page(host, m); break;
                    case kTabDebug: debug_page(host, m, ov); break;
                    case kTabMods: mods_page(m); break;
                }
                ImGui::PopItemWidth();
                ImGui::EndChild();
                ImGui::EndTabItem();
            }
            m.tab_request = -1;
            ImGui::EndTabBar();
        }

        // The text gets a separate area so a long notice or settings path cannot cover the buttons.
        ImGui::Separator();
        if (ImGui::BeginChild("##footer_text", ImVec2(0, -ImGui::GetFrameHeightWithSpacing()), ImGuiChildFlags_None, ImGuiWindowFlags_NoNav)) {
            if (!m.help.empty()) nxrt::gfx::text_wrapped("%s", tr(m.help.c_str()));
            else nxrt::gfx::text_wrapped_disabled("%s", tr("Changes apply at once and are saved. Rows marked restart apply when the game starts again."));
            const std::string waits = pending_list(m);
            if (!m.notice.empty() && ImGui::GetTime() < m.notice_until) {
                ImGui::PushStyleColor(ImGuiCol_Text, m.notice_err ? kRed : kGreen);
                nxrt::gfx::text_wrapped("%s", m.notice.c_str());
                ImGui::PopStyleColor();
            } else if (!waits.empty()) {
                ImGui::PushStyleColor(ImGuiCol_Text, kOrange);
                nxrt::gfx::text_wrapped(tr("Restart the game to apply: %s"), waits.c_str());
                ImGui::PopStyleColor();
            } else if (m.tab == kTabMods) {
                nxrt::gfx::text_wrapped_disabled("%s", tr("Each mod decides whether its settings are saved."));
            } else {
                nxrt::gfx::text_wrapped_disabled(tr("Saved to %s and %s"), config_file_path().c_str(), host.settings_path().c_str());
            }
        }
        ImGui::EndChild();
        const char* close = tr("Close");
        const float bw = ImGui::CalcTextSize(close).x + imgui_style.FramePadding.x * 4;
        // Quit game (#72): the same exit as the window's close button (settings saved, caches flushed, exit code 0). Two clicks, so a
        // slip on the way to Close does not end the session.
        static double quit_armed_until = 0;
        const bool quit_armed = ImGui::GetTime() < quit_armed_until;
        const char* quit_ask = tr("Click again to quit");
        const char* quit_idle = tr("Quit game");
        const float qw = std::max(ImGui::CalcTextSize(quit_ask).x, ImGui::CalcTextSize(quit_idle).x) + imgui_style.FramePadding.x * 4;
        const float space = ImGui::GetContentRegionAvail().x - bw - imgui_style.ItemSpacing.x - qw;
        if (space > 0.0f) ImGui::SetCursorPosX(ImGui::GetCursorPosX() + space);
        const std::string quit_label = std::string(quit_armed ? quit_ask : quit_idle) + "###fefw_quit";
        if (ImGui::Button(quit_label.c_str(), ImVec2(qw, 0))) {
            if (quit_armed) play::exit_process(0, "pass", "quit from the F1 menu");
            quit_armed_until = ImGui::GetTime() + 4.0;
        }
        ImGui::SameLine();
        if (ImGui::Button(close, ImVec2(bw, 0))) ov.request_hide();
    }
    ImGui::End();
    ImGui::PopStyleVar(4);
    m.busy_last = ImGui::IsAnyItemActive() || ImGui::IsPopupOpen("", ImGuiPopupFlags_AnyPopup);
    static const bool debug_nav = config_get_bool("menu", "debug_nav", false);   // [menu] debug_nav: log the gamepad cursor (test aid)
    if (debug_nav) {
        ImGuiContext& g = *GImGui;
        static ImGuiID last_nav = 1;
        static bool last_pop = false;
        const bool pop = ImGui::IsPopupOpen("", ImGuiPopupFlags_AnyPopup);
        if (g.NavId != last_nav || pop != last_pop || opened)
            NXLOG_I(kTag, "nav: id %08x window %s cursor %d active %08x popup %d focus_first %d tab %d", g.NavId, g.NavWindow ? g.NavWindow->Name : "-",
                    g.NavCursorVisible ? 1 : 0, g.ActiveId, pop ? 1 : 0, m.focus_first ? 1 : 0, m.tab);
        last_nav = g.NavId;
        last_pop = pop;
    }
}

}  // namespace nxrt::games::fefw
