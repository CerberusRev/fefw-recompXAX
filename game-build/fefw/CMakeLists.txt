# SPDX-License-Identifier: GPL-3.0-or-later
# fefw.exe: the runtime (../../runtime) + the six lifted game libraries (built by ../../recomp/scripts/build_game.cmd fefw into ../../work/build/fefw).
#   pwsh game-build\scripts\build_fefw.ps1          configure + build into game-build\fefw\build\release
# Nothing derived from the game lives here: the libraries are imported from the work folder; the NSOs and the RomFS are read at run time
# where the dump is (the defaults below are baked into fefw_paths.h; [fs] exefs / main / romfs in fefw.ini override them).
cmake_minimum_required(VERSION 3.25)
# Static MSVC runtime (/MT), as the runtime and the lifted libraries are built.
if(NOT DEFINED CMAKE_MSVC_RUNTIME_LIBRARY)
    set(CMAKE_MSVC_RUNTIME_LIBRARY "MultiThreaded$<$<CONFIG:Debug>:Debug>")
endif()
# The resource compiler: llvm-rc, next to the clang-cl this build already requires. The Windows SDK's rc.exe under a newer SDK folder has
# been seen to hang on the preprocessed .rc this project feeds it, and llvm-rc compiles the same file at once. Set before project(),
# because the resource language is not enabled yet there: setting the cache afterwards makes CMake announce "you have changed variables
# that require your cache to be deleted", wipe the cache and configure again with its defaults, which turned a Release clang-cl build
# into a Debug clang++ one (EmblemWeave issues 22, 25).
if(NOT CMAKE_RC_COMPILER OR CMAKE_RC_COMPILER MATCHES "[Rr][Cc]\.exe$")
    get_filename_component(_llvm_bin "${CMAKE_CXX_COMPILER}" DIRECTORY)
    foreach(_llvm_rc "${_llvm_bin}/llvm-rc.exe" "${_llvm_bin}/llvm-rc")
        if(EXISTS "${_llvm_rc}")
            set(CMAKE_RC_COMPILER "${_llvm_rc}" CACHE FILEPATH "resource compiler" FORCE)
            break()
        endif()
    endforeach()
    # The compiler may be named without its folder; then take the first llvm-rc on PATH.
    if(NOT CMAKE_RC_COMPILER OR CMAKE_RC_COMPILER MATCHES "[Rr][Cc]\.exe$")
        find_program(_llvm_rc_prog NAMES llvm-rc llvm-rc.exe)
        if(_llvm_rc_prog)
            set(CMAKE_RC_COMPILER "${_llvm_rc_prog}" CACHE FILEPATH "resource compiler" FORCE)
        endif()
    endif()
endif()
project(fefw_game C CXX)
set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)

get_filename_component(FEFW_ROOT "${CMAKE_CURRENT_SOURCE_DIR}/../.." ABSOLUTE)
set(FEFW_LIB_DIR "${FEFW_ROOT}/work/build/fefw" CACHE PATH "folder with fefw_{main,sdk,subsdk0,subsdk1,subsdk2,rtld}.lib (recomp scripts build_game.cmd fefw)")
# Defaults only: fefw.ini ([fs] exefs / main / romfs, written by the launcher) says where the dump is. game/dump/exefs is the copy
# tools/nso/prepare_exefs.py makes from the dump (main uncompressed), so [fs] main can stay empty.
set(FEFW_EXEFS_DEFAULT "game/dump/exefs" CACHE PATH "default [fs] exefs")
set(FEFW_ROMFS_DEFAULT "game/dump/romfs" CACHE PATH "default [fs] romfs")
set(FEFW_MAIN_DEFAULT "" CACHE FILEPATH "default [fs] main: main as an uncompressed NSO (empty: <exefs>/main)")
configure_file(src/fefw_paths.h.in "${CMAKE_CURRENT_BINARY_DIR}/fefw_paths.h" @ONLY)
# fefw_build_id.h: the release version and `git describe`, written at every build (cmake/build_id.cmake) for the log and the reports
add_custom_target(fefw_build_id
    COMMAND "${CMAKE_COMMAND}" "-DROOT=${FEFW_ROOT}" "-DOUT=${CMAKE_CURRENT_BINARY_DIR}/fefw_build_id.h" -P "${CMAKE_CURRENT_SOURCE_DIR}/cmake/build_id.cmake"
    BYPRODUCTS "${CMAKE_CURRENT_BINARY_DIR}/fefw_build_id.h"
    COMMENT "Build id (version and git describe)")

