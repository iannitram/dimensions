// SPDX-License-Identifier: GPL-3.0-only
// Flat to 3D — Mafia: The Old Country (`steam:1941540`) D3D12 backbuffer UI dual-viewport pass (#500, #534).
//
// Hooks IDXGIFactory::{CreateSwapChain}, IDXGIFactory2::{CreateSwapChainForHwnd,
// CreateSwapChainForComposition}, IDXGISwapChain::{Present, ResizeBuffers},
// ID3D12Device::CreateRenderTargetView, and ID3D12GraphicsCommandList::{Reset, OMSetRenderTargets,
// RSSetViewports, RSSetScissorRects, DrawInstanced, DrawIndexedInstanced} via COM vtable swaps
// (data writes only, zero exe .arch patches).
//
// Hardening (#534 B1-B10):
//   - Lock-free open-addressed command-list state table (no global SRWLOCK on RHI draw hot path).
//   - Atomic descriptor-slot RTV map keyed strictly by pinned IDXGISwapChain::GetBuffer resources
//     (no 64-entry FIFO eviction, no IsFullWidthColorTarget 4-view squash heuristic).
//   - Per-swapchain backbuffer tracking and unconditional RTV generation reset on ResizeBuffers.
//   - Full-target scissor restoration when !has_scissor after dual-viewport replay.
//   - Execute-bit-preserving VirtualProtect in HookVtableSlot.
//   - DXGI_PRESENT_TEST passthrough guard + 5-second rolling real-FPS logger + non-indexed full-VP
//     backbuffer draw diagnostic counter.

#include "ui_sbs.hpp"

#include "mafia/stereo_math.hpp"

#include <d3d12.h>
#include <dxgi1_4.h>
#include <windows.h>

#include <atomic>
#include <cmath>
#include <cstddef>
#include <cstdint>
#include <unordered_map>
#include <vector>

