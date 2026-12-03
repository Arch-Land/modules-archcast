@echo off
rem archcast closed alpha - WATCH your friend's screen.
rem Edit the two lines below once, then double-click this file.
set PEER=FRIENDS.PUBLIC.IP.HERE
set ARCHCAST_KEY=put-the-shared-secret-here

cd /d "%~dp0"
archcast-proto.exe doctor || (pause & exit /b 1)
archcast-proto.exe view --peer %PEER% --port 7101
pause
