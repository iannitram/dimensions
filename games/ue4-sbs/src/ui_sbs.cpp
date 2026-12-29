// SPDX-License-Identifier: GPL-3.0-only
// Flat to 3D — Unified D3D11 + D3D12 backbuffer Slate/UMG UI dual-viewport pass (`route: ue4-sbs`).
//
// Hooks DXGI factory & swapchain (`Present`, `ResizeBuffers`) plus:
// - D3D12: `ID3D12Device::CreateRenderTargetView` and `ID3D12GraphicsCommandList::{Reset,
//   OMSetRenderTargets, RSSetViewports, RSSetScissorRects, DrawInstanced, DrawIndexedInstanced}`.
// - D3D11: `ID3D11Device::CreateRenderTargetView` and `ID3D11DeviceContext::{DrawIndexed, Draw,
//   OMSetRenderTargets, RSSetViewports, RSSetScissorRects}`.
// Full-width `3840x1080` backbuffer UI draws are replayed into Left `[0..1920]` and Right
// `[1920..3840]` at `16:9` per eye (`0 px` HUD disparity).

#include "ui_sbs.hpp"

#include "ue4sbs/runtime.hpp"
#include "ue4sbs/stereo_math.hpp"

#include <d3d11.h>
#include <d3d12.h>
#include <dxgi1_4.h>
#include <windows.h>

#include <algorithm>
#include <atomic>
#include <cmath>
#include <cstddef>
#include <cstdint>
#include <unordered_map>
#include <vector>

namespace ue4sbs {
namespace {

constexpr std::size_t kIdxgiFactoryCreateSwapChain = 10;
constexpr std::size_t kIdxgiFactory2CreateSwapChainForHwnd = 15;
constexpr std::size_t kIdxgiFactory2CreateSwapChainForComposition = 24;
constexpr std::size_t kIdxgiSwapChainPresent = 8;
constexpr std::size_t kIdxgiSwapChainResizeBuffers = 13;

// D3D12 vtable indices
constexpr std::size_t kId3d12DeviceCreateRenderTargetView = 20;
constexpr std::size_t kId3d12CmdListReset = 10;
constexpr std::size_t kId3d12CmdListDrawInstanced = 12;
constexpr std::size_t kId3d12CmdListDrawIndexedInstanced = 13;
constexpr std::size_t kId3d12CmdListRSSetViewports = 21;
constexpr std::size_t kId3d12CmdListRSSetScissorRects = 22;
constexpr std::size_t kId3d12CmdListOMSetRenderTargets = 46;

// D3D11 vtable indices
constexpr std::size_t kId3d11DeviceCreateRenderTargetView = 9;
constexpr std::size_t kId3d11CtxDrawIndexed = 12;
constexpr std::size_t kId3d11CtxDraw = 13;
constexpr std::size_t kId3d11CtxOMSetRenderTargets = 33;
constexpr std::size_t kId3d11CtxRSSetViewports = 44;
constexpr std::size_t kId3d11CtxRSSetScissorRects = 45;

constexpr std::size_t kCmdCapacity = 4096;
constexpr std::size_t kRtvCapacity = 4096;
constexpr std::size_t kMaxBackbuffers = 32;

LogFn g_log = nullptr;
std::atomic<bool> g_enabled{true};
std::atomic<bool> g_stereo_active{false};
std::atomic<bool> g_ui_16_9_shift{false};
std::atomic<int> g_rhi_kind{0};  // 0=unknown, 11=D3D11, 12=D3D12

std::atomic<UINT> g_width{0};
std::atomic<UINT> g_height{0};
std::atomic<DXGI_FORMAT> g_sc_format{DXGI_FORMAT_UNKNOWN};
std::atomic<std::uint64_t> g_real_presents{0};
std::atomic<std::uint64_t> g_test_presents{0};
std::atomic<std::uint64_t> g_ui_draws{0};
std::atomic<std::uint64_t> g_ui_draws_window{0};
std::atomic<bool> g_logged_summary{false};

std::atomic<std::int64_t> g_qpc_freq{0};
std::atomic<std::int64_t> g_fps_window_start{0};
std::atomic<std::uint64_t> g_fps_window_frames{0};
std::atomic<UINT> g_scene_vp_w{0};
std::atomic<UINT> g_scene_vp_h{0};

SRWLOCK g_bb_lock = SRWLOCK_INIT;
std::unordered_map<IDXGISwapChain*, std::vector<IUnknown*>> g_sc_backbuffers;
std::atomic<IUnknown*> g_bb_snapshot[kMaxBackbuffers]{};
std::atomic<std::size_t> g_bb_snapshot_count{0};

struct RtvEntry {
    std::atomic<std::uintptr_t> ptr{0};
    std::atomic<std::uint32_t> gen{0};
    std::atomic<bool> is_backbuffer{false};
};
RtvEntry g_rtv_table[kRtvCapacity];
std::atomic<std::uint32_t> g_rtv_gen{1};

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

// D3D11 immediate-context state (single-threaded immediate context).
struct D3D11State {
    bool is_backbuffer_rtv = false;
    bool is_full_vp = false;
    bool has_scissor = false;
    D3D11_VIEWPORT vp{};
    D3D11_RECT scissor{};
};
thread_local D3D11State g_d3d11_state{};

using CreateSwapChainFn = HRESULT(STDMETHODCALLTYPE*)(
    IDXGIFactory*, IUnknown*, DXGI_SWAP_CHAIN_DESC*, IDXGISwapChain**);
using CreateSwapChainForHwndFn = HRESULT(STDMETHODCALLTYPE*)(
    IDXGIFactory2*, IUnknown*, HWND, const DXGI_SWAP_CHAIN_DESC1*,
    const DXGI_SWAP_CHAIN_FULLSCREEN_DESC*, IDXGIOutput*, IDXGISwapChain1**);
using CreateSwapChainForCompFn = HRESULT(STDMETHODCALLTYPE*)(
    IDXGIFactory2*, IUnknown*, const DXGI_SWAP_CHAIN_DESC1*, IDXGIOutput*, IDXGISwapChain1**);
using PresentFn = HRESULT(STDMETHODCALLTYPE*)(IDXGISwapChain*, UINT, UINT);
using ResizeBuffersFn = HRESULT(STDMETHODCALLTYPE*)(
    IDXGISwapChain*, UINT, UINT, UINT, DXGI_FORMAT, UINT);

// D3D12 fn types
using CreateRtv12Fn = void(STDMETHODCALLTYPE*)(
    ID3D12Device*, ID3D12Resource*, const D3D12_RENDER_TARGET_VIEW_DESC*, D3D12_CPU_DESCRIPTOR_HANDLE);
using CmdReset12Fn = HRESULT(STDMETHODCALLTYPE*)(
    ID3D12GraphicsCommandList*, ID3D12CommandAllocator*, ID3D12PipelineState*);
using CmdDraw12Fn = void(STDMETHODCALLTYPE*)(
    ID3D12GraphicsCommandList*, UINT, UINT, UINT, UINT);
using CmdDrawIdx12Fn = void(STDMETHODCALLTYPE*)(
    ID3D12GraphicsCommandList*, UINT, UINT, UINT, INT, UINT);
using CmdSetVps12Fn = void(STDMETHODCALLTYPE*)(
    ID3D12GraphicsCommandList*, UINT, const D3D12_VIEWPORT*);
using CmdSetScs12Fn = void(STDMETHODCALLTYPE*)(
    ID3D12GraphicsCommandList*, UINT, const D3D12_RECT*);
using CmdOMSetRts12Fn = void(STDMETHODCALLTYPE*)(
    ID3D12GraphicsCommandList*, UINT, const D3D12_CPU_DESCRIPTOR_HANDLE*, BOOL,
    const D3D12_CPU_DESCRIPTOR_HANDLE*);

// D3D11 fn types
using CreateRtv11Fn = HRESULT(STDMETHODCALLTYPE*)(
    ID3D11Device*, ID3D11Resource*, const D3D11_RENDER_TARGET_VIEW_DESC*, ID3D11RenderTargetView**);
using CtxDrawIdx11Fn = void(STDMETHODCALLTYPE*)(ID3D11DeviceContext*, UINT, UINT, INT);
using CtxDraw11Fn = void(STDMETHODCALLTYPE*)(ID3D11DeviceContext*, UINT, UINT);
using CtxOMSetRts11Fn = void(STDMETHODCALLTYPE*)(
    ID3D11DeviceContext*, UINT, ID3D11RenderTargetView* const*, ID3D11DepthStencilView*);
using CtxSetVps11Fn = void(STDMETHODCALLTYPE*)(ID3D11DeviceContext*, UINT, const D3D11_VIEWPORT*);
using CtxSetScs11Fn = void(STDMETHODCALLTYPE*)(ID3D11DeviceContext*, UINT, const D3D11_RECT*);

CreateSwapChainFn g_orig_create_sc_legacy = nullptr;
CreateSwapChainForHwndFn g_orig_create_sc_hwnd = nullptr;
CreateSwapChainForCompFn g_orig_create_sc_comp = nullptr;
PresentFn g_orig_present = nullptr;
ResizeBuffersFn g_orig_resize = nullptr;

CreateRtv12Fn g_orig_create_rtv12 = nullptr;
CmdReset12Fn g_orig_reset12 = nullptr;
CmdDraw12Fn g_orig_draw12 = nullptr;
CmdDrawIdx12Fn g_orig_draw_idx12 = nullptr;
CmdSetVps12Fn g_orig_set_vps12 = nullptr;
CmdSetScs12Fn g_orig_set_scs12 = nullptr;
CmdOMSetRts12Fn g_orig_om_set_rts12 = nullptr;

CreateRtv11Fn g_orig_create_rtv11 = nullptr;
CtxDrawIdx11Fn g_orig_draw_idx11 = nullptr;
CtxDraw11Fn g_orig_draw11 = nullptr;
CtxOMSetRts11Fn g_orig_om_set_rts11 = nullptr;
CtxSetVps11Fn g_orig_set_vps11 = nullptr;
CtxSetScs11Fn g_orig_set_scs11 = nullptr;

std::size_t HashPtr(std::uintptr_t v) noexcept {
    v ^= v >> 33;
    v *= 0xff51afd7ed558ccdULL;
    v ^= v >> 33;
    v *= 0xc4ceb9fe1a85ec53ULL;
    v ^= v >> 33;
    return static_cast<std::size_t>(v);
}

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
            if (entry.key.compare_exchange_strong(expected, cl, std::memory_order_acq_rel,
                                                  std::memory_order_acquire)) {
                entry.state = CmdState{};
                return &entry.state;
            }
            if (expected == cl) return &entry.state;
        }
    }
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

