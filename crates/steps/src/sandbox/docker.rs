use std::collections::HashMap;

use bollard::models::{ContainerCreateBody, HostConfig, Mount, MountType};
use bollard::query_parameters::{
    CreateContainerOptions, KillContainerOptions, LogsOptionsBuilder, RemoveContainerOptionsBuilder,
    StartContainerOptions, WaitContainerOptions,
};
use bollard::Docker;
use carrier_core::ports::{ScriptOutput, ScriptRequest};
use carrier_core::{Error, Result};
use futures::{StreamExt, TryStreamExt};

use super::payload::{self, container_command, Data, SCRATCH_DIR, WORKSPACE_DIR};
use super::{timed_out, OnDrop, SandboxConfig};

const DATA_PATH: &str = "/sandbox/stream.jsonl";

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
    let container = docker.create_container(None::<CreateContainerOptions>, body).await.map_err(unavailable)?.id;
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
