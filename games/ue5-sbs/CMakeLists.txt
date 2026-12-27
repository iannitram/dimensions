cmake_minimum_required(VERSION 3.24)
project(flat3d_ue5_sbs_dxgi_proxy VERSION 0.1.0 LANGUAGES CXX)

# Unified Unreal Engine 5.2-5.4+ `-emulatestereo` `dxgi.dll` stereo proxy (D3D12 + D3D11, LWC double).
# Cross-compiled on Linux with clang-cl + lld-link against the xwin Windows SDK:
#   tools/build-win.sh --ue5-sbs --install

add_library(ue5_sbs_dxgi_proxy SHARED
    src/proxy_dxgi.cpp
    src/stereo_device.cpp
    src/ui_sbs.cpp
    dxgi.def
)

target_compile_features(ue5_sbs_dxgi_proxy PRIVATE cxx_std_20)

target_include_directories(ue5_sbs_dxgi_proxy PRIVATE
    "${CMAKE_CURRENT_SOURCE_DIR}/include"
)

target_compile_definitions(ue5_sbs_dxgi_proxy PRIVATE
    WIN32_LEAN_AND_MEAN
    NOMINMAX
    UNICODE
    _UNICODE
    _CRT_SECURE_NO_WARNINGS
)

if(MSVC)
    target_compile_options(ue5_sbs_dxgi_proxy PRIVATE /W4 /EHsc /permissive-)
endif()

target_link_libraries(ue5_sbs_dxgi_proxy PRIVATE
    kernel32
    user32
)

set_target_properties(ue5_sbs_dxgi_proxy PROPERTIES
    MSVC_RUNTIME_LIBRARY "MultiThreaded$<$<CONFIG:Debug>:Debug>"
    OUTPUT_NAME "dxgi"
    PREFIX ""
    SUFFIX ".dll"
)