# clang-cl takes a clang argument through -clang:, the other drivers take it as it is. What tells the two apart is the frontend variant: on
# a Windows host the clang++ driver also reports a simulated MSVC ABI (CMAKE_CXX_SIMULATE_ID is "MSVC" for it), so asking that handed
# "-clang:" to clang++ and the build stopped on "unknown argument: '-clang:-fmacro-prefix-map=...'" (EmblemWeave issues 22 and 25).
if(CMAKE_CXX_COMPILER_FRONTEND_VARIANT STREQUAL "MSVC")
    add_compile_options("-clang:-fmacro-prefix-map=${FEFW_ROOT}=.")
else()
    add_compile_options("-fmacro-prefix-map=${FEFW_ROOT}=.")
endif()
set(FEFW_RUNTIME_DIR "${FEFW_ROOT}/runtime" CACHE PATH "runtime source tree compiled into fefw.exe")
set(NXRT_BUILD_TESTS OFF CACHE BOOL "" FORCE)
set(NXRT_GAMES "fefw" CACHE STRING "" FORCE)            # runtime/games/fefw only
set(NXRT_RECOMP_INCLUDE "${FEFW_ROOT}/recomp/include" CACHE PATH "")
# The ASTC transcoder: the ISPC build of tools/textures when it exists, else built from its sources (cmake/gfx.cmake). It is required:
# without it the first-use stand-ins of ASTC textures cannot be made and most textures draw black, which a build in a fresh worktree
# (no tools/textures/third_party, which is not in git) used to get silently.
# An OFF that an earlier configure cached by itself (for want of the ISPC build, or of the sources) is dropped once; only an OFF given on
# the command line (-DNXRT_ASTC2BC7=OFF) still builds without it (when FEFW_RT_DLL=OFF), with a warning, for diagnosis, and for that
# configure only (see below). A transcoder or tools tree outside this checkout (NXRT_A2B_DIR, NXRT_TOOLS_DIR) is left to cmake/gfx.cmake.
if(DEFINED CACHE{NXRT_ASTC2BC7})
    get_property(_fefw_a2b_doc CACHE NXRT_ASTC2BC7 PROPERTY HELPSTRING)
    if(_fefw_a2b_doc STREQUAL "Link the ASTC -> BC7 transcoder of tools/textures" OR
       _fefw_a2b_doc STREQUAL "Link the ASTC -> BC7 transcoder of tools/textures (OFF: no ISPC build and no sources)" OR
       _fefw_a2b_doc STREQUAL "NXRT_ASTC2BC7=OFF for one configure only")
        unset(NXRT_ASTC2BC7 CACHE)
    endif()
endif()
if(DEFINED NXRT_ASTC2BC7 AND NOT NXRT_ASTC2BC7)
    message(WARNING "NXRT_ASTC2BC7=OFF: built without the ASTC transcoder, most textures draw black. For diagnosis only; never measure or "
                    "ship such a build.")
elseif(NOT DEFINED NXRT_A2B_DIR AND NOT DEFINED NXRT_TOOLS_DIR AND
       NOT EXISTS "${FEFW_ROOT}/tools/textures/build/release/astc2bc7.lib" AND
       NOT EXISTS "${FEFW_ROOT}/tools/textures/third_party/astc-encoder/Source/astcenc.h")
    message(FATAL_ERROR "The ASTC transcoder is missing (no ISPC build in tools/textures/build/release and no sources in "
                        "tools/textures/third_party): without it most textures draw black. Run tools/textures/scripts/fetch_third_party.ps1 "
                        "in this checkout (a new worktree needs it too), then configure again.")
