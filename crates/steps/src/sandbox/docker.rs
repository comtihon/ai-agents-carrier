use std::collections::HashMap;
use std::time::Duration;

use bollard::models::{ContainerCreateBody, HostConfig, Mount, MountType};
use bollard::query_parameters::{
    CreateContainerOptions, CreateImageOptionsBuilder, KillContainerOptions, LogsOptionsBuilder,
    RemoveContainerOptionsBuilder, StartContainerOptions, WaitContainerOptions,
};
use bollard::Docker;
use carrier_core::ports::{ScriptOutput, ScriptRequest};
use carrier_core::{Error, Result};
use futures::{StreamExt, TryStreamExt};

use super::payload::{self, container_command, Data, SCRATCH_DIR, WORKSPACE_DIR};
use super::{timed_out, OnDrop, SandboxConfig};

const DATA_PATH: &str = "/sandbox/stream.jsonl";
/// Not part of the script's own time: only the first script waits for it.
const PULL_TIMEOUT: Duration = Duration::from_secs(600);

/// Run a script in a throw-away container without network, capabilities or a
/// writable root. With a workspace the container keeps its network, for the
/// wrapper; the script itself is still denied sockets.
pub async fn run(config: &SandboxConfig, mut request: ScriptRequest) -> Result<ScriptOutput> {
    let dir = payload::scratch_dir()?;
    let data = payload::write_records(dir.path(), request.records.take()).await?;
    let input = payload::encode(&request, if data.is_some() { Data::File(DATA_PATH) } else { Data::None });
    payload::write_file(&dir.path().join("payload.json"), &input).await?;
    readable(dir.path())?;

    let docker = Docker::connect_with_local_defaults().map_err(unavailable)?;
    let body = container(config, &request, &dir.path().to_string_lossy());
    let container = create(&docker, body).await?;
    let _cleanup = OnDrop::new({
        let (docker, container) = (docker.clone(), container.clone());
        async move {
            let options = RemoveContainerOptionsBuilder::new().force(true).v(true).build();
            if let Err(error) = docker.remove_container(&container, Some(options)).await {
                tracing::warn!(container, %error, "cannot remove a sandbox container");
            }
        }
    });
    docker.start_container(&container, None::<StartContainerOptions>).await.map_err(unavailable)?;

    let mut exit = docker.wait_container(&container, None::<WaitContainerOptions>);
    let code = match tokio::time::timeout(request.timeout, exit.next()).await {
        Err(_) => {
            let killed = docker.kill_container(&container, None::<KillContainerOptions>).await;
            killed.unwrap_or_else(|error| tracing::debug!(container, %error, "sandbox container already ended"));
            return Err(timed_out(request.timeout));
        }
        // A non-zero exit code arrives as an error.
        Ok(Some(Err(bollard::errors::Error::DockerContainerWaitError { code, .. }))) => code,
        Ok(Some(Err(error))) => return Err(unavailable(error)),
        Ok(Some(Ok(done))) => done.status_code,
        Ok(None) => return Err(Error::Unavailable("Docker did not report the end of the script".into())),
    };
    let logs = docker.logs(&container, Some(LogsOptionsBuilder::new().stdout(true).stderr(true).build()));
    let blocks: Vec<_> = logs.try_collect().await.map_err(unavailable)?;
    let output: Vec<u8> = blocks.into_iter().flat_map(|block| block.into_bytes().to_vec()).collect();
    let output = String::from_utf8_lossy(&output);
    if code != 0 {
        return Err(payload::exited(Some(code), &output));
    }
    payload::decode(&output)
}

/// Create the container, fetching its image first when this machine has none.
async fn create(docker: &Docker, body: ContainerCreateBody) -> Result<String> {
    let image = body.image.clone().unwrap_or_default();
    match docker.create_container(None::<CreateContainerOptions>, body.clone()).await {
        Ok(created) => return Ok(created.id),
        Err(bollard::errors::Error::DockerResponseServerError { status_code: 404, .. }) => {}
        Err(error) => return Err(unavailable(error)),
    }
    pull(docker, &image).await?;
    Ok(docker.create_container(None::<CreateContainerOptions>, body).await.map_err(unavailable)?.id)
}

async fn pull(docker: &Docker, image: &str) -> Result<()> {
    tracing::info!(image, "pulling the image of the script sandbox");
    let failed = |why: String| {
        Error::Unavailable(format!(
            "the script sandbox needs the image '{image}', which is not on this machine and could not be pulled: \
             {why}. Pull it by hand, or name another one in SCRIPT_SANDBOX_IMAGE or the script"
        ))
    };
    // Without a tag Docker would fetch every tag there is.
    let name = image.rsplit('/').next().unwrap_or(image);
    let tag = if name.contains([':', '@']) { "" } else { "latest" };
    let options = CreateImageOptionsBuilder::new().from_image(image).tag(tag).build();
    let pulling = docker.create_image(Some(options), None, None).try_for_each(|_| async { Ok(()) });
    match tokio::time::timeout(PULL_TIMEOUT, pulling).await {
        Ok(pulled) => pulled.map_err(|error| failed(error.to_string())),
        Err(_) => Err(failed(format!("not done after {} s", PULL_TIMEOUT.as_secs()))),
    }
}