namespace mafia {
namespace {

constexpr std::size_t kIdxgiFactoryCreateSwapChain = 10;
constexpr std::size_t kIdxgiFactory2CreateSwapChainForHwnd = 15;
constexpr std::size_t kIdxgiFactory2CreateSwapChainForComposition = 24;
constexpr std::size_t kIdxgiSwapChainPresent = 8;
constexpr std::size_t kIdxgiSwapChainResizeBuffers = 13;
constexpr std::size_t kId3d12DeviceCreateRenderTargetView = 20;
constexpr std::size_t kId3d12CmdListReset = 10;
constexpr std::size_t kId3d12CmdListDrawInstanced = 12;
constexpr std::size_t kId3d12CmdListDrawIndexedInstanced = 13;
constexpr std::size_t kId3d12CmdListRSSetViewports = 21;
constexpr std::size_t kId3d12CmdListRSSetScissorRects = 22;
constexpr std::size_t kId3d12CmdListOMSetRenderTargets = 46;

constexpr std::size_t kCmdCapacity = 4096;  // power of two
constexpr std::size_t kRtvCapacity = 4096;  // power of two
constexpr std::size_t kMaxBackbuffers = 32;

LogFn g_log = nullptr;
std::atomic<bool> g_enabled{true};
std::atomic<bool> g_stereo_active{false};
std::atomic<bool> g_ui_16_9_shift{true};

std::atomic<UINT> g_width{0};
std::atomic<UINT> g_height{0};
std::atomic<DXGI_FORMAT> g_sc_format{DXGI_FORMAT_UNKNOWN};
std::atomic<std::uint64_t> g_bb_rtv_by_unk{0};
std::atomic<std::uint64_t> g_bb_rtv_by_desc{0};
std::atomic<std::uint64_t> g_real_presents{0};
std::atomic<std::uint64_t> g_test_presents{0};
std::atomic<std::uint64_t> g_ui_draws{0};
std::atomic<std::uint64_t> g_ui_draws_window{0};
std::atomic<std::uint64_t> g_non_indexed_bb_full_vp{0};
std::atomic<std::uint64_t> g_mrt_rejected{0};
std::atomic<std::uint64_t> g_cmd_table_overflow{0};
std::atomic<bool> g_logged_summary{false};
std::atomic<bool> g_logged_diag{false};
std::atomic<std::uint64_t> g_stereo_frames{0};
std::atomic<std::uint64_t> g_rtv_total{0};
std::atomic<std::uint64_t> g_bb_rtv_created{0};
std::atomic<std::uint64_t> g_om_calls{0};
std::atomic<std::uint64_t> g_om_bb_hits{0};
std::atomic<std::uint64_t> g_vp_calls{0};
std::atomic<std::uint64_t> g_vp_full_hits{0};
std::atomic<std::uint64_t> g_draw_calls{0};
std::atomic<std::uint64_t> g_draw_idx_calls{0};
std::atomic<std::uint64_t> g_draw_full_vp_hits{0};
std::atomic<std::uint64_t> g_vp_samples{0};

// Rolling 5-second real-FPS window state (updated on Present thread).
std::atomic<std::int64_t> g_qpc_freq{0};
std::atomic<std::int64_t> g_fps_window_start{0};
std::atomic<std::uint64_t> g_fps_window_frames{0};
std::atomic<UINT> g_scene_vp_w{0};
std::atomic<UINT> g_scene_vp_h{0};

// Per-swapchain backbuffer canonical IUnknown* tracking + atomic flat snapshot.
SRWLOCK g_bb_lock = SRWLOCK_INIT;
std::unordered_map<IDXGISwapChain*, std::vector<IUnknown*>> g_sc_backbuffers;
std::atomic<IUnknown*> g_bb_snapshot[kMaxBackbuffers]{};
std::atomic<std::size_t> g_bb_snapshot_count{0};

// Atomic descriptor-slot RTV classification table keyed by CPU descriptor handle (B1-B4).
struct RtvEntry {
    std::atomic<std::uintptr_t> ptr{0};
    std::atomic<std::uint32_t> gen{0};
    std::atomic<bool> is_backbuffer{false};
};
RtvEntry g_rtv_table[kRtvCapacity];
std::atomic<std::uint32_t> g_rtv_gen{1};

// Lock-free open-addressed command-list state table (B6).
// Each D3D12 command list is recorded by a single thread between Reset() and Close().
struct CmdState {
    bool is_backbuffer_rtv = false;
    bool is_full_vp = false;
    bool has_scissor = false;
    D3D12_VIEWPORT vp{};
    D3D12_RECT scissor{};
};

struct CmdEntry {
    std::atomic<ID3D12GraphicsCommandList*> key{nullptr};
    CmdState state{};
};
CmdEntry g_cmd_table[kCmdCapacity];

using CreateSwapChainFn = HRESULT(STDMETHODCALLTYPE*)(
    IDXGIFactory*, IUnknown*, DXGI_SWAP_CHAIN_DESC*, IDXGISwapChain**);
using CreateSwapChainForHwndFn = HRESULT(STDMETHODCALLTYPE*)(
    IDXGIFactory2*, IUnknown*, HWND, const DXGI_SWAP_CHAIN_DESC1*,
    const DXGI_SWAP_CHAIN_FULLSCREEN_DESC*, IDXGIOutput*, IDXGISwapChain1**);
using CreateSwapChainForCompFn = HRESULT(STDMETHODCALLTYPE*)(
    IDXGIFactory2*, IUnknown*, const DXGI_SWAP_CHAIN_DESC1*, IDXGIOutput*, IDXGISwapChain1**);
using PresentFn = HRESULT(STDMETHODCALLTYPE*)(IDXGISwapChain*, UINT, UINT);
using ResizeBuffersFn = HRESULT(STDMETHODCALLTYPE*)(IDXGISwapChain*, UINT, UINT, UINT, DXGI_FORMAT, UINT);
using CreateRtvFn = void(STDMETHODCALLTYPE*)(
    ID3D12Device*, ID3D12Resource*, const D3D12_RENDER_TARGET_VIEW_DESC*, D3D12_CPU_DESCRIPTOR_HANDLE);
using CmdResetFn = HRESULT(STDMETHODCALLTYPE*)(
    ID3D12GraphicsCommandList*, ID3D12CommandAllocator*, ID3D12PipelineState*);
using CmdDrawInstancedFn = void(STDMETHODCALLTYPE*)(
    ID3D12GraphicsCommandList*, UINT, UINT, UINT, UINT);
using CmdDrawIndexedInstancedFn = void(STDMETHODCALLTYPE*)(
    ID3D12GraphicsCommandList*, UINT, UINT, UINT, INT, UINT);
using CmdSetViewportsFn = void(STDMETHODCALLTYPE*)(
    ID3D12GraphicsCommandList*, UINT, const D3D12_VIEWPORT*);
using CmdSetScissorRectsFn = void(STDMETHODCALLTYPE*)(
    ID3D12GraphicsCommandList*, UINT, const D3D12_RECT*);
using CmdOMSetRenderTargetsFn = void(STDMETHODCALLTYPE*)(
    ID3D12GraphicsCommandList*, UINT, const D3D12_CPU_DESCRIPTOR_HANDLE*, BOOL,
    const D3D12_CPU_DESCRIPTOR_HANDLE*);

CreateSwapChainFn g_orig_create_sc_legacy = nullptr;
CreateSwapChainForHwndFn g_orig_create_sc_hwnd = nullptr;
CreateSwapChainForCompFn g_orig_create_sc_comp = nullptr;
PresentFn g_orig_present = nullptr;
ResizeBuffersFn g_orig_resize = nullptr;
CreateRtvFn g_orig_create_rtv = nullptr;
CmdResetFn g_orig_reset = nullptr;
CmdDrawInstancedFn g_orig_draw = nullptr;
CmdDrawIndexedInstancedFn g_orig_draw_indexed = nullptr;
CmdSetViewportsFn g_orig_set_vps = nullptr;
CmdSetScissorRectsFn g_orig_set_scs = nullptr;
CmdOMSetRenderTargetsFn g_orig_om_set_rts = nullptr;

std::size_t HashPtr(std::uintptr_t v) noexcept {
    v ^= v >> 33;
    v *= 0xff51afd7ed558ccdULL;
    v ^= v >> 33;
    v *= 0xc4ceb9fe1a85ec53ULL;
    v ^= v >> 33;
    return static_cast<std::size_t>(v);
}

// B7: Preserve existing execute bit when temporarily unprotecting COM vtables.
template <typename Fn>
bool HookVtableSlot(void* iface, std::size_t slot, Fn hook, Fn* out_orig) {
    if (!iface) return false;
    void** vtbl = *reinterpret_cast<void***>(iface);
    if (!vtbl) return false;
    void* current = vtbl[slot];
    if (current == reinterpret_cast<void*>(hook)) return true;

    MEMORY_BASIC_INFORMATION mbi{};
    if (VirtualQuery(&vtbl[slot], &mbi, sizeof(mbi)) == 0) return false;
    const bool is_exec = (mbi.Protect & (PAGE_EXECUTE | PAGE_EXECUTE_READ |
                                         PAGE_EXECUTE_READWRITE | PAGE_EXECUTE_WRITECOPY)) != 0;
    const DWORD rw_prot = is_exec ? PAGE_EXECUTE_READWRITE : PAGE_READWRITE;

    DWORD old_prot = 0;
    if (!VirtualProtect(&vtbl[slot], sizeof(void*), rw_prot, &old_prot)) return false;
    if (*out_orig == nullptr) *out_orig = reinterpret_cast<Fn>(current);
    vtbl[slot] = reinterpret_cast<void*>(hook);
    VirtualProtect(&vtbl[slot], sizeof(void*), old_prot, &old_prot);
    return true;
}

CmdState* FindOrInsertCmdState(ID3D12GraphicsCommandList* cl, bool insert) noexcept {
    if (!cl) return nullptr;
    const std::size_t mask = kCmdCapacity - 1;
    const std::size_t base = HashPtr(reinterpret_cast<std::uintptr_t>(cl)) & mask;
    for (std::size_t i = 0; i < kCmdCapacity; ++i) {
        auto& entry = g_cmd_table[(base + i) & mask];
        ID3D12GraphicsCommandList* k = entry.key.load(std::memory_order_acquire);
        if (k == cl) return &entry.state;
        if (k == nullptr) {
            if (!insert) return nullptr;
            ID3D12GraphicsCommandList* expected = nullptr;
            if (entry.key.compare_exchange_strong(expected, cl,
                                                  std::memory_order_acq_rel,
                                                  std::memory_order_acquire)) {
                entry.state = CmdState{};
                return &entry.state;
            }
            if (expected == cl) return &entry.state;
        }
    }
    if (insert) g_cmd_table_overflow.fetch_add(1, std::memory_order_relaxed);
    return nullptr;
}

IUnknown* CanonicalUnknown(IUnknown* obj) noexcept {
    if (!obj) return nullptr;
    IUnknown* unk = nullptr;
    if (SUCCEEDED(obj->QueryInterface(__uuidof(IUnknown), reinterpret_cast<void**>(&unk))) && unk) {
        unk->Release();
        return unk;
    }
    return obj;
}

void RebuildBackbufferSnapshotLocked() {
    std::size_t count = 0;
    for (const auto& kv : g_sc_backbuffers) {
        for (IUnknown* res : kv.second) {
            bool dup = false;
            for (std::size_t i = 0; i < count; ++i) {
                if (g_bb_snapshot[i].load(std::memory_order_relaxed) == res) {
                    dup = true;
                    break;
                }
            }
            if (!dup && count < kMaxBackbuffers) {
                g_bb_snapshot[count].store(res, std::memory_order_relaxed);
                ++count;
            }
        }
    }
    g_bb_snapshot_count.store(count, std::memory_order_release);
}

bool IsBackbufferResourceByIdentity(ID3D12Resource* res) noexcept {
    if (!res) return false;
    IUnknown* unk = CanonicalUnknown(res);
    const std::size_t count = g_bb_snapshot_count.load(std::memory_order_acquire);
    for (std::size_t i = 0; i < count; ++i) {
        IUnknown* bb = g_bb_snapshot[i].load(std::memory_order_relaxed);
        if (bb == unk || bb == static_cast<IUnknown*>(res)) return true;
    }
    return false;
}

bool IsStrictSwapchainBackbufferDesc(ID3D12Resource* res) noexcept {
    if (!res) return false;
    const UINT w = g_width.load(std::memory_order_acquire);
    const UINT h = g_height.load(std::memory_order_acquire);
    const DXGI_FORMAT sc_fmt = g_sc_format.load(std::memory_order_acquire);
    if (!math::IsFullSbsSwapchain(w, h)) return false;
    const D3D12_RESOURCE_DESC d = res->GetDesc();
    if (d.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D || d.Width != w || d.Height != h ||
        d.MipLevels != 1 || d.DepthOrArraySize != 1 || d.SampleDesc.Count != 1 ||
        (d.Flags & D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET) == 0) {
        return false;
    }
    if (sc_fmt != DXGI_FORMAT_UNKNOWN && d.Format == sc_fmt) return true;
    return d.Format == DXGI_FORMAT_R8G8B8A8_UNORM ||
           d.Format == DXGI_FORMAT_R8G8B8A8_UNORM_SRGB ||
           d.Format == DXGI_FORMAT_B8G8R8A8_UNORM ||
           d.Format == DXGI_FORMAT_B8G8R8A8_UNORM_SRGB ||
           d.Format == DXGI_FORMAT_R10G10B10A2_UNORM;
}

void ClearRtvTable() noexcept {
    const std::uint32_t next_gen = g_rtv_gen.fetch_add(1, std::memory_order_acq_rel) + 1;
    // Wraparound guard (extremely unlikely, clears table cleanly).
    if (next_gen == 0) {
        for (auto& e : g_rtv_table) {
            e.ptr.store(0, std::memory_order_relaxed);
            e.gen.store(0, std::memory_order_relaxed);
            e.is_backbuffer.store(false, std::memory_order_relaxed);
        }
        g_rtv_gen.store(1, std::memory_order_release);
    }
}

// B1-B4: Slot-keyed descriptor map (overwrites reused CPU descriptors cleanly; never FIFO-evicts).
void RecordRtvClassification(std::uintptr_t handle, bool is_bb) noexcept {
    if (!handle) return;
    const std::uint32_t gen = g_rtv_gen.load(std::memory_order_acquire);
    const std::size_t mask = kRtvCapacity - 1;
    const std::size_t base = HashPtr(handle) & mask;
    for (std::size_t i = 0; i < kRtvCapacity; ++i) {
        auto& e = g_rtv_table[(base + i) & mask];
        const std::uint32_t egen = e.gen.load(std::memory_order_acquire);
        const std::uintptr_t eptr = e.ptr.load(std::memory_order_acquire);
        if (egen == gen && eptr == handle) {
            e.is_backbuffer.store(is_bb, std::memory_order_release);
            return;
        }
        if (egen != gen || eptr == 0) {
            e.ptr.store(handle, std::memory_order_relaxed);
            e.is_backbuffer.store(is_bb, std::memory_order_relaxed);
            e.gen.store(gen, std::memory_order_release);
            return;
        }
    }
}

bool IsBackbufferRtv(std::uintptr_t handle) noexcept {
    if (!handle) return false;
    const std::uint32_t gen = g_rtv_gen.load(std::memory_order_acquire);
    const std::size_t mask = kRtvCapacity - 1;
    const std::size_t base = HashPtr(handle) & mask;
    for (std::size_t i = 0; i < kRtvCapacity; ++i) {
        const auto& e = g_rtv_table[(base + i) & mask];
        const std::uint32_t egen = e.gen.load(std::memory_order_acquire);
        if (egen != gen) return false;
        if (e.ptr.load(std::memory_order_acquire) == handle) {
            return e.is_backbuffer.load(std::memory_order_acquire);
        }
    }
    return false;
}

void RecordSwapChainBuffers(IDXGISwapChain* sc, UINT count, UINT w, UINT h, DXGI_FORMAT fmt, bool clear_rtvs) {
    if (!sc) return;
    g_width.store(w, std::memory_order_release);
    g_height.store(h, std::memory_order_release);
    if (fmt != DXGI_FORMAT_UNKNOWN) g_sc_format.store(fmt, std::memory_order_release);
    std::vector<IUnknown*> found;
    found.reserve(count);
    for (UINT i = 0; i < count; ++i) {
        ID3D12Resource* res = nullptr;
        if (SUCCEEDED(sc->GetBuffer(i, __uuidof(ID3D12Resource), reinterpret_cast<void**>(&res))) && res) {
            found.push_back(CanonicalUnknown(res));
            res->Release();
        }
    }
    AcquireSRWLockExclusive(&g_bb_lock);
    g_sc_backbuffers[sc] = std::move(found);
    RebuildBackbufferSnapshotLocked();
    if (clear_rtvs) ClearRtvTable();
    const std::size_t sc_count = g_sc_backbuffers.size();
    const std::size_t bb_total = g_bb_snapshot_count.load(std::memory_order_relaxed);
    ReleaseSRWLockExclusive(&g_bb_lock);
    if (g_log) {
        g_log("ui_sbs: swapchain %p %ux%u fmt=%u (sc=%zu bb_total=%zu full_sbs=%d)",
              sc, w, h, static_cast<unsigned>(fmt), sc_count, bb_total,
              math::IsFullSbsSwapchain(w, h) ? 1 : 0);
    }
}

void STDMETHODCALLTYPE HookedCreateRtv(
    ID3D12Device* dev, ID3D12Resource* res, const D3D12_RENDER_TARGET_VIEW_DESC* desc,
    D3D12_CPU_DESCRIPTOR_HANDLE dest) {
    g_orig_create_rtv(dev, res, desc, dest);
    g_rtv_total.fetch_add(1, std::memory_order_relaxed);
    // B1: Match canonical COM identity first, falling back to strict swapchain-buffer desc under vkd3d-proton.
    bool is_bb = false;
    if (IsBackbufferResourceByIdentity(res)) {
        is_bb = true;
        g_bb_rtv_by_unk.fetch_add(1, std::memory_order_relaxed);
    } else if (IsStrictSwapchainBackbufferDesc(res)) {
        is_bb = true;
        g_bb_rtv_by_desc.fetch_add(1, std::memory_order_relaxed);
    }
    if (is_bb) g_bb_rtv_created.fetch_add(1, std::memory_order_relaxed);
    RecordRtvClassification(dest.ptr, is_bb);
}

HRESULT STDMETHODCALLTYPE HookedCmdReset(
    ID3D12GraphicsCommandList* cl, ID3D12CommandAllocator* alloc, ID3D12PipelineState* pso) {
    if (CmdState* st = FindOrInsertCmdState(cl, true)) {
        *st = CmdState{};
    }
    return g_orig_reset(cl, alloc, pso);
}

void STDMETHODCALLTYPE HookedOMSetRenderTargets(
    ID3D12GraphicsCommandList* cl, UINT num_rtvs, const D3D12_CPU_DESCRIPTOR_HANDLE* rtvs,
    BOOL single_handle, const D3D12_CPU_DESCRIPTOR_HANDLE* dsv) {
    g_om_calls.fetch_add(1, std::memory_order_relaxed);
    bool is_bb = false;
    if (num_rtvs >= 1 && rtvs != nullptr) {
        const bool primary_bb = IsBackbufferRtv(rtvs[0].ptr);
        if (primary_bb) {
            // B9: Reject ambiguous MRTs binding secondary non-backbuffer color targets alongside BB.
            if (num_rtvs == 1) {
                is_bb = true;
            } else {
                bool extra_non_bb = false;
                if (!single_handle) {
                    for (UINT i = 1; i < num_rtvs; ++i) {
                        if (rtvs[i].ptr != 0 && !IsBackbufferRtv(rtvs[i].ptr)) {
                            extra_non_bb = true;
                            break;
                        }
                    }
                } else {
                    extra_non_bb = true;
                }
                if (extra_non_bb) {
                    g_mrt_rejected.fetch_add(1, std::memory_order_relaxed);
                } else {
                    is_bb = true;
                }
            }
        }
    }
    if (is_bb) g_om_bb_hits.fetch_add(1, std::memory_order_relaxed);
    if (CmdState* st = FindOrInsertCmdState(cl, true)) {
        st->is_backbuffer_rtv = is_bb;
    }
    g_orig_om_set_rts(cl, num_rtvs, rtvs, single_handle, dsv);
}

void STDMETHODCALLTYPE HookedRSSetViewports(
    ID3D12GraphicsCommandList* cl, UINT num, const D3D12_VIEWPORT* vps) {
    const UINT w = g_width.load(std::memory_order_acquire);
    const UINT h = g_height.load(std::memory_order_acquire);
    g_vp_calls.fetch_add(1, std::memory_order_relaxed);
    bool full = false;
    D3D12_VIEWPORT first{};
    if (num == 1 && vps != nullptr) {
        first = vps[0];
        full = (math::IsFullSbsSwapchain(w, h) &&
                std::fabs(first.Width - static_cast<float>(w)) < 2.0f &&
                std::fabs(first.Height - static_cast<float>(h)) < 2.0f &&
                std::fabs(first.TopLeftX) < 1.0f &&
                std::fabs(first.TopLeftY) < 1.0f);
        if (full) g_vp_full_hits.fetch_add(1, std::memory_order_relaxed);
        else if (first.Width >= 800.0f && first.Height >= 400.0f &&
                 static_cast<UINT>(first.Width) < w) {
            g_scene_vp_w.store(static_cast<UINT>(first.Width), std::memory_order_relaxed);
            g_scene_vp_h.store(static_cast<UINT>(first.Height), std::memory_order_relaxed);
        }
        if (g_stereo_active.load(std::memory_order_relaxed) && first.Width >= 1900.0f) {
            if (g_vp_samples.fetch_add(1, std::memory_order_relaxed) < 12 && g_log) {
                CmdState* cur = FindOrInsertCmdState(cl, false);
                g_log("ui_sbs vp: x=%.1f y=%.1f w=%.1f h=%.1f full=%d bb=%d",
                      first.TopLeftX, first.TopLeftY, first.Width, first.Height,
                      full ? 1 : 0, (cur && cur->is_backbuffer_rtv) ? 1 : 0);
            }
        }
    }
    if (CmdState* st = FindOrInsertCmdState(cl, true)) {
        st->is_full_vp = full;
        if (num == 1 && vps != nullptr) st->vp = first;
    }
    g_orig_set_vps(cl, num, vps);
}

void STDMETHODCALLTYPE HookedRSSetScissorRects(
    ID3D12GraphicsCommandList* cl, UINT num, const D3D12_RECT* rects) {
    if (CmdState* st = FindOrInsertCmdState(cl, true)) {
        st->has_scissor = (num >= 1 && rects != nullptr);
        if (st->has_scissor) st->scissor = rects[0];
    }
    g_orig_set_scs(cl, num, rects);
}

bool TryGetActiveBackbufferState(ID3D12GraphicsCommandList* cl, CmdState* out_state,
                                 UINT* out_w, UINT* out_h) noexcept {
    if (!g_enabled.load(std::memory_order_relaxed) ||
        !g_stereo_active.load(std::memory_order_acquire)) {
        return false;
    }
    const UINT w = g_width.load(std::memory_order_acquire);
    const UINT h = g_height.load(std::memory_order_acquire);
    if (!math::IsFullSbsSwapchain(w, h)) return false;
    const CmdState* st = FindOrInsertCmdState(cl, false);
    if (!st || !st->is_full_vp) return false;
    g_draw_full_vp_hits.fetch_add(1, std::memory_order_relaxed);
    if (!st->is_backbuffer_rtv) return false;
    *out_state = *st;
    *out_w = w;
    *out_h = h;
    return true;
}

void MakeEyeHalves(const CmdState& st, UINT w, UINT h, D3D12_VIEWPORT* vp_l, D3D12_VIEWPORT* vp_r,
                   D3D12_RECT* sc_l, D3D12_RECT* sc_r) noexcept {
    const LONG hw = static_cast<LONG>(w / 2);
    const float half_w = static_cast<float>(hw);
    if (g_ui_16_9_shift.load(std::memory_order_relaxed)) {
        // Noesis::IView::SetSize(W/2, H) lays out UI in true 16:9 within x=[0..W/2) while keeping
        // the full-width WxH projection. Keep Width=W for both eyes and shift TopLeftX by +W/2
        // for the right eye so both eyes receive crisp 1:1 aspect-ratio UI with zero horizontal squish.
        *vp_l = {0.0f, 0.0f, static_cast<float>(w), static_cast<float>(h), st.vp.MinDepth, st.vp.MaxDepth};
        *vp_r = {half_w, 0.0f, static_cast<float>(w), static_cast<float>(h), st.vp.MinDepth, st.vp.MaxDepth};
        if (st.has_scissor) {
            const LONG l = std::clamp(st.scissor.left, 0L, hw);
            const LONG r = std::clamp(st.scissor.right, 0L, hw);
            *sc_l = {l, st.scissor.top, r, st.scissor.bottom};
            *sc_r = {hw + l, st.scissor.top, hw + r, st.scissor.bottom};
        } else {
            *sc_l = {0, 0, hw, static_cast<LONG>(h)};
            *sc_r = {hw, 0, static_cast<LONG>(w), static_cast<LONG>(h)};
        }
    } else {
        *vp_l = {0.0f, 0.0f, half_w, static_cast<float>(h), st.vp.MinDepth, st.vp.MaxDepth};
        *vp_r = {half_w, 0.0f, half_w, static_cast<float>(h), st.vp.MinDepth, st.vp.MaxDepth};
        if (st.has_scissor) {
            *sc_l = {st.scissor.left / 2, st.scissor.top, st.scissor.right / 2, st.scissor.bottom};
            *sc_r = {hw + st.scissor.left / 2, st.scissor.top, hw + st.scissor.right / 2, st.scissor.bottom};
        } else {
            *sc_l = {0, 0, hw, static_cast<LONG>(h)};
            *sc_r = {hw, 0, static_cast<LONG>(w), static_cast<LONG>(h)};
        }
    }
}

void STDMETHODCALLTYPE HookedDrawInstanced(
    ID3D12GraphicsCommandList* cl, UINT vtx, UINT inst, UINT start_vtx, UINT start_inst) {
    g_draw_calls.fetch_add(1, std::memory_order_relaxed);
    // B10: Track non-indexed full-viewport backbuffer draws without replaying blindly.
    if (g_stereo_active.load(std::memory_order_relaxed)) {
        const CmdState* st = FindOrInsertCmdState(cl, false);
        if (st && st->is_full_vp && st->is_backbuffer_rtv) {
            g_non_indexed_bb_full_vp.fetch_add(1, std::memory_order_relaxed);
        }
    }
    g_orig_draw(cl, vtx, inst, start_vtx, start_inst);
}

void STDMETHODCALLTYPE HookedDrawIndexedInstanced(
    ID3D12GraphicsCommandList* cl, UINT idx, UINT inst, UINT start_idx, INT base_vtx, UINT start_inst) {
    g_draw_idx_calls.fetch_add(1, std::memory_order_relaxed);
    CmdState st{};
    UINT w = 0, h = 0;
    if (TryGetActiveBackbufferState(cl, &st, &w, &h)) {
        D3D12_VIEWPORT vp_l, vp_r;
        D3D12_RECT sc_l, sc_r;
        MakeEyeHalves(st, w, h, &vp_l, &vp_r, &sc_l, &sc_r);
        g_orig_set_vps(cl, 1, &vp_l);
        g_orig_set_scs(cl, 1, &sc_l);
        g_orig_draw_indexed(cl, idx, inst, start_idx, base_vtx, start_inst);
        g_orig_set_vps(cl, 1, &vp_r);
        g_orig_set_scs(cl, 1, &sc_r);
        g_orig_draw_indexed(cl, idx, inst, start_idx, base_vtx, start_inst);
        g_orig_set_vps(cl, 1, &st.vp);
        // B5: Always restore full-target scissor when !st.has_scissor to prevent right-half leak.
        if (st.has_scissor) {
            g_orig_set_scs(cl, 1, &st.scissor);
        } else {
            const D3D12_RECT full_sc{0, 0, static_cast<LONG>(w), static_cast<LONG>(h)};
            g_orig_set_scs(cl, 1, &full_sc);
        }
        g_ui_draws.fetch_add(1, std::memory_order_relaxed);
        g_ui_draws_window.fetch_add(1, std::memory_order_relaxed);
        return;
    }
    g_orig_draw_indexed(cl, idx, inst, start_idx, base_vtx, start_inst);
}

std::atomic<std::uint64_t> g_last_resize_frame{0};

BOOL CALLBACK FindSbsMonitorCb(HMONITOR mon, HDC, LPRECT, LPARAM out_rect) {
    MONITORINFO mi{};
    mi.cbSize = sizeof(mi);
    if (GetMonitorInfoW(mon, &mi)) {
        const LONG w = mi.rcMonitor.right - mi.rcMonitor.left;
        const LONG h = mi.rcMonitor.bottom - mi.rcMonitor.top;
        if (w > 0 && h > 0 &&
            math::IsFullSbsSwapchain(static_cast<std::uint32_t>(w),
                                     static_cast<std::uint32_t>(h))) {
            *reinterpret_cast<RECT*>(out_rect) = mi.rcMonitor;
            return FALSE;
        }
    }
    return TRUE;
}

void SyncWindowToLiveSbs(IDXGISwapChain* sc) {
    if (!sc) return;
    DXGI_SWAP_CHAIN_DESC desc{};
    if (FAILED(sc->GetDesc(&desc)) || !desc.OutputWindow || !IsWindow(desc.OutputWindow)) {
        return;
    }
    HWND hwnd = desc.OutputWindow;
    const std::uint32_t cur_w = g_width.load(std::memory_order_relaxed);
    const std::uint32_t cur_h = g_height.load(std::memory_order_relaxed);
    if (cur_w == 0 || cur_h == 0) return;

    const bool want_sbs = IsLiveSbsWanted();
    const bool cur_sbs = math::IsFullSbsSwapchain(cur_w, cur_h);
    if (want_sbs == cur_sbs) return;

    const std::uint64_t frame = g_real_presents.load(std::memory_order_relaxed);
    const std::uint64_t prev = g_last_resize_frame.load(std::memory_order_relaxed);
    if (prev != 0 && frame < prev + 45) return;

    MONITORINFO mi{};
    mi.cbSize = sizeof(mi);
    if (!GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mi)) return;
    LONG mon_x = mi.rcMonitor.left;
    LONG mon_y = mi.rcMonitor.top;
    LONG mon_w = mi.rcMonitor.right - mi.rcMonitor.left;
    LONG mon_h = mi.rcMonitor.bottom - mi.rcMonitor.top;

