// SPDX-License-Identifier: GPL-3.0-or-later
// Ultrawide HUD width calculation, curated layout pane shifting / parent-edge anchoring, and Hub_MiniMap corner-vs-centre sync.
#include <cmath>
#include <cstdint>
#include <cstring>

#include "fefw_game.h"
#include "nxrt/abi.h"
#include "test_framework.h"

NXTEST_GROUP(fefw_wide)

namespace {

using namespace nxrt::games::fefw;

// Synthetic nn::ui2d::Pane matching the exact offsets fefw_wide.cpp reads/writes (verified against main).
struct alignas(16) FakePane {
    uint8_t raw[0xd0] = {};

    FakePane(const char* name, float tx = 0.0f, float w = 30.0f, float h = 40.0f) {
        // Initialize intrusive child-list sentinel (+0x20: prev, +0x28: next) to point to itself.
        const uint64_t sentinel = addr() + 0x20;
        wr64(0x20, sentinel);
        wr64(0x28, sentinel);
        set_tx(tx);
        set_size(w, h);
        std::strncpy(reinterpret_cast<char*>(raw + 0xb0), name, 24);
    }

    uint64_t addr() const { return reinterpret_cast<uint64_t>(raw); }
    void wr64(size_t off, uint64_t v) { std::memcpy(raw + off, &v, 8); }
    uint64_t rd64(size_t off) const { uint64_t v; std::memcpy(&v, raw + off, 8); return v; }
    void wrf(size_t off, float v) { std::memcpy(raw + off, &v, 4); }
    float rdf(size_t off) const { float v; std::memcpy(&v, raw + off, 4); return v; }

    float tx() const { return rdf(0x30); }
    void set_tx(float v) { wrf(0x30, v); }
    float w() const { return rdf(0x50); }
    void set_size(float w, float h) { wrf(0x50, w); wrf(0x54, h); }
    uint8_t flag() const { return raw[0x58]; }
    void set_flag(uint8_t f) { raw[0x58] = f; }
    uint8_t base() const { return raw[0x5b]; }
    uint8_t parent_h() const { return (raw[0x5b] >> 4) & 3; }

    // Appends child to this pane's intrusive child list (+0x20 sentinel, child node at child + 0x08).
    void add_child(FakePane& child) {
        const uint64_t sentinel = addr() + 0x20;
        const uint64_t tail = rd64(0x20);
        const uint64_t node = child.addr() + 0x08;
        child.wr64(0x18, addr());     // m_pParent
        child.wr64(0x08, tail);       // node->prev
        child.wr64(0x10, sentinel);   // node->next
        // link old tail->next = node (sentinel + 8 is head when list was empty)
        std::memcpy(reinterpret_cast<void*>(tail + 8), &node, 8);
        wr64(0x20, node);             // sentinel->prev = node
    }
};

bool near(float a, float b, float eps = 1e-3f) { return std::fabs(a - b) <= eps; }

// Synthetic libc++ std::string (little-endian default ABI: 24 bytes; LSB of byte 0 == 0 for SSO <= 22 bytes, == 1 for long).
struct alignas(8) FakeLibcxxString {
    uint8_t raw[24] = {};

    void set_short(const char* s) {
        std::memset(raw, 0, sizeof raw);
        const size_t n = std::strlen(s);
        raw[0] = static_cast<uint8_t>(n << 1);
        if (n <= 22) std::memcpy(raw + 1, s, n);
    }

    void set_long(const char* buf, uint64_t len) {
        std::memset(raw, 0, sizeof raw);
        const uint64_t cap_tag = (len + 16) | 1ull;
        const uint64_t ptr = reinterpret_cast<uint64_t>(buf);
        std::memcpy(raw + 0, &cap_tag, 8);
        std::memcpy(raw + 8, &len, 8);
        std::memcpy(raw + 16, &ptr, 8);
    }
};

uint64_t hud_counter_value() {
    const WideInfo wi = wide_info();
    for (int i = 0; i < WideInfo::kCounters; ++i) {
        if (wi.names[i] && std::strcmp(wi.names[i], "wide HUD") == 0) return wi.counts[i];
    }
    return 0;
}

}  // namespace

