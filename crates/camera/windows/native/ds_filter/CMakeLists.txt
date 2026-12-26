# camerafy_ds.dll (DirectShow source filter, x64 and x86), in C++.
# The filter reads the same shared memory (src/common/ipc.h, version 4) that the Rust
# receiver writes. Build: build.cmd, or cmake --preset x64 / x86 then cmake --build.
cmake_minimum_required(VERSION 3.25)
project(camerafy_native LANGUAGES C CXX)

set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_MSVC_RUNTIME_LIBRARY "MultiThreaded$<$<CONFIG:Debug>:Debug>")
set(CMAKE_INTERPROCEDURAL_OPTIMIZATION_RELEASE ON)

foreach(cfg RELEASE RELWITHDEBINFO)
  string(REPLACE "/Ob2" "/Ob3" CMAKE_CXX_FLAGS_${cfg} "${CMAKE_CXX_FLAGS_${cfg}}")
  string(REPLACE "/Ob1" "/Ob3" CMAKE_CXX_FLAGS_${cfg} "${CMAKE_CXX_FLAGS_${cfg}}")
endforeach()
add_compile_options(
  /permissive- /utf-8 /W3 /Zc:__cplusplus /Zc:preprocessor /MP
  /arch:AVX2 /Gw /GS- /Zi
  $<$<NOT:$<CONFIG:Debug>>:/O2>
)
add_compile_definitions(
  WIN32_LEAN_AND_MEAN NOMINMAX UNICODE _UNICODE
  _WIN32_WINNT=0x0A00 WINVER=0x0A00 NTDDI_VERSION=0x0A00000C
  _CRT_SECURE_NO_WARNINGS
)
add_link_options(/DEBUG /OPT:REF /OPT:ICF)

set(CF_COMMON ${CMAKE_SOURCE_DIR}/src/common)

if(NOT EXISTS ${CMAKE_SOURCE_DIR}/third_party/baseclasses/streams.h)
  message(FATAL_ERROR "DirectShow base classes are missing: run scripts/fetch-deps.sh")
endif()
file(GLOB STRMBASE_SRC ${CMAKE_SOURCE_DIR}/third_party/baseclasses/*.cpp)
add_library(strmbase STATIC ${STRMBASE_SRC})
target_include_directories(strmbase PUBLIC ${CMAKE_SOURCE_DIR}/third_party/baseclasses)
target_compile_options(strmbase PRIVATE /W0 /Zc:strictStrings- /UNOMINMAX)
target_link_libraries(strmbase PUBLIC strmiids winmm)

add_library(camerafy_ds SHARED
  src/ds_filter/ds_filter.cpp
  src/ds_filter/ds_filter.h
  src/ds_filter/dllmain.cpp
  src/ds_filter/camerafy_ds.def)
target_include_directories(camerafy_ds PRIVATE ${CF_COMMON})
target_link_libraries(camerafy_ds PRIVATE strmbase ole32 oleaut32 uuid advapi32 winmm)

