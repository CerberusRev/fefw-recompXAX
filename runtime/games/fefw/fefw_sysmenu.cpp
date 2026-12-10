// SPDX-License-Identifier: GPL-3.0-or-later
// System menu hook and item layout adapted from Obelisk Chamber (PRs #20 and #107).
#include "fefw_game.h"

#include <cstdint>
#include <cstring>

#include <windows.h>

#include "nxrt/abi.h"
#include "nxrt/config.h"
#include "nxrt/dispatch.h"
#include "nxrt/log.h"
#include "nxrt/memory.h"
#include "nxrt/play.h"

namespace nxrt::games::fefw {
namespace {
constexpr const char* kTag = "fefw.sysmenu";

// Offsets in the update 131072 main module and the menu objects it creates.
constexpr uint64_t kSystemACall = 0x188b930, kAllocate = 0x652310, kAddItem = 0x1714cc0, kHeapGot = 0x2169fa8;
constexpr uint64_t kVtSystem = 0x2127818, kVtMouseGuide = 0x2128ee8, kVtExitTitle = 0x2129828;
constexpr int kSlots = 71, kSlotGetText = 2, kSlotACall = 25, kSlotDecideSe = 41;
constexpr uint64_t kItemBytes = 0x90, kItemMenu = 8, kItemFlags = 0x50, kItemReady = 0x52;
constexpr uint64_t kMenuRoot = 0x98, kProcChild = 0x28, kMenuItems = 0xe8, kVisibleItems = 0x100;
constexpr uint32_t kOpenedSubMenu = 10;

uint64_t g_base = 0, g_system_thunk = 0;
bool g_checked = false;
uint64_t g_options_vt[2 + kSlots] = {}, g_quit_vt[2 + kSlots] = {};  // RTTI header followed by the virtual functions

template <class T> T read(uint64_t address) {
    T value{};
    if (address && mem::is_mapped(address, sizeof(T))) std::memcpy(&value, reinterpret_cast<const void*>(address), sizeof(T));
    return value;
}

template <class T> void write(uint64_t address, T value) { std::memcpy(reinterpret_cast<void*>(address), &value, sizeof(T)); }

bool replace_slot(uint64_t slot, uint64_t target) {
    void* address = reinterpret_cast<void*>(slot);
    DWORD protection;
    if (!VirtualProtect(address, sizeof(target), PAGE_READWRITE, &protection)) return false;
    write(slot, target);
    DWORD unused;
    if (!VirtualProtect(address, sizeof(target), protection, &unused)) NXLOG_W(kTag, "could not restore System vtable page protection");
    return true;
}

uint64_t call(::Ctx* c, uint64_t fn, uint64_t a0, uint64_t a1 = 0, uint64_t a2 = 0, uint64_t a3 = 0) {
    const ::Ctx saved = *c;
    c->x[0] = a0;
    c->x[1] = a1;
    c->x[2] = a2;
    c->x[3] = a3;
    dispatch_call(c, fn);
    const uint64_t result = c->x[0];
    *c = saved;
    return result;
}

void move_after_options(uint64_t vector, uint64_t item) {
    const uint64_t begin = read<uint64_t>(vector), end = read<uint64_t>(vector + 8);
    if (end <= begin || end - begin <= 2 * sizeof(item) || (end - begin) % sizeof(item) ||
        !mem::is_mapped(begin, end - begin) || read<uint64_t>(end - sizeof(item)) != item) return;
    auto* items = reinterpret_cast<uint64_t*>(begin);
    std::memmove(items + 2, items + 1, end - begin - 2 * sizeof(item));
    items[1] = item;
}

uint64_t add_item(::Ctx* c, uint64_t menu, uint64_t heap, const uint64_t* vtable) {
    const uint64_t item = call(c, g_base + kAllocate, heap, kItemBytes, 16, 0);
    if (!item || !mem::is_mapped(item, kItemBytes)) return 0;
    std::memset(reinterpret_cast<void*>(item), 0, kItemBytes);
    write(item, reinterpret_cast<uint64_t>(vtable));
    write<uint16_t>(item + kItemFlags, 0x0101);  // active and visible
    write<uint8_t>(item + kItemReady, 1);
    call(c, g_base + kAddItem, menu, item);
    return item;
}

void add_entries(::Ctx* c, uint64_t system_item) {
    const uint64_t menu = read<uint64_t>(system_item + kItemMenu);
    if (!menu) return;
    const uint64_t root = read<uint64_t>(menu + kMenuRoot);
    const uint64_t sub = read<uint64_t>((root ? root : menu) + kProcChild);
    const uint64_t begin = read<uint64_t>(sub + kMenuItems), end = read<uint64_t>(sub + kMenuItems + 8);
    // The game's new child should end in Return to Title. Leave any other menu alone.
    if (!sub || !begin || end <= begin || (end - begin) % 8 ||
        read<uint64_t>(read<uint64_t>(end - 8)) != g_base + kVtExitTitle) {
        static bool logged = false;
        if (!logged) NXLOG_W(kTag, "unexpected System submenu layout; skipping the runtime entries");
        logged = true;
        return;
    }
    const uint64_t heap = read<uint64_t>(read<uint64_t>(g_base + kHeapGot));
    if (!heap) return;
    if (const uint64_t options = add_item(c, sub, heap, &g_options_vt[2])) {
        move_after_options(sub + kMenuItems, options);
        move_after_options(sub + kVisibleItems, options);
    }
    add_item(c, sub, heap, &g_quit_vt[2]);
}

void system_acall(::Ctx* c) {
    const uint64_t item = c->x[0], lr = c->x[30], fn = c->fn;
    dispatch_call(c, g_base + kSystemACall);
    c->x[30] = lr;
    c->fn = fn;
    if (static_cast<uint32_t>(c->x[0]) == kOpenedSubMenu) add_entries(c, item);
}

void options_text(::Ctx* c) { c->x[0] = reinterpret_cast<uint64_t>("Recomp Options"); }
void quit_text(::Ctx* c) { c->x[0] = reinterpret_cast<uint64_t>("Quit Game"); }

void activate(::Ctx* c, bool quit) {
    const uint64_t item = c->x[0];
    if (read<uint8_t>(item + kItemReady) != 1 || !(quit ? menu_ask_quit() : play::open_settings_menu() != 0)) {
        c->x[0] = 1;
        return;
    }
    call(c, g_options_vt[2 + kSlotDecideSe], item);
    c->x[0] = 0;  // keep the native menu open under the overlay
}

void options_acall(::Ctx* c) { activate(c, false); }
void quit_acall(::Ctx* c) { activate(c, true); }
}  // namespace

void sysmenu_install(uint64_t base) {
    if (config_get_bool("fefw", "system_menu_entry", true)) g_base = base;
}

void sysmenu_remove() {
    if (g_system_thunk) {
        const uint64_t slot = g_base + kVtSystem + kSlotACall * 8;
        if (read<uint64_t>(slot) == g_system_thunk && !replace_slot(slot, g_base + kSystemACall)) {
            NXLOG_W(kTag, "could not restore the System menu hook");
            return;
        }
    }
    g_system_thunk = 0;
    g_base = 0;
    g_checked = false;
}

void sysmenu_frame() {
    if (!g_base || g_checked) return;
    const uint64_t slot = g_base + kVtSystem + kSlotACall * 8;
    const uint64_t current = read<uint64_t>(slot);
    if (!current) return;  // the guest image has not been relocated yet
    g_checked = true;
    const uint64_t source = g_base + kVtMouseGuide - 16;
    if (current != g_base + kSystemACall || !fn_lookup(current) || !fn_lookup(g_base + kAllocate) ||
        !fn_lookup(g_base + kAddItem) || !mem::is_mapped(source, sizeof(g_options_vt))) {
        NXLOG_W(kTag, "unsupported System menu layout; skipping the runtime entries");
        return;
    }
    std::memcpy(g_options_vt, reinterpret_cast<const void*>(source), sizeof(g_options_vt));
    for (int i = 0; i < kSlots; ++i) {
        if (fn_lookup(g_options_vt[2 + i])) continue;
        NXLOG_W(kTag, "System menu item vtable slot %d is unavailable; skipping the runtime entries", i);
        return;
    }
    std::memcpy(g_quit_vt, g_options_vt, sizeof(g_options_vt));
    g_options_vt[2 + kSlotGetText] = hle_register("fefw.sysmenu.options_text", options_text);
    g_options_vt[2 + kSlotACall] = hle_register("fefw.sysmenu.options_acall", options_acall);
    g_quit_vt[2 + kSlotGetText] = hle_register("fefw.sysmenu.quit_text", quit_text);
    g_quit_vt[2 + kSlotACall] = hle_register("fefw.sysmenu.quit_acall", quit_acall);
    const uint64_t thunk = hle_register("fefw.sysmenu.system_acall", system_acall);
    if (!thunk || !replace_slot(slot, thunk)) {
        NXLOG_W(kTag, "could not install the System menu hook");
        return;
    }
    g_system_thunk = thunk;
    NXLOG_I(kTag, "System menu hooked for Recomp Options and Quit Game");
}
}  // namespace nxrt::games::fefw
