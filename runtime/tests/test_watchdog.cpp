// SPDX-License-Identifier: GPL-3.0-or-later
// Tests for the freeze watchdog and thread dump (nxrt/diag.h). Every case stops the watchdog it starts. Fire counts are
// compared as deltas because the counter is process-wide. The frame counter is process-wide too; the first case runs
// before any tick in this group, so it also covers a freeze before the first frame.
#include "test_framework.h"

#include "nxrt/abi.h"
#include "nxrt/config.h"
#include "nxrt/diag.h"
#include "nxrt/log.h"
#include "nxrt/symbols.h"
#include "../src/diag/stackwalk.h"

#include <windows.h>
#include <intrin.h>
#include <malloc.h>

#include <atomic>
#include <chrono>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <functional>
#include <mutex>
#include <string>
#include <thread>
#include <vector>

NXTEST_GROUP(watchdog)

using namespace std::chrono;

// A busy host function the dump must name (symbolised through the linker map).
extern "C" __declspec(noinline) void watchdog_test_spin(volatile bool* stop) {
    while (!*stop) _mm_pause();
}

// Dynamic _alloca (size loaded through volatile so ThinLTO cannot fold it to a fixed RSP frame) forces an x64 frame register (RBP)
// in unwind metadata so tests can aim RtlVirtualUnwind at an unmapped address or a PAGE_GUARD page while keeping RSP inside the
// thread's real stack bounds.
extern "C" __declspec(noinline) void watchdog_test_frameptr(const volatile size_t* sz, volatile void** sink, std::atomic<bool>* ready,
                                                            volatile bool* stop) {
    volatile char* buf = static_cast<volatile char*>(_alloca(*sz));
    buf[0] = 0x5A;
    *sink = const_cast<char*>(buf);
    ready->store(true, std::memory_order_release);
    while (!*stop) _mm_pause();
}

namespace {

std::string exe_dir() {
    char b[4096];
    DWORD n = GetModuleFileNameA(nullptr, b, sizeof b);
    std::string p(b, n);
    size_t s = p.find_last_of("\\/");
    return s == std::string::npos ? std::string(".") : p.substr(0, s);
}

std::string temp_file(const char* tag) {
    char dir[MAX_PATH];
    DWORD n = GetTempPathA(MAX_PATH, dir);
    return std::string(dir, n) + "nxrt_wd_" + tag + ".txt";
}

std::string read_file(const std::string& path) {
    std::string out;
    FILE* f = std::fopen(path.c_str(), "rb");
    if (!f) return out;
    char buf[4096];
    size_t n;
    while ((n = std::fread(buf, 1, sizeof buf, f)) > 0) out.append(buf, n);
    std::fclose(f);
    return out;
}

bool file_exists(const std::string& p) { return GetFileAttributesA(p.c_str()) != INVALID_FILE_ATTRIBUTES; }

bool has(const std::string& s, const char* sub) { return s.find(sub) != std::string::npos; }

// Polls pred every 10 ms until it holds or `ms` elapse.
bool wait_for(const std::function<bool()>& pred, int ms) {
    auto end = steady_clock::now() + milliseconds(ms);
    while (!pred()) {
        if (steady_clock::now() >= end) return false;
        std::this_thread::sleep_for(milliseconds(10));
    }
    return true;
}

struct FireCapture {
    std::mutex m;
    std::string text;
    std::atomic<int> calls{0};
};

void capture_fire(const char* dump, void* user) {
    auto* f = static_cast<FireCapture*>(user);
    std::lock_guard<std::mutex> g(f->m);
    f->text = dump;
    f->calls++;
}

// A thread that runs guest code: registered with a fabricated Ctx (x30 = 0xAAAA0001). It either sleeps in a loop that
// counts (so the counter shows whether it keeps running) or spins inside watchdog_test_spin.
struct Worker {
    const char* name;
    bool spin = false;
    ::Ctx ctx{};
    volatile bool stop = false;
    std::atomic<bool> ready{false};
    std::atomic<uint64_t> counter{0};
    std::thread th;

    explicit Worker(const char* n) : name(n) {
        ctx.x[30] = 0xAAAA0001ull;
        ctx.x[29] = 0;
        ctx.x[31] = 0x71000000ull;
    }
    void start() { th = std::thread(&Worker::body, this); }
    void join() {
        stop = true;
        if (th.joinable()) th.join();
    }
    void body() {
        nxrt::diag_register_thread(name, &ctx, 0);
        ready = true;
        if (spin) {
            watchdog_test_spin(&stop);
        } else {
            while (!stop) {
                counter++;
                Sleep(1);
            }
        }
        nxrt::diag_unregister_thread();
    }
};

}  // namespace

