# SPDX-License-Identifier: GPL-3.0-or-later
# Local patch for the pinned SDL: its Switch 2 driver takes raw HD Rumble 2 reports. Fail on pin drift.
#
# SDL 3.4.20 answers SDL_SendJoystickEffect() with "unsupported" for every Switch 2 controller. After this patch it takes one
# 64-byte output report 0x02 for the Pro Controller on a USB cable (057E:2069) and queues it on SDL's rumble thread, the way the
# driver queues its own rumble reports. src/gfx/haptic.cpp builds those reports with renhdrum (HD Rumble 2: three 5 ms samples
# per hand, one report every 15 ms). Nothing else changes: SDL's own rumble, the pad's input, sensors and lights work as before.
# The file is patched in place in FetchContent's extracted copy (in the build directory; the downloaded archive is untouched),
# and the change is marked inside it, as SDL's zlib licence asks of altered sources.
if(NOT DEFINED sdl3_SOURCE_DIR)
    message(FATAL_ERROR "sdl_switch2_checked.cmake needs the SDL source (FetchContent_MakeAvailable(sdl3) first)")
endif()
string(FIND "${sdl3_SOURCE_DIR}/" "${CMAKE_BINARY_DIR}/" _sw2_in_build)
if(NOT _sw2_in_build EQUAL 0)
    # FETCHCONTENT_SOURCE_DIR_SDL3 points at someone's own SDL tree: leave it alone. The pad then keeps SDL's standard rumble.
    message(WARNING "SDL comes from ${sdl3_SOURCE_DIR}, outside the build directory: not patched, so the Switch 2 Pro Controller "
                    "keeps SDL's standard rumble")
    return()
endif()

set(_sw2_file "${sdl3_SOURCE_DIR}/src/joystick/hidapi/SDL_hidapi_switch2.c")
set(_sw2_new [====[static bool HIDAPI_DriverSwitch2_SendJoystickEffect(SDL_HIDAPI_Device *device, SDL_Joystick *joystick, const void *data, int size)
{
    // nxrt patch: raw HD Rumble 2 (runtime/cmake/sdl_switch2_checked.cmake in fefw-recomp). One 64-byte output report 0x02
    // for the Pro Controller on USB, queued on the rumble thread like the driver's own rumble reports.
    if (device->product_id == USB_PRODUCT_NINTENDO_SWITCH2_PRO && !device->is_bluetooth && data && size == 64 &&
        ((const Uint8 *)data)[0] == 0x02) {
        if (!SDL_HIDAPI_LockRumble()) {
            return false;
        }
        if (SDL_HIDAPI_SendRumbleAndUnlock(device, (const Uint8 *)data, size) != size) {
            return SDL_SetError("Couldn't send rumble packet");
        }
        return true;
    }
    return SDL_Unsupported();
}]====])
file(READ "${_sw2_file}" _sw2_src)
if(_sw2_src MATCHES "nxrt patch: raw HD Rumble 2")
    # Patched by an earlier configure of this build directory. Only this very patch is accepted: a source that another version of
    # this file patched would otherwise keep that version's code without a word.
    string(FIND "${_sw2_src}" "${_sw2_new}" _sw2_have)
    if(_sw2_have EQUAL -1)
        get_filename_component(_sw2_deps "${sdl3_SOURCE_DIR}" DIRECTORY)
        message(FATAL_ERROR "${_sw2_file} carries another version of the Switch 2 rumble patch: delete the folders "
                            "${_sw2_deps}/sdl3-*, then configure again")
    endif()
    return()
endif()
string(REGEX MATCH
    "static bool HIDAPI_DriverSwitch2_SendJoystickEffect\\(SDL_HIDAPI_Device \\*device, SDL_Joystick \\*joystick, const void \\*data, int size\\)[ \t\r\n]*{[ \t\r\n]*return SDL_Unsupported\\(\\);[ \t\r\n]*}"
    _sw2_stub "${_sw2_src}")
if(NOT _sw2_stub)
    message(FATAL_ERROR "SDL Switch 2 rumble patch no longer matches pinned source: ${_sw2_file}")
endif()
string(REPLACE "${_sw2_stub}" "${_sw2_new}" _sw2_src "${_sw2_src}")
file(WRITE "${_sw2_file}" "${_sw2_src}")
message(STATUS "SDL: Switch 2 Pro Controller takes raw HD Rumble 2 reports (cmake/sdl_switch2_checked.cmake)")
