# Contract check against carrier-bridge

Runs the API module of the real web UI, carrier-bridge,
against a real `carrier` process and validates every response against the
TypeScript type the UI declares for it. With a Python environment the same
calls go to the Python server, and the differences are listed.

It is not part of `cargo test`: it needs node, a checkout of the UI and MongoDB.

## Run

```sh
git clone <carrier-bridge> /tmp/bridge && (cd /tmp/bridge && npm ci)
cargo build -p carrier-server

cd crates/server/tests/bridge
npm install
BRIDGE_DIR=/tmp/bridge \
CARRIER_BIN=../../../../target/debug/carrier \
CARRIER_TEST_MONGO_URI=mongodb://127.0.0.1:27017 \
node run.mjs
```

| Variable | |
| --- | --- |
| `BRIDGE_DIR` | Checkout of carrier-bridge with its dependencies. Use a clone of your own: `src/lib/__contract.ts` is written there and removed again. |
| `CARRIER_BIN` | The `carrier` program. |
| `CARRIER_TEST_MONGO_URI` | A MongoDB. Each server gets a database `carrier_bridge_<random>`, dropped at the end. |
| `PYTHON_BIN` | Optional: Python with the requirements of the Python server, to compare with. |
| `OUT` | Where logs, responses and model requests go. Default `out/`. |

The exit code is 1 when Rust breaks a type that Python keeps, or when the
scenario could not finish.

## Output

- `ok` / `BAD <status> <function>: <method> <path>`, with each violation of the
  type. `[in Python too]` marks one that Python has as well.
- `not called`: functions of the API module the scenario leaves out.
- `Differences from Python`: fields, types and error texts that differ. Not all
  are defects; the exit code ignores them.

`out/rust.json` and `out/python.json` hold every response.

## Files

- `scenario.mjs`: the calls, in order. A new function of the UI belongs here.
- `schemas.mjs`: JSON schemas from the types of `src/lib/api.ts`. `RAW` holds
  the types of functions that reshape the response.
- `check.mjs`: runs the scenario, validates and compares.
- `fakes.mjs`: a scripted OpenAI-compatible model and a small REST shop.
- `server.mjs`: starts and stops a server.
- `agent/`: an agent for the `local` runtime.

## Limits

- Sign-in is off, so nothing here checks who may see what.
- Python steps need the Linux sandbox and are left out.
- Google, Slack, GitHub, Sentry and typed secrets (KMS) need real services;
  only their unconfigured answers are checked.
- Downloads and the chat stream are not JSON and have no type to check.
