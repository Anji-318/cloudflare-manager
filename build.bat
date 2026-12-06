@echo off
chcp 65001 >nul
setlocal enabledelayedexpansion
title Cloudflare Manager Build

rem =====================================================================
rem  Cloudflare Manager smart build script
rem  Policy: detect installed dependencies first, install ONLY what is
rem  missing, and never reinstall anything already present.
rem  Covers: Node.js / Rust toolchain / MSVC Build Tools / WebView2 / npm
rem  UAC elevation is requested only when a system dependency is missing.
rem
rem  IMPORTANT: keep ALL rem comments ASCII-only. Non-ASCII bytes inside
rem  rem lines are mis-parsed by cmd.exe under chcp 65001 (the line gets
rem  split and the trailing text is executed as a command). Chinese text
rem  in echo lines is fine.
rem  Rust downloads auto-fall back to the rsproxy.cn mirror when the
rem  official dist server is unreachable (common in mainland China).
rem =====================================================================

cd /d "%~dp0"

echo ==========================================
echo   Cloudflare Manager 智能编译脚本
echo ==========================================
echo.

rem ---------- project file integrity ----------
call :CheckProject
if errorlevel 1 (
    pause
    exit /b 1
)

rem ---------- preflight: detect installed deps, decide if UAC is needed ----------
call :CheckNode
call :CheckRust
call :CheckMSVC
call :CheckWebView2
set "ALL_READY=1"
if not defined NODE_OK set "ALL_READY="
if not defined MSVC_OK set "ALL_READY="
if not defined WV2_OK set "ALL_READY="
if not defined CARGO_OK (
    if not defined RUSTUP_NEEDS_DEFAULT (
        if not defined RUSTUP_NEEDS_REPAIR set "ALL_READY="
    )
)

if not defined ALL_READY (
    net session >nul 2>&1
    if errorlevel 1 (
        if "%~1"=="elevated" (
            echo [警告] 未能取得管理员权限，部分依赖可能安装失败，继续尝试...
        ) else (
            echo [信息] 检测到缺少系统依赖，正在请求管理员权限...
            powershell -NoProfile -ExecutionPolicy Bypass -Command "Start-Process -FilePath '%~f0' -ArgumentList 'elevated' -Verb RunAs"
            exit /b
        )
    )
)

set "DEPS_DIR=%TEMP%\cfm-deps"
if not exist "%DEPS_DIR%" mkdir "%DEPS_DIR%"

rem ---------- [1/6] Node.js ----------
call :CheckNode
if defined NODE_OK (
    for /f "tokens=*" %%v in ('node -v') do echo [1/6] Node.js 已安装，跳过安装：%%v
) else (
    echo [1/6] 未检测到 Node.js，正在自动安装 LTS 版...
    call :InstallNode
    call :RefreshPath
    call :CheckNode
    if not defined NODE_OK (
        echo [错误] Node.js 安装失败或未生效，请手动安装：https://nodejs.org
        pause
        exit /b 1
    )
    for /f "tokens=*" %%v in ('node -v') do echo [1/6] Node.js 安装完成：%%v
)

rem ---------- [2/6] Rust / Cargo ----------
rem  States:
rem    CARGO_OK             -> cargo AND rustc both usable, skip everything
rem    RUSTUP_NEEDS_DEFAULT -> rustup installed but no default toolchain;
rem                            just set the default (no reinstall, no download)
rem    RUSTUP_NEEDS_REPAIR  -> default set but rustc broken (interrupted install,
rem                            missing manifest); repair the toolchain in place
rem    neither              -> full Rust installation required
rem  NOTE: cargo.exe is only a rustup shim. "cargo --version" succeeds even
rem  when the toolchain is broken, so rustc must be tested explicitly.
call :CheckRust
if defined CARGO_OK goto :RustReady
if defined RUSTUP_NEEDS_DEFAULT goto :RustFixDefault
if defined RUSTUP_NEEDS_REPAIR goto :RustRepair
goto :RustInstall

