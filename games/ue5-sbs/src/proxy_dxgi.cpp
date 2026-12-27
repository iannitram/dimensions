// SPDX-License-Identifier: GPL-3.0-only
// Flat to 3D — UE5 `-emulatestereo` `dxgi.dll` proxy forwarder (`route: ue5-sbs`).
//
// Forwards the five standard DXGI exports to the system `dxgi.dll`, filters strictly to audited
// UE5 game executables in `facts::kProfiles`, reads `flat3d-ue5-sbs.ini`, writes
// `flat3d-ue5-sbs.log`, and hooks DXGI swapchains for D3D12 + D3D11 per-eye 16:9 HUD replay.

#include <windows.h>

#include <atomic>
#include <cstdarg>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <cwchar>
#include <string>
#include <string_view>

#include "ue5sbs/build_facts.hpp"
#include "ue5sbs/runtime.hpp"
#include "ui_sbs.hpp"

namespace ue5sbs {
namespace {

constexpr const wchar_t* kConfigFileName = L"flat3d-ue5-sbs.ini";
constexpr const wchar_t* kLogFileName = L"flat3d-ue5-sbs.log";

SRWLOCK g_log_lock = SRWLOCK_INIT;
std::wstring g_game_dir;
std::atomic<bool> g_is_game_process{false};
const facts::GameProfile* g_active_profile = nullptr;
INIT_ONCE g_real_dxgi_once = INIT_ONCE_STATIC_INIT;
HMODULE g_real_dxgi = nullptr;

std::string TrimAscii(std::string_view s) {
    while (!s.empty() && (s.front() == ' ' || s.front() == '\t' || s.front() == '\r' ||
                          s.front() == '\n')) {
        s.remove_prefix(1);
    }
    while (!s.empty() && (s.back() == ' ' || s.back() == '\t' || s.back() == '\r' ||
                          s.back() == '\n')) {
        s.remove_suffix(1);
    }
    return std::string(s);
}

bool ParseBool(const std::string& v, bool fallback) {
    if (v == "1" || v == "true" || v == "on" || v == "yes") return true;
    if (v == "0" || v == "false" || v == "off" || v == "no") return false;
    return fallback;
}

BOOL CALLBACK LoadRealDxgi(PINIT_ONCE, PVOID, PVOID*) {
    wchar_t sys_dir[MAX_PATH]{};
    const UINT n = GetSystemDirectoryW(sys_dir, MAX_PATH);
    if (n == 0 || n + 10 >= MAX_PATH) {
        return TRUE;
    }
    std::wstring full_path(sys_dir, n);
    full_path += L"\\dxgi.dll";
    g_real_dxgi = LoadLibraryW(full_path.c_str());
    if (g_real_dxgi == nullptr) {
        Log("dxgi: could not load system dxgi.dll (error %lu)", GetLastError());
    }
    return TRUE;
}

FARPROC RealDxgiExport(const char* symbol) {
    InitOnceExecuteOnce(&g_real_dxgi_once, LoadRealDxgi, nullptr, nullptr);
    if (g_real_dxgi == nullptr) return nullptr;
    return GetProcAddress(g_real_dxgi, symbol);
}

DWORD WINAPI WorkerThread(LPVOID) {
    ResolvePatternsForProfile(g_active_profile);
    const Config config = LoadConfig();
    RunStereoWorker(config);
    return 0;
}

}  // namespace

const facts::GameProfile* MatchProfileForExe(const wchar_t* exe_basename) {
    if (!exe_basename) return nullptr;
    for (std::size_t i = 0; i < facts::kProfileCount; ++i) {
        if (_wcsicmp(exe_basename, facts::kProfiles[i].exe_name) == 0) {
            return &facts::kProfiles[i];
        }
    }
    return nullptr;
}

void Log(const char* fmt, ...) {
    if (!g_is_game_process.load(std::memory_order_acquire) || g_game_dir.empty()) {
        return;
    }
    AcquireSRWLockExclusive(&g_log_lock);
    const std::wstring path = g_game_dir + kLogFileName;
    FILE* f = _wfopen(path.c_str(), L"ab");
    if (!f) {
        ReleaseSRWLockExclusive(&g_log_lock);
        return;
    }
    SYSTEMTIME st{};
    GetLocalTime(&st);
    std::fprintf(f, "[%02u:%02u:%02u.%03u] [tid:%lu] ", static_cast<unsigned>(st.wHour),
                 static_cast<unsigned>(st.wMinute), static_cast<unsigned>(st.wSecond),
                 static_cast<unsigned>(st.wMilliseconds),
                 static_cast<unsigned long>(GetCurrentThreadId()));
    va_list args;
    va_start(args, fmt);
    std::vfprintf(f, fmt, args);
    va_end(args);
    std::fputc('\n', f);
    std::fclose(f);
    ReleaseSRWLockExclusive(&g_log_lock);
}

Config LoadConfig() {
    Config config{};
    const std::wstring ini_path = g_game_dir + kConfigFileName;
    FILE* f = _wfopen(ini_path.c_str(), L"rb");
    if (!f) {
        Log("config: %ls not found; using defaults", kConfigFileName);
    } else {
        char line_buf[512];
        while (std::fgets(line_buf, sizeof(line_buf), f) != nullptr) {
            const std::string line = TrimAscii(line_buf);
            if (line.empty() || line[0] == '#' || line[0] == ';' || line[0] == '[') continue;
            const std::size_t eq = line.find('=');
            if (eq == std::string::npos) continue;
            const std::string key = TrimAscii(std::string_view(line).substr(0, eq));
            const std::string val = TrimAscii(std::string_view(line).substr(eq + 1));
            if (key == "ipd_mm") {
                const float v = std::strtof(val.c_str(), nullptr);
                if (v >= 40.0f && v <= 85.0f) config.ipd_mm = v;
            } else if (key == "convergence_m") {
                const float v = std::strtof(val.c_str(), nullptr);
                if (v == 0.0f || (v >= 0.3f && v <= 100.0f)) config.convergence_m = v;
            } else if (key == "fallback_fov_deg") {
                const float v = std::strtof(val.c_str(), nullptr);
                if (v >= 20.0f && v <= 160.0f) config.fallback_fov_deg = v;
            } else if (key == "enabled") {
                config.enabled = ParseBool(val, config.enabled);
            } else if (key == "fov_from_game") {
                config.fov_from_game = ParseBool(val, config.fov_from_game);
            } else if (key == "swap_eyes") {
                config.swap_eyes = ParseBool(val, config.swap_eyes);
            } else if (key == "hud_sbs") {
                config.hud_sbs = ParseBool(val, config.hud_sbs);
            } else if (key == "hud_16_9_shift") {
                config.hud_16_9_shift = ParseBool(val, config.hud_16_9_shift);
            }
        }
        std::fclose(f);
    }
    Log("config: ipd_mm=%.1f convergence_m=%.2f fallback_fov_deg=%.1f enabled=%d fov_from_game=%d "
        "swap_eyes=%d hud_sbs=%d hud_16_9_shift=%d",
        static_cast<double>(config.ipd_mm), static_cast<double>(config.convergence_m),
        static_cast<double>(config.fallback_fov_deg), config.enabled ? 1 : 0,
        config.fov_from_game ? 1 : 0, config.swap_eyes ? 1 : 0, config.hud_sbs ? 1 : 0,
        config.hud_16_9_shift ? 1 : 0);
    InitUiSbs(&Log, config.hud_sbs, config.hud_16_9_shift);
    return config;
}

}  // namespace ue5sbs

