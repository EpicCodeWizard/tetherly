cmake_minimum_required(VERSION 3.20)
project(tetherfs_volume CXX)

# The TetherFS WinFsp volume as a DLL with a small C ABI (include/tetherfs_volume.h).
# cargo builds the same sources through build.rs; this file is for building the DLL
# on its own (Ninja + MSVC from a vcvars64 shell), see build.bat.

if(NOT CMAKE_SIZEOF_VOID_P EQUAL 8)
    message(FATAL_ERROR "tetherfs_volume is x64 only")
endif()

set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_CXX_EXTENSIONS OFF)

if(NOT DEFINED WINFSP_DIR)
    set(WINFSP_DIR "C:/Program Files (x86)/WinFsp")
endif()
if(NOT EXISTS "${WINFSP_DIR}/inc/winfsp/winfsp.h")
    message(FATAL_ERROR "WinFsp SDK not found. Install it or pass -DWINFSP_DIR=<WinFsp install dir>.")
endif()

add_library(tetherfs_volume SHARED
    src/abi/abi_backend.cpp
    src/abi/volume_abi.cpp
    src/backend/entry_convert.cpp
    src/backend/fs_backend.cpp
    src/common/log.cpp
    src/common/path_util.cpp
    src/common/str_util.cpp
    src/protocol/tetherfs_proto.cpp
    src/provider/tree_cache.cpp
    src/winfsp/tether_volume.cpp
)
target_include_directories(tetherfs_volume PRIVATE "${CMAKE_CURRENT_SOURCE_DIR}/src"
                                                   "${CMAKE_CURRENT_SOURCE_DIR}/include")
target_include_directories(tetherfs_volume SYSTEM PRIVATE "${WINFSP_DIR}/inc")
target_compile_definitions(tetherfs_volume PRIVATE
    TFV_BUILDING_DLL UNICODE _UNICODE NOMINMAX _CRT_SECURE_NO_WARNINGS)
if(MSVC)
    target_compile_options(tetherfs_volume PRIVATE
        /W4 /WX /permissive- /EHsc /utf-8 /external:anglebrackets /external:W0)
    # winfsp-x64.dll lives in the WinFsp install dir (not on PATH); FspLoad finds it.
    target_link_options(tetherfs_volume PRIVATE "/DELAYLOAD:winfsp-x64.dll")
endif()
target_link_libraries(tetherfs_volume PRIVATE
    "${WINFSP_DIR}/lib/winfsp-x64.lib" delayimp advapi32 shell32 ole32)
