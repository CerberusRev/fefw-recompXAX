// SPDX-License-Identifier: GPL-3.0-or-later
// Fire Emblem: Fortune's Weave: mouse look for the bases' and dungeons' camera ([fefw] mouse_look, on by default).
//
// In its mouse controls the game turns the mouse's motion into a stick of its own and turns the camera with it: a dead band of 0.2 of
// the stick's travel, a power curve (x^1.5) and the stick's top speed, all made for a Joy-Con 2 slid over a table. A PC mouse moved slowly
// does not turn the camera at all (docs/hid_mouse_sw2.md: 3 and 6 units a frame did nothing), and a fast one stops at the stick's speed.
// Here the mouse's raw counts turn the camera's angles directly, at the F1 page's mouse sensitivity ([mouse] yaw / pitch, radians per
// count, and invert_x / invert_y), while the game's own stick from the mouse gets no motion (hid::jc2_mouse_hold_motion, fefw_game.cpp).
// Clicks, the wheel and the switch between the mouse and the pad stay the game's.
//
// The camera's update (main 0xd39xxx; x19 = the camera) eases its turning speeds (+0x08 yaw, +0x0c pitch) toward the stick's and adds them to
//   +0x340          yaw
//   +0x344          pitch, kept within +0x2b4 .. +0x2b8 (and pulled in by +0x2bc / +0x2c0 near the ends)
// then, at 0xd39ca4 (inline site in recomp/games/fefw/main.sites, reached from each of its paths), copies yaw and pitch into the vector
// (+0x3c0) the camera's transform is built from. The hook adds the counts there, so the frame shows them.
//
// [fefw] mouse_look_log = 1 logs the camera's angles and limits, and what the hook added, for the first frames and then every 2 s.
#include <algorithm>
#include <atomic>
#include <cmath>
#include <cstdint>
#include <cstring>

#include "fefw_game.h"
#include "nxrt/config.h"
#include "nxrt/hooks.h"
#include "nxrt/jc2_mouse.h"
#include "nxrt/log.h"
#include "nxrt/memory.h"
#include "play_game.h"
#include "play_types.h"

namespace nxrt::games::fefw {

namespace {

constexpr const char* kTag = "fefw-look";
constexpr uint64_t kCameraSite = 0xd39ca4;   // inline: before the camera copies yaw / pitch into its transform vector (x19 = the camera)
constexpr uint64_t kYaw = 0x340, kPitch = 0x344, kPitchMin = 0x2b4, kPitchMax = 0x2b8;

struct State {
    bool on = false, log = false;
    play::GameHost* host = nullptr;
    std::atomic<bool> active{false};        // fefw_game.cpp: the mouse turns the camera (the game's mouse controls, no pointer asked for)
    std::atomic<uint64_t> calls{0};         // camera updates seen
    uint64_t calls_seen = 0;                // ... at the last frame
    bool degrees = false, units_known = false;
    uint64_t logged = 0, applied = 0;
};

State& st() {
    static State s;
    return s;
}

bool rdf(uint64_t a, float* out) {
    if (!mem::is_mapped(a, 4)) return false;
    std::memcpy(out, reinterpret_cast<const void*>(a), 4);
    return true;
}

void on_camera(::Ctx* c, uint64_t, void*) {
    State& s = st();
    s.calls.fetch_add(1, std::memory_order_relaxed);
    const uint64_t cam = c->x[19];
    float yaw = 0, pitch = 0, pmin = 0, pmax = 0;
    if (!rdf(cam + kYaw, &yaw) || !rdf(cam + kPitch, &pitch) || !rdf(cam + kPitchMin, &pmin) || !rdf(cam + kPitchMax, &pmax)) return;
    if (!s.units_known) {
        // the pitch limits say the unit: a camera's pitch range spans less than a half turn either way, so limits past pi are degrees
        s.degrees = std::max(std::fabs(pmin), std::fabs(pmax)) > 3.2f;
        s.units_known = true;
        NXLOG_I(kTag, "camera %llx: yaw %.4f pitch %.4f, pitch limits %.4f .. %.4f: angles in %s", static_cast<unsigned long long>(cam),
                static_cast<double>(yaw), static_cast<double>(pitch), static_cast<double>(pmin), static_cast<double>(pmax),
                s.degrees ? "degrees" : "radians");
    }
    if (!s.active.load(std::memory_order_relaxed) || !s.host) return;
    float dx = 0, dy = 0;
    hid::jc2_mouse_take_look(&dx, &dy);
    if (dx == 0 && dy == 0) return;
    const play::MouseSettings& ms = s.host->settings().mouse;
    const double k = s.degrees ? 180.0 / play::kPi : 1.0;
    // mouse right turns the view right, mouse up (dy < 0) looks up; which way the game's angles grow is set by kYawSign / kPitchSign
    constexpr double kYawSign = -1.0, kPitchSign = -1.0;
    const double dyaw = kYawSign * dx * ms.yaw_rad * k * (ms.invert_x ? -1.0 : 1.0);
    const double dpitch = kPitchSign * dy * ms.pitch_rad * k * (ms.invert_y ? -1.0 : 1.0);
    const float ny = static_cast<float>(yaw + dyaw);
    const float np = std::clamp(static_cast<float>(pitch + dpitch), std::min(pmin, pmax), std::max(pmin, pmax));
    std::memcpy(reinterpret_cast<void*>(cam + kYaw), &ny, 4);
    std::memcpy(reinterpret_cast<void*>(cam + kPitch), &np, 4);
    ++s.applied;
    if (s.log && (s.logged < 40 || s.applied % 120 == 0)) {
        ++s.logged;
        NXLOG_I(kTag, "counts %.0f,%.0f: yaw %.4f -> %.4f, pitch %.4f -> %.4f (limits %.4f .. %.4f)", static_cast<double>(dx),
                static_cast<double>(dy), static_cast<double>(yaw), static_cast<double>(ny), static_cast<double>(pitch), static_cast<double>(np),
                static_cast<double>(pmin), static_cast<double>(pmax));
    }
}

}  // namespace

void camlook_install(uint64_t base, play::GameHost* host) {
    State& s = st();
    s.on = config_get_bool("fefw", "mouse_look", pc_mouse_style());
    s.log = config_get_bool("fefw", "mouse_look_log", false);
    s.host = host;
    if (!s.on) return;
    hook_add_inline(base + kCameraSite, &on_camera);
    NXLOG_I(kTag, "mouse look for the base and dungeon camera: on (log %d)", s.log ? 1 : 0);
}

// Main thread, once per presented frame, before play mode feeds this frame's mouse (fefw_game.cpp frame_all). `pointing`: the map or a menu
// has the Windows pointer. Returns true while the mouse turns the camera: the caller holds the mouse's motion back from the game.
bool camlook_frame(bool pointing) {
    State& s = st();
    if (!s.on) return false;
    const uint64_t calls = s.calls.load(std::memory_order_relaxed);
    const bool camera_live = calls != s.calls_seen;
    s.calls_seen = calls;
    const MouseInfo mi = mouse_info();
    const bool active = camera_live && mi.valid && mi.mode && hid::jc2_mouse_engaged() && !pointing;
    if (active != s.active.load(std::memory_order_relaxed)) {
        if (s.log) NXLOG_I(kTag, "mouse look %s", active ? "on" : "off");
        s.active.store(active, std::memory_order_relaxed);
    }
    if (!active) {   // counts the camera did not take (no camera this frame, or the mouse elsewhere) never come back as a jump
        float dx = 0, dy = 0;
        hid::jc2_mouse_take_look(&dx, &dy);
    }
    return active;
}

}  // namespace nxrt::games::fefw
