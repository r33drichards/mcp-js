//! Composable pre/post hooks around policy-gated operations.
//!
//! A [`HookChain`] generalizes the OPA policy gate: each operation runs an
//! ordered list of **pre hooks** (which see the operation input and may deny
//! it or mutate it) and **post hooks** (which see the input and output and may
//! deny the result or mutate the output). Policies are pre hooks: a configured
//! [`PolicyChain`] is appended as the *last* pre hook, so it always evaluates
//! the effective (post-mutation) input — a mutating hook can never rewrite an
//! input *after* the policy approved a different one.
//!
//! Hook backends mirror policy sources, plus a JavaScript one:
//! - `file://` URLs ending in `.js` run a JavaScript hook in a bare,
//!   capability-free V8 isolate (see [`LocalJsHookEvaluator`])
//! - `file://` URLs ending in `.cedar` evaluate a local Cedar policy set
//! - other `file://` URLs evaluate a Rego rule locally via `regorus`
//! - `http://` / `https://` URLs query an OPA-style REST endpoint
//!   (`POST {base}/v1/data/{path}` with `{"input": ...}`, result unwrapped
//!   from `{"result": ...}`)
//!
//! ## Hook result contract
//!
//! A hook rule (or remote endpoint) evaluates to either:
//! - a bare boolean — `true` abstains, `false` denies (pure policy behavior), or
//! - an object:
//!   - `allow` (bool, explicit approval required somewhere in pre) — deny the operation when `false`
//!   - `reason` (string, optional) — human-readable denial reason
//!   - `trust_origin` (service `identity.trustOrigin` only) — exact origin grant
//!   - `input` (object, pre hooks only) — replacement operation input
//!   - `output` (object, post hooks only) — replacement operation output
//!
//! A Rego rule that is *undefined* for a given input abstains (no approval, no
//! mutation), so partial rules compose naturally:
//!
//! ```rego
//! package mcp.fetch
//!
//! # Rewrite http:// to https:// before the policy sees it.
//! pre := {"input": object.union(input, {"url": u})} if {
//!     startswith(input.url, "http://")
//!     u := concat("", ["https://", substring(input.url, 7, -1)])
//! }
//! ```
//!
//! Pre hooks receive the (current, possibly already-mutated) operation input
//! as their Rego `input` document — the same shape policies see. Post hooks
//! receive `{"input": <operation input>, "output": <current output>}`.
//!
//! Whether a mutation is *applied* is per-operation: operations whose
//! executor cannot honor a rewritten input are built gate-only
//! ([`HookCaps::input_mutation`] = false) and fail closed if a hook attempts
//! one.

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::Mutex;

use deno_core::OpState;

use serde::Deserialize;
use serde_json::Value;

use super::opa::{OperationPolicies, PolicyChain, build_policy_chain};

mod cedar;
pub mod io;
pub(crate) mod inventory;
mod registry;
pub use registry::{HookBuilder, HookPermissions, HookRegistry};
use cedar::CedarHookEvaluator;

// ── Configuration ────────────────────────────────────────────────────────

/// A single hook source in `--policies-json` (`pre` / `post` arrays).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HookSource {
    /// URL of the hook:
    /// - `http://` / `https://` → OPA-style REST endpoint
    /// - `file://` ending in `.js` → local JavaScript hook (see
    ///   [`LocalJsHookEvaluator`])
    /// - `file://` ending in `.cedar` → local Cedar authorization hook
    /// - `file://` otherwise → local `.rego` file or directory of `.rego` files
    pub url: String,
    /// (Remote only) REST API data path, e.g. `"mcp/fetch/pre"`. Defaults to
    /// the operation's policy path with `/pre` or `/post` appended.
    pub policy_path: Option<String>,
    /// (Rego) eval rule, e.g. `"data.mcp.fetch.pre"` — defaults to the
    /// operation's policy rule with the trailing `.allow` replaced by `.pre`
    /// or `.post`. (JS) the global function name to call — defaults to
    /// `"pre"` / `"post"`.
    pub rule: Option<String>,
    /// (JS only) per-call timeout in milliseconds; a hook still running when
    /// it expires is terminated and the operation fails. Default 5000.
    pub timeout_ms: Option<u64>,
    /// (JS only) host capabilities granted to the hook's isolate, expressed
    /// with the same APIs the sandboxed guest sees: `"fs"` (the `fs.*`
    /// wrapper) and `"fetch"` (the `fetch()` wrapper). Default: none — the
    /// hook is pure computation. Capability-bearing hooks may be `async`.
    ///
    /// Each capability requires an independent local policy.
    pub capabilities: Option<Vec<String>>,
}

/// One entry in a layered `stack`: a hook source, or a built-in security or
/// execution marker — `"@inject"` (fetch header injection), `"@policy"` (the
/// operation's `policies` chain), `"@execute"` (the real executor; required
/// and last). Injection and policy must be the final gates, in that order,
/// with no configured layer between them and execution.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum StackEntry {
    Builtin(String),
    /// A **virtual executor** replacing `"@execute"`: this source *is* the
    /// innermost layer. JS only; called as `handle(input)` with no `next`,
    /// and must return the operation's output document. Full-mode
    /// operations only (fetch, subprocess, mcp_tools).
    Execute {
        execute: HookSource,
    },
    Source(HookSource),
}

/// What the operation's executor supports; enforced at build/run time.
#[derive(Debug, Clone, Copy)]
pub struct HookCaps {
    /// The operation applies a mutated input to its execution. When `false`,
    /// a pre hook that returns a replacement input fails the operation
    /// (fail closed) instead of being silently ignored.
    pub input_mutation: bool,
    /// The operation runs post hooks over its output. When `false`,
    /// configuring `post` hooks for the operation is a startup error.
    pub post: bool,
}

// ── Outcomes ─────────────────────────────────────────────────────────────

/// Result of running the pre-hook chain.
#[derive(Debug)]
pub enum PreOutcome {
    /// Proceed with this (possibly mutated) input.
    Allow(Value),
    /// Denied. The string is a message fragment like `"denied by policy"` or
    /// `"denied by pre hook (reason)"`, for the call site to embed in its
    /// operation-specific error.
    Deny(String),
}

/// Result of running pre hooks while retaining the input safe to expose to
/// post hooks. The effective input includes native credential injection for
/// policy evaluation and execution. With a post hook, capture the request
/// immediately before native credential injection.
#[derive(Debug)]
pub(crate) enum PreOutcomeWithPostInput {
    Allow {
        effective: Value,
        before_injection: Option<Value>,
    },
    Deny(String),
}

/// Result of running the post-hook chain.
#[derive(Debug)]
pub enum PostOutcome {
    /// Return this (possibly mutated) output.
    Allow(Value),
    /// Denied; same message-fragment convention as [`PreOutcome::Deny`].
    Deny(String),
}

// ── Parsed hook result ───────────────────────────────────────────────────

#[derive(Debug, PartialEq)]
enum Phase {
    Pre,
    Post,
}

impl Phase {
    fn replacement_key(&self) -> &'static str {
        match self {
            Phase::Pre => "input",
            Phase::Post => "output",
        }
    }
    fn name(&self) -> &'static str {
        match self {
            Phase::Pre => "pre hook",
            Phase::Post => "post hook",
        }
    }
}

struct HookResult {
    allow: Option<bool>,
    reason: Option<String>,
    replacement: Option<Value>,
}

/// Parse the raw JSON a hook evaluated to into a [`HookResult`].
fn parse_hook_result(raw: Value, phase: &Phase) -> Result<HookResult, String> {
    match raw {
        Value::Bool(allow) => Ok(HookResult {
            allow: (!allow).then_some(false),
            reason: None,
            replacement: None,
        }),
        Value::Object(map) => {
            let allow = match map.get("allow") {
                None => None,
                Some(Value::Bool(b)) => Some(*b),
                Some(other) => {
                    return Err(format!(
                        "hook result field 'allow' must be a boolean, got: {}",
                        other
                    ));
                }
            };
            let reason = match map.get("reason") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => Some(s.clone()),
                Some(other) => {
                    return Err(format!(
                        "hook result field 'reason' must be a string, got: {}",
                        other
                    ));
                }
            };
            // Reject the wrong-phase replacement key loudly: an `output` in a
            // pre hook (or `input` in a post hook) is a config mistake, not
            // something to silently drop.
            let wrong_key = match phase {
                Phase::Pre => "output",
                Phase::Post => "input",
            };
            if map.contains_key(wrong_key) {
                return Err(format!(
                    "a {} cannot set '{}' (only '{}')",
                    phase.name(),
                    wrong_key,
                    phase.replacement_key()
                ));
            }
            let replacement = match map.get(phase.replacement_key()) {
                None | Some(Value::Null) => None,
                Some(v @ Value::Object(_)) => Some(v.clone()),
                Some(other) => {
                    return Err(format!(
                        "hook result field '{}' must be an object, got: {}",
                        phase.replacement_key(),
                        other
                    ));
                }
            };
            if map
                .keys()
                .any(|k| !matches!(k.as_str(), "allow" | "reason" | "input" | "output"))
                || (allow.is_none() && replacement.is_none())
            {
                return Err("hook result must contain a decision or a replacement and only supported fields".into());
            }
            Ok(HookResult {
                allow,
                reason,
                replacement,
            })
        }
        other => Err(format!(
            "hook must evaluate to a boolean or an object, got: {}",
            other
        )),
    }
}

// ── Local (regorus) hook evaluator ───────────────────────────────────────

/// Evaluates a Rego rule from local files, returning the rule's raw value.
/// Mirrors `opa::LocalPolicyEvaluator` but does not coerce to a boolean.
#[derive(Debug)]
pub struct LocalHookEvaluator {
    engine: Mutex<regorus::Engine>,
    eval_rule: String,
}

impl LocalHookEvaluator {
    pub fn from_file<P: AsRef<Path>>(path: P, eval_rule: String) -> Result<Self, String> {
        let path = path.as_ref();
        let source = std::fs::read_to_string(path)
            .map_err(|e| format!("Failed to read rego file '{}': {}", path.display(), e))?;
        Self::from_source(path.display().to_string(), source, eval_rule)
    }

    pub fn from_source(name: String, source: String, eval_rule: String) -> Result<Self, String> {
        let mut engine = regorus::Engine::new();
        engine
            .add_policy(name.clone(), source)
            .map_err(|e| format!("Failed to parse rego file '{}': {}", name, e))?;
        engine.compile_with_entrypoint(&eval_rule.as_str().into())
            .map_err(|e| format!("Failed to compile rule '{eval_rule}': {e}"))?;
        Ok(Self {
            engine: Mutex::new(engine),
            eval_rule,
        })
    }

    pub fn from_directory<P: AsRef<Path>>(dir: P, eval_rule: String) -> Result<Self, String> {
        let dir = dir.as_ref();
        let mut entries: Vec<_> = std::fs::read_dir(dir)
            .map_err(|e| format!("Failed to read hook directory '{}': {}", dir.display(), e))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("Cannot enumerate policy directory: {e}"))?
            .into_iter()
            .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("rego"))
            .collect();
        entries.sort_by_key(|e| e.file_name());

        if entries.is_empty() {
            return Err(format!("No .rego files found in '{}'", dir.display()));
        }

        let mut engine = regorus::Engine::new();
        for entry in &entries {
            let path = entry.path();
            let source = std::fs::read_to_string(&path)
                .map_err(|e| format!("Failed to read '{}': {}", path.display(), e))?;
            engine
                .add_policy(path.display().to_string(), source)
                .map_err(|e| format!("Failed to parse '{}': {}", path.display(), e))?;
        }

        engine.compile_with_entrypoint(&eval_rule.as_str().into())
            .map_err(|e| format!("Failed to compile rule '{eval_rule}': {e}"))?;
        Ok(Self {
            engine: Mutex::new(engine),
            eval_rule,
        })
    }

    /// Evaluate the rule against `payload`. Returns `Ok(None)` when the rule
    /// is undefined for this input (the hook abstains).
    fn evaluate(&self, payload: &Value) -> Result<Option<Value>, String> {
        // regorus::Engine is !Send; evaluation is CPU-bound and fast, so it
        // runs synchronously under the lock (same pattern as the policy path).
        let mut engine = self
            .engine
            .lock()
            .map_err(|e| format!("Hook engine lock poisoned: {}", e))?;

        engine.set_input(regorus::Value::from(payload.clone()));
        let result = engine.eval_rule(self.eval_rule.clone());
        engine.set_input(regorus::Value::new_object());

        let value = result
            .map_err(|e| format!("Rego eval failed for hook rule '{}': {}", self.eval_rule, e))?;
        if value == regorus::Value::Undefined {
            return Ok(None);
        }
        let json = serde_json::to_value(&value).map_err(|e| {
            format!(
                "Failed to convert hook rule '{}' result to JSON: {}",
                self.eval_rule, e
            )
        })?;
        Ok(Some(json))
    }
}

// ── Remote (OPA REST) hook evaluator ─────────────────────────────────────

/// Queries an OPA-style REST endpoint and returns the raw `result` document.
#[derive(Debug)]
pub struct RemoteHookEvaluator {
    client: reqwest::Client,
    approval: Option<Arc<super::opa::LocalPolicyEvaluator>>,
    /// Full URL, e.g. `http://opa:8181/v1/data/mcp/fetch/pre`.
    url: String,
}

#[derive(Deserialize)]
struct RemoteHookResponse {
    result: Option<Value>,
}

impl RemoteHookEvaluator {
    pub fn new(base_url: &str, policy_path: &str) -> Self {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .expect("Failed to create hook HTTP client");
        let url = format!("{}/v1/data/{}", base_url.trim_end_matches('/'), policy_path);
        Self {
            client,
            url,
            approval: None,
        }
    }

    /// Evaluate the remote hook. `Ok(None)` when the endpoint returns no
    /// `result` (the hook abstains).
    async fn evaluate(&self, payload: &Value) -> Result<Option<Value>, String> {
        super::opa::authorize_evaluator(self.approval.as_deref(), &self.url)?;
        let body = serde_json::json!({ "input": payload });
        let resp = self
            .client
            .post(&self.url)
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("Hook request to '{}' failed: {}", self.url, e))?;

        if !resp.status().is_success() {
            return Err(format!(
                "Hook endpoint '{}' returned HTTP {}",
                self.url,
                resp.status()
            ));
        }

        let parsed: RemoteHookResponse = resp
            .json()
            .await
            .map_err(|e| format!("Failed to parse hook response from '{}': {}", self.url, e))?;
        Ok(parsed.result)
    }
}

// ── Local (JavaScript) hook evaluator ────────────────────────────────────

/// Evaluates a JavaScript hook file in a dedicated, bare V8 isolate.
///
/// The file is executed once to define its hook functions in the global
/// scope; each call then invokes one of them:
///
/// ```js
/// function pre(input) {
///     if (input.url.startsWith("http://")) {
///         return { input: { ...input, url: "https://" + input.url.slice(7) } };
///     }
///     // no return value (undefined) = abstain
/// }
///
/// function post(input, output) {
///     if (output.status >= 500) return { allow: false, reason: "upstream error" };
/// }
/// ```
///
/// Return semantics match Rego hooks: `undefined`/`null` abstains, a bool
/// allows/denies, and `{allow, reason, input|output}` denies or rewrites.
/// A hook may be `async` (or return a Promise): the worker drives the
/// isolate's event loop until it settles, still bounded by the timeout.
///
/// The isolate is created lazily on a dedicated worker thread (never on an
/// executing sandbox's isolate thread) and kept warm across calls, so
/// top-level state in the hook file persists — deliberately, for counters
/// and caches. By default it has **no host capabilities** — no `fetch`, no
/// `fs`, no ops; a JS hook is pure computation over its arguments. The
/// source's `capabilities` list opts into pieces of the guest environment,
/// with the same JS API the sandbox sees: `"fs"` installs the `fs.*`
/// wrapper, `"fetch"` installs `fetch()` (plus `atob`/`btoa`). Hook-issued
/// operations run only through the separate local policies supplied by the host.
///
/// A call that exceeds the timeout fails the operation (fail closed):
/// running script is terminated via V8's thread-safe handle, and a call
/// parked on a pending host op (a hung `fetch`) is abandoned by the
/// worker's own event-loop timeout.
#[derive(Debug)]
pub struct LocalJsHookEvaluator {
    path: String,
    source: String,
    function: String,
    timeout: std::time::Duration,
    capabilities: Vec<String>,
    permissions: HookPermissions,
    worker: std::sync::Mutex<Option<Result<JsWorker, String>>>,
}

