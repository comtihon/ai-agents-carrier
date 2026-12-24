use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::model::RuntimeKind;
use carrier_core::ports::{MaintenanceJob, Repository, RunStore};
use carrier_core::{json, Error, Object, Result, Value};
use carrier_net::gcp::{AccessTokens, CLOUD_PLATFORM};
use chrono::Utc;
use serde::Deserialize;

use super::helm::{Cluster, Helm, HelmCli, KubeCluster};
use super::{AgentHost, AgentHttp, HelmPolicy, HostTask, Place, Server};
use crate::model::{edit_or_insert, PvcLease, WarmPod};
use crate::ports::Binding;
use crate::runners::hash;
use crate::text::clip;

const PORT: u16 = 8000;
const ATTEMPTS: u32 = 3;
const RETRY_DELAY: Duration = Duration::from_secs(10);
/// A pod may take this long to pull its image after Helm gave up waiting.
const SLOW_START: u64 = 300;
const WARM_HOURS: i64 = 24;
/// A pod in one of these will not start by itself.
const HOPELESS: [&str; 8] = [
    "CrashLoopBackOff",
    "OOMKilled",
    "Error",
    "OOMKilling",
    "ImagePullBackOff",
    "ErrImagePull",
    "InvalidImageName",
    "Evicted",
];

/// How agents are deployed.
#[derive(Debug, Clone, Default)]
pub struct K8sConfig {
    pub namespace: String,
    /// Where pods reach carrier.
    pub callback_url: String,
    /// An existing ServiceAccount for the pods; `None` = the chart's own.
    pub service_account: Option<String>,
    /// Audience of the ServiceAccount token pods prove themselves with;
    /// `None` = they do not.
    pub identity_audience: Option<String>,
    pub policy: HelmPolicy,
}

/// Agents as Helm releases, one per task. A release is kept after its task for
/// the run's next step with the same agent.
pub struct K8sHost {
    config: K8sConfig,
    http: AgentHttp,
    /// Carrier's own access token, for registries the policy names.
    tokens: Option<Arc<dyn AccessTokens>>,
    warm: Arc<dyn Repository<WarmPod>>,
    volumes: Arc<dyn Repository<PvcLease>>,
    runs: Arc<dyn RunStore>,
    helm: Box<dyn Helm>,
    cluster: Box<dyn Cluster>,
}

fn arguments<const N: usize>(args: [&str; N]) -> Vec<String> {
    args.map(str::to_owned).to_vec()
}

/// `text` in a `--set` expression. Unescaped, a comma in a variable would set
/// further values of the chart.
fn literal(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, '\\' | ',' | '.' | '=' | '[' | ']' | '{' | '}') {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped
}

/// `agent-{agent}-{task}-{run}`, at most 44 of the 53 characters Helm allows.
/// Parallel steps with one agent get a release each. Clean-up finds a run's
/// releases by the ends of the name, which other versions share.
fn release_name(place: Place<'_>) -> String {
    if let Some(name) = place.server {
        return name.to_owned();
    }
    let plain = |c: char| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' };
    let agent: String = clip(place.agent_id, 20).chars().map(plain).collect();
    let task = hash(place.task_id);
    format!("agent-{}-{}-{}", agent.trim_matches('-'), clip(&task, 8), clip(place.run_id, 8))
}

impl K8sHost {
    pub fn new(
        config: K8sConfig,
        http: AgentHttp,
        tokens: Option<Arc<dyn AccessTokens>>,
        warm: Arc<dyn Repository<WarmPod>>,
        volumes: Arc<dyn Repository<PvcLease>>,
        runs: Arc<dyn RunStore>,
    ) -> Self {
        if config.policy.charts.is_empty() {
            tracing::warn!(
                "AGENT_HELM_CHART_ALLOWLIST is empty: agents may deploy any chart; list the charts they use"
            );
        }
        let cluster = Box::new(KubeCluster { namespace: config.namespace.clone() });
        Self { config, http, tokens, warm, volumes, runs, helm: Box::new(HelmCli), cluster }
    }

