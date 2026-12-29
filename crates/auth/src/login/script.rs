use std::future::Future;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use boa_engine::{js_string, Context, JsError, JsValue, Script, Source};
use carrier_core::{Error, Result, Value};
use futures::task::noop_waker;
use serde::{Deserialize, Serialize};
use tokio::sync::{oneshot, Semaphore};

use super::decision::LoginDecision;
use super::worker;

/// Limits the engine enforces itself; the wall clock is checked on top.
const MAX_LOOP_ITERATIONS: u64 = 1_000_000;
const MAX_RECURSION: usize = 256;
const MAX_STACK_VALUES: usize = 64 * 1024;
/// The interpreter recurses natively.
const THREAD_STACK_BYTES: usize = 16 * 1024 * 1024;
/// Instructions between two looks at the clock.
const BUDGET: u32 = 4096;
/// At once, per [`ScriptEngine`]. Without a process of its own, a script stuck
/// where it cannot be interrupted keeps its place.
const MAX_RUNNING: usize = 4;

/// `ctx` arrives as a string and the result leaves as one: no value of the
/// script is ever read as code, and no object crosses the boundary.
const INVOKE: &str = r#"(function () {
  if (typeof onLogin !== "function") throw new Error("onLogin is not defined");
  const result = onLogin(JSON.parse(__CTX__));
  if (result !== null && typeof result === "object" && typeof result.then === "function") {
    throw new Error("onLogin must return a value, not a promise");
  }
  return result === undefined ? "null" : JSON.stringify(result);
})()"#;

/// Runs login scripts, a few at a time.
#[derive(Debug, Clone)]
pub struct ScriptEngine {
    timeout: Duration,
    worker: Option<Arc<PathBuf>>,
    slots: Arc<Semaphore>,
}

impl ScriptEngine {
    /// `timeout`: the longest one run may take. `worker`: the program to run
    /// scripts in, see [`super::LoginConfig::worker`].
    pub fn new(timeout: Duration, worker: Option<PathBuf>) -> Self {
        Self { timeout, worker: worker.map(Arc::new), slots: Arc::new(Semaphore::new(MAX_RUNNING)) }
    }
}

/// JavaScript that defines `onLogin(ctx)`.
///
/// It runs in an embedded interpreter without network, files or modules, in a
/// fresh context each time, within time, loop and recursion limits.
#[derive(Debug, Clone)]
pub struct LoginScript {
    source: Arc<str>,
    engine: ScriptEngine,
}

/// What to evaluate after the script itself.
#[derive(Serialize, Deserialize)]
pub(super) enum Call {
    /// Whether `onLogin` is a function.
    Check,
    /// `onLogin` with this JSON.
    Run(String),
}

impl LoginScript {
    /// Load `source`. [`Error::BadRequest`] when it does not run or does not
    /// define `onLogin`; `origin` names it in the message.
    pub async fn load(source: &str, engine: &ScriptEngine, origin: &str) -> Result<Self> {
        if source.trim().is_empty() {
            return Err(Error::BadRequest(format!("{origin} is empty")));
        }
        let script = Self { source: source.into(), engine: engine.clone() };
        match script.evaluate(Call::Check).await {
            Ok(kind) if kind == "function" => Ok(script),
            Ok(_) => Err(Error::BadRequest(format!("{origin} does not define a function onLogin(ctx)"))),
            Err(error) => Err(Error::BadRequest(format!("{origin} failed to load: {error}"))),
        }
    }

    /// Evaluate `onLogin(ctx)`. The error says why there is no valid decision.
    pub async fn run(&self, ctx: &Value) -> Result<LoginDecision, String> {
        let text = self.evaluate(Call::Run(ctx.to_string())).await?;
        let value: Value = serde_json::from_str(&text).map_err(|e| format!("onLogin returned invalid JSON: {e}"))?;
        LoginDecision::parse(&value)
    }

