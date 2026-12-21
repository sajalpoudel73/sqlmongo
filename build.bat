@echo off
setlocal

cd /d "%~dp0frontend"
if errorlevel 1 exit /b 1
call npm ci
if errorlevel 1 exit /b %errorlevel%
call npm run build
if errorlevel 1 exit /b %errorlevel%

cd /d "%~dp0backend"
if errorlevel 1 exit /b 1
cargo build --release --locked
if errorlevel 1 exit /b %errorlevel%

echo Done: %~dp0backend\target\release\sqlmongo.exe
endlocal
