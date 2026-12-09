@echo off
rem MSVC env + vcpkg's nasm, then the POSIX build script under Git Bash.
call "C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\VC\Auxiliary\Build\vcvars64.bat" >nul || exit /b 1
if "%NASM_DIR%"=="" set NASM_DIR=%USERPROFILE%\Downloads\vcpkg\downloads\tools\nasm\nasm-2.16.01
set CL=
set _CL_=
set PATH=%NASM_DIR%;%PATH%
"C:\Program Files\Git\bin\bash.exe" "%~dp0build_ffmpeg.sh"