extern "C" {

HRESULT WINAPI CreateDXGIFactory(REFIID riid, void** factory) {
    using Fn = HRESULT(WINAPI*)(REFIID, void**);
    const auto fn = reinterpret_cast<Fn>(ue5sbs::RealDxgiExport("CreateDXGIFactory"));
    if (fn == nullptr) return E_NOTIMPL;
    const HRESULT hr = fn(riid, factory);
    if (SUCCEEDED(hr) && factory != nullptr && *factory != nullptr) {
        ue5sbs::OnFactoryCreated(*factory);
    }
    return hr;
}

HRESULT WINAPI CreateDXGIFactory1(REFIID riid, void** factory) {
    using Fn = HRESULT(WINAPI*)(REFIID, void**);
    const auto fn = reinterpret_cast<Fn>(ue5sbs::RealDxgiExport("CreateDXGIFactory1"));
    if (fn == nullptr) return E_NOTIMPL;
    const HRESULT hr = fn(riid, factory);
    if (SUCCEEDED(hr) && factory != nullptr && *factory != nullptr) {
        ue5sbs::OnFactoryCreated(*factory);
    }
    return hr;
}

HRESULT WINAPI CreateDXGIFactory2(UINT flags, REFIID riid, void** factory) {
    using Fn = HRESULT(WINAPI*)(UINT, REFIID, void**);
    const auto fn = reinterpret_cast<Fn>(ue5sbs::RealDxgiExport("CreateDXGIFactory2"));
    if (fn == nullptr) return E_NOTIMPL;
    const HRESULT hr = fn(flags, riid, factory);
    if (SUCCEEDED(hr) && factory != nullptr && *factory != nullptr) {
        ue5sbs::OnFactoryCreated(*factory);
    }
    return hr;
}

HRESULT WINAPI DXGIDeclareAdapterRemovalSupport() {
    using Fn = HRESULT(WINAPI*)();
    const auto fn = reinterpret_cast<Fn>(ue5sbs::RealDxgiExport("DXGIDeclareAdapterRemovalSupport"));
    return fn != nullptr ? fn() : E_NOTIMPL;
}

HRESULT WINAPI DXGIGetDebugInterface1(UINT flags, REFIID riid, void** debug) {
    using Fn = HRESULT(WINAPI*)(UINT, REFIID, void**);
    const auto fn = reinterpret_cast<Fn>(ue5sbs::RealDxgiExport("DXGIGetDebugInterface1"));
    return fn != nullptr ? fn(flags, riid, debug) : E_NOINTERFACE;
}

}  // extern "C"

