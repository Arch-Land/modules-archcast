@echo off
rem archcast closed alpha - share THIS Windows screen with your friend.
rem Edit the two lines below once, then double-click this file.
set PEER=FRIENDS.PUBLIC.IP.HERE
set ARCHCAST_KEY=put-the-shared-secret-here
rem Optional: only one monitor, e.g. set REGION=--region 1920x1080+0+0
set REGION=

cd /d "%~dp0"
archcast-proto.exe doctor || (pause & exit /b 1)
archcast-proto.exe share --peer %PEER% --port 7001 %REGION%
pause
