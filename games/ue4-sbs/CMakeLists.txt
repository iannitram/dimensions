cmake_minimum_required(VERSION 3.24)
project(flat3d_ue4_sbs_dxgi_proxy VERSION 0.1.0 LANGUAGES CXX)

# Unified Unreal Engine 4.26/4.27 `-emulatestereo` `dxgi.dll` stereo proxy (D3D11 + D3D12).
# Cross-compiled on Linux with clang-cl + lld-link against the xwin Windows SDK:
#   tools/build-win.sh --ue4-sbs --install

add_library(ue4_sbs_dxgi_proxy SHARED
    src/proxy_dxgi.cpp
    src/stereo_device.cpp
    src/ui_sbs.cpp
    dxgi.def
)

target_compile_features(ue4_sbs_dxgi_proxy PRIVATE cxx_std_20)

target_include_directories(ue4_sbs_dxgi_proxy PRIVATE
    "${CMAKE_CURRENT_SOURCE_DIR}/include"
)

target_compile_definitions(ue4_sbs_dxgi_proxy PRIVATE
    WIN32_LEAN_AND_MEAN
    NOMINMAX
    UNICODE
    _UNICODE
    _CRT_SECURE_NO_WARNINGS
)

if(MSVC)
    target_compile_options(ue4_sbs_dxgi_proxy PRIVATE /W4 /EHsc /permissive-)
endif()

target_link_libraries(ue4_sbs_dxgi_proxy PRIVATE
    kernel32
    user32
)

set_target_properties(ue4_sbs_dxgi_proxy PROPERTIES
    MSVC_RUNTIME_LIBRARY "MultiThreaded$<$<CONFIG:Debug>:Debug>"
    OUTPUT_NAME "dxgi"
    PREFIX ""
    SUFFIX ".dll"
)