bool IsBackbufferResourceByIdentity(IUnknown* res) noexcept {
    if (!res) return false;
    IUnknown* unk = CanonicalUnknown(res);
    const std::size_t count = g_bb_snapshot_count.load(std::memory_order_acquire);
    for (std::size_t i = 0; i < count; ++i) {
        IUnknown* bb = g_bb_snapshot[i].load(std::memory_order_relaxed);
        if (bb == unk || bb == res) return true;
    }
    return false;
}

bool IsStrictSwapchainBackbufferDesc12(ID3D12Resource* res) noexcept {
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
    if (next_gen == 0) {
        for (auto& e : g_rtv_table) {
            e.ptr.store(0, std::memory_order_relaxed);
            e.gen.store(0, std::memory_order_relaxed);
            e.is_backbuffer.store(false, std::memory_order_relaxed);
        }
        g_rtv_gen.store(1, std::memory_order_release);
    }
}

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

void RecordSwapChainBuffers(IDXGISwapChain* sc, UINT count, UINT w, UINT h, DXGI_FORMAT fmt,
                            bool clear_rtvs) {
    if (!sc) return;
    g_width.store(w, std::memory_order_release);
    g_height.store(h, std::memory_order_release);
    if (fmt != DXGI_FORMAT_UNKNOWN) g_sc_format.store(fmt, std::memory_order_release);
    std::vector<IUnknown*> found;
    found.reserve(count ? count : 2);
    const UINT max_bufs = count > 0 ? count : 1;
    for (UINT i = 0; i < max_bufs; ++i) {
        ID3D12Resource* res12 = nullptr;
        if (SUCCEEDED(sc->GetBuffer(i, __uuidof(ID3D12Resource), reinterpret_cast<void**>(&res12))) &&
            res12) {
            found.push_back(CanonicalUnknown(res12));
            res12->Release();
            continue;
        }
        ID3D11Texture2D* res11 = nullptr;
        if (i == 0 &&
            SUCCEEDED(sc->GetBuffer(0, __uuidof(ID3D11Texture2D), reinterpret_cast<void**>(&res11))) &&
            res11) {
            found.push_back(CanonicalUnknown(res11));
            res11->Release();
            break;
        }
    }
    AcquireSRWLockExclusive(&g_bb_lock);
    g_sc_backbuffers[sc] = std::move(found);
    RebuildBackbufferSnapshotLocked();
    if (clear_rtvs) ClearRtvTable();
    const std::size_t bb_total = g_bb_snapshot_count.load(std::memory_order_relaxed);
    ReleaseSRWLockExclusive(&g_bb_lock);
    if (g_log) {
        g_log("ui_sbs: swapchain %p %ux%u fmt=%u (rhi=%d bb_total=%zu full_sbs=%d)", sc, w, h,
              static_cast<unsigned>(fmt), g_rhi_kind.load(), bb_total,
              math::IsFullSbsSwapchain(w, h) ? 1 : 0);
    }
}