NXTEST(hud_k_spans) {
    // 16:9 mode always stays at 1.0 regardless of output width.
    CHECK(near(wide_hud_k(1.0f, "16:9"), 1.0f));
    CHECK(near(wide_hud_k(1.34375f, "16:9"), 1.0f));
    CHECK(near(wide_hud_k(2.0f, "16:9"), 1.0f));

    // 21:9 mode fills 2560x1080 (k=4/3) and 3440x1440 (k=43/32), and caps 5120x1440 (k=2) to 43/32.
    CHECK(near(wide_hud_k(1.0f, "21:9"), 1.0f));
    CHECK(near(wide_hud_k(2560.0f * 9.0f / (1080.0f * 16.0f), "21:9"), 4.0f / 3.0f));
    CHECK(near(wide_hud_k(3440.0f * 9.0f / (1440.0f * 16.0f), "21:9"), 43.0f / 32.0f));
    CHECK(near(wide_hud_k(5120.0f * 9.0f / (1440.0f * 16.0f), "21:9"), 43.0f / 32.0f));

    // wide mode follows the full output aspect ratio.
    CHECK(near(wide_hud_k(1.34375f, "wide"), 1.34375f));
    CHECK(near(wide_hud_k(2.0f, "wide"), 2.0f));
}

NXTEST(single_corner_root_shifts_and_non_hud_stays_16_9) {
    constexpr float kDelta = 330.0f;   // 3440x1440: 960 * (43/32 - 1) = 330

    // Left-corner gameplay HUDs shift RootPane left and mark dirty (0x10).
    for (const char* name : {"Common_Schedule", "Battle_UnitInfoSimple", "Battle_TerrainInfo", "Battle_CmdBtl_Footer"}) {
        FakePane root("RootPane", 0.0f, 1920.0f, 1080.0f);
        CHECK_MSG(wide_apply_hud_layout_for_test(name, root.addr(), kDelta), name);
        CHECK_MSG(near(root.tx(), -kDelta), name);
        CHECK_MSG((root.flag() & 0x10) != 0, name);
    }

    // Right-corner gameplay HUDs shift RootPane right and mark dirty (0x10).
    for (const char* name : {"Common_Footer", "Common_FastForward", "Common_IconSave", "Battle_Counter", "Hub_MiniMap"}) {
        FakePane root("RootPane", 0.0f, 1920.0f, 1080.0f);
        CHECK_MSG(wide_apply_hud_layout_for_test(name, root.addr(), kDelta), name);
        CHECK_MSG(near(root.tx(), +kDelta), name);
        CHECK_MSG((root.flag() & 0x10) != 0, name);
    }

    // Non-HUD layouts (menus, dialogue, title, stat sheets) must remain untouched.
    for (const char* name : {"Common_Talk", "Title", "Common_SystemMenu_Top", "Common_UnitInfoFull", "Battle_BattleInfo"}) {
        FakePane root("RootPane", 0.0f, 1920.0f, 1080.0f);
        CHECK_MSG(!wide_apply_hud_layout_for_test(name, root.addr(), kDelta), name);
        CHECK_MSG(near(root.tx(), 0.0f), name);
        CHECK_MSG(near(root.w(), 1920.0f), name);
    }
}

