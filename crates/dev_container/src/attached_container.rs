use std::{collections::HashMap, path::PathBuf};

use fs::Fs;
use serde::Deserialize;
use settings::DevContainerConnection;

use crate::{
    RunningContainer,
    devcontainer_api::DevContainerError,
    devcontainer_json::{ForwardPort, LifecycleScript, ZedCustomizationsWrapper},
    devcontainer_manifest::DevContainerManifest,
};

/// What Zed applies when it attaches to a container that was not created as
/// a dev container: a subset of `devcontainer.json`.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AttachedContainerConfiguration {
    workspace_folder: Option<String>,
    remote_user: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::devcontainer_json::deserialize_environment_without_nulls"
    )]
    remote_env: Option<HashMap<String, String>>,
    forward_ports: Option<Vec<ForwardPort>>,
    post_attach_command: Option<LifecycleScript>,
    customizations: Option<ZedCustomizationsWrapper>,
}

/// Whether a configuration applies to the containers of an image, or to the
/// container of a name, which takes precedence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttachedContainerConfigurationKind {
    Image,
    Container,
}

/// Where the configuration applied when attaching to `container` is kept.
pub fn attached_container_configuration_path(
    container: &RunningContainer,
    kind: AttachedContainerConfigurationKind,
) -> PathBuf {
    let (directory, name) = match kind {
        AttachedContainerConfigurationKind::Image => ("images", &container.image),
        AttachedContainerConfigurationKind::Container => ("containers", &container.name),
    };
    let mut file_name = String::new();
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_') {
            file_name.push(char::from(byte));
        } else {
            file_name.push_str(&format!("%{byte:02X}"));
        }
    }
    paths::config_dir()
        .join("dev_containers")
        .join(directory)
        .join(format!("{file_name}.json"))
}

/// How to connect to a running container, and the folder to open in it,
/// before its configuration is applied.
#[derive(Debug, PartialEq, Eq)]
pub struct ContainerAttachTarget {
    pub connection: DevContainerConnection,
    pub workspace_folder: Option<String>,
    /// The environment the container was created with.
    pub container_environment: HashMap<String, String>,
}

/// A port to make available locally once attached: one of the container, or
/// one of another service of its Docker Compose project.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachedForwardPort {
    pub service: Option<String>,
    pub port: u16,
}

/// A container to attach to, once its configuration is applied.
#[derive(Debug, PartialEq, Eq)]
pub struct AttachedContainer {
    pub connection: DevContainerConnection,
    pub workspace_folder: Option<String>,
    pub forward_ports: Vec<AttachedForwardPort>,
    /// The program and arguments of each command to run once attached.
    pub post_attach_commands: Vec<Vec<String>>,
}

/// Applies the configuration of the container, or else of its image, to how
/// Zed attaches to it.
pub async fn attached_container(
    fs: &dyn Fs,
    container: &RunningContainer,
    target: ContainerAttachTarget,
    local_environment: &HashMap<String, String>,
) -> Result<AttachedContainer, DevContainerError> {
    let ContainerAttachTarget {
        mut connection,
        mut workspace_folder,
        container_environment,
    } = target;
    let mut configuration: Option<AttachedContainerConfiguration> = None;
    for kind in [
        AttachedContainerConfigurationKind::Container,
        AttachedContainerConfigurationKind::Image,
    ] {
        let path = attached_container_configuration_path(container, kind);
        if !fs.is_file(&path).await {
            continue;
        }
        let contents = fs.load(&path).await.map_err(|error| {
            DevContainerError::DevContainerValidationFailed(format!(
                "Failed to read {}: {error}",
                path.display()
            ))
        })?;
        let invalid = |error: serde_json_lenient::Error| {
            DevContainerError::DevContainerValidationFailed(format!(
                "Invalid configuration in {}: {error}",
                path.display()
            ))
        };
        let mut value = serde_json_lenient::from_str::<serde_json_lenient::Value>(&contents)
            .map_err(invalid)?;
        substitute_environment_variables(&mut value, local_environment, &container_environment);
        configuration = Some(serde_json_lenient::from_value(value).map_err(invalid)?);
        break;
    }
    let configuration = configuration.unwrap_or_default();

    if let Some(remote_user) = configuration.remote_user {
        connection.remote_user = remote_user;
    }
    if let Some(folder) = configuration.workspace_folder {
        workspace_folder = Some(folder);
    }
    connection
        .remote_env
        .extend(configuration.remote_env.unwrap_or_default());
    if let Some(customizations) = configuration.customizations {
        connection.extension_ids = customizations.zed.extensions;
    }
    let forward_ports = configuration
        .forward_ports
        .unwrap_or_default()
        .into_iter()
        .filter_map(|port| match port {
            ForwardPort::Number(port) => Some(AttachedForwardPort {
                service: None,
                port,
            }),
            ForwardPort::String(target) => match target.rsplit_once(':') {
                Some((service, port)) => Some(AttachedForwardPort {
                    service: (service != "localhost").then(|| service.to_string()),
                    port: port.parse().ok()?,
                }),
                None => Some(AttachedForwardPort {
                    service: None,
                    port: target.parse().ok()?,
                }),
            },
        })
        .collect();
    let post_attach_commands = configuration
        .post_attach_command
        .map(|script| script.argument_lists())
        .unwrap_or_default();
    Ok(AttachedContainer {
        connection,
        workspace_folder,
        forward_ports,
        post_attach_commands,
    })
}

