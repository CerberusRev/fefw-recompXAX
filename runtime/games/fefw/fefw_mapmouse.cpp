// SPDX-License-Identifier: GPL-3.0-or-later
// Fire Emblem: Fortune's Weave: the map cursor follows the Windows pointer ([fefw] map_pointer, on by default).
//
// The game's own mouse controls (docs/hid_mouse_sw2.md) move the battle and world map cursor by the mouse's motion, like a stick: the
// faster the hand, the farther it goes, small motion falls under a dead band, and the cell under the pointer means nothing. On a PC the
// cell under the pointer is what a player expects. While the map cursor runs and the game is in its mouse controls, this file finds the
// cell under the Windows pointer (the pointer's ray against the terrain's height field) and has the cursor's Tick move it straight to that
// cell: kMotionSite lets the Tick take its movement step and kMoveSite makes the step the way to the cell's centre, so no mouse motion is
// involved (a game without those sites falls back to steering with motion of its own, hid::jc2_mouse_inject). The PC mouse's own motion
// is held back meanwhile (hid::jc2_mouse_hold_motion) and the mouse is not captured, so the Windows pointer stays visible. The game still
// moves the cursor, scrolls its camera and handles the cell change itself; clicks and the wheel are untouched (left click = select, right
// click = back, as the game's mouse controls have them).
// The target is the cell under the pointer when the pointer last moved. The camera follows the cursor once it leaves the middle of the
// screen, so a cell picked near the edge slides away from under a still pointer; chasing it would scroll to the map's end. Instead the
// cursor stops on the cell that was picked, and each further move of the mouse picks the cell under it again (moving the mouse near the
// edge scrolls on). Between moves the game owns the cursor (it puts it on a unit at a turn's start); a cell the cursor cannot reach (it
// is held to a unit's range at times) is given up after a second and a half without progress.
//
// The map cursor is game::map::Cursor::Impl, its Tick is 0x735020 (entry hook in recomp/games/fefw/main.sites; x0 = the cursor):
//   +0x08 / +0x0c   the cursor's cell: (int)((world x + 1280) * 0.2) - 256 and the same for world z (cells of 5 world units)
//   +0x10           an interpolated position (vtable at +0x10, times at +0x18 / +0x1c); +0x40 .. +0x4c the current value while it moves
//   +0xa0 / +0xa4   what is left of the mouse's movement under the 0.2 dead band; +0xb0 / +0xb4 the movement the cursor takes this frame
// When the motion stops the game snaps the cursor to the centre of its cell, (cell + 256) * 5 + 2.5 - 1280.
// The camera: 0xa7f080 turns a world point (x0) into 1920 x 1080 UI units through a view matrix (x1) and a projection (x2), both 4 x 4
// column-major floats; its inline site 0xa7f148 (fefw_wide.cpp's) sees both pointers. The map's markers and gauges call it every frame
// with the map camera, so the pair of the frame is the map's.
//
// The world map (Gmap) has a cursor of its own, a free one that moves over the map and hovers the place it comes near; the battle map's
// Tick never runs there. Its mouse path is 0x1341620 (x19 = the cursor): 0x1342730 turns the mouse's motion into a movement (a 0.2 dead
// band and a soft limit, like a stick), and when that is not zero 0x1342090 scales it ("Gmap_カーソル_速度", the frame's time step and the
// camera's zoom), adds it to the position and holds the position within the map's bounds (centre at +0x3c / +0x40). Then 0x13413c0 makes
// the place nearest the cursor within 10 world units (on the ground plane) the hovered one (+0x60; the places are the list at
// [[0x2209740] + 8] + 0x30 .. + 0x38, each with its point at +0x20 and +0xb0 = 1 when hidden). The position is at +0x150 in the mouse
// controls (+0x50 with the stick). Moved by the mouse's motion, the cursor lags behind the hand and runs past where it should stop.
// (Its speed already follows real time: 0x1342090 scales by the time manager's ([0x22a6130]) step channel at +0xa0, which follows the
// measured step of the frame as +0x44 does, late frames included; [fefw] cursor_real_time is for the battle map's Tick only.)
// Here, while the world map's cursor runs in the game's mouse controls, the point under the Windows pointer (its ray against the ground
// plane at the cursor's height, through the map's camera) is where the cursor goes, when the mouse moves: kGmapGateSite gives the frame a
// tiny movement so 0x1342090 runs, and kGmapMoveSite, right after it has added the movement, puts the position on that point; its bounds
// still apply. A place within [fefw] map_pointer_snap world units of the point (the game's hover reach by default) takes the cursor onto
// it, so it is hovered and centred. The camera follows the cursor as the game has it.
//
// [fefw] map_mouse_log = 1 logs the cursor, the cameras and the steering every 30 frames. [fefw] map_pointer_test = <file> (tests) takes
// the pointer from a file holding "u v" (0..1 on the picture) instead of the Windows pointer.
#include <algorithm>
#include <atomic>
#include <cmath>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <mutex>
#include <string>

#include "fefw_game.h"
#include "nxrt/config.h"
#include "nxrt/hooks.h"
#include "nxrt/input_source.h"
#include "nxrt/jc2_mouse.h"
#include "nxrt/log.h"
#include "nxrt/memory.h"

