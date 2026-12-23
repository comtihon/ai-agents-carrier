use std::collections::BTreeMap;
use std::future::Future;
use std::time::Duration;

use carrier_core::ports::{ByteStream, ScriptOutput, ScriptRequest};
use carrier_core::{json, Error, Result};
use futures::TryStreamExt;
use k8s_openapi::api::core::v1::{ConfigMap, Pod};
use k8s_openapi::ByteString;
use kube::api::{Api, AttachParams, DeleteParams, LogParams, ObjectMeta, PostParams};
use kube::{Client, Resource};
use tokio::io::AsyncWriteExt;
use tokio::time::{sleep, timeout, Instant};
use uuid::Uuid;

use super::payload::{self, container_command, Data, SCRATCH_DIR, WORKSPACE_DIR};
use super::{timed_out, OnDrop, SandboxConfig};

const DATA_PATH: &str = "/data/stream.jsonl";
/// Bound of one API call: a stalled connection must not hold the step.
const CALL_TIMEOUT: Duration = Duration::from_secs(30);
/// A pod whose backend died ends by itself this long after its script's limit.
const ORPHAN_GRACE: u64 = 120;

/// Run a script in a one-shot pod without service account token, capabilities
/// or a writable root. It shares no filesystem with the backend, so a data
/// stream is written into its stdin.
pub async fn run(config: &SandboxConfig, mut request: ScriptRequest) -> Result<ScriptOutput> {
    let client = Client::try_default().await.map_err(unavailable)?;
    let pods: Api<Pod> = Api::namespaced(client.clone(), &config.namespace);
    let config_maps: Api<ConfigMap> = Api::namespaced(client, &config.namespace);
    let name = format!("script-sandbox-{}", &Uuid::new_v4().simple().to_string()[..10]);
    let records = request.records.take();
    let input = payload::encode(&request, if records.is_some() { Data::Stdin(DATA_PATH) } else { Data::None });

    let pod = pod(config, &request, &name, records.is_some())?;
    let pod = call(pods.create(&PostParams::default(), &pod)).await?;
    let _cleanup = OnDrop::new({
        let (pods, name) = (pods.clone(), name.clone());
        async move {
            if let Err(error) = call(pods.delete(&name, &DeleteParams::default().grace_period(0))).await {
                tracing::warn!(pod = name, %error, "cannot delete a sandbox pod");
            }
        }
    });
    // Owned by the pod, so it is garbage-collected with it. The pod waits for
    // the volume until this exists.
    let payload = ConfigMap {
        metadata: ObjectMeta {
            name: Some(name.clone()),
            labels: Some(BTreeMap::from([("app".into(), "script-sandbox".into())])),
            owner_references: pod.owner_ref(&()).map(|owner| vec![owner]),
            ..ObjectMeta::default()
        },
        binary_data: Some(BTreeMap::from([("payload.json".into(), ByteString(input))])),
        ..ConfigMap::default()
    };
    call(config_maps.create(&PostParams::default(), &payload)).await?;

    let deadline = Instant::now() + request.timeout;
    if let Some(records) = records {
        wait_for(&pods, &name, deadline, &["Running", "Succeeded", "Failed"]).await?.ok_or_else(|| {
            Error::Unavailable(format!(
                "sandboxed script never reached Running, so its data stream could not be delivered (waited {}s)",
                request.timeout.as_secs_f64()
            ))
        })?;
        let sent = timeout(deadline.saturating_duration_since(Instant::now()), send(&pods, &name, records)).await;
        sent.map_err(|_| timed_out(request.timeout))??;
    }
    let ended = wait_for(&pods, &name, deadline, &["Succeeded", "Failed"]).await?;
    let ended = ended.ok_or_else(|| timed_out(request.timeout))?;
    let output = logs(&pods, &name).await?;
    let (code, reason) = exit_of(&ended);
    if phase_of(&ended) == "Failed" {
        let output = if output.trim().is_empty() { reason } else { output };
        return Err(payload::exited(code, &output));
    }
    if output.trim().is_empty() {
        return Err(Error::Upstream(format!("sandboxed script finished without output ({reason})")));
    }
    payload::decode(&output)
}

