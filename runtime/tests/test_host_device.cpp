// SPDX-License-Identifier: GPL-3.0-or-later
#include "nxrt/host_device.h"
#include "test_framework.h"

NXTEST_GROUP(host_device)

NXTEST(board_detection_matches_known_handhelds) {
    // Steam Deck LCD / OLED
    CHECK(nxrt::host_board_is_handheld("Jupiter", ""));
    CHECK(nxrt::host_board_is_handheld("Galileo", "Valve"));
    CHECK(nxrt::host_board_is_handheld("  JUPITER  ", nullptr));

    // Lenovo Legion Go S (SKU product code, model in family)
    CHECK(nxrt::host_board_is_handheld("83N6", "Legion Go S 8APU1"));
    CHECK(nxrt::host_board_is_handheld("", "legion go s"));

    // ASUS ROG Ally / ROG Ally X / ROG Xbox Ally X
    CHECK(nxrt::host_board_is_handheld("ROG Ally RC71L_RC71L", "ROG Ally"));
    CHECK(nxrt::host_board_is_handheld("ROG Ally X RC72LA_RC72LA", "ROG Ally"));
    CHECK(nxrt::host_board_is_handheld("rog ally x rc72la_rc72la", ""));
    CHECK(nxrt::host_board_is_handheld("", "ROG Ally"));
    CHECK(nxrt::host_board_is_handheld("ROG Xbox Ally X RC73XA_RC73XA", "ROG Xbox Ally X"));
    CHECK(nxrt::host_board_is_handheld("rog xbox ally x rc73xa_rc73xa", ""));
    CHECK(nxrt::host_board_is_handheld("", "ROG Xbox Ally"));

    // Desktop / laptop boards must not match
    CHECK(!nxrt::host_board_is_handheld("System Product Name", "ASUS ROG STRIX"));
    CHECK(!nxrt::host_board_is_handheld("ROG Zephyrus G14", "ROG Zephyrus"));
    CHECK(!nxrt::host_board_is_handheld("B550-A PRO", "To be filled by O.E.M."));
    CHECK(!nxrt::host_board_is_handheld("", ""));
    CHECK(!nxrt::host_board_is_handheld(nullptr, nullptr));
}