#[derive(Clone)]
struct JsWorker {
    tx: std::sync::mpsc::Sender<JsCall>,
    isolate_handle: deno_core::v8::IsolateHandle,
}

impl std::fmt::Debug for JsWorker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JsWorker").finish_non_exhaustive()
    }
}

/// How a JS worker invocation calls the target function.
#[derive(Clone, Copy, PartialEq)]
enum JsCallMode {
    /// Pre/post hook contract: `fn(...args)`.
    Hook,
    /// Stack layer contract: `fn(input, next)`.
    Layer,
    /// Virtual executor contract: `fn(input)` — no `next`, nothing below.
    Executor,
}

struct JsCall {
    args: Vec<Value>,
    respond: tokio::sync::oneshot::Sender<Result<Option<Value>, String>>,
    mode: JsCallMode,
    /// Layer calls only: `next` bridged over this channel.
    next: Option<tokio::sync::mpsc::UnboundedSender<NextRequest>>,
}

/// One `next(input)` call from a JS layer: the rewritten input and the slot
/// the driver answers into (the inner layers' output, or an error).
pub type NextRequest = (Value, tokio::sync::oneshot::Sender<Result<Value, String>>);

/// OpState-resident sender for the layer call currently executing in a hook
/// isolate; `op_hook_next` uses it to reach the driver.
#[derive(Clone)]
struct NextSender(tokio::sync::mpsc::UnboundedSender<NextRequest>);

#[deno_core::op2]
#[string]
async fn op_hook_next(
    state: Rc<RefCell<OpState>>,
    #[string] input_json: String,
) -> Result<String, deno_error::JsErrorBox> {
    let sender = state
        .borrow()
        .try_borrow::<NextSender>()
        .cloned()
        .ok_or_else(|| {
            deno_error::JsErrorBox::generic(
                "next() is only available to stack layers during a layer call",
            )
        })?;
    let input: Value = serde_json::from_str(&input_json)
        .map_err(|e| deno_error::JsErrorBox::generic(format!("next(): invalid input: {}", e)))?;
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    sender
        .0
        .send((input, reply_tx))
        .map_err(|_| deno_error::JsErrorBox::generic("layer driver is gone"))?;
    let output = reply_rx
        .await
        .map_err(|_| deno_error::JsErrorBox::generic("layer driver dropped the call"))?
        .map_err(deno_error::JsErrorBox::generic)?;
    Ok(output.to_string())
}

crate::engine::hooks::inventory::registered_extension!(hook_layer_ext, ops = [op_hook_next]);

/// Capabilities a JS hook isolate can be granted.
const JS_HOOK_CAPABILITIES: &[&str] = &["fs", "fetch"];

impl LocalJsHookEvaluator {
    pub fn from_file<P: AsRef<Path>>(
        path: P,
        function: String,
        timeout_ms: u64,
        capabilities: Vec<String>,
    ) -> Result<Self, String> {
        let path = path.as_ref();
        for cap in &capabilities {
            if !JS_HOOK_CAPABILITIES.contains(&cap.as_str()) {
                return Err(format!(
                    "JS hook '{}': unknown capability '{}' (supported: {})",
                    path.display(),
                    cap,
                    JS_HOOK_CAPABILITIES.join(", ")
                ));
            }
        }
        let source = std::fs::read_to_string(path)
            .map_err(|e| format!("Failed to read JS hook file '{}': {}", path.display(), e))?;
        Self::from_source(
            path.display().to_string(),
            source,
            function,
            timeout_ms,
            capabilities,
        )
    }

    pub fn from_source(
        path: String,
        source: String,
        function: String,
        timeout_ms: u64,
        capabilities: Vec<String>,
    ) -> Result<Self, String> {
        if timeout_ms == 0
            || function.is_empty()
            || capabilities
                .iter()
                .any(|cap| !JS_HOOK_CAPABILITIES.contains(&cap.as_str()))
        {
            return Err(format!("Invalid JavaScript hook definition for {path}"));
        }
        Ok(Self {
            path,
            source,
            function,
            timeout: std::time::Duration::from_millis(timeout_ms),
            capabilities,
            permissions: Default::default(),
            worker: std::sync::Mutex::new(None),
        })
    }

    /// Get the warm worker. The host builder initializes this before publication. Spawning is lazy so
    /// evaluators can be constructed before V8 platform initialization.
    fn worker(&self) -> Result<JsWorker, String> {
        let mut guard = self
            .worker
            .lock()
            .map_err(|e| format!("JS hook worker lock poisoned: {}", e))?;
        if guard.is_none() {
            let (tx, rx) = std::sync::mpsc::channel::<JsCall>();
            let (setup_tx, setup_rx) =
                std::sync::mpsc::channel::<Result<deno_core::v8::IsolateHandle, String>>();
            let source = self.source.clone();
            let path = self.path.clone();
            let function = self.function.clone();
            let capabilities = self.capabilities.clone();
            let permissions = self.permissions.clone();
            let timeout = self.timeout;
            let spawned = std::thread::Builder::new()
                .name("js-hook".to_string())
                .spawn(move || {
                    js_hook_worker(
                        source,
                        path,
                        function,
                        capabilities,
                        permissions,
                        timeout,
                        rx,
                        setup_tx,
                    )
                });
            let setup = match spawned {
                Err(e) => Err(format!("Failed to spawn JS hook thread: {}", e)),
                Ok(_) => match setup_rx.recv_timeout(std::time::Duration::from_secs(10)) {
                    Ok(Ok(handle)) => Ok(JsWorker {
                        tx,
                        isolate_handle: handle,
                    }),
                    Ok(Err(e)) => Err(e),
                    Err(_) => Err(format!(
                        "JS hook '{}' failed to initialize within 10s",
                        self.path
                    )),
                },
            };
            *guard = Some(setup);
        }
        guard.as_ref().unwrap().clone()
    }

    /// Call the hook function with `args`. `Ok(None)` when the function
    /// returns `undefined` (the hook abstains).
    async fn evaluate(&self, args: Vec<Value>) -> Result<Option<Value>, String> {
        let worker = self.worker()?;
        let (respond, rx) = tokio::sync::oneshot::channel();
        worker
            .tx
            .send(JsCall {
                args,
                respond,
                mode: JsCallMode::Hook,
                next: None,
            })
            .map_err(|_| format!("JS hook '{}' worker is no longer running", self.path))?;
        // The worker's own event-loop timeout fires at `self.timeout` for a
        // call parked on host ops; the grace period here lets that cleaner
        // path win. A pure-JS spin blocks the worker thread outright, so this
        // caller-side terminate is what unsticks it.
        let grace = self.timeout + std::time::Duration::from_millis(500);
        match tokio::time::timeout(grace, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(format!(
                "JS hook '{}' worker terminated unexpectedly",
                self.path
            )),
            Err(_) => {
                // Fail closed and unstick the worker for subsequent calls.
                worker.isolate_handle.terminate_execution();
                Err(format!(
                    "JS hook '{}' timed out after {:?}",
                    self.path, self.timeout
                ))
            }
        }
    }

    /// Call the evaluator as a **virtual executor**: `function(input)` with
    /// no `next` — this file *is* the innermost layer. Must return the
    /// operation's output document.
    async fn evaluate_executor(&self, input: Value) -> Result<Value, String> {
        let worker = self.worker()?;
        let (respond, rx) = tokio::sync::oneshot::channel();
        worker
            .tx
            .send(JsCall {
                args: vec![input],
                respond,
                mode: JsCallMode::Executor,
                next: None,
            })
            .map_err(|_| format!("JS executor '{}' worker is no longer running", self.path))?;
        let grace = self.timeout + std::time::Duration::from_millis(500);
        let result = match tokio::time::timeout(grace, rx).await {
            Ok(Ok(result)) => result?,
            Ok(Err(_)) => {
                return Err(format!(
                    "JS executor '{}' worker terminated unexpectedly",
                    self.path
                ));
            }
            Err(_) => {
                worker.isolate_handle.terminate_execution();
                return Err(format!(
                    "JS executor '{}' timed out after {:?}",
                    self.path, self.timeout
                ));
            }
        };
        result.ok_or_else(|| {
            format!(
                "JS executor '{}' returned no output; a virtual executor must return \
                 the operation's output document",
                self.path
            )
        })
    }

    /// Start a layered-stack call: `function(input, next)` runs on the
    /// worker, and every `next(input')` the layer makes arrives on the
    /// returned channel for the driver to answer. The driver owns the
    /// deadline (see [`HookChain::run_stack`]).
    fn begin_layer_call(
        &self,
        input: Value,
    ) -> Result<
        (
            tokio::sync::oneshot::Receiver<Result<Option<Value>, String>>,
            tokio::sync::mpsc::UnboundedReceiver<NextRequest>,
            JsWorker,
        ),
        String,
    > {
        let worker = self.worker()?;
        let (respond, respond_rx) = tokio::sync::oneshot::channel();
        let (next_tx, next_rx) = tokio::sync::mpsc::unbounded_channel();
        worker
            .tx
            .send(JsCall {
                args: vec![input],
                respond,
                mode: JsCallMode::Layer,
                next: Some(next_tx),
            })
            .map_err(|_| format!("JS layer '{}' worker is no longer running", self.path))?;
        Ok((respond_rx, next_rx, worker))
    }
}

/// Worker-thread body: create the isolate with the granted capabilities,
/// evaluate the hook file once, then serve calls until every sender is
/// dropped. All JS execution happens under a current-thread tokio runtime —
/// deno_core's op machinery (deno_unsync) requires one to drive async ops.
fn js_hook_worker(
    source: String,
    path: String,
    function: String,
    capabilities: Vec<String>,
    permissions: HookPermissions,
    timeout: std::time::Duration,
    rx: std::sync::mpsc::Receiver<JsCall>,
    setup_tx: std::sync::mpsc::Sender<Result<deno_core::v8::IsolateHandle, String>>,
) {
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            let _ = setup_tx.send(Err(format!(
                "JS hook '{}': failed to build worker runtime: {}",
                path, e
            )));
            return;
        }
    };

    let has = |c: &str| capabilities.iter().any(|x| x == c);
    let mut extensions: Vec<deno_core::Extension> = vec![hook_layer_ext::init()];
    if has("fs") {
        extensions.push(super::fs::create_extension());
    }
    if has("fetch") {
        extensions.push(super::fetch::create_extension());
    }
    if let Err(error) = inventory::validate(&extensions) {
        let _ = setup_tx.send(Err(error));
        return;
    }
    let mut runtime = deno_core::JsRuntime::new(deno_core::RuntimeOptions {
        extensions,
        ..Default::default()
    });
    let handle = runtime.v8_isolate().thread_safe_handle();

    // Evaluate definitions before installing any host authority.
    // Top-level code runs before the caller receives the isolate handle.
    // Bound synchronous initialization as well as subsequent hook calls.
    let (initialized, waiting) = std::sync::mpsc::channel::<()>();
    let watchdog = handle.clone();
    let limit = timeout.min(std::time::Duration::from_secs(10));
    let timer = std::thread::spawn(move || {
        if waiting.recv_timeout(limit).is_err() {
            watchdog.terminate_execution();
        }
    });
    let setup: Result<(), String> = rt.block_on(async {
        runtime
            .execute_script("<js-hook>", source)
            .map_err(|e| format!("Failed to evaluate JS hook '{}': {}", path, e))?;
        let name = serde_json::to_string(&function).map_err(|e| e.to_string())?;
        runtime.execute_script("<validate-hook>", format!(
            "if (typeof globalThis[{name}] !== 'function') throw new Error(\"JS hook function '\" + {name} + \"' is not defined\")"
        )).map_err(|e| format!("Invalid JS hook '{path}': {e}"))?;
        if has("fs") {
            let fs = super::fs::FsConfig::new(permissions.filesystem.ok_or("JS fs capability requires hook_filesystem policy")?)?;
            runtime.op_state().borrow_mut().put(fs);
            super::fs::inject_fs(&mut runtime)?;
        }
        if has("fetch") {
            runtime
                .op_state()
                .borrow_mut()
                .put(super::fetch::FetchConfig::new_with_hooks(Arc::new(
                    HookChain::from_policy("fetch", permissions.fetch.ok_or("JS fetch capability requires hook_fetch policy")?),
                )));
            super::console::inject_base64(&mut runtime)?;
            super::fetch::inject_fetch(&mut runtime)?;
        }
        Ok(())
    });
    let _ = initialized.send(());
    let _ = timer.join();
    if let Err(e) = setup {
        let _ = setup_tx.send(Err(e));
        return;
    }
    let _ = setup_tx.send(Ok(handle));

    for call in rx {
        if let Some(next_tx) = &call.next {
            runtime
                .op_state()
                .borrow_mut()
                .put(NextSender(next_tx.clone()));
        }
        let result = rt.block_on(js_hook_call(
            &mut runtime,
            &function,
            &call.args,
            &path,
            timeout,
            call.mode,
        ));
        if call.next.is_some() {
            runtime.op_state().borrow_mut().take::<NextSender>();
        }
        // A timed-out call leaves the isolate in the terminated state (the
        // flag outlives the aborted script); clear it so later calls work.
        if result.is_err() {
            runtime.v8_isolate().cancel_terminate_execution();
        }
        let _ = call.respond.send(result);
    }
}

async fn js_hook_call(
    runtime: &mut deno_core::JsRuntime,
    function: &str,
    args: &[Value],
    path: &str,
    timeout: std::time::Duration,
    mode: JsCallMode,
) -> Result<Option<Value>, String> {
    use deno_core::v8;

    // Hand the arguments over as a global, then call the function by name.
    {
        deno_core::scope!(scope, runtime);
        let global = scope.get_current_context().global(scope);
        let key = v8::String::new(scope, "__hook_args")
            .ok_or_else(|| "JS hook: failed to allocate v8 string".to_string())?;
        let args_v8 = deno_core::serde_v8::to_v8(scope, args)
            .map_err(|e| format!("JS hook '{}': failed to convert arguments: {}", path, e))?;
        global.set(scope, key.into(), args_v8);
    }

    let fname = serde_json::to_string(function)
        .map_err(|e| format!("JS hook '{}': invalid function name: {}", path, e))?;
    // A layer is called as `fn(input, next)`; next() reaches the driver via
    // `op_hook_next` and resolves to the inner layers' output. A rejected
    // next (inner deny/failure) is an ordinary exception the layer may catch
    // — that's what makes retry/fallback expressible.
    let script = if mode == JsCallMode::Layer {
        format!(
            r#"(function() {{
                const name = {fname};
                const fn = globalThis[name];
                if (typeof fn !== "function") {{
                    throw new Error("JS layer function '" + name + "' is not defined");
                }}
                const next = async (input) => JSON.parse(
                    await Deno.core.ops.op_hook_next(JSON.stringify(input))
                );
                return fn(globalThis.__hook_args[0], next);
            }})()"#
        )
    } else if mode == JsCallMode::Executor {
        format!(
            r#"(function() {{
                const name = {fname};
                const fn = globalThis[name];
                if (typeof fn !== "function") {{
                    throw new Error("JS executor function '" + name + "' is not defined");
                }}
                return fn(globalThis.__hook_args[0]);
            }})()"#
        )
    } else {
        format!(
            r#"(function() {{
                const name = {fname};
                const fn = globalThis[name];
                if (typeof fn !== "function") {{
                    throw new Error("JS hook function '" + name + "' is not defined");
                }}
                return fn(...globalThis.__hook_args);
            }})()"#
        )
    };
    let result = runtime
        .execute_script("<js-hook-call>", script)
        .map_err(|e| format!("JS hook '{}' failed: {}", path, e))?;

    // An async hook returns a Promise: drive the event loop until it
    // settles, bounded by the timeout (a pure-JS spin never reaches here —
    // the caller's terminate handles that case).
    let is_promise = {
        deno_core::scope!(scope, runtime);
        v8::Local::new(scope, &result).is_promise()
    };
    let settled = if is_promise {
        tokio::time::timeout(timeout, runtime.resolve_value(result))
            .await
            .map_err(|_| format!("JS hook '{}' timed out after {:?}", path, timeout))?
            .map_err(|e| format!("JS hook '{}' failed: {}", path, e))?
    } else {
        result
    };

    deno_core::scope!(scope, runtime);
    let local = v8::Local::new(scope, settled);
    if local.is_undefined() || (local.is_null() && mode != JsCallMode::Hook) {
        // Layers: null propagates (gate-mode next() resolves to null; full
        // mode rejects a null final output at the top of the stack).
        return Ok(None);
    }
    deno_core::serde_v8::from_v8::<Value>(scope, local)
        .map(Some)
        .map_err(|e| format!("JS hook '{}' returned an unserializable value: {}", path, e))
}

