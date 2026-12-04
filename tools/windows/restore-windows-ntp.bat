@echo off
setlocal
rem Undo use-arch-ntp.bat: put back the time settings saved before, or the Windows defaults.

net session >nul 2>&1
if errorlevel 1 (
  echo Asking for administrator rights to change the time settings...
  powershell -NoProfile -Command "Start-Process -FilePath '%~f0' -Verb RunAs"
  exit /b
)

set "BACKUP=%ProgramData%\archcast-ntp-backup.reg"
net start w32time >nul 2>&1
if exist "%BACKUP%" (
  reg import "%BACKUP%" >nul 2>&1
  if errorlevel 1 ( echo Could not restore from %BACKUP%. & pause & exit /b 1 )
  w32tm /config /update
  del "%BACKUP%"
  echo Restored your original time settings.
) else (
  echo No backup found: setting the Windows defaults ^(time.windows.com^).
  w32tm /config /manualpeerlist:"time.windows.com,0x9" /syncfromflags:manual /update
)
w32tm /resync /force
echo.
w32tm /query /status
echo.
pause