// Starts the watchdog with a 1 s threshold, a 50 ms poll and no ticks: it fires once and stays quiet. With no tick yet the start-up
// threshold ([diag] watchdog_boot_seconds, 60 s by default) applies, so it is set to 1 s here too.
NXTEST(fires_once_on_freeze) {
    nxrt::config_set("diag", "watchdog_boot_seconds", "1");
    const std::string rep = temp_file("fires");
    std::remove(rep.c_str());
    const uint32_t base = nxrt::watchdog_fire_count();
    Worker a("worker-a"), b("worker-b");
    a.start();
    b.start();
    CHECK(wait_for([&] { return a.ready.load() && b.ready.load(); }, 2000));

    FireCapture cap;
    nxrt::WatchdogOptions opt;
    opt.seconds = 1.0;
    opt.poll_ms = 50;
    opt.report_path = rep.c_str();
    opt.on_fire = capture_fire;
    opt.user = &cap;
    nxrt::watchdog_start(opt);
    CHECK(nxrt::watchdog_running());
    CHECK(wait_for([&] { return cap.calls.load() >= 1; }, 6000));
    std::this_thread::sleep_for(seconds(2));
    CHECK_EQ(cap.calls.load(), 1);
    CHECK_EQ(nxrt::watchdog_fire_count() - base, 1u);
    nxrt::watchdog_stop();
    nxrt::config_clear();

    std::string text;
    {
        std::lock_guard<std::mutex> g(cap.m);
        text = cap.text;
    }
    CHECK_MSG(has(text, "FREEZE: no frame tick for"), "FREEZE header missing from the dump");
    CHECK_MSG(has(text, "worker-a"), "worker-a missing from the dump");
    CHECK_MSG(has(text, "worker-b"), "worker-b missing from the dump");
    CHECK_MSG(has(text, "lr=00000000aaaa0001"), "guest lr missing from the dump");
    CHECK_MSG(has(text, "#0"), "no host frame lines in the dump");
    CHECK_MSG(has(text, "last files opened"), "recent-files section missing");
    CHECK_MSG(file_exists(rep), "report file not written");
    CHECK_MSG(read_file(rep) == text, "report file differs from the on_fire text");
    a.join();
    b.join();
    std::remove(rep.c_str());
}

NXTEST(ticking_prevents_firing) {
    const uint32_t base = nxrt::watchdog_fire_count();
    FireCapture cap;
    nxrt::WatchdogOptions opt;
    opt.seconds = 1.0;
    opt.poll_ms = 50;
    opt.report_path = "";
    opt.on_fire = capture_fire;
    opt.user = &cap;
    const uint64_t f0 = nxrt::diag_frame_count();
    nxrt::watchdog_start(opt);
    const auto end = steady_clock::now() + seconds(3);
    while (steady_clock::now() < end) {
        nxrt::diag_frame_tick();
        std::this_thread::sleep_for(milliseconds(100));
    }
    CHECK_EQ(nxrt::watchdog_fire_count() - base, 0u);
    CHECK_EQ(cap.calls.load(), 0);
    CHECK(nxrt::diag_frame_count() >= f0 + 20);
    nxrt::watchdog_stop();
    CHECK(!nxrt::watchdog_running());
}

NXTEST(progress_heartbeats_prevent_firing_without_counting_frames) {
    const uint32_t base = nxrt::watchdog_fire_count();
    FireCapture cap;
    nxrt::WatchdogOptions opt;
    opt.seconds = 1.0;
    opt.poll_ms = 50;
    opt.report_path = "";
    opt.on_fire = capture_fire;
    opt.user = &cap;
    const uint64_t f0 = nxrt::diag_frame_count();
    nxrt::watchdog_start(opt);
    const auto end = steady_clock::now() + seconds(3);
    while (steady_clock::now() < end) {
        nxrt::diag_progress();                    // long work that moves (a texture transcode), not a presented frame
        std::this_thread::sleep_for(milliseconds(100));
    }
    CHECK_EQ(nxrt::watchdog_fire_count() - base, 0u);
    CHECK_EQ(cap.calls.load(), 0);
    CHECK_EQ(nxrt::diag_frame_count(), f0);
    nxrt::watchdog_stop();
}