fn substitute_environment_variables(
    value: &mut serde_json_lenient::Value,
    local_environment: &HashMap<String, String>,
    container_environment: &HashMap<String, String>,
) {
    let mut to_visit = vec![value];
    while let Some(value) = to_visit.pop() {
        use serde_json_lenient::Value;
        match value {
            Value::String(string) => {
                for source in ["localEnv", "env"] {
                    *string = DevContainerManifest::replace_environment_variables(
                        string,
                        source,
                        local_environment,
                    );
                }
                *string = DevContainerManifest::replace_environment_variables(
                    string,
                    "containerEnv",
                    container_environment,
                );
            }
            Value::Array(array) => to_visit.extend(array.iter_mut()),
            Value::Object(object) => to_visit.extend(object.values_mut()),
            Value::Null | Value::Bool(_) | Value::Number(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, path::Path};

    use fs::{FakeFs, Fs as _};
    use gpui::TestAppContext;
    use settings::DevContainerConnection;

    use crate::{
        AttachedContainer, AttachedContainerConfigurationKind, AttachedForwardPort,
        ContainerAttachTarget, RunningContainer, attached_container,
        attached_container_configuration_path,
    };

    fn container() -> RunningContainer {
        RunningContainer {
            id: "4f2a".to_string(),
            name: "api-server".to_string(),
            image: "ghcr.io/acme/api:1.2".to_string(),
        }
    }

    fn attached_connection() -> DevContainerConnection {
        DevContainerConnection {
            name: "api-server".to_string(),
            remote_user: "root".to_string(),
            container_id: "4f2a".to_string(),
            ..DevContainerConnection::default()
        }
    }

    fn attach_target() -> ContainerAttachTarget {
        ContainerAttachTarget {
            connection: attached_connection(),
            workspace_folder: None,
            container_environment: HashMap::from_iter([
                ("PATH".to_string(), "/usr/bin:/bin".to_string()),
                ("HOME".to_string(), "/home/app".to_string()),
            ]),
        }
    }

    #[gpui::test]
    async fn test_attaching_applies_the_configuration_of_the_image(cx: &mut TestAppContext) {
        let fs = FakeFs::new(cx.executor());
        let path = attached_container_configuration_path(
            &container(),
            AttachedContainerConfigurationKind::Image,
        );
        assert_eq!(
            path.strip_prefix(paths::config_dir()).ok(),
            Some(Path::new(
                "dev_containers/images/ghcr.io%2Facme%2Fapi%3A1.2.json"
            ))
        );
        fs.create_dir(path.parent().unwrap()).await.unwrap();
        fs.insert_file(
            &path,
            r#"{
                // Comments are allowed, as in devcontainer.json.
                "workspaceFolder": "/srv/api",
                "remoteUser": "app",
                "remoteEnv": { "RUST_LOG": "debug" },
                "forwardPorts": [8080, "9229"],
                "postAttachCommand": "make watch",
                "customizations": { "zed": { "extensions": ["toml"] } },
            }"#
            .into(),
        )
        .await;

        let attached = attached_container(
            fs.as_ref(),
            &container(),
            attach_target(),
            &HashMap::default(),
        )
        .await
        .unwrap();

        assert_eq!(
            attached,
            AttachedContainer {
                connection: DevContainerConnection {
                    remote_user: "app".to_string(),
                    remote_env: [("RUST_LOG".to_string(), "debug".to_string())].into(),
                    extension_ids: vec!["toml".to_string()],
                    ..attached_connection()
                },
                workspace_folder: Some("/srv/api".to_string()),
                forward_ports: vec![
                    AttachedForwardPort {
                        service: None,
                        port: 8080
                    },
                    AttachedForwardPort {
                        service: None,
                        port: 9229
                    },
                ],
                post_attach_commands: vec![vec![
                    "/bin/sh".to_string(),
                    "-c".to_string(),
                    "make watch".to_string()
                ]],
            }
        );
    }

    #[gpui::test]
    async fn test_attaching_forwards_the_ports_of_other_services(cx: &mut TestAppContext) {
        let fs = FakeFs::new(cx.executor());
        let path = attached_container_configuration_path(
            &container(),
            AttachedContainerConfigurationKind::Image,
        );
        fs.create_dir(path.parent().unwrap()).await.unwrap();
        fs.insert_file(
            &path,
            r#"{ "forwardPorts": [8080, "localhost:9229", "db:5432", "db"] }"#.into(),
        )
        .await;

        let attached = attached_container(
            fs.as_ref(),
            &container(),
            attach_target(),
            &HashMap::default(),
        )
        .await
        .unwrap();

        assert_eq!(
            attached.forward_ports,
            [
                AttachedForwardPort {
                    service: None,
                    port: 8080
                },
                AttachedForwardPort {
                    service: None,
                    port: 9229
                },
                AttachedForwardPort {
                    service: Some("db".to_string()),
                    port: 5432
                },
            ]
        );
    }

    #[gpui::test]
    async fn test_the_configuration_of_the_container_wins_over_the_one_of_its_image(
        cx: &mut TestAppContext,
    ) {
        let fs = FakeFs::new(cx.executor());
        for (kind, configuration) in [
            (
                AttachedContainerConfigurationKind::Image,
                r#"{ "workspaceFolder": "/srv/api", "remoteUser": "app" }"#,
            ),
            (
                AttachedContainerConfigurationKind::Container,
                r#"{ "workspaceFolder": "/srv/api-server" }"#,
            ),
        ] {
            let path = attached_container_configuration_path(&container(), kind);
            fs.create_dir(path.parent().unwrap()).await.unwrap();
            fs.insert_file(&path, configuration.into()).await;
        }

        let attached = attached_container(
            fs.as_ref(),
            &container(),
            attach_target(),
            &HashMap::default(),
        )
        .await
        .unwrap();

        assert_eq!(
            attached.workspace_folder.as_deref(),
            Some("/srv/api-server")
        );
        assert_eq!(
            attached.connection.remote_user, "root",
            "the configuration of the image is not merged in"
        );
    }

    #[gpui::test]
    async fn test_a_configuration_can_use_the_environment_of_this_machine_and_of_the_container(
        cx: &mut TestAppContext,
    ) {
        let fs = FakeFs::new(cx.executor());
        let path = attached_container_configuration_path(
            &container(),
            AttachedContainerConfigurationKind::Image,
        );
        fs.create_dir(path.parent().unwrap()).await.unwrap();
        fs.insert_file(
            &path,
            r#"{
                "workspaceFolder": "${containerEnv:HOME}/src",
                "remoteEnv": {
                    "PATH": "${containerEnv:PATH}:/tools",
                    "API_TOKEN": "${localEnv:API_TOKEN}",
                    "REGION": "${localEnv:REGION:eu-west-1}",
                    "NOT_SET": null
                }
            }"#
            .into(),
        )
        .await;

        let attached = attached_container(
            fs.as_ref(),
            &container(),
            attach_target(),
            &HashMap::from_iter([("API_TOKEN".to_string(), "s3cr3t".to_string())]),
        )
        .await
        .unwrap();

        assert_eq!(attached.workspace_folder.as_deref(), Some("/home/app/src"));
        assert_eq!(
            attached.connection.remote_env,
            [
                ("PATH".to_string(), "/usr/bin:/bin:/tools".to_string()),
                ("API_TOKEN".to_string(), "s3cr3t".to_string()),
                ("REGION".to_string(), "eu-west-1".to_string()),
            ]
            .into()
        );
    }

    #[gpui::test]
    async fn test_an_invalid_configuration_fails_the_attachment(cx: &mut TestAppContext) {
        let fs = FakeFs::new(cx.executor());
        let path = attached_container_configuration_path(
            &container(),
            AttachedContainerConfigurationKind::Image,
        );
        fs.create_dir(path.parent().unwrap()).await.unwrap();
        fs.insert_file(&path, r#"{ "forwardPorts": 8080 }"#.into())
            .await;

        let error = attached_container(
            fs.as_ref(),
            &container(),
            attach_target(),
            &HashMap::default(),
        )
        .await
        .unwrap_err();

        assert!(
            error.to_string().contains(&path.display().to_string()),
            "{error}"
        );
    }
}
