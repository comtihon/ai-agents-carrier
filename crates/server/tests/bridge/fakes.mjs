// What carrier talks to during the check: a model behind the OpenAI chat
// completions API, and a small shop behind REST.
import http from "node:http";

const read = async (request) => {
  let text = "";
  for await (const chunk of request) text += chunk;
  try { return JSON.parse(text); } catch { return text; }
};

const JOB = { id: "write", category: "execution", agent_id: "worker", title: "Write it", prompt: "do it", depends_on: [] };

/** What the model says to `body`: a text, or `{tool, args}`. */
function reply(body) {
  const text = body.messages.map((m) => (typeof m.content === "string" ? m.content : JSON.stringify(m.content ?? ""))).join("\n");
  const last = body.messages.at(-1);
  const lastText = typeof last.content === "string" ? last.content : JSON.stringify(last.content);
  const tools = (body.tools ?? []).map((t) => t.function.name);
  if (text.includes('"kind": "add_jobs"') || text.includes("add_jobs")) {
    // The dispatcher of a dynamic step: one job, then done.
    const finished = text.includes(JOB.title);
    return finished
      ? JSON.stringify({ summary: "all is done", actions: [{ kind: "finish", text: "all done" }] })
      : JSON.stringify({ summary: "one job", actions: [{ kind: "add_jobs", jobs: [JOB] }] });
  }
  if (last.role === "tool") return `The tool said: ${lastText.slice(0, 200)}`;
  if (/list your questions/i.test(lastText)) return "1. Which version?\n2. Which region?";
  if (/ask me/i.test(lastText) && tools.includes("ask_user")) return { tool: "ask_user", args: { questions: ["Which version?", "Which region?"] } };
  if (/start (\S+)/i.test(lastText)) {
    const tool = tools.find((name) => /^(run_workflow|start_workflow)$/.test(name));
    if (tool) {
      const id = /start (\S+)/i.exec(lastText)[1];
      return { tool, args: { workflow_id: id, user_request: "from the chat", request: "from the chat" } };
    }
  }
  if (/workflows/i.test(lastText) && tools.includes("list_workflows")) return { tool: "list_workflows", args: {} };
  return "Hello from the scripted model.";
}

function chunk(model, delta, finish = null) {
  return `data: ${JSON.stringify({ id: "c", object: "chat.completion.chunk", created: 1, model, choices: [{ index: 0, delta, finish_reason: finish }] })}\n\n`;
}

function complete(body, response) {
  const said = reply(body);
  const usage = { prompt_tokens: 12, completion_tokens: 5, total_tokens: 17 };
  const calls = typeof said === "string" ? null
    : [{ index: 0, id: `call_${Date.now()}`, type: "function", function: { name: said.tool, arguments: JSON.stringify(said.args) } }];
  if (body.stream) {
    response.writeHead(200, { "content-type": "text/event-stream" });
    if (calls) response.write(chunk(body.model, { role: "assistant", content: null, tool_calls: calls }));
    else for (const word of said.split(/(?<= )/)) response.write(chunk(body.model, { role: "assistant", content: word }));
    response.write(chunk(body.model, {}, calls ? "tool_calls" : "stop"));
    response.write(`data: ${JSON.stringify({ id: "c", object: "chat.completion.chunk", created: 1, model: body.model, choices: [], usage })}\n\n`);
    return response.end("data: [DONE]\n\n");
  }
  const message = { role: "assistant", content: calls ? null : said, ...(calls && { tool_calls: calls.map(({ index, ...c }) => c) }) };
  response.writeHead(200, { "content-type": "application/json" });
  response.end(JSON.stringify({
    id: "c", object: "chat.completion", created: 1, model: body.model, usage,
    choices: [{ index: 0, message, finish_reason: calls ? "tool_calls" : "stop" }],
  }));
}

const ORDERS = [1, 2, 3].map((id) => ({ id, customer: `c${id}`, total: id * 10 }));

const OPENAPI = {
  openapi: "3.0.0",
  info: { title: "Shop", version: "1" },
  paths: {
    "/orders": { get: { operationId: "listOrders", summary: "All orders", responses: { 200: { description: "ok" } } } },
    "/orders/{id}": {
      get: { operationId: "getOrder", parameters: [{ name: "id", in: "path", required: true, schema: { type: "integer" } }], responses: { 200: { description: "ok" } } },
      delete: { operationId: "deleteOrder", parameters: [{ name: "id", in: "path", required: true, schema: { type: "integer" } }], responses: { 204: { description: "gone" } } },
    },
  },
};

/** Start them on one free port. `log` gets every model request. */
export async function startFakes(log = () => {}) {
  const server = http.createServer(async (request, response) => {
    const { pathname } = new URL(request.url, "http://fake");
    const body = await read(request);
    if (pathname.endsWith("/chat/completions")) {
      log(body);
      return complete(body, response);
    }
    const json = (status, value) => {
      response.writeHead(status, { "content-type": "application/json" });
      response.end(value === undefined ? "" : JSON.stringify(value));
    };
    if (pathname === "/shop/openapi.json") {
      return json(200, { ...OPENAPI, servers: [{ url: `http://${request.headers.host}/shop` }] });
    }
    if (pathname === "/shop" || pathname === "/shop/") return json(200, { ok: true });
    if (pathname === "/shop/orders") return json(200, { items: ORDERS });
    const order = /^\/shop\/orders\/(\d+)$/.exec(pathname);
    if (order && request.method === "DELETE") return json(204);
    if (order) return json(200, ORDERS.find((o) => o.id === Number(order[1])) ?? { id: Number(order[1]) });
    return json(404, { error: `no ${pathname}` });
  });
  await new Promise((up) => server.listen(0, "127.0.0.1", up));
  const url = `http://127.0.0.1:${server.address().port}`;
  return { url, stop: () => new Promise((down) => { server.closeAllConnections(); server.close(down); }) };
}