// ---- D3D12 UI SBS hooks ----------------------------------------------------------------------

void STDMETHODCALLTYPE HookedCreateRtv12(ID3D12Device* dev, ID3D12Resource* res,
                                         const D3D12_RENDER_TARGET_VIEW_DESC* desc,
                                         D3D12_CPU_DESCRIPTOR_HANDLE dest) {
    g_orig_create_rtv12(dev, res, desc, dest);
    const bool is_bb =
        IsBackbufferResourceByIdentity(res) || IsStrictSwapchainBackbufferDesc12(res);
    RecordRtvClassification(dest.ptr, is_bb);
}

HRESULT STDMETHODCALLTYPE HookedCmdReset12(ID3D12GraphicsCommandList* cl,
                                           ID3D12CommandAllocator* alloc,
                                           ID3D12PipelineState* pso) {
    if (CmdState* st = FindOrInsertCmdState(cl, true)) {
        *st = CmdState{};
    }
    return g_orig_reset12(cl, alloc, pso);
}

void STDMETHODCALLTYPE HookedOMSetRts12(ID3D12GraphicsCommandList* cl, UINT num_rtvs,
                                        const D3D12_CPU_DESCRIPTOR_HANDLE* rtvs, BOOL single_handle,
                                        const D3D12_CPU_DESCRIPTOR_HANDLE* dsv) {
    bool is_bb = false;
    if (num_rtvs == 1 && rtvs != nullptr) {
        is_bb = IsBackbufferRtv(rtvs[0].ptr);
    }
    if (CmdState* st = FindOrInsertCmdState(cl, true)) {
        st->is_backbuffer_rtv = is_bb;
    }
    g_orig_om_set_rts12(cl, num_rtvs, rtvs, single_handle, dsv);
}

void STDMETHODCALLTYPE HookedSetVps12(ID3D12GraphicsCommandList* cl, UINT num,
                                      const D3D12_VIEWPORT* vps) {
    const UINT w = g_width.load(std::memory_order_acquire);
    const UINT h = g_height.load(std::memory_order_acquire);
    bool full = false;
    D3D12_VIEWPORT first{};
    if (num == 1 && vps != nullptr) {
        first = vps[0];
        full = (math::IsFullSbsSwapchain(w, h) &&
                std::fabs(first.Width - static_cast<float>(w)) < 2.0f &&
                std::fabs(first.Height - static_cast<float>(h)) < 2.0f &&
                std::fabs(first.TopLeftX) < 1.0f && std::fabs(first.TopLeftY) < 1.0f);
        if (!full && first.Width >= 800.0f && first.Height >= 400.0f &&
            static_cast<UINT>(first.Width) < w) {
            g_scene_vp_w.store(static_cast<UINT>(first.Width), std::memory_order_relaxed);
            g_scene_vp_h.store(static_cast<UINT>(first.Height), std::memory_order_relaxed);
        }
    }
    if (CmdState* st = FindOrInsertCmdState(cl, true)) {
        st->is_full_vp = full;
        if (num == 1 && vps != nullptr) st->vp = first;
    }
    g_orig_set_vps12(cl, num, vps);
}

void STDMETHODCALLTYPE HookedSetScs12(ID3D12GraphicsCommandList* cl, UINT num,
                                      const D3D12_RECT* rects) {
    if (CmdState* st = FindOrInsertCmdState(cl, true)) {
        st->has_scissor = (num >= 1 && rects != nullptr);
        if (st->has_scissor) st->scissor = rects[0];
    }
    g_orig_set_scs12(cl, num, rects);
}

void MakeEyeHalves12(const CmdState& st, UINT w, UINT h, bool shift_16_9, D3D12_VIEWPORT* vp_l,
                     D3D12_VIEWPORT* vp_r, D3D12_RECT* sc_l, D3D12_RECT* sc_r) noexcept {
    const LONG hw = static_cast<LONG>(w / 2);
    const LONG lw = static_cast<LONG>(w);
    const LONG lh = static_cast<LONG>(h);
    const float half_w = static_cast<float>(hw);
    if (shift_16_9) {
        const LONG qw = static_cast<LONG>(w / 4);
        const float fqw = static_cast<float>(qw);
        const float fw = static_cast<float>(w);
        *vp_l = {-fqw, 0.0f, fw, static_cast<float>(h), st.vp.MinDepth, st.vp.MaxDepth};
        *vp_r = {fqw, 0.0f, fw, static_cast<float>(h), st.vp.MinDepth, st.vp.MaxDepth};
        if (st.has_scissor) {
            *sc_l = {std::clamp(st.scissor.left - qw, 0L, hw), st.scissor.top,
                     std::clamp(st.scissor.right - qw, 0L, hw), st.scissor.bottom};
            *sc_r = {std::clamp(st.scissor.left + qw, hw, lw), st.scissor.top,
                     std::clamp(st.scissor.right + qw, hw, lw), st.scissor.bottom};
        } else {
            *sc_l = {0, 0, hw, lh};
            *sc_r = {hw, 0, lw, lh};
        }
        return;
    }
    *vp_l = {0.0f, 0.0f, half_w, static_cast<float>(h), st.vp.MinDepth, st.vp.MaxDepth};
    *vp_r = {half_w, 0.0f, half_w, static_cast<float>(h), st.vp.MinDepth, st.vp.MaxDepth};
    if (st.has_scissor) {
        *sc_l = {st.scissor.left / 2, st.scissor.top, st.scissor.right / 2, st.scissor.bottom};
        *sc_r = {hw + st.scissor.left / 2, st.scissor.top, hw + st.scissor.right / 2,
                 st.scissor.bottom};
    } else {
        *sc_l = {0, 0, hw, lh};
        *sc_r = {hw, 0, lw, lh};
    }
}

