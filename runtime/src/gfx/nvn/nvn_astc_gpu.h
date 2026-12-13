// SPDX-License-Identifier: GPL-3.0-or-later
// [gfx] astc_gpu: ASTC textures the GPU cannot sample are decoded and encoded on the GPU instead of by the CPU transcoder (#122, #128, #133:
// a new area kept six to eight cores busy for minutes, its textures drawn as stand-ins meanwhile). Implementation: nvn_astc_gpu.cpp; shaders:
// shaders/astc_decode.comp, bc7_encode.comp, bc1_encode.comp (compiled into nvn_astc_gpu_shaders.inc by scripts/gen_astc_gpu_shaders.py).
//
// The path of a texture without a cache entry:
//   * prepare_texture (TexCaps::gpu_astc) hands out the untiled ASTC blocks instead of transcoding them (PreparedTexture::gpu_astc); a
//     background job (nvn_texprep.cpp) does that as it reads the cache, so nothing waits on the render thread.
//   * tex_ensure_current gives them to astc_gpu_upload. Recorded into the frame's command buffer: the blocks go from staging into a
//     device-local scratch buffer, a compute pass decodes them to RGBA8 behind them, a second one encodes those texels to the image's
//     format (BC7; BC1 for a texture [gfx] astc_bc stores so; none for an RGBA8 image), and a buffer-to-image copy fills the levels. The
//     scratch buffer is reused by every texture (chunks of at most 32 MiB of texels) and released after ten seconds without use.
//   * Budget: a texture the GPU is done with sooner than the render thread would be with its stand-in (1.5 ms at the measured rate) is always
//     transcoded in the frame that first uses it. A larger one goes at once only while the present's budget lasts ([gfx] astc_gpu_ms at 30
//     presents a second, a quarter of the present interval; a long frame raises it for the frames after it). Over it the texture is queued:
//     it shows the CPU path's quick stand-in, or what it showed before, and astc_gpu_pump (start of each submission, once per present)
//     records it over the following presents, a large level in bands of about 2 ms.
//   * Cache ([gfx] astc_gpu_cache; auto: only on a GPU slower than 2.5 ms per M texel, where a transcode costs more than reading an entry):
//     the encoded blocks are also copied to a host buffer; when the GPU has run the frame a worker thread writes them to [nvn] bc7_cache
//     under the GPU encoders' own key, so later runs read them like any entry.
// Fallback to the CPU transcoder: [gfx] astc_gpu = off; a device whose pipelines fail to build or whose self-test (the decode compared with
// the CPU decoder on random blocks, both encoders' blocks decoded again and held to an error bound) fails; and, per texture, sparse and 3D
// textures, host pixel edits and BC5 images. A failed scratch or staging allocation falls back for that texture.
// Tests: tests/gfx/test_nvn_astc_gpu.cpp; [nvn] astc_gpu_probe, astc_gpu_fail_test and astc_gpu_slow (docs/CONFIG.md).
#pragma once
#include <algorithm>
#include <atomic>
#include <cstdint>
#include <unordered_set>
#include <vector>

#include <volk.h>

#include "nxrt/gfx.h"
#include "nvn_core.h"

namespace nxrt::nvn::be {
struct PreparedTexture;
namespace gpu {
struct Frame;

// The rates (texels per ms of GPU time) of the last timed transcode passes: what the cost estimates and the hand-back to the CPU go by.
// One pass says little either way. The first passes of a session, in a load's frames, time ten times slower than a fast GPU is; and a
// slow GPU has the odd fast pass (e.g. a GTX 970 averaged 36 to 45 ms per M texel over a session with at least one pass under 2.5, so
// "the best pass" kept it on the GPU path until a heavy load cost it the device). So:
//   * estimates use the window's median when it is slower than the smoothed rate (one fast pass moves the smoothed rate by a fifth of
//     itself and made hundreds of textures look free);
//   * the GPU is slow when even the fastest quarter of the window is slower than the limit, and it is handed off when that has held at
//     every pass for hold_ns and for a whole new window of passes: a second burst at least that much later, or one burst that long.
//     (Time alone is not enough: after a slow load a fast GPU may get a pass a second, and eight of those turn the verdict.)
// No Vulkan in it (tests/gfx/test_nvn_astc_gpu.cpp).
struct AstcRateWindow {
    static constexpr uint32_t kSize = 32;
    double r[kSize] = {};
    uint32_t n = 0, at = 0;
    uint64_t slow_since_ns = 0;
    uint32_t slow_passes = 0;          // passes added since then