endif()
# Release package (FEFW_RT_DLL=ON): no game code in anything built here. The runtime and the boot code become fefw_rt.dll (+ its import
# library fefw_rt.lib); fefw.exe is linked on the player's PC from the libraries lifted out of their own dump and src/fefw_stub.cpp
# (tools/build/fefw_build.py in the package, with the bundled Zig). Nothing lifted is imported here.
option(FEFW_RT_DLL "build the runtime as fefw_rt.dll for the release package" OFF)
if(FEFW_RT_DLL)
    # Debug info in every object (/Z7: in the .obj, which sccache can cache; /Zi's shared .pdb it cannot), so the link below can write
    # fefw_rt.pdb. The release publishes it beside the package (not in it) to turn crash reports' fefw_rt.dll+0x... into functions and lines
    # (tools/symbolize.py). Set before the runtime's targets exist: CMP0141 (3.25) reads it when a target is made. Codegen is unchanged.
    set(CMAKE_MSVC_DEBUG_INFORMATION_FORMAT Embedded)
    # A release package says so when a newer release is out (runtime include/nxrt/update_check.h): its version is the launcher's, and
    # FEFW_UPDATE_REPO / FEFW_BUILD_ID mean what they do for the launcher (update.rs, docs/BUILDING.md). A build from source never checks.
    set_property(DIRECTORY APPEND PROPERTY CMAKE_CONFIGURE_DEPENDS "${FEFW_ROOT}/launcher/src-tauri/tauri.conf.json")
    file(READ "${FEFW_ROOT}/launcher/src-tauri/tauri.conf.json" _fefw_tauri)
    string(JSON _fefw_version GET "${_fefw_tauri}" version)
    set(NXRT_UPDATE_REPO "metrist38/fefw-recomp")
    if(NOT "$ENV{FEFW_UPDATE_REPO}" STREQUAL "")
        set(NXRT_UPDATE_REPO "$ENV{FEFW_UPDATE_REPO}")
    endif()
    set(NXRT_RELEASE_VERSION "${_fefw_version}")
    set(NXRT_RELEASE_BY_TAG OFF)
    if(NOT "$ENV{FEFW_BUILD_ID}" STREQUAL "")
        set(NXRT_RELEASE_VERSION "$ENV{FEFW_BUILD_ID}")
        set(NXRT_RELEASE_BY_TAG ON)
    endif()
endif()
add_subdirectory("${FEFW_RUNTIME_DIR}" runtime)
# an explicit OFF (above) holds for this configure only: the next one without -DNXRT_ASTC2BC7=OFF drops it and checks again
if(DEFINED CACHE{NXRT_ASTC2BC7} AND NOT NXRT_ASTC2BC7)
    set_property(CACHE NXRT_ASTC2BC7 PROPERTY HELPSTRING "NXRT_ASTC2BC7=OFF for one configure only")
endif()

if(FEFW_RT_DLL AND NOT NXRT_ASTC2BC7)
    message(FATAL_ERROR "FEFW_RT_DLL=ON needs the ASTC transcoder (NXRT_ASTC2BC7=ON): without it desktop GPUs render most textures black")
endif()
if(FEFW_RT_DLL)
    add_library(fefw_rt SHARED src/fefw_main.cpp src/fefw_rt.def)
    target_include_directories(fefw_rt PRIVATE "${CMAKE_CURRENT_BINARY_DIR}" src)
    target_compile_definitions(fefw_rt PRIVATE FEFW_RT_DLL=1)
    add_dependencies(fefw_rt fefw_build_id)
    target_link_libraries(fefw_rt PRIVATE nxrt_game_fefw nxrt_gfx nxrt user32)
    # fefw_rt.pdb next to the DLL, with only its bare name recorded in the DLL (/PDBALTPATH: no build machine path, as before);
    # /DEBUG turns /OPT:REF and /OPT:ICF off unless they are named, so they are: unused code stays dropped and identical functions folded.
    # Low host allocations as for fefw.exe (the guest ranges at 0x71_0000_0000 stay free).
    target_link_options(fefw_rt PRIVATE /HIGHENTROPYVA:NO /DEBUG /PDBALTPATH:fefw_rt.pdb /OPT:REF /OPT:ICF /INCREMENTAL:NO /Brepro)
    target_compile_options(fefw_rt PRIVATE "-clang:-ffile-prefix-map=${FEFW_ROOT}=.")
    add_custom_command(TARGET fefw_rt POST_BUILD COMMAND ${CMAKE_COMMAND} -E copy_if_different
        "${FEFW_RUNTIME_DIR}/assets/fonts/DejaVuSans.ttf" "$<TARGET_FILE_DIR:fefw_rt>/fonts/DejaVuSans.ttf")
    foreach(dll ${NXRT_A2B_DLLS})
        add_custom_command(TARGET fefw_rt POST_BUILD COMMAND ${CMAKE_COMMAND} -E copy_if_different "${dll}" "$<TARGET_FILE_DIR:fefw_rt>")
    endforeach()
    return()
endif()

set(FEFW_LIBS "")
foreach(m main sdk subsdk0 subsdk1 subsdk2 rtld)
    add_library(fefw_${m} STATIC IMPORTED GLOBAL)
    set_target_properties(fefw_${m} PROPERTIES IMPORTED_LOCATION "${FEFW_LIB_DIR}/fefw_${m}.lib")
    list(APPEND FEFW_LIBS fefw_${m})
endforeach()

