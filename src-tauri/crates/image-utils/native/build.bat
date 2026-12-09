@echo off
rem Builds the native image converter bundled with ClipBridge for Windows. Run fetch.ps1 first.
rem Output in out\: cbpng.dll, fpnge_avx2.dll, fpnge_sse4.dll (static CRT, no VC++ redistributable needed).
setlocal
set VSCMD_SKIP_SENDTELEMETRY=1
for /f "usebackq delims=" %%i in (`"%ProgramFiles(x86)%\Microsoft Visual Studio\Installer\vswhere.exe" -latest -products * -property installationPath`) do set VS=%%i
call "%VS%\VC\Auxiliary\Build\vcvars64.bat" >nul || exit /b 1
cd /d "%~dp0"
if not exist out mkdir out
if not exist build\gen\libheif mkdir build\gen\libheif

rem libheif headers need the generated version header (must match the bundled libheif.dll, 1.23.5).
powershell -NoProfile -Command "(Get-Content libheif\libheif\api\libheif\heif_version.h.in -Raw) -replace '@PROJECT_VERSION_MAJOR@','1' -replace '@PROJECT_VERSION_MINOR@','23' -replace '@PROJECT_VERSION_PATCH@','5' -replace '@PLUGIN_DIRECTORY@','' | Set-Content -NoNewline build\gen\libheif\heif_version.h" || exit /b 1

rem libde265 (HEVC decoder for HEIC), static, release, static CRT.
cmake -S libde265 -B build\de265 -G Ninja -DCMAKE_BUILD_TYPE=Release -DBUILD_SHARED_LIBS=OFF ^
  -DENABLE_SDL=OFF -DENABLE_DECODER=OFF -DENABLE_ENCODER=OFF ^
  -DCMAKE_MSVC_RUNTIME_LIBRARY=MultiThreaded -DCMAKE_POLICY_DEFAULT_CMP0091=NEW >build\de265.log 2>&1 || (type build\de265.log & exit /b 1)
cmake --build build\de265 >>build\de265.log 2>&1 || (type build\de265.log & exit /b 1)
for /r build\de265 %%f in (*de265*.lib) do set DE265LIB=%%f
if not defined DE265LIB (echo libde265 library not found & exit /b 1)

set FLAGS=/nologo /O2 /Oi /GL /MT /EHsc /std:c++17 /DNDEBUG /W3 /wd4244 /wd4267 /wd4996
rem fpnge twice: AVX2 and baseline (fpnge maps MSVC to its SSE4.1 path). Picked at runtime by cbpng.
cl %FLAGS% /arch:AVX2 /LD fpnge\fpnge.cc /Iout /Fobuild\fpnge_avx2.obj /Feout\fpnge_avx2.dll /link /LTCG /DEF:cbpng\fpnge.def /NOIMPLIB /NOEXP >build\fpnge.log 2>&1 || (type build\fpnge.log & exit /b 1)
cl %FLAGS% /LD fpnge\fpnge.cc /Fobuild\fpnge_sse4.obj /Feout\fpnge_sse4.dll /link /LTCG /DEF:cbpng\fpnge.def /NOIMPLIB /NOEXP >>build\fpnge.log 2>&1 || (type build\fpnge.log & exit /b 1)

set INC=/Ivips\include /Ivips\include\glib-2.0 /Ivips\lib\glib-2.0\include /Ilibheif\libheif\api /Ilibheif\libheif ^
  /Ilibheif\libheif\plugins /Ibuild\gen /Ifpnge /Ilibde265 /Ibuild\de265 /Ibuild\de265\libde265
cl %FLAGS% /LD %INC% /DLIBDE265_STATIC_BUILD /DHAVE_LIBDE265=1 cbpng\cbpng.cc libheif\libheif\plugins\decoder_libde265.cc ^
  /Fobuild\ /Feout\cbpng.dll /link /LTCG vips\lib\libvips.lib vips\lib\libglib-2.0.lib vips\lib\libgobject-2.0.lib ^
  vips\lib\libheif.lib "%DE265LIB%" >build\cbpng.log 2>&1 || (type build\cbpng.log & exit /b 1)
echo built: & dir /b out\*.dll
