# Zed dev container preview for Windows

This package is a build of Zed that can open dev containers for projects that live in a WSL distribution or on an SSH host, and that can use Docker, Podman or `wslc` as the container engine.

It is an unsigned development build. It uses the `Zed Dev` data directories, and does not replace or update an installed Zed.

It comes as an installer, `ZedDevContainerPreviewSetup-x64.exe`, and as an archive to extract, `zed-dev-container-preview-windows-x86_64.zip`. Both hold the same files.

## Contents

| File                                | Purpose                                                                                  |
| ----------------------------------- | ---------------------------------------------------------------------------------------- |
| `zed.exe`                           | Zed for Windows (x86_64).                                                                |
| `zed-remote-server-linux-x86_64.gz` | The matching Zed remote server, uploaded to WSL distributions, SSH hosts and containers. |
| `start-zed.cmd`                     | Starts `zed.exe` and tells it where the remote server is.                                |
| `dev-containers.md`                 | The dev container documentation for this build.                                          |

## Installing Zed

Run `ZedDevContainerPreviewSetup-x64.exe`. Windows SmartScreen may warn about it because it is unsigned. It installs the preview for your user, without administrator rights, in `%LOCALAPPDATA%\Programs\Zed Dev Container Preview`, and adds "Zed Dev Container Preview" to the Start menu. Running a newer installer replaces the installed preview, and "Installed apps" in the Windows settings removes it.

## Starting Zed from the archive

1. Extract the archive to a folder of your choice.
2. Run `start-zed.cmd`. Windows SmartScreen may warn about `zed.exe` because it is unsigned.

Always start Zed through the Start menu shortcut of the installer or through `start-zed.cmd`. It sets `ZED_COPY_REMOTE_SERVER` to the remote server in this folder. Without it, this build tries to compile the remote server from source and remote connections fail.

To start it from another script or shortcut, set the variable yourself:

```bat
set "ZED_COPY_REMOTE_SERVER=C:\path\to\zed-remote-server-linux-x86_64.gz"
C:\path\to\zed.exe
```

The remote server is built for x86_64 Linux. WSL distributions, SSH hosts and containers must use that architecture.

## Opening a dev container in WSL

Requirements, inside the WSL distribution:

- Docker or Podman, usable without `sudo` by your user. Check with `docker ps` or `podman ps` in a WSL shell.
- `gunzip`, which every common distribution installs by default.

Nothing needs to be installed on Windows: neither Docker Desktop nor the dev container CLI.

Steps:

1. In Zed, run `projects: open remote` and connect to your WSL distribution, then open the project folder. The folder must contain `.devcontainer/devcontainer.json` or `.devcontainer.json`.
2. Accept the "Open in Container" prompt, or run `projects: open dev container`.

Zed's remote server in the distribution builds and starts the container with the distribution's engine. Zed then connects to the container through the WSL connection. The project is listed in the recent projects, and reopening it reconnects through WSL.

The same steps work for a project on an SSH host: connect to the host, open the project, then open the dev container.

## Choosing the container engine

Zed runs `docker` by default. Set `dev_container_engine` in your Zed settings to use another engine, by name or by full path:

```json
{
  "dev_container_engine": "podman"
}
```

The setting is read on Windows and applied on the machine that holds the project. For a project in WSL, `"podman"` means the `podman` of the WSL distribution.

`wslc` is supported for projects that are opened directly on Windows, with the limitations listed in `dev-containers.md`: no Docker Compose, no BuildKit.

## Rebuilding a container

After changing `devcontainer.json`, open the project itself (in WSL or on the SSH host, not in the container) and run `projects: rebuild dev container`, or `projects: rebuild dev container without cache`.

## Troubleshooting

- Run `zed: open log` to see the engine commands and their errors. For a project in WSL or on an SSH host, the build runs in the remote server, which keeps its own logs under `~/.local/share/zed` on that machine.
- "Docker not available": the engine is not in the `PATH` of the machine that holds the project, or `dev_container_engine` names a tool that does not exist there.
- A permission error on the Docker socket: add your user to the `docker` group in the distribution and restart it with `wsl --shutdown`.

## Building this package

The `dev_container_preview_build` workflow builds it on every push to `develop`. Download the `zed-dev-container-preview-windows-x86_64-setup` artifact from the workflow run for the installer, or `zed-dev-container-preview-windows-x86_64` for the archive. Running the workflow manually with a `release_tag` also publishes it as a prerelease.

To build it yourself:

```sh
# On Linux
rustup target add x86_64-unknown-linux-musl
CC_x86_64_unknown_linux_musl=musl-gcc cargo build --release --target x86_64-unknown-linux-musl --package remote_server
gzip --best --stdout target/x86_64-unknown-linux-musl/release/remote-server > zed-remote-server-linux-x86_64.gz
```

```sh
# On Windows
cargo build --release --package zed --package remote --features remote/build-remote-server-binary
```
