// SPDX-License-Identifier: GPL-3.0-or-later
// include/nxrt/update_check.h. WinHTTP, which Windows and Wine / Proton both have.
#include "nxrt/update_check.h"

#include <windows.h>
#include <winhttp.h>

#include <atomic>
#include <cstdint>
#include <cstdlib>
#include <mutex>
#include <thread>

#include "nxrt/config.h"
#include "nxrt/log.h"

namespace nxrt::update {
namespace {

constexpr const char* kTag = "update";

#ifdef NXRT_RELEASE_VERSION
constexpr const char* kCurrent = NXRT_RELEASE_VERSION;
#else
constexpr const char* kCurrent = "";
#endif
#ifdef NXRT_UPDATE_REPO
constexpr const char* kRepo = NXRT_UPDATE_REPO;
#else
constexpr const char* kRepo = "";
#endif
#ifdef NXRT_RELEASE_BY_TAG
constexpr bool kByTag = true;
#else
constexpr bool kByTag = false;
#endif

constexpr size_t kMaxAnswer = 4u << 20;   // release notes and asset lists are a few tens of KiB

struct State {
    std::atomic<bool> started{false};
    std::mutex mu;
    std::string found;   // the newer version, "" while unknown or when there is none
};
// never destroyed: the request's thread may outlive static destruction at exit
State& state() {
    static State* s = new State;
    return *s;
}

// RecompLauncher installs and updates the game itself and sets RECOMPLAUNCHER=1 in what it starts: no check of our own then.
bool under_recomplauncher() {
    const char* v = std::getenv("RECOMPLAUNCHER");
    return v && v[0] == '1' && v[1] == '\0';
}

bool enabled() { return config_get_bool("update", "check", true) && !under_recomplauncher(); }

struct Handle {
    HINTERNET h = nullptr;
    ~Handle() {
        if (h) WinHttpCloseHandle(h);
    }
    explicit operator bool() const { return h != nullptr; }
};

// The body of GET https://api.github.com/repos/<repo>/releases/latest, false with *why.
bool fetch_latest(const char* repo, std::string* body, std::string* why) {
    const auto failed = [why](const char* what) {
        *why = std::string(what) + " failed, error " + std::to_string(GetLastError());
        return false;
    };
    Handle session{WinHttpOpen(L"fefw-recomp", WINHTTP_ACCESS_TYPE_DEFAULT_PROXY, WINHTTP_NO_PROXY_NAME, WINHTTP_NO_PROXY_BYPASS, 0)};
    if (!session) return failed("WinHttpOpen");
    WinHttpSetTimeouts(session.h, 10000, 10000, 10000, 10000);
    Handle connect{WinHttpConnect(session.h, L"api.github.com", INTERNET_DEFAULT_HTTPS_PORT, 0)};
    if (!connect) return failed("WinHttpConnect");
    std::wstring path = L"/repos/";
    for (const char* p = repo; *p; ++p) path.push_back(static_cast<unsigned char>(*p));   // owner/name: ASCII
    path += L"/releases/latest";
    Handle request{WinHttpOpenRequest(connect.h, L"GET", path.c_str(), nullptr, WINHTTP_NO_REFERER, WINHTTP_DEFAULT_ACCEPT_TYPES,
                                      WINHTTP_FLAG_SECURE)};
    if (!request) return failed("WinHttpOpenRequest");
    if (!WinHttpSendRequest(request.h, L"Accept: application/vnd.github+json\r\n", static_cast<DWORD>(-1), WINHTTP_NO_REQUEST_DATA, 0, 0, 0))
        return failed("WinHttpSendRequest");
    if (!WinHttpReceiveResponse(request.h, nullptr)) return failed("WinHttpReceiveResponse");
    DWORD status = 0, size = sizeof status;
    if (!WinHttpQueryHeaders(request.h, WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_HEADER_NAME_BY_INDEX, &status, &size,
                             WINHTTP_NO_HEADER_INDEX))
        return failed("WinHttpQueryHeaders");
    if (status != 200) {
        *why = "GitHub answered " + std::to_string(status);
        return false;
    }
    body->clear();
    for (;;) {
        char buf[16384];
        DWORD got = 0;
        if (!WinHttpReadData(request.h, buf, sizeof buf, &got)) return failed("WinHttpReadData");
        if (!got) return true;
        if (body->size() + got > kMaxAnswer) {
            *why = "the answer is too large";
            return false;
        }
        body->append(buf, got);
    }
}

void run() {
    SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    std::string body, why;
    if (!fetch_latest(kRepo, &body, &why)) {
        NXLOG_I(kTag, "no answer about newer releases: %s", why.c_str());
        return;
    }
    const std::string latest = release_version(body);
    if (latest.empty()) {
        NXLOG_I(kTag, "GitHub's answer names no release");
        return;
    }
    if (!is_newer(latest, kCurrent, kByTag)) {
        NXLOG_I(kTag, "this is release %s; the latest published is %s", kCurrent, latest.c_str());
        return;
    }
    NXLOG_I(kTag, "release %s is available (this is %s)", latest.c_str(), kCurrent);
    State& s = state();
    std::lock_guard<std::mutex> lk(s.mu);
    s.found = latest;
}

struct ParsedVersion {
    uint64_t core[3] = {0, 0, 0};
    std::string_view pre;  // empty when not a pre-release
};

// "v1.2.3", "1.10", or "0.6.1-beta.2+meta" -> core + optional pre-release; false when invalid.
bool parse_version(std::string_view s, ParsedVersion* out) {
    while (!s.empty() && (s.front() == ' ' || s.front() == '\t')) s.remove_prefix(1);
    while (!s.empty() && (s.back() == ' ' || s.back() == '\t')) s.remove_suffix(1);
    while (!s.empty() && (s.front() == 'v' || s.front() == 'V')) s.remove_prefix(1);
    if (const size_t plus = s.find('+'); plus != std::string_view::npos) s = s.substr(0, plus);
    std::string_view core = s;
    std::string_view pre;
    if (const size_t dash = s.find('-'); dash != std::string_view::npos) {
        core = s.substr(0, dash);
        pre = s.substr(dash + 1);
        if (pre.empty()) return false;
    }
    out->core[0] = out->core[1] = out->core[2] = 0;
    out->pre = pre;
    size_t pos = 0;
    for (int part = 0; part < 3; ++part) {
        const size_t dot = core.find('.', pos);
        const std::string_view seg = dot == std::string_view::npos ? core.substr(pos) : core.substr(pos, dot - pos);
        if (seg.empty()) return false;
        uint64_t val = 0;
        for (const char c : seg) {
            if (c < '0' || c > '9') return false;
            if (val > 1000000000u) return false;
            val = val * 10 + static_cast<uint64_t>(c - '0');
        }
        out->core[part] = val;
        if (dot == std::string_view::npos) break;
        pos = dot + 1;
        if (part == 2) return false;  // more than 3 dot-separated core numbers
    }
    if (!pre.empty()) {
        size_t p = 0;
        for (;;) {
            const size_t dot = pre.find('.', p);
            const std::string_view seg = dot == std::string_view::npos ? pre.substr(p) : pre.substr(p, dot - p);
            if (seg.empty()) return false;
            for (const char c : seg) {
                const bool ok = (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || (c >= '0' && c <= '9') || c == '-';
                if (!ok) return false;
            }
            if (dot == std::string_view::npos) break;
            p = dot + 1;
        }
    }
    return true;
}

bool parse_all_digits(std::string_view s, uint64_t* out) {
    if (s.empty()) return false;
    uint64_t v = 0;
    for (const char c : s) {
        if (c < '0' || c > '9') return false;
        if (v > (UINT64_MAX - 9) / 10) return false;
        v = v * 10 + static_cast<uint64_t>(c - '0');
    }
    *out = v;
    return true;
}

// SemVer 2.0.0 pre-release ordering: <0 if a < b, 0 if equal, >0 if a > b.
int compare_prerelease(std::string_view a, std::string_view b) {
    if (a.empty() && b.empty()) return 0;
    if (a.empty()) return 1;   // stable > pre-release
    if (b.empty()) return -1;
    size_t pa = 0, pb = 0;
    while (pa < a.size() && pb < b.size()) {
        const size_t da = a.find('.', pa);
        const size_t db = b.find('.', pb);
        const std::string_view sa = da == std::string_view::npos ? a.substr(pa) : a.substr(pa, da - pa);
        const std::string_view sb = db == std::string_view::npos ? b.substr(pb) : b.substr(pb, db - pb);
        uint64_t na = 0, nb = 0;
        const bool a_num = parse_all_digits(sa, &na);
        const bool b_num = parse_all_digits(sb, &nb);
        if (a_num && b_num) {
            if (na != nb) return na < nb ? -1 : 1;
        } else if (a_num != b_num) {
            return a_num ? -1 : 1;  // numeric identifiers always have lower precedence than non-numeric
        } else {
            const int c = sa.compare(sb);
            if (c != 0) return c < 0 ? -1 : 1;
        }
        if (da == std::string_view::npos || db == std::string_view::npos) {
            if (da == std::string_view::npos && db == std::string_view::npos) return 0;
            return da == std::string_view::npos ? -1 : 1;  // more fields has higher precedence
        }
        pa = da + 1;
        pb = db + 1;
    }
    return 0;
}

std::string_view without_v(std::string_view s) {
    while (!s.empty() && (s.front() == 'v' || s.front() == 'V')) s.remove_prefix(1);
    return s;
}

}  // namespace

std::string current_version() { return kCurrent; }

void start() {
    if (!*kCurrent || !*kRepo || !enabled()) return;
    if (state().started.exchange(true)) return;
    std::thread(run).detach();
}

std::string available() {
    if (!enabled()) return {};
    State& s = state();
    std::lock_guard<std::mutex> lk(s.mu);
    return s.found;
}

std::string release_version(std::string_view json) {
    // in a string value (the release notes) the key's quotes are escaped, so this only finds the key
    constexpr std::string_view kKey = "\"tag_name\"";
    size_t i = json.find(kKey);
    if (i == std::string_view::npos) return {};
    i += kKey.size();
    const auto skip_space = [&] {
        while (i < json.size() && (json[i] == ' ' || json[i] == '\t' || json[i] == '\r' || json[i] == '\n')) ++i;
    };
    skip_space();
    if (i >= json.size() || json[i++] != ':') return {};
    skip_space();
    if (i >= json.size() || json[i++] != '"') return {};
    const size_t end = json.find('"', i);
    if (end == std::string_view::npos) return {};
    const std::string_view tag = without_v(json.substr(i, end - i));
    if (tag.empty() || tag.size() > 64) return {};
    for (const char c : tag) {
        const bool ok = (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || (c >= '0' && c <= '9') || c == '.' || c == '_' || c == '+' || c == '-';
        if (!ok) return {};
    }
    return std::string(tag);
}

bool is_newer(std::string_view latest, std::string_view current, bool by_tag) {
    if (by_tag) return !latest.empty() && without_v(latest) != without_v(current);
    ParsedVersion a, b;
    if (!parse_version(latest, &a) || !parse_version(current, &b)) return false;
    for (int i = 0; i < 3; ++i)
        if (a.core[i] != b.core[i]) return a.core[i] > b.core[i];
    return compare_prerelease(a.pre, b.pre) > 0;
}

}  // namespace nxrt::update
