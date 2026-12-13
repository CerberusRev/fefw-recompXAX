// SPDX-License-Identifier: GPL-3.0-or-later
// Pattern from smo-recomp runtime/core/hostrt.c crash_filter (RtlVirtualUnwind loop).
#include "stackwalk.h"

#include "nxrt/diag.h"

namespace nxrt::detail {

namespace {

thread_local bool t_guarded_walk = false;   // capture_stack_guarded is walking another thread's stack on this thread

// The walk, kept inside [lo, hi): every stack pointer must lie there and (bounded walks) rise from frame to frame, so a garbage
// frame ends the walk instead of sending the next read anywhere. capture_stack passes the whole address space and walks as before
// (its callers walk the faulting thread's own stack).
// noinline: capture_stack_guarded's __try covers faults inside calls; inlined, the leaf read of [rsp] below would be a plain load in
// the __try body, which clang only catches with asynchronous exceptions.
// *done is the count so far, kept up to date so a caught fault keeps the frames already read.
__declspec(noinline) size_t walk(const CONTEXT* ctx, uint64_t* frames, size_t max, uint64_t lo, uint64_t hi, volatile size_t* done) {
    CONTEXT c = *ctx;
    size_t n = 0;
    while (n < max && c.Rip) {
        if (c.Rsp < lo || c.Rsp >= hi) break;
        frames[n++] = c.Rip;
        *done = n;
        const uint64_t rsp = c.Rsp;
        DWORD64 image_base = 0;
        RUNTIME_FUNCTION* rf = RtlLookupFunctionEntry(c.Rip, &image_base, nullptr);
        if (!rf) {  // leaf function without unwind info: the return address is at [rsp]
            if (c.Rsp < 0x10000 || hi - c.Rsp < 8) break;
            c.Rip = *reinterpret_cast<DWORD64*>(c.Rsp);
            c.Rsp += 8;
            if (n > 1) break;   // only the first frame may be a leaf; anything else means we lost the chain
            continue;
        }
        void* handler_data = nullptr;
        DWORD64 establisher = 0;
        RtlVirtualUnwind(UNW_FLAG_NHANDLER, image_base, c.Rip, rf, &c, &handler_data, &establisher, nullptr);
        if (hi != ~0ull && c.Rsp <= rsp) break;   // bounded walks: a caller's frame is always above its callee's
    }
    return n;
}

struct ThreadBasicInfo {   // THREAD_BASIC_INFORMATION (winternl.h has no definition of it)
    LONG exit_status;
    void* teb;
    void* client_id[2];
    ULONG_PTR affinity;
    LONG priority;
    LONG base_priority;
};
using NtQueryInformationThreadFn = LONG(NTAPI*)(HANDLE, int, void*, ULONG, ULONG*);

// Resolved once at module startup (before any thread is suspended): calling GetModuleHandleW inside capture_stack_guarded could
// wait on Windows' loader lock if the suspended thread holds it while loading a DLL.
const NtQueryInformationThreadFn g_nt_query_info_thread = []() noexcept -> NtQueryInformationThreadFn {
    HMODULE ntdll = GetModuleHandleW(L"ntdll.dll");
    return ntdll ? reinterpret_cast<NtQueryInformationThreadFn>(
                       reinterpret_cast<void*>(GetProcAddress(ntdll, "NtQueryInformationThread")))
                 : nullptr;
}();

// The thread's own stack, from its TEB (NT_TIB StackLimit/StackBase); false when unknown.
bool stack_bounds(HANDLE thread, uint64_t* limit, uint64_t* base) {
    ThreadBasicInfo tbi{};
    if (!g_nt_query_info_thread || g_nt_query_info_thread(thread, 0 /* ThreadBasicInformation */, &tbi, sizeof tbi, nullptr) < 0 || !tbi.teb)
        return false;
    const NT_TIB* tib = static_cast<const NT_TIB*>(tbi.teb);   // a live thread's TEB: we hold a handle and it is suspended
    *limit = reinterpret_cast<uint64_t>(tib->StackLimit);
    *base = reinterpret_cast<uint64_t>(tib->StackBase);
    return *base > *limit;
}

// The __except filter. A read of another thread's stack guard page (a garbage frame register) clears the guard, and that thread's
// stack could then no longer grow: the guard goes back on the page before the walk gives up.
int walk_filter(const EXCEPTION_POINTERS* ep) {
    const DWORD code = ep->ExceptionRecord->ExceptionCode;
    if (code == STATUS_GUARD_PAGE_VIOLATION && ep->ExceptionRecord->NumberParameters >= 2) {
        const uintptr_t page = ep->ExceptionRecord->ExceptionInformation[1] & ~static_cast<uintptr_t>(0xFFF);
        DWORD old = 0;
        MEMORY_BASIC_INFORMATION mbi{};
        if (VirtualQuery(reinterpret_cast<void*>(page), &mbi, sizeof mbi))
            VirtualProtect(reinterpret_cast<void*>(page), 0x1000, mbi.Protect | PAGE_GUARD, &old);
        return EXCEPTION_EXECUTE_HANDLER;
    }
    return code == EXCEPTION_ACCESS_VIOLATION ? EXCEPTION_EXECUTE_HANDLER : EXCEPTION_CONTINUE_SEARCH;
}

}  // namespace

size_t capture_stack(const CONTEXT* ctx, uint64_t* frames, size_t max) {
    volatile size_t done = 0;
    return walk(ctx, frames, max, 0, ~0ull, &done);
}

size_t capture_stack_guarded(HANDLE thread, const CONTEXT* ctx, uint64_t* frames, size_t max, bool* faulted) {
    if (faulted) *faulted = false;
    uint64_t limit = 0, base = 0;
    if (max == 0) return 0;
    // StackLimit is the lowest committed page; below it is the guard page, never read (a read would clear the guard)
    const bool own = stack_bounds(thread, &limit, &base) && ctx->Rsp >= limit && ctx->Rsp < base;
    if (!own) {
        if (!ctx->Rip) return 0;
        frames[0] = ctx->Rip;   // the instruction only: the bounds are unknown, or it is on another stack (a fiber's, a switched one)
        return 1;
    }
    const uint64_t lo = ctx->Rsp;
    volatile size_t done = 0;
    size_t n = 0;
    t_guarded_walk = true;
    // A frame-based handler for what the bounds can't rule out (a frame register holding garbage). The runtime's fault handlers pass
    // a fault on this thread on (stack_walk_faulting), so this one gets it before the crash filter. No C++ objects here: SEH and C++
    // unwinding don't mix.
    __try {
        n = walk(ctx, frames, max, lo, base, &done);
    } __except (walk_filter(GetExceptionInformation())) {
        if (faulted) *faulted = true;
        n = done;   // the frames read before the fault
    }
    t_guarded_walk = false;
    return n;
}

}  // namespace nxrt::detail

namespace nxrt {
bool stack_walk_faulting() { return detail::t_guarded_walk; }
}  // namespace nxrt