NXTEST(multi_corner_static_layouts) {
    constexpr float kDelta = 330.0f;

    // Common_Header: N_Bg stays centred (for backdrop widening), N_Root shifts -delta, A_Stock shifts +2*delta (net +delta).
    {
        FakePane root("RootPane", 0.0f, 1920.0f, 1080.0f);
        FakePane n_bg("N_Bg", 0.0f);
        FakePane n_root("N_Root", -910.0f);
        FakePane a_title("A_Title", 0.0f);
        FakePane a_stock("A_Stock", 1829.0f);
        root.add_child(n_bg);
        root.add_child(n_root);
        n_root.add_child(a_title);
        n_root.add_child(a_stock);

        CHECK(wide_apply_hud_layout_for_test("Common_Header", root.addr(), kDelta));
        CHECK(near(root.tx(), 0.0f));
        CHECK(near(root.w(), 1920.0f));
        CHECK(near(n_bg.tx(), 0.0f));
        CHECK(near(n_root.tx(), -910.0f - kDelta));
        CHECK(near(a_title.tx(), 0.0f));
        CHECK(near(n_root.tx() + a_stock.tx(), -910.0f + 1829.0f + kDelta));
    }

    // Battle_CmdBtl_UI: N_Enemy & L_Corps left, A_Help right, N_DestinationBar centred.
    {
        FakePane root("RootPane", 0.0f, 1920.0f, 1080.0f);
        FakePane n_enemy("N_Enemy", -760.0f);
        FakePane a_help("A_Help", 532.0f);
        FakePane l_corps("L_Corps", -923.0f);
        FakePane n_dest("N_DestinationBar", 0.0f);
        root.add_child(n_enemy);
        root.add_child(a_help);
        root.add_child(l_corps);
        root.add_child(n_dest);

        CHECK(wide_apply_hud_layout_for_test("Battle_CmdBtl_UI", root.addr(), kDelta));
        CHECK(near(root.tx(), 0.0f));
        CHECK(near(n_enemy.tx(), -760.0f - kDelta));
        CHECK(near(l_corps.tx(), -923.0f - kDelta));
        CHECK(near(a_help.tx(), 532.0f + kDelta));
        CHECK(near(n_dest.tx(), 0.0f));
    }

    // Gmap_UI: L_Corps left, L_MiniMap right; world-projected N_Spot/N_Unit/N_Command stay unshifted.
    {
        FakePane root("RootPane", 0.0f, 1920.0f, 1080.0f);
        FakePane n_spot("N_Spot", 0.0f);
        FakePane l_corps("L_Corps", -960.0f);
        FakePane l_minimap("L_MiniMap", 816.6f);
        root.add_child(n_spot);
        root.add_child(l_corps);
        root.add_child(l_minimap);

        CHECK(wide_apply_hud_layout_for_test("Gmap_UI", root.addr(), kDelta));
        CHECK(near(n_spot.tx(), 0.0f));
        CHECK(near(l_corps.tx(), -960.0f - kDelta));
        CHECK(near(l_minimap.tx(), 816.6f + kDelta));
    }

    // Battle_SkillInfo: N_IO/A_L left, N_IO/A_R right.
    {
        FakePane root("RootPane", 0.0f, 1920.0f, 1080.0f);
        FakePane n_io("N_IO", 0.0f);
        FakePane a_l("A_L", -960.0f);
        FakePane a_r("A_R", 960.0f);
        root.add_child(n_io);
        n_io.add_child(a_l);
        n_io.add_child(a_r);

        CHECK(wide_apply_hud_layout_for_test("Battle_SkillInfo", root.addr(), kDelta));
        CHECK(near(a_l.tx(), -960.0f - kDelta));
        CHECK(near(a_r.tx(), 960.0f + kDelta));
    }
}

NXTEST(animated_detail_uses_parent_origin) {
    constexpr float kDelta = 960.0f;   // 32:9 (k = 2.0)
    FakePane root("RootPane", 0.0f, 1920.0f, 1080.0f);
    FakePane bg_left("BgLeft", -960.0f);
    FakePane left("Left", -16.0f);
    FakePane bg_right("BgRight", 960.0f);
    FakePane right("Right", 692.0f);
    bg_left.raw[0x5b] = 0x05;    // self = LT, parent = CC
    bg_right.raw[0x5b] = 0x0a;   // self = RB, parent = CC
    root.add_child(bg_left);
    root.add_child(left);
    root.add_child(bg_right);
    root.add_child(right);

    CHECK(wide_apply_hud_layout_for_test("Battle_UnitInfoDetail", root.addr(), kDelta));
    CHECK(near(root.tx(), 0.0f));
    CHECK(near(root.w(), 2.0f * kDelta));
    // Left panes get parent_h = 1 (-0.5 * RootPane.w = -delta), preserving self origin bits (0..3).
    CHECK(bg_left.parent_h() == 1);
    CHECK((bg_left.base() & 0x0f) == 0x05);
    CHECK(left.parent_h() == 1);
    CHECK(near(left.tx(), -16.0f));   // local translate untouched; offset survives .bflan keyframes
    // Right panes get parent_h = 2 (+0.5 * RootPane.w = +delta), preserving self origin bits (0..3).
    CHECK(bg_right.parent_h() == 2);
    CHECK((bg_right.base() & 0x0f) == 0x0a);
    CHECK(right.parent_h() == 2);
    CHECK(near(right.tx(), 692.0f));

    // Common_MiniMap (standalone battle minimap): RootPane->m_Translate is overwritten by C++ (0x191d28c),
    // so RootPane->m_Size.x = 2 * delta and N_Map uses parent_h = 2 (Right).
    FakePane mm_root("RootPane", 0.0f, 1920.0f, 1080.0f);
    FakePane n_map("N_Map", 0.0f);
    mm_root.add_child(n_map);
    CHECK(wide_apply_hud_layout_for_test("Common_MiniMap", mm_root.addr(), kDelta));
    CHECK(near(mm_root.tx(), 0.0f));
    CHECK(near(mm_root.w(), 2.0f * kDelta));
    CHECK(n_map.parent_h() == 2);
    CHECK((n_map.flag() & 0x10) != 0);
}

