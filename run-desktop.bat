@echo off
title AgentBridge Desktop UI
cd /d "%~dp0"
dotnet build LocalMcp.sln -c Release
if errorlevel 1 goto :error
dotnet run --project src/AgentBridge.Desktop -c Release --no-build
if errorlevel 1 goto :error
exit /b 0

:error
echo.
echo ========================================
echo Da xay ra loi khi build hoac khoi chay ung dung.
echo ========================================
pause
exit /b 1
