# continuitymicrophone_ds.dll (DirectShow microphone, x64 and x86). The receiver (microphone-windows,
# in tetherly.exe) writes the shared ring it reads (src/common/ipc.h). No exes: the test sinks run
# in process (microphone-windows ds_check.rs).
cmake_minimum_required(VERSION 3.25)
project(continuitymicrophone_native LANGUAGES C CXX)

set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_MSVC_RUNTIME_LIBRARY "MultiThreaded$<$<CONFIG:Debug>:Debug>")
set(CMAKE_INTERPROCEDURAL_OPTIMIZATION_RELEASE ON)
set(CMAKE_INTERPROCEDURAL_OPTIMIZATION_RELWITHDEBINFO ON)

foreach(cfg RELEASE RELWITHDEBINFO)
  string(REPLACE "/Ob2" "/Ob3" CMAKE_CXX_FLAGS_${cfg} "${CMAKE_CXX_FLAGS_${cfg}}")
  string(REPLACE "/Ob1" "/Ob3" CMAKE_CXX_FLAGS_${cfg} "${CMAKE_CXX_FLAGS_${cfg}}")
endforeach()
add_compile_options(
  /permissive- /utf-8 /W3 /WX /Zc:__cplusplus /Zc:preprocessor /MP
  /Gw /GS- /Zi
  $<$<NOT:$<CONFIG:Debug>>:/O2>
)
add_compile_definitions(
  WIN32_LEAN_AND_MEAN UNICODE _UNICODE
  _WIN32_WINNT=0x0A00 WINVER=0x0A00 NTDDI_VERSION=0x0A00000C
  _CRT_SECURE_NO_WARNINGS
)
add_link_options(/DEBUG /OPT:REF /OPT:ICF)

set(CM_COMMON ${CMAKE_SOURCE_DIR}/src/common)

if(NOT EXISTS ${CMAKE_SOURCE_DIR}/third_party/baseclasses/streams.h)
  message(FATAL_ERROR "DirectShow base classes are missing: run scripts/fetch-deps.sh")
endif()
file(GLOB STRMBASE_SRC ${CMAKE_SOURCE_DIR}/third_party/baseclasses/*.cpp)
add_library(strmbase STATIC ${STRMBASE_SRC})
target_include_directories(strmbase PUBLIC ${CMAKE_SOURCE_DIR}/third_party/baseclasses)
target_compile_options(strmbase PRIVATE /W0 /WX- /Zc:strictStrings-)
target_link_libraries(strmbase PUBLIC strmiids winmm)

add_library(continuitymicrophone_ds SHARED
  src/ds_filter/ds_filter.cpp
  src/ds_filter/ds_filter.h
  src/ds_filter/dllmain.cpp
  src/ds_filter/continuitymicrophone_ds.def
  # layout check: the static_asserts the Rust test microphone_layout reads, for both bitnesses
  src/layout/ipc_layout.cpp)
target_include_directories(continuitymicrophone_ds PRIVATE ${CM_COMMON})
target_compile_definitions(continuitymicrophone_ds PRIVATE NOMINMAX)
target_link_libraries(continuitymicrophone_ds PRIVATE strmbase ole32 oleaut32 uuid advapi32 winmm avrt)
