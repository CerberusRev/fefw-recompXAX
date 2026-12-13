// SPDX-License-Identifier: GPL-3.0-or-later
// Live render state (nxrt/render_status.h): upscaler IDs (including fsr4 alias) and reported provider detail string.
#include <cstring>
#include <string>

#include "nxrt/render_status.h"
#include "test_framework.h"

NXTEST_GROUP(render_status)

using namespace nxrt::render_status;

NXTEST(backend_ids_and_names) {
    CHECK_EQ(static_cast<int>(backend_from_id("fsr3")), static_cast<int>(Backend::Fsr3));
    CHECK_EQ(static_cast<int>(backend_from_id("fsr4")), static_cast<int>(Backend::Fsr3));
    CHECK_EQ(static_cast<int>(backend_from_id("fsr")), static_cast<int>(Backend::Fsr3));
    CHECK_EQ(static_cast<int>(backend_from_id("taau")), static_cast<int>(Backend::Taau));
    CHECK_EQ(static_cast<int>(backend_from_id("dlss")), static_cast<int>(Backend::Dlss));
    CHECK_EQ(static_cast<int>(backend_from_id("xess")), static_cast<int>(Backend::Xess));
    CHECK_EQ(static_cast<int>(backend_from_id("auto")), static_cast<int>(Backend::Auto));
    CHECK_EQ(std::string(backend_name(Backend::Fsr3)), std::string("FSR"));
}

NXTEST(set_upscaler_tracks_provider_detail_changes) {
    set_upscaler(Backend::Fsr3, Backend::Fsr3, 1280, 720, 2560, 1440, "FSR 4.1.2");
    Snapshot s = snapshot();
    CHECK(s.seen);
    CHECK(!s.fallback);
    CHECK_EQ(static_cast<int>(s.actual), static_cast<int>(Backend::Fsr3));
    CHECK_EQ(std::string(s.detail), std::string("FSR 4.1.2"));
    CHECK_EQ(s.percent, 50);

    // Same extents and backend, updated provider detail string must still refresh the snapshot.
    set_upscaler(Backend::Fsr3, Backend::Fsr3, 1280, 720, 2560, 1440, "FSR 3.1.6");
    s = snapshot();
    CHECK_EQ(std::string(s.detail), std::string("FSR 3.1.6"));

    // Falling back to built-in TAAU clears the SDK detail string.
    set_fallback(true, "ffxCreateContext failed (3)");
    set_upscaler(Backend::Fsr3, Backend::Taau, 1280, 720, 2560, 1440);
    s = snapshot();
    CHECK(s.fallback);
    CHECK_EQ(std::string(s.detail), std::string(""));
    CHECK_EQ(std::string(s.reason), std::string("ffxCreateContext failed (3)"));
}
