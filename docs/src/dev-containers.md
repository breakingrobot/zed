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

Docker Compose configurations (`dockerComposeFile`) run through `docker compose`, or through the standalone `docker-compose` program when Docker lacks the Compose plugin.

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

To open another folder of your machine in its dev container, run {#action projects::OpenFolderInDevContainer} and select the folder.

### Configurations kept outside of the repository

To use a dev container with a repository that has no configuration of its own, such as one you do not maintain, keep its configuration in a folder of your machine and name that folder in your settings.json:

```json [settings]
{
  "dev_container_repository_configuration_paths": ["~/dev-container-configs"]
}
```

Place the configuration in the subfolder named after the URL of the repository's `origin` or `upstream` git remote. For `https://github.com/devcontainers/templates` or `git@github.com:devcontainers/templates.git`, that is `~/dev-container-configs/github.com/devcontainers/templates/.devcontainer/devcontainer.json`, or `.devcontainer.json` in the same folder. The folders the configuration was looked up in are listed in the Zed log (`zed: open log`).

Opening the repository in a dev container, as described in [Manual open](#manual-open), then creates the container from that configuration, and {#action projects::OpenDevContainerConfiguration} opens it. Zed suggests opening such a repository in a dev container, as it does for a repository with its own configuration. A configuration in the repository itself is used rather than this one. This applies to the projects on your machine, not to those on an SSH host or in a WSL distribution.

### Trust

Creating a dev container runs commands of the project on your machine, such as its `initializeCommand` and the build of its image. When the project is in [Restricted Mode](./worktree-trust.md), Zed asks you to trust it first, then opens it in the dev container. The project in the container is trusted as well.

### Creation log

While Zed creates a dev container, select "Show Log" to follow the output of the commands it runs, such as the build of the image and the lifecycle commands. Closing the dialog, with "Show Log" or {#kb menu::Cancel}, does not stop the creation: a notification shows that it goes on, and Zed opens the container once it is ready. To stop the creation, select "Cancel" in the dialog or in the notification: the command that is running is stopped, and what was built so far is kept for the next attempt. This also stops the command of a creation on an SSH host or in a WSL distribution. Run {#action projects::ShowDevContainerLog} from the command palette to open the log of the last dev container created on your machine. The log of a dev container created on an SSH host or in a WSL distribution holds the output of the commands that machine runs as well. Only the program and its first argument are written of the commands run on your machine, as their other arguments can hold the values of secrets.

When the creation fails, the dialog shows the error. Select "Retry" to create the container again once you have fixed the cause, "Open devcontainer.json" to open the configuration it was created from, or "Show Log" to find out what went wrong. A creation that fails after its dialog was closed offers to retry or to show the log as well.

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

Docker Compose configurations run through the `compose` command of the engine. To run them through another program, such as `docker-compose` or `podman-compose`, set `dev_container_compose` to its name or to its full path:

```json [settings]
{
  "dev_container_compose": "podman-compose"
}
```

### Podman

- Zed passes `--userns=keep-id` when the container runs as a non-root user, so files in the workspace keep your ownership with rootless Podman. Set your own `--userns`, `--uidmap` or `--gidmap` in `runArgs` to override this.
- Docker Compose configurations run through `podman compose`, unless `dev_container_compose` names another program.

### Using the engine of a WSL distribution for Windows folders

On Windows, the dev container of a folder of Windows is created by the container engine installed on Windows. To use the engine of a WSL distribution instead, name that distribution in your settings:

```json [settings]
{
  "dev_container_wsl_distro": "Ubuntu"
}
```

Opening a dev container from a folder of Windows then reopens that folder in the distribution, where it is found under `/mnt`, and creates the container there, as described in [Dev containers on a remote machine or in WSL](#dev-containers-on-a-remote-machine-or-in-wsl). Files of a Windows folder are slower to reach from a container than the files of the distribution itself.

### wslc

`wslc` is the container command line tool that ships with recent versions of the Windows Subsystem for Linux. Support for it is experimental. Its command line is not fully compatible with Docker's, so some of the dev container specification is not available with it:

- Docker Compose configurations (`dockerComposeFile`) are not supported.
- Images are built without BuildKit. Features are installed from a prepared build context instead of an additional build context, and `cacheFrom` is ignored.
- `init`, `privileged` and `securityOpt` are ignored when the container is created.

## Attaching to a running container

Run {#action projects::AttachToRunningContainer} from the command palette to open a folder of any running container, whether or not it was created as a dev container.
From a project opened over SSH or in WSL, or from the window of a container that runs there, Zed lists the containers of that machine; otherwise it lists the containers of your machine.

Zed connects as the user the container runs as and opens its working directory, or the home folder of that user when the container works in `/`. A container that was created as a dev container is opened as its `remoteUser`, in the folder its project is mounted at.

Zed lists the containers of the engine chosen in [Container engines](#container-engines).

### Configuring attached containers

Run {#action projects::OpenAttachedContainerConfiguration} from the command palette and select a running container to configure how Zed attaches to the containers of its image, or with {#kb menu::SecondaryConfirm}, to the containers of its name. In the window of an attached container, that container is selected. Zed creates the file in the `dev_containers` directory of its configuration directory when it does not exist yet, and applies it each time it attaches to such a container. The configuration of a container's name replaces the one of its image.

The file is written like `devcontainer.json`, comments included, and supports these properties:

- `workspaceFolder`: the folder to open.
- `remoteUser`: the user to connect as.
- `remoteEnv`: the environment of the terminals, tasks and language servers.
- `forwardPorts`: the ports to forward, as in [Forwarded ports](#forwarded-ports).
- `postAttachCommand`: a command to run in the container once Zed is attached, as in [Lifecycle commands](#lifecycle-commands). Zed tells you when it fails, and its output is in the Zed log (`zed: open log`).
- `customizations.zed.extensions`: the extensions to install, as in [Extensions](#extensions).

Values can refer to the environment of Zed with `${localEnv:NAME}`, and to the environment the container was created with with `${containerEnv:NAME}`. Both take a default value after the name, as in `${localEnv:NAME:default}`.

```json
{
  "workspaceFolder": "/srv/api",
  "remoteUser": "app",
  "remoteEnv": { "PATH": "${containerEnv:PATH}:/srv/api/bin" },
  "forwardPorts": [8080],
  "postAttachCommand": "make watch"
}
```

## Cloning a repository into a volume

Run {#action projects::CloneRepositoryInContainerVolume} from the command palette and enter the URL of a repository, or `owner/repository` for one on GitHub, to work on it in a container volume instead of a folder of your machine. File operations in a volume are faster than in a folder mounted from your machine, notably with Docker Desktop on macOS and Windows.

Zed clones the repository with the git credentials of your machine, opens it and builds its dev container. In a project opened on an SSH host or in a WSL distribution, or in the window of a dev container that runs there, the repository is cloned on that machine, with its git credentials, into a volume of its engine. The repository is copied into a new volume, mounted at `/workspaces` in the container, and is then edited there.

To pick the volume, run {#action projects::CloneRepositoryInNamedContainerVolume} instead, then select one of the volumes of the engine or enter the name of a new one, and the name of the folder of `/workspaces` to clone it into, which defaults to the name of the repository. A volume can hold several repositories, each in its own folder.

Zed keeps the clone in the `dev_containers/volumes` directory of its data directory, on the machine it was cloned on, to build the container from and to open the project again from your recent projects. The volume is kept when the container is removed. Rebuilding the container first replaces the clone with the files of the volume, except the ones git ignores, so it is built from the configuration as it was changed in the container.

### Exploring a volume

Run {#action projects::ExploreVolumeInDevContainer} from the command palette to look into a volume of the engine, such as one a repository was cloned into. In a project opened on an SSH host or in a WSL distribution, or in the window of a dev container that runs there, the volumes are those of the engine of that machine. Zed lists the named volumes, and opens the one you select in a container that mounts it at `/workspaces`. The container is created from the `mcr.microsoft.com/devcontainers/base:debian` image the first time, and used again the next times. Like the other containers Zed attaches to, it keeps running when you close its window.

Hover over a volume in the list to remove it. Zed asks first, since the files the volume holds are deleted with it, and removes the container the volume was explored in as well. The engine refuses to remove a volume that another container still uses.

## Managing dev containers

Run {#action projects::ShowDevContainers} from the command palette to list the dev containers of the machine of the project, running or stopped, with the folder each one was created for. Select one to open its folder in it again, starting it if it is stopped. Hover over a container to stop it, or to remove it with the changes made in it; Zed asks before removing a running container.

In a project opened on an SSH host or in a WSL distribution, or in the window of a dev container that runs there, the list holds the dev containers of that machine, and each one opens there.

## Editing the dev container configuration

Run {#action projects::OpenDevContainerConfiguration} from the command palette to open the `devcontainer.json` of the project. In the window of a dev container, it opens the configuration the container was created from.

Run {#action projects::ConfigureDevContainerFeatures} to choose the [Features](#features) of the configuration from the ones published at `ghcr.io/devcontainers/features`. The Features the configuration already has are selected: Zed adds the ones you select and removes the ones you deselect, then saves the file. When a Feature you add has options, Zed asks whether to keep their defaults or to choose each of them, as it does for the Features you add to a new configuration. The options of the Features that stay, and the Features that come from elsewhere, are left as they are.

A container only follows the changes made to `devcontainer.json` once it is rebuilt. When the configuration changes while the container is open, Zed offers to rebuild it. You can also run one of these commands from the command palette, in the window of the container or of the project itself:

- {#action projects::RebuildDevContainer} removes the project's existing container, builds a new one and opens the project in it.
- {#action projects::RebuildDevContainerWithoutCache} does the same and builds the image without the engine's layer cache. Use it when a cached layer is stale, for example after a package repository changed.

From the window of the container, Zed first reopens the project outside of the container, in the same window, then rebuilds the container from the configuration it was created from.

Data that only lives in the removed container is lost. Volumes and the project folder are kept.

## Working in a Dev Container

Once connected, Zed operates inside the container environment for tasks, terminals, and language servers.
Files are linked from your workspace into the container according to the dev container specification.

Zed installs its server in the home directory of the container user. When that directory cannot hold it, as in a container with a read-only file system or whose user has no home directory, Zed installs it in the `zed-server` volume it mounts at `/zed-server` in the dev containers it creates, and otherwise in a temporary directory that programs can run from. A configuration that mounts something else at `/zed-server` keeps its own mount.

The name of the container in the title bar opens a menu of its commands: reopen the folder locally, rebuild the container, switch to another of its configurations, forward a port, open its configuration or the log of its creation. For a container Zed attached to, the menu configures the attached container instead of rebuilding it.

### Forwarded ports

The ports listed in `forwardPorts` are reachable on `localhost` of the machine Zed runs on, wherever the container engine runs: on that machine, on a remote machine or in WSL.
Zed listens on the same local port and relays each connection into the container. When another program of your machine already listens on that port, Zed listens on another free port instead, which the list of forwarded ports and the notifications show; set `requireLocalPort` to `true` for the port in `portsAttributes` to have it forwarded on its own port only. A port that the container engine publishes on the same port of your machine is left to the engine, as is a port of another Docker Compose service.
Zed listens on `localhost` only and does not publish these ports with the container engine, so they are not reachable from other machines. To publish a port with the container engine instead, list it in `appPort`: a number publishes the port on `localhost` of the machine that runs the engine, and a string such as `"0.0.0.0:3000:3000"` is passed to the engine as it is.
A port of another Docker Compose service, written `"service:port"` (for example `"db:5432"`), is reached through the dev container and made available on the same port of `localhost`.

To forward another port while you work, run {#action projects::ForwardPort} from the command palette and enter the port.
The same command lists the forwarded ports: confirm one to open it in your browser, or stop forwarding it with {#kb menu::SecondaryConfirm}.
Ports forwarded this way last until you close the project.

Zed also forwards the ports that programs start listening on in the container, such as the development server you run in a terminal, for as long as they are listened on. They appear in the same list. The ports opened by the programs Zed starts for itself, such as language servers, are left alone.
Zed tells you when it forwards such a port, and offers to open it in your browser. The `onAutoForward` of the port in `portsAttributes` (or `otherPortsAttributes`) changes this: `"openBrowser"` opens the port in your browser right away, `"silent"` forwards it without telling you, and `"ignore"` does not forward it at all.

The list names each port with the `label` that `portsAttributes` (or `otherPortsAttributes`) gives it, for a single port (`"3000"`), a range (`"8000-8999"`) or a port of another Docker Compose service (`"db:5432"`), and opens it with its `protocol`.
Any other key of `portsAttributes` is a regular expression for the command line of the program that listens on the port (for example `".+/server\\.js"`), which applies to the ports that Zed forwards because a program listens on them. For a program of another user than the one Zed connects as, such as `root`, the pattern applies when the command line names the port.
When several keys apply to a port, each attribute comes from the first of them that sets it: the port itself, then the ranges that contain it, then the patterns that match its program. `otherPortsAttributes` apply to the ports that no key of `portsAttributes` sets an attribute for.
`"openBrowserOnce"` opens the port in your browser the first time only, and stays silent when the program listens on it again. `"openPreview"` behaves as `"openBrowser"`. `elevateIfNeeded` is ignored.

### SSH keys

The SSH agent of your machine is available in the container, so `git` and `ssh` there can use your keys without the keys being copied into it. Zed sets `SSH_AUTH_SOCK` for the terminals, the tasks and the git operations of the project, and relays what is asked of the agent to the one of the machine Zed runs on: the agent that `SSH_AUTH_SOCK` names, or the OpenSSH Authentication Agent service on Windows.

The agent is not forwarded when the machine has none, or when the dev container sets `SSH_AUTH_SOCK` itself in `remoteEnv`.
The lifecycle commands of `devcontainer.json`, such as `postCreateCommand`, and the installation of your dotfiles can use the agent and the git credentials of your machine too, for example to clone a private repository. This is not the case when the dev container runs on a remote host.

### Git credentials

Git in the container asks the git of your machine for the credentials of the HTTPS remotes, so the credential helper you already use, such as Git Credential Manager or the macOS keychain, serves the container too. When your machine has no credentials for a remote, git asks for them in the container as usual, and the ones you give are saved by the credential helper of your machine.

Zed configures this through the environment of the terminals, the tasks and the git operations of the project (`GIT_CONFIG_COUNT` and the variables that go with it). A dev container that sets `GIT_CONFIG_COUNT` itself in `remoteEnv` keeps its own configuration.

### Docker logins

When the dev container has the Docker CLI, for example with the `docker-in-docker` or `docker-outside-of-docker` Feature, Docker there asks Zed for the logins of registries, and Zed answers with those of your machine: the ones `docker login` saved in its Docker configuration or in its credential helper, such as the keychain. Pulling an image of a private registry you are logged in to on your machine works in the container without logging in again.

For this, Zed installs a credential helper, `docker-credential-zed`, in `/usr/local/bin` of the container and names it in the Docker configuration of the container user. A container that already has a Docker configuration keeps it. The helper only reads your logins: `docker login` in the container fails, so log in to the registry on your machine instead, or remove `credsStore` from the `~/.docker/config.json` of the container to log in there. Outside of the terminals and tasks of Zed, the helper tells Docker there is no login.

Set `dev_container_docker_credential_helper` to `false` in your settings to keep Zed from setting this up.

### GPG keys

To sign commits with GPG in the container, install GnuPG in it, for example with a Feature or in its Dockerfile. When both your machine and the container have GnuPG, Zed copies your public keys and their trust into the container, and has the GPG agent of your machine sign and decrypt for the programs of the container. Your private keys stay on your machine.

On Windows, this works with [Gpg4win](https://www.gpg4win.org), whose `gpg` and `gpgconf` must be on the `PATH`.

### Graphical applications

On Linux with a Wayland session, Zed mounts the Wayland socket of the machine that runs the container engine into the container and sets `WAYLAND_DISPLAY` there, so that the graphical applications you start in the container show up on your desktop. This also applies to a WSL distribution that has WSLg. A dev container that sets `WAYLAND_DISPLAY` itself in `containerEnv` is left alone. Set `dev_container_mount_wayland_socket` to `false` in your settings to keep the socket out of the containers.

The socket is mounted when the container is created, so an existing container gets it the next time it is rebuilt.

### Leaving the container

Run {#action projects::ReopenFolderLocally} from the command palette to reopen the project outside of its container, in the same window: on your machine, or on the SSH host or WSL distribution that runs the container. The project in the container is closed, so the container stops as its `shutdownAction` asks.

### Switching to another configuration

When the project has several dev container configurations, run {#action projects::SwitchDevContainer} from the command palette to open it in the container of another one. Zed reopens the project outside of its container, in the same window, then opens the configuration you select, building its container the first time.

### Closing the project

When you close the last Zed window that uses a dev container, Zed stops the container, or all the services of its Docker Compose project.
Set `"shutdownAction": "none"` in `devcontainer.json` to keep it running.
Opening the project again from the recent projects starts the container and runs its `postStartCommand` again.

Zed leaves containers it did not create as dev containers running.

## Lifecycle commands

Zed runs the lifecycle commands of `devcontainer.json`, after the ones declared by the image and by the Features it installs, in the order the specification defines: `initializeCommand` on the host, then `onCreateCommand`, `updateContentCommand`, `postCreateCommand`, `postStartCommand` and `postAttachCommand` in the container.
A command written as an object runs its named entries in parallel.
The three commands that follow the creation of the container run once in it. Zed records each one in the container when it finishes, the way the Dev Containers CLI does, so one that did not finish runs the next time you open the container, and a container that another tool created is not set up twice.
Commands run in the container get the environment of the user's shell, started the way `userEnvProbe` says (a login interactive shell by default), so tools that the shell startup files put on the `PATH` are found. `remoteEnv` overrides it.

Zed connects to the container as soon as the command named by `waitFor` has finished, which is `updateContentCommand` unless you set it.
The commands after it keep running in the background, so a `postStartCommand` that starts a long-running process does not hold up the editor. Their failures are reported in the Zed log (`zed: open log`).

## Features

When a `devcontainer-lock.json` file sits next to `devcontainer.json`, Zed installs the version of each Feature that the lockfile pins, rather than the newest version its reference matches. Zed does not write or update that file.

To have Features of your own in every dev container you open, whatever its configuration, list them in your settings.json with their options:

```json [settings]
{
  "dev_container_default_features": {
    "ghcr.io/devcontainers/features/github-cli:1": {}
  }
}
```

A Feature that the `devcontainer.json` of a project also lists keeps the version and the options the project gives it.

Zed fetches the Features of a private registry with the credentials that `docker login` saved for it: the ones in `~/.docker/config.json`, or the ones kept by the credential helper that this file names in `credHelpers` or `credsStore`, as Docker Desktop does.

## Git

When a dev container is opened, Zed copies the `~/.gitconfig` of the machine the project is on into the home directory of the container user, so that git knows who you are there. A container that already has a `~/.gitconfig` keeps its own. Set `dev_container_copy_git_config` to `false` in your settings to keep yours out of the containers.

When the folder you open is inside a git repository, Zed mounts the whole repository in the container, at `/workspaces/<name of the repository>`, and opens the folder there, so that git works in the container as it does on your machine. This does not apply to a configuration that sets `workspaceMount`, nor to Docker Compose, where the Compose file says what is mounted.

When the user of a new container does not own the files of the repository, as when that user is `root`, git would refuse to work in it. Zed then adds the repository to `safe.directory` in the git configuration of the container.

## Host requirements

When `hostRequirements` asks for a GPU (`"gpu": true`, `"gpu": "optional"`, or the cores and memory it needs), Zed gives the container all the GPUs of the machine, provided that the container engine can: Docker needs the NVIDIA Container Toolkit for that. Without it the container is created without a GPU, and Zed says so in its log when the GPU is not optional.

Zed asks the engine whether it can give GPUs to containers. Set `dev_container_gpu_availability` to tell it yourself:

```json [settings]
{
  "dev_container_gpu_availability": "all"
}
```

- `"detect"` (the default) asks the engine.
- `"all"` gives the GPUs to the containers that ask for one without asking the engine.
- `"none"` never gives them a GPU.

The `cpus`, `memory` and `storage` requirements are not checked.

## Dotfiles

Zed can install your dotfiles into every dev container you open. Name their repository in your settings.json:

```json [settings]
{
  "dev_container_dotfiles": {
    "repository": "your-name/dotfiles"
  }
}
```

`repository` is a URL that `git clone` accepts, or `owner/repository` for a repository on GitHub. The container needs `git`, and access to the repository.

Once the container is created and its `postCreateCommand` has run, Zed clones the repository to `~/dotfiles` in the container (set `target_path` to clone it elsewhere) and runs the first of `install.sh`, `install`, `bootstrap.sh`, `bootstrap`, `script/bootstrap`, `setup.sh`, `setup` and `script/setup` it contains. Set `install_command` to run another script of the repository. When the repository has none of these scripts, the files and directories at its root whose names start with a dot are linked into the home directory.

Dotfiles are installed once per container. Rebuild the container to install them again.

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

The extensions that the image or a Feature asks for the same way, in its own `customizations.zed.extensions`, are installed too.

## Known Limitations

> **Note:** This feature is still in development.

- **Configuration changes:** Updates to `devcontainer.json` are only applied when the container is rebuilt, which Zed offers to do but does not do by itself. See [Editing the dev container configuration](#editing-the-dev-container-configuration).

## See also

- [Remote Development](./remote-development.md) for connecting to remote servers over SSH.
- [Tasks](./tasks.md) for running commands in the integrated terminal.
