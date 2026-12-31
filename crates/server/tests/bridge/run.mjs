// See README.md.
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { check, compare } from "./check.mjs";
import { startFakes } from "./fakes.mjs";
import { KNOWN, knownFor } from "./known.mjs";
import { scenario } from "./scenario.mjs";
import { readBridge } from "./schemas.mjs";
import { startCarrier } from "./server.mjs";

const need = (name) => process.env[name] ?? (() => { throw new Error(`${name} is not set, see README.md`); })();
const out = path.resolve(process.env.OUT ?? path.join(path.dirname(fileURLToPath(import.meta.url)), "out"));
fs.mkdirSync(out, { recursive: true });

const bridge = await readBridge(path.resolve(need("BRIDGE_DIR")), out);
const targets = [{ name: "rust", command: path.resolve(need("CARRIER_BIN")) }];
if (process.env.PYTHON_BIN && process.env.PYTHON_APP) targets.push({ name: "python", command: path.resolve(process.env.PYTHON_BIN), python: true });

const reports = {};
for (const target of targets) {
  const asked = [];
  const fakes = await startFakes((body) => asked.push(body));
  const carrier = await startCarrier({ ...target, mongo: need("CARRIER_TEST_MONGO_URI"), fakes, out });
  try {
    reports[target.name] = await check({ bridge, scenario, url: carrier.url, fakes });
  } finally {
    await carrier.stop();
    await fakes.stop();
    fs.writeFileSync(path.join(out, `${target.name}-model.json`), JSON.stringify(asked, null, 1));
  }
  fs.writeFileSync(path.join(out, `${target.name}.json`), JSON.stringify(reports[target.name], null, 1));
}

const { rust, python } = reports;
const inPython = new Set(python?.rows.flatMap((row) => row.problems.map((p) => `${row.name} ${row.as} ${p}`)));
const seen = new Map(KNOWN.map((entry) => [entry, 0]));
let bad = 0;
for (const row of rust.rows) {
  let fresh = 0;
  const problems = row.problems.map((p) => {
    const entry = knownFor(row.name, p);
    if (entry) {
      seen.set(entry, seen.get(entry) + 1);
      return `${p} [known]`;
    }
    if (inPython.has(`${row.name} ${row.as} ${p}`)) return `${p} [in Python too]`;
    fresh += 1;
    return p;
  });
  bad += fresh;
  console.log(`${fresh ? "BAD" : "ok "} ${row.status} ${row.name}${row.as && ` (${row.as})`}: ${row.method} ${row.path}`);
  for (const problem of problems) console.log(`      ${problem}`);
}
console.log("\nKnown disagreements (known.mjs):");
for (const [{ why, problem }, times] of seen) console.log(times ? `${String(times).padStart(4)} times: ${why}` : `not seen, remove it: ${problem}`);
console.log(`\nnot called: ${rust.uncalled.join(", ")}`);
for (const [name, report] of Object.entries(reports)) if (report.broke) console.log(`${name}: the scenario ended early: ${report.broke.stack}`);
if (python) {
  console.log("\nDifferences from Python:");
  for (const { call, what } of compare(rust, python)) console.log(`${call}\n${what.map((w) => `      ${w}`).join("\n")}`);
}
console.log(`\n${rust.rows.length} calls, ${bad} new problems, ${[...seen.values()].reduce((sum, times) => sum + times, 0)} known`);
process.exitCode = bad || rust.broke ? 1 : 0;
