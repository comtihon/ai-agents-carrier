// An agent for the `local` runtime. The words of its input say what it does:
// `ask first` (a question), `break` (fail), `slowly` (take a while).
import http from "node:http";

const pause = (ms) => new Promise((done) => setTimeout(done, ms));

async function work({ run_id, input, callback_url, agent_config }) {
  const base = `${callback_url.replace(/\/$/, "")}/api/v1/runs/${run_id}/agent`;
  const headers = { "content-type": "application/json" };
  if (agent_config?.callback_grant) headers.authorization = `Bearer ${agent_config.callback_grant}`;
  const send = (what, body) => fetch(`${base}/${what}`, { method: "POST", headers, body: JSON.stringify(body) });
  // Python takes the result from `/poll`.
  const finish = (output) => { result = output; return send("output", { output }); };
  const words = JSON.stringify(input);
  await send("progress", { message: "Reading the request" });
  if (/\bbreak\b/.test(words)) return finish({ error: "the agent broke" });
  if (/\bslowly\b/.test(words)) await pause(20000);
  let answer = null;
  if (/\bask first\b/.test(words)) {
    await send("question", { question: "Which colour?", options: ["red", "blue"] });
    for (;;) {
      const reply = await fetch(`${base}/input`, { headers });
      if (reply.status === 200) { answer = (await reply.json()).answer; break; }
      if (reply.status !== 408) throw new Error(`input: ${reply.status} ${await reply.text()}`);
    }
  }
  await send("progress", { message: "Writing the result" });
  return finish({ result: `done${answer ? ` in ${answer}` : ""}`, summary: "It is done", answer });
}

// Carrier may be killed without a word; do not outlive it.
setInterval(() => { try { process.kill(process.ppid, 0); } catch { process.exit(1); } }, 1000).unref();

let status = "idle";
let result = null;
http.createServer(async (request, response) => {
  let text = "";
  for await (const chunk of request) text += chunk;
  const answer = (code, body) => { response.writeHead(code, { "content-type": "application/json" }); response.end(JSON.stringify(body)); };
  if (request.url === "/start") {
    status = "running";
    work(JSON.parse(text)).then(() => { status = "done"; }, (error) => { console.error(error); status = "failed"; });
    return answer(202, { status: "started" });
  }
  if (request.url === "/terminate") {
    answer(200, { status: "terminating" });
    return setTimeout(() => process.exit(0), 50);
  }
  if (request.url === "/poll") {
    const ended = result && status !== "running";
    return answer(200, { status: ended ? "finished" : "working", outputs: ended ? [{ type: "final", content: result }] : [] });
  }
  return answer(200, { status: request.url === "/health" ? "ok" : status });
}).listen(Number(process.env.AGENT_PORT), "127.0.0.1");