BOOL APIENTRY DllMain(HINSTANCE instance, DWORD reason, LPVOID /*reserved*/) {
    if (reason != DLL_PROCESS_ATTACH) return TRUE;
    DisableThreadLibraryCalls(instance);

    wchar_t exe_path[MAX_PATH]{};
    const DWORD len = GetModuleFileNameW(nullptr, exe_path, MAX_PATH);
    if (len == 0 || len >= MAX_PATH) return TRUE;
    const wchar_t* slash_back = std::wcsrchr(exe_path, L'\\');
    const wchar_t* slash_fwd = std::wcsrchr(exe_path, L'/');
    const wchar_t* sep = slash_back;
    if (slash_fwd != nullptr && (sep == nullptr || slash_fwd > sep)) sep = slash_fwd;
    const wchar_t* basename = sep != nullptr ? (sep + 1) : exe_path;
    const ue5sbs::facts::GameProfile* profile = ue5sbs::MatchProfileForExe(basename);
    if (profile == nullptr) {
        return TRUE;
    }
    if (sep != nullptr) {
        ue5sbs::g_game_dir.assign(exe_path, static_cast<std::size_t>((sep + 1) - exe_path));
    }
    ue5sbs::g_active_profile = profile;
    ue5sbs::g_is_game_process.store(true, std::memory_order_release);
    DeleteFileW((ue5sbs::g_game_dir + ue5sbs::kLogFileName).c_str());
    ue5sbs::Log("flat3d-ue5-sbs: attached to %ls (profile=%s)", profile->exe_name, profile->id);
    ue5sbs::InitUiSbs(&ue5sbs::Log, true);

    HANDLE thread = CreateThread(nullptr, 0, ue5sbs::WorkerThread, nullptr, 0, nullptr);
    if (thread != nullptr) {
        CloseHandle(thread);
    } else {
        ue5sbs::Log("flat3d-ue5-sbs: CreateThread failed (%lu); running unmodified", GetLastError());
    }
    return TRUE;
}