void STDMETHODCALLTYPE HookedDraw12(ID3D12GraphicsCommandList* cl, UINT vtx, UINT inst,
                                    UINT start_vtx, UINT start_inst) {
    if (g_enabled.load(std::memory_order_relaxed) &&
        g_stereo_active.load(std::memory_order_acquire)) {
        const UINT w = g_width.load(std::memory_order_acquire);
        const UINT h = g_height.load(std::memory_order_acquire);
        const CmdState* st = FindOrInsertCmdState(cl, false);
        if (st && st->is_full_vp && st->is_backbuffer_rtv && math::IsFullSbsSwapchain(w, h)) {
            const bool shift = g_ui_16_9_shift.load(std::memory_order_relaxed);
            D3D12_VIEWPORT vp_l, vp_r;
            D3D12_RECT sc_l, sc_r;
            MakeEyeHalves12(*st, w, h, shift, &vp_l, &vp_r, &sc_l, &sc_r);
            if (sc_l.right > sc_l.left && sc_l.bottom > sc_l.top) {
                g_orig_set_vps12(cl, 1, &vp_l);
                g_orig_set_scs12(cl, 1, &sc_l);
                g_orig_draw12(cl, vtx, inst, start_vtx, start_inst);
            }
            if (sc_r.right > sc_r.left && sc_r.bottom > sc_r.top) {
                g_orig_set_vps12(cl, 1, &vp_r);
                g_orig_set_scs12(cl, 1, &sc_r);
                g_orig_draw12(cl, vtx, inst, start_vtx, start_inst);
            }
            g_orig_set_vps12(cl, 1, &st->vp);
            const D3D12_RECT full_sc{0, 0, static_cast<LONG>(w), static_cast<LONG>(h)};
            g_orig_set_scs12(cl, 1, st->has_scissor ? &st->scissor : &full_sc);
            g_ui_draws.fetch_add(1, std::memory_order_relaxed);
            g_ui_draws_window.fetch_add(1, std::memory_order_relaxed);
            return;
        }
    }
    g_orig_draw12(cl, vtx, inst, start_vtx, start_inst);
}

void STDMETHODCALLTYPE HookedDrawIdx12(ID3D12GraphicsCommandList* cl, UINT idx, UINT inst,
                                       UINT start_idx, INT base_vtx, UINT start_inst) {
    if (g_enabled.load(std::memory_order_relaxed) &&
        g_stereo_active.load(std::memory_order_acquire)) {
        const UINT w = g_width.load(std::memory_order_acquire);
        const UINT h = g_height.load(std::memory_order_acquire);
        const CmdState* st = FindOrInsertCmdState(cl, false);
        if (st && st->is_full_vp && st->is_backbuffer_rtv && math::IsFullSbsSwapchain(w, h)) {
            const bool shift = g_ui_16_9_shift.load(std::memory_order_relaxed);
            D3D12_VIEWPORT vp_l, vp_r;
            D3D12_RECT sc_l, sc_r;
            MakeEyeHalves12(*st, w, h, shift, &vp_l, &vp_r, &sc_l, &sc_r);
            if (sc_l.right > sc_l.left && sc_l.bottom > sc_l.top) {
                g_orig_set_vps12(cl, 1, &vp_l);
                g_orig_set_scs12(cl, 1, &sc_l);
                g_orig_draw_idx12(cl, idx, inst, start_idx, base_vtx, start_inst);
            }
            if (sc_r.right > sc_r.left && sc_r.bottom > sc_r.top) {
                g_orig_set_vps12(cl, 1, &vp_r);
                g_orig_set_scs12(cl, 1, &sc_r);
                g_orig_draw_idx12(cl, idx, inst, start_idx, base_vtx, start_inst);
            }
            g_orig_set_vps12(cl, 1, &st->vp);
            const D3D12_RECT full_sc{0, 0, static_cast<LONG>(w), static_cast<LONG>(h)};
            g_orig_set_scs12(cl, 1, st->has_scissor ? &st->scissor : &full_sc);
            g_ui_draws.fetch_add(1, std::memory_order_relaxed);
            g_ui_draws_window.fetch_add(1, std::memory_order_relaxed);
            return;
        }
    }
    g_orig_draw_idx12(cl, idx, inst, start_idx, base_vtx, start_inst);
}

// ---- D3D11 UI SBS hooks ----------------------------------------------------------------------

bool IsStrictSwapchainBackbufferDesc11(ID3D11Resource* res) noexcept {
    if (!res) return false;
    const UINT w = g_width.load(std::memory_order_acquire);
    const UINT h = g_height.load(std::memory_order_acquire);
    if (!math::IsFullSbsSwapchain(w, h)) return false;
    ID3D11Texture2D* tex = nullptr;
    if (FAILED(res->QueryInterface(__uuidof(ID3D11Texture2D), reinterpret_cast<void**>(&tex))) ||
        !tex) {
        return false;
    }
    D3D11_TEXTURE2D_DESC d{};
    tex->GetDesc(&d);
    tex->Release();
    if (d.Width != w || d.Height != h || d.MipLevels != 1 || d.ArraySize != 1 ||
        d.SampleDesc.Count != 1 || (d.BindFlags & D3D11_BIND_RENDER_TARGET) == 0) {
        return false;
    }
    const DXGI_FORMAT sc_fmt = g_sc_format.load(std::memory_order_acquire);
    if (sc_fmt != DXGI_FORMAT_UNKNOWN && d.Format == sc_fmt) return true;
    return d.Format == DXGI_FORMAT_R8G8B8A8_UNORM ||
           d.Format == DXGI_FORMAT_R8G8B8A8_UNORM_SRGB ||
           d.Format == DXGI_FORMAT_B8G8R8A8_UNORM ||
           d.Format == DXGI_FORMAT_B8G8R8A8_UNORM_SRGB ||
           d.Format == DXGI_FORMAT_R10G10B10A2_UNORM;
}

