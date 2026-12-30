// Runs the scenario against one server and judges every answer.
import { pathToFileURL } from "node:url";
import Ajv from "ajv";
import formats from "ajv-formats";

/** The shape of a JSON value: `{path: set of types}`, list items merged. */
function shape(value, at = "", into = {}) {
  const type = value === null ? "null" : Array.isArray(value) ? "array" : typeof value;
  (into[at || "/"] ??= new Set()).add(type);
  if (type === "array") value.forEach((item) => shape(item, `${at}[]`, into));
  if (type === "object") for (const [key, item] of Object.entries(value)) shape(item, `${at}/${key}`, into);
  return into;
}

const flat = (shapes) => Object.fromEntries(Object.entries(shapes).map(([path, types]) => [path, [...types].sort().join("|")]));

/** The offending value, for a wrong type or a value that is not allowed. */
const is = ({ keyword, data }) => {
  if (keyword !== "type" && keyword !== "enum") return "";
  return `, is ${data !== null && typeof data === "object" ? (Array.isArray(data) ? "array" : "object") : JSON.stringify(data)}`;
};

export async function check({ bridge, scenario, url, fakes }) {
  // The bridge reads it when it is loaded.
  process.env.NEXT_PUBLIC_BACKEND_URL = url;
  const api = await import(`${pathToFileURL(bridge.module)}?${encodeURIComponent(url)}`);
  const ajv = new Ajv({ allErrors: true, verbose: true, strict: false, allowUnionTypes: true });
  formats(ajv);
  const validators = {};
  const rows = [];

  const send = globalThis.fetch;
  let answers = [];
  globalThis.fetch = async (target, options = {}) => {
    const response = await send(target, options);
    if (String(target).startsWith(url)) {
      const text = await response.clone().text();
      let body = text;
      try { body = JSON.parse(text); } catch { /* not JSON: judged as text */ }
      answers.push({ method: options.method ?? "GET", path: String(target).slice(url.length), status: response.status, body, text });
    }
    return response;
  };

  const judge = (name, answer) => {
    const schema = bridge.schemas[name];
    if (answer.status >= 400) return typeof answer.body?.detail === "string" || Array.isArray(answer.body?.detail) ? [] : ["an error without `detail`"];
    if (schema["x-void"]) return answer.status === 204 || answer.text === "" || typeof answer.body !== "string" ? [] : ["neither empty nor JSON"];
    const valid = validators[name] ??= ajv.compile(schema);
    if (valid(answer.body)) return [];
    return [...new Set(valid.errors.map((e) => `${(e.instancePath || "/").replace(/\/\d+(?=\/|$)/g, "[]")} ${e.message}${e.params.allowedValues ? `: ${e.params.allowedValues.join(", ")}` : ""}${is(e)}`))];
  };

  const call = async (name, args, { as = "", status } = {}) => {
    answers = [];
    let failure = null;
    try { await api[name](...args); } catch (error) { failure = error; }
    const answer = answers.at(-1);
    if (!answer) throw new Error(`${name}: no answer: ${failure}`);
    const problems = judge(name, answer);
    if (status && status !== answer.status) problems.push(`status ${answer.status}, expected ${status}`);
    // The client itself could not read a good answer.
    if (failure && answer.status < 400) problems.push(`the bridge failed: ${failure.message}`);
    rows.push({ name, as, method: answer.method, path: answer.path, status: answer.status, problems, shape: flat(shape(answer.body)), body: answer.body });
    return answer.body;
  };

  const raw = async (method, path, body) => {
    const response = await send(`${url}/api/v1${path}`, { method, headers: { "content-type": "application/json" }, body: JSON.stringify(body) });
    if (!response.ok) throw new Error(`${method} ${path}: ${response.status} ${await response.text()}`);
    return response.json();
  };

  const until = async (run, holds, what) => {
    let seen;
    for (let tries = 0; tries < 300; tries += 1) {
      seen = await (await send(`${url}/api/v1/workflows/runs/${run}`)).json();
      if (holds(seen)) return seen;
      await new Promise((next) => setTimeout(next, 100));
    }
    throw new Error(`run ${run} never reached ${what}: ${seen.status} ${JSON.stringify(seen.error)}`);
  };

  let broke = null;
  try { await scenario({ call, raw, until, fakes }); } catch (error) { broke = error; } finally { globalThis.fetch = send; }
  const called = new Set(rows.map((row) => row.name));
  return { rows, broke, uncalled: Object.keys(bridge.schemas).filter((name) => !called.has(name)) };
}

/** What differs between two reports of the same scenario. */
export function compare(rust, python) {
  const key = (row) => `${row.name}${row.as && ` (${row.as})`}`;
  const theirs = new Map(python.rows.map((row) => [key(row), row]));
  const differences = [];
  for (const row of rust.rows) {
    const other = theirs.get(key(row));
    if (!other) { differences.push({ call: key(row), what: ["not reached in Python"] }); continue; }
    const what = [];
    if (row.status !== other.status) what.push(`status ${row.status}, Python ${other.status}`);
    else {
      for (const path of new Set([...Object.keys(row.shape), ...Object.keys(other.shape)])) {
        const [mine, their] = [row.shape[path] ?? "absent", other.shape[path] ?? "absent"];
        if (mine !== their) what.push(`${path}: ${mine}, Python ${their}`);
      }
      if (row.status >= 400 && JSON.stringify(row.body) !== JSON.stringify(other.body)) {
        what.push(`${JSON.stringify(row.body?.detail)}, Python ${JSON.stringify(other.body?.detail)}`);
      }
    }
    if (what.length) differences.push({ call: key(row), what });
  }
  return differences;
}