    void add(double rate) {
        r[at] = rate;
        at = (at + 1) % kSize;
        if (n < kSize) ++n;
    }
    bool full() const { return n == kSize; }
    // the rate of the pass that `rank` passes of the window were faster than (0: the fastest); 0 for an empty window
    double ranked(uint32_t rank) const {
        if (!n) return 0.0;
        double v[kSize];
        for (uint32_t i = 0; i < n; ++i) v[i] = r[i];
        for (uint32_t i = 0; i < n; ++i)              // 32 values: a plain insertion sort, fastest first
            for (uint32_t j = i; j > 0 && v[j] > v[j - 1]; --j) {
                const double x = v[j];
                v[j] = v[j - 1];
                v[j - 1] = x;
            }
        return v[rank < n ? rank : n - 1];
    }
    double median() const { return ranked(n / 2); }
    // ms per M texel of the slowest pass of the fastest quarter; 0 until the window is full
    double quarter_ms() const {
        const double q = full() ? ranked(kSize / 4 - 1) : 0.0;
        return q > 0.0 ? 1e6 / q : 0.0;
    }
    // After add(): true when the fastest quarter has been slower than limit_ms per M texel at every pass for hold_ns and kSize passes.
    bool slow_for(double limit_ms, uint64_t now_ns, uint64_t hold_ns) {
        if (!full() || !(quarter_ms() > limit_ms)) {
            slow_since_ns = 0;
            slow_passes = 0;
            return false;
        }
        if (!slow_since_ns) {
            slow_since_ns = now_ns ? now_ns : 1;
            slow_passes = 0;
            return false;
        }
        ++slow_passes;
        return now_ns - slow_since_ns >= hold_ns && slow_passes >= kSize;
    }
};

enum class AstcKind : uint8_t { Rgba = 0, Bc7 = 1, Bc1 = 2, Count = 3 };

constexpr uint8_t astc_kind_bit(AstcKind kind) { return static_cast<uint8_t>(1u << static_cast<unsigned>(kind)); }
constexpr uint8_t kAstcKindAll = astc_kind_bit(AstcKind::Rgba) | astc_kind_bit(AstcKind::Bc7) | astc_kind_bit(AstcKind::Bc1);

// Default [gfx] astc_gpu_handoff_ms (ms per M texel) when not explicitly configured:
//   * Linux / Wine on integrated GPUs (e.g. Steam Deck RADV VANGOGH, where BC7 runs at ~13-18 ms/M texel at 15 W and ~25-30 ms/M texel
//     at low TDP, there is no Windows 2 s WDDM TDR, and CPU fallback costs 0.6-2 s per texture): 60.0 ms/M texel.
//   * Elsewhere (Windows WDDM 2 s TDR safeguard for slow GPUs like Maxwell GTX 960/970 at 36-200 ms/M texel): 25.0 ms/M texel.
inline double astc_gpu_default_handoff_ms(bool integrated_gpu, bool wine) {
    return (integrated_gpu && wine) ? 60.0 : 25.0;
}

// Per-output-format rate state: BC1 and BC7 can differ by two orders of magnitude on the same GPU (e.g. Maxwell GTX 960: BC1 ~1.5 ms per
// M texel, BC7 ~150-200 ms per M texel). Keeping each format's window and smoothed rate separate stops fast BC1 passes from masking slow
// BC7 passes in cost estimates, band sizing, cache decisions and the slow-GPU hand-back to the CPU (#248, #315).
struct AstcRateTracker {
    static constexpr size_t kKinds = static_cast<size_t>(AstcKind::Count);
    struct Entry {
        double rate = 150e3;            // texels per ms of GPU time, smoothed
        uint32_t samples = 0;           // passes that went into it
        double peak = 0.0;              // fastest pass rate seen for this kind
        AstcRateWindow win;             // last timed passes (raw rates, before `slow`)
    };
    Entry k[kKinds];

