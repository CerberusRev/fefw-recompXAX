// SPDX-License-Identifier: GPL-3.0-or-later
// The Fire Emblem: Fortune's Weave game module (docs/GAME_BOUNDARY.md): what the game-independent base needs to run this title, as one
// nxrt::game::Info. Libraries (games/fefw/CMakeLists.txt), each a superset of the one before:
//   nxrt_game_fefw_data   identity, file names (pure data)        the launcher           nxrt_register_game_fefw_data()
//   nxrt_game_fefw_core   + title facts (needs nxrt)              the tests              nxrt_register_game_fefw_core()
//   nxrt_game_fefw        + play-mode hooks (needs nxrt_gfx)      fefw.exe              nxrt_register_game_fefw()
// Play mode: the 60 fps option and the game clock log (fefw_play.cpp), the button glyphs (fefw_prompts.cpp); no timestep or probes yet. The game exe
// (game-build/fefw/fefw_main.cpp) calls nxrt_register_game_fefw() before nxrt::init().
#pragma once

#include <cstddef>
#include <cstdint>
#include <string>
#include <vector>

#include "nxrt/game.h"

struct Ctx;

void nxrt_register_game_fefw();
void nxrt_register_game_fefw_core();
void nxrt_register_game_fefw_data();

namespace nxrt::play {
class GameHost;
class UiHost;
struct Settings;
}  // namespace nxrt::play
namespace nxrt::gfx {
class Overlay;
}