NXTEST(rearms_after_a_tick) {
    FireCapture cap;
    nxrt::WatchdogOptions opt;
    opt.seconds = 1.0;
    opt.poll_ms = 50;
    opt.report_path = "";
    opt.on_fire = capture_fire;
    opt.user = &cap;
    nxrt::watchdog_start(opt);
    CHECK(wait_for([&] { return cap.calls.load() >= 1; }, 4000));
    nxrt::diag_frame_tick();
    CHECK(wait_for([&] { return cap.calls.load() >= 2; }, 4000));
    std::this_thread::sleep_for(milliseconds(300));
    CHECK_EQ(cap.calls.load(), 2);
    nxrt::watchdog_stop();
}

NXTEST(negative_seconds_disables) {
    const uint32_t base = nxrt::watchdog_fire_count();
    FireCapture cap;
    nxrt::WatchdogOptions opt;
    opt.seconds = -1.0;
    opt.poll_ms = 50;
    opt.report_path = "";
    opt.on_fire = capture_fire;
    opt.user = &cap;
    nxrt::watchdog_start(opt);
    CHECK(!nxrt::watchdog_running());
    std::this_thread::sleep_for(milliseconds(1500));
    CHECK_EQ(nxrt::watchdog_fire_count() - base, 0u);
    CHECK_EQ(cap.calls.load(), 0);
    nxrt::watchdog_stop();
}

NXTEST(stop_is_prompt) {
    nxrt::WatchdogOptions opt;
    opt.seconds = 60.0;
    opt.poll_ms = 250;
    opt.report_path = "";
    nxrt::watchdog_start(opt);
    CHECK(nxrt::watchdog_running());
    std::this_thread::sleep_for(milliseconds(300));
    const auto t0 = steady_clock::now();
    nxrt::watchdog_stop();
    const auto ms = duration_cast<milliseconds>(steady_clock::now() - t0).count();
    CHECK_MSG(ms < 500, "watchdog_stop took 500 ms or more");
    CHECK(!nxrt::watchdog_running());
}

NXTEST(threshold_from_config) {
    nxrt::config_set("diag", "watchdog_seconds", "1");
    const std::string rep = temp_file("config");
    std::remove(rep.c_str());
    const uint32_t base = nxrt::watchdog_fire_count();
    FireCapture cap;
    nxrt::WatchdogOptions opt;
    opt.seconds = 0;  // take the threshold from [diag] watchdog_seconds
    opt.poll_ms = 50;
    opt.report_path = rep.c_str();
    opt.on_fire = capture_fire;
    opt.user = &cap;
    nxrt::watchdog_start(opt);
    CHECK(nxrt::watchdog_running());
    CHECK(wait_for([&] { return cap.calls.load() >= 1; }, 5000));
    nxrt::watchdog_stop();
    CHECK_EQ(nxrt::watchdog_fire_count() - base, 1u);
    nxrt::config_clear();
    std::remove(rep.c_str());
}

NXTEST(thread_dump_lists_registered_threads_not_caller) {
    ::Ctx self_ctx{};
    nxrt::diag_register_thread("caller-thread", &self_ctx, 0);
    Worker a("worker-a"), b("worker-b");
    a.start();
    b.start();
    CHECK(wait_for([&] { return a.ready.load() && b.ready.load(); }, 2000));
    const std::string d = nxrt::diag_thread_dump();
    a.join();
    b.join();
    nxrt::diag_unregister_thread();
    CHECK_MSG(has(d, "thread worker-a tid="), "worker-a missing from the dump");
    CHECK_MSG(has(d, "thread worker-b tid="), "worker-b missing from the dump");
    CHECK_MSG(!has(d, "thread caller-thread"), "the calling thread was dumped");
    CHECK_MSG(has(d, "last files opened (oldest first):"), "recent-files section missing");
}

NXTEST(suspended_threads_keep_running) {
    Worker a("worker-a"), b("worker-b");
    a.start();
    b.start();
    CHECK(wait_for([&] { return a.ready.load() && b.ready.load(); }, 2000));
    std::this_thread::sleep_for(milliseconds(100));
    const std::string d = nxrt::diag_thread_dump();
    const uint64_t a1 = a.counter.load(), b1 = b.counter.load();
    std::this_thread::sleep_for(milliseconds(300));
    CHECK_MSG(!has(d, "(could not suspend)"), "a registered thread could not be suspended");
    CHECK_MSG(a.counter.load() > a1, "worker-a stopped running after the dump");
    CHECK_MSG(b.counter.load() > b1, "worker-b stopped running after the dump");
    a.join();
    b.join();
}

