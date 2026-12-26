@echo off
rem Builds continuitymicrophone_ds.dll for x64 and x86 (Release).
rem Output: build\x64\Release and build\x86\Release next to this script.
setlocal
set "PATH=C:\Program Files\CMake\bin;%PATH%"
cd /d "%~dp0"
cmake --preset x64 || exit /b 1
cmake --preset x86 || exit /b 1
cmake --build --preset x64 || exit /b 1
cmake --build --preset x86 || exit /b 1
