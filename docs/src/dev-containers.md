---
title: Dev Containers - Zed
description: Open projects in dev containers with Zed. Reproducible development environments using devcontainer.json configuration.
---

# Dev Containers

Dev Containers provide a consistent, reproducible development environment by defining your project's dependencies, tools, and settings in a container configuration.

If your repository includes a `.devcontainer/devcontainer.json` file, Zed can open a project inside a development container.

## Requirements

- A container engine must be installed and available in your `PATH`: Docker, Podman or, on Windows, `wslc`. See [Container engines](#container-engines) to choose one.
- Your project must contain a `.devcontainer/devcontainer.json` directory/file.

By default Zed builds dev container images with BuildKit when the `docker buildx` plugin is available. If your Docker-compatible engine lacks an integrated BuildKit (for example, Apple Container accessed through a Docker-API bridge), set `"dev_container_use_buildkit": false` in your settings.json to use the classic Docker builder instead.

## Using Dev Containers in Zed

### Automatic prompt

When you open a project that contains the `.devcontainer/devcontainer.json` directory/file, Zed will display a prompt asking whether to open the project inside the dev container. Choosing "Open in Container" will:

1. Build the dev container image (if needed).
2. Launch the container.
3. Reopen the project connected to the container environment.

### Manual open

If you dismiss the prompt or want to reopen the project inside a container later, you can use Zed's command palette to run the "Project: Open Remote" command and select the option to open the project in a dev container.
Alternatively, you can reach for the Remote Projects modal (through the {#kb projects::OpenRemote} binding) and choose the "Connect Dev Container" option.

## Dev containers on a remote machine or in WSL

Zed can also open a dev container when the project itself lives on another machine: a server you are connected to [over SSH](./remote-development.md), or a WSL distribution on Windows.

1. Open the project on the SSH host or in the WSL distribution, as you would for regular remote development.
2. Accept the "Open in Container" prompt, or run the "Project: Open Remote" command and choose "Connect Dev Container".

The container is built and started by the container engine of the machine that holds the project, not by the machine Zed runs on.
Docker or Podman must therefore be installed and available in the `PATH` of the SSH host or WSL distribution; nothing needs to be installed locally.
Zed's remote server on that machine reads the configuration, downloads Features, builds the image and starts the container. Zed then connects to the container through the existing SSH or WSL connection.

Variables such as `${localWorkspaceFolder}` and `${localEnv:...}` refer to the machine that holds the project, and `initializeCommand` runs there.

Settings such as `dev_container_engine` and `dev_container_use_buildkit` are read from your local settings and applied to the engine of the machine that holds the project.

## Container engines

Zed runs `docker` by default. To use another engine, set `dev_container_engine` in your settings.json to the name of its command line tool, or to its full path when it is not in your `PATH`:

```json [settings]
{
  "dev_container_engine": "podman"
}
```

`"use_podman": true` is still supported and is equivalent to `"dev_container_engine": "podman"`.

Zed asks the tool which engine it is (through `<engine> -v`), so a Podman installed under another name or path behaves as Podman.

### Podman

- Zed passes `--userns=keep-id` when the container runs as a non-root user, so files in the workspace keep your ownership with rootless Podman. Set your own `--userns`, `--uidmap` or `--gidmap` in `runArgs` to override this.
- Docker Compose configurations run through `podman compose`.

### wslc

`wslc` is the container command line tool that ships with recent versions of the Windows Subsystem for Linux. Support for it is experimental. Its command line is not fully compatible with Docker's, so some of the dev container specification is not available with it:

- Docker Compose configurations (`dockerComposeFile`) are not supported.
- Images are built without BuildKit. Features are installed from a prepared build context instead of an additional build context, and `cacheFrom` is ignored.
- `init`, `privileged` and `securityOpt` are ignored when the container is created.

## Editing the dev container configuration

Run {#action projects::OpenDevContainerConfiguration} from the command palette to open the `devcontainer.json` of the project. In the window of a dev container, it opens the configuration the container was created from.

Zed does not rebuild or reload the container automatically when you modify `.devcontainer/devcontainer.json`. After changing the configuration, run one of these commands from the command palette, in the window of the container or of the project itself:

- {#action projects::RebuildDevContainer} removes the project's existing container, builds a new one and opens the project in it.
- {#action projects::RebuildDevContainerWithoutCache} does the same and builds the image without the engine's layer cache. Use it when a cached layer is stale, for example after a package repository changed.

From the window of the container, Zed first reopens the project outside of the container, in the same window, then rebuilds the container from the configuration it was created from.

Data that only lives in the removed container is lost. Volumes and the project folder are kept.

## Working in a Dev Container

Once connected, Zed operates inside the container environment for tasks, terminals, and language servers.
Files are linked from your workspace into the container according to the dev container specification.

### Forwarded ports

The ports listed in `forwardPorts` are reachable on `localhost` of the machine Zed runs on, wherever the container engine runs: on that machine, on a remote machine or in WSL.
Zed listens on the same local port and relays each connection into the container, unless the port is already served locally, as it is when the container engine publishes it there.
Ports of other Docker Compose services (`"service:port"`) are not relayed.

To forward another port while you work, run {#action projects::ForwardPort} from the command palette and enter the port.
The same command lists the forwarded ports: confirm one to open it in your browser, or stop forwarding it with {#kb menu::SecondaryConfirm}.
Ports forwarded this way last until you close the project.

The list names each port with the `label` that `portsAttributes` (or `otherPortsAttributes`) gives it, for a single port (`"3000"`) or a range (`"8000-8999"`), and opens it with its `protocol`.
The other properties of `portsAttributes` are ignored.

### SSH keys

The SSH agent of your machine is available in the container, so `git` and `ssh` there can use your keys without the keys being copied into it. Zed sets `SSH_AUTH_SOCK` for the terminals, the tasks and the git operations of the project, and relays what is asked of the agent to the one of the machine Zed runs on: the agent that `SSH_AUTH_SOCK` names, or the OpenSSH Authentication Agent service on Windows.

The agent is not forwarded when the machine has none, or when the dev container sets `SSH_AUTH_SOCK` itself in `remoteEnv`.
The lifecycle commands of `devcontainer.json`, such as `postCreateCommand`, run without the agent and without the git credentials of your machine: both are only available once Zed is connected to the container.

### Git credentials

Git in the container asks the git of your machine for the credentials of the HTTPS remotes, so the credential helper you already use, such as Git Credential Manager or the macOS keychain, serves the container too. When your machine has no credentials for a remote, git asks for them in the container as usual, and the ones you give are saved by the credential helper of your machine.

Zed configures this through the environment of the terminals, the tasks and the git operations of the project (`GIT_CONFIG_COUNT` and the variables that go with it). A dev container that sets `GIT_CONFIG_COUNT` itself in `remoteEnv` keeps its own configuration.

### GPG keys

To sign commits with GPG in the container, install GnuPG in it, for example with a Feature or in its Dockerfile. When both your machine and the container have GnuPG, Zed copies your public keys and their trust into the container, and has the GPG agent of your machine sign and decrypt for the programs of the container. Your private keys stay on your machine.

On Windows, this works with [Gpg4win](https://www.gpg4win.org), whose `gpg` and `gpgconf` must be on the `PATH`.

### Leaving the container

Run {#action projects::ReopenFolderLocally} from the command palette to reopen the project outside of its container, in the same window: on your machine, or on the SSH host or WSL distribution that runs the container.

### Closing the project

When you close the last Zed window that uses a dev container, Zed stops the container, or all the services of its Docker Compose project.
Set `"shutdownAction": "none"` in `devcontainer.json` to keep it running.
Opening the project again from the recent projects starts the container and runs its `postStartCommand` again.

Zed leaves containers it did not create as dev containers running.

## Extensions

You can specify extensions in `.devcontainer/devcontainer.json` under the "customizations" field like so:

```json
{
  ...
  "customizations": {
    "zed": {
      "extensions": ["vue", "ruby"],
    },
    "vscode": {
      ...
    },
    "codespaces": {
      ...
    },
  }
}
```

Note that extensions load for the Zed session, so these extensions will exist on your local Zed instances as well.

## Known Limitations

> **Note:** This feature is still in development.

- **Configuration changes:** Updates to `devcontainer.json` do not trigger automatic rebuilds or reloads; use the rebuild commands described in [Editing the dev container configuration](#editing-the-dev-container-configuration).

## See also

- [Remote Development](./remote-development.md) for connecting to remote servers over SSH.
- [Tasks](./tasks.md) for running commands in the integrated terminal.