    /// Everything after `helm upgrade --install <release> <chart>`.
    fn values(&self, task: &HostTask<'_>, claim: Option<&str>) -> Vec<String> {
        let mut args = Vec::new();
        let mut set = |flag: &str, value: String| args.extend([flag.to_owned(), value]);
        let agent = task.agent;
        let (kept, dropped) = HelmPolicy::values(&agent.helm_values);
        if !dropped.is_empty() {
            let keys = dropped.join(", ");
            tracing::warn!(agent = agent.id, keys, "helm_values an agent may not set were ignored");
        }
        kept.into_iter().for_each(|value| set("--set", value));
        if let Some(account) = self.config.service_account.as_deref().filter(|a| !a.is_empty()) {
            set("--set", "serviceAccount.create=false".into());
            set("--set", format!("serviceAccount.name={account}"));
        }
        // After the agent's own values, so they cannot turn it off.
        if let Some(audience) = &self.config.identity_audience {
            set("--set", "agentIdentity.enabled=true".into());
            set("--set-string", format!("agentIdentity.audience={audience}"));
        }
        for (name, value) in &task.env {
            set("--set-string", format!("env.{}={}", literal(name), literal(value)));
        }
        set("--set", format!("env.AGENT_PORT={PORT}"));
        set("--set", format!("env.BACKEND_CALLBACK_URL={}", self.config.callback_url));
        set("--set", format!("env.RUN_ID={}", task.place.run_id));
        if let (Some(volume), Some(claim)) = (task.volume, claim) {
            volume.values(claim).into_iter().for_each(|value| set("--set-json", value));
        }
        args
    }

    async fn login(&self, chart: &str) {
        let (Some(host), Some(tokens)) = (self.config.policy.login_host(chart), &self.tokens) else { return };
        let result = async {
            let token = tokens.token(&[CLOUD_PLATFORM]).await?;
            let login = ["registry", "login", host, "--username", "oauth2accesstoken", "--password-stdin"];
            self.helm.run(arguments(login), Some(&token)).await
        };
        match result.await {
            Ok(output) if output.ok => {}
            // The deployment itself will say what it could not pull.
            Ok(_) => tracing::warn!(host, "helm could not log in to the registry"),
            Err(error) => tracing::warn!(host, %error, "helm could not log in to the registry"),
        }
    }

    /// Free a release whose `helm` was killed.
    async fn unlock(&self, release: &str) {
        let rollback = arguments(["rollback", release, "-n", &self.config.namespace, "--wait=false"]);
        if self.helm.run(rollback, None).await.is_ok_and(|output| output.ok) {
            return;
        }
        // A first installation has nothing to roll back to.
        if let Err(error) = self.cluster.unlock(release).await {
            tracing::warn!(release, %error, "could not remove a helm lock");
        }
    }

    /// Deploy; whether the pod may still be starting.
    async fn deploy(&self, release: &str, args: Vec<String>) -> Result<bool> {
        let mut attempt = 1;
        loop {
            let output = self.helm.run(args.clone(), None).await?;
            if output.ok {
                return Ok(false);
            }
            let error = output.stderr.trim();
            if error.contains("another operation") && attempt < ATTEMPTS {
                tracing::warn!(release, attempt, "helm release is locked, unlocking it");
                self.unlock(release).await;
                tokio::time::sleep(RETRY_DELAY).await;
                attempt += 1;
                continue;
            }
            if !error.contains("context deadline exceeded") {
                return Err(Error::Upstream(format!(
                    "K8sRuntime: helm upgrade failed for release '{release}':\n{error}"
                )));
            }
            let status = self.cluster.pod_status(release).await.unwrap_or_else(|error| {
                tracing::warn!(release, %error, "could not look at the pod of a slow release");
                Some("Unknown".into())
            });
            let status = status.as_deref().unwrap_or("not_found");
            if status != "not_found" && !HOPELESS.contains(&status) {
                return Ok(true);
            }
            return Err(Error::Upstream(format!(
                "K8sRuntime: helm upgrade timed out for release '{release}' and pod is in terminal state \
                 (pod_status='{status}'). Helm error: {error}"
            )));
        }
    }

    /// Charts name their Service as they like: ask the release.
    async fn service_url(&self, release: &str) -> String {
        let namespace = &self.config.namespace;
        let manifest = self.helm.run(arguments(["get", "manifest", release, "--namespace", namespace]), None).await;
        let manifest = manifest.ok().filter(|m| m.ok).map(|m| m.stdout).unwrap_or_default();
        let documents = serde_norway::Deserializer::from_str(&manifest).filter_map(|d| Value::deserialize(d).ok());
        let mut services = documents.filter(|d| d["kind"] == "Service");
        let named = services.find_map(|d| d["metadata"]["name"].as_str().filter(|n| !n.is_empty()).map(str::to_owned));
        let service = named.unwrap_or_else(|| {
            tracing::warn!(release, "no Service in the release, trying its own name");
            release.to_owned()
        });
        format!("http://{service}.{namespace}.svc.cluster.local:{PORT}")
    }

