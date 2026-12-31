# Contract check against carrier-bridge

Runs the API module of the real web UI, carrier-bridge,
against a real `carrier` process and validates every response against the
TypeScript type the UI declares for it. With the old Python server at hand the
same calls go to it too, and the differences are listed.

It is not part of `cargo test`: it needs node, a checkout of the UI and MongoDB.

## In CI

The job `rust-test` of `.github/workflows/ci.yml` runs it after the Rust tests,
with the program they built and their MongoDB, so it is part of `pr-gate` and
blocks merging. The UI is checked out at a pinned commit: a change there cannot
fail a pull request here. The weekly run takes the UI's `main` instead. When that
fails, or when carrier and the UI change together, move the pin (`ref:` of the
carrier-bridge checkout) and correct what differs.

Dependabot updates the npm packages of this folder. Commit `package-lock.json`
with every change of `package.json`; osv-scanner reads it.

## Run

```sh
git clone <carrier-bridge> /tmp/bridge && (cd /tmp/bridge && npm ci --ignore-scripts)
cargo build -p carrier-server

cd crates/server/tests/bridge
npm ci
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
| `PYTHON_APP`, `PYTHON_BIN` | Optional: a checkout of `v1.2.300`, the last state of the Python server, and a Python with its requirements, to compare with. |
| `OUT` | Where logs, responses and model requests go. Default `out/`. |

The exit code is 1 when Rust breaks a type of the UI in a way that is neither in
`known.mjs` nor the same in Python, or when the scenario could not finish. A run
takes about half a minute.

## Output

- `ok` / `BAD <status> <function>: <method> <path>`, with each violation of the
  type and the value it found. `[known]` marks one that `known.mjs` lists,
  `[in Python too]` one that Python has as well; neither fails the check.
- `Known disagreements`: the entries of `known.mjs`, how often each occurred and
  why. `not seen, remove it` marks an entry that is out of date.
- `not called`: functions of the API module the scenario leaves out.
- `Differences from Python`: fields, types and error texts that differ. Not all
  are defects; the exit code ignores them.

`out/rust.json` and `out/python.json` hold every response.

## Files

- `scenario.mjs`: the calls, in order. A new function of the UI belongs here.
- `schemas.mjs`: JSON schemas from the types of `src/lib/api.ts`. `RAW` holds
  the types of functions that reshape the response.
- `known.mjs`: where carrier and the UI's types disagree today, with reasons.
  They are open findings, not exceptions for good: fix the side that is wrong
  and remove the entry.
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
