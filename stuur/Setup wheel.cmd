@echo off
rem SPDX-License-Identifier: GPL-3.0-or-later
rem Wheel setup for VODKA / Stuur instellen voor VODKA. Close the game first.
tasklist /FI "IMAGENAME eq vodka.exe" 2>nul | find /I "vodka.exe" >nul
if not errorlevel 1 (
    echo The game is running and holds the wheel. Close it first. / Het spel draait en houdt het stuur bezet. Sluit het eerst.
    pause
    exit /b 1
)
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0stuur-instellen.ps1"
pause