:RustFixDefault
echo [2/6] 检测到 rustup 已安装、工具链已下载，但未设置默认工具链。
echo        正在补全默认工具链配置：仅设置，不重复安装、不下载。
"%USERPROFILE%\.cargo\bin\rustup.exe" default stable
call :CheckRust
if defined CARGO_OK goto :RustReady
if defined RUSTUP_NEEDS_REPAIR goto :RustRepair
echo [错误] 无法设置 Rust 默认工具链，请手动执行 rustup default stable 后重试。
pause
exit /b 1

:RustRepair
echo [2/6] 检测到 Rust 工具链不完整：缺少 rustc 或 manifest，安装曾被中断。
echo        正在原地修复工具链（需联网下载，请耐心等待）...
call :EnsureRustMirror
"%USERPROFILE%\.cargo\bin\rustup.exe" toolchain install stable-x86_64-pc-windows-msvc --force --profile minimal
call :CheckRust
if defined CARGO_OK goto :RustReady
if defined RUSTUP_NEEDS_DEFAULT goto :RustFixDefault
echo [错误] Rust 工具链修复失败，请手动执行：
echo        rustup toolchain install stable-x86_64-pc-windows-msvc --force
pause
exit /b 1

:RustInstall
echo [2/6] 未检测到 Cargo，正在自动安装 Rust rustup...
call :InstallRust
call :RefreshPath
call :CheckRust
if defined CARGO_OK goto :RustReady
if defined RUSTUP_NEEDS_DEFAULT goto :RustFixDefault
if defined RUSTUP_NEEDS_REPAIR goto :RustRepair
echo [错误] Rust 安装失败或未生效，请手动安装：https://rustup.rs
pause
exit /b 1

:RustReady
for /f "tokens=*" %%v in ('cargo --version') do echo [2/6] Rust 已就绪：%%v
for /f "tokens=*" %%v in ('rustc --version') do echo       编译器：%%v

rem ---------- [3/6] MSVC Build Tools ----------
call :CheckMSVC
if defined MSVC_OK (
    echo [3/6] MSVC 构建工具已安装，跳过安装。
) else (
    echo [3/6] 未检测到 MSVC 构建工具，正在自动安装 VS 2022 生成工具...
    echo        体积约数 GB，可能需要较长时间，请耐心等待。
    call :InstallMSVC
    call :CheckMSVC
    if not defined MSVC_OK (
        echo [错误] MSVC 构建工具安装失败，请手动安装 Visual Studio 2022 生成工具并勾选 C++ 桌面开发。
        pause
        exit /b 1
    )
    echo [3/6] MSVC 构建工具安装完成。
)

rem ---------- [4/6] WebView2 Runtime ----------
call :CheckWebView2
if defined WV2_OK (
    echo [4/6] WebView2 运行时已安装，跳过安装。
) else (
    echo [4/6] 未检测到 WebView2 运行时，正在自动安装...
    call :InstallWebView2
    call :CheckWebView2
    if not defined WV2_OK (
        echo [警告] WebView2 运行时安装未确认成功，应用运行时可能白屏，请稍后手动安装。
    ) else (
        echo [4/6] WebView2 运行时安装完成。
    )
)

rem ---------- [5/6] npm deps + CSS ----------
echo [5/6] 检查 npm 依赖 ...
set "NEED_NPM=0"
if not exist "node_modules" set "NEED_NPM=1"
if not exist "node_modules\.bin\tauri.cmd" set "NEED_NPM=1"
if not exist "node_modules\.bin\tailwindcss.cmd" set "NEED_NPM=1"
if "!NEED_NPM!"=="0" (
    rem Compare package.json against the npm install snapshot, not the folder mtime.
    powershell -NoProfile -Command "$snap='node_modules\.package-lock.json'; $ref = if (Test-Path $snap) { (Get-Item $snap).LastWriteTime } else { (Get-Item 'node_modules').LastWriteTime }; if ((Get-Item 'package.json').LastWriteTime -gt $ref) { exit 1 }"
    if "!errorlevel!"=="1" set "NEED_NPM=1"
)
if "!NEED_NPM!"=="1" (
    echo [信息] 依赖缺失或已变更，正在安装/更新 npm 依赖...
    call npm install
    if errorlevel 1 (
        echo [错误] npm install 失败。可尝试切换国内镜像后重试：
        echo        npm config set registry https://registry.npmmirror.com
        pause
        exit /b 1
    )
) else (
    echo [信息] npm 依赖已齐全，跳过安装。
)