    int target_w = 0;
    int target_h = 0;
    if (want_sbs) {
        if (!(mon_w > 0 && mon_h > 0 &&
              math::IsFullSbsSwapchain(static_cast<std::uint32_t>(mon_w),
                                       static_cast<std::uint32_t>(mon_h)))) {
            RECT sbs{};
            EnumDisplayMonitors(nullptr, nullptr, &FindSbsMonitorCb,
                                reinterpret_cast<LPARAM>(&sbs));
            const LONG sw = sbs.right - sbs.left;
            const LONG sh = sbs.bottom - sbs.top;
            if (sw <= 0 || sh <= 0 ||
                !math::IsFullSbsSwapchain(static_cast<std::uint32_t>(sw),
                                         static_cast<std::uint32_t>(sh))) {
                return;
            }
            mon_x = sbs.left;
            mon_y = sbs.top;
            mon_w = sw;
            mon_h = sh;
        }
        target_w = static_cast<int>(mon_w);
        target_h = static_cast<int>(mon_h);
    } else {
        if (mon_w > 0 && mon_h > 0 &&
            !math::IsFullSbsSwapchain(static_cast<std::uint32_t>(mon_w),
                                      static_cast<std::uint32_t>(mon_h))) {
            target_w = static_cast<int>(mon_w);
            target_h = static_cast<int>(mon_h);
        } else {
            target_w = 1920;
            target_h = 1080;
        }
    }