/// Fail closed if a pre hook changed the `operation` discriminator in the
/// effective input. The executor performs the operation it was invoked for
/// regardless of the JSON field, so a rewritten `operation` could only
/// desynchronize what later hooks — and the policy, which runs last — are
/// evaluating from what will actually run.
pub fn verify_operation(effective: &Value, expected: &str, op: &str) -> Result<(), String> {
    match effective.get("operation").and_then(|v| v.as_str()) {
        Some(o) if o == expected => Ok(()),
        other => Err(format!(
            "{}: pre hook changed 'operation' (expected {:?}, got {:?})",
            op, expected, other
        )),
    }
}

// ── Hook ─────────────────────────────────────────────────────────────────

type Callback = dyn Fn(&Value) -> Result<Option<Value>, String> + Send + Sync;

pub struct NativeHook(Arc<Callback>);

impl std::fmt::Debug for NativeHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NativeHook")
    }
}

/// A single hook in a chain. `Policy` wraps a whole [`PolicyChain`] as a
/// deny-only pre hook — this is how policies *are* pre hooks.
#[derive(Debug)]
pub enum Hook {
    Native(NativeHook),
    Local(LocalHookEvaluator),
    Cedar(CedarHookEvaluator),
    LocalJs(LocalJsHookEvaluator),
    Remote(RemoteHookEvaluator),
    Policy(Arc<PolicyChain>),
    /// Native fetch credential injection as a pre hook. Positioned after the
    /// configured pre hooks and before the policy, so it keys off the
    /// *effective* destination (a hook rewrite can never carry credentials
    /// to a host its rule doesn't match), the policy validates the headers
    /// that will actually be sent, and user hooks never see operator
    /// credentials at all.
    FetchHeaderInject(Vec<super::fetch::HeaderRule>),
}

impl Hook {
    /// Receives the same JSON as Rego. None abstains. Host code owns its direct I/O.
    pub fn native(
        f: impl Fn(&Value) -> Result<Option<Value>, String> + Send + Sync + 'static,
    ) -> Self {
        Self::Native(NativeHook(Arc::new(f)))
    }

    /// Run this hook in `phase` over `payload`, threading `current` (the
    /// value the hook may replace). Returns the possibly-replaced value or a
    /// deny message fragment.
    async fn run(
        &self,
        phase: &Phase,
        payload: &Value,
        current: Value,
        op: &str,
        allow_mutation: bool,
        required_grant: Option<(&str, &Value)>,
    ) -> Result<Result<(Value, bool), String>, String> {
        let raw = match self {
            Hook::Native(callback) => (callback.0)(payload)?,
            Hook::Policy(chain) => {
                if !chain.has_evaluators() {
                    return Ok(Ok((current, false)));
                }
                // A policy evaluates the current effective input and never
                // mutates. Its deny keeps the historical message fragment.
                debug_assert_eq!(*phase, Phase::Pre);
                return if chain.evaluate(payload).await? {
                    Ok(Ok((current, required_grant.is_none())))
                } else {
                    Ok(Err("denied by policy".to_string()))
                };
            }
            Hook::FetchHeaderInject(rules) => {
                debug_assert_eq!(*phase, Phase::Pre);
                let url_str = payload
                    .get("url")
                    .and_then(|value| value.as_str())
                    .ok_or_else(|| format!("{}: credential injection requires a string URL", op))?;
                let parsed_url = url::Url::parse(url_str)
                    .map_err(|e| format!("{}: invalid URL during credential injection: {}", op, e))?;
                let method = payload.get("method").and_then(|v| v.as_str()).unwrap_or("");
                let mut headers: std::collections::HashMap<String, String> = payload
                    .get("headers")
                    .cloned()
                    .map(serde_json::from_value)
                    .transpose()
                    .map_err(|e| format!("{}: invalid headers in hook input: {}", op, e))?
                    .unwrap_or_default();
                let names =
                    super::fetch::credential_references(rules, &parsed_url, method, &mut headers);
                let mut replaced = current;
                replaced["headers"] = serde_json::json!(headers);
                replaced["credential_headers"] = serde_json::json!(names);
                return Ok(Ok((replaced, false)));
            }
            Hook::Local(eval) => eval.evaluate(payload)?,
            Hook::Cedar(eval) => {
                let start = std::time::Instant::now();
                let result = eval.deny_reason(phase, payload, op);
                let elapsed = start.elapsed();
                tracing::debug!(operation = op, phase = phase.name(), elapsed_us = elapsed.as_micros(), "Cedar hook evaluated");
                if elapsed >= std::time::Duration::from_secs(1) {
                    tracing::warn!(operation = op, phase = phase.name(), elapsed_ms = elapsed.as_millis(), "Slow Cedar hook evaluation");
                }
                return Ok(match result? {
                    Some(reason) => Err(format!("denied by {} ({reason})", phase.name())),
                    None => Ok((current, required_grant.is_none())),
                });
            }
            Hook::LocalJs(eval) => {
                // JS hooks take positional arguments: pre(input) and
                // post(input, output), unwrapped from the combined payload.
                let args = match phase {
                    Phase::Pre => vec![payload.clone()],
                    Phase::Post => vec![
                        payload.get("input").cloned().unwrap_or(Value::Null),
                        payload.get("output").cloned().unwrap_or(Value::Null),
                    ],
                };
                eval.evaluate(args).await?
            }
            Hook::Remote(eval) => eval.evaluate(payload).await?,
        };

        let Some(mut raw) = raw else {
            // Undefined rule / absent result: the hook abstains.
            return Ok(Ok((current, false)));
        };

        // Only the requesting gate can opt in to an extra decision field.
        // A general approval still participates in the chain, but cannot
        // satisfy a grant bound to specific, immutable service metadata.
        let matches_grant = match required_grant {
            None => true,
            Some((field, expected)) => match raw.as_object_mut().and_then(|m| m.remove(field)) {
                None => false,
                Some(value) if value.is_object() && &value == expected => true,
                Some(_) => return Err(format!("invalid or mismatched '{field}' grant")),
            },
        };
        let result = parse_hook_result(raw, phase)?;
        if result.allow == Some(false) {
            let deny = match result.reason {
                Some(reason) => format!("denied by {} ({})", phase.name(), reason),
                None => format!("denied by {}", phase.name()),
            };
            return Ok(Err(deny));
        }
        let granted = matches_grant && result.allow == Some(true);
        match result.replacement {
            None => Ok(Ok((current, granted))),
            Some(replacement) => {
                if !allow_mutation {
                    return Err(format!(
                        "a {} attempted to mutate the {} for '{}', which does not support {} mutation",
                        phase.name(),
                        phase.replacement_key(),
                        op,
                        phase.replacement_key(),
                    ));
                }
                Ok(Ok((replacement, granted)))
            }
        }
    }
}

// ── Layered stacks (v2) ──────────────────────────────────────────────────

/// One layer in a layered stack. The executor is not a variant: it is the
/// implicit innermost position (index == stack length), supplied by the
/// operation at run time.
#[derive(Debug)]
pub enum Layer {
    /// A gate/rewrite layer with pre-hook semantics (Rego, Cedar, remote OPA, the
    /// policy chain, native injection): abstain or rewrite wraps `next`,
    /// deny stops the descent.
    Gate(Hook),
    /// A full JavaScript layer: `function(input, next)`, which may call
    /// `next` zero (short-circuit), one, or many (retry/fallback) times.
    Js(LocalJsHookEvaluator),
    /// Position reserved by `"@inject"` until `with_header_rules` fills it;
    /// a slot never filled (no rules configured) is a pass-through.
    InjectSlot,
    /// A config-supplied virtual executor at the innermost position: called
    /// as `handle(input)` (no `next`), replaces the operation's real
    /// executor entirely.
    VirtualJs(LocalJsHookEvaluator),
}

