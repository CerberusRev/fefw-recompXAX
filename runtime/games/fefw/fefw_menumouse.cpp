// SPDX-License-Identifier: GPL-3.0-or-later
// Fire Emblem: Fortune's Weave: pointing at menu entries with the mouse ([fefw] menu_pointer, on by default).
//
// The game's mouse controls move a menu's selection by the mouse's motion, one entry per flick past a threshold (the mouse system
// [0x22983a8], 0x71015860e0: the motion piles up at +0x244 / +0x248 and a step up, down, left or right is set at +0x24c once it passes
// +0x230 times the situation's scale), and a left click picks the selected entry. Nothing in the game reads where the pointer is in a
// menu. This file makes the entry under the Windows pointer the selected one.
//
// Every frame it collects the nn::ui2d panes the game calculates (Picture::Calculate 0x595740 and Window::Calculate 0x5af080 have inline
// sites after their LoadMtx, x19 / x20 = the pane; fefw_wide.cpp). Pane fields: +0x50 the size as laid out, +0x70 the global matrix (3 x 4
// row major; its translation is the pane's origin in 1920 x 1080 layout units, origin at the screen's centre, y up), +0x5b the base
// position that puts the origin at a side or corner (pane_origin_offset finds the centre), +0xb0 the name.
//  - The selection cursor is the feather the menus draw at the selected entry: a pane named "Cursor" (62 x 62) in a layout of its own
//    (L_Cursor), placed by the menu's code. It points with its tip, the pane's lower right corner: level with a title menu entry's centre,
//    at the top left corner of a yes / no button.
//  - The selected entry is the pane at the tip whose kind (name and laid-out size) has siblings at other places: a list ("Select" 596 x
//    204 for the title menu, whose panes overlap; "Wdw" 352 x 74 for unit commands; "Wdw" 336 x 48 and "Wdw_Overlay" 420 x 60 in dialogs).
//    The selected entry's highlight animates its scale, so kinds compare the laid-out size. Helper panes stacked on one spot ("Bind") are
//    no list. The kind chosen before wins while it is still at the tip, so overlapping layouts do not take turns.
//  - The entry under the pointer is the sibling it is in (the nearest centre when several overlap).
// While the two differ it sends one flick of Joy-Con 2 mouse motion toward it (hid::jc2_mouse_inject) once the feather stands still, and
// waits a few frames; the PC mouse's own motion is held back meanwhile (fefw_game.cpp), so the selection never wanders off the pointer. A
// left click waits until the selection has reached the entry under the pointer (hid::jc2_mouse_defer_clicks), then picks it as the game's
// own click does. A menu with one entry needs nothing: the game's click picks it.
#include <algorithm>
#include <cctype>
#include <cmath>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <mutex>
#include <string>
#include <vector>

#include "fefw_game.h"
#include "nxrt/config.h"
#include "nxrt/hooks.h"
#include "nxrt/input_source.h"
#include "nxrt/jc2_mouse.h"
#include "nxrt/log.h"
#include "nxrt/memory.h"