    g_last_resize_frame.store(frame, std::memory_order_relaxed);
    const DWORD wnd_tid = GetWindowThreadProcessId(hwnd, nullptr);
    const bool same_thread = (wnd_tid != 0 && wnd_tid == GetCurrentThreadId());
    if (same_thread) {
        LONG_PTR style = GetWindowLongPtrW(hwnd, GWL_STYLE);
        if ((style & (WS_CAPTION | WS_THICKFRAME)) != 0) {
            style = (style & ~(WS_CAPTION | WS_THICKFRAME | WS_MINIMIZEBOX | WS_MAXIMIZEBOX)) |
                    static_cast<LONG_PTR>(WS_POPUP);
            SetWindowLongPtrW(hwnd, GWL_STYLE, style);
        }
        SetWindowPos(hwnd, nullptr, mon_x, mon_y, target_w, target_h,
                     SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED);
    } else {
        RECT outer{mon_x, mon_y, mon_x + target_w, mon_y + target_h};
        const LONG_PTR style = GetWindowLongPtrW(hwnd, GWL_STYLE);
        if ((style & (WS_CAPTION | WS_THICKFRAME)) != 0) {
            const LONG_PTR ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            AdjustWindowRectEx(&outer, static_cast<DWORD>(style), FALSE,
                               static_cast<DWORD>(ex_style));
        }
        SetWindowPos(hwnd, nullptr, outer.left, outer.top, outer.right - outer.left,
                     outer.bottom - outer.top,
                     SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS);
    }
    if (g_log) {
        g_log("window: live mode resize %ux%u -> %dx%d at (%ld,%ld) (want_sbs=%d async=%d)", cur_w,
              cur_h, target_w, target_h, mon_x, mon_y, want_sbs ? 1 : 0, same_thread ? 0 : 1);
    }
}

HRESULT STDMETHODCALLTYPE HookedPresent(IDXGISwapChain* sc, UINT sync, UINT flags) {
    // B10: Never count DXGI_PRESENT_TEST probes as real frames.
    if ((flags & DXGI_PRESENT_TEST) != 0) {
        g_test_presents.fetch_add(1, std::memory_order_relaxed);
        return g_orig_present(sc, sync, flags);
    }

    const HRESULT hr = g_orig_present(sc, sync, flags);
    if (FAILED(hr)) return hr;

    const std::uint64_t f = g_real_presents.fetch_add(1, std::memory_order_relaxed) + 1;
    SyncWindowToLiveSbs(sc);
    const std::uint64_t ui = g_ui_draws.load(std::memory_order_relaxed);

    // 5-second rolling real-FPS telemetry logger (zero allocations).
    LARGE_INTEGER now{};
    QueryPerformanceCounter(&now);
    std::int64_t freq = g_qpc_freq.load(std::memory_order_relaxed);
    if (freq == 0) {
        LARGE_INTEGER fi{};
        QueryPerformanceFrequency(&fi);
        freq = fi.QuadPart > 0 ? fi.QuadPart : 1;
        g_qpc_freq.store(freq, std::memory_order_relaxed);
    }
    std::int64_t win_start = g_fps_window_start.load(std::memory_order_relaxed);
    if (win_start == 0) {
        g_fps_window_start.compare_exchange_strong(win_start, now.QuadPart, std::memory_order_relaxed);
    } else {
        const std::uint64_t wf = g_fps_window_frames.fetch_add(1, std::memory_order_relaxed) + 1;
        const double elapsed_s = static_cast<double>(now.QuadPart - win_start) / static_cast<double>(freq);
        if (elapsed_s >= 5.0) {
            if (g_fps_window_start.compare_exchange_strong(win_start, now.QuadPart, std::memory_order_acq_rel)) {
                g_fps_window_frames.store(0, std::memory_order_relaxed);
                const std::uint64_t ui_w = g_ui_draws_window.exchange(0, std::memory_order_relaxed);
                if (g_log) {
                    const double fps = static_cast<double>(wf) / elapsed_s;
                    g_log("perf: real_fps=%.2f (%llu frames / %.2fs) sc=%ux%u scene_vp=%ux%u stereo=%d ui_draws=%llu (%.1f/f) non_idx_bb=%llu",
                          fps, static_cast<unsigned long long>(wf), elapsed_s,
                          g_width.load(std::memory_order_relaxed),
                          g_height.load(std::memory_order_relaxed),
                          g_scene_vp_w.load(std::memory_order_relaxed),
                          g_scene_vp_h.load(std::memory_order_relaxed),
                          g_stereo_active.load(std::memory_order_relaxed) ? 1 : 0,
                          static_cast<unsigned long long>(ui_w),
                          wf > 0 ? static_cast<double>(ui_w) / static_cast<double>(wf) : 0.0,
                          static_cast<unsigned long long>(g_non_indexed_bb_full_vp.load(std::memory_order_relaxed)));
                }
            }
        }
    }

    if (g_stereo_active.load(std::memory_order_relaxed)) {
        const std::uint64_t sf = g_stereo_frames.fetch_add(1, std::memory_order_relaxed) + 1;
        if (sf == 60 && !g_logged_diag.exchange(true) && g_log) {
            g_log("ui_sbs diag: bb=%zu rtv_total=%llu bb_rtv=%llu (unk=%llu desc=%llu) om=%llu om_bb=%llu mrt_rej=%llu vp=%llu vp_full=%llu draw=%llu draw_idx=%llu draw_full_vp=%llu ui_dup=%llu non_idx_bb=%llu cmd_ovf=%llu test_p=%llu",
                  g_bb_snapshot_count.load(std::memory_order_relaxed),
                  static_cast<unsigned long long>(g_rtv_total.load()),
                  static_cast<unsigned long long>(g_bb_rtv_created.load()),
                  static_cast<unsigned long long>(g_bb_rtv_by_unk.load()),
                  static_cast<unsigned long long>(g_bb_rtv_by_desc.load()),
                  static_cast<unsigned long long>(g_om_calls.load()),
                  static_cast<unsigned long long>(g_om_bb_hits.load()),
                  static_cast<unsigned long long>(g_mrt_rejected.load()),
                  static_cast<unsigned long long>(g_vp_calls.load()),
                  static_cast<unsigned long long>(g_vp_full_hits.load()),
                  static_cast<unsigned long long>(g_draw_calls.load()),
                  static_cast<unsigned long long>(g_draw_idx_calls.load()),
                  static_cast<unsigned long long>(g_draw_full_vp_hits.load()),
                  static_cast<unsigned long long>(ui),
                  static_cast<unsigned long long>(g_non_indexed_bb_full_vp.load()),
                  static_cast<unsigned long long>(g_cmd_table_overflow.load()),
                  static_cast<unsigned long long>(g_test_presents.load()));
        }
        if (ui > 0 && !g_logged_summary.exchange(true) && g_log) {
            g_log("ui_sbs: frame %llu active (%ux%u, duplicated ui_draws=%llu)",
                  static_cast<unsigned long long>(f), g_width.load(), g_height.load(),
                  static_cast<unsigned long long>(ui));
        }
    }
    return hr;
}

HRESULT STDMETHODCALLTYPE HookedResizeBuffers(
    IDXGISwapChain* sc, UINT count, UINT w, UINT h, DXGI_FORMAT fmt, UINT flags) {
    const HRESULT hr = g_orig_resize(sc, count, w, h, fmt, flags);
    if (SUCCEEDED(hr)) {
        DXGI_SWAP_CHAIN_DESC desc{};
        if (SUCCEEDED(sc->GetDesc(&desc))) {
            // B3: Unconditionally clear RTV table on every ResizeBuffers (even same-size recreations).
            RecordSwapChainBuffers(sc, desc.BufferCount, desc.BufferDesc.Width,
                                   desc.BufferDesc.Height, desc.BufferDesc.Format, true);
        }
    }
    return hr;
}

void InstallDeviceAndCmdListHooks(IUnknown* queue_or_dev) {
    if (!queue_or_dev) return;
    ID3D12Device* dev = nullptr;
    ID3D12CommandQueue* q = nullptr;
    if (SUCCEEDED(queue_or_dev->QueryInterface(__uuidof(ID3D12CommandQueue), reinterpret_cast<void**>(&q))) && q) {
        q->GetDevice(__uuidof(ID3D12Device), reinterpret_cast<void**>(&dev));
        q->Release();
    } else {
        queue_or_dev->QueryInterface(__uuidof(ID3D12Device), reinterpret_cast<void**>(&dev));
    }
    if (!dev) return;
    const bool ok_rtv = HookVtableSlot(dev, kId3d12DeviceCreateRenderTargetView, &HookedCreateRtv, &g_orig_create_rtv);
    ID3D12CommandAllocator* alloc = nullptr;
    ID3D12GraphicsCommandList* cl = nullptr;
    bool ok_cl = false;
    if (SUCCEEDED(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT,
                                              __uuidof(ID3D12CommandAllocator),
                                              reinterpret_cast<void**>(&alloc))) && alloc) {
        if (SUCCEEDED(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc, nullptr,
                                             __uuidof(ID3D12GraphicsCommandList),
                                             reinterpret_cast<void**>(&cl))) && cl) {
            ok_cl = HookVtableSlot(cl, kId3d12CmdListReset, &HookedCmdReset, &g_orig_reset) &&
                    HookVtableSlot(cl, kId3d12CmdListDrawInstanced, &HookedDrawInstanced, &g_orig_draw) &&
                    HookVtableSlot(cl, kId3d12CmdListDrawIndexedInstanced, &HookedDrawIndexedInstanced, &g_orig_draw_indexed) &&
                    HookVtableSlot(cl, kId3d12CmdListRSSetViewports, &HookedRSSetViewports, &g_orig_set_vps) &&
                    HookVtableSlot(cl, kId3d12CmdListRSSetScissorRects, &HookedRSSetScissorRects, &g_orig_set_scs) &&
                    HookVtableSlot(cl, kId3d12CmdListOMSetRenderTargets, &HookedOMSetRenderTargets, &g_orig_om_set_rts);
            cl->Release();
        }
        alloc->Release();
    }
    dev->Release();
    if (g_log) g_log("ui_sbs: D3D12 hooks rtv=%d cmdlist=%d", ok_rtv ? 1 : 0, ok_cl ? 1 : 0);
}

