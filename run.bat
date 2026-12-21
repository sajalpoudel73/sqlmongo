@echo off
setlocal

call "%~dp0build.bat"
if errorlevel 1 exit /b %errorlevel%

"%~dp0backend\target\release\sqlmongo.exe" %*
exit /b %errorlevel%