    Entry& at(AstcKind kind) { return k[static_cast<size_t>(kind)]; }
    const Entry& at(AstcKind kind) const { return k[static_cast<size_t>(kind)]; }

    double rate_now(AstcKind kind, double slow) const {
        const Entry& e = at(kind);
        double r = e.rate;
        if (e.win.n >= 8) r = std::min(r, e.win.median());
        return r / slow;
    }

    // Record one timed pass (raw texels/ms, before `slow`). Returns true when this kind's window triggers the slow-GPU hand-off.
    bool record(AstcKind kind, double pass_rate, double slow, double handoff_ms, uint64_t now_ns, uint64_t hold_ns, bool check_handoff) {
        Entry& e = at(kind);
        e.rate = 0.8 * e.rate + 0.2 * pass_rate;
        ++e.samples;
        e.peak = std::max(e.peak, pass_rate);
        e.win.add(pass_rate);
        return check_handoff && handoff_ms > 0.0 && e.win.slow_for(handoff_ms / slow, now_ns, hold_ns);
    }

    // Speed class for [nvn] bc7_cache choices: 0 unmeasured, 1 fast, 2 slow (any active measured BC7/BC1 kind whose median is slower than
    // cache_rate). Integrated GPUs start in slow (2) and stay slow until BC7 itself is measured fast (while BC7 is still active on the GPU),
    // so fast BC1 passes never disable caching before BC7 is timed. Kinds handed back to the CPU are excluded via `active_mask`.
    int cache_speed(double slow, double cache_rate, bool integrated = false, uint8_t active_mask = kAstcKindAll) const {
        bool any = false;
        for (size_t i = 0; i < kKinds; ++i) {
            if (i == static_cast<size_t>(AstcKind::Rgba) || (active_mask & static_cast<uint8_t>(1u << i)) == 0 || k[i].samples < 6) continue;
            any = true;
            if (k[i].win.median() / slow < cache_rate) return 2;
        }
        if (integrated && (active_mask & astc_kind_bit(AstcKind::Bc7)) != 0) return at(AstcKind::Bc7).samples >= 6 ? 1 : 2;
        return any ? 1 : 0;
    }

    // True when `kind` is keeping cache_speed() in the slow/cached class (2): active on the GPU and either its median is slower than
    // cache_rate, or (integrated GPU) it is BC7 and does not have 6 samples yet.
    bool holds_cached(AstcKind kind, double slow, double cache_rate, bool integrated = false, uint8_t active_mask = kAstcKindAll) const {
        if (kind == AstcKind::Rgba || (active_mask & astc_kind_bit(kind)) == 0) return false;
        const Entry& e = at(kind);
        if (e.samples >= 6) return e.win.median() / slow < cache_rate;
        return integrated && kind == AstcKind::Bc7;
    }

    // Bitmask of AstcKind values currently keeping cache_speed() in class 2 (used to target periodic cache probes).
    uint8_t cached_kind_mask(double slow, double cache_rate, bool integrated = false, uint8_t active_mask = kAstcKindAll) const {
        uint8_t mask = 0;
        for (size_t i = 0; i < kKinds; ++i)
            if (holds_cached(static_cast<AstcKind>(i), slow, cache_rate, integrated, active_mask)) mask |= static_cast<uint8_t>(1u << i);
        return mask;
    }
};

// Periodic re-probe scheduler while auto caching is active (speed == 2): if a fast GPU briefly times slow during an initial load and
// enters the cached class, warm cache hits stop producing GPU timing samples and the median cannot recover on its own. While cached,
// claim() occasionally lets one eligible ASTC texture bypass the cache and time on the GPU:
//   * Starts with kBaseNs (5 s) between probes, doubling up to kMaxNs (30 s) on consecutive slow probe passes so a genuinely slow GPU
//     hardly probes at all.
//   * A fast pass on a kind holding speed at 2 immediately arms one follow-up probe (next_ns = 0) and resets the backoff, so a GPU that
//     is fast again recovers its median in a handful of textures without a multi-thread burst (each claim advances next_ns atomically).
//   * Any slow pass on a needed kind (including natural cache misses) pushes next_ns forward, avoiding extra probes while misses already
//     supply fresh timings.
struct AstcCacheProbe {
    static constexpr uint64_t kBaseNs = 5ull * 1000000000ull;
    static constexpr uint64_t kMaxNs = 30ull * 1000000000ull;

