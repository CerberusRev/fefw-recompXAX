// SPDX-License-Identifier: GPL-3.0-or-later
// Fire Emblem: Fortune's Weave: a Windows pointer of its own while the mouse points and clicks ([fefw] cursor, `game` by default).
//
// With [fefw] mouse_style = pc the Windows pointer is on screen over the maps and menus (fefw_mapmouse.cpp, fefw_menumouse.cpp), and the
// system's white arrow looks out of place over the game. This sets a small sword as the window's cursor once, at the first frame
// (platform::set_cursor_images, which SDL keeps while play mode shows and hides the pointer): its point at the top left is the hot spot,
// the blade runs down to the right at 45 degrees to a gold crossguard, a navy wrapped grip and a gold pommel. A thin dark outline goes
// round every part so it reads on light and dark ground, and a soft drop shadow lies under it.
//
// The picture is drawn here in code and is original: plain shapes on a 32-unit grid, nothing taken or traced from the game's files
// (LEGAL.md). The sword is laid out along its own axis (u from the point toward the pommel, v across it):
//   blade      u 0 .. 24      a point that widens over its first 6 units, then a straight edge; two steel bevels (pale on the lit side,
//                             v < 0) meeting at a bright ridge
//   crossguard u 23.4 .. 25.6 a bar across, 6 units each way, gold, with a red diamond gem in the middle
//   grip       u 25 .. 31.4   navy with dark wraps
//   pommel     u 33           a gold disc
// Each pixel takes 4x4 samples. A sample's signed distance to the union of the parts (negative inside) puts it in the shadow, the outline
// (0 .. -kEdge) or a part; the part on top (crossguard, pommel, grip, blade) colours it, with a dark seam along that part's own edge so the
// parts stay apart. The cursor is made at 32, 48 and 64 pixels: SDL uses the first at 100 % display scale and picks among the others for
// 150 % and 200 % (and scales the nearest for other scales). The hot spot is the point, (2, 2) in grid units.
//
// [fefw] cursor = system keeps the system's arrow; with mouse_style = game the game draws its own cursor and nothing is set either.
#include <algorithm>
#include <cctype>
#include <cmath>
#include <cstdint>
#include <cstring>
#include <string>
#include <vector>

#include "fefw_game.h"
#include "nxrt/config.h"
#include "nxrt/log.h"
#include "nxrt/platform.h"

