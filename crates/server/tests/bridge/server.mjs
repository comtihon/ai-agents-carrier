// Start a carrier for the check: the Rust program, or the Python application
// it is compared with. Both get a database of their own, dropped at the end.
import fs from "node:fs";
import net from "node:net";
import path from "node:path";
import { spawn } from "node:child_process";
import { randomBytes } from "node:crypto";
import { fileURLToPath } from "node:url";
import { MongoClient } from "mongodb";

const HERE = path.dirname(fileURLToPath(import.meta.url));
const REPOSITORY = path.resolve(HERE, "..", "..", "..", "..");
const PASSED_ON = ["SystemRoot", "PATH", "Path", "COMSPEC", "TEMP", "TMP", "HOME", "USERPROFILE", "PATHEXT"];

const freePort = () => new Promise((resolve) => {
  const probe = net.createServer().listen(0, "127.0.0.1", () => {
    const { port } = probe.address();
    probe.close(() => resolve(port));
  });
});

/** `command`: the carrier program, or a Python interpreter when `python`. */
export async function startCarrier({ command, python = false, mongo, fakes, out, port, extra = {} }) {
  port ??= await freePort();
  const database = `carrier_bridge_${randomBytes(4).toString("hex")}`;
  const url = `http://127.0.0.1:${port}`;
  const env = Object.fromEntries(PASSED_ON.filter((n) => process.env[n]).map((n) => [n, process.env[n]]));
  Object.assign(env, {
    PORT: String(port),
    BASE_URL: url,
    CHAT_ENABLED: "true",
    AGENT_CALLBACK_URL: url,
    MONGODB_URI: mongo,
    MONGODB_DATABASE: database,
    WORKFLOW_BACKEND: "mongodb",
    OAUTH_ENABLED: "false",
    INSTANCE_TAKEOVER_ENABLED: "false",
    PROXY_AUTO_UPDATE_ENABLED: "false",
    LANGCHAIN_TRACING_V2: "false",
    EGRESS_ALLOWED_INTERNAL_HOSTS: '["127.0.0.1"]',
    LLM_INTEGRATIONS: JSON.stringify([{ name: "fake", base_url: `${fakes.url}/v1`, default_model: "scripted", api_key_env: "FAKE_API_KEY" }]),
    FAKE_API_KEY: "not-a-key",
    LLM_PROVIDER: "fake",
    META_LLM_PROVIDER: "fake",
    META_LLM_MODEL: "scripted",
    AGENT_POLL_INTERVAL_SECONDS: "1",
    INTEGRATION_PACKS_PATH: path.join(REPOSITORY, "graphs", "integrations"),
    GBRAIN_URL: `${fakes.url}/brain`,
    GBRAIN_API_KEY: "not-a-key",
    LOCAL_AGENT_DIR: path.join(HERE, "agent"),
    LOCAL_AGENT_COMMAND: "node agent.mjs",
    STREAM_DIR: path.join(out, "streams", database),
    PYTHONUTF8: "1",
    ...extra,
  });
  fs.mkdirSync(env.STREAM_DIR, { recursive: true });
  const logFile = path.join(out, `${python ? "python" : "rust"}.log`);
  const log = fs.openSync(logFile, "w");
  const args = python ? ["-m", "uvicorn", "app.main:create_app", "--factory", "--host", "127.0.0.1", "--port", String(port)] : ["serve"];
  // Away from the repository, so that no `.env` is read.
  if (python) env.PYTHONPATH = path.resolve(process.env.PYTHON_APP);
  // Python starts local agents without SystemRoot, and node aborts without it.
  if (python && process.platform === "win32") env.LOCAL_AGENT_COMMAND = "cmd.exe /c agent.cmd";
  const child = spawn(command, args, { cwd: env.STREAM_DIR, env, stdio: ["ignore", log, log] });
  let ended = null;
  child.on("exit", (code) => { ended = `exit ${code}`; });
  child.on("error", (error) => { ended = String(error); });
  const stop = async () => {
    if (!ended) {
      child.kill();
      await new Promise((done) => { child.once("exit", done); setTimeout(done, 10000); });
    }
    const client = await MongoClient.connect(mongo);
    await client.db(database).dropDatabase();
    await client.close();
    fs.rmSync(env.STREAM_DIR, { recursive: true, force: true });
  };
  for (let tries = 0; ; tries += 1) {
    if (await fetch(`${url}/health`).then((r) => r.ok, () => false)) break;
    if (ended || tries > 600) {
      await stop();
      throw new Error(`carrier did not start (${ended ?? "no answer"}), see ${logFile}`);
    }
    await new Promise((next) => setTimeout(next, 100));
  }
  return { url, port, pid: child.pid, database, logFile, stop };
}