    std::atomic<uint64_t> next_ns{kBaseNs};
    std::atomic<uint64_t> interval_ns{kBaseNs};
    std::atomic<bool> probed{false};

    void reset(uint64_t now_ns = 0) {
        probed.store(false, std::memory_order_relaxed);
        interval_ns.store(kBaseNs, std::memory_order_relaxed);
        next_ns.store(now_ns + kBaseNs, std::memory_order_release);
    }

    // Any thread. Called when auto caching is active (speed == 2) for a cached BC7/BC1 texture large enough to time.
    // Returns true for at most one caller per probe window.
    bool claim(uint64_t now_ns) {
        uint64_t due = next_ns.load(std::memory_order_acquire);
        if (now_ns < due) return false;
        const uint64_t step = interval_ns.load(std::memory_order_relaxed);
        const uint64_t next = now_ns + (step ? step : kBaseNs);
        if (!next_ns.compare_exchange_strong(due, next, std::memory_order_acq_rel, std::memory_order_relaxed))
            return false;
        probed.store(true, std::memory_order_release);
        return true;
    }

    // Render thread, after a timed pass is recorded.
    void note_sample(uint64_t now_ns, bool still_cached, bool needed_kind, bool pass_fast) {
        if (!still_cached) {
            reset(now_ns);
            return;
        }
        if (!needed_kind) return;
        if (pass_fast) {
            probed.store(false, std::memory_order_relaxed);
            interval_ns.store(kBaseNs, std::memory_order_relaxed);
            next_ns.store(0, std::memory_order_release);
        } else {
            uint64_t step = interval_ns.load(std::memory_order_relaxed);
            if (probed.exchange(false, std::memory_order_acq_rel)) {
                step = step < kMaxNs / 2 ? step * 2 : kMaxNs;
                interval_ns.store(step, std::memory_order_relaxed);
            }
            next_ns.store(now_ns + (step ? step : kBaseNs), std::memory_order_release);
        }
    }
};

constexpr uint64_t kAstcMinTimedTexels = 65536;

// Whole-row band height for a level larger than band_texels: a multiple of both the ASTC block height (bh) and BC's 4-row blocks,
// rounded up so every full band has at least band_texels (>= kAstcMinTimedTexels) texels and stays eligible for GPU timing.
inline uint32_t astc_band_rows(uint32_t width, uint32_t bh, uint64_t band_texels) {
    if (!width || !bh) return 4;
    uint32_t step = bh;
    while (step % 4) step += bh;
    const uint64_t min_rows = (band_texels + width - 1) / width;
    const uint64_t steps = (min_rows + step - 1) / step;
    return static_cast<uint32_t>(std::max<uint64_t>(step, steps * step));
}

// Per-present GPU time budget (ms) for ASTC transcodes. During paced gameplay, slow frames do not inflate the budget past 4 ms
// (2 ms under >= 92% OS VRAM usage). During loading screens (almost no scene draws), lift the floor above the gameplay throttle
// so pre-uploaded textures drain during the loading screen instead of spilling into gameplay (still bounded by astc_gpu_cap_ms).
inline double astc_gpu_budget_ms(double budget_ms, double frame_ms, bool loading, int os_vram_pct) {
    double b = budget_ms * frame_ms / (1000.0 / 30.0);
    if (loading) {
        const double load_floor = std::min(budget_ms * 8.0, os_vram_pct >= 92 ? 16.0 : 64.0);
        b = std::max(b, load_floor);
    } else {
        b = std::min(b, std::min(budget_ms, 4.0));
        if (os_vram_pct >= 92) b = std::min(b, 2.0);
    }
    return b;
}

// Any thread. Bitmask of AstcKind formats currently enabled on the GPU (0 when off or all formats handed back to CPU).
// The first caller with wait builds the pipelines and runs the self-test (0.1 s with the driver's shader cache, 1.4 to 2.3 s at a first
// start; background jobs call it so); without wait the answer is 0 until that has happened (the render thread).
uint8_t astc_gpu_enabled_mask(bool wait);
// Any thread. True when at least one ASTC output format is handled on the GPU.
bool astc_gpu_enabled(bool wait);
// The back end is up on a device: the pipelines and the self-test start on a thread of their own, so the first texture does not wait for them.
void astc_gpu_start();
bool astc_gpu_ready();             // any thread: astc_gpu_enabled(true) answers without waiting
// [gfx] astc_gpu_upgrade: textures the GPU encoded are also re-encoded by the background CPU pool of [gfx] astc_quality = high.
bool astc_gpu_upgrade();
// Any thread. [gfx] astc_gpu_cache_read: true when BC7 and BC1 entries of [nvn] bc7_cache are not read and the GPU transcodes such textures again
// (TexCaps::skip_entries). auto: while the GPU is fast (as astc_gpu_cache = auto; also before its rate is measured), unless astc_gpu_cache = on
// or astc_gpu_upgrade asks for entries. On an RTX 4070 Super the hub's load frame took 2.4 to 3.0 s transcoding and 4.0 to 13.3 s reading entries.
bool astc_gpu_skip_entries();
// Any thread. Called from prepare_texture (TexCaps::skip_entry_probe) only when caps.skip_entries is false and a BC7/BC1 cache entry is
// about to be read: while auto caching is active (speed == 2), occasionally lets one timed-size texture bypass the cache so a fast GPU
// whose initial load timed slowly can recover its median once loading ends.
bool astc_gpu_probe_entry(bool is_bc1, uint64_t texels);

enum class AstcGpu { Done, Deferred, Failed };
// Render thread, no pass open on f.cb. prep: a gpu_astc result for t whose format is the image's. staged: the upload buffer a background
// job copied prep's blocks into, or null (prep.data holds them); taken over (set to null) unless the call fails.
//   Done      the image's levels are filled by commands recorded into f.
//   Deferred  over this present's budget: queued (prep and staged are taken). The caller keeps what the image shows, or makes a stand-in
//             for an image that shows nothing yet; astc_gpu_pump fills it in a later present.
//   Failed    nothing recorded; the caller prepares the texture on the CPU.
AstcGpu astc_gpu_upload(Texture* t, Frame& f, PreparedTexture& prep, gfx::Buffer& staged);
// Render thread: something for astc_gpu_pump to do (queued textures, or a scratch buffer to release); one atomic load.
bool astc_gpu_work();
// Render thread: true while t has a deferred GPU ASTC transcode waiting in the queue (so compaction leaves its image_id untouched).
bool astc_gpu_pending(const Texture* t);
// Render thread: adds every texture with a queued GPU ASTC transcode (so texture residency's demotion skips them instead of discarding
// levels while their transcode is still queued).
void astc_gpu_pending_textures(std::unordered_set<const Texture*>& out);
// Render thread, no pass open: once per present, records queued transcodes within the budget.
void astc_gpu_pump(Frame& f);
void astc_gpu_shutdown();          // device idle: frees the pipelines and buffers; astc_gpu_start builds them again

// nvn_gpu_texture.cpp: copies buffer regions into the image of t (as an upload does) and leaves it sampled. False: t has no usable image.
bool tex_copy_buffer_regions(Texture* t, Frame& f, VkBuffer buf, const std::vector<VkBufferImageCopy>& regions);
// nvn_gpu_texture.cpp: monotonic identity of t's current VkImage (0: none), bumped on every in-place image remake (demote, rescale,
// format change) so a queued transcode detects that its regions no longer match the image.
uint64_t tex_gpu_identity(Texture* t);

}  // namespace gpu
}  // namespace nxrt::nvn::be
