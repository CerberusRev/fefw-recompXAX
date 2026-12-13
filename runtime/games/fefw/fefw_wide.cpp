// SPDX-License-Identifier: GPL-3.0-or-later
// Fire Emblem: Fortune's Weave: outputs wider than 16:9 ([fefw] ultrawide = auto | off). Offsets are in main of update 131072 (build
// DB93B012...); the sites are in recomp/games/fefw/main.sites.
//
// Credit: the camera, UI, scissor, world-marker, 2D-effect and movie sites and what to change there were found by Kompas9, whose
// MIT-licensed "Ultrawide 3440x1440 v1.1" IPS for this build (github.com/Kompas9/Switch-Game-Patches, games/Fire-Emblem-Fortunes-Weave;
// THIRD_PARTY_NOTICES.md) does it for 43:18 with code caves. Here they are host hooks on the game's own code, with every value computed from
// the output's aspect, so any width works; the IPS itself is not used or shipped. The backdrop and off-screen indicator hooks are this
// port's own.
//
// The game draws for a 16:9 screen at any output size: the 3D camera has a fixed 16:9 aspect and the UI layouts are 1920x1080 with the
// viewport the whole output, so a wider output stretches everything sideways. With k = (output w / h) / (16 / 9):
//   camera       the perspective camera's update (0xb51420): a type-0 camera whose aspect (+0x70, +0x74) is 16 : 9 gets 16k : 9, so
//                the view gets wider at the same vertical field of view.
//   UI           the 2D draw info's projection setter (0x5769d0) copies the layout's 4x4 at x0 + 0x10; a 1920x1080 ortho (1/960, +-1/540,
//                no x translation, w 1) gets 1/(960k): the layout covers the centred 16:9 part of the output, the 3D picture the rest.
//   backdrops    a picture that spans the whole 1920 layout width (dims, menu backdrops, header bars) gets x * k in the model-view its
//                Calculate (0x595740) puts in its constant buffer, so it still covers the output; a full-height one on one edge
//                (side gradients) is stretched to the output's edge there; a picture on one edge wider than half the layout (the world
//                map's art) is content and stays in the 16:9 area. Children and text keep theirs. Not widened: Window panes (framed panels:
//                quest windows, the world map's frame) and two pictures that are content, not a backdrop: the world map's image (Img00,
//                1480x1080 on the right edge) and the Stats / roster screen's frame (a 1920x1080 Bg directly under the layout's root, its
//                frame painted into the texture). (Not in Kompas9's patch.)
//   scissor      the scissor pane (0x5975a0) works out its rectangle in viewport pixels from the layout size, not the matrix: when the
//                draw info's x scale is ours the left edge and width are scaled by 1/k about the viewport's centre.
//   markers      world-to-screen into 1920x1080 UI units (x * 960 + 960) at 13 sites: x * k, as the camera is k times wider. The
//                off-screen indicator (0x18f3760, x * 960 against its box; not in Kompas9's patch) gets the same. The world map's spots
//                (0x156bf44) are skipped outside 0..1920 plus a margin: those bounds move out by 960 (k - 1) a side; a second test
//                (0x156c0fc, x within -100..2020), the 13 of the route drawing (x within 0..1920) and the on-screen test it calls per
//                segment (0x13834b0) get x moved toward the centre by 1/k for their compares.
//   2D effects   the effect draw (0xb76680) builds its own ortho from the effect's screen size: a 16:9 one gets 1/k, and the two full-
//                target scissors of the call are cut to the centred 16:9 part (particles off the 16:9 screen stay hidden, as on the
//                console); the scissor is put back to the whole target at its end.
//   stat chart   the unit screen's radar polygons (0x17d8e80) are built by the game from the layout's Locator panes in 1920x1080 layout pixels
//                and drawn in its own 2D primitive buffer over the whole output, not through a pane: their x gets 960 + (x - 960) / k.
//   map routes   the world / quest map's location dots (0x16bb860) and route lines (0x16bd660) are pushed into the same buffer in
//                1920x1080 layout pixels: every vertex a batch pushed gets the same x at the batch's end, so they stay on the map picture.
//   movies       the movie draw (0x1904aa0) clears the target to opaque black and draws into the centred 16:9 viewport; a midhook in
//                front of its tail-called draw draws, puts the viewport back to the whole target and returns.
//   wide HUD     opt-in ([fefw] ultrawide_hud = 16:9 | 21:9 | wide, default 16:9): when Layout::Load (0x1389280) calls SetProjectionMtx
//                (0x5769d0 -> kProjSet, lr = 0x1389e9c), the layout's RootPane is already built and its .bflyt name sits on Layout::Load's
//                frame (x29 - 0x30). Curated gameplay HUD layouts (Hub, Battle, Command Battle, Gmap, Header/Footer) have their corner
//                panes pushed outward by delta = 960 * (hud_k - 1) in layout units (using RootPane translate for single-corner layouts,
//                direct child translate for static multi-corner layouts, or RootPane size + parent_h_origin for .bflan-animated multi-
//                corner children). Hub_MiniMap toggles between corner HUD and centred enlarged map in C++ (0x1926ec0), so its RootPane
//                offset is synced from N_Top's x inside hook_scissor on its unique RootPane/N_Top/S_Scissor pane. Menus, world map art,
//                dialogue and title screens stay at 16:9. (This port's own; no extra hook sites needed.)
// Outputs narrower than 16:9 are not widened: fefw_res.cpp fits the output to 16:9 inside them and the window letterboxes it. Wider than
// 3840 (the game's window textures; 5120x1440) fefw_res.cpp raises their size, up to 5120 wide.
#include "fefw_game.h"

#include <algorithm>
#include <atomic>
#include <cctype>
#include <cmath>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <mutex>
#include <string>
#include <vector>

#include "nxrt/abi.h"
#include "nxrt/config.h"
#include "nxrt/dispatch.h"
#include "nxrt/hooks.h"
#include "nxrt/log.h"
#include "nxrt/memory.h"