void OnSwapChainCreated(IDXGISwapChain* sc, IUnknown* device, UINT count, UINT w, UINT h, DXGI_FORMAT fmt) {
    if (!sc) return;
    RecordSwapChainBuffers(sc, count, w, h, fmt, false);
    InstallDeviceAndCmdListHooks(device);
    HookVtableSlot<PresentFn>(sc, kIdxgiSwapChainPresent, &HookedPresent, &g_orig_present);
    HookVtableSlot<ResizeBuffersFn>(sc, kIdxgiSwapChainResizeBuffers, &HookedResizeBuffers, &g_orig_resize);
    // B8: Also hook parent factory if obtained indirectly.
    IDXGIFactory2* parent = nullptr;
    if (SUCCEEDED(sc->GetParent(__uuidof(IDXGIFactory2), reinterpret_cast<void**>(&parent))) && parent) {
        OnFactoryCreated(parent);
        parent->Release();
    }
}

HRESULT STDMETHODCALLTYPE HookedCreateSwapChain(
    IDXGIFactory* factory, IUnknown* pDevice, DXGI_SWAP_CHAIN_DESC* pDesc, IDXGISwapChain** ppSwapChain) {
    const HRESULT hr = g_orig_create_sc_legacy(factory, pDevice, pDesc, ppSwapChain);
    if (SUCCEEDED(hr) && ppSwapChain && *ppSwapChain && pDesc) {
        OnSwapChainCreated(*ppSwapChain, pDevice, pDesc->BufferCount,
                           pDesc->BufferDesc.Width, pDesc->BufferDesc.Height, pDesc->BufferDesc.Format);
    }
    return hr;
}