NXTEST(dump_names_symbolised_host_function) {
    Worker spin("worker-spin");
    spin.spin = true;
    spin.start();
    CHECK(wait_for([&] { return spin.ready.load(); }, 2000));
    std::this_thread::sleep_for(milliseconds(50));
    CHECK_MSG(nxrt::symbols_load_map() > 0, "no linker map next to the exe");
    const std::string d = nxrt::diag_thread_dump();
    spin.join();
    CHECK_MSG(has(d, "worker-spin"), "worker-spin missing from the dump");
    CHECK_MSG(has(d, "watchdog_test_spin"), "spinning host frame not symbolised");
}

NXTEST(dump_request_file_writes_dump) {
    const std::string req = exe_dir() + "\\dump_threads";
    const std::string rep = temp_file("request");
    std::remove(rep.c_str());
    FILE* f = std::fopen(req.c_str(), "wb");
    CHECK(f != nullptr);
    if (f) std::fclose(f);
    const uint32_t base = nxrt::watchdog_fire_count();
    FireCapture cap;
    nxrt::WatchdogOptions opt;
    opt.seconds = 60.0;
    opt.poll_ms = 50;
    opt.report_path = rep.c_str();
    opt.on_fire = capture_fire;
    opt.user = &cap;
    nxrt::watchdog_start(opt);
    CHECK_MSG(wait_for([&] { return !file_exists(req); }, 3000), "dump_threads request file was not consumed");
    CHECK_MSG(wait_for([&] { return has(read_file(rep), "THREAD DUMP REQUESTED"); }, 3000),
              "no THREAD DUMP REQUESTED in the report file");
    CHECK_EQ(nxrt::watchdog_fire_count() - base, 0u);
    CHECK_EQ(cap.calls.load(), 0);
    nxrt::watchdog_stop();
    std::remove(req.c_str());
    std::remove(rep.c_str());
}

NXTEST(second_start_is_ignored) {
    nxrt::WatchdogOptions opt;
    opt.seconds = 60.0;
    opt.poll_ms = 50;
    opt.report_path = "";
    nxrt::watchdog_start(opt);
    nxrt::watchdog_start(opt);
    CHECK(nxrt::watchdog_running());
    nxrt::watchdog_stop();
    CHECK(!nxrt::watchdog_running());
    nxrt::watchdog_stop();
}

NXTEST(long_op_extends_threshold_and_rearms_on_exit) {
    // Advance past frame 0 so the normal threshold_s applies.
    nxrt::diag_frame_tick();
    const uint32_t base = nxrt::watchdog_fire_count();
    FireCapture cap;
    nxrt::WatchdogOptions opt;
    opt.seconds = 0.25;
    opt.poll_ms = 20;
    opt.report_path = "";
    opt.on_fire = capture_fire;
    opt.user = &cap;
    nxrt::watchdog_start(opt);
    {
        nxrt::WatchdogLongOp op;
        // Sleep well past opt.seconds (250 ms); boot_threshold_s (default 60 s) must keep the watchdog quiet.
        std::this_thread::sleep_for(std::chrono::milliseconds(350));
        CHECK_EQ(nxrt::watchdog_fire_count() - base, 0u);
        CHECK_EQ(cap.calls.load(), 0);
    }
    // Exiting WatchdogLongOp must restart the normal 250 ms timer rather than firing immediately on the accumulated 350 ms.
    std::this_thread::sleep_for(std::chrono::milliseconds(100));
    CHECK_EQ(nxrt::watchdog_fire_count() - base, 0u);
    CHECK_EQ(cap.calls.load(), 0);
    // After the fresh 250 ms timeout elapses, the watchdog fires once.
    CHECK_MSG(wait_for([&] { return cap.calls.load() >= 1; }, 2000), "watchdog did not fire after WatchdogLongOp exited");
    CHECK_EQ(nxrt::watchdog_fire_count() - base, 1u);
    nxrt::watchdog_stop();
}

NXTEST(thread_dump_includes_named_unregistered_thread) {
    using SetDescFn = HRESULT(WINAPI*)(HANDLE, PCWSTR);
    const auto set_desc =
        reinterpret_cast<SetDescFn>(reinterpret_cast<void*>(GetProcAddress(GetModuleHandleW(L"kernel32.dll"), "SetThreadDescription")));
    if (!set_desc) return;  // Windows build without SetThreadDescription

    volatile bool stop = false;
    std::atomic<bool> ready{false};
    std::thread th([&] {
        set_desc(GetCurrentThread(), L"test-unreg-gpu");
        ready = true;
        watchdog_test_spin(&stop);
    });
    CHECK(wait_for([&] { return ready.load(); }, 2000));
    std::this_thread::sleep_for(milliseconds(50));
    CHECK_MSG(nxrt::symbols_load_map() > 0, "no linker map next to the exe");
    const std::string d = nxrt::diag_thread_dump();
    stop = true;
    th.join();
    CHECK_MSG(has(d, "thread test-unreg-gpu tid="), "named unregistered thread missing from the dump");
    CHECK_MSG(has(d, "(unregistered)"), "unregistered marker missing from the dump");
    CHECK_MSG(has(d, "watchdog_test_spin"), "unregistered thread stack frame missing from the dump");
}

