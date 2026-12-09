@echo off
rem Builds camerafy_ds.dll for x64 and x86 into build\x64\Release and build\x86\Release.
setlocal
set "PATH=C:\Program Files\CMake\bin;%PATH%"
cd /d "%~dp0"
if not exist build\x64\CMakeCache.txt cmake --preset x64 || exit /b 1
if not exist build\x86\CMakeCache.txt cmake --preset x86 || exit /b 1
cmake --build --preset x64 || exit /b 1
cmake --build --preset x86 || exit /b 1
