// One call of every API function of the bridge that carrier alone can answer,
// in an order that creates what later calls need.
//
// `call(name, args, {status, as})` runs a function of the bridge's `api.ts`
// and returns the raw response body; `raw` sends what only a machine or an
// agent sends.

const GATE = [{ id: "ask", type: "human_approval", name: "Ask", interrupt_payload: { question: "Release {request}?" } }];
const get = (id, url) => ({ id, type: "http_call", name: id, url, output_key: id });

const workflows = (shop) => ({
  gate: GATE,
  steps: [
    { id: "every", type: "cron", schedule: "0 9 * * 1", timezone: "Europe/Berlin" },
    { id: "think", type: "llm", name: "Think", user_template: "{request}", output_key: "thought" },
    { id: "orders", type: "data_source", source: "shop", operation: "orders", output_key: "orders" },
    { id: "files", type: "data", selections: [{ name: "orders", from: "orders", format: "json" }, { name: "thought", from: "thought", format: "json" }] },
  ],
  questions: [
    { id: "list", type: "llm", user_template: "List your questions", output_key: "questions" },
    { id: "ask", type: "ask_context", questions_key: "questions", output_key: "answers" },
  ],
  broken: [get("first", `${shop}/orders`), get("second", `${shop}/nothing`), get("third", `${shop}/orders`)],
  agent: [{ id: "work", type: "claude-agent", agent_id: "worker", output_key: "worked" }],
  deletes: [{ id: "drop", type: "data_source", source: "shop", operation: "drop", params: { id: "1" }, output_key: "dropped" }],
  dynamic: [{
    id: "build", type: "dynamic", automation: "plan", default_agent: false,
    agent_pool: [{ agent_id: "worker", max_instances: 1, categories: ["execution"] }],
  }],
});

