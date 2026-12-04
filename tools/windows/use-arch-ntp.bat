@echo off
setlocal
rem Point the Windows clock at the Arch Linux NTP pool (same servers as the friend's PC).
rem Saves the current settings first; run restore-windows-ntp.bat to undo.

net session >nul 2>&1
if errorlevel 1 (
  echo Asking for administrator rights to change the time settings...
  powershell -NoProfile -Command "Start-Process -FilePath '%~f0' -Verb RunAs"
  exit /b
)

set "BACKUP=%ProgramData%\archcast-ntp-backup.reg"
if exist "%BACKUP%" (
  echo A backup of your original settings already exists, keeping it: %BACKUP%
) else (
  reg export "HKLM\SYSTEM\CurrentControlSet\Services\W32Time\Parameters" "%BACKUP%" /y >nul
  if errorlevel 1 ( echo Could not back up the current settings. Nothing was changed. & pause & exit /b 1 )
  echo Saved your current time settings to %BACKUP%
)

net start w32time >nul 2>&1
w32tm /config /manualpeerlist:"0.arch.pool.ntp.org,0x8 1.arch.pool.ntp.org,0x8 2.arch.pool.ntp.org,0x8 3.arch.pool.ntp.org,0x8" /syncfromflags:manual /reliable:no /update
if errorlevel 1 ( echo Changing the settings failed. & pause & exit /b 1 )
w32tm /resync /force
echo.
w32tm /query /status
echo.
echo Unix time now (compare with your friend's "date +%%s"):
powershell -NoProfile -Command "[DateTimeOffset]::UtcNow.ToUnixTimeSeconds()"
echo.
pause