fn pod(config: &SandboxConfig, request: &ScriptRequest, name: &str, has_stdin: bool) -> Result<Pod> {
    let has_workspace = request.workspace.is_some();
    let mut volumes = vec![
        json!({ "name": "payload", "configMap": { "name": name } }),
        json!({ "name": "tmp", "emptyDir": { "medium": "Memory" } }),
        // On disk: in memory it would count against the script's limit.
        json!({ "name": "data", "emptyDir": { "sizeLimit": format!("{}Mi", config.data_limit_mb) } }),
    ];
    let mut mounts = vec![
        json!({ "name": "payload", "mountPath": "/sandbox", "readOnly": true }),
        json!({ "name": "tmp", "mountPath": "/tmp" }),
        json!({ "name": "data", "mountPath": "/data" }),
    ];
    let mut disk_mb = config.data_limit_mb + 64;
    if has_workspace {
        for (volume, path) in [("workspace", WORKSPACE_DIR), ("scratch", SCRATCH_DIR)] {
            let limit = format!("{}Mi", config.workspace_limit_mb);
            volumes.push(json!({ "name": volume, "emptyDir": { "sizeLimit": limit } }));
            mounts.push(json!({ "name": volume, "mountPath": path }));
            disk_mb += config.workspace_limit_mb;
        }
    }
    let pod = json!({
        "metadata": { "name": name, "labels": { "app": "script-sandbox" } },
        "spec": {
            "restartPolicy": "Never",
            "automountServiceAccountToken": false,
            "enableServiceLinks": false,
            "activeDeadlineSeconds": request.timeout.as_secs() + ORPHAN_GRACE,
            "volumes": volumes,
            "containers": [{
                "name": "script",
                "image": request.image.as_ref().unwrap_or(&config.image),
                "command": container_command(has_workspace),
                "workingDir": "/tmp",
                "volumeMounts": mounts,
                "stdin": has_stdin,
                "stdinOnce": has_stdin,
                "resources": {
                    "limits": {
                        "memory": format!("{}Mi", config.memory_mb),
                        "cpu": "1",
                        "ephemeral-storage": format!("{disk_mb}Mi"),
                    },
                    "requests": {
                        "memory": format!("{}Mi", config.memory_mb.min(128)),
                        "cpu": "100m",
                        "ephemeral-storage": "64Mi",
                    },
                },
                "securityContext": {
                    "allowPrivilegeEscalation": false,
                    "readOnlyRootFilesystem": true,
                    "runAsNonRoot": true,
                    "runAsUser": 1000,
                    "capabilities": { "drop": ["ALL"] },
                },
            }],
        },
    });
    serde_json::from_value(pod).map_err(Error::internal)
}

/// Poll until the pod is in one of `phases`; `None` at the deadline.
async fn wait_for(pods: &Api<Pod>, name: &str, deadline: Instant, phases: &[&str]) -> Result<Option<Pod>> {
    while Instant::now() < deadline {
        let pod = call(pods.get(name)).await?;
        if phases.contains(&phase_of(&pod)) {
            return Ok(Some(pod));
        }
        sleep(Duration::from_millis(500)).await;
    }
    Ok(None)
}

/// Write the data stream; closing stdin tells the bootstrap that it ended.
async fn send(pods: &Api<Pod>, name: &str, mut records: ByteStream) -> Result<()> {
    let broken = |e: std::io::Error| Error::Unavailable(format!("sending the data stream to the script: {e}"));
    let params = AttachParams::default().stdin(true).stdout(false).stderr(false);
    let mut attached = call(pods.attach(name, &params)).await?;
    let mut stdin =
        attached.stdin().ok_or_else(|| Error::Internal("the sandbox pod was attached without stdin".into()))?;
    while let Some(block) = records.try_next().await? {
        stdin.write_all(&block).await.map_err(broken)?;
    }
    stdin.shutdown().await.map_err(broken)?;
    drop(stdin);
    attached.join().await.map_err(|e| Error::Unavailable(format!("sending the data stream to the script: {e}")))
}

/// A pod can be finished a moment before its log is readable.
async fn logs(pods: &Api<Pod>, name: &str) -> Result<String> {
    let mut output = String::new();
    for _ in 0..5 {
        output = call(pods.logs(name, &LogParams::default())).await?;
        if !output.trim().is_empty() {
            break;
        }
        sleep(Duration::from_millis(500)).await;
    }
    Ok(output)
}

fn phase_of(pod: &Pod) -> &str {
    pod.status.as_ref().and_then(|status| status.phase.as_deref()).unwrap_or("Pending")
}

/// Exit code and reason (`OOMKilled`) of the script's container.
fn exit_of(pod: &Pod) -> (Option<i64>, String) {
    let status = pod.status.as_ref();
    let container = status.and_then(|s| s.container_statuses.as_ref()).and_then(|all| all.first());
    let ended = container.and_then(|c| c.state.as_ref()).and_then(|state| state.terminated.as_ref());
    let reason = ended.and_then(|end| end.reason.clone()).or_else(|| status.and_then(|s| s.reason.clone()));
    (ended.map(|end| i64::from(end.exit_code)), reason.unwrap_or_else(|| "no reason given".into()))
}

async fn call<T>(request: impl Future<Output = kube::Result<T>>) -> Result<T> {
    match timeout(CALL_TIMEOUT, request).await {
        Ok(answer) => answer.map_err(unavailable),
        Err(_) => Err(Error::Unavailable("the Kubernetes API did not answer".into())),
    }
}

fn unavailable(error: impl std::fmt::Display) -> Error {
    Error::Unavailable(format!("cannot run the script in Kubernetes: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use carrier_core::Object;

    fn request(workspace: bool) -> ScriptRequest {
        ScriptRequest {
            code: "output = 1".into(),
            globals: Object::new(),
            records: None,
            timeout: Duration::from_secs(60),
            runtime: None,
            image: None,
            workspace: workspace.then(|| json!({"download_url": "https://x"})),
            run_id: "r".into(),
            step_id: "s".into(),
        }
    }

    #[test]
    fn the_pod_is_locked_down() {
        for workspace in [false, true] {
            let pod = json!(pod(&SandboxConfig::default(), &request(workspace), "n", true).unwrap());
            let spec = &pod["spec"];
            assert_eq!(spec["automountServiceAccountToken"], false);
            let container = &spec["containers"][0];
            assert_eq!(container["securityContext"]["readOnlyRootFilesystem"], true);
            assert_eq!(container["securityContext"]["capabilities"], json!({"drop": ["ALL"]}));
            assert_eq!(container["env"], json!(null));
            assert_eq!(container["stdinOnce"], true);
            assert_eq!(spec["volumes"].as_array().unwrap().len(), if workspace { 5 } else { 3 });
        }
    }
}