    async fn uninstall(&self, release: &str) {
        let uninstall = arguments(["uninstall", release, "-n", &self.config.namespace]);
        match self.helm.run(uninstall, None).await {
            Ok(output) if output.ok => tracing::info!(release, "agent release removed"),
            Ok(output) if output.stderr.contains("not found") => {}
            Ok(output) => tracing::warn!(release, error = output.stderr.trim(), "helm uninstall failed"),
            Err(error) => tracing::warn!(release, %error, "helm uninstall failed"),
        }
    }

    async fn lease(&self, claim: &str, task: &HostTask<'_>) -> Result<()> {
        let Some(volume) = task.volume else { return Ok(()) };
        self.cluster.create_claim(claim).await?;
        let now = Utc::now();
        let lease = PvcLease {
            id: claim.to_owned(),
            namespace: self.config.namespace.clone(),
            run_id: task.place.run_id.to_owned(),
            expires_at: now + volume.lifetime(),
            created_at: now,
        };
        // Another step of the run may keep it for longer.
        let extend = |stored: &mut PvcLease| {
            stored.expires_at = stored.expires_at.max(lease.expires_at);
            true
        };
        edit_or_insert(&*self.volumes, claim, || lease.clone(), extend).await.map(drop)
    }

    /// Remove warm pods past their time or whose run is over.
    async fn expire_warm_pods(&self) -> Result<u32> {
        let mut removed = 0;
        for pod in self.warm.list().await? {
            let run = self.runs.get(pod.run_id()).await?;
            if pod.expires_at <= Utc::now() || run.is_none_or(|run| run.status.is_terminal()) {
                // First, or a step could take the pod that is going away.
                if self.warm.delete(&pod.id).await? {
                    self.uninstall(&pod.release_name).await;
                    removed += 1;
                }
            }
        }
        Ok(removed)
    }

    async fn expire_volumes(&self) -> Result<u32> {
        let mut removed = 0;
        for lease in self.volumes.list().await?.iter().filter(|l| l.expires_at <= Utc::now()) {
            match self.cluster.delete_claim(&lease.id).await {
                Ok(()) => {
                    self.volumes.delete(&lease.id).await?;
                    removed += 1;
                }
                // Tried again on the next pass.
                Err(error) => tracing::warn!(claim = lease.id, %error, "could not delete an expired volume"),
            }
        }
        Ok(removed)
    }
}

#[async_trait]
impl AgentHost for K8sHost {
    fn kind(&self) -> RuntimeKind {
        RuntimeKind::K8s
    }

    fn callback_url(&self) -> String {
        self.config.callback_url.clone()
    }

    fn binding(&self, place: Place<'_>) -> Binding {
        if self.config.identity_audience.is_none() {
            return Binding::Bearer;
        }
        Binding::Pod { namespace: self.config.namespace.clone(), release: release_name(place) }
    }

    async fn running(&self, place: Place<'_>) -> Option<Server> {
        if place.server.is_some() {
            return None;
        }
        let pods = self.warm.list().await.ok()?;
        for pod in pods.into_iter().filter(|pod| pod.serves(place.run_id, place.agent_id)) {
            // Whoever deletes the entry has the pod: a parallel step must not
            // take it too.
            match self.warm.delete(&pod.id).await {
                Ok(true) => {}
                Ok(false) => continue,
                Err(error) => {
                    tracing::warn!(id = pod.id, %error, "could not take a warm pod");
                    return None;
                }
            }
            if self.http.is_healthy(&pod.agent_url).await {
                return Some(Server { url: pod.agent_url, name: pod.release_name });
            }
            self.uninstall(&pod.release_name).await;
        }
        None
    }

    async fn variable(&self, place: Place<'_>, name: &str) -> Option<String> {
        let release = release_name(place);
        let get = arguments(["get", "values", &release, "-n", &self.config.namespace, "-o", "json"]);
        let values = self.helm.run(get, None).await.ok().filter(|output| output.ok)?;
        let values: Value = serde_json::from_str(&values.stdout).ok()?;
        values["env"][name].as_str().map(str::to_owned)
    }