HRESULT STDMETHODCALLTYPE HookedCreateRtv11(ID3D11Device* dev, ID3D11Resource* res,
                                            const D3D11_RENDER_TARGET_VIEW_DESC* desc,
                                            ID3D11RenderTargetView** out_rtv) {
    const HRESULT hr = g_orig_create_rtv11(dev, res, desc, out_rtv);
    if (SUCCEEDED(hr) && out_rtv && *out_rtv) {
        const bool is_bb =
            IsBackbufferResourceByIdentity(res) || IsStrictSwapchainBackbufferDesc11(res);
        RecordRtvClassification(reinterpret_cast<std::uintptr_t>(*out_rtv), is_bb);
    }
    return hr;
}

void STDMETHODCALLTYPE HookedOMSetRts11(ID3D11DeviceContext* ctx, UINT num_views,
                                        ID3D11RenderTargetView* const* rtvs,
                                        ID3D11DepthStencilView* dsv) {
    bool is_bb = false;
    if (num_views == 1 && rtvs != nullptr && rtvs[0] != nullptr) {
        is_bb = IsBackbufferRtv(reinterpret_cast<std::uintptr_t>(rtvs[0]));
        if (!is_bb) {
            ID3D11Resource* res = nullptr;
            rtvs[0]->GetResource(&res);
            if (res) {
                is_bb = IsBackbufferResourceByIdentity(res);
                res->Release();
                if (is_bb) {
                    RecordRtvClassification(reinterpret_cast<std::uintptr_t>(rtvs[0]), true);
                }
            }
        }
    }
    g_d3d11_state.is_backbuffer_rtv = is_bb;
    g_orig_om_set_rts11(ctx, num_views, rtvs, dsv);
}

void STDMETHODCALLTYPE HookedSetVps11(ID3D11DeviceContext* ctx, UINT num,
                                      const D3D11_VIEWPORT* vps) {
    const UINT w = g_width.load(std::memory_order_acquire);
    const UINT h = g_height.load(std::memory_order_acquire);
    bool full = false;
    if (num == 1 && vps != nullptr) {
        g_d3d11_state.vp = vps[0];
        full = (math::IsFullSbsSwapchain(w, h) &&
                std::fabs(vps[0].Width - static_cast<float>(w)) < 2.0f &&
                std::fabs(vps[0].Height - static_cast<float>(h)) < 2.0f &&
                std::fabs(vps[0].TopLeftX) < 1.0f && std::fabs(vps[0].TopLeftY) < 1.0f);
        if (!full && vps[0].Width >= 800.0f && vps[0].Height >= 400.0f &&
            static_cast<UINT>(vps[0].Width) < w) {
            g_scene_vp_w.store(static_cast<UINT>(vps[0].Width), std::memory_order_relaxed);
            g_scene_vp_h.store(static_cast<UINT>(vps[0].Height), std::memory_order_relaxed);
        }
    }
    g_d3d11_state.is_full_vp = full;
    g_orig_set_vps11(ctx, num, vps);
}

void STDMETHODCALLTYPE HookedSetScs11(ID3D11DeviceContext* ctx, UINT num,
                                      const D3D11_RECT* rects) {
    g_d3d11_state.has_scissor = (num >= 1 && rects != nullptr);
    if (g_d3d11_state.has_scissor) g_d3d11_state.scissor = rects[0];
    g_orig_set_scs11(ctx, num, rects);
}

ID3D11RasterizerState* EnsureScissorEnabledRs11(ID3D11DeviceContext* ctx,
                                                ID3D11RasterizerState** out_orig_rs,
                                                bool* out_swapped) {
    *out_orig_rs = nullptr;
    *out_swapped = false;
    static thread_local std::unordered_map<ID3D11RasterizerState*, ID3D11RasterizerState*> s_cache;
    static thread_local ID3D11RasterizerState* s_default_scissor_rs = nullptr;

    ID3D11RasterizerState* cur = nullptr;
    ctx->RSGetState(&cur);
    *out_orig_rs = cur;

    if (cur != nullptr) {
        D3D11_RASTERIZER_DESC d{};
        cur->GetDesc(&d);
        if (d.ScissorEnable) return cur;
        auto it = s_cache.find(cur);
        if (it != s_cache.end()) {
            ctx->RSSetState(it->second);
            *out_swapped = true;
            return it->second;
        }
        d.ScissorEnable = TRUE;
        ID3D11Device* dev = nullptr;
        ctx->GetDevice(&dev);
        ID3D11RasterizerState* created = nullptr;
        if (dev) {
            dev->CreateRasterizerState(&d, &created);
            dev->Release();
        }
        if (created) {
            s_cache[cur] = created;
            ctx->RSSetState(created);
            *out_swapped = true;
            return created;
        }
        return cur;
    }

    if (!s_default_scissor_rs) {
        D3D11_RASTERIZER_DESC d{};
        d.FillMode = D3D11_FILL_SOLID;
        d.CullMode = D3D11_CULL_BACK;
        d.FrontCounterClockwise = FALSE;
        d.DepthClipEnable = TRUE;
        d.ScissorEnable = TRUE;
        ID3D11Device* dev = nullptr;
        ctx->GetDevice(&dev);
        if (dev) {
            dev->CreateRasterizerState(&d, &s_default_scissor_rs);
            dev->Release();
        }
    }
    if (s_default_scissor_rs) {
        ctx->RSSetState(s_default_scissor_rs);
        *out_swapped = true;
    }
    return s_default_scissor_rs;
}