fn container(config: &SandboxConfig, request: &ScriptRequest, dir: &str) -> ContainerCreateBody {
    let has_workspace = request.workspace.is_some();
    // Anonymous volumes, removed with the container.
    let volumes = [WORKSPACE_DIR, SCRATCH_DIR].map(|target| Mount {
        typ: Some(MountType::VOLUME),
        target: Some(target.to_owned()),
        ..Mount::default()
    });
    ContainerCreateBody {
        image: Some(request.image.clone().unwrap_or_else(|| config.image.clone())),
        cmd: Some(container_command(has_workspace)),
        env: Some(Vec::new()),
        network_disabled: Some(!has_workspace),
        attach_stdout: Some(true),
        attach_stderr: Some(true),
        working_dir: Some("/tmp".into()),
        host_config: Some(HostConfig {
            binds: Some(vec![format!("{dir}:/sandbox:ro")]),
            readonly_rootfs: Some(true),
            tmpfs: Some(HashMap::from([("/tmp".into(), "rw,size=64m".into())])),
            memory: i64::try_from(config.memory_mb * 1024 * 1024).ok(),
            network_mode: Some(if has_workspace { "bridge" } else { "none" }.into()),
            mounts: has_workspace.then(|| volumes.to_vec()),
            cap_drop: Some(vec!["ALL".into()]),
            security_opt: Some(vec!["no-new-privileges".into()]),
            pids_limit: Some(128),
            ..HostConfig::default()
        }),
        ..ContainerCreateBody::default()
    }
}

/// The container's user is not the backend's.
#[cfg(unix)]
fn readable(dir: &std::path::Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let allow = |path: &std::path::Path, mode| std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
    let entries = std::fs::read_dir(dir).and_then(|entries| {
        entries.flatten().try_for_each(|entry| allow(&entry.path(), 0o644))?;
        allow(dir, 0o755)
    });
    entries.map_err(|e| Error::Unavailable(format!("cannot share the script's input with its container: {e}")))
}

#[cfg(not(unix))]
fn readable(_: &std::path::Path) -> Result<()> {
    Ok(())
}

fn unavailable(error: bollard::errors::Error) -> Error {
    Error::Unavailable(format!("cannot run the script in Docker: {error}"))
}

#[cfg(test)]
mod tests {
    use carrier_core::json;
    use wiremock::matchers::{method, path_regex, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    /// A Docker daemon that has no image until `pulled`.
    async fn daemon(pulled: ResponseTemplate, tag: &str) -> (MockServer, Docker) {
        let server = MockServer::start().await;
        let absent = ResponseTemplate::new(404).set_body_json(json!({"message": "No such image"}));
        let create = || Mock::given(method("POST")).and(path_regex("/containers/create$"));
        create().respond_with(absent).up_to_n_times(1).mount(&server).await;
        let created = ResponseTemplate::new(201).set_body_json(json!({"Id": "c1", "Warnings": []}));
        create().respond_with(created).mount(&server).await;
        let pull = Mock::given(method("POST")).and(path_regex("/images/create$")).and(query_param("tag", tag));
        pull.respond_with(pulled).expect(1).mount(&server).await;
        let docker = Docker::connect_with_http(&server.uri(), 5, bollard::API_DEFAULT_VERSION).unwrap();
        (server, docker)
    }

    fn of(image: &str) -> ContainerCreateBody {
        ContainerCreateBody { image: Some(image.to_owned()), ..ContainerCreateBody::default() }
    }

    #[tokio::test]
    async fn a_missing_image_is_pulled_once() {
        for (image, tag) in [("python:3.12-slim", ""), ("registry:5000/python", "latest")] {
            let progress =
                ResponseTemplate::new(200).set_body_string("{\"status\":\"Pulling\"}\n{\"status\":\"Done\"}\n");
            let (_server, docker) = daemon(progress, tag).await;
            assert_eq!(create(&docker, of(image)).await.unwrap(), "c1");
        }
    }

    #[tokio::test]
    async fn an_image_that_cannot_be_had_is_named() {
        let refused = [
            ResponseTemplate::new(404).set_body_json(json!({"message": "manifest unknown"})),
            // Docker reports what happens after it began in the stream.
            ResponseTemplate::new(200).set_body_string(
                "{\"errorDetail\":{\"message\":\"manifest unknown\"},\"error\":\"manifest unknown\"}\n",
            ),
        ];
        for answer in refused {
            let (_server, docker) = daemon(answer, "").await;
            let error = create(&docker, of("python:0")).await.unwrap_err().to_string();
            for part in ["'python:0'", "manifest unknown", "SCRIPT_SANDBOX_IMAGE"] {
                assert!(error.contains(part), "{error}");
            }
        }
    }
}