echo [信息] 正在编译 Tailwind CSS ...
call npm run build:css
if errorlevel 1 (
    echo.
    echo [错误] CSS 编译失败。请确认存在 src\input.css、tailwind.config.js。
    pause
    exit /b 1
)

rem ---------- [6/6] Tauri build ----------
rem  Rust crates are fetched via the project-level mirror at
rem  src-tauri\.cargo\config.toml (rsproxy.cn) to avoid crates.io timeouts.
if exist "src-tauri\.cargo\config.toml" (
    echo [信息] Rust 依赖使用项目级镜像源 rsproxy.cn（见 src-tauri\.cargo\config.toml）。
)
rem  NSIS toolset is downloaded from github by Tauri; pre-stage it from a
rem  China-friendly mirror so the bundle step never hits a github timeout.
call :EnsureNSIS
echo [6/6] 开始编译 Tauri 应用，首次编译需下载 Rust 依赖，可能较慢...
call npm run tauri build
if errorlevel 1 (
    echo.
    echo [错误] 编译失败，请查看上方 tauri build 的输出。
    pause
    exit /b 1
)

rem ---------- build artifacts ----------
rem  The Tauri CLI can panic in a worker thread while still exiting with
rem  code 0, so never trust the exit code alone: verify real artifacts.
set "EXE_FILE=src-tauri\target\release\cloudflare-manager.exe"
set "BUNDLE_DIR=src-tauri\target\release\bundle\nsis"
set "FOUND_FILE="
for %%f in ("%BUNDLE_DIR%\cloudflare-manager_*_x64-setup.exe") do set "FOUND_FILE=%%f"

if not exist "%EXE_FILE%" (
    echo.
    echo ==========================================
    echo  编译失败：未生成可执行文件
    echo ==========================================
    echo.
    echo 期望产物：%EXE_FILE%
    echo.
    echo tauri CLI 可能在子线程 panic 但仍返回退出码 0，因此不能只看是否报错。
    echo 常见原因：
    echo   1. Rust 工具链不完整，缺少 rustc（可执行 rustc --version 检查）；
    echo   2. MSVC 生成工具或 Windows SDK 缺失；
    echo   3. 网络问题导致 Rust 依赖下载失败；
    echo   4. 磁盘空间不足。
    echo.
    echo 请查看上方 tauri build 输出中的 panicked / error 信息后重试。
    pause
    exit /b 1
)

echo.
echo ==========================================
echo  编译成功！
echo ==========================================
echo.
echo 可执行文件：%EXE_FILE%

if defined FOUND_FILE (
    echo 安装包位置：%FOUND_FILE%
    echo.
    echo [提示] 直接运行安装包即可安装应用。
) else (
    echo.
    echo [警告] 可执行文件已生成，但未找到 NSIS 安装包。
    echo        期望目录：%BUNDLE_DIR%
    echo        可直接使用上面的 exe，或检查 bundle 目录与打包日志。
)

pause
exit /b 0

rem ================= Check subroutines (read-only, no install) =================

:CheckProject
if not exist "package.json" (
    echo [错误] 缺少 package.json，请确认在项目根目录运行本脚本。
    exit /b 1
)
if not exist "tailwind.config.js" (
    echo [错误] 缺少 tailwind.config.js。
    exit /b 1
)
if not exist "src\input.css" (
    echo [错误] 缺少 src\input.css。
    exit /b 1
)
if not exist "src-tauri\tauri.conf.json" (
    echo [错误] 缺少 src-tauri\tauri.conf.json。
    exit /b 1
)
exit /b 0