namespace nxrt::games::fefw {

namespace {

constexpr const char* kTag = "fefw";

// ---- sites (module offsets) ---------------------------------------------------------------------------------------------------------
constexpr uint64_t kCameraUpdate = 0xb51440;      // after the prologue of 0xb51420: x0 = the camera
constexpr uint64_t kCamType = 0xc;                // u32: 0 = the perspective cameras the patch widens
constexpr uint64_t kCamAspect = 0x70;             // f32 x2: aspect numerator, denominator (16, 9)
constexpr uint64_t kProjSet = 0x576a10;           // `ret` of 0x5769d0: x0 + 0x10 = the 4x4 just copied (row major)
constexpr uint64_t kLayoutLoadProjRet = 0x1389e9c;   // return address in Layout::Load (0x1389280) after its `bl 0x5769d0`
constexpr uint64_t kLayoutDrawInfoOff = 0x100;    // nn::ui2d::DrawInfo inside the game's 0x9a0-byte layout wrapper
constexpr uint64_t kLayoutRootPaneOff = 0xb0;     // nn::ui2d::Layout::m_pRootPane inside the layout wrapper (x19 + 176)
constexpr uint64_t kLayoutLoadNameFpOff = 0x30;   // libc++ std::string (<name>.bflyt) on Layout::Load's stack frame (x29 - 48)
constexpr uint64_t kPictureCalc = 0x595784;       // nn::ui2d Picture::Calculate (0x595740) after its LoadMtx: x19 = the pane, x20 = the draw info
[[maybe_unused]] constexpr uint64_t kWindowCalc = 0x5af0b8;   // nn::ui2d Window::Calculate (0x5af080): every full-width Window seen is a
                                                  // framed panel (see widen_pane), so this site in main.sites is no longer hooked; removing it
                                                  // would need a re-lift and an oracle re-lock
constexpr uint64_t kDrawModelView = 0x80;         // in the draw info: 3x4, the model-view of the pane being calculated
constexpr uint64_t kPaneChildSentinel = 0x20;     // nn::ui2d::Pane::m_ChildList sentinel (first node at +0x28; each node is child + 0x08)
constexpr uint64_t kPaneTranslate = 0x30;         // f32 x, y, z
constexpr uint64_t kPaneSize = 0x50;              // f32 w, h
constexpr uint64_t kPaneFlag = 0x58;              // u8: bit 0 visible, bit 4 (0x10) dirty / needs matrix recalculation
constexpr uint8_t kPaneFlagDirty = 0x10;
constexpr uint64_t kPaneBase = 0x5b;              // u8: base position, bits 0-1 self H, bits 4-5 parent H (0 centre, 1 left, 2 right)
constexpr uint64_t kPaneGlbMtx = 0x70;            // 3x4 row major
constexpr uint64_t kPaneParent = 0x18;            // nn::ui2d::Pane*: the parent (null at the root)
constexpr uint64_t kPaneName = 0xb0;              // char[24 + 1] (0x56fd88 compares it with "RootPane" while walking up through +0x18)
constexpr uint64_t kScissor = 0x5976d4;           // in 0x5975a0: s3 viewport x, s2 viewport w, s5 left edge, s7 width; x1 = draw info
constexpr uint64_t kMarkersS1[] = {0xb81bfc, 0xd939cc, 0xd943c4, 0xd94528, 0xd94670, 0xd947b8, 0xd94900, 0xd94a44,
                                   0xd94b88, 0xd94ccc, 0x1912700, 0x19131ec};   // `fmadd s1, s1, s2, s2` (s2 = 960)
constexpr uint64_t kMarkerS2 = 0xa7f148;          // `fmadd s2, s2, s3, s3` (s3 = 960)
constexpr uint64_t kEdgeMarker = 0x18f38c0;       // `fmul s3, s2, s1` (s2 = 960) in the off-screen indicator 0x18f3760
// The world map. The spot drawer 0x156b8c0 draws the place icons and calls the route drawer 0x156d680 (at 0x156cb50). Every
// position below comes from the world-to-screen helper 0xa7f080, whose x the marker hook (kMarkerS2) has already widened, so each test
// compares a widened x with bounds made for 16:9; the hooks give the tests the output's width.
//   spots   kSpotCull: x within -m..1920+m (m from the icon's size), else the spot is skipped (to 0x156bde0, the next spot);
//           kSpotCull2: after the icon position is converted again, x within -100..2020, else skipped (0x156bdc0).
//   routes  kRouteBounds: the route loop's bounds, x -50..1970 by y -50..1130, kept on the stack; a route outside is skipped.
//           kRouteXTests, three groups with the same `fcmp s0, #0.0` / 1920 shape (s0 is overwritten with y after each):
//             0x156df34, 0x156e674, 0x156f89c   the per-point loops that push the small route dots (skip that dot);
//             0x156f37c ... 0x156f504, 0x156ffbc, 0x1570a98   one per route point (10): the first on screen draws the route
//                                              (0x1570acc, the line strip); all off: the 12-point fallback below;
//             0x1383588   in 0x13834b0, called only there (0x156f2c0 ... 0x156f370, 12 points, margin 0): x within -m..1920+m.
constexpr uint64_t kSpotCull = 0x156bf44;         // `fcmp s1, s0`: s1 / s2 = left / right bound
constexpr uint64_t kSpotCull2 = 0x156c0fc;        // `fcmp s0, s1`: s0 = x, against -100 then 2020
constexpr uint64_t kRouteXTests[] = {0x156df34, 0x156e674, 0x156f89c,
                                     0x156f37c, 0x156f3b4, 0x156f3ec, 0x156f424, 0x156f45c, 0x156f494, 0x156f4cc, 0x156f504,
                                     0x156ffbc, 0x1570a98,
                                     0x1383588};   // `fcmp s2, s0`, s0 = x
// bounds at sp + 0x12c (x and y low, one slot) and sp + 0x128 (x high), both stored by `str w12, [sp, #0x124]` (y high)
constexpr uint64_t kRouteBounds = 0x156d7fc;
constexpr uint64_t kFxOrtho = 0xb768d4;           // in 0xb76680: x22 = the effect's screen size (s32 w, h), the ortho at sp + 0x80
constexpr uint64_t kFxScissor1 = 0xb76bb0;        // `blr x8`: SetScissor(x0 = command wrapper, 0, 0, w, h) (vtable + 0x58)
constexpr uint64_t kFxScissor2 = 0xb76cfc;
constexpr uint64_t kFxEnd = 0xb76d9c;             // the epilogue
constexpr uint64_t kStatGraph = 0x17d90b0;        // in 0x17d8e80 (the stat radar chart): after the 8 ring vertices are computed; sp + 0x20 = 8 x (x, y), sp + 0x10 = centre x
// world / quest map: the dots batch (0x16bb860) and the route lines batch (0x16bd660), each between the renderer's batch start (0x19ca6c0)
// and batch end (0x19ca3e0); the vertex pushes are inlined in between and the only calls are renderer state setters and vector growth
constexpr uint64_t kDotsStart = 0x16bbe98;        // `ldr x0, [x0]`: [x0] = the 2D renderer, before its batch start
constexpr uint64_t kDotsEnd = 0x16bcef8;          // the epilogue, after every batch of the function has ended
constexpr uint64_t kLinesStart = 0x16bd704;       // `str wzr, [x8, x9]`: x0 = the 2D renderer, before its batch start
constexpr uint64_t kLinesEnd = 0x16bdfbc;         // where every path out of the vertex loop meets, before the tail-called batch end
// the 2D renderer's primitive buffer: vertices of 40 bytes (x, y f32 at +0, in 1920x1080 layout pixels), a push takes index count + 1
// and writes the vertex only while count <= 0x3fffe
constexpr uint64_t kPrimVerts = 0x4ac0;           // vertex array pointer
constexpr uint64_t kPrimCount = 0x4b00;           // s32: the last index pushed
constexpr uint32_t kPrimMaxIndex = 0x3ffff;
constexpr uint64_t kPrimStride = 40;
constexpr uint64_t kMovieTarget = 0x1904b5c;      // in 0x1904aa0, after the target is set: [x19] = command wrapper, x20 + 0x10 = s32 w, h
constexpr uint64_t kMovieDraw = 0x1904c20;        // midhook: the draw is tail-called next (vtable + 0x110 with 3, 0)

// the command wrapper's virtual functions (used by 0xb76680 and 0x1904aa0)
constexpr uint64_t kVfViewport = 0x48;            // (x, y, w, h)
constexpr uint64_t kVfScissor = 0x58;             // (x, y, w, h)
constexpr uint64_t kVfClearColor = 0x90;          // (index, const float rgba[4]*)
constexpr uint64_t kVfDraw = 0x110;               // the movie's draw (3, 0)

constexpr uint32_t kInv960 = 0x3a888889;          // 1/960: a 1920 wide ortho
constexpr uint32_t kInv540 = 0x3af2b9d6;          // 1/540: 1080 high
constexpr uint32_t kOne = 0x3f800000;

enum Counter { kCCamera, kCUi, kCBackdrop, kCScissor, kCMarker, kCEdge, kCFxOrtho, kCFxScissor, kCMovie, kCStatGraph, kCMapRoutes, kCSpot, kCHud, kCCount };
constexpr const char* kCounterNames[kCCount] = {"camera",     "UI projection", "full-width pane",   "list scissor", "world marker",
                                               "off-screen marker", "2D effect", "2D effect scissor", "movie", "stat chart",
                                               "map batch", "map spot", "wide HUD"};
static_assert(kCCount == WideInfo::kCounters, "fefw_game.h WideInfo::kCounters");

constexpr float kHud21By9MaxK = 43.0f / 32.0f;    // 3440x1440 (43:18) over 16:9: fills 2560x1080 & 3440x1440, caps 32:9 to 21:9

struct Wide {
    uint64_t base = 0x7100000000ull;
    bool active = false;
    int out_w = 0, out_h = 0;
    float k = 1.0f;
    float inv_k = 1.0f;
    float hud_k = 1.0f;
    float hud_delta = 0.0f;         // 960 * (hud_k - 1): outward edge shift in 1920x1080 layout units
    const char* hud_mode = "16:9";
    bool hud_enabled = false;
    bool hud_log_all = false;
    uint32_t ui_scale = 0;          // the bits of 1/(960k) written into UI projections
    float cam_aspect_num = 16.0f;   // 9 * w / h
    std::vector<uint32_t> hooks;
    std::atomic<uint64_t> count[kCCount] = {};
    std::atomic<bool> logged[kCCount] = {};
};

Wide& ws() {
    static Wide w;
    return w;
}

template <class T> T rdv(uint64_t a) {
    T v;
    std::memcpy(&v, reinterpret_cast<const void*>(a), sizeof v);
    return v;
}
template <class T> void wrv(uint64_t a, T v) { std::memcpy(reinterpret_cast<void*>(a), &v, sizeof v); }
uint32_t fbits(float f) {
    uint32_t u;
    std::memcpy(&u, &f, 4);
    return u;
}

// Counts a hook's work; the first time, a log line with what it did.
bool first(Counter which) {
    Wide& w = ws();
    w.count[which].fetch_add(1, std::memory_order_relaxed);
    return !w.logged[which].load(std::memory_order_relaxed) && !w.logged[which].exchange(true);
}

// The guest function in slot `slot` of the object's vtable, or 0.
uint64_t vfn(uint64_t obj, uint64_t slot) {
    if (!obj || !mem::is_mapped(obj, 8)) return 0;
    const uint64_t vt = rdv<uint64_t>(obj);
    if (!vt || !mem::is_mapped(vt + slot, 8)) return 0;
    return rdv<uint64_t>(vt + slot);
}

// Calls fn(x0..x4) on the guest thread's context and puts every register back: the site's code goes on as if nothing ran.
void call_keep(::Ctx* c, uint64_t fn, uint64_t a0, uint64_t a1, uint64_t a2, uint64_t a3, uint64_t a4) {
    const ::Ctx saved = *c;
    c->x[0] = a0, c->x[1] = a1, c->x[2] = a2, c->x[3] = a3, c->x[4] = a4;
    dispatch_call(c, fn);
    *c = saved;
}

// The centred part of a w wide target that a 16:9 picture covers once the target is k times wider: x and width.
void centred(int32_t w, float inv_k, int32_t* x, int32_t* cw) {
    const int32_t inner = std::clamp(static_cast<int32_t>(std::lround(w * inv_k)), 1, w);
    *x = (w - inner) / 2;
    *cw = w - 2 * *x;
}

// ---- camera ------------------------------------------------------------------------------------------------------------------------------
void hook_camera(::Ctx* c, uint64_t, void*) {
    Wide& w = ws();
    const uint64_t cam = c->x[0];
    if (rdv<uint32_t>(cam + kCamType) != 0) return;
    if (rdv<float>(cam + kCamAspect) != 16.0f || rdv<float>(cam + kCamAspect + 4) != 9.0f) return;
    wrv<float>(cam + kCamAspect, w.cam_aspect_num);
    if (first(kCCamera)) NXLOG_I(kTag, "ultrawide: camera 0x%llx aspect 16:9 -> %.3f:9", static_cast<unsigned long long>(cam), w.cam_aspect_num);
}

// ---- UI projection, wide HUD and the scissor pane -----------------------------------------------------------------------------------------
// The pane's name (nn::ui2d keeps it inline, at most 24 characters), compared with a C string.
bool pane_named(uint64_t pane, const char* name) {
    if (!pane) return false;
    const char* n = reinterpret_cast<const char*>(pane + kPaneName);
    return std::strncmp(n, name, 24) == 0;
}

bool read_libcxx_string(uint64_t addr, std::string* out) {
    if (!addr || !mem::is_mapped(addr, 24)) return false;
    const uint8_t tag = rdv<uint8_t>(addr);
    uint64_t len = 0, ptr = 0;
    if ((tag & 1) == 0) {
        len = tag >> 1;
        if (len == 0 || len > 22) return false;
        ptr = addr + 1;
    } else {
        len = rdv<uint64_t>(addr + 8);
        ptr = rdv<uint64_t>(addr + 16);
        if (!ptr || len == 0 || len > 256 || !mem::is_mapped(ptr, len)) return false;
    }
    out->assign(reinterpret_cast<const char*>(ptr), static_cast<size_t>(len));
    return true;
}

uint64_t find_direct_child(uint64_t parent, const char* name) {
    if (!parent || !mem::is_mapped(parent, 0xc9)) return 0;
    const uint64_t sentinel = parent + kPaneChildSentinel;
    uint64_t node = rdv<uint64_t>(parent + kPaneChildSentinel + 8);
    for (int guard = 0; guard < 256 && node && node != sentinel; ++guard) {
        if (!mem::is_mapped(node, 16)) return 0;
        const uint64_t child = node - 8;
        if (mem::is_mapped(child, 0xc9) && pane_named(child, name)) return child;
        node = rdv<uint64_t>(node + 8);
    }
    return 0;
}

void shift_pane_x(uint64_t pane, float dx) {
    if (!pane || !mem::is_mapped(pane, 0x60)) return;
    wrv<float>(pane + kPaneTranslate, rdv<float>(pane + kPaneTranslate) + dx);
    wrv<uint8_t>(pane + kPaneFlag, static_cast<uint8_t>(rdv<uint8_t>(pane + kPaneFlag) | kPaneFlagDirty));
}

// Sets bits 4..5 of m_BasePosition (parent horizontal origin: 1 = Left, 2 = Right). In Pane::CalculateMtx (0x58e9d0), this adds
// +-0.5 * parent->m_Size.x after .bflan animations write m_Translate.x, so animated direct children of RootPane stay anchored.
void anchor_child_h(uint64_t child, uint8_t parent_h) {
    if (!child || !mem::is_mapped(child, 0x60)) return;
    const uint8_t base = static_cast<uint8_t>((rdv<uint8_t>(child + kPaneBase) & ~0x30u) | ((parent_h & 3u) << 4));
    wrv<uint8_t>(child + kPaneBase, base);
    wrv<uint8_t>(child + kPaneFlag, static_cast<uint8_t>(rdv<uint8_t>(child + kPaneFlag) | kPaneFlagDirty));
}

void log_hud_once(const std::string& key, const char* detail) {
    static std::mutex mu;
    static std::vector<std::string> seen;
    {
        std::lock_guard<std::mutex> lk(mu);
        if (seen.size() >= 128 || std::find(seen.begin(), seen.end(), key) != seen.end()) return;
        seen.push_back(key);
    }
    NXLOG_I(kTag, "ultrawide: HUD layout '%s' %s", key.c_str(), detail);
}

// Applies curated ultrawide edge-anchoring rules to a newly loaded gameplay HUD layout. Returns true if the layout matched and was adjusted.
bool apply_hud_layout(const char* name, uint64_t root, float delta) {
    if (!name || !root || !(delta > 0.5f) || !mem::is_mapped(root, 0xc9) || !pane_named(root, "RootPane")) return false;
    // Single-corner layouts: shifting RootPane preserves all child .bflan slide-in/out animations cleanly.
    if (!std::strcmp(name, "Common_Schedule") || !std::strcmp(name, "Battle_UnitInfoSimple") || !std::strcmp(name, "Battle_TerrainInfo") ||
        !std::strcmp(name, "Battle_CmdBtl_Footer")) {
        shift_pane_x(root, -delta);
        return true;
    }
    if (!std::strcmp(name, "Common_Footer") || !std::strcmp(name, "Common_FastForward") || !std::strcmp(name, "Common_IconSave") ||
        !std::strcmp(name, "Battle_Counter") || !std::strcmp(name, "Hub_MiniMap")) {
        // Hub_MiniMap starts in corner HUD mode (mode 0); hook_scissor keeps RootPane synced if enlarged/centred later.
        shift_pane_x(root, +delta);
        return true;
    }
    // Multi-corner static layouts: keep RootPane at x=0 (1920 wide) so full-width backdrops and world markers stay untouched.
    if (!std::strcmp(name, "Common_Header")) {
        const uint64_t n_root = find_direct_child(root, "N_Root");
        if (!n_root) return false;
        shift_pane_x(n_root, -delta);
        if (const uint64_t a_stock = find_direct_child(n_root, "A_Stock")) shift_pane_x(a_stock, +2.0f * delta);
        return true;
    }
    if (!std::strcmp(name, "Battle_CmdBtl_UI")) {
        bool any = false;
        if (const uint64_t p = find_direct_child(root, "N_Enemy")) { shift_pane_x(p, -delta); any = true; }
        if (const uint64_t p = find_direct_child(root, "L_Corps")) { shift_pane_x(p, -delta); any = true; }
        if (const uint64_t p = find_direct_child(root, "A_Help")) { shift_pane_x(p, +delta); any = true; }
        return any;
    }
    if (!std::strcmp(name, "Gmap_UI")) {
        bool any = false;
        if (const uint64_t p = find_direct_child(root, "L_Corps")) { shift_pane_x(p, -delta); any = true; }
        if (const uint64_t p = find_direct_child(root, "L_MiniMap")) { shift_pane_x(p, +delta); any = true; }
        return any;
    }
    if (!std::strcmp(name, "Battle_SkillInfo")) {
        const uint64_t n_io = find_direct_child(root, "N_IO");
        if (!n_io) return false;
        bool any = false;
        if (const uint64_t p = find_direct_child(n_io, "A_L")) { shift_pane_x(p, -delta); any = true; }
        if (const uint64_t p = find_direct_child(n_io, "A_R")) { shift_pane_x(p, +delta); any = true; }
        return any;
    }
    // Multi-corner animated direct children: Battle_UnitInfoDetail_In.bflan writes Left/Right m_Translate.x every frame, so set
    // RootPane->m_Size.x = 2 * delta and anchor direct children via parent_h_origin (none of the 680 game layouts use it on RootPane children).
    if (!std::strcmp(name, "Battle_UnitInfoDetail")) {
        wrv<float>(root + kPaneSize, 2.0f * delta);
        wrv<uint8_t>(root + kPaneFlag, static_cast<uint8_t>(rdv<uint8_t>(root + kPaneFlag) | kPaneFlagDirty));
        bool any = false;
        if (const uint64_t p = find_direct_child(root, "BgLeft")) { anchor_child_h(p, 1); any = true; }
        if (const uint64_t p = find_direct_child(root, "Left")) { anchor_child_h(p, 1); any = true; }
        if (const uint64_t p = find_direct_child(root, "BgRight")) { anchor_child_h(p, 2); any = true; }
        if (const uint64_t p = find_direct_child(root, "Right")) { anchor_child_h(p, 2); any = true; }
        return any;
    }
    // Standalone tactical battle minimap (Common_MiniMap): 0x191d28c writes (940 - 0.5*w, 520 - 0.5*h) directly to RootPane->m_Translate,
    // so set RootPane->m_Size.x = 2 * delta and anchor its N_Map child to parent Right (+delta, survives RootPane translate writes and stays
    // independent of N_Map's own scale). Embedded Parts copies inside Battle_SystemMenu_Top load under that layout's name and stay centred.
    if (!std::strcmp(name, "Common_MiniMap")) {
        const uint64_t n_map = find_direct_child(root, "N_Map");
        if (!n_map) return false;
        wrv<float>(root + kPaneSize, 2.0f * delta);
        wrv<uint8_t>(root + kPaneFlag, static_cast<uint8_t>(rdv<uint8_t>(root + kPaneFlag) | kPaneFlagDirty));
        anchor_child_h(n_map, 2);
        return true;
    }
    return false;
}

// Hub_MiniMap's controller (0x1926ec0) sets N_Top's translate to the top-right offset (~+750) in corner HUD mode (mode 0) and (0, 0) in
// enlarged/centred map mode (mode 1/2). Its RootPane/N_Top/S_Scissor path is unique across all 680 layouts; checking root->parent == 0
// ignores embedded Parts instances (FastTravel, TlpMapOpen) and avoids holding raw guest pointers across unloads.
bool sync_hub_minimap(uint64_t scissor_pane, float delta) {
    if (!scissor_pane || !(delta > 0.5f) || !mem::is_mapped(scissor_pane, 0xc9) || !pane_named(scissor_pane, "S_Scissor")) return false;
    const uint64_t n_top = rdv<uint64_t>(scissor_pane + kPaneParent);
    if (!n_top || !mem::is_mapped(n_top, 0xc9) || !pane_named(n_top, "N_Top")) return false;
    const uint64_t root = rdv<uint64_t>(n_top + kPaneParent);
    if (!root || !mem::is_mapped(root, 0xc9) || !pane_named(root, "RootPane") || rdv<uint64_t>(root + kPaneParent) != 0) return false;
    const float want_x = rdv<float>(n_top + kPaneTranslate) > 100.0f ? delta : 0.0f;
    if (std::fabs(rdv<float>(root + kPaneTranslate) - want_x) > 0.5f) {
        wrv<float>(root + kPaneTranslate, want_x);
        wrv<uint8_t>(root + kPaneFlag, static_cast<uint8_t>(rdv<uint8_t>(root + kPaneFlag) | kPaneFlagDirty));
        return true;
    }
    return false;
}

bool maybe_widen_hud_on_load(::Ctx* c, const Wide& w) {
    if (!w.hud_enabled && !w.hud_log_all) return false;
    if (c->x[30] != w.base + kLayoutLoadProjRet) return false;
    if (c->x[0] < kLayoutDrawInfoOff || c->x[29] < kLayoutLoadNameFpOff) return false;
    const uint64_t wrapper = c->x[0] - kLayoutDrawInfoOff;
    if (!mem::is_mapped(wrapper + kLayoutRootPaneOff, 8)) return false;
    const uint64_t root = rdv<uint64_t>(wrapper + kLayoutRootPaneOff);
    std::string name;
    if (!read_libcxx_string(c->x[29] - kLayoutLoadNameFpOff, &name)) return false;
    if (name.size() > 6 && name.compare(name.size() - 6, 6, ".bflyt") == 0) name.resize(name.size() - 6);
    if (w.hud_enabled && apply_hud_layout(name.c_str(), root, w.hud_delta)) {
        first(kCHud);
        char detail[96];
        std::snprintf(detail, sizeof detail, "widened by %.1f layout units (%s)", static_cast<double>(w.hud_delta), w.hud_mode);
        log_hud_once(name, detail);
        return true;
    }
    if (w.hud_log_all) {
        log_hud_once(name, "kept at 16:9");
    }
    return false;
}

void hook_projection(::Ctx* c, uint64_t, void*) {
    Wide& w = ws();
    const uint64_t m = c->x[0] + 0x10;
    if (rdv<uint32_t>(m) != kInv960 || (rdv<uint32_t>(m + 0x14) & 0x7fffffff) != kInv540) return;
    if (rdv<uint64_t>(m + 4) != 0 || (rdv<uint32_t>(m + 0xc) & 0x7fffffff) != 0 || rdv<uint32_t>(m + 0x3c) != kOne) return;
    wrv<uint32_t>(m, w.ui_scale);
    if (first(kCUi)) NXLOG_I(kTag, "ultrawide: 1920x1080 UI projection (draw info 0x%llx): x scale 1/960 -> 1/%.1f, the UI in the centred 16:9 area",
                             static_cast<unsigned long long>(c->x[0]), 960.0 * w.k);
    maybe_widen_hud_on_load(c, w);
}

// A picture that spans the whole 1920 wide layout (a dim, a menu backdrop) is drawn k times wider, so it covers the output: its
// Calculate copies the pane's global matrix into the draw info's model-view (LoadMtx) and from there into the pane's constant buffer; the
// model-view's x row is scaled in between. The pane's own matrix, and so its children, stay as they are. Text boxes are not pictures.
// [fefw] ultrawide_images: what a picture covering the whole 1920x1080 layout (an illustration, a loading or title screen) becomes on a
// wider output. fill (default): scaled by k in both directions about the centre, so it covers the output at its own shape (the top and
// bottom lose (1 - 1/k) / 2 each); fit: left at 16:9 in the centre, like the movies; stretch: x * k only (before this setting).
enum class ImageMode { Fill, Fit, Stretch };
ImageMode image_mode() {
    static const ImageMode m = [] {
        const std::string v = config_get_str("fefw", "ultrawide_images", "fill");
        if (v == "fit") return ImageMode::Fit;
        if (v == "stretch") return ImageMode::Stretch;
        if (v != "fill") NXLOG_W(kTag, "[fefw] ultrawide_images = %s is not known: fill", v.c_str());
        return ImageMode::Fill;
    }();
    return m;
}

// One log line per distinct pane the edge rule looks at (vtable, size, extent; at most 32), with what it did.
void log_edge_pane(uint64_t pane, float pw, float ph, float left, float right, const char* what) {
    static std::mutex mu;
    static std::vector<uint64_t> seen;
    const uint64_t vt = rdv<uint64_t>(pane) - ws().base;
    const uint64_t key = vt * 0x9e3779b97f4a7c15ull ^ (static_cast<uint64_t>(std::lround(pw)) << 48) ^ (static_cast<uint64_t>(std::lround(ph)) << 32) ^
                         (static_cast<uint64_t>(std::lround(left + 4096.0f)) << 16) ^ static_cast<uint64_t>(std::lround(right + 4096.0f));
    {
        std::lock_guard<std::mutex> lk(mu);
        if (seen.size() >= 32 || std::find(seen.begin(), seen.end(), key) != seen.end()) return;
        seen.push_back(key);
    }
    char name[25] = {};
    std::memcpy(name, reinterpret_cast<const char*>(pane + kPaneName), 24);
    NXLOG_I(kTag, "ultrawide: edge pane '%s' (vtable 0x%llx, %.0fx%.0f, x %.0f..%.0f) %s", name, static_cast<unsigned long long>(vt), pw, ph, left, right,
            what);
}

// Pictures that span the layout but are content, not a backdrop, so they keep their 16:9 shape (found with a test mod that logged every
// widened pane by name, size and parent on the Stats, roster, World Map and quest screens):
//   Img00, 1480x1080   the world map's image (RootPane/Right/L_Img/Img00), on the right edge
//   Bg, 1920x1080      the Stats / roster screen's frame, painted into the texture, directly under the root (RootPane or, while the layout
//                      is built, __NewRoot__); the header bar Bg under the same root is 1920x200 and stays widened
bool keep_16_9(uint64_t pane, float w, float h) {
    if (pane_named(pane, "Img00")) return w == 1480.0f && h == 1080.0f;
    if (pane_named(pane, "Bg") && w == 1920.0f && h == 1080.0f) {
        const uint64_t parent = rdv<uint64_t>(pane + kPaneParent);
        return pane_named(parent, "RootPane") || pane_named(parent, "__NewRoot__");
    }
    return false;
}

void widen_pane(uint64_t pane, uint64_t info) {
    Wide& w = ws();
    if (rdv<uint32_t>(info + 0x10) != w.ui_scale) return;
    const uint64_t m = pane + kPaneGlbMtx;
    const float m00 = rdv<float>(m), m01 = rdv<float>(m + 4), m03 = rdv<float>(m + 0xc), pw = rdv<float>(pane + kPaneSize);
    if (!(m00 > 0.0f) || m01 != 0.0f || !(pw > 0.0f)) return;
    const int hpos = rdv<uint8_t>(pane + kPaneBase) & 3;
    const float left = m03 + m00 * (hpos == 1 ? 0.0f : hpos == 2 ? -pw : -0.5f * pw), right = left + m00 * pw;
    // Full-width backdrops may zoom beyond both edges. A single-edge pane must
    // meet the edge, so the oversized, clipped minimap image is not stretched.
    const bool covers_width = left <= -958.0f && right >= 958.0f;
    const bool at_left = covers_width || std::fabs(left + 960.0f) <= 2.0f;
    const bool at_right = covers_width || std::fabs(right - 960.0f) <= 2.0f;
    if (!at_left && !at_right) return;
    if (keep_16_9(pane, pw, rdv<float>(pane + kPaneSize + 4))) return;   // content, not a backdrop: before the full-screen rule below
    const uint64_t mv = info + kDrawModelView;
    // a full-screen picture (both axes cover the layout, centred): keep its shape unless the player asked for the stretch
    const float ph = rdv<float>(pane + kPaneSize + 4), m11 = rdv<float>(m + 0x14), m13 = rdv<float>(m + 0x1c);
    const bool full_screen = covers_width && std::fabs(ph * m11) >= 1070.0f && std::fabs(m13) <= 20.0f && std::fabs(m03) <= 20.0f;
    if (full_screen && image_mode() != ImageMode::Stretch) {
        if (image_mode() == ImageMode::Fill) {
            for (int i = 0; i < 4; ++i) wrv<float>(mv + 4 * i, rdv<float>(mv + 4 * i) * w.k);                 // x row
            for (int i = 0; i < 4; ++i) wrv<float>(mv + 0x10 + 4 * i, rdv<float>(mv + 0x10 + 4 * i) * w.k);   // y row
        }
        if (first(kCBackdrop))
            NXLOG_I(kTag, "ultrawide: full-screen picture (vtable 0x%llx, %.0fx%.0f) %s", static_cast<unsigned long long>(rdv<uint64_t>(pane) - w.base),
                    pw, ph, image_mode() == ImageMode::Fill ? "zoomed to fill the output at its own shape" : "kept at 16:9 in the centre");
        return;
    }
    // x' = a x + b in layout units: a full-width pane scales about the centre; a full-height one on one edge reaches the output's edge there
    float a = w.k, b = 0.0f;
    if (!(at_left && at_right)) {
        if (std::fabs(ph * m11) < 1000.0f) return;
        // A picture on one edge wider than half the layout: the title screen's dark menu panel (1416 wide on the left) is a side backdrop and
        // is stretched to the output's edge with `fill` and `stretch` (otherwise it ends at the 16:9 edge, leaving the 3D scene bare beside
        // it). With `fit` it stays at 16:9, so it does not reach into the bars. The world map's art (Img00, 1480 wide on the right) is content
        // and kept at 16:9 by keep_16_9 above in every mode.
        if (right - left > 960.0f && image_mode() == ImageMode::Fit) {
            log_edge_pane(pane, pw, ph, left, right, "kept at 16:9 (wide one-edge picture, ultrawide_images = fit)");
            return;
        }
        const float edge = 960.0f * w.k;
        if (at_left) a = (right + edge) / (right - left), b = right - a * right;
        else a = (right - left + (edge - right)) / (right - left), b = left - a * left;   // keeps the left edge, the right one goes to +edge
    }
    for (int i = 0; i < 3; ++i) wrv<float>(mv + 4 * i, rdv<float>(mv + 4 * i) * a);
    wrv<float>(mv + 0xc, rdv<float>(mv + 0xc) * a + b);
    if (!(at_left && at_right)) log_edge_pane(pane, pw, ph, left, right, "picture stretched to the output's edge");
    if (first(kCBackdrop))
        NXLOG_I(kTag, "ultrawide: full-width / edge pane (vtable 0x%llx, %.0fx%.0f, x %.0f..%.0f) drawn x %.0f..%.0f",
                static_cast<unsigned long long>(rdv<uint64_t>(pane) - w.base), pw, rdv<float>(pane + kPaneSize + 4), left, right, a * left + b, a * right + b);
}
void hook_picture_calc(::Ctx* c, uint64_t, void*) { widen_pane(c->x[19], c->x[20]); }
// Window::Calculate (kWindowCalc) is not hooked: every full-width Window seen is a framed panel (RootPane/Alpha/N_Menu/Wdw 1920x568, the
// world map's Right/L_Map/N_Top/Map_Base) that looked stretched when widened.

void hook_scissor(::Ctx* c, uint64_t, void*) {
    Wide& w = ws();
    if (rdv<uint32_t>(c->x[1] + 0x10) != w.ui_scale) return;
    if (w.hud_enabled) sync_hub_minimap(c->x[0], w.hud_delta);
    const float centre = c->v[3].f[0] + c->v[2].f[0] * 0.5f;
    const float left = c->v[5].f[0], width = c->v[7].f[0];
    c->v[5].f[0] = centre + (left - centre) * w.inv_k;
    c->v[7].f[0] = width * w.inv_k;
    if (first(kCScissor))
        NXLOG_I(kTag, "ultrawide: scissor pane x %.1f w %.1f -> x %.1f w %.1f (viewport %.0f wide)", left, width, c->v[5].f[0], c->v[7].f[0],
                c->v[2].f[0]);
}

// ---- stat radar chart ---------------------------------------------------------------------------------------------------------------------
// The unit screen's stat charts (L_BasicStatusGraph / L_BattleStatusGraph / L_GrowthRateGraph) are not a pane: the game reads the layout's
// 8 Locator panes, builds the polygon in 1920x1080 layout pixels and pushes the triangles into its own 2D primitive buffer, which is mapped
// over the whole output, so on a wide output it ended up stretched and displaced from the circle drawn by the layout. Put the x values on
// the centred 16:9 area: x' = 960 + (x - 960) / k, for the 8 ring points and the centre point.
void hook_stat_graph(::Ctx* c, uint64_t, void*) {
    Wide& w = ws();
    const uint64_t sp = c->x[31];
    auto fix = [&](uint64_t a) { wrv<float>(a, 960.0f + (rdv<float>(a) - 960.0f) * w.inv_k); };
    for (int i = 0; i < 8; ++i) fix(sp + 0x20 + 8 * i);
    fix(sp + 0x10);
    if (first(kCStatGraph)) NXLOG_I(kTag, "ultrawide: stat chart polygon x scaled by %.4f about 960", w.inv_k);
}

// ---- map routes ---------------------------------------------------------------------------------------------------------------------------
// The world / quest map's location dots and the route lines between them are written straight into the same 2D primitive buffer, in 1920x1080
// layout pixels, while the map picture is a pane drawn in the centred 16:9 area: on a wide output they spread sideways past it. Each of the
// two batches is bracketed: at its start the buffer's vertex count is noted, at its end every vertex pushed since gets x' = 960 + (x - 960) / k.
struct MapBatch {
    uint64_t renderer = 0;
    int32_t count0 = 0;   // signed: -1 when the batch is the frame's first draw (the world map's dark route outline is)
    bool open = false;
};
thread_local MapBatch t_dots, t_lines;

void map_batch_start(MapBatch& b, uint64_t renderer) {
    b.open = false;
    if (!renderer || !mem::is_mapped(renderer + kPrimCount, 4)) return;
    b.renderer = renderer;
    b.count0 = rdv<int32_t>(renderer + kPrimCount);
    if (b.count0 < -1 || b.count0 > static_cast<int32_t>(kPrimMaxIndex)) return;
    b.open = true;
}
void map_batch_end(MapBatch& b) {
    if (!b.open) return;
    b.open = false;
    // Indices are signed: a batch that opens the frame starts at -1 and pushes from index 0. Read as unsigned, -1 made every such batch look
    // as if the count had gone back, and it was left wide (the world map's thick dark route outline, drawn first, before the white line).
    const int32_t count1 = rdv<int32_t>(b.renderer + kPrimCount);
    if (count1 <= b.count0) return;   // nothing pushed, or the count went back
    const uint32_t first_idx = static_cast<uint32_t>(b.count0 + 1);
    const uint32_t last = std::min(static_cast<uint32_t>(count1), kPrimMaxIndex);
    if (last < first_idx) return;
    const uint32_t n = last - first_idx + 1;
    const uint64_t verts = rdv<uint64_t>(b.renderer + kPrimVerts);
    const uint64_t from = verts + static_cast<uint64_t>(first_idx) * kPrimStride;
    if (!verts || !mem::is_mapped(from, static_cast<uint64_t>(n) * kPrimStride)) return;
    const float inv_k = ws().inv_k;
    for (uint64_t a = from, end = verts + (static_cast<uint64_t>(last) + 1) * kPrimStride; a < end; a += kPrimStride)
        wrv<float>(a, 960.0f + (rdv<float>(a) - 960.0f) * inv_k);
    if (first(kCMapRoutes)) NXLOG_I(kTag, "ultrawide: map batch of %u vertices: x scaled by %.4f about 960", n, inv_k);
}
void hook_dots_start(::Ctx* c, uint64_t, void*) {
    map_batch_start(t_dots, mem::is_mapped(c->x[0], 8) ? rdv<uint64_t>(c->x[0]) : 0);
}
void hook_dots_end(::Ctx*, uint64_t, void*) { map_batch_end(t_dots); }
void hook_lines_start(::Ctx* c, uint64_t, void*) { map_batch_start(t_lines, c->x[0]); }
void hook_lines_end(::Ctx*, uint64_t, void*) { map_batch_end(t_lines); }

// ---- world markers ------------------------------------------------------------------------------------------------------------------------
void hook_marker_s1(::Ctx* c, uint64_t, void*) {
    c->v[1].f[0] *= ws().k;
    if (first(kCMarker)) NXLOG_I(kTag, "ultrawide: world marker x scaled by %.4f", ws().k);
}
void hook_marker_s2(::Ctx* c, uint64_t, void*) {
    c->v[2].f[0] *= ws().k;
    if (first(kCMarker)) NXLOG_I(kTag, "ultrawide: world marker x scaled by %.4f", ws().k);
}
void hook_edge_marker(::Ctx* c, uint64_t, void*) {
    c->v[1].f[0] *= ws().k;
    if (first(kCEdge)) NXLOG_I(kTag, "ultrawide: off-screen indicator x scaled by %.4f", ws().k);
}
// The world map's spots (place icons) are skipped when their screen position, already widened by the marker hook, is outside the 1920x1080
// layout plus the icon's margin: the bounds move out to the output's edges, 960 (k - 1) layout units on each side.
void hook_spot_cull(::Ctx* c, uint64_t, void*) {
    const float d = 960.0f * (ws().k - 1.0f);
    c->v[1].f[0] -= d;
    c->v[2].f[0] += d;
    if (first(kCSpot)) NXLOG_I(kTag, "ultrawide: world map spots shown out to the output's edges (bounds widened by %.0f layout units a side)", d);
}
// The second test compares x (s0) with fixed bounds (-100 and 2020, loaded just before each compare): x is moved toward the centre by 1/k
// for these two compares only (s0 is not read again before it is reloaded with y).
void hook_spot_cull2(::Ctx* c, uint64_t, void*) {
    c->v[0].f[0] = 960.0f + (c->v[0].f[0] - 960.0f) / ws().k;
}
void hook_route_bounds(::Ctx* c, uint64_t, void*) {
    const uint64_t sp = c->x[31];
    if (!mem::is_mapped(sp + 0x128, 8)) return;
    const float d = 960.0f * (ws().k - 1.0f);
    const float lo = rdv<float>(sp + 0x12c), hi = rdv<float>(sp + 0x128);
    if (!(lo < 0.0f && hi > 1920.0f)) return;   // not the -50 / 1970 this build stores
    wrv<float>(sp + 0x128, hi + d);
    wrv<float>(sp + 0x12c, lo - d);   // also the y low bound (one slot for both): routes just above the screen are then kept too, harmless
    if (first(kCSpot)) NXLOG_I(kTag, "ultrawide: world map route bounds x %.0f..%.0f -> %.0f..%.0f", lo, hi, lo - d, hi + d);
}

// ---- 2D effects -----------------------------------------------------------------------------------------------------------------------------
struct FxCall {
    uint64_t sp = 0;        // the effect draw's frame (0: none of ours)
    uint64_t cmd = 0;       // the command wrapper the scissor went to
    int32_t w = 0, h = 0;   // its target, for the scissor at the end
    bool clipped = false;
};
thread_local FxCall t_fx;

void hook_fx_ortho(::Ctx* c, uint64_t, void*) {
    Wide& w = ws();
    t_fx = FxCall();
    const uint64_t size = c->x[22], sp = c->x[31], m = sp + 0x80;
    const int32_t sw = rdv<int32_t>(size), sh = rdv<int32_t>(size + 4);
    if (sw <= 0 || sh <= 0 || static_cast<int64_t>(sw) * 9 != static_cast<int64_t>(sh) * 16) return;
    if (rdv<float>(m) != 2.0f / static_cast<float>(sw) || (rdv<uint32_t>(m + 0xc) & 0x7fffffff) != 0 || rdv<uint32_t>(m + 0x3c) != kOne) return;
    wrv<float>(m, rdv<float>(m) * w.inv_k);
    t_fx.sp = sp;
    if (first(kCFxOrtho)) NXLOG_I(kTag, "ultrawide: 2D effect screen %dx%d: x scale /%.4f", sw, sh, w.k);
}

void hook_fx_scissor(::Ctx* c, uint64_t, void*) {
    if (!t_fx.sp || t_fx.sp != c->x[31]) return;
    const int32_t x = static_cast<int32_t>(c->x[1]), y = static_cast<int32_t>(c->x[2]), tw = static_cast<int32_t>(c->x[3]),
                  th = static_cast<int32_t>(c->x[4]);
    if (x != 0 || y != 0 || tw <= 0 || th <= 0) return;
    int32_t cx = 0, cw = tw;
    centred(tw, ws().inv_k, &cx, &cw);
    c->x[1] = static_cast<uint32_t>(cx);
    c->x[3] = static_cast<uint32_t>(cw);
    t_fx.cmd = c->x[0];
    t_fx.w = tw;
    t_fx.h = th;
    t_fx.clipped = true;
    if (first(kCFxScissor)) NXLOG_I(kTag, "ultrawide: 2D effect scissor on a %dx%d target: x %d w %d", tw, th, cx, cw);
}

void hook_fx_end(::Ctx* c, uint64_t, void*) {
    const FxCall f = t_fx;
    t_fx = FxCall();
    if (!f.clipped || f.sp != c->x[31]) return;
    if (const uint64_t fn = vfn(f.cmd, kVfScissor)) call_keep(c, fn, f.cmd, 0, 0, static_cast<uint32_t>(f.w), static_cast<uint32_t>(f.h));
}

// ---- movies ------------------------------------------------------------------------------------------------------------------------------------
struct MovieCall {
    uint64_t sp = 0;
    int32_t w = 0, h = 0;
};
thread_local MovieCall t_movie;

void hook_movie_target(::Ctx* c, uint64_t, void*) {
    t_movie = MovieCall();
    const uint64_t cmd = rdv<uint64_t>(c->x[19]);
    const int32_t tw = rdv<int32_t>(c->x[20] + 0x10), th = rdv<int32_t>(c->x[20] + 0x14);
    if (tw <= 0 || th <= 0 || static_cast<int64_t>(tw) * 9 <= static_cast<int64_t>(th) * 16) return;   // only a target wider than 16:9
    const uint64_t clear = vfn(cmd, kVfClearColor), viewport = vfn(cmd, kVfViewport), draw = vfn(cmd, kVfDraw);
    if (!clear || !viewport || !draw) return;
    // opaque black over the whole target (the scissor is the whole target here), from a colour below the guest's stack
    {
        const ::Ctx saved = *c;
        const uint64_t sp = (c->x[31] - 0x40) & ~0xfull;
        const float black[4] = {0.0f, 0.0f, 0.0f, 1.0f};
        std::memcpy(reinterpret_cast<void*>(sp), black, sizeof black);
        c->x[31] = sp;
        c->x[0] = cmd, c->x[1] = 0, c->x[2] = sp;
        dispatch_call(c, clear);
        *c = saved;
    }
    const int32_t inner = std::min(tw, static_cast<int32_t>(std::lround(th * 16.0 / 9.0)));
    const int32_t x = (tw - inner) / 2;
    call_keep(c, viewport, cmd, static_cast<uint32_t>(x), 0, static_cast<uint32_t>(inner), static_cast<uint32_t>(th));
    t_movie.sp = c->x[31];
    t_movie.w = tw;
    t_movie.h = th;
    if (first(kCMovie)) NXLOG_I(kTag, "ultrawide: movie on a %dx%d target: black bars, picture at x %d, %dx%d", tw, th, x, inner, th);
}

// Midhook in front of the tail call: the function's epilogue (0x1904c24..0x1904c4c), the draw as the tail call makes it, then the viewport
// back to the whole target; the draw's registers are what the caller gets.
int hook_movie_draw(::Ctx* c, uint64_t, void*) {
    const MovieCall mc = t_movie;
    t_movie = MovieCall();
    if (!mc.sp || mc.sp != c->x[31]) return 0;
    const uint64_t cmd = rdv<uint64_t>(c->x[19]);
    const uint64_t draw = vfn(cmd, kVfDraw), viewport = vfn(cmd, kVfViewport);
    if (!draw || !viewport) return 0;
    const uint64_t sp = c->x[31];
    c->x[20] = rdv<uint64_t>(sp + 0x50), c->x[19] = rdv<uint64_t>(sp + 0x58);
    c->x[25] = rdv<uint64_t>(sp + 0x20);
    c->x[22] = rdv<uint64_t>(sp + 0x40), c->x[21] = rdv<uint64_t>(sp + 0x48);
    c->x[24] = rdv<uint64_t>(sp + 0x30), c->x[23] = rdv<uint64_t>(sp + 0x38);
    c->x[29] = rdv<uint64_t>(sp + 0x10), c->x[30] = rdv<uint64_t>(sp + 0x18);
    c->x[31] = sp + 0x60;
    c->x[0] = cmd, c->x[1] = 3, c->x[2] = 0, c->x[3] = draw;
    dispatch_call(c, draw);
    call_keep(c, viewport, cmd, 0, 0, static_cast<uint32_t>(mc.w), static_cast<uint32_t>(mc.h));
    return 1;
}

}  // namespace

std::string wide_mode() {
    static const std::string mode = [] {   // read at start
        std::string m = config_get_str("fefw", "ultrawide", "auto");
        for (char& ch : m) ch = static_cast<char>(std::tolower(static_cast<unsigned char>(ch)));
        if (m == "0" || m == "false" || m == "no") m = "off";
        if (m == "1" || m == "true" || m == "yes" || m == "on") m = "auto";
        if (m != "off" && m != "auto") {
            NXLOG_W(kTag, "[fefw] ultrawide = %s is not known: auto", m.c_str());
            m = "auto";
        }
        return m;
    }();
    return mode;
}

std::string wide_hud_mode() {
    static const std::string mode = [] {   // read at start
        std::string m = config_get_str("fefw", "ultrawide_hud", "16:9");
        for (char& ch : m) ch = static_cast<char>(std::tolower(static_cast<unsigned char>(ch)));
        if (m == "off" || m == "0" || m == "false" || m == "no" || m == "16_9" || m == "16x9") m = "16:9";
        if (m == "21_9" || m == "21x9") m = "21:9";
        if (m == "full" || m == "auto" || m == "on" || m == "1" || m == "true" || m == "yes") m = "wide";
        if (m != "16:9" && m != "21:9" && m != "wide") {
            NXLOG_W(kTag, "[fefw] ultrawide_hud = %s is not known: 16:9", m.c_str());
            m = "16:9";
        }
        return m;
    }();
    return mode;
}

float wide_hud_k(float out_k, const std::string& hud_mode) {
    if (!(out_k > 1.0f)) return 1.0f;
    if (hud_mode == "wide") return out_k;
    if (hud_mode == "21:9") return std::min(out_k, kHud21By9MaxK);
    return 1.0f;
}

bool wide_aspect(int w, int h) { return w > 0 && h > 0 && static_cast<double>(w) * 9.0 > static_cast<double>(h) * 16.0 * 1.01; }

void wide_install(uint64_t base, int out_w, int out_h) {
    Wide& w = ws();
    if (w.active || !wide_aspect(out_w, out_h)) return;
    w.base = base;
    w.out_w = out_w;
    w.out_h = out_h;
    w.k = static_cast<float>(static_cast<double>(out_w) * 9.0 / (static_cast<double>(out_h) * 16.0));
    w.inv_k = 1.0f / w.k;
    w.ui_scale = fbits(static_cast<float>(1.0 / (960.0 * static_cast<double>(w.k))));
    w.cam_aspect_num = static_cast<float>(9.0 * out_w / out_h);
    w.active = true;
    // [fefw] ultrawide_skip (debug): a comma-separated list of hook groups to leave out: camera, ui, backdrop, scissor, markers, fx, fxclip,
    // movie, statgraph, maproutes, hud
    std::string skip = "," + config_get_str("fefw", "ultrawide_skip", "") + ",";
    skip.erase(std::remove(skip.begin(), skip.end(), ' '), skip.end());
    auto on = [&](const char* g) { return skip.find(std::string(",") + g + ",") == std::string::npos; };
    const std::string hm = on("hud") ? wide_hud_mode() : "16:9";
    w.hud_k = wide_hud_k(w.k, hm);
    w.hud_delta = 960.0f * (w.hud_k - 1.0f);
    w.hud_mode = hm == "wide" ? "wide" : hm == "21:9" ? "21:9" : "16:9";
    w.hud_enabled = w.hud_delta > 0.5f;
    w.hud_log_all = config_get_bool("fefw", "ultrawide_hud_log", false);
    auto add = [&](uint64_t off, InlineHookFn fn) { w.hooks.push_back(hook_add_inline(base + off, fn)); };
    if (on("camera")) add(kCameraUpdate, &hook_camera);
    if (on("ui")) add(kProjSet, &hook_projection);
    if (on("backdrop")) {
        add(kPictureCalc, &hook_picture_calc);
    }
    if (on("scissor")) add(kScissor, &hook_scissor);
    if (on("markers")) {
        for (uint64_t off : kMarkersS1) add(off, &hook_marker_s1);
        add(kMarkerS2, &hook_marker_s2);
        add(kEdgeMarker, &hook_edge_marker);
        add(kSpotCull, &hook_spot_cull);
        add(kSpotCull2, &hook_spot_cull2);
        for (uint64_t off : kRouteXTests) add(off, &hook_spot_cull2);   // the same squeeze of s0 for the two compares
        add(kRouteBounds, &hook_route_bounds);
    }
    if (on("statgraph")) add(kStatGraph, &hook_stat_graph);
    if (on("maproutes")) {
        add(kDotsStart, &hook_dots_start);
        add(kDotsEnd, &hook_dots_end);
        add(kLinesStart, &hook_lines_start);
        add(kLinesEnd, &hook_lines_end);
    }
    if (on("fx")) add(kFxOrtho, &hook_fx_ortho);
    if (on("fx") && on("fxclip")) {
        add(kFxScissor1, &hook_fx_scissor);
        add(kFxScissor2, &hook_fx_scissor);
        add(kFxEnd, &hook_fx_end);
    }
    if (on("movie")) {
        add(kMovieTarget, &hook_movie_target);
        w.hooks.push_back(hook_add_mid(base + kMovieDraw, &hook_movie_draw));
    }
    const int hud_px = static_cast<int>(std::lround(out_h * 16.0 / 9.0 * static_cast<double>(w.hud_k)));
    NXLOG_I(kTag, "ultrawide: output %dx%d (%.3f:1, %.4fx 16:9): wider camera, menus / movies / 2D effects in the centred %dx%d, HUD %s (%dx%d), %zu hooks "
                  "(sites after Kompas9's ultrawide patch)",
            out_w, out_h, static_cast<double>(out_w) / out_h, w.k, static_cast<int>(std::lround(out_h * 16.0 / 9.0)), out_h,
            w.hud_mode, hud_px, out_h, w.hooks.size());
}

void wide_output_fitted(int out_w, int out_h) {
    Wide& w = ws();
    if (!w.active) return;
    w.out_w = out_w;   // k and the camera aspect stay: the shape is the same
    w.out_h = out_h;
}

void wide_remove() {
    Wide& w = ws();
    for (uint32_t id : w.hooks)
        if (id) hook_remove(id);
    w.hooks.clear();
    w.active = false;
    w.hud_enabled = false;
    w.hud_k = 1.0f;
    w.hud_delta = 0.0f;
    w.hud_mode = "16:9";
}

WideInfo wide_info() {
    const Wide& w = ws();
    WideInfo i;
    i.active = w.active;
    i.out_w = w.out_w;
    i.out_h = w.out_h;
    i.k = w.k;
    i.hud_k = w.hud_k;
    i.hud_mode = w.hud_mode;
    for (int n = 0; n < kCCount; ++n) {
        i.counts[n] = w.count[n].load(std::memory_order_relaxed);
        i.names[n] = kCounterNames[n];
    }
    return i;
}

bool wide_apply_hud_layout_for_test(const char* layout_name, uint64_t root_pane, float hud_delta) {
    return apply_hud_layout(layout_name, root_pane, hud_delta);
}

bool wide_load_hook_for_test(::Ctx* c, uint64_t module_base, float hud_delta) {
    if (!c) return false;
    Wide w;
    w.base = module_base;
    w.hud_delta = hud_delta;
    w.hud_enabled = hud_delta > 0.5f;
    w.hud_mode = "test";
    return maybe_widen_hud_on_load(c, w);
}

bool wide_sync_minimap_for_test(uint64_t scissor_pane, float hud_delta) {
    return sync_hub_minimap(scissor_pane, hud_delta);
}

}  // namespace nxrt::games::fefw