namespace {

struct LogCapture {
    std::mutex mu;
    std::vector<std::string> lines;
    nxrt::LogLevel saved_level;

    static void sink(nxrt::LogLevel, const char* line, void* user) {
        auto* self = static_cast<LogCapture*>(user);
        std::lock_guard<std::mutex> lk(self->mu);
        self->lines.emplace_back(line);
    }

    LogCapture() : saved_level(nxrt::log_level()) {
        nxrt::log_set_level(nxrt::LogLevel::Info);
        nxrt::log_set_sink(&LogCapture::sink, this);
    }
    ~LogCapture() {
        nxrt::log_set_sink(nullptr, nullptr);
        nxrt::log_set_level(saved_level);
    }
    bool has_line(const char* a, const char* b = "") {
        std::lock_guard<std::mutex> lk(mu);
        for (const std::string& l : lines) {
            if (l.find(a) != std::string::npos && l.find(b) != std::string::npos) return true;
        }
        return false;
    }
};

}  // namespace

NXTEST(recovered_freeze_clears_report_and_logs_recovery) {
    nxrt::diag_frame_tick();
    const std::string rep = temp_file("recovered");
    std::remove(rep.c_str());

    LogCapture logs;
    FireCapture cap;
    nxrt::WatchdogOptions opt;
    opt.seconds = 0.3;
    opt.poll_ms = 20;
    opt.report_path = rep.c_str();
    opt.on_fire = capture_fire;
    opt.user = &cap;
    nxrt::watchdog_start(opt);

    CHECK_MSG(wait_for([&] { return cap.calls.load() >= 1; }, 2000), "watchdog did not fire");
    CHECK_MSG(file_exists(rep), "freeze report file was not created");

    // Tick frames steadily past the recovery window (min(2.0, 0.3) = 0.3 s, >= 3 frames).
    bool cleared = false;
    const auto deadline = steady_clock::now() + milliseconds(2500);
    while (steady_clock::now() < deadline) {
        nxrt::diag_frame_tick();
        std::this_thread::sleep_for(milliseconds(30));
        if (!file_exists(rep)) {
            cleared = true;
            break;
        }
    }
    nxrt::watchdog_stop();
    CHECK_MSG(cleared, "freeze report file was not cleared after sustained frame recovery");
    CHECK_MSG(!file_exists(rep), "freeze report file reappeared after stop");
    CHECK_MSG(logs.has_line("watchdog: recovered after ", "cleared freeze report"),
              "recovery log line missing");
    std::remove(rep.c_str());
}

NXTEST(progress_heartbeats_do_not_clear_freeze_report) {
    nxrt::diag_frame_tick();
    const std::string rep = temp_file("progress_only");
    std::remove(rep.c_str());

    FireCapture cap;
    nxrt::WatchdogOptions opt;
    opt.seconds = 0.3;
    opt.poll_ms = 20;
    opt.report_path = rep.c_str();
    opt.on_fire = capture_fire;
    opt.user = &cap;
    nxrt::watchdog_start(opt);

    CHECK_MSG(wait_for([&] { return cap.calls.load() >= 1; }, 2000), "watchdog did not fire");
    CHECK_MSG(file_exists(rep), "freeze report file was not created");

    // Non-frame heartbeats (e.g. minimized unfocused pause or background worker progress) keep the
    // watchdog from refiring, but must never erase an active freeze report while no frames render.
    const auto end = steady_clock::now() + milliseconds(700);
    while (steady_clock::now() < end) {
        nxrt::diag_progress();
        std::this_thread::sleep_for(milliseconds(30));
    }
    nxrt::watchdog_stop();
    CHECK_MSG(file_exists(rep), "progress heartbeats cleared the freeze report without real frames");
    CHECK_MSG(has(read_file(rep), "FREEZE:"), "freeze report content lost");
    std::remove(rep.c_str());
}