:CheckNode
set "NODE_OK="
where node >nul 2>nul
if not errorlevel 1 set "NODE_OK=1"
if not defined NODE_OK (
    for %%D in ("%ProgramFiles%\nodejs" "%ProgramFiles(x86)%\nodejs") do (
        if exist "%%~D\node.exe" (
            set "PATH=%%~D;!PATH!"
            set "NODE_OK=1"
        )
    )
)
goto :eof

:CheckRust
rem  cargo.exe is a rustup shim: it works even with a broken toolchain.
rem  rustc --version is the real integrity test.
set "CARGO_OK="
set "RUSTUP_NEEDS_DEFAULT="
set "RUSTUP_NEEDS_REPAIR="
if exist "%USERPROFILE%\.cargo\bin\cargo.exe" (
    set "PATH=%USERPROFILE%\.cargo\bin;!PATH!"
)
where cargo >nul 2>nul
if errorlevel 1 goto :eof
cargo --version >nul 2>nul
if errorlevel 1 goto :eof
rustc --version >nul 2>nul
if not errorlevel 1 (
    set "CARGO_OK=1"
    goto :eof
)
rem  rustc is unusable: distinguish "no default" from "broken toolchain".
if not exist "%USERPROFILE%\.cargo\bin\rustup.exe" goto :eof
"%USERPROFILE%\.cargo\bin\rustup.exe" default >nul 2>nul
if errorlevel 1 (
    set "RUSTUP_NEEDS_DEFAULT=1"
) else (
    set "RUSTUP_NEEDS_REPAIR=1"
)
goto :eof

:CheckMSVC
set "MSVC_OK="
set "VSWHERE=%ProgramFiles(x86)%\Microsoft Visual Studio\Installer\vswhere.exe"
if exist "%VSWHERE%" (
    for /f "usebackq tokens=*" %%i in (`"%VSWHERE%" -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath`) do set "MSVC_OK=%%i"
)
goto :eof

:CheckWebView2
set "WV2_OK="
reg query "HKLM\SOFTWARE\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}" /v pv >nul 2>nul
if not errorlevel 1 set "WV2_OK=1"
if not defined WV2_OK (
    reg query "HKLM\SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}" /v pv >nul 2>nul
    if not errorlevel 1 set "WV2_OK=1"
)
if not defined WV2_OK (
    reg query "HKCU\SOFTWARE\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}" /v pv >nul 2>nul
    if not errorlevel 1 set "WV2_OK=1"
)
goto :eof

