@echo off
rem Static libjpeg-turbo (TurboJPEG API, NASM SIMD, /MD CRT) into third_party\jpeg-build.
call "C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\VC\Auxiliary\Build\vcvars64.bat" >nul || exit /b 1
if "%NASM_DIR%"=="" set NASM_DIR=%USERPROFILE%\Downloads\vcpkg\downloads\tools\nasm\nasm-2.16.01
set CL=
set _CL_=
set TP=%~dp0..\third_party
set NASM=%NASM_DIR:\=/%/nasm.exe
cmake -S "%TP%\libjpeg-turbo" -B "%TP%\.jpeg-obj" -G "Visual Studio 17 2022" -A x64 -DENABLE_SHARED=OFF -DENABLE_STATIC=ON -DWITH_TURBOJPEG=ON -DWITH_CRT_DLL=ON -DREQUIRE_SIMD=ON -DWITH_TOOLS=OFF -DWITH_TESTS=OFF "-DCMAKE_ASM_NASM_COMPILER=%NASM%" "-DCMAKE_INSTALL_PREFIX=%TP%\jpeg-build" || exit /b 1
cmake --build "%TP%\.jpeg-obj" --config Release --target install -j 8 || exit /b 1