# src/fefw_hle.cpp: the native routines the lifted code calls (GameConfig.inline_replace in recomp/games/fefw/config.py, such as
# nx_hle_zstd_multiframe); the release links the same file on the player's PC (game-build/release/fefw_build.py). Its zstd comes
# from nxrt_zstd through nxrt_gfx.
add_executable(fefw src/fefw_main.cpp src/fefw_hle.cpp res/fefw.rc)
set_source_files_properties(res/fefw.rc PROPERTIES OBJECT_DEPENDS "${CMAKE_CURRENT_SOURCE_DIR}/res/fefw.manifest;${CMAKE_CURRENT_SOURCE_DIR}/res/fefw.ico")
target_include_directories(fefw PRIVATE "${CMAKE_CURRENT_BINARY_DIR}")
add_dependencies(fefw fefw_build_id)
target_link_libraries(fefw PRIVATE ${FEFW_LIBS} nxrt_game_fefw nxrt_gfx nxrt)
# As pkp.exe: a linker map next to the exe (host frames get names), a big main stack (lifted code nests deeply), low host allocations so
# the guest ranges at 0x71_0000_0000 and up stay free. res/fefw.rc carries the manifest (UTF-8 code page).
target_link_options(fefw PRIVATE /MAP /STACK:134217728 /HIGHENTROPYVA:NO /DEBUG /MANIFEST:NO)

# The shared-font fallback (runtime src/services/pl.cpp looks in fonts\ next to the exe) and the ASTC decoder DLLs when the transcoder is in.
# The processor features this build's lifted libraries need (recomp/games/fefw/CMakeLists.txt FEFW_CPU_VARIANT): fefw_main.cpp checks the
# processor against them before the first game instruction (fefw_cpu.h). The launcher names the variant in FEFW_CPU_VARIANT
# (launcher/src-tauri/src/cpu.rs): fma (FMA3 + AVX, the default) or compat (SSE4.2 + POPCNT).
set(FEFW_CPU_VARIANT "fma" CACHE STRING "processor target of the lifted code: fma (FMA3 + AVX) or compat (SSE4.2 + POPCNT)")
if(DEFINED ENV{FEFW_CPU_VARIANT} AND NOT "$ENV{FEFW_CPU_VARIANT}" STREQUAL "")
    set(FEFW_CPU_VARIANT "$ENV{FEFW_CPU_VARIANT}" CACHE STRING "processor target of the lifted code" FORCE)
endif()
if(FEFW_CPU_VARIANT STREQUAL "compat")
    target_compile_definitions(fefw PRIVATE FEFW_CPU_NEEDS=FEFW_CPU_NEEDS_COMPAT_BUILD)
else()
    target_compile_definitions(fefw PRIVATE FEFW_CPU_NEEDS=FEFW_CPU_NEEDS_FMA_BUILD)
    # fefw_hle.cpp's culling tests follow the lifted code's fused multiply-adds: the fma lifted libraries are compiled with -mfma
    # (recomp/games/fefw/CMakeLists.txt), so this file is too; without it each of them would be a call into the CRT's fmaf.
    set_source_files_properties(src/fefw_hle.cpp PROPERTIES COMPILE_OPTIONS "-mfma")
endif()
# The font and the site list are copied when the build is configured, not in a POST_BUILD step: CMake wraps that step in cmd.exe's
# `cd /D "<build dir>"`, and an & in the checkout path splits the command (EmblemWeave issue 38).
file(MAKE_DIRECTORY "${CMAKE_CURRENT_BINARY_DIR}/fonts")
configure_file("${FEFW_RUNTIME_DIR}/assets/fonts/DejaVuSans.ttf" "${CMAKE_CURRENT_BINARY_DIR}/fonts/DejaVuSans.ttf" COPYONLY)
# The site list the libraries were lifted with (recomp/games/fefw/CMakeLists.txt), for the runtime's hook checks. Every configure
# copies it (the launcher configures before every build); with no list, a stale fefw.sites is removed so the runtime skips its hook
# checks instead of checking against the wrong build.
if(EXISTS "${FEFW_LIB_DIR}/main.sites")
    configure_file("${FEFW_LIB_DIR}/main.sites" "${CMAKE_CURRENT_BINARY_DIR}/fefw.sites" COPYONLY)
else()
    file(REMOVE "${CMAKE_CURRENT_BINARY_DIR}/fefw.sites")
    message(WARNING "${FEFW_LIB_DIR}/main.sites is missing (rebuild the libraries with recomp/scripts/build_game.cmd fefw): no fefw.sites, so hooks and mods' sites are not checked")
endif()
foreach(dll ${NXRT_A2B_DLLS})
    add_custom_command(TARGET fefw POST_BUILD COMMAND ${CMAKE_COMMAND} -E copy_if_different "${dll}" "$<TARGET_FILE_DIR:fefw>")
endforeach()