export async function scenario({ call, raw, until, fakes }) {
  // ─── people ───
  await call("checkBackendHealth", []);
  await call("getCurrentUser", []);
  const team = await call("createTeam", ["Blue"], { status: 201 });
  await call("listTeams", []);
  await call("renameTeam", [team.id, "Navy"]);
  await call("listUsers", []);
  await call("setTeamMember", [team.id, "nobody", "admin"], { as: "unknown user" });
  await call("listTeams", [], { as: "with a member" });
  await call("listUsers", [], { as: "with a member" });
  await call("setUserTeam", ["nobody", team.id, "member"]);
  await call("removeTeamMember", [team.id, "nobody"]);
  await call("deleteUser", ["nobody"]);
  await call("getLoginScript", []);
  await call("saveLoginScript", ["function onLogin(ctx) { return { name: 'Ann' }; }"]);
  await call("getLoginScript", [], { as: "saved" });
  await call("testLoginScript", [{ claims: { sub: "u1" }, sub: "u1" }]);
  await call("testLoginScript", [{ script: "function onLogin(ctx) { throw new Error('no'); }", claims: {} }], { as: "throws" });
  await call("saveLoginScript", [null], { as: "cleared" });

  // ─── what the editor offers ───
  await call("fetchLlmProviders", []);
  await call("listStepTypes", []);
  await call("listAgentTools", []);
  await call("listMcpIntegrations", []);
  await call("listMcpAccessPresets", []);
  await call("listConfigKeys", []);
  await call("listServiceIdentities", []);

  // ─── data sources ───
  const base_url = `${fakes.url}/shop`;
  const id = { name: "id", type: "string", required: true, description: "Order id" };
  const operations = [
    { name: "orders", method: "GET", path: "/orders", params: [], mapping: "items", description: "All orders" },
    { name: "drop", method: "DELETE", path: "/orders/{params.id}", params: [id] },
  ];
  await call("createDatasource", [{ id: "shop", name: "Shop", kind: "http", base_url, auth: { type: "bearer", token: "t0ken" }, operations, visibility: "public" }], { status: 201 });
  await call("createDatasource", [{ id: "shop", name: "Shop", base_url }], { as: "taken" });
  await call("listDatasources", []);
  await call("listDatasources", ["steps"], { as: "for a workflow" });
  await call("listDatasourceSummaries", []);
  await call("getDatasource", ["shop"]);
  await call("updateDatasource", ["shop", { name: "Shop", description: "Orders", kind: "http", base_url, auth: { type: "bearer", token: "********" }, operations, visibility: "public" }]);
  await call("probeDatasource", [{ base_url, kind: "http", auth: { type: "none" } }]);
  await call("probeDatasource", [{ base_url: "http://127.0.0.1:9/none", kind: "http" }], { as: "unreachable" });
  await call("fetchDatasourceSchema", [{ schema_url: `${base_url}/openapi.json`, kind: "http" }]);
  await call("fetchDatasourceSchema", [{ schema_url: `${base_url}/nothing.json`, kind: "http" }], { as: "missing" });
  const openapi = await (await fetch(`${base_url}/openapi.json`)).text();
  await call("uploadDatasourceSchema", [new File([openapi], "openapi.json", { type: "application/json" }), "http"]);
  await call("tryDatasourceOperation", [{ base_url, kind: "http", source_id: "shop", operations, operation: "orders", params: {} }]);
  await call("tryDatasourceOperation", [{ base_url, kind: "http", source_id: "shop", operations, operation: "drop", params: { id: "1" } }], { as: "asks first" });
  await call("tryDatasourceOperation", [{ base_url, kind: "http", source_id: "shop", operations, operation: "drop", params: { id: "1" }, confirm_destructive: true }], { as: "confirmed" });
  await call("resolveGoogleFile", ["not a link"]);
  await call("getGoogleSheetsTemplate", []);

  // ─── agents, scripts, events, pools ───
  await call("createAgent", [{
    id: "worker", name: "Worker", description: "Works", default_runtime: "local", agent_input: { system_prompt: "Work." },
    addons: [{ type: "tools", tools: { git: true } }], visibility: "public",
  }], { status: 201 });
  await call("listAgents", []);
  await call("listAgents", ["agent"], { as: "for a workflow" });
  await call("listAgentSummaries", []);
  await call("getAgent", ["worker"]);
  await call("getAgent", ["carrier-default"], { as: "built in" });
  await call("updateAgent", ["worker", { name: "Worker", description: "Works hard", default_runtime: "local", max_concurrency: 2 }]);
  await call("updateAgentAddons", ["worker", [{ type: "s3", bucket: "b", path: "out/" }]]);
  await call("listAgentConcurrency", []);
  await call("listS3AddonFiles", ["worker", "nope"], { as: "unknown run" });
  await call("updateAgentAddons", ["worker", []], { as: "none" });
  await call("createScript", [{ id: "double", name: "Double", description: "Twice", code: "output = 2", visibility: "public" }], { status: 201 });
  await call("createScript", [{ name: "Double", code: "output = 2" }], { as: "name taken" });
  await call("listScripts", []);
  await call("listScriptSummaries", []);
  await call("getScript", ["double"]);
  await call("updateScript", ["double", { name: "Double", description: null, code: "output = 4", visibility: "public" }]);
  await call("createEvent", [{ id: "placed", name: "Placed", topic: "orders", event_schema: { type: "object" } }], { status: 201 });
  await call("createEvent", [{ id: "other", name: "Placed", topic: "orders" }], { as: "name taken" });
  await call("listEvents", []);
  await call("listEventSummaries", []);
  await call("getEvent", ["placed"]);
  await call("updateEvent", ["placed", { name: "Placed", topic: "orders2" }]);
  await call("createRuntimePool", [{ id: "pool", name: "Pool", description: null, visibility: "public" }], { status: 201 });
  await call("joinRuntimePool", ["pool", "worker"], { as: "not a runner agent" });
  await call("listRuntimePools", []);
  await call("updateRuntimePool", ["pool", { name: "The pool", visibility: "public" }]);

  // ─── runners ───
  const machine = { hostname: "box", os: "linux", arch: "x64", tz: "Europe/Berlin", version: "0.5.19", agents: ["claude", "codex"], default_agent: "claude" };
  const asked = await raw("POST", "/acp/runners/enrollments", machine);
  await call("lookupRunnerEnrollment", [asked.code]);
  const approved = await call("approveRunnerEnrollment", [asked.enrollment_id, { code: asked.code, name: "Box", visibility: "public", agents: ["claude"] }]);
  const runner = approved.runner.id;
  await call("listRunners", []);
  await call("updateRunner", [runner, { name: "Box 2", agent_concurrency: { claude: 2 }, proxy_auto_update: false }]);
  const second = await call("addRunnerAgent", [runner, { acp_agent: "codex", name: "Codex" }]);
  await call("getAgent", [second.id], { as: "on a runner" });
  await call("joinRuntimePool", ["pool", second.id]);
  await call("listRuntimePools", [], { as: "with a member" });
  await call("listAgentConcurrency", [], { as: "with a runner" });
  await call("leaveRuntimePool", ["pool", second.id]);
  await call("retryRunnerUpdate", [runner], { as: "no target" });
  await call("deleteRunner", [runner]);
  const refused = await raw("POST", "/acp/runners/enrollments", machine);
  await call("denyRunnerEnrollment", [refused.enrollment_id, refused.code]);
  await call("deleteRuntimePool", ["pool"]);

  // ─── workflows ───
  for (const [workflow, steps] of Object.entries(workflows(base_url))) {
    const definition = { id: workflow, name: `The ${workflow}`, description: "", steps, ui: { positions: {} }, visibility: "public" };
    await call("createWorkflowDefinition", [definition], { as: workflow });
  }
  await call("fetchWorkflows", []);
  await call("fetchWorkflows", ["gate"], { as: "for a workflow" });
  await call("getWorkflowDefinition", ["gate"]);
  await call("getWorkflowDefinition", ["nope"], { as: "unknown" });
  await call("updateWorkflowDefinition", ["gate", { name: "Gate", description: "Asks", steps: GATE, ui: {}, brain_access: "read", use_meta_llm: false, use_storage: false }]);
  await call("setWorkflowEnabled", ["gate", false], { as: "off" });
  await call("submitWorkflow", [{ workflow_id: "gate", user_request: "x" }], { as: "disabled" });
  await call("setWorkflowEnabled", ["gate", true], { as: "on" });
  const copy = await call("duplicateWorkflow", ["gate", "Gate 2"]);
  await call("deleteWorkflowDefinition", [copy.id]);

  // ─── sharing ───
  // Only what is not public can be granted.
  await call("createDatasource", [{ id: "my-shop", name: "My shop", base_url, visibility: "private" }], { as: "private" });
  await call("createAgent", [{ id: "my-worker", name: "Mine", default_runtime: "local", visibility: "private" }], { as: "private" });
  await call("createWorkflowDefinition", [{ id: "my-gate", name: "Mine", description: "", steps: GATE, visibility: "private" }], { as: "private" });
  for (const [kind, mine] of [["datasource", "my-shop"], ["agent", "my-worker"], ["workflow", "my-gate"]]) {
    const as = kind;
    await call("listGrantCandidates", [kind, mine], { as });
    const grant = kind === "workflow"
      ? { grantee_type: "user", grantee_id: "nobody", access: "read" }
      : { grantee_type: "workflow", grantee_id: "gate", access: "read" };
    const given = await call("grantAccess", [kind, mine, grant], { as });
    await call("listGrants", [kind, mine], { as });
    if (given?.id) await call("revokeGrant", [kind, mine, given.id], { as });
  }
  await call("listDatasources", ["gate"], { as: "with a private one" });
  await call("grantAccess", ["datasource", "shop", { grantee_type: "workflow", grantee_id: "gate", access: "read" }], { as: "public" });

  // ─── runs ───
  const start = async (workflow, request = "go") => (await call("submitWorkflow", [{ workflow_id: workflow, user_request: request }], { as: workflow })).id;
  const reaches = (run, status) => until(run, (r) => r.status === status, status);

  const one = await start("gate", "1.0");
  await reaches(one, "waiting_approval");
  await call("getWorkflowRun", [one], { as: "waiting for approval" });
  await call("listWorkflowRuns", [20, 0], { as: "one waiting" });
  await call("listRunGroups", [20, 0], { as: "one waiting" });
  await call("approveWorkflowRun", [one, {}]);
  await reaches(one, "completed");
  await call("getWorkflowRun", [one], { as: "completed" });
  await call("approveWorkflowRun", [one, {}], { as: "again" });
  const two = await start("gate", "2.0");
  await reaches(two, "waiting_approval");
  await call("rejectWorkflowRun", [two, { reason: "not today" }]);
  await until(two, (r) => !["running", "waiting_approval"].includes(r.status), "rejected");
  await call("getWorkflowRun", [two], { as: "rejected" });

  const steps = await start("steps", "Say hello");
  await reaches(steps, "completed");
  await call("getWorkflowRun", [steps], { as: "all kinds of steps" });
  await call("getRunTrace", [steps]);
  await call("getRunData", [steps]);

  const questions = await start("questions");
  await reaches(questions, "waiting_approval");
  await call("getWorkflowRun", [questions], { as: "asking" });
  await call("approveWorkflowRun", [questions, { corrections: { 0: "2", 1: "eu" } }], { as: "answers" });
  await reaches(questions, "completed");
  await call("getWorkflowRun", [questions], { as: "answered" });

  const broken = await start("broken");
  await reaches(broken, "failed");
  await call("getWorkflowRun", [broken], { as: "failed" });
  await call("getRunTrace", [broken], { as: "failed" });
  await call("retryWorkflowRun", [broken]);
  await reaches(broken, "failed");
  await call("restartFromStep", [broken, "first"]);
  await reaches(broken, "failed");
  await call("getWorkflowRun", [broken], { as: "failed after a restart" });
  await call("restartFromStep", [broken, "nope"], { as: "unknown step" });
  await call("resumeWorkflowRun", [broken]);

  const agent = await start("agent", "ask first");
  await until(agent, (r) => r.pending_question, "question");
  await call("getWorkflowRun", [agent], { as: "the agent asks" });
  await call("listAgentConcurrency", [], { as: "a limited agent works" });
  await call("agentReply", [agent, "blue"]);
  await reaches(agent, "completed");
  await call("getWorkflowRun", [agent], { as: "the agent is done" });
  await call("getRunTrace", [agent], { as: "of an agent" });
  const stopped = await start("agent", "ask first");
  await until(stopped, (r) => r.pending_question, "question");
  await call("terminateWorkflowRun", [stopped]);
  await until(stopped, (r) => ["failed", "cancelled"].includes(r.status), "an end");
  await call("getWorkflowRun", [stopped], { as: "terminated" });

  const failing = await start("agent", "break it");
  await reaches(failing, "failed");
  await call("getWorkflowRun", [failing], { as: "the agent failed" });

  // ─── approvals ───
  const pendingCase = async (run) => {
    const waiting = await reaches(run, "waiting_approval");
    return waiting.interrupt_payload.case_id;
  };
  await call("listApprovals", [], { as: "after a trial" });
  const drop = await start("deletes");
  const first = await pendingCase(drop);
  await call("getWorkflowRun", [drop], { as: "waiting for a data source approval" });
  await call("listApprovals", [{ status: "pending", limit: 50 }], { as: "pending" });
  await call("listApprovals", [{ view: "summary", limit: 50 }], { as: "summary" });
  await call("countPendingApprovals", []);
  await call("getApproval", [first]);
  await call("decideApproval", [first, { approved: true, reason: "fine" }]);
  await reaches(drop, "completed");
  await call("getApproval", [first], { as: "decided" });
  await call("decideApproval", [first, { approved: false }], { as: "again" });
  await call("vetoApproval", [first]);
  await call("getApprovalHistory", [{ workflowId: "deletes", datasourceId: "shop", operation: "drop" }]);
  await call("getApprovalHistory", [{ workflowId: "deletes", datasourceId: "shop", operation: "drop", view: "summary" }], { as: "summary" });

  // ─── a dynamic step ───
  const dynamic = await start("dynamic", "build it");
  await reaches(dynamic, "waiting_approval");
  await call("getWorkflowRun", [dynamic], { as: "a plan waits" });
  await call("approveWorkflowRun", [dynamic, {}], { as: "a plan" });
  await until(dynamic, (r) => ["completed", "failed"].includes(r.status), "an end");
  await call("getWorkflowRun", [dynamic], { as: "a plan worked off" });
  await call("listWorkflowRuns", [100, 0], { as: "many" });
  await call("listWorkflowRuns", [5, 0, "gate"], { as: "of a workflow" });
  await call("listWorkflowRuns", [5, 0, undefined, ["gate", "agent"]], { as: "without some" });
  await call("listRunGroups", [20, 0], { as: "many" });

  // ─── integrations, nothing connected ───
  await call("checkBrainHealth", []);
  await call("checkSentryHealth", []);
  await call("getSentrySettings", []);
  // A typed secret needs a KMS key, which there is none of here.
  await call("saveSentrySettings", [{ org: "acme", auth_token: { value: "not-a-token" } }], { as: "with a secret" });
  await call("saveSentrySettings", [{ org: "acme" }]);
  await call("getSentrySettings", [], { as: "saved" });
  await call("deleteSentrySettings", []);
  await call("listDefaultWorkflows", ["sentry"]);
  await call("recreateDefaultWorkflows", ["sentry"]);
  await call("getGbrainSettings", []);
  await call("saveGbrainSettings", [{ url: `${fakes.url}/brain`, api_key: { value: "" }, write_namespace: "wiki/" }]);
  await call("getGbrainSettings", [], { as: "saved" });
  await call("listBrains", []);
  await call("listDefaultWorkflows", ["gbrain"]);
  await call("recreateDefaultWorkflows", ["gbrain"]);
  await call("listDefaultWorkflows", ["gbrain"], { as: "recreated" });
  await call("getTeamGbrainSettings", [team.id]);
  await call("saveTeamGbrainSettings", [team.id, { url: `${fakes.url}/brain`, api_key: { value: "" } }]);
  await call("listBrains", [], { as: "with a team" });
  await call("deleteTeamGbrainSettings", [team.id]);
  await call("deleteGbrainSettings", []);
  await call("getGitHubSettings", []);
  await call("getGitHubPolicy", []);
  const policy = {
    rules: [{
      name: "new", enabled: true, events: ["issues"], actions: ["opened"], repos: [], branches: [], conclusions: [], authors: [],
      update_types: [], pull_request: null, action: "workflow", workflow_id: "gate", dedup_window_seconds: null,
    }],
    auto_merge: { base_branches: ["main"], authors: [], update_types: [], merge_method: "squash" },
    dependabot_groups: {},
  };
  await call("saveGitHubPolicy", [policy]);
  await call("startGitHubManifest", [{ name: "carrier-test", public: false, replace: false }]);
  await call("saveGitHubSettings", [{ app_id: "1", slug: "app", private_key: { value: "nonsense" } }], { as: "bad key" });
  await call("listGitHubInstallations", []);
  await call("getGitHubInstallUrl", []);
  await call("testGitHubConnection", []);
  await call("refreshGitHubInstallation", [7]);
  await call("removeGitHubInstallation", [7]);
  await call("deleteGitHubSettings", []);

  const repo = {
    id: "defs", name: "Definitions", url: "https://127.0.0.1:9/defs.git", ref: "main", path: "", mode: "read_only", visibility: "public",
    trusted: false, prune: true, enabled: false, poll_interval_s: 300, auth: { kind: "none" },
  };
  const made = await call("createDefinitionRepo", [repo]);
  await call("listDefinitionRepos", []);
  if (made?.id) {
    await call("getDefinitionRepo", [made.id]);
    await call("updateDefinitionRepo", [made.id, { ...repo, name: "Definitions 2", auth: { kind: "token", username: "x", token: { value: "not-a-token" } } }]);
    await call("syncDefinitionRepo", [made.id]);
    await call("getDefinitionRepo", [made.id], { as: "synced" });
    await call("rotateDefinitionRepoWebhookSecret", [made.id]);
    await call("deleteDefinitionRepo", [made.id]);
  }

  // ─── the end ───
  await call("deleteEvent", ["placed"]);
  await call("deleteScript", ["double"]);
  await call("deleteAgent", ["worker"]);
  await call("deleteDatasource", ["shop"]);
  await call("deleteTeam", [team.id]);
}