HRESULT STDMETHODCALLTYPE HookedCreateSwapChainForHwnd(
    IDXGIFactory2* factory, IUnknown* pDevice, HWND hWnd, const DXGI_SWAP_CHAIN_DESC1* pDesc,
    const DXGI_SWAP_CHAIN_FULLSCREEN_DESC* pFs, IDXGIOutput* pOut, IDXGISwapChain1** ppSwapChain) {
    const HRESULT hr = g_orig_create_sc_hwnd(factory, pDevice, hWnd, pDesc, pFs, pOut, ppSwapChain);
    if (SUCCEEDED(hr) && ppSwapChain && *ppSwapChain && pDesc) {
        OnSwapChainCreated(*ppSwapChain, pDevice, pDesc->BufferCount, pDesc->Width, pDesc->Height, pDesc->Format);
    }
    return hr;
}

HRESULT STDMETHODCALLTYPE HookedCreateSwapChainForComposition(
    IDXGIFactory2* factory, IUnknown* pDevice, const DXGI_SWAP_CHAIN_DESC1* pDesc,
    IDXGIOutput* pOut, IDXGISwapChain1** ppSwapChain) {
    const HRESULT hr = g_orig_create_sc_comp(factory, pDevice, pDesc, pOut, ppSwapChain);
    if (SUCCEEDED(hr) && ppSwapChain && *ppSwapChain && pDesc) {
        OnSwapChainCreated(*ppSwapChain, pDevice, pDesc->BufferCount, pDesc->Width, pDesc->Height, pDesc->Format);
    }
    return hr;
}

}  // namespace

