@echo off
rem Starts the dev container preview of Zed with the remote server shipped next to it.
set "ZED_COPY_REMOTE_SERVER=%~dp0zed-remote-server-linux-x86_64.gz"
start "" "%~dp0zed.exe" %*