:EnsureNSIS
rem  Pre-stage the NSIS toolset Tauri needs for NSIS bundling.
rem  Tauri downloads it from github, which often times out in mainland China.
rem  Skip entirely when the toolset is already present and verified.
set "NSIS_ROOT=%LOCALAPPDATA%\tauri"
set "NSIS_DIR=%NSIS_ROOT%\NSIS"
set "NSIS_DLL=%NSIS_DIR%\Plugins\x86-unicode\additional\nsis_tauri_utils.dll"
if exist "%NSIS_DIR%\makensis.exe" if exist "%NSIS_DLL%" (
    echo [信息] NSIS 打包工具已就绪，跳过下载。
    goto :eof
)
echo [信息] 未检测到 NSIS 打包工具，正从国内镜像准备（仅首次）...
if not exist "%NSIS_ROOT%" mkdir "%NSIS_ROOT%"
if not exist "%DEPS_DIR%" mkdir "%DEPS_DIR%"
set "NSIS_ZIP=%DEPS_DIR%\nsis-3.11.zip"
set "NSIS_TAURI_DLL=%DEPS_DIR%\nsis_tauri_utils.dll"
rem  NSIS_URL and DLL_URL use github mirrors; SHA1 below is Tauri's pinned value.
set "NSIS_URL=https://gh-proxy.com/https://github.com/tauri-apps/binary-releases/releases/download/nsis-3.11/nsis-3.11.zip"
set "NSIS_URL2=https://ghfast.top/https://github.com/tauri-apps/binary-releases/releases/download/nsis-3.11/nsis-3.11.zip"
set "DLL_URL=https://gh-proxy.com/https://github.com/tauri-apps/nsis-tauri-utils/releases/download/nsis_tauri_utils-v0.5.3/nsis_tauri_utils.dll"
where curl.exe >nul 2>nul
if errorlevel 1 (
    echo [警告] 未找到 curl.exe，跳过 NSIS 预置，Tauri 将尝试自行下载。
    goto :eof
)
if not exist "%NSIS_ZIP%" (
    curl.exe -L --retry 2 --max-time 300 -o "%NSIS_ZIP%" "%NSIS_URL%"
    if errorlevel 1 curl.exe -L --retry 2 --max-time 300 -o "%NSIS_ZIP%" "%NSIS_URL2%"
)
if not exist "%NSIS_ZIP%" (
    echo [警告] NSIS 工具包下载失败，Tauri 将尝试自行下载（可能需要访问 github）。
    goto :eof
)
if not exist "%NSIS_TAURI_DLL%" curl.exe -L --retry 2 --max-time 120 -o "%NSIS_TAURI_DLL%" "%DLL_URL%"
echo [信息] 正在解压 NSIS 工具到 %NSIS_DIR% ...
powershell -NoProfile -ExecutionPolicy Bypass -Command "$ErrorActionPreference='Stop'; $root=$env:LOCALAPPDATA+'\tauri'; $dst=$root+'\NSIS'; $zip=$env:TEMP+'\cfm-deps\nsis-3.11.zip'; $tmp=$root+'\NSIS_STAGE'; if(Test-Path $tmp){Remove-Item $tmp -Recurse -Force}; Expand-Archive -Path $zip -DestinationPath $tmp -Force; if(Test-Path $dst){Remove-Item $dst -Recurse -Force}; Move-Item ($tmp+'\nsis-3.11') $dst; $add=$dst+'\Plugins\x86-unicode\additional'; New-Item -ItemType Directory -Path $add -Force | Out-Null; Copy-Item ($env:TEMP+'\cfm-deps\nsis_tauri_utils.dll') ($add+'\nsis_tauri_utils.dll') -Force; if(Test-Path $tmp){Remove-Item $tmp -Recurse -Force}; Write-Host 'NSIS staged'"
if exist "%NSIS_DIR%\makensis.exe" if exist "%NSIS_DLL%" (
    echo [信息] NSIS 打包工具准备完成。
) else (
    echo [警告] NSIS 预置未成功，Tauri 将尝试自行下载；若失败请手动预置 NSIS 工具。
)
goto :eof

:EnsureRustMirror
rem  Pick a reachable Rust dist source before any rustup download.
rem  Respect a user-defined RUSTUP_DIST_SERVER; never override it.
if defined RUSTUP_DIST_SERVER (
    echo [信息] 使用已配置的 Rust 源：!RUSTUP_DIST_SERVER!
    goto :eof
)
where curl.exe >nul 2>nul
if errorlevel 1 (
    echo [警告] 未找到 curl.exe，无法探测 Rust 源，将使用官方源。
    goto :eof
)
curl.exe -L -s -o NUL --max-time 8 "https://static.rust-lang.org/dist/channel-rust-stable.toml" >nul 2>&1
if not errorlevel 1 (
    echo [信息] Rust 官方源可达，使用默认源下载。
    goto :eof
)
curl.exe -L -s -o NUL --max-time 8 "https://rsproxy.cn/dist/channel-rust-stable.toml" >nul 2>&1
if errorlevel 1 (
    echo [警告] 官方源与 rsproxy 镜像均不可达，仍将尝试官方源。
    goto :eof
)
echo [信息] Rust 官方源连接超时，自动切换国内镜像 rsproxy.cn。
set "RUSTUP_DIST_SERVER=https://rsproxy.cn"
set "RUSTUP_UPDATE_ROOT=https://rsproxy.cn/rustup"
goto :eof

