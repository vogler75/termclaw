@echo off
rem Builds the Rust/Tauri TermClaw for Windows.
rem
rem   build-win.bat          NSIS installer + bare exe (portable, needs WebView2) in release\
rem   build-win.bat dir      only the bare exe, fastest
rem   build-win.bat test     run the Rust unit tests, then build everything
rem
setlocal
cd /d "%~dp0"

where npm >nul 2>nul || (echo npm not found. Install Node.js 22 or newer. & exit /b 1)
where cargo >nul 2>nul || (echo cargo not found. Install Rust from https://rustup.rs & exit /b 1)
cargo tauri --version >nul 2>nul || (
  echo Installing the Tauri CLI...
  cargo install tauri-cli --version "^2" --locked || exit /b 1
)

if not exist node_modules (
  echo Installing dependencies...
  call npm install || exit /b 1
)

rem Version from version.txt into package.json and termclaw-rs\Cargo.toml
call node scripts\version.js || exit /b 1
set /p VERSION=<version.txt

echo Building renderer...
call node scripts\build-renderer.js || exit /b 1

pushd termclaw-rs
if /i "%~1"=="test" (
  echo Running unit tests...
  cargo test --workspace || goto failed
)

rem The stdio MCP bridge ships next to the app exe (Tauri externalBin wants a target-triple suffix).
for /f "tokens=2" %%t in ('rustc -vV ^| findstr /b "host:"') do set TRIPLE=%%t
cargo build --release -p termclaw-mcp-stdio || goto failed
if not exist crates\termclaw-app\binaries mkdir crates\termclaw-app\binaries
copy /y target\release\termclaw-mcp-stdio.exe crates\termclaw-app\binaries\termclaw-mcp-stdio-%TRIPLE%.exe >nul || goto failed

rem The Tauri CLI checks that frontendDist exists before build.rs generates it.
if not exist crates\termclaw-app\frontend mkdir crates\termclaw-app\frontend

pushd crates\termclaw-app
if /i "%~1"=="dir" (
  cargo tauri build --no-bundle || (popd & goto failed)
) else (
  cargo tauri build --bundles nsis || (popd & goto failed)
)
popd

rem Empty release\ instead of removing it: an Explorer window or a file watcher on the folder
rem makes rmdir fail. del does not set an error level, so check that nothing is left behind
rem (a running TermClaw from release\ keeps its exe).
if not exist ..\release mkdir ..\release || goto failed
del /f /q ..\release\* >nul 2>nul
for /d %%d in (..\release\*) do rmdir /s /q "%%d"
for /f %%x in ('dir /b ..\release') do goto failed
copy /y target\release\termclaw.exe "..\release\TermClaw %VERSION%.exe" >nul || goto failed
copy /y target\release\termclaw-mcp-stdio.exe ..\release\termclaw-mcp-stdio.exe >nul || goto failed
if /i not "%~1"=="dir" (
  for %%f in (target\release\bundle\nsis\*.exe) do copy /y "%%f" "..\release\TermClaw Setup %VERSION%.exe" >nul || goto failed
)
popd

echo.
echo Done. Output in %cd%\release
echo The bare exe is the portable build: it needs the WebView2 runtime (part of Windows 11).
exit /b 0

:failed
popd
echo.
echo Build failed. If a file is locked, close the running TermClaw and try again.
exit /b 1