namespace nxrt::games::fefw {

namespace {

constexpr const char* kTag = "fefw-menu";
constexpr uint64_t kPictureCalc = 0x595784;
constexpr uint64_t kWindowCalc = 0x5af0b8;

struct Pane {
    char name[25] = {};
    float x = 0, y = 0, w = 0, h = 0;      // centre and size in layout units (scale applied)
    float rw = 0, rh = 0;                  // the size as laid out (the selected entry's highlight animates its scale)
    float ox = 0, oy = 0;                  // the origin (the matrix's translation), the centre's offset from it before the matrix, the scale
    float offx = 0, offy = 0, sx = 1, sy = 1;
    bool window = false;
    bool contains(float px, float py) const { return std::fabs(px - x) <= w * 0.5f && std::fabs(py - y) <= h * 0.5f; }
};

struct State {
    bool on = false, log = false;
    bool hooked = false;                    // the pane hooks are in (menu_pointer, or one of the mouse's other menu switches)
    float flick = 600.0f;                   // Joy-Con 2 mouse motion of one flick ([fefw] menu_pointer_flick)
    int gap = 4;                            // frames between flicks
    std::mutex mu;
    std::vector<Pane> frame;
    int cooldown = 0;
    float last_cx = 1e9f, last_cy = 1e9f;   // the cursor pane last frame: it slides between entries, and a flick waits until it stands
    Pane kind;                              // the kind of entry chosen last (name and size): kept while it stays beside the cursor
    bool have_kind = false;
    bool pending = false;                   // the entry under the pointer is not the selected one yet
    float hov_x = 1e9f, hov_y = 1e9f;       // the entry flicked toward, where the selection was then, and flicks in a row that moved nothing
    float from_x = 1e9f, from_y = 1e9f;
    int fruitless = 0;
    uint64_t frames = 0, flicks = 0;
    bool was_active = false;
    // the wheel steps the selection, one entry a notch ([fefw] menu_wheel): while steps are left, or until the pointer moves after them,
    // the entry under the pointer is not chased (the selection would go straight back)
    bool wheel = true;
    bool commands = false;                  // the unit command menu follows the pointer too ([fefw] menu_pointer_commands; off: the wheel only)
    float wheel_acc = 0;                    // notches not yet whole (a smooth-scrolling wheel sends parts)
    int wheel_steps = 0;                    // steps left: - = up, + = down
    bool wheel_hold = false;
    float wheel_u = 0, wheel_v = 0;         // the pointer when the wheel was last turned
    uint64_t wheel_moves = 0;
    // the wheel turned over another list than the one the feather is in (a shop's item list beside its character list): the game's
    // list switch ([fefw] menu_list_button, Y: the keyboard's F) is pressed once; no other switch for list_wait frames
    uint64_t list_button = 0;
    int list_wait = 0;
    // The combat forecast ([fefw] forecast_mouse): the right stick up / down moves between its weapon row and its combat art row, left /
    // right changes the one picked (in a dungeon's fights: up / down the action, left / right the target). The mouse's wheel and its Back / Forward buttons push the stick there, one step each (hid::jc2_mouse_layer_stick: held
    // a few frames, then let go, so the game sees one push); menumouse_frame recognises the screen.
    bool forecast_on = true;
    bool forecast = false, was_forecast = false;
    uint64_t forecast_seen = 0;             // the frame it was last up (frames + 1; 0 = never), for the prompt glyphs
    float fc_acc = 0;
    int fx = 0, fy = 0;                     // steps queued: + = right / up
    int phase = 0;                          // frames left of the push or of the gap after it
    bool pushing = false;
    uint64_t pushes = 0;
    char last_group[25] = {};
    bool dungeon = false;                   // a dungeon's fight screen is up (menumouse_frame)
    uint64_t dungeon_seen = 0;              // the frame it was last up (frames + 1; 0 = never), for the prompt glyphs
    int dx_steps = 0;                       // its character switches queued: + = right
    // The Adventurer's Journal (any of its tabs): the right stick left / right turns its tabs; its pages without a
    // feather leave Back / Forward to the game, so they push the stick there on every tab (one step each, as the forecast's), kept from the game
    bool journal = false;
    uint64_t journal_seen = 0;              // the frame it was last up (frames + 1; 0 = never), for the prompt glyphs
    uint32_t held_buttons = 0;              // the buttons kept from the game (hid::jc2_mouse_hold_buttons)
    char last_why[160] = {};
    // right click in a menu ([fefw] menu_right_back): the game's Back (B) for a few frames, the right button kept from the game; with no
    // menu up the right click reaches the game as before
    bool right_back = true;
    int back_frames = 0;
    uint64_t backs = 0;
    // the mouse's Back / Forward in a menu ([fefw] menu_side_tabs): the game's L / R (its character tabs; the keyboard's Q / E) for a few
    // frames, the side buttons kept from the game (its Back opens its mouse help). A pad button pressed while the mouse is on its surface
    // goes unseen (the game's mouse controls read R / ZR as the clicks), so the mouse is lifted first, as a key press lifts it.
    bool side_tabs = true;
    int tab_frames = 0;
    uint64_t tab_button = 0;
    uint64_t tabs = 0;
};

State& st() {
    static State s;
    return s;
}

void note(uint64_t pane, bool window) {
    if (!mem::is_mapped(pane, 0xd0)) return;
    Pane p;
    std::memcpy(p.name, reinterpret_cast<const void*>(pane + 0xb0), 24);
    p.name[24] = 0;
    float size[2], m[12];
    std::memcpy(size, reinterpret_cast<const void*>(pane + 0x50), 8);
    std::memcpy(m, reinterpret_cast<const void*>(pane + 0x70), sizeof m);
    // the matrix places the pane's origin, which its base position (+0x5b: bits 0-1 horizontal, 2-3 vertical; 0 centre, 1 left / top,
    // 2 right / bottom) puts at a side or corner: the unit commands' "Wdw" are placed by their left edge. The centre is half the size
    // away from it, through the matrix (scale and turn)
    const float off_x = pane_origin_offset(pane, size[0], false), off_y = pane_origin_offset(pane, size[1], true);
    p.x = m[3] + m[0] * off_x + m[1] * off_y;
    p.y = m[7] + m[4] * off_x + m[5] * off_y;
    p.ox = m[3];
    p.oy = m[7];
    p.offx = off_x;
    p.offy = off_y;
    p.sx = m[0];
    p.sy = m[5];
    p.rw = size[0];
    p.rh = size[1];
    p.w = size[0] * std::fabs(m[0]);
    p.h = size[1] * std::fabs(m[5]);
    p.window = window;
    if (!(p.w > 1 && p.h > 1) || !std::isfinite(p.x) || !std::isfinite(p.y)) return;
    State& s = st();
    std::lock_guard<std::mutex> lk(s.mu);
    if (s.frame.size() < 2048) s.frame.push_back(p);
}

void hook_picture(::Ctx* c, uint64_t, void*) { note(c->x[19], false); }
void hook_window(::Ctx* c, uint64_t, void*) { note(c->x[20], true); }

// One frame of the forecast's stick pushes: hold one queued step for kHold frames, let go for kGap, then the next.
void stick_tick(State& s) {
    constexpr int kHold = 4, kGap = 4;
    if (s.phase > 0) --s.phase;
    if (s.phase > 0) return;
    if (s.pushing) {
        hid::jc2_mouse_layer_stick(0, 0);
        s.pushing = false;
        s.phase = kGap;
        return;
    }
    if (s.fx == 0 && s.fy == 0) return;
    float x = 0, y = 0;
    if (s.fx != 0) {
        x = s.fx > 0 ? 1.0f : -1.0f;
        s.fx += s.fx > 0 ? -1 : 1;
    } else {
        y = s.fy > 0 ? 1.0f : -1.0f;
        s.fy += s.fy > 0 ? -1 : 1;
    }
    hid::jc2_mouse_layer_stick(x, y);
    if (s.log) NXLOG_I(kTag, "%s: right stick pushed %.0f,%.0f", s.journal ? "journal" : "combat forecast", static_cast<double>(x), static_cast<double>(y));
    s.pushing = true;
    s.phase = kHold;
    ++s.pushes;
}

bool same_kind(const Pane& a, const Pane& b) {
    return std::strcmp(a.name, b.name) == 0 && std::fabs(a.rw - b.rw) < 1.0f && std::fabs(a.rh - b.rh) < 1.0f;
}

}  // namespace

bool menumouse_pending() { return st().pending; }
uint32_t menumouse_held_buttons() { return st().held_buttons; }
uint64_t menumouse_layer_buttons() {
    const State& s = st();
    return (s.back_frames > 0 ? hid::btn(hid::kBtnB) : 0) | (s.tab_frames > 0 ? s.tab_button : 0);
}

bool pc_mouse_style() {
    static const bool pc = [] {
        std::string v = config_get_str("fefw", "mouse_style", "pc");
        for (char& ch : v) ch = static_cast<char>(std::tolower(static_cast<unsigned char>(ch)));
        return v != "game";
    }();
    return pc;
}

// The combat forecast was up in the last half second (its stick prompts show the mouse's buttons then, fefw_prompts.cpp).
bool menumouse_forecast() {
    const State& s = st();
    return s.forecast_on && s.forecast_seen && s.frames + 1 - s.forecast_seen < 30;
}

// A dungeon's fight screen was up in the last half second (its stick prompts show the mouse's buttons then, as the forecast's).
bool menumouse_dungeon() {
    const State& s = st();
    return s.dungeon_seen && s.frames + 1 - s.dungeon_seen < 30;
}

// The Adventurer's Journal was up in the last half second (its tab prompt shows Back / Forward then).
bool menumouse_journal() {
    const State& s = st();
    return s.journal_seen && s.frames + 1 - s.journal_seen < 30;
}

void menumouse_install(uint64_t base) {
    State& s = st();
    s.on = config_get_bool("fefw", "menu_pointer", pc_mouse_style());
    s.log = config_get_bool("fefw", "map_mouse_log", false);
    s.flick = static_cast<float>(std::clamp(config_get_double("fefw", "menu_pointer_flick", 600.0), 50.0, 5000.0));
    s.wheel = config_get_bool("fefw", "menu_wheel", true);
    s.commands = config_get_bool("fefw", "menu_pointer_commands", false);
    s.forecast_on = config_get_bool("fefw", "forecast_mouse", pc_mouse_style());
    s.right_back = config_get_bool("fefw", "menu_right_back", pc_mouse_style());
    s.side_tabs = config_get_bool("fefw", "menu_side_tabs", pc_mouse_style());
    {
        std::string b = config_get_str("fefw", "menu_list_button", "y");
        for (char& ch : b) ch = static_cast<char>(std::tolower(static_cast<unsigned char>(ch)));
        s.list_button = b == "none" ? 0 : hid::btn(b == "x" ? hid::kBtnX : b == "zl" ? hid::kBtnZL : b == "zr" ? hid::kBtnZR : b == "minus" ? hid::kBtnMinus : hid::kBtnY);
    }
    // the panes are read for the forecast, the Back / Forward buttons and right click Back too, each with a switch of its own
    if (!s.on && !s.forecast_on && !s.right_back && !s.side_tabs) return;
    s.hooked = true;
    hook_add_inline(base + kPictureCalc, &hook_picture);
    hook_add_inline(base + kWindowCalc, &hook_window);
    NXLOG_I(kTag, "menu entries follow the pointer: %s (flick %.0f); forecast %d, right click Back %d, side buttons %d", s.on ? "on" : "off",
            static_cast<double>(s.flick), s.forecast_on ? 1 : 0, s.right_back ? 1 : 0, s.side_tabs ? 1 : 0);
}

// Main thread, once per presented frame. `map_busy`: the map cursor has the pointer this frame. Returns true while a menu has it (the
// caller then keeps the mouse uncaptured and holds its motion back).
bool menumouse_frame(bool map_busy) {
    State& s = st();
    if (!s.hooked) return false;
    ++s.frames;
    std::vector<Pane> f;
    {
        std::lock_guard<std::mutex> lk(s.mu);
        f.swap(s.frame);
    }
    if (s.cooldown > 0) --s.cooldown;
    s.pending = false;
    // the wheel's notches and the buttons pressed since last frame: whole notches become steps while a menu is up, the rest is dropped
    const float notches = hid::jc2_mouse_take_wheel();
    const uint32_t presses = mouse_presses();
    // Mouse controls Off ([input] jc2_mouse = off): the mouse does nothing in the game, so nothing here either; what was queued or held is let go
    if (hid::jc2_mouse_mode() == hid::Jc2MouseMode::Off) {
        if (s.pushing) hid::jc2_mouse_layer_stick(0, 0);
        s.pushing = false;
        s.phase = 0;
        s.fx = s.fy = s.dx_steps = 0;
        s.fc_acc = 0;
        s.back_frames = s.tab_frames = 0;
        s.held_buttons = 0;
        s.forecast = s.was_forecast = s.dungeon = s.journal = false;
        s.was_active = false;
        s.wheel_acc = 0;
        s.wheel_steps = 0;
        s.wheel_hold = false;
        return false;
    }
    // The combat forecast: the map with the two units' HP panels over it, recognised by the arrows of its attack order ("AttackTurn_Arrow")
    // or, where it draws none (in a dungeon's fights), by the two units' portraits on those panels ("Player_Face" and "Target_Face"):
    // panes no other screen has. There the wheel pushes the right stick up / down and the mouse's Back / Forward buttons push it left /
    // right, one step each (on a battle map: the weapon or combat art row, and the row's choice; in a dungeon: the action, and the target);
    // the stick pushes go on from last frame. Back and Forward do not reach the game meanwhile (its Back opens its mouse help). When the
    // forecast is gone the queue is dropped, the stick let go and the buttons given back.
    stick_tick(s);
    s.was_forecast = s.forecast;
    auto has = [&f](const char* name) { return std::any_of(f.begin(), f.end(), [name](const Pane& p) { return std::strcmp(p.name, name) == 0; }); };
    s.forecast = s.forecast_on && (has("AttackTurn_Arrow") || (has("Player_Face") && has("Target_Face")));
    // A dungeon's fight screen (its enemies' panels: "Enemy_Bg" with "IconEnemyForcesSymbol"): the game's mouse controls switch the acting
    // character with a flick left or right and step the action list with one up or down. The wheel steps the list (below, the unit
    // command menu's way); Back / Forward are one flick left / right each, and do not reach the game (its Back opens its mouse help).
    const bool dungeon = !s.forecast && has("Enemy_Bg") && has("IconEnemyForcesSymbol");
    if (dungeon != s.dungeon && s.log) NXLOG_I(kTag, "dungeon fight %s", dungeon ? "screen: Back / Forward switch the character" : "screen closed");
    s.dungeon = dungeon;
    if (dungeon) s.dungeon_seen = s.frames + 1;
    // The Adventurer's Journal: each of its tabs has a main window of its own size, a size no other screen's window has (its list
    // 734 x 880, calendar 1820 x 900, mini-map page 1576 x 832, quest page 1014 x 882). The right stick turns its tabs, on every tab,
    // also those with the feather (where Back / Forward would otherwise press L / R)
    const bool journal = s.side_tabs && !s.forecast && !dungeon && std::any_of(f.begin(), f.end(), [](const Pane& p) {
        if (!p.window || std::strcmp(p.name, "Wdw") != 0) return false;
        static constexpr float kSizes[][2] = {{734, 880}, {1820, 900}, {1576, 832}, {1014, 882}};
        for (const auto& sz : kSizes)
            if (std::fabs(p.rw - sz[0]) < 1.0f && std::fabs(p.rh - sz[1]) < 1.0f) return true;
        return false;
    });
    if (journal != s.journal && s.log) NXLOG_I(kTag, "journal %s", journal ? "up: Back / Forward turn its tabs (the right stick)" : "closed");
    s.journal = journal;
    if (journal) s.journal_seen = s.frames + 1;
    const uint32_t hold = s.forecast || dungeon || journal ? (1u << 3) | (1u << 4) : 0;
    s.held_buttons = hold;    // handed to hid::jc2_mouse_hold_buttons by frame_all, with the map's
    // Right click: Back while a menu is up (the menus' feather "Cursor" 62 x 62 is calculated, or the combat forecast / a dungeon fight
    // screen), held from the game so it does not also do the game's own right click; with no menu it reaches the game.
    if (s.back_frames > 0) --s.back_frames;
    {
        const bool feather_up = std::any_of(f.begin(), f.end(), [](const Pane& p) {
            return std::strcmp(p.name, "Cursor") == 0 && std::fabs(p.rw - 62.0f) < 1.0f && std::fabs(p.rh - 62.0f) < 1.0f;
        });
        const bool menu_up = s.right_back && !map_busy && mouse_info().mode && (feather_up || s.forecast || dungeon);
        if (menu_up) {
            s.held_buttons |= 1u << 1;
            if ((presses & (1u << 1)) && s.back_frames == 0) {
                s.back_frames = 6;
                ++s.backs;
                if (s.log) NXLOG_I(kTag, "right click: Back in the menu (%llu so far)", static_cast<unsigned long long>(s.backs));
            }
        } else if ((presses & (1u << 1)) && s.log) {
            NXLOG_I(kTag, "right click left to the game: menu_right_back %d, map cursor %d, mouse mode %d, feather %d, forecast %d, dungeon %d",
                    s.right_back ? 1 : 0, map_busy ? 1 : 0, mouse_info().mode ? 1 : 0, feather_up ? 1 : 0, s.forecast ? 1 : 0, dungeon ? 1 : 0);
        }
        // Back / Forward in a menu (not the forecast's or a dungeon fight's, which use them below): the game's L / R, the mouse lifted
        if (s.tab_frames > 0) --s.tab_frames;
        if (s.list_wait > 0) --s.list_wait;
        // not only in the game's mouse mode: a side press lifts the mouse, the game leaves that mode until the mouse moves, and the next
        // press (with the mouse still) would wake it and reach the game (its Back opens its mouse help)
        const bool tabs_up = s.side_tabs && !map_busy && feather_up && !s.forecast && !dungeon && !journal;
        if (tabs_up) {
            s.held_buttons |= (1u << 3) | (1u << 4);
            const uint32_t side = presses & ((1u << 3) | (1u << 4));
            if (side && s.tab_frames == 0) {
                const bool back = (side & (1u << 4)) != 0;
                hid::jc2_mouse_other_input();
                hid::jc2_mouse_lift(250);    // in On mode too (keys do not lift it there)
                s.tab_button = hid::btn(back ? hid::kBtnL : hid::kBtnR);
                s.tab_frames = 6;
                ++s.tabs;
                if (s.log) NXLOG_I(kTag, "side button: the mouse lifted, the game's %s in the menu (%llu so far)", back ? "L" : "R",
                                   static_cast<unsigned long long>(s.tabs));
            }
        }
    }
    if (dungeon) {
        if (presses & (1u << 4)) --s.dx_steps;    // Back: the character before
        if (presses & (1u << 3)) ++s.dx_steps;    // Forward: the next one
        s.dx_steps = std::clamp(s.dx_steps, -4, 4);
        if (s.dx_steps != 0 && s.cooldown == 0) {
            hid::jc2_mouse_inject(s.dx_steps > 0 ? s.flick : -s.flick, 0);
            if (s.log) NXLOG_I(kTag, "dungeon fight: flick %s", s.dx_steps > 0 ? "right" : "left");
            s.dx_steps += s.dx_steps > 0 ? -1 : 1;
            s.cooldown = s.gap * 2;
        }
    } else {
        s.dx_steps = 0;
    }
    if (s.forecast) {
        s.forecast_seen = s.frames + 1;
        if (!s.was_forecast && s.log) NXLOG_I(kTag, "combat forecast: the wheel picks the weapon or combat art row, Back / Forward change it");
        if (s.log && (presses || notches != 0.0f))
            NXLOG_I(kTag, "combat forecast: buttons pressed %#x, wheel %.1f", presses, static_cast<double>(notches));
        if (presses & (1u << 4)) --s.fx;      // Back: the choice before
        if (presses & (1u << 3)) ++s.fx;      // Forward: the next one
        s.fc_acc += notches;                  // away from the user: the stick up (the row above)
        while (s.fc_acc >= 1.0f) {
            s.fc_acc -= 1.0f;
            ++s.fy;
        }
        while (s.fc_acc <= -1.0f) {
            s.fc_acc += 1.0f;
            --s.fy;
        }
        s.fx = std::clamp(s.fx, -4, 4);
        s.fy = std::clamp(s.fy, -4, 4);
    } else if (journal) {
        if (presses & (1u << 4)) --s.fx;      // Back: the tab before
        if (presses & (1u << 3)) ++s.fx;      // Forward: the next one
        s.fx = std::clamp(s.fx, -4, 4);
        s.fy = 0;
        s.fc_acc = 0;
    } else {
        if (s.was_forecast && s.log) NXLOG_I(kTag, "combat forecast closed (%llu stick pushes so far)", static_cast<unsigned long long>(s.pushes));
        s.fx = s.fy = 0;
        s.fc_acc = 0;
        if (s.pushing) {
            hid::jc2_mouse_layer_stick(0, 0);
            s.pushing = false;
            s.phase = 0;
        }
    }
    const MouseInfo mi = mouse_info();
    float u = 0, v = 0;
    if (!s.on || map_busy || !mi.valid || !mi.mode || wide_info().active || !mapmouse_pointer(&u, &v)) {
        s.was_active = false;
        s.wheel_acc = 0;
        s.wheel_steps = 0;
        s.wheel_hold = false;
        return false;
    }
    // the selection cursor: the last "Cursor" pane calculated (dialogs are calculated over the screens beneath them). The menus' feather is
    // laid out 62 x 62; the world map has other "Cursor" panes, its minimap's (44 x 44, in the corner) and, on the list of places the
    // carriage menu opens, the one on the map's regions (49 x 49): those would take the list's place, and the game would get the mouse back
    // (captured, its pointer hidden). The feather wins; another "Cursor" only where none is calculated.
    const Pane* cur = nullptr;
    const Pane* feather = nullptr;
    for (const Pane& p : f) {
        if (std::strcmp(p.name, "Cursor") != 0) continue;
        cur = &p;
        if (std::fabs(p.rw - 62.0f) < 1.0f && std::fabs(p.rh - 62.0f) < 1.0f) feather = &p;
    }
    if (feather) cur = feather;
    if (!cur) {
        s.was_active = false;
        s.have_kind = false;
        s.wheel_acc = 0;
        s.wheel_steps = 0;
        s.wheel_hold = false;
        return false;
    }
    const float px = (u - 0.5f) * 1920.0f, py = (0.5f - v) * 1080.0f;
    // The feather points at the selected entry with its tip, the cursor pane's lower right corner (its own layout L_Cursor, placed by the
    // menu's code: at the top left of a yes / no button, level with a title menu entry's centre).
    const float tx = cur->x + cur->w * 0.5f, ty = cur->y - cur->h * 0.5f;
    // The selected entry: a pane at the tip (in it, or within a few units) whose kind (name and laid-out size) has siblings at other
    // places. The kind chosen before wins while it is still at the tip; then the pane the tip is in (or nearest to), then the pane whose
    // centre is most nearly level with the tip (overlapping list panes: the title menu's "Select" are 204 high, 94 apart), then the longer
    // list, then the larger pane.
    constexpr float kSlack = 16.0f;
    const Pane* sel = nullptr;
    int sel_members = 0;
    float sel_out = 1e30f, sel_level = 1e30f;
    for (const Pane& p : f) {
        if (&p == cur || std::strncmp(p.name, "Cursor", 6) == 0 || p.rw >= 1500 || p.rh >= 900) continue;
        const float ex = std::max(0.0f, std::fabs(tx - p.x) - p.w * 0.5f), ey = std::max(0.0f, std::fabs(ty - p.y) - p.h * 0.5f);
        if (ex > kSlack || ey > kSlack) continue;
        // siblings at other places: a list, not panes stacked on one spot (helper panes such as "Bind" all sit at the centre)
        int members = 0;
        float x0 = p.x, x1 = p.x, y0 = p.y, y1 = p.y;
        for (const Pane& q : f) {
            if (!same_kind(p, q)) continue;
            ++members;
            x0 = std::min(x0, q.x);
            x1 = std::max(x1, q.x);
            y0 = std::min(y0, q.y);
            y1 = std::max(y1, q.y);
        }
        if (members < 2 || (x1 - x0 < 8.0f && y1 - y0 < 8.0f)) continue;
        const float out = std::sqrt(ex * ex + ey * ey), level = std::fabs(ty - p.y) + 0.1f * std::fabs(tx - p.x);
        const bool sticky = s.have_kind && same_kind(p, s.kind), sel_sticky = sel && s.have_kind && same_kind(*sel, s.kind);
        bool take = !sel;
        if (!take && sticky != sel_sticky) take = sticky;
        else if (!take && std::fabs(out - sel_out) > 2.0f) take = out < sel_out;
        else if (!take && std::fabs(level - sel_level) > 2.0f) take = level < sel_level;
        else if (!take) take = members > sel_members || (members == sel_members && p.rw * p.rh > sel->rw * sel->rh);
        if (take) {
            sel = &p;
            sel_members = members;
            sel_out = out;
            sel_level = level;
        }
    }
    if (!sel) {
        s.was_active = false;
        s.have_kind = false;
        return false;
    }
    // The feather may point at a small part of each entry: the unit list's portrait ("Face" 116 x 60 in a "Frm" 634 x 60 row), an item
    // row's equip mark ("IconEquip" 18 x 18 in "Frm" 876 x 42), a god card's lock ("IconLock" 60 x 60 on a "Bg" 274 x 438 card). The entry
    // is then the larger kind that holds one member of the list each, one to one: the row or the card (a frame round several entries holds
    // more than one). The largest such kind wins.
    const Pane* base_sel = sel;
    {
        std::vector<const Pane*> mem;
        for (const Pane& p : f)
            if (same_kind(p, *sel) && std::none_of(mem.begin(), mem.end(), [&p](const Pane* m) { return std::fabs(m->x - p.x) < 1 && std::fabs(m->y - p.y) < 1; }))
                mem.push_back(&p);
        const Pane* best = nullptr;
        std::vector<const Pane*> seen_kinds;
        for (const Pane& k : f) {
            if (k.rw * k.rh <= sel->rw * sel->rh * 1.5f || k.rw >= 1500 || k.rh >= 900 || std::strncmp(k.name, "Cursor", 6) == 0) continue;
            if (std::any_of(seen_kinds.begin(), seen_kinds.end(), [&k](const Pane* q) { return same_kind(*q, k); })) continue;
            seen_kinds.push_back(&k);
            // each member of the list in its own pane of this kind (the nearest centre among those holding it)
            std::vector<const Pane*> owner;
            bool ok = true;
            for (const Pane* m : mem) {
                const Pane* o = nullptr;
                float od = 1e30f;
                for (const Pane& q : f) {
                    if (!same_kind(q, k) || !q.contains(m->x, m->y)) continue;
                    const float d = (q.x - m->x) * (q.x - m->x) + (q.y - m->y) * (q.y - m->y);
                    if (d < od) {
                        o = &q;
                        od = d;
                    }
                }
                if (!o || std::any_of(owner.begin(), owner.end(), [o](const Pane* w) { return std::fabs(w->x - o->x) < 1 && std::fabs(w->y - o->y) < 1; })) {
                    ok = false;
                    break;
                }
                owner.push_back(o);
            }
            if (!ok || owner.size() < 2) continue;
            // the selected member's own pane of this kind stands for the selection
            const Pane* mine = nullptr;
            for (size_t i = 0; i < mem.size(); ++i)
                if (std::fabs(mem[i]->x - sel->x) < 1 && std::fabs(mem[i]->y - sel->y) < 1) mine = owner[i];
            if (mine && (!best || k.rw * k.rh > best->rw * best->rh)) best = mine;
        }
        if (best) sel = best;
    }
    if (s.log && base_sel != sel && !same_kind(*sel, s.kind))
        NXLOG_I(kTag, "menu: entries of \"%s\" (%.0fx%.0f) are taken as their \"%s\" (%.0fx%.0f)", base_sel->name, static_cast<double>(base_sel->rw),
                static_cast<double>(base_sel->rh), sel->name, static_cast<double>(sel->rw), static_cast<double>(sel->rh));
    s.kind = *sel;
    s.have_kind = true;
    // the member under the pointer: the nearest centre among those it is in (a list's panes may overlap: the title menu's "Select" are
    // 204 high, 94 apart)
    // Each member is measured at the scale most of the list shares: the selected entry's highlight animates its scale, and for a pane
    // placed by an edge that moves its centre too, so its own would hand the pointer to a neighbour and back every few frames.
    float ref_sx = sel->sx, ref_sy = sel->sy;
    {
        int best = -1;
        for (const Pane& a : f) {
            if (!same_kind(a, *sel)) continue;
            int n = 0;
            for (const Pane& b : f)
                if (same_kind(b, *sel) && std::fabs(b.sx - a.sx) <= 0.02f * std::fabs(a.sx) + 1e-4f && std::fabs(b.sy - a.sy) <= 0.02f * std::fabs(a.sy) + 1e-4f) ++n;
            if (n > best || (n == best && &a != sel)) {
                best = n;
                ref_sx = a.sx;
                ref_sy = a.sy;
            }
        }
    }
    auto at_ref = [&](const Pane& p) {
        Pane q = p;
        q.x = p.ox + ref_sx * p.offx;
        q.y = p.oy + ref_sy * p.offy;
        q.w = p.rw * std::fabs(ref_sx);
        q.h = p.rh * std::fabs(ref_sy);
        return q;
    };
    // A pointer in the gap between two rows (a list's "Frm" 522 x 42 are 48 apart) takes the nearer one: an entry counts up to kGap
    // units beyond its edges, the nearest edge winning, then the nearest centre.
    constexpr float kGap = 8.0f;
    const Pane* hov = nullptr;
    float hov_out = 1e30f, hov_d = 1e30f;
    for (const Pane& p : f) {
        if (!same_kind(p, *sel)) continue;
        const Pane q = at_ref(p);
        const float ex = std::max(0.0f, std::fabs(px - q.x) - q.w * 0.5f), ey = std::max(0.0f, std::fabs(py - q.y) - q.h * 0.5f);
        if (ex > kGap || ey > kGap) continue;
        const float out = std::max(ex, ey);
        const float d = (q.x - px) * (q.x - px) + (q.y - py) * (q.y - py);
        if (out < hov_out - 0.01f || (out < hov_out + 0.01f && d < hov_d)) {
            hov = &p;
            hov_out = out;
            hov_d = d;
        }
    }
    const bool active = true;      // a menu with entries is up: the pointer owns its selection
    if (s.log && (!s.was_active || std::strcmp(s.last_group, sel->name) != 0)) {
        NXLOG_I(kTag, "menu: %d entries of \"%s\" (%.0fx%.0f), cursor at %.0f,%.0f", sel_members, sel->name, static_cast<double>(sel->w),
                static_cast<double>(sel->h), static_cast<double>(cur->x), static_cast<double>(cur->y));
        std::strncpy(s.last_group, sel->name, 24);
    }
    s.was_active = active;
    // where the Windows pointer comes back if the mouse was captured (a camera scene before the menu): at the selected entry
    hid::jc2_mouse_set_return_point(std::clamp(sel->x / 1920.0f + 0.5f, 0.0f, 1.0f), std::clamp(0.5f - sel->y / 1080.0f, 0.0f, 1.0f));
    // a captured mouse (the request frees it next frame) leaves only where the pointer was: nothing is pointed at yet
    if (!mapmouse_pointer_live()) hov = nullptr;
    // the unit command menu (Attack, Items, Wait...: "Wdw" 352 x 74) sits beside the map cursor, where the pointer passes on its way: it
    // takes the wheel only unless [fefw] menu_pointer_commands is set, and a click picks the entry the wheel selected. The world map's menu
    // on a place (the carriage's) is made of the same panes but is no battle menu: it follows the pointer. The world map is known by its
    // minimap ("ZoomArea", with the places' "IconSpot"), which no battle screen has.
    auto is_command = [](const Pane& p) { return std::strcmp(p.name, "Wdw") == 0 && std::fabs(p.rw - 352.0f) < 1.0f && std::fabs(p.rh - 74.0f) < 1.0f; };
    const bool command_menu = (is_command(*sel) || is_command(*base_sel)) && !has("ZoomArea");
    if (command_menu && !s.commands) hov = nullptr;
    // the wheel: away from the user moves the selection up, toward the user down, one entry a notch; the pointer gets the selection
    // back once it moves
    const bool still = std::fabs(cur->x - s.last_cx) < 1.5f && std::fabs(cur->y - s.last_cy) < 1.5f;
    if (s.wheel && !s.forecast) {
        bool notches_dropped = false;
        s.wheel_acc += notches;
        while (s.wheel_acc >= 1.0f) {
            s.wheel_acc -= 1.0f;
            --s.wheel_steps;
        }
        while (s.wheel_acc <= -1.0f) {
            s.wheel_acc += 1.0f;
            ++s.wheel_steps;
        }
        s.wheel_steps = std::clamp(s.wheel_steps, -8, 8);
        if (notches != 0 && s.list_button && s.list_wait == 0 && s.tab_frames == 0) {
            // the list under the pointer: the feather's own (within kGap of a member), else the largest other list pane holding the
            // pointer but not the feather's tip (a kind with members at two places at least; not an icon inside a row)
            bool over_own = false;
            for (const Pane& p : f) {
                if (!same_kind(p, *sel) && !same_kind(p, *base_sel)) continue;
                const Pane q = at_ref(p);
                if (std::fabs(px - q.x) <= q.w * 0.5f + kGap && std::fabs(py - q.y) <= q.h * 0.5f + kGap) over_own = true;
            }
            const Pane* other = nullptr;
            if (!over_own)
                for (const Pane& p : f) {
                    if (std::strncmp(p.name, "Cursor", 6) == 0 || p.rw >= 1500 || p.rh >= 900 || !p.contains(px, py) || p.contains(tx, ty)) continue;
                    if (same_kind(p, *sel) || same_kind(p, *base_sel)) continue;
                    if (other && p.w * p.h <= other->w * other->h) continue;
                    int members = 0;
                    float x0 = p.x, x1 = p.x, y0 = p.y, y1 = p.y;
                    for (const Pane& q : f) {
                        if (!same_kind(p, q)) continue;
                        ++members;
                        x0 = std::min(x0, q.x);
                        x1 = std::max(x1, q.x);
                        y0 = std::min(y0, q.y);
                        y1 = std::max(y1, q.y);
                    }
                    if (members >= 2 && (x1 - x0 >= 8.0f || y1 - y0 >= 8.0f)) other = &p;
                }
            if (other) {
                hid::jc2_mouse_other_input();
                hid::jc2_mouse_lift(250);    // in On mode too (keys do not lift it there)
                s.tab_button = s.list_button;
                s.tab_frames = 6;
                s.list_wait = 30;
                s.wheel_acc = 0;
                notches_dropped = true;
                if (s.log) NXLOG_I(kTag, "wheel over another list: \"%s\" (%.0fx%.0f) at %.0f,%.0f, the feather in \"%s\": the mouse lifted, the list switch pressed",
                                   other->name, static_cast<double>(other->rw), static_cast<double>(other->rh), static_cast<double>(other->x),
                                   static_cast<double>(other->y), sel->name);
            }
        }
        if (notches_dropped) s.wheel_steps = 0;
        if (s.wheel_steps != 0 || notches != 0) {
            s.wheel_hold = true;
            s.wheel_u = u;
            s.wheel_v = v;
        } else if (s.wheel_hold && (std::fabs(u - s.wheel_u) > 0.004f || std::fabs(v - s.wheel_v) > 0.004f)) {
            s.wheel_hold = false;
        }
        if (s.wheel_hold) {
            hov = nullptr;
            if (s.wheel_steps != 0 && s.cooldown == 0 && still) {
                const bool up = s.wheel_steps < 0;
                hid::jc2_mouse_inject(0, up ? -s.flick : s.flick);
                s.wheel_steps += up ? 1 : -1;
                s.cooldown = s.gap;
                ++s.wheel_moves;
                if (s.log) NXLOG_I(kTag, "wheel step %s from %s %.0f,%.0f (%llu steps)", up ? "up" : "down", sel->name, static_cast<double>(sel->x),
                                   static_cast<double>(sel->y), static_cast<unsigned long long>(s.wheel_moves));
            }
        }
    }
    // a menu whose selection does not step with the mouse's motion (six flicks moved nothing): left to the game until another entry is
    // pointed at
    if (hov && (std::fabs(hov->x - s.hov_x) >= 1 || std::fabs(hov->y - s.hov_y) >= 1)) s.fruitless = 0;
    if (hov && s.fruitless >= 6) hov = nullptr;
    // why the pointer does or does not move the selection, logged when that changes (a menu that does not follow is told apart this way)
    if (s.log) {
        bool over = false;
        for (const Pane& p : f)
            if (same_kind(p, *sel) && at_ref(p).contains(px, py)) over = true;
        char why[160];
        std::snprintf(why, sizeof why, "over %d live %d command %d minimap %d wheel %d fruitless %d -> %s", over, mapmouse_pointer_live(),
                      command_menu, has("ZoomArea"), s.wheel_hold, s.fruitless, hov ? "follows" : "left alone");
        if (std::strcmp(why, s.last_why) != 0) {
            NXLOG_I(kTag, "pointer on the menu: %s (pointer %.0f,%.0f)", why, static_cast<double>(px), static_cast<double>(py));
            std::strncpy(s.last_why, why, sizeof s.last_why - 1);
        }
    }
    s.pending = hov && !(std::fabs(hov->x - sel->x) < 1 && std::fabs(hov->y - sel->y) < 1);   // a click now would pick the wrong entry
    s.last_cx = cur->x;
    s.last_cy = cur->y;
    if (hov && hov != sel && !(std::fabs(hov->x - sel->x) < 1 && std::fabs(hov->y - sel->y) < 1) && s.cooldown == 0 && still) {
        const float dy = sel->y - hov->y, dx = hov->x - sel->x;      // layout y is up, the mouse's y is down
        if (std::fabs(dy) >= std::fabs(dx))
            hid::jc2_mouse_inject(0, dy > 0 ? s.flick : -s.flick);
        else
            hid::jc2_mouse_inject(dx > 0 ? s.flick : -s.flick, 0);
        s.cooldown = s.gap;
        ++s.flicks;
        const bool same = std::fabs(hov->x - s.hov_x) < 1 && std::fabs(hov->y - s.hov_y) < 1;
        s.fruitless = same && std::fabs(sel->x - s.from_x) < 1 && std::fabs(sel->y - s.from_y) < 1 ? s.fruitless + 1 : 0;
        s.hov_x = hov->x;
        s.hov_y = hov->y;
        s.from_x = sel->x;
        s.from_y = sel->y;
        if (s.fruitless >= 6 && s.log) NXLOG_I(kTag, "the selection does not follow; given up until another entry is pointed at");
        if (s.log) {
            std::string cand;
            for (const Pane& p : f) {
                if (!same_kind(p, *sel)) continue;
                char item[96];
                std::snprintf(item, sizeof item, " %s %.0fx%.0f(%.0fx%.0f)@%.0f,%.0f;", p.name, static_cast<double>(p.w), static_cast<double>(p.h),
                              static_cast<double>(p.rw), static_cast<double>(p.rh), static_cast<double>(p.x), static_cast<double>(p.y));
                cand += item;
            }
            NXLOG_I(kTag, "flick toward %.0f,%.0f from %s %.0f,%.0f (%llu flicks); cursor %.0f,%.0f %.0fx%.0f tip %.0f,%.0f; list:%s",
                    static_cast<double>(hov->x), static_cast<double>(hov->y), sel->name, static_cast<double>(sel->x), static_cast<double>(sel->y),
                    static_cast<unsigned long long>(s.flicks), static_cast<double>(cur->x), static_cast<double>(cur->y), static_cast<double>(cur->w),
                    static_cast<double>(cur->h), static_cast<double>(tx), static_cast<double>(ty), cand.c_str());
        }
    }
    return active;
}

}  // namespace nxrt::games::fefw
