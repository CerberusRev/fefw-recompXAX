// SPDX-License-Identifier: GPL-3.0-or-later
// Idea adapted from SuperMarioWonderRecomp runtime/src/kernel_watch.cpp (MIT, Copyright (c) 2026 BelmanteGu); see THIRD_PARTY_NOTICES.md.
// Freeze watchdog (declared in nxrt/diag.h): a thread that notices when diag_frame_tick() stops advancing and then dumps
// every registered thread's host stack and guest registers to the log and a report file. It also honours a
// "dump_threads" request file next to the exe.
#include <windows.h>
#include <psapi.h>
#include <tlhelp32.h>

#include <algorithm>
#include <atomic>
#include <cctype>
#include <chrono>
#include <condition_variable>
#include <cstdarg>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <mutex>
#include <string>
#include <thread>
#include <utility>
#include <vector>

#include "nxrt/config.h"
#include "nxrt/diag.h"
#include "nxrt/gauge.h"
#include "nxrt/dispatch.h"
#include "nxrt/game.h"
#include "nxrt/kernel.h"
#include "nxrt/log.h"
#include "nxrt/memguard.h"
#include "nxrt/symbols.h"
#include "stackwalk.h"

namespace nxrt {
namespace {

constexpr size_t kMaxFrames = 48;
constexpr size_t kMaxExtraThreads = 64;
// Sustained frame presentation required after a watchdog freeze before clearing the report file: guards against
// single stray frames, brief catch-up bursts, or non-frame progress heartbeats while the game is still wedged.
constexpr uint64_t kRecoveryFrames = 3;
constexpr double kRecoverySeconds = 2.0;
using Clock = std::chrono::steady_clock;

std::atomic<uint64_t> g_frames{0};
std::atomic<uint64_t> g_progress{0};   // heartbeats that are not frames (diag_progress)
std::atomic<int> g_long_ops{0};        // active synchronous long operations (WatchdogLongOp)
std::atomic<uint32_t> g_fires{0};
std::atomic<bool> g_running{false};

enum class Status : uint8_t { NoSuspend, NoContext, Ok };

// One thread as read by the dump. Phase one (suspend, read, resume) only writes into storage that was sized
// before the first SuspendThread; formatting happens after every thread is running again.
struct ThreadDump {
    ThreadRecord rec;                    // copied from the registry (or Toolhelp snapshot) before any suspension
    Status status = Status::NoSuspend;
    bool unregistered = false;           // host thread not in the guest/render registry (e.g. FSR, Streamline, driver)
    bool have_guest = false;
    uint64_t guest_lr = 0, guest_sp = 0, guest_fp = 0;
    uint64_t cpu_user_ms = 0, cpu_kernel_ms = 0;   // CPU time the thread has used so far: two dumps tell a busy thread from a waiting one
    size_t nframes = 0;
    uint64_t frames[kMaxFrames] = {};
};

// Appends a formatted number (never a string argument: the buffer is fixed size).
void appendf(std::string& out, const char* fmt, ...) {
    char b[256];
    va_list ap;
    va_start(ap, fmt);
    int n = std::vsnprintf(b, sizeof b, fmt, ap);
    va_end(ap);
    if (n > 0) out.append(b, static_cast<size_t>(n) < sizeof b ? static_cast<size_t>(n) : sizeof b - 1);
}

// Best-effort name for an unregistered host thread: Windows thread description first (e.g. "AMD FSR Presenter Thread"),
// else "[module.dll]" from its Win32 start address. Called before any thread is suspended.
std::string unregistered_thread_name(HANDLE h, bool& has_desc) {
    has_desc = false;
    using GetDescFn = HRESULT(WINAPI*)(HANDLE, PWSTR*);
    static const GetDescFn get_desc =
        reinterpret_cast<GetDescFn>(reinterpret_cast<void*>(GetProcAddress(GetModuleHandleW(L"kernel32.dll"), "GetThreadDescription")));
    if (get_desc) {
        PWSTR w = nullptr;
        if (SUCCEEDED(get_desc(h, &w)) && w) {
            std::string s;
            for (PWSTR p = w; *p && s.size() < 64; ++p) s += (*p < 128) ? static_cast<char>(*p) : '?';
            LocalFree(w);
            if (!s.empty()) {
                has_desc = true;
                return s;
            }
        }
    }
    using NtQit = LONG(WINAPI*)(HANDLE, int, PVOID, ULONG, PULONG);
    static const NtQit qit =
        reinterpret_cast<NtQit>(reinterpret_cast<void*>(GetProcAddress(GetModuleHandleW(L"ntdll.dll"), "NtQueryInformationThread")));
    void* start = nullptr;
    if (qit && qit(h, 9 /* ThreadQuerySetWin32StartAddress */, &start, sizeof start, nullptr) == 0 && start) {
        HMODULE m = nullptr;
        char path[MAX_PATH];
        if (GetModuleHandleExA(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                               static_cast<LPCSTR>(start), &m) &&
            GetModuleFileNameA(m, path, sizeof path)) {
            const char* base = std::strrchr(path, '\\');
            return std::string("[") + (base ? base + 1 : path) + "]";
        }
    }
    return "[?]";
}

bool contains_ci(const std::string& haystack, const char* needle) {
    const size_t nlen = std::strlen(needle);
    if (nlen == 0 || haystack.size() < nlen) return false;
    for (size_t i = 0; i + nlen <= haystack.size(); ++i) {
        size_t j = 0;
        while (j < nlen && std::tolower(static_cast<unsigned char>(haystack[i + j])) ==
                               std::tolower(static_cast<unsigned char>(needle[j]))) {
            ++j;
        }
        if (j == nlen) return true;
    }
    return false;
}

bool is_gpu_or_driver_module(const std::string& text) {
    static constexpr const char* kModules[] = {
        "nvoglv", "nvwgf2", "nvgpucomp", "nvngx", "nvlowlatency",
        "amdvlk", "amdxc", "atio6axx", "atidxx", "aticfx", "amd_fidelityfx",
        "igvk", "igd", "vulkan", "dxgi", "d3d", "win32u",
        "sl.interposer", "sl.dlss", "sl.common", "sl.reflex", "sl.pcl", "libxess",
    };
    for (const char* m : kModules) {
        if (contains_ci(text, m)) return true;
    }
    return false;
}

// Phase one. The registry snapshot, process thread enumeration and every allocation happen before the first thread is
// suspended. While a thread is suspended nothing allocates and nothing logs, because the suspended thread may hold the
// heap or the log lock.
void collect_threads(std::vector<ThreadDump>& out) {
    // Private handle duplicates (made under the registry lock): a thread unregistering mid-dump cannot close or recycle ours.
    std::vector<ThreadRecord> recs = diag_threads_dup();
    struct Release {
        std::vector<ThreadRecord>& v;
        ~Release() { diag_threads_release(v); }   // runs on every path; CloseHandle does not allocate, and all threads are resumed by then
    } release{recs};
    std::vector<HANDLE> extra_handles;
    struct CloseExtras {
        std::vector<HANDLE>& v;
        ~CloseExtras() {
            for (HANDLE h : v)
                if (h) CloseHandle(h);
        }
    } close_extras{extra_handles};

    const DWORD self = GetCurrentThreadId();
    std::vector<DWORD> seen;
    seen.reserve(recs.size() + 1);
    seen.push_back(self);

    out.clear();
    out.reserve(recs.size() + kMaxExtraThreads);
    for (ThreadRecord& r : recs) {
        if (r.host_tid == self) continue;  // the calling thread is not dumped
        seen.push_back(r.host_tid);
        out.emplace_back();
        out.back().rec = r;                // copy: recs keeps the handle so the release above closes it
    }

    // Also include unregistered named or GPU/driver/upscaler threads (e.g. AMD FSR presenter/interpolation, Streamline,
    // NVIDIA/AMD/Intel driver threads) so freezes inside third-party GPU stacks show up in the report. Filtering before
    // suspension avoids touching unrelated OS threadpool/COM threads; handles and names are gathered before any suspend.
    HANDLE snap = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
    if (snap != INVALID_HANDLE_VALUE) {
        THREADENTRY32 te{};
        te.dwSize = sizeof te;
        const DWORD pid = GetCurrentProcessId();
        if (Thread32First(snap, &te)) {
            do {
                if (te.th32OwnerProcessID != pid) continue;
                if (extra_handles.size() >= kMaxExtraThreads) break;
                if (std::find(seen.begin(), seen.end(), te.th32ThreadID) != seen.end()) continue;
                HANDLE h = OpenThread(THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT | THREAD_QUERY_INFORMATION, FALSE, te.th32ThreadID);
                if (!h) continue;
                bool has_desc = false;
                std::string name = unregistered_thread_name(h, has_desc);
                if (!has_desc && !is_gpu_or_driver_module(name)) {
                    CloseHandle(h);
                    continue;
                }
                seen.push_back(te.th32ThreadID);
                extra_handles.push_back(h);
                out.emplace_back();
                ThreadDump& d = out.back();
                d.rec.name = std::move(name);
                d.rec.host_tid = te.th32ThreadID;
                d.rec.host_handle = h;
                d.unregistered = true;
            } while (Thread32Next(snap, &te));
        }
        CloseHandle(snap);
    }

    for (ThreadDump& d : out) {
        HANDLE h = static_cast<HANDLE>(d.rec.host_handle);
        if (h) {
            FILETIME created, exited, kernel_t, user_t;
            if (GetThreadTimes(h, &created, &exited, &kernel_t, &user_t)) {
                d.cpu_kernel_ms = ((static_cast<uint64_t>(kernel_t.dwHighDateTime) << 32) | kernel_t.dwLowDateTime) / 10000;
                d.cpu_user_ms = ((static_cast<uint64_t>(user_t.dwHighDateTime) << 32) | user_t.dwLowDateTime) / 10000;
            }
        }
        if (h == nullptr || SuspendThread(h) == static_cast<DWORD>(-1)) {
            d.status = Status::NoSuspend;
            continue;  // not suspended, nothing to resume
        }
        CONTEXT tc{};
        tc.ContextFlags = CONTEXT_CONTROL | CONTEXT_INTEGER;
        uint64_t frames[kMaxFrames];
        size_t n = 0;
        const bool got = GetThreadContext(h, &tc) != 0;
        bool walk_faulted = false;   // a frame the walk could not read: the dump keeps the frames before it
        if (got) n = detail::capture_stack_guarded(h, &tc, frames, kMaxFrames, &walk_faulted);
        bool have_guest = false;
        uint64_t glr = 0, gsp = 0, gfp = 0;
        if (got && d.rec.ctx) {
            ::Ctx* c = d.rec.ctx;
            glr = lr(c);
            gsp = sp(c);
            gfp = fp(c);
            have_guest = true;
        }
        ResumeThread(h);  // resumed before anything else touches the thread's data
        // logged only now: the suspended thread may have held the log's lock
        if (walk_faulted) NXLOG_W("watchdog", "stack walk of thread %s faulted after %zu frames: its stack is cut short", d.rec.name.c_str(), n);
        if (!got) {
            d.status = Status::NoContext;
            continue;
        }
        d.status = Status::Ok;
        d.nframes = n;
        std::memcpy(d.frames, frames, n * sizeof(uint64_t));
        d.have_guest = have_guest;
        d.guest_lr = glr;
        d.guest_sp = gsp;
        d.guest_fp = gfp;
    }
    for (ThreadDump& d : out) d.rec.host_handle = nullptr;   // the copies are about to dangle; phase two never needs them
}

// Phase two: text for the collected threads. Runs with every thread resumed.
std::string format_threads(const std::vector<ThreadDump>& threads) {
    std::string out;
    for (const ThreadDump& d : threads) {
        if (d.unregistered) {
            if (d.status != Status::Ok) continue;   // short-lived host thread exited before suspension
            out += "thread ";
            out += d.rec.name;
            out += " tid=";
            appendf(out, "%lu", static_cast<unsigned long>(d.rec.host_tid));
            out += " (unregistered)\n";
            appendf(out, "  cpu: user %llu ms, kernel %llu ms\n", static_cast<unsigned long long>(d.cpu_user_ms),
                    static_cast<unsigned long long>(d.cpu_kernel_ms));
            for (size_t i = 0; i < d.nframes; i++) {
                out += "  #";
                appendf(out, "%zu ", i);
                out += symbols_describe(d.frames[i]);
                out += '\n';
            }
            continue;
        }
        out += "thread ";
        out += d.rec.name;
        out += " tid=";
        appendf(out, "%lu", static_cast<unsigned long>(d.rec.host_tid));
        out += " guest_tid=";
        appendf(out, "%llu", static_cast<unsigned long long>(d.rec.guest_tid));
        out += '\n';
        appendf(out, "  cpu: user %llu ms, kernel %llu ms\n", static_cast<unsigned long long>(d.cpu_user_ms), static_cast<unsigned long long>(d.cpu_kernel_ms));
        if (d.status == Status::NoSuspend) {
            out += "  (could not suspend)\n";
            continue;
        }
        if (d.status == Status::NoContext) {
            out += "  (could not read thread context)\n";
            continue;
        }
        if (d.have_guest) {
            appendf(out, "  guest: lr=%016llx sp=%016llx fp=%016llx\n", static_cast<unsigned long long>(d.guest_lr),
                    static_cast<unsigned long long>(d.guest_sp), static_cast<unsigned long long>(d.guest_fp));
        } else {
            out += "  guest: (no guest context)\n";
        }
        std::string chain;
        uint64_t last = 0;
        for (size_t i = 0; i < d.nframes; i++) {
            const uint64_t g = guest_function_of(d.frames[i]);
            if (!g || g == last) continue;
            if (!chain.empty()) chain += " <- ";
            appendf(chain, "f_%llx", static_cast<unsigned long long>(g));
            last = g;
        }
        if (!chain.empty()) {
            out += "  guest call stack: ";
            out += chain;
            out += '\n';
        }
        for (size_t i = 0; i < d.nframes; i++) {
            out += "  #";
            appendf(out, "%zu ", i);
            out += symbols_describe(d.frames[i]);
            out += '\n';
        }
    }
    return out;
}

// Why a freeze report needs these numbers: the game can disappear without a
// HOST EXCEPTION when Windows runs out of commit, and the old report then only
// said "no frame tick" while the last opened files pointed at audio. Recording
// the process footprint, the guard's limit and the machine's remaining memory
// makes the next report distinguish a deadlock from an exhausted system.
std::string memory_text(const char* when) {
    PROCESS_MEMORY_COUNTERS_EX pmc{};
    pmc.cb = sizeof pmc;
    const bool got = GetProcessMemoryInfo(GetCurrentProcess(), reinterpret_cast<PROCESS_MEMORY_COUNTERS*>(&pmc), sizeof pmc) != 0;
    MEMORYSTATUSEX ms{};
    ms.dwLength = sizeof ms;
    const bool got_system = GlobalMemoryStatusEx(&ms) != 0;
    const double gb = 1024.0 * 1024.0 * 1024.0;
    char b[512];
    std::string out = "memory at ";
    out += (when && when[0]) ? when : "freeze";
    out += ":\n";
    if (got) {
        const uint64_t priv = memguard_commit_bytes(pmc.PrivateUsage, pmc.PagefileUsage);
        std::snprintf(b, sizeof b,
                      "  private commit %.2f GB, working set %.2f GB, peak working set %.2f GB, pagefile %.2f GB\n",
                      static_cast<double>(priv) / gb, static_cast<double>(pmc.WorkingSetSize) / gb,
                      static_cast<double>(pmc.PeakWorkingSetSize) / gb, static_cast<double>(pmc.PagefileUsage) / gb);
        out += b;
    } else {
        out += "  private commit: the query failed\n";
    }
    // The guard's own parser, so the report names the limit the guard enforces (invalid or non-positive text falls back to 8.0)
    const double limit_gb =
        memguard_limit_gb(config_get_str("memory", "limit_gb", game::info().platform == game::Platform::Switch2 ? "16" : "8").c_str());
    std::snprintf(b, sizeof b, "  host footprint %.2f GB (peak %.2f GB), guard limit %.1f GB ([memory] limit_gb), guard %s\n",
                  static_cast<double>(memguard_footprint_host()) / gb, static_cast<double>(memguard_peak()) / gb, limit_gb,
                  memguard_running() ? "running" : "not running");
    out += b;
    if (got_system) {
        std::snprintf(b, sizeof b, "  system RAM %.2f GB free of %.2f GB; commit %.2f GB free of %.2f GB\n",
                      static_cast<double>(ms.ullAvailPhys) / gb, static_cast<double>(ms.ullTotalPhys) / gb,
                      static_cast<double>(ms.ullAvailPageFile) / gb, static_cast<double>(ms.ullTotalPageFile) / gb);
        out += b;
    }
    MemGuardVideo video;
    if (memguard_video(&video)) {
        std::snprintf(b, sizeof b, "  video memory %.2f GB in use of a %.2f GB budget (%s, heap %.2f GB), driver allocations %.2f GB\n",
                      static_cast<double>(video.usage) / gb, static_cast<double>(video.budget) / gb, video.exact ? "driver figures" : "estimates",
                      static_cast<double>(video.heap) / gb, static_cast<double>(video.driver_bytes) / gb);
        out += b;
    }
    std::snprintf(b, sizeof b, "  presented frames %llu\n", static_cast<unsigned long long>(diag_frame_count()));
    out += b;
    return out;
}

std::string dump_text() {
    std::vector<ThreadDump> threads;
    collect_threads(threads);
    std::string out = format_threads(threads);
    out += "last files opened (oldest first):\n";
    const std::vector<std::string> files = diag_recent_files();
    if (files.empty()) out += "  (none)\n";
    for (const std::string& f : files) {
        out += "  ";
        out += f;
        out += '\n';
    }
    return out;
}

// Writes each line of the text to the log at Error level (tag "watchdog").
void log_lines(const std::string& text) {
    size_t s = 0;
    while (s < text.size()) {
        size_t e = text.find('\n', s);
        if (e == std::string::npos) e = text.size();
        const std::string line = text.substr(s, e - s);
        NXLOG_E("watchdog", "%s", line.c_str());
        s = e + 1;
    }
}

bool write_report(const std::string& path, const std::string& text) {
    if (path.empty()) return false;
    FILE* f = std::fopen(path.c_str(), "wb");
    if (!f) {
        NXLOG_W("watchdog", "cannot write report file %s", path.c_str());
        return false;
    }
    std::fwrite(text.data(), 1, text.size(), f);
    std::fclose(f);
    return true;
}

std::mutex g_report_mu;
std::vector<std::string (*)()> g_reports;

std::string extra_reports() {
    std::vector<std::string (*)()> fns;
    {
        std::lock_guard<std::mutex> lk(g_report_mu);
        fns = g_reports;
    }
    std::string out;
    for (auto fn : fns) out += fn();
    return out;
}

// Header line, then every section of the dump. Goes to the log and the report file; returns the full text for on_fire.
std::string emit_dump(const std::string& report_path, const std::string& header, bool* wrote_file = nullptr) {
    const std::string text = diag_full_dump(header.c_str(), "freeze");
    log_lines(text);
    const bool wrote = write_report(report_path, text);
    if (wrote_file) *wrote_file = wrote;
    return text;
}

std::string exe_path() {
    char b[4096];
    const DWORD n = GetModuleFileNameA(nullptr, b, sizeof b);
    return std::string(b, n);
}

std::string exe_dir(const std::string& path) {
    const size_t s = path.find_last_of("\\/");
    return s == std::string::npos ? std::string() : path.substr(0, s);
}

// The exe path with its extension replaced by _freeze.txt.
std::string default_report_path(const std::string& path) {
    std::string base = path;
    const size_t dot = path.find_last_of('.');
    const size_t sl = path.find_last_of("\\/");
    if (dot != std::string::npos && (sl == std::string::npos || dot > sl)) base.erase(dot);
    return base + "_freeze.txt";
}

struct Control {
    std::mutex ctl;  // serialises watchdog_start / watchdog_stop
    std::mutex m;    // guards `stop`; the thread sleeps on `cv`
    std::condition_variable cv;
    bool stop = false;
    std::thread th;
    // Parameters, written by watchdog_start before the thread is created.
    double threshold_s = 0;
    double boot_threshold_s = 0;   // until the first frame tick ([diag] watchdog_boot_seconds)
    double recovery_s = 0;         // sustained frame flow after a freeze before clearing the report file
    uint32_t poll_ms = 250;
    std::string report_path;   // "" = no file
    std::string request_path;  // <exe dir>\dump_threads
    void (*on_fire)(const char* dump, void* user) = nullptr;
    void* user = nullptr;
};

// Intentionally never destroyed: a joinable std::thread must not die during static destruction.
Control& control() {
    static Control* c = new Control;
    return *c;
}

void run_loop(Control* c) {
    log_set_thread_name("watchdog");
    Clock::time_point last_change = Clock::now();  // idle time counts from the start, then from the last tick
    uint64_t last_seen = g_frames.load(std::memory_order_relaxed);
    uint64_t last_progress = g_progress.load(std::memory_order_relaxed);
    bool fired = false;
    bool unrecovered_freeze = false;      // a watchdog freeze fired and sustained frame recovery has not yet been observed
    bool report_from_freeze = false;      // c->report_path currently holds an auto-freeze dump (not a manual dump_threads)
    bool pending_report_delete = false;   // deferred DeleteFileA retry after a transient sharing lock (e.g. AV scan)
    uint64_t freeze_frame = 0;
    Clock::time_point freeze_stall_start{};
    bool has_recovery_start = false;
    Clock::time_point recovery_start{};
    Clock::time_point last_frame_time{};
    uint64_t recovery_base_frame = 0;
    double stall_duration_s = 0.0;
    const double max_recovery_gap_s = std::max(c->recovery_s, static_cast<double>(c->poll_ms) * 2.0 / 1000.0);

    for (;;) {
        bool stopping = false;
        {
            std::unique_lock<std::mutex> lk(c->m);
            stopping = c->cv.wait_for(lk, std::chrono::milliseconds(c->poll_ms), [c] { return c->stop; });
        }
        const Clock::time_point now = Clock::now();
        // Read g_long_ops (acquire) before g_progress (acquire): diag_long_op_end() increments g_progress (release) before decrementing
        // g_long_ops (release), so observing g_long_ops == 0 guarantees we also observe its exit heartbeat and never fire on time spent in the op.
        const bool in_long_op = g_long_ops.load(std::memory_order_acquire) > 0;
        const uint64_t frames = g_frames.load(std::memory_order_relaxed);
        const uint64_t progress = g_progress.load(std::memory_order_acquire);
        const bool frame_advanced = frames > last_seen;
        if (pending_report_delete && !unrecovered_freeze && !c->report_path.empty()) {
            if (DeleteFileA(c->report_path.c_str())) {
                pending_report_delete = false;
                NXLOG_I("watchdog", "cleared recovered freeze report %s", c->report_path.c_str());
            } else if (GetLastError() == ERROR_FILE_NOT_FOUND) {
                pending_report_delete = false;
            }
        }
        // Only actual presented frames (not non-frame diag_progress heartbeats) can clear an active freeze report, and frames must
        // stay flowing across recovery_s without stalling again so a still-frozen close or brief catch-up burst keeps the report.
        if (unrecovered_freeze && frame_advanced && frames > freeze_frame) {
            if (!has_recovery_start) {
                has_recovery_start = true;
                recovery_start = now;
                recovery_base_frame = freeze_frame;
                stall_duration_s = std::chrono::duration<double>(now - freeze_stall_start).count();
            } else {
                const double frame_gap_s = std::chrono::duration<double>(now - last_frame_time).count();
                if (frame_gap_s > max_recovery_gap_s) {
                    // Frames stalled again before recovery completed: restart the sustained-flow window.
                    recovery_start = now;
                    recovery_base_frame = last_seen;
                }
            }
            last_frame_time = now;
            const uint64_t recovered_frames = frames - recovery_base_frame;
            const double recovered_s = std::chrono::duration<double>(now - recovery_start).count();
            if (recovered_frames >= kRecoveryFrames && recovered_s >= c->recovery_s) {
                bool cleared = false;
                bool deferred = false;
                if (report_from_freeze && !c->report_path.empty()) {
                    if (DeleteFileA(c->report_path.c_str())) {
                        cleared = true;
                    } else if (const DWORD err = GetLastError(); err != ERROR_FILE_NOT_FOUND) {
                        deferred = true;
                        pending_report_delete = true;
                        NXLOG_W("watchdog", "cannot remove recovered freeze report %s (error %lu); will retry",
                                c->report_path.c_str(), static_cast<unsigned long>(err));
                    }
                }
                NXLOG_W("watchdog", "recovered after %.1f s stall (%llu frames since freeze, now at frame %llu)%s",
                        stall_duration_s, static_cast<unsigned long long>(frames - freeze_frame),
                        static_cast<unsigned long long>(frames),
                        cleared ? "; cleared freeze report" : (deferred ? "; freeze report removal deferred" : ""));
                unrecovered_freeze = false;
                report_from_freeze = false;
                has_recovery_start = false;
            }
        }
        if (stopping) break;
        if (frames != last_seen || progress != last_progress) {
            last_seen = frames;
            last_progress = progress;
            last_change = now;
            fired = false;  // a tick (or a progress heartbeat) re-arms the watchdog
        }
        // <exe dir>\dump_threads (whichever process sees it first) or <exe dir>\dump_threads.<pid> (this process only)
        const std::string own_request = c->request_path + "." + std::to_string(GetCurrentProcessId());
        const bool own = GetFileAttributesA(own_request.c_str()) != INVALID_FILE_ATTRIBUTES;
        if (own || GetFileAttributesA(c->request_path.c_str()) != INVALID_FILE_ATTRIBUTES) {
            DeleteFileA(own ? own_request.c_str() : c->request_path.c_str());
            std::string header;
            appendf(header, "THREAD DUMP REQUESTED (frame count %llu)", static_cast<unsigned long long>(frames));
            bool wrote = false;
            emit_dump(c->report_path, header, &wrote);
            if (wrote) {
                report_from_freeze = false;  // report_path now holds a manually requested dump; do not auto-delete it
                pending_report_delete = false;
            }
            const double resample = config_get_double("diag", "freeze_resample_s", 0.0);   // a second sample: what changed in the meantime
            if (resample > 0) {
                std::this_thread::sleep_for(std::chrono::milliseconds(static_cast<int64_t>(resample * 1000)));
                std::string h2;
                appendf(h2, "THREAD DUMP SECOND SAMPLE %.1f s later (frame count %llu)", resample, static_cast<unsigned long long>(g_frames.load(std::memory_order_relaxed)));
                bool wrote2 = false;
                emit_dump(c->report_path, h2, &wrote2);
                if (wrote2) {
                    report_from_freeze = false;
                    pending_report_delete = false;
                }
            }
        }
        const double idle_s = std::chrono::duration<double>(now - last_change).count();
        // Before the first frame the start-up itself (the RomFS scan, the code mods' edits, the first shader and texture loads) can take
        // longer than the threshold without anything being stuck. The same extended threshold applies during synchronous first-run driver/SDK
        // compilation (WatchdogLongOp, e.g. FSR 3 / DLSS / XeSS pipeline or PTX JIT).
        const double limit = (frames == 0 || in_long_op) ? c->boot_threshold_s : c->threshold_s;
        if (!fired && idle_s >= limit) {
            fired = true;
            std::string header;
            appendf(header, "FREEZE: no frame tick for %.1f s (frame count %llu)", idle_s,
                    static_cast<unsigned long long>(frames));
            bool wrote = false;
            std::string text = emit_dump(c->report_path, header, &wrote);
            // [diag] freeze_resample_s: a second dump after that many seconds, so a stalled thread (same place) can be told from a busy one
            const double resample = config_get_double("diag", "freeze_resample_s", 0.0);
            if (resample > 0 && g_frames.load(std::memory_order_relaxed) == frames) {
                std::this_thread::sleep_for(std::chrono::milliseconds(static_cast<int64_t>(resample * 1000)));
                if (g_frames.load(std::memory_order_relaxed) == frames) {
                    std::string h2;
                    appendf(h2, "FREEZE SECOND SAMPLE: still no frame tick %.1f s later (frame count %llu)", resample, static_cast<unsigned long long>(frames));
                    bool wrote2 = false;
                    text += emit_dump(c->report_path, h2, &wrote2);
                    wrote = wrote || wrote2;
                }
            }
            const bool had_pending_delete = pending_report_delete;
            pending_report_delete = false;
            if (!unrecovered_freeze || frames != freeze_frame) {
                freeze_stall_start = last_change;
            }
            unrecovered_freeze = true;
            if (wrote || had_pending_delete) report_from_freeze = true;
            freeze_frame = frames;
            has_recovery_start = false;
            if (c->on_fire) c->on_fire(text.c_str(), c->user);
            g_fires.fetch_add(1, std::memory_order_relaxed);
        }
    }
}

}  // namespace

void watchdog_start(const WatchdogOptions& opt) {
    Control& c = control();
    std::lock_guard<std::mutex> g(c.ctl);
    if (c.th.joinable()) return;  // already running: ignored
    if (opt.seconds < 0) return;  // disabled
    const double secs = opt.seconds > 0 ? opt.seconds : config_get_double("diag", "watchdog_seconds", 10.0);
    if (!(secs > 0)) return;      // disabled (also for a NaN value)
    const std::string exe = exe_path();
    c.threshold_s = secs;
    // [diag] watchdog_boot_seconds (default 60): the threshold until the first frame; never below watchdog_seconds
    c.boot_threshold_s = std::max(secs, config_get_double("diag", "watchdog_boot_seconds", 60.0));
    if (!(c.boot_threshold_s > 0)) c.boot_threshold_s = secs;
    c.recovery_s = std::min(kRecoverySeconds, secs);
    c.poll_ms = opt.poll_ms ? opt.poll_ms : 1;
    c.report_path = opt.report_path ? std::string(opt.report_path) : default_report_path(exe);
    c.request_path = exe_dir(exe) + "\\dump_threads";
    c.on_fire = opt.on_fire;
    c.user = opt.user;
    {
        std::lock_guard<std::mutex> lk(c.m);
        c.stop = false;
    }
    c.th = std::thread(run_loop, &c);
    g_running.store(true);
    NXLOG_I("watchdog", "started: threshold %.1f s (%.1f s before the first frame), poll %u ms, report file %s", secs, c.boot_threshold_s, c.poll_ms,
            c.report_path.empty() ? "(none)" : c.report_path.c_str());
}

void watchdog_stop() {
    Control& c = control();
    std::lock_guard<std::mutex> g(c.ctl);
    if (!c.th.joinable()) return;
    {
        std::lock_guard<std::mutex> lk(c.m);
        c.stop = true;
    }
    c.cv.notify_all();
    c.th.join();
    g_running.store(false);
}

bool watchdog_running() { return g_running.load(); }

namespace {
std::atomic<void (*)()> g_frame_listener{nullptr};
}
void diag_set_frame_listener(void (*fn)()) { g_frame_listener.store(fn); }
void diag_progress() { g_progress.fetch_add(1, std::memory_order_release); }
void diag_long_op_begin() { g_long_ops.fetch_add(1, std::memory_order_relaxed); }
void diag_long_op_end() {
    // Publish the progress heartbeat before dropping g_long_ops (paired with acquire loads in run_loop).
    g_progress.fetch_add(1, std::memory_order_release);
    g_long_ops.fetch_sub(1, std::memory_order_release);
}
void diag_frame_tick_nolisten() { g_frames.fetch_add(1, std::memory_order_relaxed); }
void diag_frame_tick() {
    g_frames.fetch_add(1, std::memory_order_relaxed);
    soak_note_frame();
    if (auto fn = g_frame_listener.load(std::memory_order_acquire)) fn();
}

uint64_t diag_frame_count() { return g_frames.load(std::memory_order_relaxed); }

uint32_t watchdog_fire_count() { return g_fires.load(std::memory_order_relaxed); }

std::string diag_thread_dump() { return dump_text(); }

std::string diag_memory_text(const char* when) { return memory_text(when); }

std::string diag_full_dump(const char* header, const char* when) {
    std::string text = header ? header : "";
    if (!text.empty() && text.back() != '\n') text += '\n';
    text += diag_vk_failure_text(when && std::strcmp(when, "device loss") == 0);
    text += memory_text(when);
    text += dump_text();
    text += kernel::sync_wait_report();
    text += extra_reports();
    return text;
}

void diag_add_report(std::string (*fn)()) {
    std::lock_guard<std::mutex> lk(g_report_mu);
    g_reports.push_back(fn);
}

}  // namespace nxrt