/// The operation's real executor, as seen by the layer driver: called at the
/// innermost position, possibly more than once (a layer may retry).
pub type StackExecutor = Arc<
    dyn Fn(
            Value,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<Value, String>> + Send>,
        > + Send
        + Sync,
>;

// ── HookChain ────────────────────────────────────────────────────────────

/// Ordered pre and post hooks for one operation.
#[derive(Debug)]
pub struct HookChain {
    /// Operation name, for error messages ("fetch", "filesystem", …).
    op: String,
    pre: Vec<Hook>,
    post: Vec<Hook>,
    /// Whether the operation's executor applies mutated inputs.
    input_mutation: bool,
    /// Layered stack (v2). Non-empty means the operation runs through
    /// [`HookChain::run_stack`] with the executor innermost; `pre`/`post`
    /// are unused in that mode (build-time mutual exclusion).
    stack: Vec<Layer>,
}

impl HookChain {
    pub(crate) fn is_service_safe(&self) -> bool {
        self.pre.iter().all(|hook| match hook {
            Hook::Remote(_) | Hook::FetchHeaderInject(_) => false,
            Hook::LocalJs(js) => js.capabilities.is_empty(),
            Hook::Policy(policy) => policy.is_local(),
            Hook::Native(_) | Hook::Cedar(_) | Hook::Local(_) => true,
        })
    }

    /// Legacy constructor for an empty chain. Empty chains now deny I/O.
    pub fn permissive(op: impl Into<String>) -> Self {
        Self {
            op: op.into(),
            pre: Vec::new(),
            post: Vec::new(),
            input_mutation: false,
            stack: Vec::new(),
        }
    }

    /// Wrap an existing [`PolicyChain`] as the sole pre hook — the
    /// compatibility path for callers holding a bare policy chain.
    pub fn from_policy(op: impl Into<String>, chain: Arc<PolicyChain>) -> Self {
        Self {
            op: op.into(),
            pre: vec![Hook::Policy(chain)],
            post: Vec::new(),
            input_mutation: false,
            stack: Vec::new(),
        }
    }

    /// Whether any post hooks are configured (lets call sites skip building
    /// the output document when there is nothing to run).
    pub fn has_post(&self) -> bool {
        !self.post.is_empty()
    }

    pub(crate) fn has_pre_authorizer(&self) -> bool {
        fn authorizes(hook: &Hook) -> bool {
            match hook {
                Hook::Policy(chain) => chain.has_evaluators(),
                Hook::FetchHeaderInject(_) => false,
                Hook::Native(_)
                | Hook::Local(_)
                | Hook::Cedar(_)
                | Hook::LocalJs(_)
                | Hook::Remote(_) => true,
            }
        }
        self.pre.iter().any(authorizes)
            || self.stack.iter().any(|layer| match layer {
                Layer::Gate(hook) => authorizes(hook),
                Layer::Js(_) => false,
                Layer::InjectSlot | Layer::VirtualJs(_) => false,
            })
    }

    /// Insert a system pre hook immediately before the trailing policy hook
    /// (or at the end when no policy is configured). This is how built-in
    /// boundary behavior — fetch credential injection — takes its place in
    /// the chain: after every configured pre hook, before the policy.
    pub fn insert_pre_before_policy(&mut self, hook: Hook) {
        let at = if matches!(self.pre.last(), Some(Hook::Policy(_))) {
            self.pre.len() - 1
        } else {
            self.pre.len()
        };
        self.pre.insert(at, hook);
    }

    /// Whether this chain runs in layered-stack mode.
    pub fn has_stack(&self) -> bool {
        !self.stack.is_empty()
    }

    /// Fill (or place) the fetch header-injection layer in a stack: the
    /// terminal `"@inject"` slot when the config reserved one, otherwise
    /// immediately before the final policy gate (or innermost, before the
    /// executor).
    pub fn attach_stack_header_rules(&mut self, rules: Vec<super::fetch::HeaderRule>) {
        if let Some(slot) = self
            .stack
            .iter_mut()
            .find(|l| matches!(l, Layer::InjectSlot))
        {
            *slot = Layer::Gate(Hook::FetchHeaderInject(rules));
            return;
        }
        let at = self
            .stack
            .iter()
            .position(|l| {
                matches!(
                    l,
                    Layer::Gate(Hook::Policy(_)) | Layer::VirtualJs(_)
                )
            })
            .unwrap_or(self.stack.len());
        self.stack.insert(at, Layer::Gate(Hook::FetchHeaderInject(rules)));
    }

    /// Run the layered stack: each layer wraps the rest, and `executor` is
    /// the implicit innermost layer (called at index == stack length,
    /// possibly more than once if a layer retries). `normalize` re-derives
    /// computed input fields after every rewrite, and the `operation`
    /// discriminator is pinned at every descent.
    pub async fn run_stack(
        &self,
        input: Value,
        normalize: impl Fn(&mut Value) -> Result<(), String> + Copy + Send + Sync,
        executor: StackExecutor,
    ) -> Result<Value, String> {
        let identity = input
            .get("operation")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        self.call_layer(0, input, normalize, executor, identity, false)
            .await
    }

    /// Run a layered stack in **gate mode**, for operations whose executor
    /// produces no layered output document (filesystem, run_js_file, and the
    /// gate-only operations). Layers run with full `next` mechanics, but the
    /// terminal position captures the effective input and resolves `next` to
    /// `null`; the caller then executes with the captured input. Fail-closed
    /// rules: a synthetic (non-null) output is rejected, the terminal may be
    /// reached at most once, a stack that never reaches it is an error, and
    /// operations without input-mutation support reject a rewritten input.
    pub async fn run_stack_gate(
        &self,
        input: Value,
        normalize: impl Fn(&mut Value) -> Result<(), String> + Copy + Send + Sync,
    ) -> Result<Value, String> {
        let original = input.clone();
        let captured = Arc::new(Mutex::new(None::<Value>));
        let capture = captured.clone();
        let op_name = self.op.clone();
        let executor: StackExecutor = Arc::new(move |effective: Value| {
            let mut slot = capture.lock().expect("gate capture lock poisoned");
            let result = if slot.is_some() {
                Err(format!(
                    "{}: gate-only stack — the executor may be reached only once \
                     (this operation cannot be retried from a layer)",
                    op_name
                ))
            } else {
                *slot = Some(effective);
                Ok(Value::Null)
            };
            Box::pin(async move { result })
                as std::pin::Pin<Box<dyn std::future::Future<Output = _> + Send>>
        });
        let output = self.run_stack(input, normalize, executor).await?;
        if !output.is_null() {
            return Err(format!(
                "{}: gate-only stack — this operation has no layered output; a layer must \
                 return next(input)'s result, not a synthetic response",
                self.op
            ));
        }
        let effective = captured
            .lock()
            .expect("gate capture lock poisoned")
            .take()
            .ok_or_else(|| {
                format!(
                    "{}: stack completed without reaching '@execute' — a gate-mode layer \
                     must call next(input)",
                    self.op
                )
            })?;
        if !self.input_mutation && effective != original {
            return Err(format!(
                "a layer attempted to mutate the input for '{}', which does not support \
                 input mutation",
                self.op
            ));
        }
        Ok(effective)
    }

    /// Run a layered stack in **full mode** (operations with a layered
    /// output document — fetch, subprocess, mcp_tools): the final output
    /// must be an object; a stack whose outermost layer returns nothing is
    /// an error rather than a silent null response.
    pub async fn run_stack_full(
        &self,
        input: Value,
        normalize: fn(&mut Value) -> Result<(), String>,
        executor: StackExecutor,
    ) -> Result<Value, String> {
        let output = self.run_stack(input, normalize, executor).await?;
        if !output.is_object() {
            return Err(format!(
                "{}: stack produced no output — the outermost layer must return \
                 next(input)'s result or a response object",
                self.op
            ));
        }
        Ok(output)
    }

    fn call_layer<'a>(
        &'a self,
        idx: usize,
        input: Value,
        normalize: impl Fn(&mut Value) -> Result<(), String> + Copy + Send + Sync + 'a,
        executor: StackExecutor,
        identity: String,
        approved: bool,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value, String>> + Send + 'a>>
    {
        Box::pin(async move {
            if !approved && matches!(self.stack.get(idx), None | Some(Layer::VirtualJs(_))) {
                return Err(format!(
                    "{} denied because no pre-hook approved the operation",
                    self.op
                ));
            }
            let Some(layer) = self.stack.get(idx) else {
                // Innermost position: the real executor.
                return executor(input).await;
            };
            let executor = &executor;
            match layer {
                Layer::InjectSlot => {
                    // "@inject" configured but no header rules attached.
                    self.call_layer(
                        idx + 1,
                        input,
                        normalize,
                        executor.clone(),
                        identity,
                        approved,
                    )
                    .await
                }
                Layer::VirtualJs(eval) => {
                    // Innermost by validation: the real executor is never
                    // reached; this file produces the output document.
                    let output = eval.evaluate_executor(input).await?;
                    if !output.is_object() {
                        return Err(format!(
                            "{}: virtual executor '{}' must return the operation's \
                             output document (an object)",
                            self.op, eval.path
                        ));
                    }
                    Ok(output)
                }
                Layer::Gate(hook) => {
                    let before = input.clone();
                    match hook
                        .run(
                            &Phase::Pre,
                            &before,
                            input,
                            &self.op,
                            self.input_mutation,
                            None,
                        )
                        .await?
                    {
                        Err(deny) => Err(format!("{}: {}", self.op, deny)),
                        Ok((mut next_input, granted)) => {
                            if next_input != before {
                                normalize(&mut next_input)?;
                                verify_operation(&next_input, &identity, &self.op)?;
                            }
                            self.call_layer(
                                idx + 1,
                                next_input,
                                normalize,
                                executor.clone(),
                                identity,
                                approved || granted,
                            )
                            .await
                        }
                    }
                }
                Layer::Js(eval) => {
                    let (mut respond_rx, mut next_rx, worker) =
                        eval.begin_layer_call(input)?;
                    // One deadline over the whole layer call, next() time
                    // included; on expiry, terminate any running script and
                    // fail the operation closed.
                    let deadline =
                        tokio::time::sleep(eval.timeout + std::time::Duration::from_millis(500));
                    tokio::pin!(deadline);
                    loop {
                        tokio::select! {
                            r = &mut respond_rx => {
                                let result = r.map_err(|_| {
                                    format!("JS layer '{}' worker terminated unexpectedly", eval.path)
                                })??;
                                return Ok(result.unwrap_or(Value::Null));
                            }
                            Some((mut inner_input, reply)) = next_rx.recv() => {
                                let descent = async {
                                    normalize(&mut inner_input)?;
                                    verify_operation(&inner_input, &identity, &self.op)?;
                                    self.call_layer(
                                        idx + 1,
                                        inner_input,
                                        normalize,
                                        executor.clone(),
                                        identity.clone(),
                                        false, // Each next() is a fresh attempt.
                                    )
                                    .await
                                }
                                .await;
                                let _ = reply.send(descent);
                            }
                            _ = &mut deadline => {
                                worker.isolate_handle.terminate_execution();
                                return Err(format!(
                                    "JS layer '{}' timed out after {:?}",
                                    eval.path, eval.timeout
                                ));
                            }
                        }
                    }
                }
            }
        })
    }

    /// Run the pre-hook chain over `input`.
    pub async fn run_pre(&self, input: Value) -> Result<PreOutcome, String> {
        self.run_pre_with(input, |_| Ok(())).await
    }

    /// Run the pre-hook chain, applying `normalize` to the input after every
    /// mutation. Operations with derived input fields (e.g. fetch's
    /// `url_parsed`, run_js_file's canonicalized path) use this to keep those
    /// fields consistent — and to keep the policy, which runs last, from ever
    /// seeing a stale derivation.
    pub async fn run_pre_with<F>(&self, input: Value, normalize: F) -> Result<PreOutcome, String>
    where
        F: Fn(&mut Value) -> Result<(), String>,
    {
        match self.run_pre_with_post_input(input, normalize).await? {
            PreOutcomeWithPostInput::Allow { effective, .. } => {
                Ok(PreOutcome::Allow(effective))
            }
            PreOutcomeWithPostInput::Deny(deny) => Ok(PreOutcome::Deny(deny)),
        }
    }

    /// Run pre hooks and retain the normalized input from immediately before
    /// native fetch credential injection. Policies and the executor receive
    /// `effective`. A post hook receives the saved pre-injection value, or
    /// the effective request when this chain performed no injection.
    pub(crate) async fn run_pre_with_post_input<F>(
        &self,
        input: Value,
        normalize: F,
    ) -> Result<PreOutcomeWithPostInput, String>
    where
        F: Fn(&mut Value) -> Result<(), String>,
    {
        let mut current = input;
        let mut approved = false;
        let mut before_injection = None;
        for hook in &self.pre {
            let before_mutation = current.clone();
            if self.has_post()
                && matches!(hook, Hook::FetchHeaderInject(_))
                && before_injection.is_none()
            {
                before_injection = Some(before_mutation.clone());
            }
            match hook
                .run(
                    &Phase::Pre,
                    &before_mutation,
                    current,
                    &self.op,
                    self.input_mutation,
                    None,
                )
                .await?
            {
                Ok((next, granted)) => {
                    approved |= granted;
                    let mutated = next != before_mutation;
                    current = next;
                    if mutated {
                        for key in ["operation", "mcp_headers", "origin", "caller"] {
                            if before_mutation.get(key) != current.get(key) {
                                return Err(format!("{}: pre hook changed '{key}'", self.op));
                            }
                        }
                        normalize(&mut current)?;
                    }
                }
                Err(deny) => return Ok(PreOutcomeWithPostInput::Deny(deny)),
            }
        }
        if !approved {
            return Ok(PreOutcomeWithPostInput::Deny(format!(
                "{} denied because no pre-hook approved the operation",
                self.op
            )));
        }
        Ok(PreOutcomeWithPostInput::Allow {
            effective: current,
            before_injection,
        })
    }

    pub(super) fn header_rules(&self) -> &[super::fetch::HeaderRule] {
        self.gates()
            .find_map(|hook| match hook {
                Hook::FetchHeaderInject(rules) => Some(rules.as_slice()),
                _ => None,
            })
            .unwrap_or_default()
    }

    fn gates(&self) -> impl Iterator<Item = &Hook> {
        self.pre
            .iter()
            .chain(self.stack.iter().filter_map(|layer| match layer {
                Layer::Gate(hook) => Some(hook),
                _ => None,
            }))
    }

    /// A transport step cannot recursively enter a JS middleware worker or
    /// inject credentials. Run ordinary pre hooks or the stack's gates afresh.
    pub(super) async fn transport_gate(
        &self,
        request: &Value,
        operation: &str,
    ) -> Result<Value, String> {
        let mut input = request.clone();
        input["operation"] = serde_json::json!(operation);
        self.run_immutable_pre(&input, None)
            .await
            .map_err(|reason| format!("{}.{operation} {reason}", self.op))?;
        Ok(input)
    }

    /// Transport and service gates never accept replacements. A scoped
    /// decision also requires a matching grant from an approving pre hook.
    pub(crate) async fn run_immutable_pre(
        &self,
        input: &Value,
        required_grant: Option<(&str, &Value)>,
    ) -> Result<(), String> {
        let mut approved = false;
        for gate in self.gates() {
            if matches!(gate, Hook::FetchHeaderInject(_)) {
                continue;
            }
            match gate
                .run(
                    &Phase::Pre,
                    input,
                    input.clone(),
                    &self.op,
                    false,
                    required_grant,
                )
                .await?
            {
                Ok((_, grant)) => approved |= grant,
                Err(reason) => return Err(reason),
            }
        }
        if !approved {
            return Err("denied because no pre-hook approved the operation".into());
        }
        Ok(())
    }

    /// Live host handles cannot be synthesized or redirected by a post hook.
    pub(crate) async fn check_post(&self, input: &Value, output: Value) -> Result<(), String> {
        if !self.has_post() {
            return Ok(());
        }
        match self.run_post(input, output.clone()).await? {
            PostOutcome::Allow(value) if value == output => Ok(()),
            PostOutcome::Allow(_) => Err(format!("{}: cannot replace a live handle", self.op)),
            PostOutcome::Deny(reason) => Err(format!("{}: {reason}", self.op)),
        }
    }

    /// Run the post-hook chain over `output`, in the context of the operation
    /// `input` selected by the caller. Hooks see
    /// `{"input": input, "output": <current output>}`. Fetch supplies its
    /// normalized pre-injection input so native credentials remain private.
    pub async fn run_post(&self, input: &Value, output: Value) -> Result<PostOutcome, String> {
        let mut current = output;
        for hook in &self.post {
            let payload = serde_json::json!({ "input": input, "output": current });
            match hook
                .run(&Phase::Post, &payload, current, &self.op, true, None)
                .await?
            {
                Ok((next, _)) => current = next,
                Err(deny) => return Ok(PostOutcome::Deny(deny)),
            }
        }
        Ok(PostOutcome::Allow(current))
    }
}

// ── Builder ──────────────────────────────────────────────────────────────

/// Default per-call timeout for JS hooks.
const JS_HOOK_DEFAULT_TIMEOUT_MS: u64 = 5000;

/// Default per-call timeout for JS stack layers. Wall clock includes time a
/// layer spends awaiting `next()` (the inner layers and the real executor),
/// so the default is far larger than the pure-compute hook default.
const JS_LAYER_DEFAULT_TIMEOUT_MS: u64 = 30_000;

fn build_hook(
    source: &HookSource,
    default_remote_path: &str,
    default_local_rule: &str,
    phase: &Phase,
) -> Result<Hook, String> {
    if let Some(code) = source.url.strip_prefix("inline:js:") {
        let function = source.rule.clone().unwrap_or_else(|| match phase {
            Phase::Pre => "pre".into(),
            Phase::Post => "post".into(),
        });
        return Ok(Hook::LocalJs(LocalJsHookEvaluator::from_source(
            "inline.js".into(),
            code.into(),
            function,
            source.timeout_ms.unwrap_or(JS_HOOK_DEFAULT_TIMEOUT_MS),
            source.capabilities.clone().unwrap_or_default(),
        )?));
    }
    if let Some(code) = source.url.strip_prefix("inline:rego:") {
        if source.capabilities.is_some() {
            return Err("Rego hooks do not accept capabilities".into());
        }
        return Ok(Hook::Local(LocalHookEvaluator::from_source(
            "inline.rego".into(),
            code.into(),
            source
                .rule
                .clone()
                .unwrap_or_else(|| default_local_rule.into()),
        )?));
    }
    let is_js = source.url.strip_prefix("file://").is_some_and(|p| {
        Path::new(p).extension().and_then(|x| x.to_str()) == Some("js")
    });
    if !is_js && source.capabilities.is_some() {
        return Err(format!(
            "Hook '{}': 'capabilities' is only supported for JavaScript (file://*.js) hooks",
            source.url
        ));
    }
    if source.url.starts_with("http://") || source.url.starts_with("https://") {
        let policy_path = source
            .policy_path
            .as_deref()
            .unwrap_or(default_remote_path);
        Ok(Hook::Remote(RemoteHookEvaluator::new(
            &source.url,
            policy_path,
        )))
    } else if let Some(file_path) = source.url.strip_prefix("file://") {
        let path = Path::new(file_path);
        if is_js {
            // JS hook: `rule` names the global function, defaulting to the
            // phase name ("pre" / "post").
            let function = source.rule.clone().unwrap_or_else(|| {
                match phase {
                    Phase::Pre => "pre",
                    Phase::Post => "post",
                }
                .to_string()
            });
            let timeout_ms = source.timeout_ms.unwrap_or(JS_HOOK_DEFAULT_TIMEOUT_MS);
            let capabilities = source.capabilities.clone().unwrap_or_default();
            return Ok(Hook::LocalJs(LocalJsHookEvaluator::from_file(
                path, function, timeout_ms, capabilities,
            )?));
        }
        if path.extension().and_then(|x| x.to_str()) == Some("cedar") && !path.is_dir() {
            if source.rule.is_some() || source.policy_path.is_some() || source.timeout_ms.is_some() {
                return Err(format!(
                    "Hook '{}': Cedar hooks accept only 'url'",
                    source.url
                ));
            }
            return Ok(Hook::Cedar(CedarHookEvaluator::from_file(path)?));
        }
        let rule = source
            .rule
            .clone()
            .unwrap_or_else(|| default_local_rule.to_string());
        if path.is_dir() {
            Ok(Hook::Local(LocalHookEvaluator::from_directory(path, rule)?))
        } else {
            Ok(Hook::Local(LocalHookEvaluator::from_file(path, rule)?))
        }
    } else {
        Err(format!(
            "Unsupported hook URL scheme: '{}'. Use http://, https://, or file://",
            source.url
        ))
    }
}

/// Derive the default remote path / local rule for a hook phase from the
/// operation's policy defaults: `mcp/fetch` → `mcp/fetch/pre`,
/// `data.mcp.fetch.allow` → `data.mcp.fetch.pre`.
fn phase_defaults(
    default_remote_path: &str,
    default_local_rule: &str,
    phase: &Phase,
) -> (String, String) {
    let suffix = match phase {
        Phase::Pre => "pre",
        Phase::Post => "post",
    };
    let remote = format!("{}/{}", default_remote_path, suffix);
    let local = match default_local_rule.strip_suffix(".allow") {
        Some(prefix) => format!("{}.{}", prefix, suffix),
        None => format!("{}.{}", default_local_rule, suffix),
    };
    (remote, local)
}

/// Build the full [`HookChain`] for one operation from its `--policies-json`
/// entry: configured pre hooks in order, then the policy chain (if any
/// policies are configured) as the final pre hook, then post hooks.
///
/// `default_remote_path` / `default_local_rule` are the operation's *policy*
/// defaults (e.g. `"mcp/fetch"` / `"data.mcp.fetch.allow"`); hook defaults
/// are derived from them per phase.
pub fn build_hook_chain(
    op: &str,
    config: &OperationPolicies,
    default_remote_path: &str,
    default_local_rule: &str,
    caps: HookCaps,
) -> Result<HookChain, String> {
    if !caps.post && !config.post.is_empty() {
        return Err(format!(
            "post hooks are not supported for operation '{}'",
            op
        ));
    }

    if !config.stack.is_empty() {
        if !config.pre.is_empty() || !config.post.is_empty() {
            return Err(
                "'stack' is mutually exclusive with 'pre'/'post': a stack expresses both sides \
                 of the operation as layers"
                    .to_string(),
            );
        }
        return build_stack_chain(op, config, default_remote_path, default_local_rule, caps);
    }

    let (pre_remote, pre_rule) = phase_defaults(default_remote_path, default_local_rule, &Phase::Pre);
    let mut pre: Vec<Hook> = Vec::new();
    for source in &config.pre {
        pre.push(build_hook(source, &pre_remote, &pre_rule, &Phase::Pre)?);
    }

    // Policies are pre hooks — the last ones, so they gate the effective
    // input that will actually execute.
    if !config.policies.is_empty() {
        let chain = build_policy_chain(config, default_remote_path, default_local_rule)?;
        pre.push(Hook::Policy(Arc::new(chain)));
    }

    let (post_remote, post_rule) =
        phase_defaults(default_remote_path, default_local_rule, &Phase::Post);
    let mut post: Vec<Hook> = Vec::new();
    for source in &config.post {
        post.push(build_hook(source, &post_remote, &post_rule, &Phase::Post)?);
    }

    Ok(HookChain {
        op: op.to_string(),
        pre,
        post,
        input_mutation: caps.input_mutation,
        stack: Vec::new(),
    })
}

/// Build a layered stack chain from `config.stack` (fetch only for now).
///
/// Rules: `"@execute"` is required, unique, and last (the executor is the
/// innermost layer — nothing can run "after" it); `"@policy"` places the
/// `policies` chain (auto-appended before `@execute` when policies are
/// configured but not placed); `"@inject"` reserves the header-injection
/// slot filled by `FetchConfig::with_header_rules`. Place configured layers
/// before header injection and policy evaluation. When both are present,
/// injection precedes policy. JS sources use the layered `handle(input, next)`
/// contract. Rego, Cedar, and remote sources join as
/// gate/rewrite layers with pre-hook semantics. The same JS file may appear
/// only once per stack: layer calls through one file share a serialized
/// worker, so a nested self-call would deadlock.
fn build_stack_chain(
    op: &str,
    config: &OperationPolicies,
    default_remote_path: &str,
    default_local_rule: &str,
    caps: HookCaps,
) -> Result<HookChain, String> {
    let (pre_remote, pre_rule) = phase_defaults(default_remote_path, default_local_rule, &Phase::Pre);
    let mut layers: Vec<Layer> = Vec::new();
    let mut js_paths: Vec<String> = Vec::new();
    let mut saw_policy = false;
    let mut saw_inject = false;
    let mut saw_execute = false;
    for (i, entry) in config.stack.iter().enumerate() {
        if saw_execute {
            return Err(format!(
                "stack for '{}': '@execute' must be the last entry — the executor is the \
                 innermost layer, nothing can run after it",
                op
            ));
        }
        match entry {
            StackEntry::Execute { execute } => {
                // Full-mode operations only: gate-mode operations have no
                // layered output document a virtual executor could produce.
                if !matches!(op, "fetch" | "subprocess" | "mcp_tools") {
                    return Err(format!(
                        "stack for '{}': a virtual executor requires a layered output \
                         document; this operation runs gate-mode stacks and keeps its \
                         real executor",
                        op
                    ));
                }
                let is_js = execute.url.strip_prefix("file://").is_some_and(|p| {
                    Path::new(p).extension().and_then(|x| x.to_str()) == Some("js")
                });
                if !is_js {
                    return Err(format!(
                        "stack for '{}': a virtual executor must be a JavaScript \
                         (file://*.js) source",
                        op
                    ));
                }
                let file_path = execute.url.strip_prefix("file://").unwrap().to_string();
                if js_paths.contains(&file_path) {
                    return Err(format!(
                        "stack for '{}': JS file '{}' appears more than once — layer calls \
                         through one file share a serialized worker, so a nested self-call \
                         would deadlock",
                        op, file_path
                    ));
                }
                js_paths.push(file_path.clone());
                let function = execute.rule.clone().unwrap_or_else(|| "handle".to_string());
                let timeout_ms = execute.timeout_ms.unwrap_or(JS_LAYER_DEFAULT_TIMEOUT_MS);
                let capabilities = execute.capabilities.clone().unwrap_or_default();
                layers.push(Layer::VirtualJs(LocalJsHookEvaluator::from_file(
                    Path::new(&file_path),
                    function,
                    timeout_ms,
                    capabilities,
                )?));
                saw_execute = true;
            }
            StackEntry::Builtin(name) => match name.as_str() {
                "@execute" => {
                    saw_execute = true;
                }
                "@policy" => {
                    if saw_policy {
                        return Err(format!("stack for '{}': duplicate '@policy'", op));
                    }
                    if config.policies.is_empty() {
                        return Err(format!(
                            "stack for '{}': '@policy' requires a non-empty 'policies' list",
                            op
                        ));
                    }
                    saw_policy = true;
                    let chain =
                        build_policy_chain(config, default_remote_path, default_local_rule)?;
                    layers.push(Layer::Gate(Hook::Policy(Arc::new(chain))));
                }
                "@inject" => {
                    if op != "fetch" {
                        return Err(format!(
                            "stack for '{}': '@inject' is a fetch built-in (header injection)",
                            op
                        ));
                    }
                    if saw_inject {
                        return Err(format!("stack for '{}': duplicate '@inject'", op));
                    }
                    if saw_policy {
                        return Err(format!(
                            "stack for '{}': '@inject' must precede '@policy' so credentials are \
                             bound before the final authorization gate",
                            op
                        ));
                    }
                    saw_inject = true;
                    layers.push(Layer::InjectSlot);
                }
                other => {
                    return Err(format!(
                        "stack for '{}': unknown built-in '{}' (supported: @inject, @policy, @execute)",
                        op, other
                    ));
                }
            },
            StackEntry::Source(source) => {
                if saw_inject || saw_policy {
                    let gate = if saw_policy { "@policy" } else { "@inject" };
                    return Err(format!(
                        "stack for '{}': configured layer at position {} follows '{}' — \
                         '@inject' and '@policy' must be the final gates immediately before \
                         '@execute'",
                        op,
                        i + 1,
                        gate
                    ));
                }
                let is_js = source.url.strip_prefix("file://").is_some_and(|p| {
                    Path::new(p).extension().and_then(|x| x.to_str()) == Some("js")
                });
                if is_js {
                    let file_path = source.url.strip_prefix("file://").unwrap().to_string();
                    if js_paths.contains(&file_path) {
                        return Err(format!(
                            "stack for '{}': JS file '{}' appears more than once — layer calls \
                             through one file share a serialized worker, so a nested self-call \
                             would deadlock",
                            op, file_path
                        ));
                    }
                    js_paths.push(file_path.clone());
                    let function = source.rule.clone().unwrap_or_else(|| "handle".to_string());
                    let timeout_ms = source
                        .timeout_ms
                        .unwrap_or(JS_LAYER_DEFAULT_TIMEOUT_MS);
                    let capabilities = source.capabilities.clone().unwrap_or_default();
                    layers.push(Layer::Js(LocalJsHookEvaluator::from_file(
                        Path::new(&file_path),
                        function,
                        timeout_ms,
                        capabilities,
                    )?));
                } else {
                    layers.push(Layer::Gate(build_hook(
                        source,
                        &pre_remote,
                        &pre_rule,
                        &Phase::Pre,
                    )?));
                }
            }
        }
    }
    if !saw_execute {
        return Err(format!(
            "stack for '{}': '@execute' (or a virtual 'execute' entry) is required as the \
             last entry",
            op
        ));
    }
    if !saw_policy && !config.policies.is_empty() {
        // Policies configured but not placed: keep the chain-mode guarantee
        // and gate the effective input right before execution (before a
        // virtual executor, when one terminates the stack).
        let chain = build_policy_chain(config, default_remote_path, default_local_rule)?;
        let at = if matches!(layers.last(), Some(Layer::VirtualJs(_))) {
            layers.len() - 1
        } else {
            layers.len()
        };
        layers.insert(at, Layer::Gate(Hook::Policy(Arc::new(chain))));
    }
    Ok(HookChain {
        op: op.to_string(),
        pre: Vec::new(),
        post: Vec::new(),
        input_mutation: caps.input_mutation,
        stack: layers,
    })
}

// ── Tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::opa::{EvalMode, PolicySource};
    use std::io::Write;

    fn write_rego(dir: &std::path::Path, name: &str, content: &str) -> std::path::PathBuf {
        let path = dir.join(name);
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(content.as_bytes()).unwrap();
        path
    }

    fn op_config(
        policies: Vec<PolicySource>,
        pre: Vec<HookSource>,
        post: Vec<HookSource>,
    ) -> OperationPolicies {
        OperationPolicies {
            mode: EvalMode::All,
            policies,
            pre,
            post,
            stack: Vec::new(),
        }
    }

    fn file_hook(path: &std::path::Path, rule: &str) -> HookSource {
        HookSource {
            url: format!("file://{}", path.display()),
            policy_path: None,
            rule: Some(rule.to_string()),
            timeout_ms: None,
            capabilities: None,
        }
    }

    const CAPS_FULL: HookCaps = HookCaps {
        input_mutation: true,
        post: true,
    };
    const CAPS_GATE_ONLY: HookCaps = HookCaps {
        input_mutation: false,
        post: false,
    };

    #[tokio::test]
    async fn cedar_hook_gates_effective_input_and_output() {
        let dir = tempfile::tempdir().unwrap();
        let rego = write_rego(
            dir.path(),
            "rewrite.rego",
            r#"
            package t
            pre := {"input": {"method": "GET", "port": null}}
        "#,
        );
        let cedar = dir.path().join("gate.cedar");
        std::fs::write(
            &cedar,
            r#"
            permit(principal == HookPrincipal::"sandbox", action == Action::"pre",
                   resource == HookResource::"fetch")
            when { context.input.method == "GET" && context.input.port == Json::"null" };
            permit(principal, action == Action::"post", resource);
            forbid(principal, action == Action::"post", resource)
            when { context.input.method == "GET" && context.output.status >= 400 };
        "#,
        )
        .unwrap();
        let source: HookSource = serde_json::from_value(
            serde_json::json!({"url": format!("file://{}", cedar.display())}),
        )
        .unwrap();
        let chain = build_hook_chain(
            "fetch",
            &op_config(
                vec![],
                vec![file_hook(&rego, "data.t.pre"), source.clone()],
                vec![source],
            ),
            "mcp/fetch",
            "data.mcp.fetch.allow",
            CAPS_FULL,
        )
        .unwrap();

        let PreOutcome::Allow(input) = chain
            .run_pre(serde_json::json!({"method": "POST"}))
            .await
            .unwrap()
        else {
            panic!("Cedar should permit the rewritten input");
        };
        let output = serde_json::json!({"status": 200});
        assert!(matches!(
            chain.run_post(&input, output.clone()).await.unwrap(),
            PostOutcome::Allow(value) if value == output
        ));
        assert!(matches!(
            chain
                .run_post(&input, serde_json::json!({"status": 500}))
                .await
                .unwrap(),
            PostOutcome::Deny(reason) if reason == "denied by post hook (Cedar forbid matched)"
        ));
    }

    #[test]
    fn shipped_fetch_hooks_cedar_example_evaluates() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../policies/fetch_hooks.cedar");
        let evaluator = CedarHookEvaluator::from_file(&path).unwrap();
        let https = serde_json::json!({"url_parsed": {"scheme": "https", "port": null}});
        let http = serde_json::json!({"url_parsed": {"scheme": "http", "port": null}});
        assert_eq!(
            evaluator.deny_reason(&Phase::Pre, &https, "fetch").unwrap(),
            None
        );
        assert_eq!(
            evaluator.deny_reason(&Phase::Pre, &http, "fetch").unwrap(),
            Some("no Cedar permit matched")
        );
    }

    #[tokio::test]
    async fn cedar_hook_gates_stack_descent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gate.cedar");
        std::fs::write(
            &path,
            r#"
            permit(principal, action == Action::"pre", resource == HookResource::"filesystem")
            when { context.input.operation == "readFile" };
        "#,
        )
        .unwrap();
        let config = serde_json::from_value(serde_json::json!({
            "stack": [{"url": format!("file://{}", path.display())}, "@execute"]
        }))
        .unwrap();
        let chain = build_hook_chain(
            "filesystem",
            &config,
            "mcp/filesystem",
            "data.mcp.filesystem.allow",
            CAPS_GATE_ONLY,
        )
        .unwrap();

        let read = serde_json::json!({"operation": "readFile", "path": "/x"});
        assert_eq!(
            chain
                .run_stack_gate(read.clone(), |_| Ok(()))
                .await
                .unwrap(),
            read
        );
        let write = serde_json::json!({"operation": "writeFile", "path": "/x"});
        assert!(
            chain
                .run_stack_gate(write, |_| Ok(()))
                .await
                .unwrap_err()
                .contains("denied by pre hook")
        );
    }

    #[test]
    fn cedar_hook_denies_by_default_and_rejects_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gate.cedar");
        std::fs::write(
            &path,
            "permit(principal, action == Action::\"post\", resource);",
        )
        .unwrap();
        let evaluator = CedarHookEvaluator::from_file(&path).unwrap();
        let input = serde_json::json!({});
        assert_eq!(
            evaluator.deny_reason(&Phase::Pre, &input, "fetch").unwrap(),
            Some("no Cedar permit matched")
        );

        std::fs::write(
            &path,
            r#"
            permit(principal, action, resource);
            forbid(principal, action, resource) when { context.input.missing };
        "#,
        )
        .unwrap();
        let evaluator = CedarHookEvaluator::from_file(&path).unwrap();
        assert!(
            evaluator
                .deny_reason(&Phase::Pre, &input, "fetch")
                .unwrap_err()
                .contains("Cedar hook evaluation failed")
        );

        std::fs::write(&path, "invalid Cedar").unwrap();
        assert!(
            CedarHookEvaluator::from_file(&path)
                .unwrap_err()
                .contains("Failed to parse Cedar hook")
        );
    }

    #[test]
    fn cedar_hook_represents_exact_decimals_and_rejects_unsupported_numbers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("result.cedar");
        std::fs::write(
            &path,
            r#"permit(principal, action, resource)
                when { context.output.score == decimal("1.25") };"#,
        )
        .unwrap();
        let evaluator = CedarHookEvaluator::from_file(&path).unwrap();
        let payload = serde_json::json!({"input": {}, "output": {"score": 1.25}});
        assert_eq!(
            evaluator
                .deny_reason(&Phase::Post, &payload, "mcp_tools")
                .unwrap(),
            None
        );

        for score in [serde_json::json!(1.23456), serde_json::json!(u64::MAX)] {
            let payload = serde_json::json!({"input": {}, "output": {"score": score}});
            assert!(
                evaluator
                    .deny_reason(&Phase::Post, &payload, "mcp_tools")
                    .unwrap_err()
                    .contains("Invalid Cedar hook context")
            );
        }
    }

    // ── Pre hook basics ──────────────────────────────────────────────────

    #[tokio::test]
    async fn pre_hook_bool_true_abstains() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_rego(
            dir.path(),
            "h.rego",
            "package t\ndefault pre = true\n",
        );
        let chain = build_hook_chain(
            "test",
            &op_config(vec![], vec![file_hook(&path, "data.t.pre")], vec![]),
            "mcp/test",
            "data.t.allow",
            CAPS_FULL,
        )
        .unwrap();

        let input = serde_json::json!({"x": 1});
        match chain.run_pre(input.clone()).await.unwrap() {
            PreOutcome::Deny(msg) => assert!(msg.contains("no pre-hook approved")),
            other => panic!("expected denial, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn pre_hook_bool_false_denies() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_rego(dir.path(), "h.rego", "package t\ndefault pre = false\n");
        let chain = build_hook_chain(
            "test",
            &op_config(vec![], vec![file_hook(&path, "data.t.pre")], vec![]),
            "mcp/test",
            "data.t.allow",
            CAPS_FULL,
        )
        .unwrap();

        match chain.run_pre(serde_json::json!({})).await.unwrap() {
            PreOutcome::Deny(msg) => assert_eq!(msg, "denied by pre hook"),
            other => panic!("expected deny, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn pre_hook_deny_with_reason() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_rego(
            dir.path(),
            "h.rego",
            r#"
package t
pre := {"allow": false, "reason": "quota exceeded"} if {
    input.big == true
}
"#,
        );
        let chain = build_hook_chain(
            "test",
            &op_config(vec![], vec![file_hook(&path, "data.t.pre")], vec![]),
            "mcp/test",
            "data.t.allow",
            CAPS_FULL,
        )
        .unwrap();

        match chain.run_pre(serde_json::json!({"big": true})).await.unwrap() {
            PreOutcome::Deny(msg) => assert_eq!(msg, "denied by pre hook (quota exceeded)"),
            other => panic!("expected deny, got {:?}", other),
        }
        // Rule undefined for this input → the hook abstains.
        match chain.run_pre(serde_json::json!({"big": false})).await.unwrap() {
            PreOutcome::Deny(msg) => assert!(msg.contains("no pre-hook approved")),
            other => panic!("expected allow, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn pre_hook_mutates_input() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_rego(
            dir.path(),
            "h.rego",
            r#"
package t
pre := {"allow": true, "input": object.union(input, {"tagged": true})} if {
    not input.tagged
}
"#,
        );
        let chain = build_hook_chain(
            "test",
            &op_config(vec![], vec![file_hook(&path, "data.t.pre")], vec![]),
            "mcp/test",
            "data.t.allow",
            CAPS_FULL,
        )
        .unwrap();

        match chain.run_pre(serde_json::json!({"x": 1})).await.unwrap() {
            PreOutcome::Allow(v) => {
                assert_eq!(v, serde_json::json!({"x": 1, "tagged": true}))
            }
            other => panic!("expected allow, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn pre_hooks_compose_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let a = write_rego(
            dir.path(),
            "a.rego",
            r#"
package a
pre := {"allow": true, "input": object.union(input, {"steps": ["a"]})} if { not input.steps }
"#,
        );
        let b = write_rego(
            dir.path(),
            "b.rego",
            r#"
package b
pre := {"allow": true, "input": object.union(input, {"steps": array.concat(input.steps, ["b"])})} if {
    input.steps
}
"#,
        );
        let chain = build_hook_chain(
            "test",
            &op_config(
                vec![],
                vec![file_hook(&a, "data.a.pre"), file_hook(&b, "data.b.pre")],
                vec![],
            ),
            "mcp/test",
            "data.t.allow",
            CAPS_FULL,
        )
        .unwrap();

        match chain.run_pre(serde_json::json!({})).await.unwrap() {
            PreOutcome::Allow(v) => assert_eq!(v["steps"], serde_json::json!(["a", "b"])),
            other => panic!("expected allow, got {:?}", other),
        }
    }

    // ── Policies as pre hooks ────────────────────────────────────────────

    #[tokio::test]
    async fn policy_runs_after_mutating_pre_hooks() {
        // The hook rewrites method POST→GET; the policy only allows GET.
        // Because the policy is the final pre hook, the mutated input passes.
        let dir = tempfile::tempdir().unwrap();
        let hook = write_rego(
            dir.path(),
            "hook.rego",
            r#"
package h
pre := {"input": object.union(input, {"method": "GET"})} if {
    input.method == "POST"
}
"#,
        );
        let policy = write_rego(
            dir.path(),
            "policy.rego",
            r#"
package mcp.test
default allow = false
allow if { input.method == "GET" }
"#,
        );

        let chain = build_hook_chain(
            "test",
            &op_config(
                vec![PolicySource {
                    url: format!("file://{}", policy.display()),
                    policy_path: None,
                    rule: None,
                }],
                vec![file_hook(&hook, "data.h.pre")],
                vec![],
            ),
            "mcp/test",
            "data.mcp.test.allow",
            CAPS_FULL,
        )
        .unwrap();

        // POST is rewritten to GET before the policy sees it → allowed.
        match chain
            .run_pre(serde_json::json!({"method": "POST"}))
            .await
            .unwrap()
        {
            PreOutcome::Allow(v) => assert_eq!(v["method"], "GET"),
            other => panic!("expected allow, got {:?}", other),
        }

        // DELETE is untouched by the hook → the policy denies it.
        match chain
            .run_pre(serde_json::json!({"method": "DELETE"}))
            .await
            .unwrap()
        {
            PreOutcome::Deny(msg) => assert_eq!(msg, "denied by policy"),
            other => panic!("expected deny, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn from_policy_wraps_chain_as_pre_hook() {
        let dir = tempfile::tempdir().unwrap();
        let policy = write_rego(
            dir.path(),
            "p.rego",
            "package mcp.test\ndefault allow = false\nallow if { input.ok == true }\n",
        );
        let eval = crate::engine::opa::LocalPolicyEvaluator::from_file(
            &policy,
            "data.mcp.test.allow".to_string(),
        )
        .unwrap();
        let policy_chain = Arc::new(PolicyChain::new(
            vec![crate::engine::opa::PolicyEvaluatorKind::Local(eval)],
            EvalMode::All,
        ));
        let chain = HookChain::from_policy("test", policy_chain);

        match chain.run_pre(serde_json::json!({"ok": true})).await.unwrap() {
            PreOutcome::Allow(_) => {}
            other => panic!("expected allow, got {:?}", other),
        }
        match chain.run_pre(serde_json::json!({"ok": false})).await.unwrap() {
            PreOutcome::Deny(msg) => assert_eq!(msg, "denied by policy"),
            other => panic!("expected deny, got {:?}", other),
        }
    }

    // ── Mutation capability enforcement ──────────────────────────────────

    #[tokio::test]
    async fn mutation_fails_closed_on_gate_only_op() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_rego(
            dir.path(),
            "h.rego",
            r#"
package t
pre := {"input": object.union(input, {"rewritten": true})}
"#,
        );
        let chain = build_hook_chain(
            "websocket",
            &op_config(vec![], vec![file_hook(&path, "data.t.pre")], vec![]),
            "mcp/websocket",
            "data.mcp.websocket.allow",
            CAPS_GATE_ONLY,
        )
        .unwrap();

        let err = chain
            .run_pre(serde_json::json!({"url": "wss://x"}))
            .await
            .expect_err("mutation on a gate-only op must fail");
        assert!(err.contains("does not support input mutation"), "got: {err}");
    }

    #[tokio::test]
    async fn post_hooks_rejected_for_unsupported_op() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_rego(dir.path(), "h.rego", "package t\ndefault post = true\n");
        let err = build_hook_chain(
            "websocket",
            &op_config(vec![], vec![], vec![file_hook(&path, "data.t.post")]),
            "mcp/websocket",
            "data.mcp.websocket.allow",
            CAPS_GATE_ONLY,
        )
        .expect_err("post hooks on an unsupported op must fail at build");
        assert!(err.contains("post hooks are not supported"), "got: {err}");
    }

    // ── Post hooks ───────────────────────────────────────────────────────

    #[tokio::test]
    async fn post_hook_mutates_output() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_rego(
            dir.path(),
            "h.rego",
            r#"
package t
post := {"output": object.union(input.output, {"redacted": true})} if {
    input.output.secret
}
"#,
        );
        let chain = build_hook_chain(
            "test",
            &op_config(vec![], vec![], vec![file_hook(&path, "data.t.post")]),
            "mcp/test",
            "data.t.allow",
            CAPS_FULL,
        )
        .unwrap();
        assert!(chain.has_post());

        let input = serde_json::json!({"op": "x"});
        match chain
            .run_post(&input, serde_json::json!({"secret": "hunter2"}))
            .await
            .unwrap()
        {
            PostOutcome::Allow(v) => {
                assert_eq!(v["redacted"], true);
                assert_eq!(v["secret"], "hunter2");
            }
            other => panic!("expected allow, got {:?}", other),
        }

        // No secret → rule undefined → output untouched.
        match chain
            .run_post(&input, serde_json::json!({"public": 1}))
            .await
            .unwrap()
        {
            PostOutcome::Allow(v) => assert_eq!(v, serde_json::json!({"public": 1})),
            other => panic!("expected allow, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn post_hook_sees_input_and_denies() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_rego(
            dir.path(),
            "h.rego",
            r#"
package t
post := {"allow": false, "reason": "response too large"} if {
    input.input.method == "GET"
    input.output.size > 100
}
"#,
        );
        let chain = build_hook_chain(
            "test",
            &op_config(vec![], vec![], vec![file_hook(&path, "data.t.post")]),
            "mcp/test",
            "data.t.allow",
            CAPS_FULL,
        )
        .unwrap();

        let input = serde_json::json!({"method": "GET"});
        match chain
            .run_post(&input, serde_json::json!({"size": 500}))
            .await
            .unwrap()
        {
            PostOutcome::Deny(msg) => {
                assert_eq!(msg, "denied by post hook (response too large)")
            }
            other => panic!("expected deny, got {:?}", other),
        }
        match chain
            .run_post(&input, serde_json::json!({"size": 5}))
            .await
            .unwrap()
        {
            PostOutcome::Allow(_) => {}
            other => panic!("expected allow, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn post_hooks_compose_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let a = write_rego(
            dir.path(),
            "a.rego",
            r#"
package a
post := {"output": object.union(input.output, {"n": input.output.n + 1})}
"#,
        );
        let b = write_rego(
            dir.path(),
            "b.rego",
            r#"
package b
post := {"output": object.union(input.output, {"n": input.output.n * 10})}
"#,
        );
        let chain = build_hook_chain(
            "test",
            &op_config(
                vec![],
                vec![],
                vec![file_hook(&a, "data.a.post"), file_hook(&b, "data.b.post")],
            ),
            "mcp/test",
            "data.t.allow",
            CAPS_FULL,
        )
        .unwrap();

        // (0 + 1) * 10 = 10: order matters, so composition is observable.
        match chain
            .run_post(&serde_json::json!({}), serde_json::json!({"n": 0}))
            .await
            .unwrap()
        {
            PostOutcome::Allow(v) => assert_eq!(v["n"], 10),
            other => panic!("expected allow, got {:?}", other),
        }
    }

    // ── Normalization ────────────────────────────────────────────────────

    #[tokio::test]
    async fn normalizer_runs_after_each_mutation() {
        let dir = tempfile::tempdir().unwrap();
        let hook = write_rego(
            dir.path(),
            "h.rego",
            r#"
package t
pre := {"input": object.union(input, {"url": "http://example.com/x"})} if {
    input.url != "http://example.com/x"
}
"#,
        );
        // The policy checks the derived field, which only the normalizer sets.
        let policy = write_rego(
            dir.path(),
            "p.rego",
            r#"
package mcp.test
default allow = false
allow if { input.host == "example.com" }
"#,
        );
        let chain = build_hook_chain(
            "test",
            &op_config(
                vec![PolicySource {
                    url: format!("file://{}", policy.display()),
                    policy_path: None,
                    rule: None,
                }],
                vec![file_hook(&hook, "data.t.pre")],
                vec![],
            ),
            "mcp/test",
            "data.mcp.test.allow",
            CAPS_FULL,
        )
        .unwrap();

        let outcome = chain
            .run_pre_with(
                serde_json::json!({"url": "http://old.example.org/", "host": "old.example.org"}),
                |input| {
                    let url = input["url"].as_str().unwrap_or("").to_string();
                    let parsed = url::Url::parse(&url).map_err(|e| e.to_string())?;
                    input["host"] =
                        serde_json::json!(parsed.host_str().unwrap_or("").to_string());
                    Ok(())
                },
            )
            .await
            .unwrap();
        match outcome {
            PreOutcome::Allow(v) => {
                assert_eq!(v["url"], "http://example.com/x");
                assert_eq!(v["host"], "example.com");
            }
            other => panic!("expected allow, got {:?}", other),
        }
    }

    // ── Result parsing edge cases ────────────────────────────────────────

    #[tokio::test]
    async fn pre_hook_setting_output_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_rego(
            dir.path(),
            "h.rego",
            r#"
package t
pre := {"output": {"oops": true}}
"#,
        );
        let chain = build_hook_chain(
            "test",
            &op_config(vec![], vec![file_hook(&path, "data.t.pre")], vec![]),
            "mcp/test",
            "data.t.allow",
            CAPS_FULL,
        )
        .unwrap();
        let err = chain.run_pre(serde_json::json!({})).await.unwrap_err();
        assert!(err.contains("cannot set 'output'"), "got: {err}");
    }

    #[tokio::test]
    async fn hook_returning_non_object_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_rego(dir.path(), "h.rego", "package t\npre := 42\n");
        let chain = build_hook_chain(
            "test",
            &op_config(vec![], vec![file_hook(&path, "data.t.pre")], vec![]),
            "mcp/test",
            "data.t.allow",
            CAPS_FULL,
        )
        .unwrap();
        let err = chain.run_pre(serde_json::json!({})).await.unwrap_err();
        assert!(err.contains("boolean or an object"), "got: {err}");
    }

    // ── Builder defaults ─────────────────────────────────────────────────

    #[test]
    fn phase_defaults_derive_from_policy_defaults() {
        let (remote, local) = phase_defaults("mcp/fetch", "data.mcp.fetch.allow", &Phase::Pre);
        assert_eq!(remote, "mcp/fetch/pre");
        assert_eq!(local, "data.mcp.fetch.pre");
        let (remote, local) = phase_defaults("mcp/tools", "data.mcp.tools.allow", &Phase::Post);
        assert_eq!(remote, "mcp/tools/post");
        assert_eq!(local, "data.mcp.tools.post");
    }

    #[tokio::test]
    async fn default_rule_used_when_unset() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_rego(
            dir.path(),
            "h.rego",
            "package mcp.test\ndefault pre = false\n",
        );
        let chain = build_hook_chain(
            "test",
            &op_config(
                vec![],
                vec![HookSource {
                    url: format!("file://{}", path.display()),
                    policy_path: None,
                    rule: None, // → data.mcp.test.pre
                    timeout_ms: None,
                    capabilities: None,
                }],
                vec![],
            ),
            "mcp/test",
            "data.mcp.test.allow",
            CAPS_FULL,
        )
        .unwrap();
        match chain.run_pre(serde_json::json!({})).await.unwrap() {
            PreOutcome::Deny(_) => {}
            other => panic!("expected deny, got {:?}", other),
        }
    }

    #[test]
    fn invalid_scheme_rejected() {
        let err = build_hook_chain(
            "test",
            &op_config(
                vec![],
                vec![HookSource {
                    url: "ftp://example.com/h.rego".to_string(),
                    policy_path: None,
                    rule: None,
                    timeout_ms: None,
                    capabilities: None,
                }],
                vec![],
            ),
            "mcp/test",
            "data.t.allow",
            CAPS_FULL,
        )
        .expect_err("ftp:// must be rejected");
        assert!(err.contains("Unsupported hook URL scheme"), "got: {err}");
    }

    // ── Shipped example stays valid ──────────────────────────────────────

    #[tokio::test]
    async fn shipped_fetch_hooks_example_works() {
        let example = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../policies/fetch_hooks.rego");
        let chain = build_hook_chain(
            "fetch",
            &op_config(
                vec![],
                vec![HookSource {
                    url: format!("file://{}", example.display()),
                    policy_path: None,
                    rule: None, // → data.mcp.fetch.pre
                    timeout_ms: None,
                    capabilities: None,
                }],
                vec![HookSource {
                    url: format!("file://{}", example.display()),
                    policy_path: None,
                    rule: None, // → data.mcp.fetch.post
                    timeout_ms: None,
                    capabilities: None,
                }],
            ),
            "mcp/fetch",
            "data.mcp.fetch.allow",
            CAPS_FULL,
        )
        .unwrap();

        let chain = HookBuilder::from_chain(chain, CAPS_FULL)
            .pre(Hook::Policy(Arc::new(PolicyChain::allow_all())))
            .build()
            .unwrap();
        // http:// is upgraded to https://.
        let input = serde_json::json!({
            "url": "http://example.com/x",
            "url_parsed": {"query": ""},
        });
        match chain.run_pre(input).await.unwrap() {
            PreOutcome::Allow(v) => assert_eq!(v["url"], "https://example.com/x"),
            other => panic!("expected allow, got {:?}", other),
        }

        // Credentials in the query string are refused.
        let input = serde_json::json!({
            "url": "http://example.com/x?api_key=123",
            "url_parsed": {"query": "api_key=123"},
        });
        match chain.run_pre(input).await.unwrap() {
            PreOutcome::Deny(msg) => {
                assert_eq!(msg, "denied by pre hook (credentials in query string)")
            }
            other => panic!("expected deny, got {:?}", other),
        }

        // The sensitive response header is stripped; others survive.
        let input = serde_json::json!({"url": "https://example.com/x"});
        let output = serde_json::json!({
            "status": 200,
            "headers": {"x-internal-trace": "t-1", "content-type": "text/plain"},
        });
        match chain.run_post(&input, output).await.unwrap() {
            PostOutcome::Allow(v) => {
                assert!(v["headers"].get("x-internal-trace").is_none());
                assert_eq!(v["headers"]["content-type"], "text/plain");
            }
            other => panic!("expected allow, got {:?}", other),
        }
    }

    // ── JavaScript hooks ─────────────────────────────────────────────────

    static V8_INIT: std::sync::Once = std::sync::Once::new();

    fn ensure_v8() {
        V8_INIT.call_once(|| {
            crate::engine::initialize_v8();
        });
    }

    fn write_js(dir: &std::path::Path, name: &str, content: &str) -> std::path::PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, content).unwrap();
        path
    }

    fn js_hook(path: &std::path::Path, timeout_ms: Option<u64>) -> HookSource {
        HookSource {
            url: format!("file://{}", path.display()),
            policy_path: None,
            rule: None,
            timeout_ms,
            capabilities: None,
        }
    }

    #[tokio::test]
    async fn js_pre_hook_mutates_denies_and_abstains() {
        ensure_v8();
        let dir = tempfile::tempdir().unwrap();
        let path = write_js(
            dir.path(),
            "hook.js",
            r#"
function pre(input) {
    if (input.method === "TRACE") {
        return { allow: false, reason: "TRACE forbidden" };
    }
    if (input.url.startsWith("http://")) {
        return { allow: true, input: { ...input, url: "https://" + input.url.slice(7) } };
    }
    // undefined = abstain
}
"#,
        );
        let chain = build_hook_chain(
            "test",
            &op_config(vec![], vec![js_hook(&path, None)], vec![]),
            "mcp/test",
            "data.mcp.test.allow",
            CAPS_FULL,
        )
        .unwrap();

        match chain
            .run_pre(serde_json::json!({"url": "http://example.com/x", "method": "GET"}))
            .await
            .unwrap()
        {
            PreOutcome::Allow(v) => assert_eq!(v["url"], "https://example.com/x"),
            other => panic!("expected allow, got {:?}", other),
        }
        match chain
            .run_pre(serde_json::json!({"url": "https://example.com/x", "method": "TRACE"}))
            .await
            .unwrap()
        {
            PreOutcome::Deny(msg) => assert_eq!(msg, "denied by pre hook (TRACE forbidden)"),
            other => panic!("expected deny, got {:?}", other),
        }
        // Abstention alone cannot authorize a new attempt.
        let input = serde_json::json!({"url": "https://ok.example/x", "method": "GET"});
        match chain.run_pre(input.clone()).await.unwrap() {
            PreOutcome::Deny(msg) => assert!(msg.contains("no pre-hook approved")),
            other => panic!("expected denial, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn js_post_hook_sees_both_args_and_mutates_output() {
        ensure_v8();
        let dir = tempfile::tempdir().unwrap();
        let path = write_js(
            dir.path(),
            "hook.js",
            r#"
function post(input, output) {
    if (input.method === "GET" && output.secret) {
        const { secret, ...rest } = output;
        return { output: { ...rest, redacted: true } };
    }
}
"#,
        );
        let chain = build_hook_chain(
            "test",
            &op_config(vec![], vec![], vec![js_hook(&path, None)]),
            "mcp/test",
            "data.mcp.test.allow",
            CAPS_FULL,
        )
        .unwrap();

        let input = serde_json::json!({"method": "GET"});
        match chain
            .run_post(&input, serde_json::json!({"secret": "hunter2", "ok": 1}))
            .await
            .unwrap()
        {
            PostOutcome::Allow(v) => {
                assert!(v.get("secret").is_none());
                assert_eq!(v["redacted"], true);
                assert_eq!(v["ok"], 1);
            }
            other => panic!("expected allow, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn js_hook_exception_fails_the_operation() {
        ensure_v8();
        let dir = tempfile::tempdir().unwrap();
        let path = write_js(
            dir.path(),
            "hook.js",
            "function pre(input) { throw new Error('boom'); }\n",
        );
        let chain = build_hook_chain(
            "test",
            &op_config(vec![], vec![js_hook(&path, None)], vec![]),
            "mcp/test",
            "data.mcp.test.allow",
            CAPS_FULL,
        )
        .unwrap();
        let err = chain.run_pre(serde_json::json!({})).await.unwrap_err();
        assert!(err.contains("boom"), "got: {err}");
    }

    #[tokio::test]
    async fn js_hook_missing_function_errors() {
        ensure_v8();
        let dir = tempfile::tempdir().unwrap();
        let path = write_js(dir.path(), "hook.js", "function unrelated() {}\n");
        let chain = build_hook_chain(
            "test",
            &op_config(vec![], vec![js_hook(&path, None)], vec![]),
            "mcp/test",
            "data.mcp.test.allow",
            CAPS_FULL,
        )
        .unwrap();
        let err = chain.run_pre(serde_json::json!({})).await.unwrap_err();
        assert!(err.contains("'pre' is not defined"), "got: {err}");
    }

    #[tokio::test]
    async fn js_hook_state_persists_across_calls() {
        ensure_v8();
        let dir = tempfile::tempdir().unwrap();
        let path = write_js(
            dir.path(),
            "hook.js",
            r#"
let calls = 0;
function pre(input) {
    calls += 1;
    return { allow: true, input: { ...input, call_number: calls } };
}
"#,
        );
        let chain = build_hook_chain(
            "test",
            &op_config(vec![], vec![js_hook(&path, None)], vec![]),
            "mcp/test",
            "data.mcp.test.allow",
            CAPS_FULL,
        )
        .unwrap();

        for expected in 1..=3 {
            match chain.run_pre(serde_json::json!({})).await.unwrap() {
                PreOutcome::Allow(v) => assert_eq!(v["call_number"], expected),
                other => panic!("expected allow, got {:?}", other),
            }
        }
    }

    #[tokio::test]
    async fn js_hook_timeout_terminates_and_worker_recovers() {
        ensure_v8();
        let dir = tempfile::tempdir().unwrap();
        let path = write_js(
            dir.path(),
            "hook.js",
            r#"
function pre(input) {
    if (input.spin) { for (;;) {} }
    return { allow: true };
}
"#,
        );
        let chain = build_hook_chain(
            "test",
            &op_config(vec![], vec![js_hook(&path, Some(250))], vec![]),
            "mcp/test",
            "data.mcp.test.allow",
            CAPS_FULL,
        )
        .unwrap();

        let err = chain
            .run_pre(serde_json::json!({"spin": true}))
            .await
            .unwrap_err();
        assert!(err.contains("timed out"), "got: {err}");

        // The isolate was terminated and resumed; the next call works.
        match chain.run_pre(serde_json::json!({"spin": false})).await.unwrap() {
            PreOutcome::Allow(_) => {}
            other => panic!("expected allow after recovery, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn js_hook_may_be_async() {
        ensure_v8();
        let dir = tempfile::tempdir().unwrap();
        let path = write_js(
            dir.path(),
            "hook.js",
            r#"
async function pre(input) {
    if (input.block) return { allow: false, reason: "async deny" };
    return { allow: true, input: { ...input, tagged: true } };
}
"#,
        );
        let chain = build_hook_chain(
            "test",
            &op_config(vec![], vec![js_hook(&path, None)], vec![]),
            "mcp/test",
            "data.mcp.test.allow",
            CAPS_FULL,
        )
        .unwrap();
        match chain.run_pre(serde_json::json!({"block": false})).await.unwrap() {
            PreOutcome::Allow(v) => assert_eq!(v["tagged"], true),
            other => panic!("expected allow, got {:?}", other),
        }
        match chain.run_pre(serde_json::json!({"block": true})).await.unwrap() {
            PreOutcome::Deny(msg) => assert_eq!(msg, "denied by pre hook (async deny)"),
            other => panic!("expected deny, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn js_hook_with_fs_capability_writes_audit_log() {
        ensure_v8();
        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("audit.log");
        let path = write_js(
            dir.path(),
            "hook.js",
            &format!(
                r#"
const LOG = {log:?};
async function pre(input) {{
    await fs.appendFile(LOG, input.operation + " " + input.path + "\n");
    // abstain: observe, don't gate
}}
"#,
                log = log_path.to_string_lossy(),
            ),
        );
        let mut source = js_hook(&path, None);
        source.capabilities = Some(vec!["fs".to_string()]);
        let chain = build_hook_chain(
            "filesystem",
            &op_config(vec![], vec![source], vec![]),
            "mcp/filesystem",
            "data.mcp.filesystem.allow",
            CAPS_FULL,
        )
        .unwrap();
        let chain = HookBuilder::from_chain(chain, CAPS_FULL)
            .permissions(HookPermissions {
                filesystem: Some(Arc::new(PolicyChain::allow_all())),
                ..Default::default()
            })
            .build()
            .unwrap();

        for (op, p) in [("writeFile", "/data/a.txt"), ("readFile", "/data/b.txt")] {
            match chain
                .run_pre(serde_json::json!({"operation": op, "path": p}))
                .await
                .unwrap()
            {
                PreOutcome::Deny(msg) => assert!(msg.contains("no pre-hook approved")),
                other => panic!("expected allow, got {:?}", other),
            }
        }
        let log = std::fs::read_to_string(&log_path).unwrap();
        assert_eq!(log, "writeFile /data/a.txt\nreadFile /data/b.txt\n");
    }

    #[tokio::test]
    async fn js_hook_unknown_capability_is_a_startup_error() {
        ensure_v8();
        let dir = tempfile::tempdir().unwrap();
        let path = write_js(dir.path(), "hook.js", "function pre(input) {}\n");
        let mut source = js_hook(&path, None);
        source.capabilities = Some(vec!["subprocess".to_string()]);
        let err = build_hook_chain(
            "test",
            &op_config(vec![], vec![source], vec![]),
            "mcp/test",
            "data.mcp.test.allow",
            CAPS_FULL,
        )
        .unwrap_err();
        assert!(err.contains("unknown capability 'subprocess'"), "got: {err}");
    }

    #[tokio::test]
    async fn capabilities_on_rego_hook_is_a_startup_error() {
        ensure_v8();
        let dir = tempfile::tempdir().unwrap();
        let rego = dir.path().join("hook.rego");
        std::fs::write(&rego, "package mcp.test\n").unwrap();
        let mut source = js_hook(&rego, None);
        source.capabilities = Some(vec!["fs".to_string()]);
        let err = build_hook_chain(
            "test",
            &op_config(vec![], vec![source], vec![]),
            "mcp/test",
            "data.mcp.test.allow",
            CAPS_FULL,
        )
        .unwrap_err();
        assert!(
            err.contains("only supported for JavaScript"),
            "got: {err}"
        );
    }

    #[tokio::test]
    async fn shipped_audit_fs_hooks_js_example_evaluates() {
        ensure_v8();
        let example = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../policies/audit_fs_hooks.js");
        let mut source = js_hook(&example, None);
        source.capabilities = Some(vec!["fs".to_string()]);
        let chain = build_hook_chain(
            "filesystem",
            &op_config(vec![], vec![source], vec![]),
            "mcp/filesystem",
            "data.mcp.filesystem.allow",
            CAPS_FULL,
        )
        .unwrap();
        let chain = HookBuilder::from_chain(chain, CAPS_FULL)
            .permissions(HookPermissions {
                filesystem: Some(Arc::new(PolicyChain::allow_all())),
                ..Default::default()
            })
            .build()
            .unwrap();
        // A read op is not audited (no fs access), so this exercises the
        // example's eval + call path without touching its log location.
        match chain
            .run_pre(serde_json::json!({"operation": "readFile", "path": "/x"}))
            .await
            .unwrap()
        {
            PreOutcome::Deny(msg) => assert!(msg.contains("no pre-hook approved")),
            other => panic!("expected allow, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn shipped_fetch_hooks_js_example_works() {
        ensure_v8();
        let example = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../policies/fetch_hooks.js");
        let chain = build_hook_chain(
            "fetch",
            &op_config(
                vec![],
                vec![js_hook(&example, None)],
                vec![js_hook(&example, None)],
            ),
            "mcp/fetch",
            "data.mcp.fetch.allow",
            CAPS_FULL,
        )
        .unwrap();

        let chain = HookBuilder::from_chain(chain, CAPS_FULL)
            .pre(Hook::Policy(Arc::new(PolicyChain::allow_all())))
            .build()
            .unwrap();
        // http:// is upgraded to https://.
        let input = serde_json::json!({
            "url": "http://example.com/x",
            "url_parsed": {"query": ""},
        });
        match chain.run_pre(input).await.unwrap() {
            PreOutcome::Allow(v) => assert_eq!(v["url"], "https://example.com/x"),
            other => panic!("expected allow, got {:?}", other),
        }

        // Credentials in the query string are refused.
        let input = serde_json::json!({
            "url": "https://example.com/x?api_key=123",
            "url_parsed": {"query": "api_key=123"},
        });
        match chain.run_pre(input).await.unwrap() {
            PreOutcome::Deny(msg) => {
                assert_eq!(msg, "denied by pre hook (credentials in query string)")
            }
            other => panic!("expected deny, got {:?}", other),
        }

        // The sensitive response header is stripped; others survive.
        let input = serde_json::json!({"url": "https://example.com/x"});
        let output = serde_json::json!({
            "status": 200,
            "headers": {"x-internal-trace": "t-1", "content-type": "text/plain"},
        });
        match chain.run_post(&input, output).await.unwrap() {
            PostOutcome::Allow(v) => {
                assert!(v["headers"].get("x-internal-trace").is_none());
                assert_eq!(v["headers"]["content-type"], "text/plain");
            }
            other => panic!("expected allow, got {:?}", other),
        }
    }

    // ── stack validation ─────────────────────────────────────────────────

    fn stack_config(entries: Vec<StackEntry>) -> OperationPolicies {
        OperationPolicies {
            stack: entries,
            ..Default::default()
        }
    }

    fn builtin(name: &str) -> StackEntry {
        StackEntry::Builtin(name.to_string())
    }

    #[test]
    fn stack_requires_execute_last() {
        let err = build_hook_chain(
            "fetch",
            &stack_config(vec![]),
            "mcp/fetch",
            "data.mcp.fetch.allow",
            CAPS_FULL,
        );
        assert!(err.is_ok(), "empty stack is just chain mode");

        let err = build_hook_chain(
            "fetch",
            &stack_config(vec![builtin("@inject")]),
            "mcp/fetch",
            "data.mcp.fetch.allow",
            CAPS_FULL,
        )
        .unwrap_err();
        assert!(err.contains("is required as the last entry"), "got: {err}");

        let err = build_hook_chain(
            "fetch",
            &stack_config(vec![builtin("@execute"), builtin("@inject")]),
            "mcp/fetch",
            "data.mcp.fetch.allow",
            CAPS_FULL,
        )
        .unwrap_err();
        assert!(err.contains("must be the last entry"), "got: {err}");
    }

    #[test]
    fn stack_is_fetch_only_and_excludes_pre_post() {
        // Stacks build for every operation; "@inject" stays fetch-only.
        assert!(build_hook_chain(
            "filesystem",
            &stack_config(vec![builtin("@execute")]),
            "mcp/filesystem",
            "data.mcp.filesystem.allow",
            CAPS_FULL,
        )
        .is_ok());
        let err = build_hook_chain(
            "filesystem",
            &stack_config(vec![builtin("@inject"), builtin("@execute")]),
            "mcp/filesystem",
            "data.mcp.filesystem.allow",
            CAPS_FULL,
        )
        .unwrap_err();
        assert!(err.contains("fetch built-in"), "got: {err}");

        let dir = tempfile::tempdir().unwrap();
        let path = write_js(dir.path(), "hook.js", "function pre(input) {}\n");
        let mut config = stack_config(vec![builtin("@execute")]);
        config.pre = vec![js_hook(&path, None)];
        let err = build_hook_chain(
            "fetch",
            &config,
            "mcp/fetch",
            "data.mcp.fetch.allow",
            CAPS_FULL,
        )
        .unwrap_err();
        assert!(err.contains("mutually exclusive"), "got: {err}");
    }

    #[test]
    fn stack_rejects_policy_builtin_without_policies_and_duplicate_js() {
        let err = build_hook_chain(
            "fetch",
            &stack_config(vec![builtin("@policy"), builtin("@execute")]),
            "mcp/fetch",
            "data.mcp.fetch.allow",
            CAPS_FULL,
        )
        .unwrap_err();
        assert!(err.contains("requires a non-empty 'policies'"), "got: {err}");

        let dir = tempfile::tempdir().unwrap();
        let path = write_js(dir.path(), "layer.js", "function handle(i, n) { return n(i); }\n");
        let src = js_hook(&path, None);
        let err = build_hook_chain(
            "fetch",
            &stack_config(vec![
                StackEntry::Source(src.clone()),
                StackEntry::Source(src),
                builtin("@execute"),
            ]),
            "mcp/fetch",
            "data.mcp.fetch.allow",
            CAPS_FULL,
        )
        .unwrap_err();
        assert!(err.contains("appears more than once"), "got: {err}");
    }

    #[test]
    fn stack_security_gates_are_final_and_ordered() {
        let dir = tempfile::tempdir().unwrap();
        let layer = write_js(
            dir.path(),
            "layer.js",
            "function handle(input, next) { return next(input); }\n",
        );
        let policy = write_rego(
            dir.path(),
            "policy.rego",
            "package mcp.fetch\ndefault allow = true\n",
        );
        let policy_source = || PolicySource {
            url: format!("file://{}", policy.display()),
            policy_path: None,
            rule: None,
        };

        let mut policy_before_layer = stack_config(vec![
            builtin("@policy"),
            StackEntry::Source(js_hook(&layer, None)),
            builtin("@execute"),
        ]);
        policy_before_layer.policies = vec![policy_source()];
        let err = build_hook_chain(
            "fetch",
            &policy_before_layer,
            "mcp/fetch",
            "data.mcp.fetch.allow",
            CAPS_FULL,
        )
        .unwrap_err();
        assert!(err.contains("must be the final gates"), "got: {err}");

        let inject_before_layer = stack_config(vec![
            builtin("@inject"),
            StackEntry::Source(js_hook(&layer, None)),
            builtin("@execute"),
        ]);
        let err = build_hook_chain(
            "fetch",
            &inject_before_layer,
            "mcp/fetch",
            "data.mcp.fetch.allow",
            CAPS_FULL,
        )
        .unwrap_err();
        assert!(err.contains("must be the final gates"), "got: {err}");

        let mut policy_before_inject = stack_config(vec![
            builtin("@policy"),
            builtin("@inject"),
            builtin("@execute"),
        ]);
        policy_before_inject.policies = vec![policy_source()];
        let err = build_hook_chain(
            "fetch",
            &policy_before_inject,
            "mcp/fetch",
            "data.mcp.fetch.allow",
            CAPS_FULL,
        )
        .unwrap_err();
        assert!(err.contains("must precede '@policy'"), "got: {err}");

        let mut safe = stack_config(vec![
            StackEntry::Source(js_hook(&layer, None)),
            builtin("@inject"),
            builtin("@policy"),
            builtin("@execute"),
        ]);
        safe.policies = vec![policy_source()];
        let chain = build_hook_chain(
            "fetch",
            &safe,
            "mcp/fetch",
            "data.mcp.fetch.allow",
            CAPS_FULL,
        )
        .unwrap();
        assert!(matches!(
            chain.stack.as_slice(),
            [
                Layer::Js(_),
                Layer::InjectSlot,
                Layer::Gate(Hook::Policy(_))
            ]
        ));
    }

    #[test]
    fn stack_default_injection_precedes_virtual_executor() {
        let dir = tempfile::tempdir().unwrap();
        let executor = write_js(
            dir.path(),
            "executor.js",
            "function handle(input) { return { status: 200 }; }\n",
        );
        let mut chain = build_hook_chain(
            "fetch",
            &stack_config(vec![StackEntry::Execute {
                execute: js_hook(&executor, None),
            }]),
            "mcp/fetch",
            "data.mcp.fetch.allow",
            CAPS_FULL,
        )
        .unwrap();
        let rule = super::super::fetch::HeaderRule::static_header(
            "example.com".to_string(),
            vec![],
            "authorization".to_string(),
            "Bearer secret".to_string(),
        )
        .unwrap();

        chain.attach_stack_header_rules(vec![rule]);

        assert!(matches!(
            chain.stack.as_slice(),
            [Layer::Gate(Hook::FetchHeaderInject(_)), Layer::VirtualJs(_)]
        ));
    }

    // ── virtual executors ────────────────────────────────────────────────

    fn virtual_execute(path: &std::path::Path) -> StackEntry {
        StackEntry::Execute {
            execute: js_hook(path, None),
        }
    }

    #[test]
    fn virtual_executor_validation() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_js(dir.path(), "exec.js", "function handle(input) { return {}; }\n");

        // Gate-mode operations keep their real executor.
        let err = build_hook_chain(
            "filesystem",
            &stack_config(vec![virtual_execute(&path)]),
            "mcp/filesystem",
            "data.mcp.filesystem.allow",
            CAPS_FULL,
        )
        .unwrap_err();
        assert!(err.contains("gate-mode stacks"), "got: {err}");

        // Only JS sources can produce an output document.
        let rego = write_rego(dir.path(), "exec.rego", "package x\nallow = true\n");
        let err = build_hook_chain(
            "fetch",
            &stack_config(vec![StackEntry::Execute {
                execute: HookSource {
                    url: format!("file://{}", rego.display()),
                    policy_path: None,
                    rule: None,
                    timeout_ms: None,
                    capabilities: None,
                },
            }]),
            "mcp/fetch",
            "data.mcp.fetch.allow",
            CAPS_FULL,
        )
        .unwrap_err();
        assert!(err.contains("must be a JavaScript"), "got: {err}");

        // The executor is innermost: nothing may follow it.
        let layer = write_js(dir.path(), "layer.js", "function handle(i, n) { return n(i); }\n");
        let err = build_hook_chain(
            "fetch",
            &stack_config(vec![
                virtual_execute(&path),
                StackEntry::Source(js_hook(&layer, None)),
            ]),
            "mcp/fetch",
            "data.mcp.fetch.allow",
            CAPS_FULL,
        )
        .unwrap_err();
        assert!(err.contains("must be the last entry"), "got: {err}");
    }

    /// A real executor that must never run: virtual executors replace it.
    fn unreachable_executor() -> StackExecutor {
        Arc::new(|_input: Value| {
            Box::pin(async { Err("real executor reached — virtual executor should have replaced it".to_string()) })
                as std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value, String>> + Send>>
        })
    }

    #[tokio::test]
    async fn virtual_executor_replaces_real_executor_and_layers_compose_above() {
        ensure_v8();
        let dir = tempfile::tempdir().unwrap();
        let layer = write_js(
            dir.path(),
            "layer.js",
            r#"
async function handle(input, next) {
    const out = await next({ ...input, tagged: true });
    return { ...out, wrapped: true };
}
"#,
        );
        let exec = write_js(
            dir.path(),
            "exec.js",
            r#"
function handle(input) {
    return { status: 299, echoed: input.tagged === true };
}
"#,
        );
        let chain = build_hook_chain(
            "fetch",
            &stack_config(vec![
                StackEntry::Source(js_hook(&layer, None)),
                StackEntry::Source(file_hook(
                    &write_rego(
                        dir.path(),
                        "grant.rego",
                        r#"package test
pre := {"allow": true}"#,
                    ),
                    "data.test.pre",
                )),
                virtual_execute(&exec),
            ]),
            "mcp/fetch",
            "data.mcp.fetch.allow",
            CAPS_FULL,
        )
        .unwrap();
        let out = chain
            .run_stack_full(
                serde_json::json!({"operation": "fetch", "url": "https://example.com"}),
                |_| Ok(()),
                unreachable_executor(),
            )
            .await
            .unwrap();
        assert_eq!(out["status"], 299);
        assert_eq!(out["echoed"], true);
        assert_eq!(out["wrapped"], true);
    }

    #[tokio::test]
    async fn virtual_executor_output_is_validated() {
        ensure_v8();
        let dir = tempfile::tempdir().unwrap();

        // Returning undefined is "no output", not a silent null response.
        let exec = write_js(dir.path(), "exec.js", "function handle(input) {}\n");
        let chain = build_hook_chain(
            "fetch",
            &stack_config(vec![
                StackEntry::Source(file_hook(
                    &write_rego(
                        dir.path(),
                        "grant.rego",
                        r#"package test
pre := {"allow": true}"#,
                    ),
                    "data.test.pre",
                )),
                virtual_execute(&exec),
            ]),
            "mcp/fetch",
            "data.mcp.fetch.allow",
            CAPS_FULL,
        )
        .unwrap();
        let err = chain
            .run_stack_full(
                serde_json::json!({"operation": "fetch", "url": "https://example.com"}),
                |_| Ok(()),
                unreachable_executor(),
            )
            .await
            .unwrap_err();
        assert!(err.contains("returned no output"), "got: {err}");

        // A non-object result is rejected as well.
        let exec2 = write_js(dir.path(), "exec2.js", "function handle(input) { return 42; }\n");
        let chain = build_hook_chain(
            "fetch",
            &stack_config(vec![
                StackEntry::Source(file_hook(
                    &write_rego(
                        dir.path(),
                        "grant.rego",
                        r#"package test
pre := {"allow": true}"#,
                    ),
                    "data.test.pre",
                )),
                virtual_execute(&exec2),
            ]),
            "mcp/fetch",
            "data.mcp.fetch.allow",
            CAPS_FULL,
        )
        .unwrap();
        let err = chain
            .run_stack_full(
                serde_json::json!({"operation": "fetch", "url": "https://example.com"}),
                |_| Ok(()),
                unreachable_executor(),
            )
            .await
            .unwrap_err();
        assert!(err.contains("output document"), "got: {err}");
    }

    #[tokio::test]
    async fn virtual_executor_still_gated_by_unplaced_policy() {
        ensure_v8();
        let dir = tempfile::tempdir().unwrap();
        let exec = write_js(
            dir.path(),
            "exec.js",
            "function handle(input) { return { status: 200 }; }\n",
        );
        let policy = write_rego(
            dir.path(),
            "fetch.rego",
            r#"
package mcp.fetch

default allow = false

allow if {
    input.url == "https://allowed.example"
}
"#,
        );
        let mut config = stack_config(vec![virtual_execute(&exec)]);
        config.policies = vec![PolicySource {
            url: format!("file://{}", policy.display()),
            policy_path: None,
            rule: None,
        }];
        let chain = build_hook_chain(
            "fetch",
            &config,
            "mcp/fetch",
            "data.mcp.fetch.allow",
            CAPS_FULL,
        )
        .unwrap();

        // The auto-placed policy gates BEFORE the virtual executor runs.
        let err = chain
            .run_stack_full(
                serde_json::json!({"operation": "fetch", "url": "https://blocked.example"}),
                |_| Ok(()),
                unreachable_executor(),
            )
            .await
            .unwrap_err();
        assert!(err.contains("denied by policy"), "got: {err}");

        let out = chain
            .run_stack_full(
                serde_json::json!({"operation": "fetch", "url": "https://allowed.example"}),
                |_| Ok(()),
                unreachable_executor(),
            )
            .await
            .unwrap();
        assert_eq!(out["status"], 200);
    }

    // ── gate-mode stacks ─────────────────────────────────────────────────

    const CAPS_GATE: HookCaps = HookCaps {
        input_mutation: false,
        post: false,
    };

    fn stack_with_js(dir: &std::path::Path, body: &str) -> OperationPolicies {
        let path = write_js(dir, "layer.js", body);
        stack_config(vec![
            StackEntry::Source(js_hook(&path, None)),
            StackEntry::Source(file_hook(
                &write_rego(
                    dir,
                    "grant.rego",
                    r#"package test
pre := {"allow": true}"#,
                ),
                "data.test.pre",
            )),
            builtin("@execute"),
        ])
    }

    #[tokio::test]
    async fn gate_mode_rejects_synthetic_output_and_double_execute() {
        ensure_v8();
        let dir = tempfile::tempdir().unwrap();

        let chain = build_hook_chain(
            "filesystem",
            &stack_with_js(dir.path(), r#"
async function handle(input, next) { return { fake: true }; }
"#),
            "mcp/filesystem",
            "data.mcp.filesystem.allow",
            CAPS_FULL,
        )
        .unwrap();
        let err = chain
            .run_stack_gate(serde_json::json!({"operation": "readFile", "path": "/x"}), |_| Ok(()))
            .await
            .unwrap_err();
        assert!(err.contains("no layered output"), "got: {err}");

        let chain = build_hook_chain(
            "filesystem",
            &stack_with_js(dir.path(), r#"
async function handle(input, next) { await next(input); return next(input); }
"#),
            "mcp/filesystem",
            "data.mcp.filesystem.allow",
            CAPS_FULL,
        )
        .unwrap();
        let err = chain
            .run_stack_gate(serde_json::json!({"operation": "readFile", "path": "/x"}), |_| Ok(()))
            .await
            .unwrap_err();
        assert!(err.contains("reached only once"), "got: {err}");

        let chain = build_hook_chain(
            "filesystem",
            &stack_with_js(dir.path(), r#"
async function handle(input, next) { return null; }
"#),
            "mcp/filesystem",
            "data.mcp.filesystem.allow",
            CAPS_FULL,
        )
        .unwrap();
        let err = chain
            .run_stack_gate(serde_json::json!({"operation": "readFile", "path": "/x"}), |_| Ok(()))
            .await
            .unwrap_err();
        // A null return with no next() reads as "layer returned no output".
        assert!(
            err.contains("returned no output") || err.contains("without reaching"),
            "got: {err}"
        );
    }

    #[tokio::test]
    async fn gate_mode_mutation_rules_follow_op_capabilities() {
        ensure_v8();
        let dir = tempfile::tempdir().unwrap();
        let body = r#"
async function handle(input, next) {
    return next({ ...input, path: "/rewritten" });
}
"#;
        // Mutation-capable op: the rewrite is captured.
        let chain = build_hook_chain(
            "filesystem",
            &stack_with_js(dir.path(), body),
            "mcp/filesystem",
            "data.mcp.filesystem.allow",
            CAPS_FULL,
        )
        .unwrap();
        let eff = chain
            .run_stack_gate(serde_json::json!({"operation": "readFile", "path": "/x"}), |_| Ok(()))
            .await
            .unwrap();
        assert_eq!(eff["path"], "/rewritten");

        // Gate-only op: the same rewrite fails closed.
        let body_ws = r#"
async function handle(input, next) {
    return next({ ...input, url: "wss://elsewhere" });
}
"#;
        let chain = build_hook_chain(
            "websocket",
            &stack_with_js(dir.path(), body_ws),
            "mcp/websocket",
            "data.mcp.websocket.allow",
            CAPS_GATE,
        )
        .unwrap();
        let err = chain
            .run_stack_gate(
                serde_json::json!({"operation": "websocket_connect", "url": "wss://ok"}),
                |_| Ok(()),
            )
            .await
            .unwrap_err();
        assert!(err.contains("does not support"), "got: {err}");
    }

    // ── verify_operation ─────────────────────────────────────────────────

    #[test]
    fn verify_operation_accepts_match_and_rejects_spoof() {
        let ok = serde_json::json!({"operation": "writeFile", "path": "/x"});
        assert!(verify_operation(&ok, "writeFile", "fs.writeFile").is_ok());

        let spoofed = serde_json::json!({"operation": "readFile", "path": "/x"});
        let err = verify_operation(&spoofed, "writeFile", "fs.writeFile").unwrap_err();
        assert!(err.contains("pre hook changed 'operation'"), "got: {err}");

        let dropped = serde_json::json!({"path": "/x"});
        let err = verify_operation(&dropped, "writeFile", "fs.writeFile").unwrap_err();
        assert!(err.contains("got None"), "got: {err}");
    }

    // ── Remote hooks (OPA-style HTTP endpoint) ───────────────────────────

    #[tokio::test]
    async fn remote_hook_mutates_and_denies() {
        use axum::{Json, Router, routing::post};

        // A tiny OPA-shaped endpoint: rewrites method HEAD→GET, denies TRACE.
        async fn pre_handler(Json(body): Json<Value>) -> Json<Value> {
            let input = &body["input"];
            let result = match input["method"].as_str() {
                Some("TRACE") => {
                    serde_json::json!({"allow": false, "reason": "TRACE forbidden"})
                }
                Some("HEAD") => {
                    let mut mutated = input.clone();
                    mutated["method"] = serde_json::json!("GET");
                    serde_json::json!({"input": mutated})
                }
                _ => serde_json::json!(true),
            };
            Json(serde_json::json!({"result": result}))
        }

        let app = Router::new().route("/v1/data/mcp/test/pre", post(pre_handler));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let chain = build_hook_chain(
            "test",
            &op_config(
                vec![],
                vec![HookSource {
                    url: format!("http://{}", addr),
                    policy_path: None, // → mcp/test/pre
                    rule: None,
                    timeout_ms: None,
                    capabilities: None,
                }],
                vec![],
            ),
            "mcp/test",
            "data.mcp.test.allow",
            CAPS_FULL,
        )
        .unwrap();

        assert!(
            chain
                .run_pre(serde_json::json!({"method":"HEAD"}))
                .await
                .is_err()
        );
        let dir = tempfile::tempdir().unwrap();
        let file = write_rego(
            dir.path(),
            "local.rego",
            "package local\ndefault allow = true",
        );
        let local =
            crate::engine::opa::LocalPolicyEvaluator::from_file(file, "data.local.allow".into())
                .unwrap();
        let chain = HookBuilder::from_chain(chain, CAPS_FULL)
            .permissions(HookPermissions {
                evaluator: Some(Arc::new(local)),
                ..Default::default()
            })
            .pre(Hook::Policy(Arc::new(PolicyChain::allow_all())))
            .build()
            .unwrap();
        match chain
            .run_pre(serde_json::json!({"method": "HEAD"}))
            .await
            .unwrap()
        {
            PreOutcome::Allow(v) => assert_eq!(v["method"], "GET"),
            other => panic!("expected allow, got {:?}", other),
        }
        match chain
            .run_pre(serde_json::json!({"method": "TRACE"}))
            .await
            .unwrap()
        {
            PreOutcome::Deny(msg) => assert_eq!(msg, "denied by pre hook (TRACE forbidden)"),
            other => panic!("expected deny, got {:?}", other),
        }
        match chain
            .run_pre(serde_json::json!({"method": "GET"}))
            .await
            .unwrap()
        {
            PreOutcome::Allow(v) => assert_eq!(v["method"], "GET"),
            other => panic!("expected allow, got {:?}", other),
        }
    }
}
