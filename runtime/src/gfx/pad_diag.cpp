// SPDX-License-Identifier: GPL-3.0-or-later
// Controller diagnostics for the log (declarations in pad_diag.h).
#include "pad_diag.h"

#include <SDL3/SDL.h>
#include <windows.h>
#include <setupapi.h>
#include <xinput.h>

#include <cstdio>
#include <cwchar>
#include <iterator>
#include <string>
#include <vector>

#include "nxrt/log.h"

#pragma comment(lib, "setupapi.lib")

namespace nxrt::platform::pad_diag {
namespace {

constexpr const char* kTag = "pad";
constexpr size_t kValueShown = 160;   // Steam's ignore list runs to thousands of characters

const char* env(const char* name) { return SDL_GetEnvironmentVariable(SDL_GetEnvironment(), name); }

// Whether an SDL VID/PID list variable ("0x054c/0x0ce6,...") names this device.
bool listed(const char* variable, unsigned vid, unsigned pid) {
    const char* v = env(variable);
    if (!v) return false;
    char want[16];
    std::snprintf(want, sizeof want, "0x%04x/0x%04x", vid, pid);
    return SDL_strcasestr(v, want) != nullptr;
}

// The hardware id of a device path ("\\?\HID#VID_054C&PID_0CE6&IG_00#..." -> "VID_054C&PID_0CE6&IG_00"). What follows it can hold
// the controller's serial number, which does not belong in a log that gets posted.
std::string hardware_id(const char* path) {
    const std::string s = path ? path : "";
    const size_t a = s.find('#');
    if (a == std::string::npos) return "?";
    const size_t b = s.find('#', a + 1);
    return s.substr(a + 1, b == std::string::npos ? std::string::npos : b - a - 1);
}

void log_sdl_joysticks() {
    int n = 0;
    SDL_JoystickID* ids = SDL_GetJoysticks(&n);
    NXLOG_I(kTag, "SDL lists %d joystick(s)", ids ? n : 0);
    for (int i = 0; ids && i < n; ++i) {
        const SDL_JoystickID id = ids[i];
        const char* name = SDL_GetJoystickNameForID(id);
        NXLOG_I(kTag, "  SDL %u: \"%s\" %04x:%04x gamepad=%d", static_cast<unsigned>(id), name ? name : "unknown",
                SDL_GetJoystickVendorForID(id), SDL_GetJoystickProductForID(id), SDL_IsGamepad(id) ? 1 : 0);
    }
    SDL_free(ids);
}

// HID game controllers (generic desktop joystick or gamepad), and everything of Valve's: a Steam Deck's pad has other usages too.
void log_hid_devices() {
    UINT n = 0;
    if (GetRawInputDeviceList(nullptr, &n, sizeof(RAWINPUTDEVICELIST)) == static_cast<UINT>(-1)) {
        NXLOG_I(kTag, "the system's HID list is not available (error %lu)", GetLastError());
        return;
    }
    std::vector<RAWINPUTDEVICELIST> list(n);
    const UINT got = n ? GetRawInputDeviceList(list.data(), &n, sizeof(RAWINPUTDEVICELIST)) : 0;
    if (got == static_cast<UINT>(-1)) {
        NXLOG_I(kTag, "the system's HID list changed while being read");
        return;
    }
    int shown = 0;
    for (UINT i = 0; i < got; ++i) {
        if (list[i].dwType != RIM_TYPEHID) continue;
        RID_DEVICE_INFO info{};
        info.cbSize = sizeof info;
        UINT size = sizeof info;
        if (GetRawInputDeviceInfoA(list[i].hDevice, RIDI_DEVICEINFO, &info, &size) == static_cast<UINT>(-1)) continue;
        const unsigned vid = info.hid.dwVendorId, pid = info.hid.dwProductId;
        const bool controller = info.hid.usUsagePage == 1 && (info.hid.usUsage == 4 || info.hid.usUsage == 5);
        if (!controller && vid != 0x28DE) continue;
        char path[512] = {};
        UINT chars = sizeof path - 1;
        if (GetRawInputDeviceInfoA(list[i].hDevice, RIDI_DEVICENAME, path, &chars) == static_cast<UINT>(-1)) path[0] = '\0';
        NXLOG_I(kTag, "  system HID: %04x:%04x usage %u/%u %s ignore-list=%d except-list=%d", vid, pid,
                static_cast<unsigned>(info.hid.usUsagePage), static_cast<unsigned>(info.hid.usUsage), hardware_id(path).c_str(),
                listed("SDL_GAMECONTROLLER_IGNORE_DEVICES", vid, pid) ? 1 : 0,
                listed("SDL_GAMECONTROLLER_IGNORE_DEVICES_EXCEPT", vid, pid) ? 1 : 0);
        ++shown;
    }
    NXLOG_I(kTag, "the system offers %d HID game controller or Valve device(s)", shown);
}

void log_xinput_slots() {
    const int mask = xinput_slots();
    if (mask < 0) {
        NXLOG_I(kTag, "XInput is not available");
        return;
    }
    char slots[XUSER_MAX_COUNT + 1] = {};
    for (DWORD i = 0; i < XUSER_MAX_COUNT; ++i) slots[i] = (mask >> i & 1) ? '1' : '0';
    NXLOG_I(kTag, "XInput slots 0-3 connected: %s", slots);
}

}  // namespace

int xinput_slots() {
    // loaded here: nothing else in the runtime links XInput
    static const HMODULE dll = LoadLibraryA("xinput1_4.dll");
    using GetCapabilities = DWORD(WINAPI*)(DWORD, DWORD, XINPUT_CAPABILITIES*);
    const auto get = dll ? reinterpret_cast<GetCapabilities>(reinterpret_cast<void*>(GetProcAddress(dll, "XInputGetCapabilities"))) : nullptr;
    if (!get) return -1;
    int mask = 0;
    for (DWORD i = 0; i < XUSER_MAX_COUNT; ++i) {
        XINPUT_CAPABILITIES caps{};
        if (get(i, 0, &caps) == ERROR_SUCCESS) mask |= 1 << i;
    }
    return mask;
}

bool switch2_in_use(unsigned product) {
    wchar_t want[48];
    std::swprintf(want, std::size(want), L"USB\\VID_057E&PID_%04X&MI_01\\", product & 0xFFFFu);
    const HDEVINFO set = SetupDiGetClassDevsW(nullptr, L"USB", nullptr, DIGCF_ALLCLASSES | DIGCF_PRESENT);
    if (set == INVALID_HANDLE_VALUE) return false;
    bool in_use = false;
    SP_DEVINFO_DATA dev{};
    dev.cbSize = sizeof dev;
    for (DWORD i = 0; !in_use && SetupDiEnumDeviceInfo(set, i, &dev); ++i) {
        wchar_t id[256] = {};
        if (!SetupDiGetDeviceInstanceIdW(set, &dev, id, static_cast<DWORD>(std::size(id)), nullptr) ||
            _wcsnicmp(id, want, std::wcslen(want)) != 0)
            continue;
        // The interface's path is the instance id with '#' for '\', then the interface GUID WinUSB registered it under (the first
        // of DeviceInterfaceGUIDs, from the pad's own descriptors).
        wchar_t guid[256] = {};
        DWORD size = sizeof guid - sizeof(wchar_t);
        const HKEY key = SetupDiOpenDevRegKey(set, &dev, DICS_FLAG_GLOBAL, 0, DIREG_DEV, KEY_READ);
        if (key == INVALID_HANDLE_VALUE) continue;
        const bool have =
            RegQueryValueExW(key, L"DeviceInterfaceGUIDs", nullptr, nullptr, reinterpret_cast<BYTE*>(guid), &size) == ERROR_SUCCESS;
        RegCloseKey(key);
        if (!have || guid[0] != L'{') continue;
        std::wstring path = std::wstring(L"\\\\?\\") + id + L"#" + guid;
        for (size_t k = 4; k < path.size(); ++k)
            if (path[k] == L'\\') path[k] = L'#';
        const HANDLE h = CreateFileW(path.c_str(), GENERIC_READ | GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE, nullptr,
                                     OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OVERLAPPED, nullptr);
        if (h != INVALID_HANDLE_VALUE) CloseHandle(h);
        else in_use = GetLastError() == ERROR_ACCESS_DENIED;
    }
    SetupDiDestroyDeviceInfoList(set);
    return in_use;
}

void log_environment() {
    static constexpr const char* kNames[] = {
        "SDL_GAMECONTROLLER_IGNORE_DEVICES", "SDL_GAMECONTROLLER_IGNORE_DEVICES_EXCEPT", "SDL_GAMECONTROLLER_ALLOW_STEAM_VIRTUAL_GAMEPAD",
        "SDL_HIDAPI_IGNORE_DEVICES", "SDL_JOYSTICK_HIDAPI", "SDL_JOYSTICK_HIDAPI_STEAMDECK", "SteamVirtualGamepadInfo",
        "SteamDeck", "SteamGamepadUI", "PROTON_ENABLE_HIDRAW", "PROTON_DISABLE_HIDRAW",
        "PROTON_PREFER_SDL", "PROTON_USE_SDL"};
    for (const char* name : kNames) {
        const char* v = env(name);
        if (!v) continue;
        const size_t len = SDL_strlen(v);
        if (len <= kValueShown) NXLOG_I(kTag, "env %s=%s", name, v);
        else NXLOG_I(kTag, "env %s=%.*s... (%zu characters)", name, static_cast<int>(kValueShown), v, len);
    }
}

void log_snapshot(const char* when) {
    NXLOG_I(kTag, "controllers %s:", when);
    log_sdl_joysticks();
    log_hid_devices();
    log_xinput_slots();
}

}  // namespace nxrt::platform::pad_diag