void MakeEyeHalves11(const D3D11State& st, UINT w, UINT h, bool shift_16_9, D3D11_VIEWPORT* vp_l,
                     D3D11_VIEWPORT* vp_r, D3D11_RECT* sc_l, D3D11_RECT* sc_r) noexcept {
    const LONG hw = static_cast<LONG>(w / 2);
    const LONG lw = static_cast<LONG>(w);
    const LONG lh = static_cast<LONG>(h);
    const float half_w = static_cast<float>(hw);
    if (shift_16_9) {
        const LONG qw = static_cast<LONG>(w / 4);
        const float fqw = static_cast<float>(qw);
        const float fw = static_cast<float>(w);
        *vp_l = {-fqw, 0.0f, fw, static_cast<float>(h), st.vp.MinDepth, st.vp.MaxDepth};
        *vp_r = {fqw, 0.0f, fw, static_cast<float>(h), st.vp.MinDepth, st.vp.MaxDepth};
        if (st.has_scissor) {
            *sc_l = {std::clamp(st.scissor.left - qw, 0L, hw), st.scissor.top,
                     std::clamp(st.scissor.right - qw, 0L, hw), st.scissor.bottom};
            *sc_r = {std::clamp(st.scissor.left + qw, hw, lw), st.scissor.top,
                     std::clamp(st.scissor.right + qw, hw, lw), st.scissor.bottom};
        } else {
            *sc_l = {0, 0, hw, lh};
            *sc_r = {hw, 0, lw, lh};
        }
        return;
    }
    *vp_l = {0.0f, 0.0f, half_w, static_cast<float>(h), st.vp.MinDepth, st.vp.MaxDepth};
    *vp_r = {half_w, 0.0f, half_w, static_cast<float>(h), st.vp.MinDepth, st.vp.MaxDepth};
    if (st.has_scissor) {
        *sc_l = {st.scissor.left / 2, st.scissor.top, st.scissor.right / 2, st.scissor.bottom};
        *sc_r = {hw + st.scissor.left / 2, st.scissor.top, hw + st.scissor.right / 2,
                 st.scissor.bottom};
    } else {
        *sc_l = {0, 0, hw, lh};
        *sc_r = {hw, 0, lw, lh};
    }
}

void STDMETHODCALLTYPE HookedDrawIdx11(ID3D11DeviceContext* ctx, UINT idx_count, UINT start_idx,
                                       INT base_vtx) {
    if (g_enabled.load(std::memory_order_relaxed) &&
        g_stereo_active.load(std::memory_order_acquire) && g_d3d11_state.is_backbuffer_rtv &&
        g_d3d11_state.is_full_vp) {
        const UINT w = g_width.load(std::memory_order_acquire);
        const UINT h = g_height.load(std::memory_order_acquire);
        if (math::IsFullSbsSwapchain(w, h)) {
            const bool shift = g_ui_16_9_shift.load(std::memory_order_relaxed);
            const D3D11State st = g_d3d11_state;
            D3D11_VIEWPORT vp_l, vp_r;
            D3D11_RECT sc_l, sc_r;
            MakeEyeHalves11(st, w, h, shift, &vp_l, &vp_r, &sc_l, &sc_r);
            ID3D11RasterizerState* orig_rs = nullptr;
            bool swapped_rs = false;
            if (shift) EnsureScissorEnabledRs11(ctx, &orig_rs, &swapped_rs);
            const bool set_sc = shift || st.has_scissor;
            if (sc_l.right > sc_l.left && sc_l.bottom > sc_l.top) {
                g_orig_set_vps11(ctx, 1, &vp_l);
                if (set_sc) g_orig_set_scs11(ctx, 1, &sc_l);
                g_orig_draw_idx11(ctx, idx_count, start_idx, base_vtx);
            }
            if (sc_r.right > sc_r.left && sc_r.bottom > sc_r.top) {
                g_orig_set_vps11(ctx, 1, &vp_r);
                if (set_sc) g_orig_set_scs11(ctx, 1, &sc_r);
                g_orig_draw_idx11(ctx, idx_count, start_idx, base_vtx);
            }
            g_orig_set_vps11(ctx, 1, &st.vp);
            if (st.has_scissor) {
                g_orig_set_scs11(ctx, 1, &st.scissor);
            } else if (shift) {
                const D3D11_RECT full_sc{0, 0, static_cast<LONG>(w), static_cast<LONG>(h)};
                g_orig_set_scs11(ctx, 1, &full_sc);
            }
            if (swapped_rs) ctx->RSSetState(orig_rs);
            if (orig_rs) orig_rs->Release();
            g_ui_draws.fetch_add(1, std::memory_order_relaxed);
            g_ui_draws_window.fetch_add(1, std::memory_order_relaxed);
            return;
        }
    }
    g_orig_draw_idx11(ctx, idx_count, start_idx, base_vtx);
}

void STDMETHODCALLTYPE HookedDraw11(ID3D11DeviceContext* ctx, UINT vtx_count, UINT start_vtx) {
    if (g_enabled.load(std::memory_order_relaxed) &&
        g_stereo_active.load(std::memory_order_acquire) && g_d3d11_state.is_backbuffer_rtv &&
        g_d3d11_state.is_full_vp) {
        const UINT w = g_width.load(std::memory_order_acquire);
        const UINT h = g_height.load(std::memory_order_acquire);
        if (math::IsFullSbsSwapchain(w, h)) {
            const bool shift = g_ui_16_9_shift.load(std::memory_order_relaxed);
            const D3D11State st = g_d3d11_state;
            D3D11_VIEWPORT vp_l, vp_r;
            D3D11_RECT sc_l, sc_r;
            MakeEyeHalves11(st, w, h, shift, &vp_l, &vp_r, &sc_l, &sc_r);
            ID3D11RasterizerState* orig_rs = nullptr;
            bool swapped_rs = false;
            if (shift) EnsureScissorEnabledRs11(ctx, &orig_rs, &swapped_rs);
            const bool set_sc = shift || st.has_scissor;
            if (sc_l.right > sc_l.left && sc_l.bottom > sc_l.top) {
                g_orig_set_vps11(ctx, 1, &vp_l);
                if (set_sc) g_orig_set_scs11(ctx, 1, &sc_l);
                g_orig_draw11(ctx, vtx_count, start_vtx);
            }
            if (sc_r.right > sc_r.left && sc_r.bottom > sc_r.top) {
                g_orig_set_vps11(ctx, 1, &vp_r);
                if (set_sc) g_orig_set_scs11(ctx, 1, &sc_r);
                g_orig_draw11(ctx, vtx_count, start_vtx);
            }
            g_orig_set_vps11(ctx, 1, &st.vp);
            if (st.has_scissor) {
                g_orig_set_scs11(ctx, 1, &st.scissor);
            } else if (shift) {
                const D3D11_RECT full_sc{0, 0, static_cast<LONG>(w), static_cast<LONG>(h)};
                g_orig_set_scs11(ctx, 1, &full_sc);
            }
            if (swapped_rs) ctx->RSSetState(orig_rs);
            if (orig_rs) orig_rs->Release();
            g_ui_draws.fetch_add(1, std::memory_order_relaxed);
            g_ui_draws_window.fetch_add(1, std::memory_order_relaxed);
            return;
        }
    }
    g_orig_draw11(ctx, vtx_count, start_vtx);
}