NXTEST(hub_minimap_dynamic_corner_vs_centre_sync) {
    constexpr float kDelta = 330.0f;
    FakePane root("RootPane", 0.0f, 1920.0f, 1080.0f);
    FakePane n_top("N_Top", 760.0f);
    FakePane s_scissor("S_Scissor", 0.0f);
    root.add_child(n_top);
    n_top.add_child(s_scissor);

    // Load shifts RootPane right for initial corner HUD mode.
    CHECK(wide_apply_hud_layout_for_test("Hub_MiniMap", root.addr(), kDelta));
    CHECK(near(root.tx(), kDelta));
    root.set_flag(0);
    // In corner mode (N_Top.x = 760 > 100), sync is a no-op.
    CHECK(!wide_sync_minimap_for_test(s_scissor.addr(), kDelta));
    CHECK(near(root.tx(), kDelta));

    // Enlarged / centred minimap mode (N_Top.x = 0): sync snaps RootPane back to 0 and marks dirty.
    n_top.set_tx(0.0f);
    CHECK(wide_sync_minimap_for_test(s_scissor.addr(), kDelta));
    CHECK(near(root.tx(), 0.0f));
    CHECK((root.flag() & 0x10) != 0);

    // Back to corner mode (N_Top.x = 760): sync restores +delta.
    n_top.set_tx(760.0f);
    root.set_flag(0);
    CHECK(wide_sync_minimap_for_test(s_scissor.addr(), kDelta));
    CHECK(near(root.tx(), kDelta));
    CHECK((root.flag() & 0x10) != 0);

    // Embedded Parts instance (RootPane has a non-null parent, e.g. Hub_FastTravel): must NOT be touched.
    FakePane outer_parts("L_MiniMap", 0.0f);
    FakePane part_root("RootPane", 0.0f, 1920.0f, 1080.0f);
    FakePane part_top("N_Top", 760.0f);
    FakePane part_scissor("S_Scissor", 0.0f);
    outer_parts.add_child(part_root);
    part_root.add_child(part_top);
    part_top.add_child(part_scissor);
    CHECK(!wide_sync_minimap_for_test(part_scissor.addr(), kDelta));
    CHECK(near(part_root.tx(), 0.0f));
}