NXTEST(brief_burst_or_single_frame_keeps_freeze_report) {
    nxrt::diag_frame_tick();
    const std::string rep = temp_file("brief_burst");
    std::remove(rep.c_str());

    FireCapture cap;
    nxrt::WatchdogOptions opt;
    opt.seconds = 0.8;
    opt.poll_ms = 20;
    opt.report_path = rep.c_str();
    opt.on_fire = capture_fire;
    opt.user = &cap;
    nxrt::watchdog_start(opt);

    CHECK_MSG(wait_for([&] { return cap.calls.load() >= 1; }, 3000), "watchdog did not fire");
    CHECK_MSG(file_exists(rep), "freeze report file was not created");

    // A quick catch-up burst followed by silence (simulating a user closing or killing a still-frozen
    // process shortly after a few frames squeak out) must not clear the freeze report.
    for (int i = 0; i < 5; ++i) nxrt::diag_frame_tick();
    std::this_thread::sleep_for(milliseconds(300));
    CHECK_MSG(file_exists(rep), "brief frame burst cleared the freeze report too early");
    nxrt::watchdog_stop();
    CHECK_MSG(file_exists(rep), "watchdog_stop cleared an unrecovered freeze report");
    std::remove(rep.c_str());
}

NXTEST(stalled_gap_restarts_recovery_window) {
    nxrt::diag_frame_tick();
    const std::string rep = temp_file("gap_restart");
    std::remove(rep.c_str());

    FireCapture cap;
    nxrt::WatchdogOptions opt;
    // threshold_s > kRecoverySeconds (2.0 s) so a 2.2 s gap exceeds recovery_s without refiring the watchdog.
    opt.seconds = 3.0;
    opt.poll_ms = 25;
    opt.report_path = rep.c_str();
    opt.on_fire = capture_fire;
    opt.user = &cap;
    nxrt::watchdog_start(opt);

    CHECK_MSG(wait_for([&] { return cap.calls.load() >= 1; }, 5000), "watchdog did not fire");
    CHECK_MSG(file_exists(rep), "freeze report file was not created");

    // Initial burst of 4 frames, then stall for 2.2 s (> 2.0 s recovery_s), then 1 stray frame and stop.
    // The 2.2 s stall must restart the recovery window so the stray frame does not clear the report.
    for (int i = 0; i < 4; ++i) nxrt::diag_frame_tick();
    std::this_thread::sleep_for(milliseconds(2200));
    nxrt::diag_frame_tick();
    std::this_thread::sleep_for(milliseconds(100));
    nxrt::watchdog_stop();
    CHECK_MSG(file_exists(rep), "stalled gap + single stray frame should not clear the freeze report");
    std::remove(rep.c_str());
}

NXTEST(recovered_then_frozen_again_writes_fresh_report) {
    nxrt::diag_frame_tick();
    const std::string rep = temp_file("refreeze");
    std::remove(rep.c_str());

    FireCapture cap;
    nxrt::WatchdogOptions opt;
    opt.seconds = 0.3;
    opt.poll_ms = 20;
    opt.report_path = rep.c_str();
    opt.on_fire = capture_fire;
    opt.user = &cap;
    nxrt::watchdog_start(opt);

    // First transient freeze -> recovers and clears the report.
    CHECK_MSG(wait_for([&] { return cap.calls.load() >= 1; }, 2000), "first freeze did not fire");
    CHECK_MSG(file_exists(rep), "first freeze report was not created");
    const auto deadline = steady_clock::now() + milliseconds(2500);
    while (steady_clock::now() < deadline && file_exists(rep)) {
        nxrt::diag_frame_tick();
        std::this_thread::sleep_for(milliseconds(30));
    }
    CHECK_MSG(!file_exists(rep), "first freeze report was not cleared on recovery");

    // Second genuine freeze -> stays frozen until stop, so the fresh report must remain on disk.
    CHECK_MSG(wait_for([&] { return cap.calls.load() >= 2; }, 2000), "second freeze did not fire");
    nxrt::watchdog_stop();
    CHECK_MSG(file_exists(rep), "second unrecovered freeze report missing");
    CHECK_MSG(has(read_file(rep), "FREEZE:"), "second freeze report content missing");
    std::remove(rep.c_str());
}