    async fn start(&self, task: HostTask<'_>) -> Result<Server> {
        let agent = task.agent;
        let chart = agent.helm_chart.as_deref().filter(|c| !c.is_empty()).ok_or_else(|| {
            Error::Invalid(format!(
                "K8sRuntime: agent '{}' has no helm_chart configured. Set helm_chart to the chart OCI ref or local path.",
                agent.id
            ))
        })?;
        if !self.config.policy.allows_chart(chart) {
            return Err(Error::Invalid(format!(
                "K8sRuntime: chart '{chart}' of agent '{}' is not in AGENT_HELM_CHART_ALLOWLIST",
                agent.id
            )));
        }
        let claim = task.volume.map(|volume| volume.claim(task.place.run_id));
        if let Some(claim) = &claim {
            self.lease(claim, &task).await?;
        }
        let release = release_name(task.place);
        let mut args = arguments(["upgrade", "--install", &release, chart, "--namespace", &self.config.namespace]);
        args.extend(arguments(["--wait", "--timeout", "300s"]));
        args.extend(self.values(&task, claim.as_deref()));
        self.login(chart).await;
        tracing::info!(release, chart, run = task.place.run_id, "deploying an agent");
        let healthy = async {
            let slow = self.deploy(&release, args).await?;
            let agent_url = self.service_url(&release).await;
            let own = task.health_timeout.unwrap_or(agent.health_timeout);
            let seconds = if slow { own.max(SLOW_START) } else { own };
            let waited = self.http.wait_healthy(&agent_url, seconds, None).await;
            waited
                .map(|()| Server { url: agent_url, name: release.clone() })
                .map_err(|e| Error::Upstream(format!("K8sRuntime: agent {e} (release '{release}')")))
        };
        let result = healthy.await;
        if result.is_err() {
            self.uninstall(&release).await;
        }
        result
    }

    async fn stop(&self, place: Place<'_>) {
        self.uninstall(&release_name(place)).await;
    }

    async fn finished(&self, place: Place<'_>, agent_url: &str) {
        let now = Utc::now();
        let release = release_name(place);
        let pod = WarmPod {
            id: WarmPod::key(place.run_id, place.agent_id, &release),
            agent_url: agent_url.to_owned(),
            release_name: release,
            created_at: now,
            expires_at: now + chrono::Duration::hours(WARM_HOURS),
        };
        if let Err(error) = self.warm.put(&pod).await {
            tracing::warn!(id = pod.id, %error, "could not keep a pod warm, removing it");
            self.stop(place).await;
        }
    }

    async fn cleanup(&self, run_id: &str) -> Result<()> {
        let filter = format!("^agent-.*-{}$", clip(run_id, 8));
        let list = arguments(["list", "-n", &self.config.namespace, "--all", "--filter", &filter, "-o", "json"]);
        let listed = self.helm.run(list, None).await?;
        if !listed.ok {
            return Err(Error::Upstream(format!("K8sRuntime: helm list failed: {}", listed.stderr.trim())));
        }
        let releases: Value = serde_json::from_str(&listed.stdout).unwrap_or_else(|_| json!([]));
        for release in releases.as_array().into_iter().flatten().filter_map(|r| r["name"].as_str()) {
            self.uninstall(release).await;
        }
        for pod in self.warm.list().await?.iter().filter(|p| p.run_id() == run_id) {
            self.warm.delete(&pod.id).await?;
        }
        Ok(())
    }
}

/// Removes pods that were kept for a next step which never came.
pub struct WarmPods(pub Arc<K8sHost>);

#[async_trait]
impl MaintenanceJob for WarmPods {
    fn name(&self) -> &'static str {
        "agents.warm_pods"
    }

    fn description(&self) -> &'static str {
        "Removes warm agent pods whose run is over or that nobody used for a day."
    }

    async fn run(&self, _: Object) -> Result<Value> {
        Ok(json!({ "removed": self.0.expire_warm_pods().await? }))
    }
}

/// Deletes volumes of runs once their time is up.
pub struct AgentVolumes(pub Arc<K8sHost>);

#[async_trait]
impl MaintenanceJob for AgentVolumes {
    fn name(&self) -> &'static str {
        "agents.volumes"
    }

    fn description(&self) -> &'static str {
        "Deletes persistent volumes of agents whose time to live is over."
    }

    async fn run(&self, _: Object) -> Result<Value> {
        Ok(json!({ "removed": self.0.expire_volumes().await? }))
    }
}

#[cfg(test)]
#[path = "k8s_tests.rs"]
mod tests;
