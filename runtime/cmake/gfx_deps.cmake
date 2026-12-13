# SPDX-License-Identifier: GPL-3.0-or-later
# Pinned third-party sources for the graphics shell (S4b). Every archive is fetched by URL and checked against a
# SHA256. The archives are cached in NXRT_DEPS_DIR (shared by checkouts and worktrees, survives a clean build); the
# extracted sources and the SDL build live in the build directory. Licences and pins are listed in THIRD_PARTY_NOTICES.md and README.md.
include(FetchContent)
set(NXRT_DEPS_DIR "$ENV{LOCALAPPDATA}/nxrt/deps" CACHE PATH "Where the pinned third-party sources are downloaded to")
set(FETCHCONTENT_QUIET OFF)
set(CMAKE_POLICY_DEFAULT_CMP0135 NEW)   # extracted files take the time of extraction

# SDL 3.4.20 (zlib licence), released 2026-11-03. Built from source as a static library.
FetchContent_Declare(sdl3
    URL https://github.com/libsdl-org/SDL/releases/download/release-3.4.20/SDL3-3.4.20.tar.gz
    DOWNLOAD_DIR "${NXRT_DEPS_DIR}"
    URL_HASH SHA256=f3bb06f55bed9557227a700af2ea62e49497ebdf58037732a731a5fb3ef8581f)
# libusb 1.0.30 (LGPL-2.1-or-later), released 2026-05-17. Its Windows backend is built from source as a static library for SDL (below).
FetchContent_Declare(libusb
    URL https://github.com/libusb/libusb/releases/download/v1.0.30/libusb-1.0.30.tar.bz2
    DOWNLOAD_DIR "${NXRT_DEPS_DIR}"
    URL_HASH SHA256=fea36f34f9156400209595e300840767ab1a385ede1dc7ee893015aea9c6dbaf
    SOURCE_SUBDIR none)
# Vulkan-Headers vulkan-sdk-1.4.363.0 (Apache-2.0 OR MIT)
FetchContent_Declare(vulkan_headers
    URL https://github.com/KhronosGroup/Vulkan-Headers/archive/refs/tags/vulkan-sdk-1.4.363.0.zip
    DOWNLOAD_DIR "${NXRT_DEPS_DIR}"
    URL_HASH SHA256=f4be95220ff0ee0b1c620301ff4fe9ae48592d71f4c30f2d5c571351a153ae81
    SOURCE_SUBDIR none)
# volk vulkan-sdk-1.4.363.0 (MIT)
FetchContent_Declare(volk
    URL https://github.com/zeux/volk/archive/refs/tags/vulkan-sdk-1.4.363.0.zip
    DOWNLOAD_DIR "${NXRT_DEPS_DIR}"
    URL_HASH SHA256=889b90fdcbe9cee7b118339d640c6895b7be5c920d309c44b744692063275b3d
    SOURCE_SUBDIR none)
# VulkanMemoryAllocator v3.4.0 (MIT)
FetchContent_Declare(vma
    URL https://github.com/GPUOpen-LibrariesAndSDKs/VulkanMemoryAllocator/archive/refs/tags/v3.4.0.zip
    DOWNLOAD_DIR "${NXRT_DEPS_DIR}"
    URL_HASH SHA256=ce9a61ea5e72284ac9ccc152c214eef381ab57bfd7383f20232e5a652e3afda6
    SOURCE_SUBDIR none)
# Dear ImGui v1.92.9b (MIT)
FetchContent_Declare(imgui
    URL https://github.com/ocornut/imgui/archive/refs/tags/v1.92.9b.zip
    DOWNLOAD_DIR "${NXRT_DEPS_DIR}"
    URL_HASH SHA256=e1c46d676c2bcb7ced847ba27f50553e33a19db97b3cadaec7f8be64449139f8
    SOURCE_SUBDIR none)

# SDL: static, only what a game needs.
set(SDL_SHARED OFF CACHE BOOL "" FORCE)
set(SDL_STATIC ON CACHE BOOL "" FORCE)
set(SDL_TEST_LIBRARY OFF CACHE BOOL "" FORCE)
set(SDL_TESTS OFF CACHE BOOL "" FORCE)
set(SDL_EXAMPLES OFF CACHE BOOL "" FORCE)
set(SDL_INSTALL OFF CACHE BOOL "" FORCE)
set(SDL_DISABLE_INSTALL ON CACHE BOOL "" FORCE)
set(SDL_DISABLE_INSTALL_DOCS ON CACHE BOOL "" FORCE)
set(SDL_VENDOR_INFO "nxrt" CACHE STRING "" FORCE)