NXTEST(manual_dump_request_is_not_cleared_by_recovery) {
    nxrt::diag_frame_tick();
    const std::string req = exe_dir() + "\\dump_threads." + std::to_string(GetCurrentProcessId());
    const std::string rep = temp_file("manual_after_freeze");
    std::remove(req.c_str());
    std::remove(rep.c_str());

    FireCapture cap;
    nxrt::WatchdogOptions opt;
    opt.seconds = 0.3;
    opt.poll_ms = 20;
    opt.report_path = rep.c_str();
    opt.on_fire = capture_fire;
    opt.user = &cap;
    nxrt::watchdog_start(opt);

    CHECK_MSG(wait_for([&] { return cap.calls.load() >= 1; }, 2000), "watchdog did not fire");
    CHECK_MSG(file_exists(rep), "freeze report was not created");

    // Overwrite report_path via a manual dump_threads request before recovery finishes.
    FILE* f = std::fopen(req.c_str(), "wb");
    CHECK(f != nullptr);
    if (f) std::fclose(f);
    CHECK_MSG(wait_for([&] { return !file_exists(req) && has(read_file(rep), "THREAD DUMP REQUESTED"); }, 3000),
              "manual dump request was not written");

    // Recover frames well past the recovery window: the manually requested dump must stay on disk.
    const auto end = steady_clock::now() + milliseconds(700);
    while (steady_clock::now() < end) {
        nxrt::diag_frame_tick();
        std::this_thread::sleep_for(milliseconds(30));
    }
    nxrt::watchdog_stop();
    CHECK_MSG(file_exists(rep), "recovery deleted a manually requested dump_threads file");
    CHECK_MSG(has(read_file(rep), "THREAD DUMP REQUESTED"), "manual dump content missing");
    std::remove(req.c_str());
    std::remove(rep.c_str());
}

NXTEST(deferred_delete_retries_after_lock_release) {
    nxrt::diag_frame_tick();
    const std::string rep = temp_file("locked_recovery");
    std::remove(rep.c_str());

    LogCapture logs;
    FireCapture cap;
    nxrt::WatchdogOptions opt;
    opt.seconds = 0.3;
    opt.poll_ms = 20;
    opt.report_path = rep.c_str();
    opt.on_fire = capture_fire;
    opt.user = &cap;
    nxrt::watchdog_start(opt);

    CHECK_MSG(wait_for([&] { return cap.calls.load() >= 1; }, 2000), "watchdog did not fire");
    CHECK_MSG(file_exists(rep), "freeze report file was not created");

    // Hold the freeze report open with no delete sharing (simulating a transient AV scan lock on Windows).
    HANDLE lock_h = CreateFileA(rep.c_str(), GENERIC_READ, 0, nullptr, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, nullptr);
    CHECK_MSG(lock_h != INVALID_HANDLE_VALUE, "could not lock freeze report file for test");

    // Recover while locked: recovery should log (and defer deletion if OS enforced the share lock).
    const auto recover_deadline = steady_clock::now() + milliseconds(2500);
    while (steady_clock::now() < recover_deadline && !logs.has_line("watchdog: recovered after ")) {
        nxrt::diag_frame_tick();
        std::this_thread::sleep_for(milliseconds(30));
    }
    CHECK_MSG(logs.has_line("watchdog: recovered after "), "recovery did not trigger while file was locked");

    if (lock_h != INVALID_HANDLE_VALUE) CloseHandle(lock_h);

    // Once released, a subsequent poll must finish deleting the deferred freeze report.
    const auto clear_deadline = steady_clock::now() + milliseconds(2000);
    while (steady_clock::now() < clear_deadline && file_exists(rep)) {
        nxrt::diag_frame_tick();
        std::this_thread::sleep_for(milliseconds(30));
    }
    nxrt::watchdog_stop();
    CHECK_MSG(!file_exists(rep), "deferred freeze report was not removed after lock release");
    std::remove(rep.c_str());
}