// ---- Swapchain Present & ResizeBuffers -------------------------------------------------------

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
    if ((flags & DXGI_PRESENT_TEST) != 0) {
        g_test_presents.fetch_add(1, std::memory_order_relaxed);
        return g_orig_present(sc, sync, flags);
    }

    TryPatchStereoDevice();

    const HRESULT hr = g_orig_present(sc, sync, flags);
    if (FAILED(hr)) return hr;

    const std::uint64_t f = g_real_presents.fetch_add(1, std::memory_order_relaxed) + 1;
    SyncWindowToLiveSbs(sc);
    const std::uint64_t ui = g_ui_draws.load(std::memory_order_relaxed);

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
        g_fps_window_start.compare_exchange_strong(win_start, now.QuadPart,
                                                   std::memory_order_relaxed);
    } else {
        const std::uint64_t wf = g_fps_window_frames.fetch_add(1, std::memory_order_relaxed) + 1;
        const double elapsed_s =
            static_cast<double>(now.QuadPart - win_start) / static_cast<double>(freq);
        if (elapsed_s >= 5.0) {
            if (g_fps_window_start.compare_exchange_strong(win_start, now.QuadPart,
                                                           std::memory_order_acq_rel)) {
                g_fps_window_frames.store(0, std::memory_order_relaxed);
                const std::uint64_t ui_w = g_ui_draws_window.exchange(0, std::memory_order_relaxed);
                if (g_log) {
                    const double fps = static_cast<double>(wf) / elapsed_s;
                    g_log("perf: real_fps=%.2f (%llu frames / %.2fs) rhi=d3d%d sc=%ux%u "
                          "scene_vp=%ux%u stereo=%d ui_draws=%llu (%.1f/f)",
                          fps, static_cast<unsigned long long>(wf), elapsed_s, g_rhi_kind.load(),
                          g_width.load(std::memory_order_relaxed),
                          g_height.load(std::memory_order_relaxed),
                          g_scene_vp_w.load(std::memory_order_relaxed),
                          g_scene_vp_h.load(std::memory_order_relaxed),
                          g_stereo_active.load(std::memory_order_relaxed) ? 1 : 0,
                          static_cast<unsigned long long>(ui_w),
                          wf > 0 ? static_cast<double>(ui_w) / static_cast<double>(wf) : 0.0);
                }
            }
        }
    }

    if (g_stereo_active.load(std::memory_order_relaxed) && ui > 0 &&
        !g_logged_summary.exchange(true) && g_log) {
        g_log("ui_sbs: frame %llu active (rhi=d3d%d %ux%u, duplicated ui_draws=%llu)",
              static_cast<unsigned long long>(f), g_rhi_kind.load(), g_width.load(),
              g_height.load(), static_cast<unsigned long long>(ui));
    }
    return hr;
}

HRESULT STDMETHODCALLTYPE HookedResizeBuffers(IDXGISwapChain* sc, UINT count, UINT w, UINT h,
                                              DXGI_FORMAT fmt, UINT flags) {
    const HRESULT hr = g_orig_resize(sc, count, w, h, fmt, flags);
    if (SUCCEEDED(hr)) {
        DXGI_SWAP_CHAIN_DESC desc{};
        if (SUCCEEDED(sc->GetDesc(&desc))) {
            RecordSwapChainBuffers(sc, desc.BufferCount, desc.BufferDesc.Width,
                                   desc.BufferDesc.Height, desc.BufferDesc.Format, true);
        }
    }
    return hr;
}

void InstallDeviceHooks(IUnknown* queue_or_dev) {
    if (!queue_or_dev) return;

    // 1. Try D3D12
    ID3D12Device* dev12 = nullptr;
    ID3D12CommandQueue* q12 = nullptr;
    if (SUCCEEDED(queue_or_dev->QueryInterface(__uuidof(ID3D12CommandQueue),
                                               reinterpret_cast<void**>(&q12))) &&
        q12) {
        q12->GetDevice(__uuidof(ID3D12Device), reinterpret_cast<void**>(&dev12));
        q12->Release();
    } else {
        queue_or_dev->QueryInterface(__uuidof(ID3D12Device), reinterpret_cast<void**>(&dev12));
    }
    if (dev12) {
        g_rhi_kind.store(12, std::memory_order_release);
        const bool ok_rtv = HookVtableSlot(dev12, kId3d12DeviceCreateRenderTargetView,
                                           &HookedCreateRtv12, &g_orig_create_rtv12);
        ID3D12CommandAllocator* alloc = nullptr;
        ID3D12GraphicsCommandList* cl = nullptr;
        bool ok_cl = false;
        if (SUCCEEDED(dev12->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT,
                                                    __uuidof(ID3D12CommandAllocator),
                                                    reinterpret_cast<void**>(&alloc))) &&
            alloc) {
            if (SUCCEEDED(dev12->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc,
                                                   nullptr, __uuidof(ID3D12GraphicsCommandList),
                                                   reinterpret_cast<void**>(&cl))) &&
                cl) {
                ok_cl =
                    HookVtableSlot(cl, kId3d12CmdListReset, &HookedCmdReset12, &g_orig_reset12) &&
                    HookVtableSlot(cl, kId3d12CmdListDrawInstanced, &HookedDraw12,
                                   &g_orig_draw12) &&
                    HookVtableSlot(cl, kId3d12CmdListDrawIndexedInstanced, &HookedDrawIdx12,
                                   &g_orig_draw_idx12) &&
                    HookVtableSlot(cl, kId3d12CmdListRSSetViewports, &HookedSetVps12,
                                   &g_orig_set_vps12) &&
                    HookVtableSlot(cl, kId3d12CmdListRSSetScissorRects, &HookedSetScs12,
                                   &g_orig_set_scs12) &&
                    HookVtableSlot(cl, kId3d12CmdListOMSetRenderTargets, &HookedOMSetRts12,
                                   &g_orig_om_set_rts12);
                cl->Release();
            }
            alloc->Release();
        }
        dev12->Release();
        if (g_log) g_log("ui_sbs: D3D12 hooks rtv=%d cmdlist=%d", ok_rtv ? 1 : 0, ok_cl ? 1 : 0);
        return;
    }

    // 2. Try D3D11
    ID3D11Device* dev11 = nullptr;
    if (SUCCEEDED(queue_or_dev->QueryInterface(__uuidof(ID3D11Device),
                                               reinterpret_cast<void**>(&dev11))) &&
        dev11) {
        g_rhi_kind.store(11, std::memory_order_release);
        const bool ok_rtv = HookVtableSlot(dev11, kId3d11DeviceCreateRenderTargetView,
                                           &HookedCreateRtv11, &g_orig_create_rtv11);
        ID3D11DeviceContext* ctx = nullptr;
        dev11->GetImmediateContext(&ctx);
        bool ok_ctx = false;
        if (ctx) {
            ok_ctx =
                HookVtableSlot(ctx, kId3d11CtxDrawIndexed, &HookedDrawIdx11, &g_orig_draw_idx11) &&
                HookVtableSlot(ctx, kId3d11CtxDraw, &HookedDraw11, &g_orig_draw11) &&
                HookVtableSlot(ctx, kId3d11CtxOMSetRenderTargets, &HookedOMSetRts11,
                               &g_orig_om_set_rts11) &&
                HookVtableSlot(ctx, kId3d11CtxRSSetViewports, &HookedSetVps11, &g_orig_set_vps11) &&
                HookVtableSlot(ctx, kId3d11CtxRSSetScissorRects, &HookedSetScs11,
                               &g_orig_set_scs11);
            ctx->Release();
        }
        dev11->Release();
        if (g_log) g_log("ui_sbs: D3D11 hooks rtv=%d imm_ctx=%d", ok_rtv ? 1 : 0, ok_ctx ? 1 : 0);
    }
}

