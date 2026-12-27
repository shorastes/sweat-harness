@echo off
setlocal
cd /d "%~dp0"
set "BIN=%~dp0target\release\sweat-harness.exe"
if not exist "%BIN%" set "BIN=%~dp0target\debug\sweat-harness.exe"
if not exist "%BIN%" (
  echo sweat-harness.exe not found. Run scripts\build-win.ps1 -Release first.
  pause
  exit /b 1
)
echo Starting Sweat Harness Studio on http://127.0.0.1:3444 ...
"%BIN%" ui --port 3444 --manifest "%~dp0examples\sweat.yaml" --ui-dir "%~dp0ui" --open
pause