NXTEST(load_hook_parses_short_long_names_and_checks_caller) {
    constexpr uint64_t kBase = 0x7100000000ull;
    constexpr uint64_t kLayoutLoadProjRet = 0x1389e9cull;
    constexpr float kDelta = 330.0f;

    // Synthetic layout wrapper (RootPane pointer at +0xb0, DrawInfo passed in x0 at +0x100) and Layout::Load stack frame (name at x29 - 0x30).
    alignas(16) uint8_t wrapper[0x120] = {};
    alignas(16) uint8_t stack_frame[0x60] = {};
    auto make_ctx = [&](FakePane& root, const FakeLibcxxString& name, uint64_t lr_val) {
        const uint64_t root_addr = root.addr();
        std::memcpy(wrapper + 0xb0, &root_addr, 8);
        std::memcpy(stack_frame, name.raw, sizeof name.raw);
        ::Ctx c = {};
        c.x[0] = reinterpret_cast<uint64_t>(wrapper) + 0x100;
        c.x[29] = reinterpret_cast<uint64_t>(stack_frame) + 0x30;
        c.x[30] = lr_val;
        return c;
    };

    // 1. Short SSO .bflyt name (len 17 <= 22) from Layout::Load shifts Hub_MiniMap right and increments the wide HUD counter.
    {
        FakePane root("RootPane", 0.0f, 1920.0f, 1080.0f);
        FakeLibcxxString s;
        s.set_short("Hub_MiniMap.bflyt");
        ::Ctx c = make_ctx(root, s, kBase + kLayoutLoadProjRet);
        const uint64_t before = hud_counter_value();
        CHECK(wide_load_hook_for_test(&c, kBase, kDelta));
        CHECK(near(root.tx(), +kDelta));
        CHECK((root.flag() & 0x10) != 0);
        CHECK(hud_counter_value() == before + 1);
    }

    // 2. Long heap .bflyt name (len 27 > 22) strips .bflyt and shifts Battle_UnitInfoSimple left.
    {
        FakePane root("RootPane", 0.0f, 1920.0f, 1080.0f);
        const char long_name[] = "Battle_UnitInfoSimple.bflyt";
        FakeLibcxxString s;
        s.set_long(long_name, std::strlen(long_name));
        ::Ctx c = make_ctx(root, s, kBase + kLayoutLoadProjRet);
        const uint64_t before = hud_counter_value();
        CHECK(wide_load_hook_for_test(&c, kBase, kDelta));
        CHECK(near(root.tx(), -kDelta));
        CHECK((root.flag() & 0x10) != 0);
        CHECK(hud_counter_value() == before + 1);
    }

    // 3. Long heap .bflyt name for animated multi-corner Battle_UnitInfoDetail sets RootPane width and child parent_h_origin.
    {
        FakePane root("RootPane", 0.0f, 1920.0f, 1080.0f);
        FakePane left("Left", -16.0f);
        FakePane right("Right", 692.0f);
        root.add_child(left);
        root.add_child(right);
        const char long_name[] = "Battle_UnitInfoDetail.bflyt";
        FakeLibcxxString s;
        s.set_long(long_name, std::strlen(long_name));
        ::Ctx c = make_ctx(root, s, kBase + kLayoutLoadProjRet);
        CHECK(wide_load_hook_for_test(&c, kBase, kDelta));
        CHECK(near(root.tx(), 0.0f));
        CHECK(near(root.w(), 2.0f * kDelta));
        CHECK(left.parent_h() == 1);
        CHECK(right.parent_h() == 2);
    }

    // 4. Unrelated caller (wrong LR) must be ignored even when stack and wrapper hold a curated HUD layout.
    {
        FakePane root("RootPane", 0.0f, 1920.0f, 1080.0f);
        FakeLibcxxString s;
        s.set_short("Hub_MiniMap.bflyt");
        ::Ctx c = make_ctx(root, s, kBase + kLayoutLoadProjRet + 4);
        const uint64_t before = hud_counter_value();
        CHECK(!wide_load_hook_for_test(&c, kBase, kDelta));
        CHECK(near(root.tx(), 0.0f));
        CHECK(root.flag() == 0);
        CHECK(hud_counter_value() == before);
    }

    // 5. Non-HUD long .bflyt name from Layout::Load must stay untouched at 16:9.
    {
        FakePane root("RootPane", 0.0f, 1920.0f, 1080.0f);
        const char non_hud[] = "Common_SystemMenu_Top.bflyt";
        FakeLibcxxString s;
        s.set_long(non_hud, std::strlen(non_hud));
        ::Ctx c = make_ctx(root, s, kBase + kLayoutLoadProjRet);
        const uint64_t before = hud_counter_value();
        CHECK(!wide_load_hook_for_test(&c, kBase, kDelta));
        CHECK(near(root.tx(), 0.0f));
        CHECK(hud_counter_value() == before);
    }

    // 6. Malformed libc++ strings (empty SSO, invalid SSO length > 22, null long pointer, oversized long length) fail closed.
    {
        FakePane root("RootPane", 0.0f, 1920.0f, 1080.0f);
        FakeLibcxxString empty_sso;
        ::Ctx c = make_ctx(root, empty_sso, kBase + kLayoutLoadProjRet);
        CHECK(!wide_load_hook_for_test(&c, kBase, kDelta));

        FakeLibcxxString bad_sso;
        bad_sso.raw[0] = static_cast<uint8_t>(23u << 1);
        c = make_ctx(root, bad_sso, kBase + kLayoutLoadProjRet);
        CHECK(!wide_load_hook_for_test(&c, kBase, kDelta));

        FakeLibcxxString null_long;
        null_long.set_long(nullptr, 17);
        c = make_ctx(root, null_long, kBase + kLayoutLoadProjRet);
        CHECK(!wide_load_hook_for_test(&c, kBase, kDelta));

        const char long_name[] = "Battle_UnitInfoSimple.bflyt";
        FakeLibcxxString huge_long;
        huge_long.set_long(long_name, 300);
        c = make_ctx(root, huge_long, kBase + kLayoutLoadProjRet);
        CHECK(!wide_load_hook_for_test(&c, kBase, kDelta));
        CHECK(near(root.tx(), 0.0f));
    }

    // 7. Disabled HUD (delta == 0) is a no-op even for a valid caller and curated layout.
    {
        FakePane root("RootPane", 0.0f, 1920.0f, 1080.0f);
        FakeLibcxxString s;
        s.set_short("Hub_MiniMap.bflyt");
        ::Ctx c = make_ctx(root, s, kBase + kLayoutLoadProjRet);
        CHECK(!wide_load_hook_for_test(&c, kBase, 0.0f));
        CHECK(near(root.tx(), 0.0f));
    }
}