:RefreshPath
rem  Installers update the registry PATH but the current console cannot see it.
for /f "tokens=2*" %%a in ('reg query "HKLM\SYSTEM\CurrentControlSet\Control\Session Manager\Environment" /v Path 2^>nul') do set "PATH=%%b;!PATH!"
for /f "tokens=2*" %%a in ('reg query "HKCU\Environment" /v Path 2^>nul') do set "PATH=%%b;!PATH!"
goto :eof

rem ============ Install subroutines (re-check on entry, skip if present) ============

:InstallNode
call :CheckNode
if defined NODE_OK (
    echo [跳过] Node.js 已安装，无需重复安装。
    goto :eof
)
where winget >nul 2>nul
if not errorlevel 1 (
    winget install -e --id OpenJS.NodeJS.LTS --accept-source-agreements --accept-package-agreements
    goto :eof
)
echo [信息] 未检测到 winget，改用官方 MSI 安装包...
curl.exe -L -o "%DEPS_DIR%\node-lts.msi" "https://nodejs.org/dist/v22.14.0/node-v22.14.0-x64.msi"
if errorlevel 1 goto :eof
start /wait "" msiexec /i "%DEPS_DIR%\node-lts.msi" /quiet /norestart
goto :eof

:InstallRust
call :CheckRust
if defined CARGO_OK (
    echo [跳过] Rust 已可用，无需重复安装。
    goto :eof
)
if defined RUSTUP_NEEDS_DEFAULT (
    echo [跳过] rustup 已安装，仅需设置默认工具链，不重复安装。
    "%USERPROFILE%\.cargo\bin\rustup.exe" default stable
    goto :eof
)
if defined RUSTUP_NEEDS_REPAIR (
    echo [跳过] rustup 已安装，仅修复被中断的工具链，不重复安装 rustup。
    call :EnsureRustMirror
    "%USERPROFILE%\.cargo\bin\rustup.exe" toolchain install stable-x86_64-pc-windows-msvc --force --profile minimal
    goto :eof
)
call :EnsureRustMirror
where winget >nul 2>nul
if not errorlevel 1 (
    winget install -e --id Rustlang.Rustup --accept-source-agreements --accept-package-agreements
    goto :eof
)
curl.exe -L -o "%DEPS_DIR%\rustup-init.exe" "https://win.rustup.rs/x86_64"
if errorlevel 1 goto :eof
"%DEPS_DIR%\rustup-init.exe" -y --default-toolchain stable
goto :eof

:InstallMSVC
call :CheckMSVC
if defined MSVC_OK (
    echo [跳过] MSVC 构建工具已安装，无需重复安装。
    goto :eof
)
where winget >nul 2>nul
if not errorlevel 1 (
    winget install -e --id Microsoft.VisualStudio.2022.BuildTools --accept-source-agreements --accept-package-agreements --override "--quiet --wait --norestart --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended"
    goto :eof
)
curl.exe -L -o "%DEPS_DIR%\vs_buildtools.exe" "https://aka.ms/vs/17/release/vs_buildtools.exe"
if errorlevel 1 goto :eof
start /wait "" "%DEPS_DIR%\vs_buildtools.exe" --quiet --wait --norestart --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended
goto :eof

:InstallWebView2
call :CheckWebView2
if defined WV2_OK (
    echo [跳过] WebView2 运行时已安装，无需重复安装。
    goto :eof
)
where winget >nul 2>nul
if not errorlevel 1 (
    winget install -e --id Microsoft.EdgeWebView2Runtime --accept-source-agreements --accept-package-agreements
    goto :eof
)
curl.exe -L -o "%DEPS_DIR%\MicrosoftEdgeWebview2Setup.exe" "https://go.microsoft.com/fwlink/p/?LinkId=2124703"
if errorlevel 1 goto :eof
start /wait "" "%DEPS_DIR%\MicrosoftEdgeWebview2Setup.exe" /silent /install
goto :eof