namespace nxrt::games::fefw {
const game::Info& data_info();     // fefw_data.cpp
const game::Info& core_info();     // fefw_core.cpp
const game::Info& full_info();     // fefw_game.cpp

// fefw_play.cpp
void play_install(uint64_t base, play::GameHost* host, const play::Settings& s);
void play_remove();
// The game's clock against real time over the last few seconds (sampled once a second) and the frame-rate options read at start.
struct ClockInfo {
    bool valid = false;
    double rate = 0;          // 1.000 = the right speed
    int window_s = 0;         // seconds the rate covers
    int target = 0, display = 0;
    float step = 0;           // the last step, frames of 1/59.94 s
    int period_s = 0;         // [fefw] clock_log in force (0 = no log lines)
    bool fps60 = false, fps120 = false, smooth = false;
};
ClockInfo clock_info();
void set_clock_log(int period_s);   // live

// fefw_frame.cpp: per-frame amounts kept at their real speed at 60 and 120 fps ([fefw] frame_fixes, frame_fixes_skip)
void frame_install(uint64_t base);
void frame_step(float step, int target);   // once per frame (the time manager's step, frames of 1/59.94 s; the target frame rate)
void frame_set_enabled(bool on);           // live
struct FrameFixInfo {
    bool installed = false, on = false, quake = false;
    float scale = 1.0f;                    // the frame's share of a 1/30 s step (1 = the game's own values)
    int native = 0;                        // the target the game asked for last (30 gameplay, 60 menus; 0 none seen)
    static constexpr int kGroups = 9;
    uint64_t applied[kGroups] = {};        // values changed, per group (frame_group_name)
    uint64_t quake_held = 0;               // quake blocks held to 30 Hz
};
FrameFixInfo frame_info();
const char* frame_group_name(int g);

// fefw_menu.cpp: the F1 menu (GamePlay::settings_menu)
void settings_menu(play::UiHost& host, gfx::Overlay& overlay);
bool menu_ask_quit();    // open the overlay with the System menu's confirmation

// fefw_sysmenu.cpp: additions to the game's + > System menu
void sysmenu_install(uint64_t base);
void sysmenu_remove();
void sysmenu_frame();

// fefw_res.cpp: [fefw] output / render_ratio / render / shadow_size / quality (the render configs, notes/resolution.md)
void res_install(uint64_t base);

// fefw_detail.cpp: [fefw] reflections / ambient_occlusion / crowd_detail / scenery_detail, the game's graphics settings files edited as
// they load. Install before the game's file system is set up.
void detail_install();
std::string detail_summary();      // "" when nothing is changed
// The render-target pool's allocator was given room past the pool ([fefw] rt_pool_overflow_mb): renders above half of a 2160p output fit.
bool res_rt_pool_extended();
// Shrinks an output size to what the runtime draws. wide ([fefw] ultrawide on) and wider than 16:9: the same shape, within 5120x2160 when
// the render-target pool has enough room past it and raising the window size has not failed, else within 3840x2160. Any other size: each
// side within the game's 3840x2160. Sizes that fit are left as they are.
void res_fit_output(int* w, int* h, bool wide);
// fefw_crowd.cpp: [fefw] npc_distance scales the hub crowd's NPC model limit, display distance and draw budget (1 = the game's own:
// nothing installed). Installed from play_install, removed from play_remove.
void crowd_install(uint64_t base);
void crowd_remove();
// The game's file cache (fefw_filecache.cpp): a "file cache" line every [fefw] file_cache_log seconds, and [fefw] file_cache_mb.
void filecache_install(uint64_t base);
uint64_t filecache_used_bytes();     // 0 before the game's set-up or when the build does not match
uint64_t filecache_budget_bytes();

// fefw_wide.cpp: outputs wider than 16:9 ([fefw] ultrawide; hooks after Kompas9's ultrawide patch). res_install calls wide_install with
// the output it gives the game; nothing is installed unless that output is wider than 16:9.
std::string wide_mode();                             // [fefw] ultrawide: "auto" or "off"
std::string wide_hud_mode();                         // [fefw] ultrawide_hud: "16:9", "21:9" or "wide"
bool wide_aspect(int w, int h);                      // wider than 16:9 (by more than 1 %)
float wide_hud_k(float out_k, const std::string& hud_mode);   // effective HUD width factor (1.0 .. out_k)
void wide_install(uint64_t base, int out_w, int out_h);
void wide_remove();
void wide_output_fitted(int out_w, int out_h);       // the output was shrunk after wide_install, the same shape: what wide_info reports
struct WideInfo {
    bool active = false;
    int out_w = 0, out_h = 0;
    float k = 1.0f;                                  // the output's width over a 16:9 picture's of the same height
    float hud_k = 1.0f;                              // HUD width factor (1.0 = 16:9, up to k)
    const char* hud_mode = "16:9";                   // active [fefw] ultrawide_hud mode
    static constexpr int kCounters = 13;
    uint64_t counts[kCounters] = {};                 // times each hook did its work
    const char* names[kCounters] = {};
};
WideInfo wide_info();
// Exposed for unit tests (test_fefw_wide.cpp): apply a HUD layout rule, run the Layout::Load hook, or run Hub_MiniMap scissor sync on synthetic memory.
bool wide_apply_hud_layout_for_test(const char* layout_name, uint64_t root_pane, float hud_delta);
bool wide_load_hook_for_test(::Ctx* c, uint64_t module_base, float hud_delta);
bool wide_sync_minimap_for_test(uint64_t scissor_pane, float hud_delta);

// fefw_mouse.cpp: the game's own Joy-Con 2 mouse controls, read for the log, the tests and the F1 menu
struct MouseInfo {
    bool valid = false;
    bool mode = false;                 // the game is in its mouse controls
    bool manual = false;               // turned on with SL + SR (the manual switching setting)
    bool allowed = false, enabled = false;
    int32_t dx = 0, dy = 0;            // the game's movement this frame (pointer units)
    int32_t cursor_x = 0, cursor_y = 0;   // the game's pointer, 1920 x 1080
    float cfg[5] = {};                 // +0xc8..+0xd8: seconds to switch on, movement threshold (squared), two motion thresholds, seconds to switch off
    uint64_t frames = 0, frames_mouse = 0, entries = 0, exits = 0;
};
void mouse_install(uint64_t base);
void mouse_frame();                    // main thread, once per frame
void mapmouse_install(uint64_t base);  // fefw_mapmouse.cpp: the mouse on the maps
bool mapmouse_frame();                 // main thread, once per frame: true while the map cursor follows the pointer
bool mapmouse_pointer(float* u, float* v);   // the pointer on the picture (0..1, v down), or the test pointer
bool mapmouse_pointer_live();          // ... and it is where it is now (not captured)
void menumouse_install(uint64_t base); // fefw_menumouse.cpp: menu entries follow the pointer ([fefw] menu_pointer)
bool menumouse_frame(bool map_busy);   // main thread, once per frame: true while a menu has the pointer
bool mapmouse_pending();               // the map cursor is still on its way to the cell under the pointer
bool menumouse_pending();              // the selection is still on its way to the entry under the pointer
// The mouse buttons the map / the menus take for themselves this frame (MouseButton bits; frame_all hands their union to
// hid::jc2_mouse_hold_buttons), and the buttons pressed since last frame (taken once a frame by frame_all, for both).
uint32_t mapmouse_held_buttons();
bool mapmouse_pin();                   // a middle click pins on the world map now (its cursor follows the pointer; [fefw] map_middle_pin)
uint32_t menumouse_held_buttons();
// The pad buttons the map / the menus press for the game this frame (hid::btn bits; frame_all hands their union to
// hid::jc2_mouse_layer_buttons): the world map's pin by middle click, a menu's Back by right click.
uint64_t mapmouse_layer_buttons();
uint64_t menumouse_layer_buttons();
uint32_t mouse_presses();
// [fefw] mouse_style: "pc" (the default) points and clicks with the Windows pointer (map_pointer, menu_pointer, forecast_mouse) and
// turns the base / dungeon camera with the mouse itself (mouse_look); "game" leaves the mouse to the game's own Joy-Con 2 mouse
// controls. Each of those keys set on its own still wins. Read once at start.
bool pc_mouse_style();
// fefw_cursor.cpp: main thread, once per frame: sets the game's arrow as the Windows pointer at the first frame (with mouse_style pc,
// unless [fefw] cursor = system).
void cursor_frame();
// An nn::ui2d pane's centre relative to its origin, along x or y (layout units, y up, before its matrix): its base position byte (+0x5b,
// bits 0-1 horizontal, 2-3 vertical: 0 centre, 1 left / top, 2 right / bottom) puts the origin at a side; the centre is half the size away.
inline float pane_origin_offset(uint64_t pane, float size, bool vertical) {
    const uint8_t base = *reinterpret_cast<const uint8_t*>(pane + 0x5b);
    const int at = vertical ? (base >> 2) & 3 : base & 3;
    if (at == 1) return vertical ? -0.5f * size : 0.5f * size;     // left: the centre is to the right; top: below (y up)
    if (at == 2) return vertical ? 0.5f * size : -0.5f * size;
    return 0.0f;
}
bool menumouse_forecast();             // the combat forecast is up (its mouse controls, [fefw] forecast_mouse)
bool menumouse_dungeon();              // a dungeon's fight screen is up (Back / Forward switch the character)
bool menumouse_journal();              // the Adventurer's Journal is up (Back / Forward turn its tabs)
void uipanes_install(uint64_t base);   // fefw_uipanes.cpp: pane census ([fefw] ui_pane_log)
void uipanes_frame();
void camlook_install(uint64_t base, play::GameHost* host);   // fefw_camlook.cpp: the mouse turns the base camera ([fefw] mouse_look)
bool camlook_frame(bool pointing);     // main thread, once per frame: true while the mouse turns the camera
MouseInfo mouse_info();

// fefw_core.cpp: zstd decompression for game assets (handles both declared content size and streaming frames without one).
constexpr size_t kMaxFontBytes = 64ull << 20;
bool decompress_zst(const std::vector<uint8_t>& comp, std::vector<uint8_t>& out, size_t max_bytes = kMaxFontBytes);

// fefw_prompts.cpp: the button glyphs of the game's text follow the controller in use ([prompts] style; notes/prompts.md)
void prompts_install(play::GameHost* host);
void prompts_remove();
void prompts_frame();      // main thread, once per frame (GamePlay::frame)
}  // namespace nxrt::games::fefw
