---
title: Dev Containers - Zed
description: Open projects in dev containers with Zed. Reproducible development environments using devcontainer.json configuration.
---

# Dev Containers

Dev Containers provide a consistent, reproducible development environment by defining your project's dependencies, tools, and settings in a container configuration.

If your repository includes a `.devcontainer/devcontainer.json` file, Zed can open a project inside a development container.

## Requirements

- Docker or Podman must be installed and available in your `PATH`. If you use `podman`, you must set the `use_podman` setting in your Zed settings.json to true.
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

## Editing the dev container configuration

If you modify `.devcontainer/devcontainer.json`, Zed does not currently rebuild or reload the container automatically. After changing configuration:

- Remove the existing container manually (e.g., via `docker rm -f <container>`).
- Reopen the project in the container.

## Working in a Dev Container

Once connected, Zed operates inside the container environment for tasks, terminals, and language servers.
Files are linked from your workspace into the container according to the dev container specification.

## Lifecycle commands

Zed runs the lifecycle commands of `devcontainer.json`, after the ones declared by the image and by the Features it installs, in the order the specification defines: `initializeCommand` on the host, then `onCreateCommand`, `updateContentCommand`, `postCreateCommand`, `postStartCommand` and `postAttachCommand` in the container.
A command written as an object runs its named entries in parallel.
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

When a dev container is opened, Zed copies the `~/.gitconfig` of the machine the project is on into the home directory of the container user, so that git knows who you are there. A container that already has a `~/.gitconfig` keeps its own.

## Host requirements

When `hostRequirements` asks for a GPU (`"gpu": true`, `"gpu": "optional"`, or the cores and memory it needs), Zed gives the container all the GPUs of the machine, provided that the container engine can: Docker needs the NVIDIA Container Toolkit for that. Without it the container is created without a GPU, and Zed says so in its log when the GPU is not optional.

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

## Known Limitations

> **Note:** This feature is still in development.

- **Configuration changes:** Updates to `devcontainer.json` do not trigger automatic rebuilds or reloads; containers must be manually restarted.

## See also

- [Remote Development](./remote-development.md) for connecting to remote servers over SSH.
- [Tasks](./tasks.md) for running commands in the integrated terminal.