    async fn evaluate(&self, call: Call) -> Result<String, String> {
        let ScriptEngine { timeout, worker, slots } = &self.engine;
        let timed_out = || format!("timed out after {} ms", timeout.as_millis());
        let started = Instant::now();
        let work = async {
            let slot = Arc::clone(slots).acquire_owned().await.map_err(|e| e.to_string())?;
            let left = timeout.saturating_sub(started.elapsed());
            if let Some(program) = worker {
                let _slot = slot;
                return worker::run(program, &self.source, call, left).await;
            }
            let (answer, result) = oneshot::channel();
            let spawned = on_own_thread(Arc::clone(&self.source), call, left, move |outcome| {
                let _slot = slot;
                // Nobody waits for a late answer.
                let _ = answer.send(outcome);
            });
            spawned.map_err(|e| format!("cannot start: {e}"))?;
            result.await.map_err(|_| "the script engine failed".to_owned())?
        };
        tokio::time::timeout(*timeout, work).await.unwrap_or_else(|_| Err(timed_out()))
    }
}

/// Interpret on a new thread, as that blocks and needs a deep stack, and pass
/// the answer to `done` there.
pub(super) fn on_own_thread<T: Send + 'static>(
    source: Arc<str>,
    call: Call,
    timeout: Duration,
    done: impl FnOnce(Result<String, String>) -> T + Send + 'static,
) -> std::io::Result<JoinHandle<T>> {
    let deadline = Instant::now() + timeout;
    let thread = std::thread::Builder::new().name("login-script".into()).stack_size(THREAD_STACK_BYTES);
    thread.spawn(move || {
        let answer = interpret(&source, &call, deadline);
        done(answer.unwrap_or_else(|| Err("timed out".into())))
    })
}

/// `None` = out of time.
fn interpret(source: &str, call: &Call, deadline: Instant) -> Option<Result<String, String>> {
    let mut context = Context::default();
    let limits = context.runtime_limits_mut();
    limits.set_loop_iteration_limit(MAX_LOOP_ITERATIONS);
    limits.set_recursion_limit(MAX_RECURSION);
    limits.set_stack_size_limit(MAX_STACK_VALUES);

    if let Err(error) = evaluate(source, &mut context, deadline)? {
        return Some(Err(error));
    }
    let code = match call {
        Call::Check => "typeof onLogin".to_owned(),
        // A JSON string literal is a JavaScript one.
        Call::Run(ctx) => INVOKE.replace("__CTX__", &Value::from(ctx.as_str()).to_string()),
    };
    let result = match evaluate(&code, &mut context, deadline)? {
        Ok(value) => value,
        Err(error) => return Some(Err(error)),
    };
    let text = result.as_string().map(|s| s.to_std_string_escaped());
    Some(text.ok_or_else(|| "onLogin returned a value that is not JSON-serializable".into()))
}

fn evaluate(code: &str, context: &mut Context, deadline: Instant) -> Option<Result<JsValue, String>> {
    let script = match Script::parse(Source::from_bytes(code), None, context) {
        Ok(script) => script,
        Err(error) => return Some(Err(describe(&error, context))),
    };
    let result = {
        let mut run = pin!(script.evaluate_async_with_budget(context, BUDGET));
        let waker = noop_waker();
        let mut task = TaskContext::from_waker(&waker);
        loop {
            if let Poll::Ready(result) = run.as_mut().poll(&mut task) {
                break result;
            }
            if Instant::now() >= deadline {
                return None;
            }
        }
    };
    Some(result.map_err(|error| describe(&error, context)))
}

/// The first line of the error, without a stack.
fn describe(error: &JsError, context: &mut Context) -> String {
    // A thrown object that is not an Error has only its `message`.
    let thrown = error.as_opaque().and_then(JsValue::as_object).cloned();
    let message = thrown.and_then(|o| o.get(js_string!("message"), context).ok());
    let message = message.and_then(|m| m.as_string().map(|s| s.to_std_string_escaped()));
    let text = message.filter(|m| !m.is_empty()).unwrap_or_else(|| error.to_string());
    text.lines().next().filter(|line| !line.is_empty()).unwrap_or("invalid script").to_owned()
}