# SDL's HIDAPI layer with libusb. SDL drives the Switch 2 controllers (Pro Controller, Joy-Con 2, GameCube controller) on a USB cable
# only through libusb: it sends the start-up commands the pad waits for before it reports any input, on the pad's second interface,
# which the pad itself has Windows bind to the in-box WinUSB driver (nothing to install). An SDL without libusb leaves these pads out.
# Bluetooth Switch 2 pads stay out either way: SDL has no driver for them.
# libusb is built here and handed to SDL in place of an installed one: the variables SDL's FindLibUSB.cmake would fill, an imported
# target of the name it would create (imported, so that an export of SDL3-static may name it), and the result of SDL's header check
# (its try_compile cannot use a library that is not built yet). msvc/config.h is libusb's configuration for MSVC-compatible compilers,
# clang-cl included. libusb loads WinUSB, SetupAPI and HID at run time, so nothing more is linked.
FetchContent_MakeAvailable(libusb)
set(_nxrt_usb "${libusb_SOURCE_DIR}/libusb")
add_library(nxrt_libusb STATIC
    "${_nxrt_usb}/core.c" "${_nxrt_usb}/descriptor.c" "${_nxrt_usb}/hotplug.c" "${_nxrt_usb}/io.c" "${_nxrt_usb}/strerror.c"
    "${_nxrt_usb}/sync.c" "${_nxrt_usb}/os/events_windows.c" "${_nxrt_usb}/os/threads_windows.c" "${_nxrt_usb}/os/windows_common.c"
    "${_nxrt_usb}/os/windows_usbdk.c" "${_nxrt_usb}/os/windows_winusb.c")
target_include_directories(nxrt_libusb SYSTEM PUBLIC "${_nxrt_usb}" PRIVATE "${libusb_SOURCE_DIR}/msvc")
# Built as libusb's own Visual Studio projects build it, without the runtime's global WIN32_LEAN_AND_MEAN and NOMINMAX: libusb.h
# takes struct timeval from the winsock.h that <windows.h> includes only without WIN32_LEAN_AND_MEAN. (/U comes after the -D on
# the command line, so it wins. SDL calls none of the libusb functions that take a struct timeval.)
target_compile_options(nxrt_libusb PRIVATE /utf-8 -w /UWIN32_LEAN_AND_MEAN /UNOMINMAX)
add_library(LibUSB::LibUSB INTERFACE IMPORTED GLOBAL)
target_link_libraries(LibUSB::LibUSB INTERFACE nxrt_libusb)
set(LibUSB_INCLUDE_PATH "${_nxrt_usb}" CACHE PATH "libusb.h of the libusb built by gfx_deps.cmake" FORCE)
set(LibUSB_LIBRARY nxrt_libusb CACHE STRING "the libusb built by gfx_deps.cmake" FORCE)
set(HAVE_LIBUSB_H 1 CACHE INTERNAL "libusb.h of the libusb built by gfx_deps.cmake")
set(SDL_HIDAPI_LIBUSB ON CACHE BOOL "" FORCE)
set(SDL_HIDAPI_LIBUSB_SHARED OFF CACHE BOOL "" FORCE)   # on, SDL would look for a libusb DLL to load instead of linking this one
FetchContent_MakeAvailable(sdl3 vulkan_headers volk vma imgui)
# The Switch 2 Pro Controller's HD Rumble 2 reports reach the pad through SDL_SendJoystickEffect, which this SDL learns here.
include("${CMAKE_CURRENT_LIST_DIR}/sdl_switch2_checked.cmake")

# zstd (nxrt_zstd) comes from cmake/zstd_deps.cmake: the game modules use it without the graphics shell too.

# volk (loader) next to the Vulkan headers; the Vulkan headers come from the pin, not from the installed SDK.
add_library(nxrt_volk STATIC "${volk_SOURCE_DIR}/volk.c")
target_include_directories(nxrt_volk SYSTEM PUBLIC "${volk_SOURCE_DIR}" "${vulkan_headers_SOURCE_DIR}/include")
target_compile_definitions(nxrt_volk PUBLIC VK_NO_PROTOTYPES VK_USE_PLATFORM_WIN32_KHR)
set_target_properties(nxrt_volk PROPERTIES C_STANDARD 11)

# VMA is header only; one translation unit in src/gfx defines VMA_IMPLEMENTATION.
add_library(nxrt_vma INTERFACE)
target_include_directories(nxrt_vma SYSTEM INTERFACE "${vma_SOURCE_DIR}/include")

include("${CMAKE_CURRENT_LIST_DIR}/imgui_checked.cmake")

# Dear ImGui core + its Vulkan backend (the platform side is fed from the nxrt input queue, so no SDL backend).
add_library(nxrt_imgui STATIC
    "${imgui_SOURCE_DIR}/imgui.cpp" "${imgui_SOURCE_DIR}/imgui_draw.cpp" "${imgui_SOURCE_DIR}/imgui_tables.cpp"
    "${imgui_SOURCE_DIR}/imgui_widgets.cpp" "${CMAKE_CURRENT_BINARY_DIR}/imgui_impl_vulkan_checked.cpp")
target_include_directories(nxrt_imgui SYSTEM PUBLIC "${imgui_SOURCE_DIR}" "${imgui_SOURCE_DIR}/backends")
target_compile_definitions(nxrt_imgui PUBLIC IMGUI_IMPL_VULKAN_USE_VOLK)
target_link_libraries(nxrt_imgui PUBLIC nxrt_volk)