void InitUiSbs(LogFn log_fn, bool enabled, bool ui_16_9_shift) {
    g_log = log_fn;
    g_enabled.store(enabled, std::memory_order_release);
    g_ui_16_9_shift.store(ui_16_9_shift, std::memory_order_release);
}

void SetUiShiftMode(bool ui_16_9_shift) {
    g_ui_16_9_shift.store(ui_16_9_shift, std::memory_order_release);
}

void SetStereoActive(bool active) {
    g_stereo_active.store(active, std::memory_order_release);
}

void OnFactoryCreated(void* factory) {
    if (!factory) return;
    IDXGIFactory* f1 = nullptr;
    if (SUCCEEDED(static_cast<IUnknown*>(factory)->QueryInterface(__uuidof(IDXGIFactory),
                                                                   reinterpret_cast<void**>(&f1))) && f1) {
        HookVtableSlot(f1, kIdxgiFactoryCreateSwapChain, &HookedCreateSwapChain, &g_orig_create_sc_legacy);
        f1->Release();
    }
    IDXGIFactory2* f2 = nullptr;
    if (SUCCEEDED(static_cast<IUnknown*>(factory)->QueryInterface(__uuidof(IDXGIFactory2),
                                                                   reinterpret_cast<void**>(&f2))) && f2) {
        HookVtableSlot(f2, kIdxgiFactory2CreateSwapChainForHwnd, &HookedCreateSwapChainForHwnd,
                       &g_orig_create_sc_hwnd);
        HookVtableSlot(f2, kIdxgiFactory2CreateSwapChainForComposition, &HookedCreateSwapChainForComposition,
                       &g_orig_create_sc_comp);
        f2->Release();
    }
}

void GetSwapchainSize(std::uint32_t* out_width, std::uint32_t* out_height) {
    if (out_width) *out_width = g_width.load(std::memory_order_acquire);
    if (out_height) *out_height = g_height.load(std::memory_order_acquire);
}

std::uint64_t GetRealPresentCount() {
    return g_real_presents.load(std::memory_order_acquire);
}

bool IsFullSbsSwapchainActive() {
    return math::IsFullSbsSwapchain(g_width.load(std::memory_order_acquire),
                                    g_height.load(std::memory_order_acquire));
}

}  // namespace mafia