namespace nxrt::games::fefw {

namespace {

constexpr const char* kTag = "fefw-cursor";

struct Pt {
    float x, y;
};

// The parts in sword coordinates (u along the axis from the point, v across it), as outlines.
constexpr Pt kBlade[] = {{0.0f, 0.0f}, {6.0f, -2.7f}, {24.0f, -2.4f}, {24.0f, 2.4f}, {6.0f, 2.7f}};
constexpr Pt kGuard[] = {{23.4f, -6.0f}, {25.6f, -6.0f}, {25.6f, 6.0f}, {23.4f, 6.0f}};
constexpr Pt kGrip[] = {{25.0f, -1.8f}, {31.4f, -1.8f}, {31.4f, 1.8f}, {25.0f, 1.8f}};
constexpr Pt kPommel = {33.0f, 0.0f};
constexpr float kPommelR = 2.5f;
constexpr Pt kGem = {24.5f, 0.0f};             // the crossguard's gem, a diamond of this half-diagonal
constexpr float kGemR = 1.7f;
constexpr float kGuardRound = 0.8f;                // the crossguard's rounded corners
constexpr float kGrid = 32.0f;
constexpr float kTip = 2.0f;                       // the point on the image (x = y), grid units: the hot spot
constexpr float kEdge = 0.8f, kSeam = 0.55f;       // the outline's depth, and the dark seam inside each part, grid units
constexpr Pt kShadowOff = {1.1f, 1.5f};            // the shadow's offset and softness
constexpr float kShadowSoft = 1.6f, kShadowAlpha = 0.42f;

struct Rgba {
    float r, g, b, a;   // straight alpha, 0..1
};

Rgba mix(const Rgba& a, const Rgba& b, float t) {
    return {a.r + (b.r - a.r) * t, a.g + (b.g - a.g) * t, a.b + (b.b - a.b) * t, a.a + (b.a - a.a) * t};
}
Rgba rgb(int hex) { return {((hex >> 16) & 255) / 255.0f, ((hex >> 8) & 255) / 255.0f, (hex & 255) / 255.0f, 1.0f}; }
float clamp01(float v) { return std::min(1.0f, std::max(0.0f, v)); }
float smooth(float e0, float e1, float x) {
    const float t = clamp01((x - e0) / (e1 - e0));
    return t * t * (3.0f - 2.0f * t);
}

// Signed distance from p to a closed outline (negative inside).
template <size_t N>
float poly_distance(const Pt (&poly)[N], Pt p) {
    float best = 1e9f;
    bool inside = false;
    for (size_t i = 0, j = N - 1; i < N; j = i++) {
        const Pt a = poly[j], b = poly[i];
        if ((a.y > p.y) != (b.y > p.y) && p.x < a.x + (p.y - a.y) * (b.x - a.x) / (b.y - a.y)) inside = !inside;
        const float ex = b.x - a.x, ey = b.y - a.y;
        const float t = clamp01(((p.x - a.x) * ex + (p.y - a.y) * ey) / (ex * ex + ey * ey));
        best = std::min(best, std::hypot(p.x - (a.x + ex * t), p.y - (a.y + ey * t)));
    }
    return inside ? -best : best;
}

struct Parts {
    float blade, guard, grip, pommel;
    float all() const { return std::min(std::min(blade, guard), std::min(grip, pommel)); }
};

// The parts' distances at an image point (grid units).
Parts parts_at(Pt p) {
    constexpr float k = 0.70710678f;
    const float dx = p.x - kTip, dy = p.y - kTip;
    const Pt s = {(dx + dy) * k, (dy - dx) * k};   // u toward the bottom right, v toward the bottom left
    Parts d;
    d.blade = poly_distance(kBlade, s);
    d.guard = poly_distance(kGuard, s) - kGuardRound;
    d.grip = poly_distance(kGrip, s);
    d.pommel = std::hypot(s.x - kPommel.x, s.y - kPommel.y) - kPommelR;
    return d;
}

// The colour at one point (grid units), straight alpha.
Rgba sample(Pt p) {
    const Parts d = parts_at(p);
    const float all = d.all();
    if (all > 0.0f) {
        const float ds = parts_at({p.x - kShadowOff.x, p.y - kShadowOff.y}).all();
        return {0.02f, 0.02f, 0.05f, kShadowAlpha * (1.0f - smooth(-kShadowSoft, kShadowSoft, ds))};
    }
    if (all > -kEdge) return rgb(0x120c0a);
    constexpr float k = 0.70710678f;
    const float u = ((p.x - kTip) + (p.y - kTip)) * k, v = ((p.y - kTip) - (p.x - kTip)) * k;
    const Rgba seam = rgb(0x1a1210);
    if (d.guard < 0.0f) {
        if (d.guard > -kEdge - kSeam * 0.5f) return seam;
        // a red gem in the middle, gold around it, lit toward the point and the upper end of the bar
        const float gu = u - kGem.x, gv = v - kGem.y, gd = std::fabs(gu) + std::fabs(gv);
        if (gd < kGemR) {
            if (gd > kGemR - 0.5f) return seam;
            return gu + gv < -0.3f ? rgb(0xf06a5a) : rgb(0xa3202a);
        }
        const float t = clamp01((u - 23.4f) / 2.2f) * 0.6f + clamp01((v + 6.0f) / 12.0f) * 0.4f;
        return mix(rgb(0xf6d888), rgb(0x9a6a1c), t);
    }
    if (d.pommel < 0.0f) {
        if (d.pommel > -kEdge - kSeam * 0.5f) return seam;
        const float gx = p.x - kTip - (kPommel.x * k) + 0.7f, gy = p.y - kTip - (kPommel.x * k) + 0.7f;   // a highlight up-left of centre
        return mix(rgb(0xfbe6a6), rgb(0xa8741f), clamp01(std::hypot(gx, gy) / 2.6f));
    }
    if (d.grip < 0.0f) {
        if (d.grip > -kEdge - kSeam * 0.3f) return seam;
        // navy with diagonal wraps every 1.6 units
        const float w = std::fmod(u + v * 0.8f + 100.0f, 1.6f) / 1.6f;
        Rgba c = mix(rgb(0x3a56a0), rgb(0x16224a), clamp01((v + 1.8f) / 3.6f));
        return w < 0.28f ? mix(c, rgb(0x0a0f22), 0.6f) : c;
    }
    // the blade: two bevels meeting at a ridge, the lit one (v < 0) pale, the other a darker steel, a white line along the ridge, a
    // little darker toward the guard
    Rgba c = v < 0.0f ? mix(rgb(0xf2f5fa), rgb(0xc4ccd8), clamp01(-v / 2.7f)) : mix(rgb(0x8c97a8), rgb(0x5d6878), clamp01(v / 2.7f));
    const float ridge = 1.0f - smooth(0.0f, 0.4f, std::fabs(v));
    c = mix(c, rgb(0xffffff), 0.5f * ridge * clamp01((u - 2.5f) / 3.0f));
    return mix(c, rgb(0x4d5562), 0.2f * clamp01((u - 8.0f) / 16.0f));
}

// One image of `size` pixels a side, straight-alpha RGBA8.
std::vector<uint8_t> sword_image(int size) {
    std::vector<uint8_t> px(static_cast<size_t>(size) * size * 4);
    const float k = kGrid / static_cast<float>(size);   // grid units per pixel
    constexpr int kSs = 4;
    for (int y = 0; y < size; ++y) {
        for (int x = 0; x < size; ++x) {
            float r = 0, g = 0, b = 0, a = 0;   // premultiplied sum
            for (int sy = 0; sy < kSs; ++sy) {
                for (int sx = 0; sx < kSs; ++sx) {
                    const Rgba c = sample({(x + (sx + 0.5f) / kSs) * k, (y + (sy + 0.5f) / kSs) * k});
                    r += c.r * c.a, g += c.g * c.a, b += c.b * c.a, a += c.a;
                }
            }
            uint8_t* o = &px[(static_cast<size_t>(y) * size + x) * 4];
            const float n = kSs * kSs;
            o[3] = static_cast<uint8_t>(std::lround(clamp01(a / n) * 255.0f));
            const float inv = a > 1e-6f ? 1.0f / a : 0.0f;
            o[0] = static_cast<uint8_t>(std::lround(clamp01(r * inv) * 255.0f));
            o[1] = static_cast<uint8_t>(std::lround(clamp01(g * inv) * 255.0f));
            o[2] = static_cast<uint8_t>(std::lround(clamp01(b * inv) * 255.0f));
        }
    }
    return px;
}

}  // namespace

void cursor_frame() {
    static bool done = false;
    if (done) return;
    done = true;
    if (!pc_mouse_style()) return;
    std::string v = config_get_str("fefw", "cursor", "game");
    for (char& ch : v) ch = static_cast<char>(std::tolower(static_cast<unsigned char>(ch)));
    if (v == "system") return;
    constexpr int kSizes[] = {32, 48, 64};
    std::vector<uint8_t> images[3];
    const uint8_t* ptrs[3];
    for (int i = 0; i < 3; ++i) {
        images[i] = sword_image(kSizes[i]);
        ptrs[i] = images[i].data();
    }
    const int hot = static_cast<int>(std::lround(kTip * kSizes[0] / kGrid));
    const bool ok = platform::set_cursor_images(ptrs, kSizes, 3, hot, hot);
    NXLOG_I(kTag, "cursor: %s", ok ? "the game's sword (32/48/64 px)" : "failed, the system arrow stays");
}

}  // namespace nxrt::games::fefw