namespace nxrt::games::fefw {

namespace {

constexpr const char* kTag = "fefw-map";
constexpr uint64_t kCursorTick = 0x735020;          // entry hook: game::map::Cursor::Impl::Tick (x0 = the cursor)
constexpr uint64_t kWorldToScreenSite = 0xa7f148;   // inline in 0xa7f080 (x1 = view, x2 = projection)
// inline in the Tick, where the frame's movement is added to the position (`ldr q0, [sp, #0xa0]`; x19 = the cursor): sp + 0xa0 holds the
// position (x, y, z), sp + 0xc0 the movement in world units, already through the dead band, the curve and the camera's turn. The map's
// bounds and the snap to a cell's centre come after it.
constexpr uint64_t kMoveSite = 0x735a1c;
// inline in the Tick where the stick and mouse paths meet (`fcmp s9, #0.0`): s9 / s8 are the frame's motion on the two axes after the
// dead band and the curve; both zero skips the movement (`str xzr, [x19, #0xb0]`, then on to 0x735b80). While the cursor is steered, a
// motion too small to matter makes the Tick take the movement, which on_move then replaces with the way to the target.
constexpr uint64_t kMotionSite = 0x73587c;
// The world map's cursor (see the top): in its mouse path 0x1341620, right after 0x1342730 has put the frame's movement at sp + 0x10
// (x, y, z, 0; x19 = the cursor); all zero skips 0x1342090
constexpr uint64_t kGmapGateSite = 0x13417e0;
// in 0x1342090, right after the movement is added to the position (`str q0, [x19, x22]`; x22 = 0x150 in the mouse controls, 0x50 with the
// stick); the bounds come after
constexpr uint64_t kGmapMoveSite = 0x134235c;
constexpr uint64_t kGmapSpots = 0x2209740;          // [[this] + 8] + 0x30 .. + 0x38: the places (pointers); a place's point at +0x20

struct Camera {
    uint64_t view_ptr = 0, proj_ptr = 0;
    float view[16] = {}, proj[16] = {};
    uint32_t calls = 0;
};

struct State {
    bool on = false, log = false;
    std::string test_file;
    float gain = 1.5f, vmin = 24.0f, vmax = 400.0f;    // motion per frame: gain * screen distance (UI px), within vmin .. vmax
    float scroll = 60.0f;                             // ... at most this while the camera scrolls ([fefw] map_pointer_scroll)
    float last_t[3] = {};                             // the view matrix's translation last frame
    bool scrolling = false;
    bool pending = false;                             // the cell picked last is not the cursor's yet
    float pu = -1, pv = -1;                           // the pointer last frame
    bool target_on = false;                           // steering to `target`, picked when the pointer last moved
    int target[2] = {};
    int32_t prog_cell[2] = {};                        // the cursor's cell when it last made progress, and frames since
    int stuck = 0;
    int off_frames = 1000;                            // frames in a row the map cursor has not been followed
    std::atomic<uint64_t> cursor{0};
    std::atomic<uint64_t> cursor_ticks{0};
    // the exact move: while steering, the Tick's movement is replaced by the way to the target cell's centre, so the cursor gets there in
    // the frame the mouse's nudge reaches the game instead of crawling at the game's mouse speed ([fefw] map_pointer_exact)
    bool exact = true;
    std::atomic<bool> exact_on{false};
    std::atomic<float> exact_x{0}, exact_z{0};
    std::atomic<uint64_t> exact_moves{0};
    std::atomic<uint64_t> gate_hits{0};     // the Tick reached kMotionSite (the cursor's own); the frame's last count in gate_last
    uint64_t gate_last = 0;
    int gate_idle = 1000;                   // frames in a row it did not
    std::mutex mu;
    Camera cams[8];
    int ncams = 0;
    uint64_t frames = 0, last_ticks = 0, steered = 0, arrived = 0;
    bool was_steering = false, wide_warned = false;
    uint64_t base = 0;                      // the game's image, for the terrain's heights (terrain_heights)
    bool terrain_warned = false;
    // the world map's cursor: seen at kGmapGateSite (gm_hits counts the frames' visits), placed at kGmapMoveSite while gm_exact_on
    std::atomic<uint64_t> gm_cursor{0};
    std::atomic<uint64_t> gm_hits{0};
    std::atomic<bool> gm_exact_on{false};
    std::atomic<float> gm_x{0}, gm_z{0};
    std::atomic<uint64_t> gm_moves{0};
    uint64_t gm_last = 0;
    int gm_idle = 1000;                     // frames in a row the world map's cursor did not run
    float snap = 10.0f;                     // [fefw] map_pointer_snap: a place this near the point under the pointer takes the cursor
    bool gm_target_on = false;
    float gm_target[2] = {};
    int gm_tries = 0;                       // frames the target has been set without the cursor reaching it
    float gm_pu = -1, gm_pv = -1;
    int gm_off = 1000;                      // frames in a row it has not been steered
    bool gm_was = false;
    uint64_t gm_placed = 0;
    // the world map's pin by a middle click (the wheel pressed; [fefw] map_middle_pin, map_pin_button): the pad button pressed for it, the
    // frames it is still held, and the mouse buttons kept from the game this frame (the middle one while the world map's cursor follows the pointer)
    bool pin_on = false;
    uint64_t pin_button = 0;
    int pin_frames = 0;
    uint32_t held = 0;
    uint64_t pins = 0;
};

State& st() {
    static State s;
    return s;
}

int on_cursor_tick(::Ctx* c, uint64_t, void*) {
    State& s = st();
    s.cursor.store(c->x[0], std::memory_order_relaxed);
    s.cursor_ticks.fetch_add(1, std::memory_order_relaxed);
    return 0;
}

void on_move(::Ctx* c, uint64_t, void*) {
    State& s = st();
    if (!s.exact_on.load(std::memory_order_relaxed) || c->x[19] != s.cursor.load(std::memory_order_relaxed)) return;
    const uint64_t sp = c->x[31];
    if (!mem::is_mapped(sp + 0xa0, 0x30)) return;
    float pos[4], mv[4];
    std::memcpy(pos, reinterpret_cast<const void*>(sp + 0xa0), sizeof pos);
    std::memcpy(mv, reinterpret_cast<const void*>(sp + 0xc0), sizeof mv);
    mv[0] = s.exact_x.load(std::memory_order_relaxed) - pos[0];
    mv[2] = s.exact_z.load(std::memory_order_relaxed) - pos[2];
    std::memcpy(reinterpret_cast<void*>(sp + 0xc0), mv, sizeof mv);
    s.exact_moves.fetch_add(1, std::memory_order_relaxed);
}

void on_motion(::Ctx* c, uint64_t, void*) {
    State& s = st();
    if (c->x[19] != s.cursor.load(std::memory_order_relaxed)) return;
    s.gate_hits.fetch_add(1, std::memory_order_relaxed);
    if (!s.exact_on.load(std::memory_order_relaxed)) return;
    if (c->v[9].f[0] == 0.0f && c->v[8].f[0] == 0.0f) c->v[9].f[0] = 1e-3f;
}

void on_gmap_gate(::Ctx* c, uint64_t, void*) {
    State& s = st();
    s.gm_cursor.store(c->x[19], std::memory_order_relaxed);
    s.gm_hits.fetch_add(1, std::memory_order_relaxed);
    if (!s.gm_exact_on.load(std::memory_order_relaxed)) return;
    const uint64_t at = c->x[31] + 0x10;
    if (!mem::is_mapped(at, 16)) return;
    float mv[4];
    std::memcpy(mv, reinterpret_cast<const void*>(at), sizeof mv);
    if (mv[0] == 0.0f && mv[1] == 0.0f && mv[2] == 0.0f) {
        mv[0] = 1e-4f;      // any movement makes 0x1342090 run; on_gmap_move then puts the position on the target
        std::memcpy(reinterpret_cast<void*>(at), mv, sizeof mv);
    }
}

void on_gmap_move(::Ctx* c, uint64_t, void*) {
    State& s = st();
    if (!s.gm_exact_on.load(std::memory_order_relaxed) || c->x[19] != s.gm_cursor.load(std::memory_order_relaxed)) return;
    const uint64_t off = c->x[22];
    if (off != 0x150 && off != 0x50) return;
    const uint64_t at = c->x[19] + off;
    if (!mem::is_mapped(at, 16)) return;
    float pos[4];
    std::memcpy(pos, reinterpret_cast<const void*>(at), sizeof pos);
    pos[0] = s.gm_x.load(std::memory_order_relaxed);
    pos[2] = s.gm_z.load(std::memory_order_relaxed);
    std::memcpy(reinterpret_cast<void*>(at), pos, sizeof pos);
    s.gm_moves.fetch_add(1, std::memory_order_relaxed);
}

void on_world_to_screen(::Ctx* c, uint64_t, void*) {
    State& s = st();
    const uint64_t v = c->x[1], p = c->x[2];
    if (!mem::is_mapped(v, 64) || !mem::is_mapped(p, 64)) return;
    std::lock_guard<std::mutex> lk(s.mu);
    for (int i = 0; i < s.ncams; ++i) {
        if (s.cams[i].view_ptr == v && s.cams[i].proj_ptr == p) {
            ++s.cams[i].calls;
            return;
        }
    }
    if (s.ncams >= 8) return;
    Camera& k = s.cams[s.ncams++];
    k.view_ptr = v;
    k.proj_ptr = p;
    std::memcpy(k.view, reinterpret_cast<const void*>(v), 64);
    std::memcpy(k.proj, reinterpret_cast<const void*>(p), 64);
    k.calls = 1;
}

// 0xa7f080's arithmetic: false when the point is behind the camera.
bool project(const Camera& k, const float w[3], float* sx, float* sy) {
    const float* V = k.view;
    const float* P = k.proj;
    const float vx = V[0] * w[0] + V[4] * w[1] + V[8] * w[2] + V[12];
    const float vy = V[1] * w[0] + V[5] * w[1] + V[9] * w[2] + V[13];
    const float vz = V[2] * w[0] + V[6] * w[1] + V[10] * w[2] + V[14];
    if (!(vz < 0.0f)) return false;
    const float cw = P[3] * vx + P[7] * vy + P[11] * vz + P[15];
    if (cw == 0.0f) return false;
    const float cx = P[0] * vx + P[4] * vy + P[8] * vz + P[12];
    const float cy = P[1] * vx + P[5] * vy + P[9] * vz + P[13];
    *sx = cx / cw * 960.0f + 960.0f;
    *sy = -(cy / cw) * 540.0f + 540.0f;
    return true;
}

bool invert4(const double* m, double* inv) {
    inv[0] = m[5] * m[10] * m[15] - m[5] * m[11] * m[14] - m[9] * m[6] * m[15] + m[9] * m[7] * m[14] + m[13] * m[6] * m[11] - m[13] * m[7] * m[10];
    inv[4] = -m[4] * m[10] * m[15] + m[4] * m[11] * m[14] + m[8] * m[6] * m[15] - m[8] * m[7] * m[14] - m[12] * m[6] * m[11] + m[12] * m[7] * m[10];
    inv[8] = m[4] * m[9] * m[15] - m[4] * m[11] * m[13] - m[8] * m[5] * m[15] + m[8] * m[7] * m[13] + m[12] * m[5] * m[11] - m[12] * m[7] * m[9];
    inv[12] = -m[4] * m[9] * m[14] + m[4] * m[10] * m[13] + m[8] * m[5] * m[14] - m[8] * m[6] * m[13] - m[12] * m[5] * m[10] + m[12] * m[6] * m[9];
    inv[1] = -m[1] * m[10] * m[15] + m[1] * m[11] * m[14] + m[9] * m[2] * m[15] - m[9] * m[3] * m[14] - m[13] * m[2] * m[11] + m[13] * m[3] * m[10];
    inv[5] = m[0] * m[10] * m[15] - m[0] * m[11] * m[14] - m[8] * m[2] * m[15] + m[8] * m[3] * m[14] + m[12] * m[2] * m[11] - m[12] * m[3] * m[10];
    inv[9] = -m[0] * m[9] * m[15] + m[0] * m[11] * m[13] + m[8] * m[1] * m[15] - m[8] * m[3] * m[13] - m[12] * m[1] * m[11] + m[12] * m[3] * m[9];
    inv[13] = m[0] * m[9] * m[14] - m[0] * m[10] * m[13] - m[8] * m[1] * m[14] + m[8] * m[2] * m[13] + m[12] * m[1] * m[10] - m[12] * m[2] * m[9];
    inv[2] = m[1] * m[6] * m[15] - m[1] * m[7] * m[14] - m[5] * m[2] * m[15] + m[5] * m[3] * m[14] + m[13] * m[2] * m[7] - m[13] * m[3] * m[6];
    inv[6] = -m[0] * m[6] * m[15] + m[0] * m[7] * m[14] + m[4] * m[2] * m[15] - m[4] * m[3] * m[14] - m[12] * m[2] * m[7] + m[12] * m[3] * m[6];
    inv[10] = m[0] * m[5] * m[15] - m[0] * m[7] * m[13] - m[4] * m[1] * m[15] + m[4] * m[3] * m[13] + m[12] * m[1] * m[7] - m[12] * m[3] * m[5];
    inv[14] = -m[0] * m[5] * m[14] + m[0] * m[6] * m[13] + m[4] * m[1] * m[14] - m[4] * m[2] * m[13] - m[12] * m[1] * m[6] + m[12] * m[2] * m[5];
    inv[3] = -m[1] * m[6] * m[11] + m[1] * m[7] * m[10] + m[5] * m[2] * m[11] - m[5] * m[3] * m[10] - m[9] * m[2] * m[7] + m[9] * m[3] * m[6];
    inv[7] = m[0] * m[6] * m[11] - m[0] * m[7] * m[10] - m[4] * m[2] * m[11] + m[4] * m[3] * m[10] + m[8] * m[2] * m[7] - m[8] * m[3] * m[6];
    inv[11] = -m[0] * m[5] * m[11] + m[0] * m[7] * m[9] + m[4] * m[1] * m[11] - m[4] * m[3] * m[9] - m[8] * m[1] * m[7] + m[8] * m[3] * m[5];
    inv[15] = m[0] * m[5] * m[10] - m[0] * m[6] * m[9] - m[4] * m[1] * m[10] + m[4] * m[2] * m[9] + m[8] * m[1] * m[6] - m[8] * m[2] * m[5];
    const double det = m[0] * inv[0] + m[1] * inv[4] + m[2] * inv[8] + m[3] * inv[12];
    if (std::fabs(det) < 1e-18) return false;
    for (int i = 0; i < 16; ++i) inv[i] /= det;
    return true;
}

// The world ray under the UI point (1920 x 1080 units, y down), as two world points on it, the nearer first. 0xa7f080 reads only the
// projection's x, y and w rows (its depth row may be anything), so the ray is built in view space: at two depths in front of the camera, the
// view-space x, y whose projection lands on the point solve two linear equations; the inverse view matrix takes them to the world.
bool unproject_ray(const Camera& k, float sx, float sy, double pts[2][3]) {
    // the view matrix is affine and its last row is not stored (0xa7f080 never reads it; the game leaves zeros there)
    double view[16], vinv[16];
    for (int i = 0; i < 16; ++i) view[i] = k.view[i];
    view[3] = view[7] = view[11] = 0.0;
    view[15] = 1.0;
    if (!invert4(view, vinv)) return false;
    const float* P = k.proj;
    const double nx = (sx - 960.0) / 960.0, ny = -(sy - 540.0) / 540.0;
    // row r of P against (vx, vy, vz, 1): P[r], P[4 + r], P[8 + r], P[12 + r]; the point's equations are (row0 - nx row3) . v = 0 and
    // (row1 - ny row3) . v = 0
    const double a1 = P[0] - nx * P[3], b1 = P[4] - nx * P[7], c1 = P[8] - nx * P[11], d1 = P[12] - nx * P[15];
    const double a2 = P[1] - ny * P[3], b2 = P[5] - ny * P[7], c2 = P[9] - ny * P[11], d2 = P[13] - ny * P[15];
    const double det = a1 * b2 - a2 * b1;
    if (std::fabs(det) < 1e-12) return false;
    const double depth[2] = {-10.0, -100.0};    // view space looks down -z
    for (int i = 0; i < 2; ++i) {
        const double vz = depth[i];
        const double e1 = -(c1 * vz + d1), e2 = -(c2 * vz + d2);
        const double vx = (e1 * b2 - e2 * b1) / det, vy = (a1 * e2 - a2 * e1) / det;
        const double c[4] = {vx, vy, vz, 1.0};
        double o[4];
        for (int r = 0; r < 4; ++r) o[r] = vinv[r] * c[0] + vinv[4 + r] * c[1] + vinv[8 + r] * c[2] + vinv[12 + r] * c[3];
        if (o[3] == 0) return false;
        for (int r = 0; r < 3; ++r) pts[i][r] = o[r] / o[3];
    }
    return true;
}

// The ray's point on the horizontal plane y = plane_y.
bool ray_to_plane(const double pts[2][3], float plane_y, float* wx, float* wz) {
    const double dy = pts[1][1] - pts[0][1];
    if (std::fabs(dy) < 1e-9) return false;
    const double t = (plane_y - pts[0][1]) / dy;
    *wx = static_cast<float>(pts[0][0] + t * (pts[1][0] - pts[0][0]));
    *wz = static_cast<float>(pts[0][2] + t * (pts[1][2] - pts[0][2]));
    return true;
}

int cell_of(float w) { return static_cast<int>(std::floor((w + 1280.0f) * 0.2f)) - 256; }
float centre_of(int cell) { return static_cast<float>(cell + 256) * 5.0f + 2.5f - 1280.0f; }

// The terrain's height. The map's ground is a height field of 32 x 32 cells, one 0x14-byte record per cell (index z * 32 + x, cells 0 ..
// 31 from world 0 on): the heights at its corners (x, z) = (0, 0), (5, 0), (5, 5), (0, 5) and at its centre. The game's lookup is 0x7c8eb0
// (x0 = the records, s0 / s1 = world x / z; 0x750a40, a cell's ground point, calls it); the records are at [[0x220a328] + 0xf010].
// A point's height comes from the triangle of its cell it lies in (between two corners and the centre): a bilinear patch through the two
// corners and the centre, as 0x7c8eb0 computes it.
constexpr uint64_t kTerrainOwner = 0x220a328;
constexpr uint64_t kTerrainHeights = 0xf010;
constexpr int kTerrainCells = 32;
constexpr size_t kTerrainBytes = kTerrainCells * kTerrainCells * 0x14;

uint64_t terrain_heights(uint64_t base) {
    const uint64_t owner_at = base + kTerrainOwner;
    if (!mem::is_mapped(owner_at, 8)) return 0;
    uint64_t owner = 0;
    std::memcpy(&owner, reinterpret_cast<const void*>(owner_at), 8);
    if (!owner || !mem::is_mapped(owner + kTerrainHeights, 8)) return 0;
    uint64_t h = 0;
    std::memcpy(&h, reinterpret_cast<const void*>(owner + kTerrainHeights), 8);
    return h && mem::is_mapped(h, kTerrainBytes) ? h : 0;
}

float terrain_height(uint64_t heights, float x, float z) {
    auto cell = [](float w) {
        const int c = static_cast<int>((w + 1280.0f) * 0.2f);   // fcvtzs: toward zero, as the game
        return c >= 0x11f ? 0x1f : c < 0x100 ? 0 : c - 0x100;
    };
    const int cx = cell(x), cz = cell(z);
    float r[5];
    std::memcpy(r, reinterpret_cast<const void*>(heights + static_cast<uint64_t>(cx + cz * kTerrainCells) * 0x14), sizeof r);
    const float lx = std::clamp(x - static_cast<float>(cx) * 5.0f, 0.0f, 5.0f);
    const float lz = std::clamp(z - static_cast<float>(cz) * 5.0f, 0.0f, 5.0f);
    const float c0 = r[0], c1 = r[1], c2 = r[2], c3 = r[3], m = r[4];
    // the patch's corners at (0, 0), (5, 0), (0, 5), (5, 5)
    float a, b, c, d;
    const bool far = lx + lz > 5.0f;
    if (lz < lx) {
        if (!far) { a = c0; b = c1; c = 2 * m - c1; d = 2 * m - c0; }      // the triangle on the z = 0 side
        else { a = 2 * m - c2; b = c1; c = 2 * m - c1; d = c2; }          // x = 5
    } else {
        if (!far) { a = c0; b = 2 * m - c3; c = c3; d = 2 * m - c0; }     // x = 0
        else { a = 2 * m - c2; b = 2 * m - c3; c = c3; d = c2; }          // z = 5
    }
    const float top = a + lx * (b - a) / 5.0f, bottom = c + lx * (d - c) / 5.0f;
    return top + lz * (bottom - top) / 5.0f;
}

// Where the pointer's ray first meets the terrain: walked from above the highest ground down to below the lowest, in steps of a fifth of a
// cell, then narrowed down between the last step above the ground and the first below it.
bool ray_to_terrain(const double p[2][3], uint64_t heights, float* wx, float* wz, float* wy) {
    float lo = 1e30f, hi = -1e30f;
    for (int i = 0; i < kTerrainCells * kTerrainCells * 5; ++i) {
        float h;
        std::memcpy(&h, reinterpret_cast<const void*>(heights + static_cast<uint64_t>(i) * 4), 4);
        if (!std::isfinite(h)) continue;
        lo = std::min(lo, h);
        hi = std::max(hi, h);
    }
    if (lo > hi) return false;
    const double dy = p[1][1] - p[0][1];
    if (std::fabs(dy) < 1e-9) return false;
    auto at = [&](double y, double* o) {
        const double t = (y - p[0][1]) / dy;
        for (int r = 0; r < 3; ++r) o[r] = p[0][r] + t * (p[1][r] - p[0][r]);
    };
    double from[3], to[3];
    at(hi + 0.5, from);
    at(lo - 0.5, to);
    const double run = std::hypot(to[0] - from[0], to[2] - from[2]);
    const int steps = std::clamp(static_cast<int>(run / 1.0) + 1, 1, 4096);
    auto below = [&](double s, double* o) {
        for (int r = 0; r < 3; ++r) o[r] = from[r] + s * (to[r] - from[r]);
        return o[1] <= terrain_height(heights, static_cast<float>(o[0]), static_cast<float>(o[2]));
    };
    double o[3];
    double s_above = 0, s_below = 1;
    bool found = false;
    for (int i = 1; i <= steps; ++i) {
        const double s = static_cast<double>(i) / steps;
        if (below(s, o)) { s_below = s; found = true; break; }
        s_above = s;
    }
    if (!found) return false;
    for (int i = 0; i < 20; ++i) {
        const double s = (s_above + s_below) * 0.5;
        (below(s, o) ? s_below : s_above) = s;
    }
    below(s_below, o);
    *wx = static_cast<float>(o[0]);
    *wy = static_cast<float>(o[1]);
    *wz = static_cast<float>(o[2]);
    return true;
}

// The world map's place nearest (x, z) on the ground plane within `reach`, as 0x13413c0 measures it: false when none.
bool gmap_nearest_spot(uint64_t base, float x, float z, float reach, float* sx, float* sz) {
    const uint64_t at = base + kGmapSpots;
    if (!mem::is_mapped(at, 8)) return false;
    uint64_t owner = 0, mgr = 0;
    std::memcpy(&owner, reinterpret_cast<const void*>(at), 8);
    if (!owner || !mem::is_mapped(owner + 8, 8)) return false;
    std::memcpy(&mgr, reinterpret_cast<const void*>(owner + 8), 8);
    if (!mgr || !mem::is_mapped(mgr + 0x30, 16)) return false;
    uint64_t lo = 0, hi = 0;
    std::memcpy(&lo, reinterpret_cast<const void*>(mgr + 0x30), 8);
    std::memcpy(&hi, reinterpret_cast<const void*>(mgr + 0x38), 8);
    if (hi < lo || hi - lo > 8 * 1024 || !mem::is_mapped(lo, static_cast<size_t>(hi - lo))) return false;
    float best = reach;
    bool found = false;
    for (uint64_t e = lo; e < hi; e += 8) {
        uint64_t spot = 0;
        std::memcpy(&spot, reinterpret_cast<const void*>(e), 8);
        if (!spot || !mem::is_mapped(spot, 0xb1)) continue;
        if (*reinterpret_cast<const uint8_t*>(spot + 0xb0) == 1) continue;     // hidden
        float p[4];
        std::memcpy(p, reinterpret_cast<const void*>(spot + 0x20), sizeof p);
        // 0x13413c0 measures from (x, 0, z) to the place's point
        const float d = std::sqrt((p[0] - x) * (p[0] - x) + p[1] * p[1] + (p[2] - z) * (p[2] - z));
        if (std::isfinite(d) && d < best) {
            best = d;
            *sx = p[0];
            *sz = p[2];
            found = true;
        }
    }
    return found;
}

bool test_pointer(const std::string& file, float* u, float* v) {
    if (file.empty()) return false;
    FILE* f = std::fopen(file.c_str(), "rb");
    if (!f) return false;
    const bool ok = std::fscanf(f, "%f %f", u, v) == 2;
    std::fclose(f);
    return ok;
}

}  // namespace

void mapmouse_install(uint64_t base) {
    State& s = st();
    s.on = config_get_bool("fefw", "map_pointer", pc_mouse_style());
    s.log = config_get_bool("fefw", "map_mouse_log", false);
    s.test_file = config_get_str("fefw", "map_pointer_test", "");
    s.scroll = static_cast<float>(std::clamp(config_get_double("fefw", "map_pointer_scroll", 60.0), 8.0, 400.0));
    s.exact = config_get_bool("fefw", "map_pointer_exact", true);
    s.snap = static_cast<float>(std::clamp(config_get_double("fefw", "map_pointer_snap", 10.0), 0.0, 100.0));
    s.pin_on = s.on && config_get_bool("fefw", "map_middle_pin", true);
    const std::string pin = config_get_str("fefw", "map_pin_button", "lstick");
    s.pin_button = hid::btn(pin == "rstick" ? hid::kBtnStickR : hid::kBtnStickL);
    if (pin != "lstick" && pin != "rstick") NXLOG_W(kTag, "[fefw] map_pin_button = %s: not lstick or rstick; using lstick", pin.c_str());
    if (!s.on && !s.log) return;
    s.base = base;
    hook_add_entry(base + kCursorTick, &on_cursor_tick);
    hook_add_inline(base + kWorldToScreenSite, &on_world_to_screen);
    if (s.exact) {
        hook_add_inline(base + kMoveSite, &on_move);
        hook_add_inline(base + kMotionSite, &on_motion);
    }
    hook_add_inline(base + kGmapGateSite, &on_gmap_gate);
    hook_add_inline(base + kGmapMoveSite, &on_gmap_move);
    NXLOG_I(kTag, "map cursor follows the pointer: %s (log %d%s%s)", s.on ? "on" : "off", s.log ? 1 : 0, s.test_file.empty() ? "" : ", test pointer from ",
            s.test_file.c_str());
}

// The pointer on the picture (0..1, v down): the test file's when [fefw] map_pointer_test names one, else the Windows pointer as play mode
// last saw it over the picture.
bool mapmouse_pending() { return st().pending; }
uint32_t mapmouse_held_buttons() { return st().held; }
uint64_t mapmouse_layer_buttons() { return st().pin_frames > 0 ? st().pin_button : 0; }
bool mapmouse_pin() { return (st().held & (1u << 2)) != 0; }

bool mapmouse_pointer(float* u, float* v) {
    const State& s = st();
    return test_pointer(s.test_file, u, v) || hid::jc2_mouse_host_pointer(u, v);
}

// The pointer is where it is now: the test pointer, or the Windows pointer over the picture and not captured.
bool mapmouse_pointer_live() {
    const State& s = st();
    return !s.test_file.empty() || hid::jc2_mouse_pointer_free();
}

namespace {

// The world map's cursor, once per frame: 0 while it does not run, else 1 + whether it follows the pointer this frame. The map's camera is
// the one the frame used most (the places' markers, 0xa7f080).
int gmap_frame(State& s, const Camera* cams, int n, const MouseInfo& mi, const WideInfo& wi) {
    const uint64_t hits = s.gm_hits.load(std::memory_order_relaxed);
    if (hits != s.gm_last) s.gm_idle = 0;
    else if (s.gm_idle < 1000) ++s.gm_idle;
    s.gm_last = hits;
    const uint64_t cur = s.gm_cursor.load(std::memory_order_relaxed);
    if (s.gm_idle > 2 || !mem::is_mapped(cur, 0x160)) {
        s.gm_exact_on.store(false, std::memory_order_relaxed);
        s.gm_target_on = false;
        if (s.gm_was && s.log) NXLOG_I(kTag, "world map pointer off (its cursor stopped)");
        s.gm_was = false;
        if (s.gm_off < 1000) ++s.gm_off;
        return 0;
    }
    int best = -1;
    for (int i = 0; i < n; ++i)
        if (best < 0 || cams[i].calls > cams[best].calls) best = i;
    bool steering = s.on && mi.valid && mi.mode && best >= 0 && !wi.active;
    float u = 0, v = 0;
    const bool have_pointer = steering && mapmouse_pointer(&u, &v);
    steering = steering && have_pointer && u >= 0 && u <= 1 && v >= 0 && v <= 1;
    if (steering != s.gm_was) {
        if (s.log) NXLOG_I(kTag, "world map pointer %s", steering ? "on: the world map's cursor goes to the point under the Windows pointer" : "off");
        s.gm_was = steering;
    }
    // The pin (a place marked on the map, "Pin ON/OFF"): the game's mouse controls have it on the left Joy-Con's stick click (its mouse
    // guide's world map page: L_LStickPush), out of a PC mouse's reach. While the world map's cursor follows the pointer, a middle click
    // (the wheel pressed) presses that button for a few frames instead, and the middle button is kept from the game meanwhile. The right
    // click stays the game's own.
    if (s.pin_on && steering) {
        s.held |= 1u << 2;
        if ((mouse_presses() & (1u << 2)) && s.pin_frames == 0) {
            s.pin_frames = 6;      // pressed while frames are left (mapmouse_layer_buttons; frame_all hands it to hid)
            ++s.pins;
            if (s.log) NXLOG_I(kTag, "world map: middle click pins (%llu so far)", static_cast<unsigned long long>(s.pins));
        }
    }
    float pos[4];
    std::memcpy(pos, reinterpret_cast<const void*>(cur + 0x150), sizeof pos);
    // a new target when the pointer moves (not when the map comes back under a still pointer: the game may have put the cursor elsewhere)
    const bool back = steering && s.gm_off > 10;
    const bool moved = steering && !back && mapmouse_pointer_live() && (std::fabs(u - s.gm_pu) > 1e-4f || std::fabs(v - s.gm_pv) > 1e-4f);
    if (steering) {
        s.gm_pu = u;
        s.gm_pv = v;
        s.gm_off = 0;
    } else {
        s.gm_target_on = false;
        if (s.gm_off < 1000) ++s.gm_off;
    }
    const Camera* cam = best >= 0 ? &cams[best] : nullptr;
    float wx = 0, wz = 0;
    bool snapped = false;
    if (moved && cam) {
        double ray[2][3];
        if (unproject_ray(*cam, u * 1920.0f, v * 1080.0f, ray) && ray_to_plane(ray, pos[1], &wx, &wz)) {
            float sx = 0, sz = 0;
            if (s.snap > 0 && gmap_nearest_spot(s.base, wx, wz, s.snap, &sx, &sz)) {
                wx = sx;
                wz = sz;
                snapped = true;
            }
            const bool changed = !s.gm_target_on || std::fabs(wx - s.gm_target[0]) > 1e-3f || std::fabs(wz - s.gm_target[1]) > 1e-3f;
            s.gm_target[0] = wx;
            s.gm_target[1] = wz;
            if (changed) s.gm_tries = 0;
            s.gm_target_on = true;
        }
    }
    if (s.gm_target_on) {
        const bool there = std::fabs(pos[0] - s.gm_target[0]) < 0.01f && std::fabs(pos[2] - s.gm_target[1]) < 0.01f;
        // placed in one frame; a point beyond the map's bounds is never reached (the bounds hold the cursor back): given up
        if (there || ++s.gm_tries > 10) {
            s.gm_target_on = false;
            if (there) ++s.gm_placed;
        }
    }
    if (steering && s.gm_target_on) {
        s.gm_x.store(s.gm_target[0], std::memory_order_relaxed);
        s.gm_z.store(s.gm_target[1], std::memory_order_relaxed);
        s.gm_exact_on.store(true, std::memory_order_relaxed);
    } else {
        s.gm_exact_on.store(false, std::memory_order_relaxed);
    }
    s.pending = steering && s.gm_target_on;
    if (steering && cam) {
        float csx = 0, csy = 0;
        if (project(*cam, pos, &csx, &csy)) hid::jc2_mouse_set_return_point(std::clamp(csx / 1920.0f, 0.0f, 1.0f), std::clamp(csy / 1080.0f, 0.0f, 1.0f));
    }
    if (s.log && moved)
        NXLOG_I(kTag, "world map: pointer moved to %.3f,%.3f -> %.2f,%.2f%s (cursor at %.2f,%.2f,%.2f)", static_cast<double>(u), static_cast<double>(v),
                static_cast<double>(wx), static_cast<double>(wz), snapped ? " (a place)" : "", static_cast<double>(pos[0]), static_cast<double>(pos[1]),
                static_cast<double>(pos[2]));
    if (s.log && s.frames % 30 == 0) {
        uint64_t hovered = 0;
        std::memcpy(&hovered, reinterpret_cast<const void*>(cur + 0x60), 8);
        float px = 0, py = 0;
        if (cam) project(*cam, pos, &px, &py);
        NXLOG_I(kTag, "world map cursor %llx pos %.2f %.2f %.2f (screen %.0f,%.0f) bounds centre %.2f,%.2f; hovered %llx; pointer %s %.3f,%.3f; "
                "target %s %.2f,%.2f; camera %d of %d; placed %llu, moves %llu", static_cast<unsigned long long>(cur), static_cast<double>(pos[0]),
                static_cast<double>(pos[1]), static_cast<double>(pos[2]), static_cast<double>(px), static_cast<double>(py),
                static_cast<double>(*reinterpret_cast<const float*>(cur + 0x3c)), static_cast<double>(*reinterpret_cast<const float*>(cur + 0x40)),
                static_cast<unsigned long long>(hovered), have_pointer ? "at" : "none", static_cast<double>(u), static_cast<double>(v),
                s.gm_target_on ? "on" : "off", static_cast<double>(s.gm_target[0]), static_cast<double>(s.gm_target[1]), best, n,
                static_cast<unsigned long long>(s.gm_placed), static_cast<unsigned long long>(s.gm_moves.load(std::memory_order_relaxed)));
        for (int i = 0; i < n; ++i) {
            float qx = 0, qy = 0;
            project(cams[i], pos, &qx, &qy);
            NXLOG_I(kTag, "world map camera %d (calls %u): cursor at %.1f,%.1f", i, cams[i].calls, static_cast<double>(qx), static_cast<double>(qy));
        }
    }
    return 1 + (steering ? 1 : 0);
}

}  // namespace

// Main thread, once per presented frame (mouse_frame), between the game's frames. Returns true while the map cursor follows the pointer
// (the caller keeps the mouse uncaptured and holds the PC mouse's motion back).
bool mapmouse_frame() {
    State& s = st();
    if (!s.on && !s.log) return false;
    ++s.frames;
    s.pending = false;
    // the pin's button press (gmap_frame) ends after its frames, whatever the screen is by then
    if (s.pin_frames > 0) --s.pin_frames;
    s.held = 0;
    const uint64_t ticks = s.cursor_ticks.load(std::memory_order_relaxed);
    const bool cursor_live = ticks != s.last_ticks;
    s.last_ticks = ticks;
    Camera cams[8];
    int n = 0;
    {
        std::lock_guard<std::mutex> lk(s.mu);
        n = s.ncams;
        std::copy(s.cams, s.cams + n, cams);
        s.ncams = 0;
    }
    const uint64_t cur = s.cursor.load(std::memory_order_relaxed);
    const MouseInfo mi = mouse_info();
    const WideInfo wi = wide_info();
    // the world map: its own cursor (the battle map's Tick does not run there); while it runs the menus leave the pointer alone too (its
    // places and a clock widget's "Cursor" pane look like a menu to fefw_menumouse.cpp)
    if (const int gm = gmap_frame(s, cams, n, mi, wi)) {
        s.exact_on.store(false, std::memory_order_relaxed);
        s.target_on = false;
        return gm == 2 || (s.on && mi.valid && mi.mode && !wi.active);
    }
    bool steering = s.on && cursor_live && mi.valid && mi.mode && n > 0 && mem::is_mapped(cur, 0xc0);
    if (steering && wi.active) {
        if (!s.wide_warned) NXLOG_W(kTag, "map pointer: not with an output wider than 16:9 yet; the map cursor keeps the game's mouse controls");
        s.wide_warned = true;
        steering = false;
    }
    float u = 0, v = 0;
    const bool have_pointer = steering && mapmouse_pointer(&u, &v);
    steering = steering && have_pointer && u >= 0 && u <= 1 && v >= 0 && v <= 1;
    // the combat forecast (fefw_menumouse.cpp): the game moves the cursor between the units in reach itself, so it is left alone
    if (steering && menumouse_forecast()) steering = false;
    if (steering != s.was_steering) {
        if (s.log) NXLOG_I(kTag, "map pointer %s", steering ? "on: the map cursor follows the Windows pointer" : "off");
        s.was_steering = steering;
    }
    // a new target when the pointer moves (not when the world moves under a still pointer, nor when the map comes back under it: the
    // game puts the cursor where it wants, on a unit, after a menu or the enemy's turn)
    if (!steering) {
        s.target_on = false;
        if (s.off_frames < 1000) ++s.off_frames;
    }
    const bool back = steering && s.off_frames > 10;
    const bool moved = steering && !back && (std::fabs(u - s.pu) > 1e-4f || std::fabs(v - s.pv) > 1e-4f);
    if (steering) {
        s.pu = u;
        s.pv = v;
        s.off_frames = 0;
    }
    if (!cursor_live || !mem::is_mapped(cur, 0xc0)) {
        s.exact_on.store(false, std::memory_order_relaxed);
        return steering;
    }
    int32_t cell[2];
    float pos[4];
    std::memcpy(cell, reinterpret_cast<const void*>(cur + 0x08), 8);
    std::memcpy(pos, reinterpret_cast<const void*>(cur + 0x40), 16);
    const Camera& cam = cams[0];
    // The camera follows the cursor once it leaves a middle region of the screen; a cell outside that region is never reached (the world
    // slides under the pointer as the cursor goes), which reads as edge scrolling. A camera that moved this frame means exactly that, so
    // the steering slows to a speed a hand can stop by moving the pointer back.
    s.scrolling = std::fabs(cam.view[12] - s.last_t[0]) + std::fabs(cam.view[13] - s.last_t[1]) + std::fabs(cam.view[14] - s.last_t[2]) > 1e-3f;
    s.last_t[0] = cam.view[12];
    s.last_t[1] = cam.view[13];
    s.last_t[2] = cam.view[14];
    float dx = 0, dy = 0, inj_x = 0, inj_y = 0;
    float wx = 0, wz = 0;
    // where the pointer meets the ground: the terrain's height field when the map has one, else the plane at the cursor's height
    bool hit = false;
    float ground = pos[1];
    const char* how = "cursor height";
    if (moved) {
        double ray[2][3];
        if (unproject_ray(cam, u * 1920.0f, v * 1080.0f, ray)) {
            const uint64_t heights = terrain_heights(s.base);
            if (heights && ray_to_terrain(ray, heights, &wx, &wz, &ground)) {
                hit = true;
                how = "terrain";
            } else {
                if (!heights && !s.terrain_warned) {
                    NXLOG_W(kTag, "map pointer: no terrain heights found; the pointer meets the ground at the cursor's height");
                    s.terrain_warned = true;
                }
                hit = ray_to_plane(ray, pos[1], &wx, &wz);
            }
        }
    }
    if (hit) {
        s.target[0] = cell_of(wx);
        s.target[1] = cell_of(wz);
        s.target_on = true;
        s.stuck = 0;
        if (s.log)
            NXLOG_I(kTag, "pointer moved to %.3f,%.3f: target cell %d,%d at ground %.2f (%s; cursor at %d,%d)", static_cast<double>(u),
                    static_cast<double>(v), s.target[0], s.target[1], static_cast<double>(ground), how, cell[0], cell[1]);
        s.prog_cell[0] = cell[0];
        s.prog_cell[1] = cell[1];
    }
    if (s.target_on && cell[0] == s.target[0] && cell[1] == s.target[1]) {
        s.target_on = false;
        ++s.arrived;
    }
    if (s.target_on) {
        if (cell[0] != s.prog_cell[0] || cell[1] != s.prog_cell[1]) {
            s.prog_cell[0] = cell[0];
            s.prog_cell[1] = cell[1];
            s.stuck = 0;
        } else if (++s.stuck > 45) {      // held back (a unit's range, the map's edge): leave the cursor to the game
            s.target_on = false;
            if (s.log) NXLOG_I(kTag, "target cell %d,%d not reached; given up at %d,%d", s.target[0], s.target[1], cell[0], cell[1]);
        }
    }
    // where the Windows pointer comes back if the mouse was captured (a camera scene before the map): at the cursor
    if (steering) {
        float csx = 0, csy = 0;
        if (project(cam, pos, &csx, &csy)) hid::jc2_mouse_set_return_point(std::clamp(csx / 1920.0f, 0.0f, 1.0f), std::clamp(csy / 1080.0f, 0.0f, 1.0f));
    }
    const int tx = s.target_on ? s.target[0] : cell[0], tz = s.target_on ? s.target[1] : cell[1];
    // the next Tick moves the cursor straight to the target cell's centre (on_motion lets it move, on_move gives the way); the mouse
    // motion below is only for a game whose Tick does not reach kMotionSite (without the site, or in another build)
    const uint64_t gates = s.gate_hits.load(std::memory_order_relaxed);
    if (gates != s.gate_last) s.gate_idle = 0;
    else if (s.gate_idle < 1000) ++s.gate_idle;
    s.gate_last = gates;
    const bool direct = s.exact && s.gate_idle < 30;
    if (s.exact && steering && s.target_on) {
        s.exact_x.store(centre_of(tx), std::memory_order_relaxed);
        s.exact_z.store(centre_of(tz), std::memory_order_relaxed);
        s.exact_on.store(true, std::memory_order_relaxed);
    } else {
        s.exact_on.store(false, std::memory_order_relaxed);
    }
    if (s.target_on) {
        // steer in screen space from the cursor (its current, possibly moving, position) to the target cell's centre
        const float target[3] = {centre_of(tx), pos[1], centre_of(tz)};
        float csx = 0, csy = 0, tsx = 0, tsy = 0;
        if (project(cam, pos, &csx, &csy) && project(cam, target, &tsx, &tsy)) {
            dx = tsx - csx;
            dy = tsy - csy;
            const float d = std::sqrt(dx * dx + dy * dy);
            if (direct) {
                ++s.steered;
            } else if (d > 0.5f) {
                const float speed = std::min(std::clamp(s.gain * d, s.vmin, s.vmax), s.scrolling ? s.scroll : s.vmax);
                inj_x = dx / d * speed;
                inj_y = dy / d * speed;
                hid::jc2_mouse_inject(inj_x, inj_y);
                ++s.steered;
            }
        }
        s.pending = true;
    }
    if (s.log && s.frames % 60 == 0) {
        for (int i = 0; i < n; ++i) {
            const float* V = cams[i].view;
            const float* P = cams[i].proj;
            float px = 0, py = 0;
            project(cams[i], pos, &px, &py);
            NXLOG_I(kTag, "camera %d (calls %u) cursor at %.1f,%.1f view %.4f %.4f %.4f | %.4f %.4f %.4f | %.4f %.4f %.4f | %.3f %.3f %.3f proj %.4f %.4f "
                    "%.4f %.4f %.4f %.4f", i, cams[i].calls, static_cast<double>(px), static_cast<double>(py), V[0], V[1], V[2], V[4], V[5], V[6], V[8], V[9],
                    V[10], V[12], V[13], V[14], P[0], P[5], P[8], P[9], P[11], P[14]);
        }
    }
    if (s.log && s.frames % 30 == 0) {
        const float* V = cam.view;
        NXLOG_I(kTag, "cursor %llx cell %d,%d pos %.2f %.2f %.2f; pointer %s %.3f,%.3f -> world %.2f,%.2f cell %d,%d; steer %.0f,%.0f (inject %.0f,%.0f); "
                "%d cameras, view t %.3f %.3f %.3f; frames steered %llu, on target %llu, exact moves %llu, %s", static_cast<unsigned long long>(cur), cell[0], cell[1],
                static_cast<double>(pos[0]), static_cast<double>(pos[1]), static_cast<double>(pos[2]), have_pointer ? "at" : "none",
                static_cast<double>(u), static_cast<double>(v), static_cast<double>(wx), static_cast<double>(wz), tx, tz, static_cast<double>(dx),
                static_cast<double>(dy), static_cast<double>(inj_x), static_cast<double>(inj_y), n, static_cast<double>(V[12]),
                static_cast<double>(V[13]), static_cast<double>(V[14]), static_cast<unsigned long long>(s.steered),
                static_cast<unsigned long long>(s.arrived), static_cast<unsigned long long>(s.exact_moves.load(std::memory_order_relaxed)),
                direct ? "placed directly" : "steered by mouse motion");
    }
    return steering;
}

}  // namespace nxrt::games::fefw