void OnSwapChainCreated(IDXGISwapChain* sc, IUnknown* device, UINT count, UINT w, UINT h,
                        DXGI_FORMAT fmt) {
    if (!sc) return;
    InstallDeviceHooks(device);
    RecordSwapChainBuffers(sc, count, w, h, fmt, false);
    HookVtableSlot<PresentFn>(sc, kIdxgiSwapChainPresent, &HookedPresent, &g_orig_present);
    HookVtableSlot<ResizeBuffersFn>(sc, kIdxgiSwapChainResizeBuffers, &HookedResizeBuffers,
                                    &g_orig_resize);
    IDXGIFactory2* parent = nullptr;
    if (SUCCEEDED(sc->GetParent(__uuidof(IDXGIFactory2), reinterpret_cast<void**>(&parent))) &&
        parent) {
        OnFactoryCreated(parent);
        parent->Release();
    }
}

HRESULT STDMETHODCALLTYPE HookedCreateSwapChain(IDXGIFactory* factory, IUnknown* pDevice,
                                                DXGI_SWAP_CHAIN_DESC* pDesc,
                                                IDXGISwapChain** ppSwapChain) {
    const HRESULT hr = g_orig_create_sc_legacy(factory, pDevice, pDesc, ppSwapChain);
    if (SUCCEEDED(hr) && ppSwapChain && *ppSwapChain && pDesc) {
        OnSwapChainCreated(*ppSwapChain, pDevice, pDesc->BufferCount, pDesc->BufferDesc.Width,
                           pDesc->BufferDesc.Height, pDesc->BufferDesc.Format);
    }
    return hr;
}

HRESULT STDMETHODCALLTYPE HookedCreateSwapChainForHwnd(
    IDXGIFactory2* factory, IUnknown* pDevice, HWND hWnd, const DXGI_SWAP_CHAIN_DESC1* pDesc,
    const DXGI_SWAP_CHAIN_FULLSCREEN_DESC* pFs, IDXGIOutput* pOut, IDXGISwapChain1** ppSwapChain) {
    const HRESULT hr = g_orig_create_sc_hwnd(factory, pDevice, hWnd, pDesc, pFs, pOut, ppSwapChain);
    if (SUCCEEDED(hr) && ppSwapChain && *ppSwapChain && pDesc) {
        OnSwapChainCreated(*ppSwapChain, pDevice, pDesc->BufferCount, pDesc->Width, pDesc->Height,
                           pDesc->Format);
    }
    return hr;
}

HRESULT STDMETHODCALLTYPE HookedCreateSwapChainForComposition(
    IDXGIFactory2* factory, IUnknown* pDevice, const DXGI_SWAP_CHAIN_DESC1* pDesc,
    IDXGIOutput* pOut, IDXGISwapChain1** ppSwapChain) {
    const HRESULT hr = g_orig_create_sc_comp(factory, pDevice, pDesc, pOut, ppSwapChain);
    if (SUCCEEDED(hr) && ppSwapChain && *ppSwapChain && pDesc) {
        OnSwapChainCreated(*ppSwapChain, pDevice, pDesc->BufferCount, pDesc->Width, pDesc->Height,
                           pDesc->Format);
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
                                                                  reinterpret_cast<void**>(&f1))) &&
        f1) {
        HookVtableSlot(f1, kIdxgiFactoryCreateSwapChain, &HookedCreateSwapChain,
                       &g_orig_create_sc_legacy);
        f1->Release();
    }
    IDXGIFactory2* f2 = nullptr;
    if (SUCCEEDED(static_cast<IUnknown*>(factory)->QueryInterface(__uuidof(IDXGIFactory2),
                                                                  reinterpret_cast<void**>(&f2))) &&
        f2) {
        HookVtableSlot(f2, kIdxgiFactory2CreateSwapChainForHwnd, &HookedCreateSwapChainForHwnd,
                       &g_orig_create_sc_hwnd);
        HookVtableSlot(f2, kIdxgiFactory2CreateSwapChainForComposition,
                       &HookedCreateSwapChainForComposition, &g_orig_create_sc_comp);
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

}  // namespace ue4sbs
