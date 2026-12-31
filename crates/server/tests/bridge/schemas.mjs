// What carrier-bridge expects of every response: the type argument of each
// `request<T>()` in its `src/lib/api.ts`, as a JSON schema.
import fs from "node:fs";
import path from "node:path";
import * as ts from "typescript/ast";
import { API } from "typescript/sync";
import { createGenerator } from "ts-json-schema-generator";
import { build } from "esbuild";

const REQUESTS = new Set(["request", "postWithDetail", "postFormWithDetail"]);

// Functions that read a response as `unknown` and repair it: the shape they
// look for, as TypeScript.
const RAW = {
  listStepTypes: "{ step_types: StepTypeInfo[] } | StepTypeInfo[]",
  listBrains: "{ brains: BrainEntry[]; can_configure: boolean }",
  checkBrainHealth: 'BrainHealth & { status: BrainStatus }',
  checkSentryHealth: 'SentryHealth & { status: "not_configured" | "unavailable" | "ok" }',
  checkBackendHealth: "unknown",
  // Asks through other functions of the module.
  setWorkflowEnabled: "ApiWorkflowDefinition",
};

/** `{function name: type text}` for every exported function that sends one request. */
function responseTypes(source) {
  const types = {};
  for (const node of source.statements) {
    if (!ts.isFunctionDeclaration(node) || !node.modifiers?.some((m) => m.kind === ts.SyntaxKind.AsyncKeyword)) continue;
    const name = node.name.text;
    let found = null;
    let asks = false;
    const visit = (child) => {
      if (ts.isCallExpression(child) && ts.isIdentifier(child.expression)) {
        if (REQUESTS.has(child.expression.text)) {
          asks = true;
          found ??= child.typeArguments?.[0]?.getText(source) ?? null;
        }
        if (child.expression.text === "fetch") asks = true;
      }
      // `res.json() as Promise<T>`
      if (ts.isAsExpression(child) && ts.isTypeReferenceNode(child.type) && child.type.typeName.getText(source) === "Promise") {
        found ??= child.type.typeArguments[0].getText(source);
      }
      child.forEachChild(visit);
    };
    visit(node.body);
    if (!RAW[name] && (!asks || REQUESTS.has(name))) continue;
    types[name] = RAW[name] ?? found ?? node.type?.typeArguments?.[0]?.getText(source) ?? "unknown";
  }
  return types;
}

/** `responseTypes` of a file, parsed by the compiler, which runs as its own process. */
function readResponseTypes(file) {
  const api = new API();
  try {
    const parsed = api.createSourceFileFromFile(file);
    try {
      return responseTypes(parsed.sourceFile);
    } finally {
      parsed.dispose();
    }
  } finally {
    api.close();
  }
}

/** The bridge's API module for node, and `{function: schema}` for its responses. */
export async function readBridge(bridge, out) {
  const lib = path.join(bridge, "src", "lib");
  const types = readResponseTypes(path.join(lib, "api.ts"));
  // The types are private to the module, so the aliases go into a copy of it.
  const copy = path.join(lib, "__contract.ts");
  const aliases = Object.entries(types).map(([name, type]) => `export type Response_${name} = ${type};`);
  fs.writeFileSync(copy, `${fs.readFileSync(path.join(lib, "api.ts"), "utf8")}\n${aliases.join("\n")}\n`);
  const schemas = {};
  try {
    const generator = createGenerator({
      path: copy, tsconfig: path.join(bridge, "tsconfig.json"), skipTypeCheck: true, additionalProperties: true,
    });
    for (const [name, type] of Object.entries(types)) {
      schemas[name] = type === "void" ? { "x-void": true } : generator.createSchema(`Response_${name}`);
    }
  } finally {
    fs.rmSync(copy);
  }
  fs.mkdirSync(out, { recursive: true });
  const module = path.join(out, "api.mjs");
  await build({
    entryPoints: [path.join(lib, "api.ts")], outfile: module, bundle: true, format: "esm", platform: "node", logLevel: "error",
  });
  return { module, schemas, types };
}