NXTEST(capture_stack_guarded_bounds_and_suspended_thread) {
    CHECK(!nxrt::stack_walk_faulting());
    Worker w("guarded-walk");
    w.spin = true;
    w.start();
    CHECK(wait_for([&] { return w.ready.load(); }, 2000));
    HANDLE h = OpenThread(THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT | THREAD_QUERY_INFORMATION, FALSE,
                          GetThreadId(static_cast<HANDLE>(w.th.native_handle())));
    REQUIRE(h != nullptr);

    // Real suspended thread walk stays inside its TEB stack bounds without faulting.
    REQUIRE(SuspendThread(h) != static_cast<DWORD>(-1));
    CONTEXT tc{};
    tc.ContextFlags = CONTEXT_CONTROL | CONTEXT_INTEGER;
    const bool got = GetThreadContext(h, &tc) != 0;
    uint64_t frames[32] = {};
    bool faulted = true;
    size_t n = 0;
    if (got) n = nxrt::detail::capture_stack_guarded(h, &tc, frames, 32, &faulted);

    // Out-of-bounds RSP (e.g. switched/corrupt stack pointer) returns Rip only without touching memory.
    CONTEXT bad = tc;
    bad.Rip = 0x12345678ull;
    bad.Rsp = 0x1000ull;
    uint64_t bad_frames[8] = {};
    bool bad_faulted = true;
    const size_t bad_n = nxrt::detail::capture_stack_guarded(h, &bad, bad_frames, 8, &bad_faulted);

    // Zero Rip with out-of-bounds RSP returns 0 frames; max == 0 returns 0 frames.
    bad.Rip = 0;
    bool zero_faulted = true;
    const size_t zero_n = nxrt::detail::capture_stack_guarded(h, &bad, bad_frames, 8, &zero_faulted);
    const size_t empty_n = nxrt::detail::capture_stack_guarded(h, &tc, bad_frames, 0, &zero_faulted);

    ResumeThread(h);
    CloseHandle(h);
    w.join();

    CHECK(got);
    CHECK(n >= 1);
    CHECK(!faulted);
    CHECK_EQ(bad_n, 1u);
    CHECK_EQ(bad_frames[0], 0x12345678ull);
    CHECK(!bad_faulted);
    CHECK_EQ(zero_n, 0u);
    CHECK_EQ(empty_n, 0u);
    CHECK(!nxrt::stack_walk_faulting());
}

NXTEST(capture_stack_guarded_recovers_av_and_restores_page_guard) {
    CHECK(!nxrt::stack_walk_faulting());
    volatile size_t sz = 64;
    volatile void* sink = nullptr;
    std::atomic<bool> ready{false};
    volatile bool stop = false;
    std::thread th([&] { watchdog_test_frameptr(&sz, &sink, &ready, &stop); });
    CHECK(wait_for([&] { return ready.load(std::memory_order_acquire); }, 2000));

    HANDLE h = OpenThread(THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT | THREAD_QUERY_INFORMATION, FALSE,
                          GetThreadId(static_cast<HANDLE>(th.native_handle())));
    REQUIRE(h != nullptr);

    void* guard_page = VirtualAlloc(nullptr, 0x1000, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE | PAGE_GUARD);
    REQUIRE(guard_page != nullptr);

    REQUIRE(SuspendThread(h) != static_cast<DWORD>(-1));
    CONTEXT tc{};
    tc.ContextFlags = CONTEXT_CONTROL | CONTEXT_INTEGER;
    const bool got = GetThreadContext(h, &tc) != 0;

    // 1. Valid starting stack bounds, but corrupt frame pointer -> EXCEPTION_ACCESS_VIOLATION inside RtlVirtualUnwind.
    CONTEXT av = tc;
    av.Rbp = 0x1000ull;   // inside the unmapped NULL guard zone, safe against small negative offsets
    uint64_t av_frames[16] = {};
    bool av_faulted = false;
    const size_t av_n = got ? nxrt::detail::capture_stack_guarded(h, &av, av_frames, 16, &av_faulted) : 0;
    const bool av_flag_after = nxrt::stack_walk_faulting();

    // 2. Valid starting stack bounds, but frame pointer points into a PAGE_GUARD page -> STATUS_GUARD_PAGE_VIOLATION + restore.
    CONTEXT gp = tc;
    gp.Rbp = reinterpret_cast<DWORD64>(guard_page) + 0x800ull;
    uint64_t gp_frames[16] = {};
    bool gp_faulted = false;
    const size_t gp_n = got ? nxrt::detail::capture_stack_guarded(h, &gp, gp_frames, 16, &gp_faulted) : 0;
    const bool gp_flag_after = nxrt::stack_walk_faulting();

    ResumeThread(h);
    CloseHandle(h);
    stop = true;
    th.join();

    MEMORY_BASIC_INFORMATION mbi{};
    const bool q_ok = VirtualQuery(guard_page, &mbi, sizeof mbi) == sizeof mbi;
    VirtualFree(guard_page, 0, MEM_RELEASE);

    CHECK(got);
    CHECK(av_faulted);
    CHECK(av_n >= 1);
    CHECK_EQ(av_frames[0], av.Rip);
    CHECK(!av_flag_after);

    CHECK(gp_faulted);
    CHECK(gp_n >= 1);
    CHECK_EQ(gp_frames[0], gp.Rip);
    CHECK(!gp_flag_after);
    CHECK(q_ok);
    CHECK((mbi.Protect & PAGE_GUARD) != 0);
    CHECK(!nxrt::stack_walk_faulting());
}
