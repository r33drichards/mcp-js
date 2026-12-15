//! Open Policy Agent (OPA) policy evaluation.
//!
//! Supports two evaluator backends:
//! - **Remote**: queries an OPA REST API server (`http://` / `https://` URLs)
//! - **Local**: evaluates Rego files on disk via `regorus` (`file://` URLs)
//!
//! Multiple evaluators can be composed into a [`PolicyChain`] with configurable
//! evaluation mode (all-must-allow or any-allows).

use std::path::Path;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

// ── Remote (OPA REST API) evaluator ──────────────────────────────────────

/// Async OPA client that queries a remote OPA server via its REST API.
#[derive(Clone, Debug)]
pub struct OpaClient {
    base_url: String,
    client: reqwest::Client,
    approval: Option<std::sync::Arc<LocalPolicyEvaluator>>,
}

#[derive(Serialize)]
struct OpaRequest<T: Serialize> {
    input: T,
}

#[derive(Deserialize)]
struct OpaResponse {
    result: Option<OpaResultBody>,
}

#[derive(Deserialize)]
struct OpaResultBody {
    allow: Option<bool>,
}

/// How long one request to OPA may take, connection included.
const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
/// How long connecting may take. Far shorter than the request: an address
/// that does not answer (a replica that is gone, or not reachable yet) must
/// leave time to try another.
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

/// Why a request to OPA gave no decision.
enum Failure {
    /// Nothing answered, or what answered was not OPA deciding: the request
    /// could not be sent, timed out, or a gateway said the server is away.
    /// Another replica may answer.
    Transport(String),
    /// OPA answered, and the answer is not a decision. Asking again would
    /// get the same.
    Answer(String),
}

pub(super) fn authorize_evaluator(
    policy: Option<&LocalPolicyEvaluator>,
    url: &str,
) -> Result<(), String> {
    let input = serde_json::json!({"operation":"evaluate", "url":url, "method":"POST"});
    if let Some(policy) = policy {
        if policy.evaluate_policy(&input)? {
            return Ok(());
        }
    }
    Err("remote evaluation denied because no local policy approved the operation".into())
}

impl OpaClient {
    pub fn new(base_url: String) -> Self {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(REQUEST_TIMEOUT)
            .connect_timeout(CONNECT_TIMEOUT)
            .build()
            .expect("Failed to create OPA HTTP client");
        Self {
            base_url,
            client,
            approval: None,
        }
    }

    /// Evaluate an OPA policy. Returns `Ok(true)` if the policy allows the
    /// operation, `Ok(false)` if denied, or `Err` on connectivity / parse errors.
    ///
    /// `policy_path` is appended to `/v1/data/` — e.g. `"mcp/fetch"` becomes
    /// `POST {base_url}/v1/data/mcp/fetch`.
    ///
    /// A request that fails in transport is made once more, on a new
    /// connection: behind a load balancer a replica being replaced must not
    /// turn into a denial while another is serving. A decision is never
    /// asked for twice: an answer from OPA, allow or deny, is final.
    pub async fn evaluate<T: Serialize>(&self, policy_path: &str, input: &T) -> Result<bool, String> {
        let url = format!("{}/v1/data/{}", self.base_url.trim_end_matches('/'), policy_path);
        let body = OpaRequest { input };

        match self.ask(&url, &body).await {
            Ok(allow) => Ok(allow),
            Err(Failure::Answer(message)) => Err(message),
            Err(Failure::Transport(first)) => match self.ask(&url, &body).await {
                Ok(allow) => Ok(allow),
                Err(Failure::Answer(message)) => Err(message),
                Err(Failure::Transport(second)) => Err(format!("{} (and again: {})", first, second)),
            },
        }
    }

    async fn ask<T: Serialize>(&self, url: &str, body: &OpaRequest<&T>) -> Result<bool, Failure> {
        authorize_evaluator(self.approval.as_deref(), url).map_err(Failure::Answer)?;
        let resp = self
            .client
            .post(url)
            .json(body)
            .send()
            .await
            .map_err(|e| Failure::Transport(format!("OPA request failed: {}", e)))?;

        let status = resp.status();
        if matches!(status.as_u16(), 502 | 503 | 504) {
            return Err(Failure::Transport(format!("OPA returned HTTP {}", status)));
        }
        if !status.is_success() {
            return Err(Failure::Answer(format!("OPA returned HTTP {}", status)));
        }

        let opa_resp: OpaResponse = resp
            .json()
            .await
            .map_err(|e| Failure::Answer(format!("Failed to parse OPA response: {}", e)))?;

        opa_resp
            .result
            .and_then(|r| r.allow)
            .ok_or_else(|| Failure::Answer("OPA returned no decision".into()))
    }
}

/// Wraps an [`OpaClient`] + policy path for remote policy evaluation.
#[derive(Debug)]
pub struct RemotePolicyEvaluator {
    client: OpaClient,
    policy_path: String,
}

impl RemotePolicyEvaluator {
    pub fn new(base_url: String, policy_path: String) -> Self {
        Self {
            client: OpaClient::new(base_url),
            policy_path,
        }
    }

    async fn evaluate_policy(&self, input: &serde_json::Value) -> Result<bool, String> {
        self.client.evaluate(&self.policy_path, input).await
    }
}

// ── Local (regorus) evaluator ────────────────────────────────────────────

/// Evaluates Rego policies from local files using the `regorus` engine.
/// The engine is wrapped in a `Mutex` because `regorus::Engine` is `!Sync`.
#[derive(Debug)]
pub struct LocalPolicyEvaluator {
    engine: Mutex<regorus::Engine>,
    eval_rule: String,
}

impl LocalPolicyEvaluator {
    /// Create from a single `.rego` file.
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
            .map_err(|e| format!("Failed to parse rego file '{name}': {e}"))?;
        engine.compile_with_entrypoint(&eval_rule.as_str().into())
            .map_err(|e| format!("Failed to compile rule '{eval_rule}': {e}"))?;
        Ok(Self {
            engine: Mutex::new(engine),
            eval_rule,
        })
    }

    /// Create from a directory of `.rego` files (non-recursive, sorted alphabetically).
    pub fn from_directory<P: AsRef<Path>>(dir: P, eval_rule: String) -> Result<Self, String> {
        let dir = dir.as_ref();
        let mut entries: Vec<_> = std::fs::read_dir(dir)
            .map_err(|e| format!("Failed to read policy directory '{}': {}", dir.display(), e))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("Cannot enumerate policy directory: {e}"))?
            .into_iter()
            .filter(|e| {
                e.path().extension().and_then(|x| x.to_str()) == Some("rego")
            })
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

    fn evaluate_policy(&self, input: &serde_json::Value) -> Result<bool, String> {
        let input_clone = input.clone();
        let eval_rule = self.eval_rule.clone();

        // regorus::Engine is !Send, so we must evaluate under the lock
        // synchronously. The regorus evaluation is CPU-bound and fast.
        let mut engine = self.engine.lock().map_err(|e| format!("Policy engine lock poisoned: {}", e))?;

        let regorus_input = regorus::Value::from(input_clone);
        engine.set_input(regorus_input);

        let result = engine
            .eval_rule(eval_rule.clone())
            .map_err(|e| format!("Rego eval failed for rule '{}': {}", eval_rule, e))?;

        engine.set_input(regorus::Value::new_object());

        match result {
            regorus::Value::Bool(allow) => Ok(allow),
            _ => Err(format!(
                "Policy rule '{eval_rule}' returned no boolean decision"
            )),
        }
    }
}

// ── PolicyEvaluatorKind ──────────────────────────────────────────────────

/// Enum dispatch for policy evaluators, avoiding `async_trait` boxing which
/// can conflict with deno_core's op driver `RefCell` polling internals.
#[derive(Debug)]
pub enum PolicyEvaluatorKind {
    Remote(RemotePolicyEvaluator),
    Local(LocalPolicyEvaluator),
    /// The caller explicitly granted all operations on this capability.
    AllowAll,
}

impl PolicyEvaluatorKind {
    async fn evaluate_policy(&self, input: &serde_json::Value) -> Result<bool, String> {
        match self {
            Self::Remote(e) => e.evaluate_policy(input).await,
            Self::Local(e) => e.evaluate_policy(input),
            Self::AllowAll => Ok(true),
        }
    }
}

// ── PolicyChain ──────────────────────────────────────────────────────────

/// How multiple policy evaluators are composed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EvalMode {
    /// All evaluators must return `true` (AND logic). Default.
    All,
    /// Any evaluator returning `true` is sufficient (OR logic).
    Any,
}

impl Default for EvalMode {
    fn default() -> Self {
        Self::All
    }
}

/// An ordered list of policy evaluators with a configurable [`EvalMode`].
#[derive(Debug)]
pub struct PolicyChain {
    evaluators: Vec<PolicyEvaluatorKind>,
    mode: EvalMode,
}

impl PolicyChain {
    pub fn new(evaluators: Vec<PolicyEvaluatorKind>, mode: EvalMode) -> Self {
        Self { evaluators, mode }
    }

    /// An explicit unconditional policy for trusted callers granting a capability.
    pub fn allow_all() -> Self {
        Self::new(vec![PolicyEvaluatorKind::AllowAll], EvalMode::All)
    }

    pub(super) fn set_evaluator_policy(
        &mut self,
        approval: Option<std::sync::Arc<LocalPolicyEvaluator>>,
    ) {
        for evaluator in &mut self.evaluators {
            if let PolicyEvaluatorKind::Remote(remote) = evaluator {
                remote.client.approval = approval.clone();
            }
        }
    }

    pub(super) fn is_local(&self) -> bool {
        self.has_evaluators()
            && self
                .evaluators
                .iter()
                .all(|e| !matches!(e, PolicyEvaluatorKind::Remote(_)))
    }

    pub(super) fn has_evaluators(&self) -> bool {
        !self.evaluators.is_empty()
    }

    /// Evaluate the policy chain. Returns `Ok(true)` if the chain allows.
    /// An empty chain has no authority.
    pub async fn evaluate(&self, input: &serde_json::Value) -> Result<bool, String> {
        if self.evaluators.is_empty() {
            return Ok(false);
        }

        match self.mode {
            EvalMode::All => {
                for evaluator in &self.evaluators {
                    if !evaluator.evaluate_policy(input).await? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            EvalMode::Any => {
                for evaluator in &self.evaluators {
                    if evaluator.evaluate_policy(input).await? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
        }
    }
}

// ── JSON configuration types ─────────────────────────────────────────────

/// Top-level `--policies-json` configuration. Keys are operation names.
#[derive(Debug, Clone, Deserialize)]
pub struct PoliciesConfig {
    /// Policy chain for `fetch()` operations.
    pub fetch: Option<OperationPolicies>,
    /// Policy chain for WebSocket connects. The policy input is
    /// `{ "operation": "connect", "url", "protocols", "headers", "url_parsed" }`.
    pub websocket: Option<OperationPolicies>,
    /// Policy chain for HTTP/2 sessions and streams (the node:http2 shim).
    /// Inputs: `{ "operation": "connect", "url", "url_parsed" }` per session
    /// and `{ "operation": "request", "scheme", "authority", "method",
    /// "path", "headers" }` per stream.
    pub http2: Option<OperationPolicies>,
    /// Policy chain for module import auditing.
    pub modules: Option<OperationPolicies>,
    /// Policy chain for filesystem operations.
    pub filesystem: Option<OperationPolicies>,
    /// Policy chain for fs snapshot reads, discovery, merges, and pointer
    /// moves. Inputs retain `op`, `label`, and `ca_id`, with request context
    /// and operation-specific resolved ids supplied when available.
    pub fs_snapshot: Option<OperationPolicies>,
    /// Policy chain for MCP tool calls (`mcp.callTool()`).
    pub mcp_tools: Option<OperationPolicies>,
    /// Fixed-input caller gate for native and JS proxy requests.
    pub mcp_proxy: Option<OperationPolicies>,
    /// Policy chain for subprocess execution (`Deno.Command`, `child_process.exec`).
    pub subprocess: Option<OperationPolicies>,
    /// Policy chain for `run_js` file-path reads (the `file` parameter). The
    /// policy input is `{ "operation": "read", "path": "<canonical path>" }`.
    pub run_js_file: Option<OperationPolicies>,
}

/// Per-operation policy and hook configuration.
///
/// `policies` is the deny/allow gate; `pre` and `post` are composable hooks
/// (see [`super::hooks`]). Internally the policies are themselves run as the
/// *final* pre hook, so they always evaluate the effective (post-mutation)
/// operation input.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperationPolicies {
    /// Evaluation mode for `policies`: `"all"` (default) or `"any"`.
    #[serde(default)]
    pub mode: EvalMode,
    /// Ordered list of policy sources.
    #[serde(default)]
    pub policies: Vec<PolicySource>,
    /// Ordered pre hooks: run before the operation (and before `policies`),
    /// each seeing the operation input; a hook may deny or mutate it.
    #[serde(default)]
    pub pre: Vec<super::hooks::HookSource>,
    /// Ordered post hooks: run after the operation, each seeing the input and
    /// output; a hook may deny the result or mutate the output. Only
    /// supported for operations that produce a hookable output.
    #[serde(default)]
    pub post: Vec<super::hooks::HookSource>,
    /// Layered stack (v2): an explicit ordered list of layers wrapping the
    /// operation's executor, mutually exclusive with `pre`/`post`. Entries
    /// are hook sources or the built-ins `"@inject"`, `"@policy"` (places
    /// the `policies` chain), and `"@execute"` (the real executor; required,
    /// last). Injection and policy are final gates, in that order; configured
    /// layers may not follow them. JS sources in a stack use the layered
    /// contract `handle(input, next)`. Currently supported for `fetch` only.
    #[serde(default)]
    pub stack: Vec<super::hooks::StackEntry>,
}

/// A single policy source — either a remote OPA server or a local Rego file/directory.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PolicySource {
    /// URL of the policy source:
    /// - `http://` / `https://` → remote OPA REST API
    /// - `file://` → local `.rego` file or directory of `.rego` files
    pub url: String,
    /// (Remote only) OPA REST API data path, e.g. `"mcp/fetch"`.
    /// Defaults are per-operation: `"mcp/fetch"` for fetch, `"mcp/modules"` for modules.
    pub policy_path: Option<String>,
    /// (Local only) Regorus eval rule, e.g. `"data.mcp.fetch.allow"`.
    /// Defaults are per-operation.
    pub rule: Option<String>,
}

/// Build a [`PolicyChain`] from a list of [`PolicySource`]s.
///
/// `default_remote_path` is the OPA REST API path used when `policy_path` is omitted.
/// `default_local_rule` is the regorus eval rule used when `rule` is omitted.
pub fn build_policy_chain(
    op_policies: &OperationPolicies,
    default_remote_path: &str,
    default_local_rule: &str,
) -> Result<PolicyChain, String> {
    let mut evaluators: Vec<PolicyEvaluatorKind> = Vec::new();

    for source in &op_policies.policies {
        if source.url.starts_with("http://") || source.url.starts_with("https://") {
            let policy_path = source
                .policy_path
                .clone()
                .unwrap_or_else(|| default_remote_path.to_string());
            evaluators.push(PolicyEvaluatorKind::Remote(RemotePolicyEvaluator::new(
                source.url.clone(),
                policy_path,
            )));
        } else if let Some(rego) = source.url.strip_prefix("inline:rego:") {
            let rule = source.rule.clone().unwrap_or_else(|| default_local_rule.to_string());
            evaluators.push(PolicyEvaluatorKind::Local(LocalPolicyEvaluator::from_source(
                "inline.rego".into(), rego.into(), rule,
            )?));
        } else if let Some(file_path) = source.url.strip_prefix("file://") {
            let rule = source
                .rule
                .clone()
                .unwrap_or_else(|| default_local_rule.to_string());

            let path = Path::new(file_path);
            if path.is_dir() {
                evaluators.push(PolicyEvaluatorKind::Local(
                    LocalPolicyEvaluator::from_directory(path, rule)?,
                ));
            } else {
                evaluators.push(PolicyEvaluatorKind::Local(
                    LocalPolicyEvaluator::from_file(path, rule)?,
                ));
            }
        } else {
            return Err(format!(
                "Unsupported policy URL scheme: '{}'. Use http://, https://, file://, or inline:rego:",
                source.url
            ));
        }
    }

    Ok(PolicyChain::new(evaluators, op_policies.mode))
}

// ── Tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn allow_rego() -> &'static str {
        r#"
package mcp.test
default allow = true
"#
    }

    fn deny_rego() -> &'static str {
        r#"
package mcp.test
default allow = false
"#
    }

    fn conditional_rego() -> &'static str {
        r#"
package mcp.fetch

default allow = false

allow if {
    input.method == "GET"
}
"#
    }

    fn write_rego_file(dir: &std::path::Path, name: &str, content: &str) -> std::path::PathBuf {
        let path = dir.join(name);
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(content.as_bytes()).unwrap();
        path
    }

    // ── LocalPolicyEvaluator tests ───────────────────────────────────────

    #[tokio::test]
    async fn test_local_evaluator_allow() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_rego_file(dir.path(), "allow.rego", allow_rego());

        let eval = LocalPolicyEvaluator::from_file(&path, "data.mcp.test.allow".to_string()).unwrap();
        let input = serde_json::json!({"method": "GET"});
        assert!(eval.evaluate_policy(&input).unwrap());
    }

    #[tokio::test]
    async fn test_local_evaluator_deny() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_rego_file(dir.path(), "deny.rego", deny_rego());

        let eval = LocalPolicyEvaluator::from_file(&path, "data.mcp.test.allow".to_string()).unwrap();
        let input = serde_json::json!({"method": "GET"});
        assert!(!eval.evaluate_policy(&input).unwrap());
    }

    #[tokio::test]
    async fn test_local_evaluator_conditional() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_rego_file(dir.path(), "cond.rego", conditional_rego());

        let eval = LocalPolicyEvaluator::from_file(&path, "data.mcp.fetch.allow".to_string()).unwrap();

        let get_input = serde_json::json!({"method": "GET"});
        assert!(eval.evaluate_policy(&get_input).unwrap());

        let post_input = serde_json::json!({"method": "POST"});
        assert!(!eval.evaluate_policy(&post_input).unwrap());
    }

    #[tokio::test]
    async fn test_local_evaluator_from_directory() {
        let dir = tempfile::tempdir().unwrap();
        // Two policies in the same package — rules combine.
        write_rego_file(dir.path(), "a_base.rego", r#"
package mcp.test
default allow = false
allow if { input.ok == true }
"#);
        write_rego_file(dir.path(), "b_extra.rego", r#"
package mcp.test
allow if { input.admin == true }
"#);
        // Non-rego file should be ignored.
        write_rego_file(dir.path(), "notes.txt", "not a policy");

        let eval = LocalPolicyEvaluator::from_directory(dir.path(), "data.mcp.test.allow".to_string()).unwrap();

        let ok_input = serde_json::json!({"ok": true});
        assert!(eval.evaluate_policy(&ok_input).unwrap());

        let admin_input = serde_json::json!({"admin": true});
        assert!(eval.evaluate_policy(&admin_input).unwrap());

        let denied_input = serde_json::json!({"ok": false});
        assert!(!eval.evaluate_policy(&denied_input).unwrap());
    }

    #[tokio::test]
    async fn test_local_evaluator_empty_dir_errors() {
        let dir = tempfile::tempdir().unwrap();
        let result = LocalPolicyEvaluator::from_directory(dir.path(), "data.mcp.test.allow".to_string());
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("No .rego files"));
    }

    // ── PolicyChain tests ────────────────────────────────────────────────

    #[tokio::test]
    async fn test_chain_all_mode_all_allow() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_rego_file(dir.path(), "allow.rego", allow_rego());
        let chain = PolicyChain::new(
            vec![
                PolicyEvaluatorKind::Local(LocalPolicyEvaluator::from_file(&path, "data.mcp.test.allow".to_string()).unwrap()),
            ],
            EvalMode::All,
        );
        assert!(chain.evaluate(&serde_json::json!({})).await.unwrap());
    }

    #[tokio::test]
    async fn test_chain_all_mode_one_denies() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_rego_file(dir.path(), "deny.rego", deny_rego());
        let chain = PolicyChain::new(
            vec![
                PolicyEvaluatorKind::Local(LocalPolicyEvaluator::from_file(&path, "data.mcp.test.allow".to_string()).unwrap()),
            ],
            EvalMode::All,
        );
        assert!(!chain.evaluate(&serde_json::json!({})).await.unwrap());
    }

    #[tokio::test]
    async fn test_chain_any_mode() {
        let dir = tempfile::tempdir().unwrap();
        let allow_path = write_rego_file(dir.path(), "allow.rego", allow_rego());
        let deny_path = write_rego_file(dir.path(), "deny.rego", deny_rego());
        let chain = PolicyChain::new(
            vec![
                PolicyEvaluatorKind::Local(LocalPolicyEvaluator::from_file(&deny_path, "data.mcp.test.allow".to_string()).unwrap()),
                PolicyEvaluatorKind::Local(LocalPolicyEvaluator::from_file(&allow_path, "data.mcp.test.allow".to_string()).unwrap()),
            ],
            EvalMode::Any,
        );
        assert!(chain.evaluate(&serde_json::json!({})).await.unwrap());
    }

    #[tokio::test]
    async fn test_chain_any_mode_all_deny() {
        let dir = tempfile::tempdir().unwrap();
        let path1 = write_rego_file(dir.path(), "deny1.rego", deny_rego());
        let path2 = write_rego_file(dir.path(), "deny2.rego", deny_rego());
        let chain = PolicyChain::new(
            vec![
                PolicyEvaluatorKind::Local(LocalPolicyEvaluator::from_file(&path1, "data.mcp.test.allow".to_string()).unwrap()),
                PolicyEvaluatorKind::Local(LocalPolicyEvaluator::from_file(&path2, "data.mcp.test.allow".to_string()).unwrap()),
            ],
            EvalMode::Any,
        );
        assert!(!chain.evaluate(&serde_json::json!({})).await.unwrap());
    }

    #[tokio::test]
    async fn test_chain_empty_denies() {
        let chain = PolicyChain::new(vec![], EvalMode::All);
        assert!(!chain.evaluate(&serde_json::json!({})).await.unwrap());

        let chain = PolicyChain::new(vec![], EvalMode::Any);
        assert!(!chain.evaluate(&serde_json::json!({})).await.unwrap());
    }

    // ── build_policy_chain tests ─────────────────────────────────────────

    #[test]
    fn test_build_chain_file_url() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_rego_file(dir.path(), "test.rego", allow_rego());

        let op = OperationPolicies {
            mode: EvalMode::All,
            policies: vec![PolicySource {
                url: format!("file://{}", path.display()),
                policy_path: None,
                rule: None,
            }],
            ..Default::default()
        };
        let chain = build_policy_chain(&op, "mcp/fetch", "data.mcp.test.allow").unwrap();
        assert_eq!(chain.evaluators.len(), 1);
    }

    #[test]
    fn test_build_chain_directory_url() {
        let dir = tempfile::tempdir().unwrap();
        write_rego_file(dir.path(), "policy.rego", allow_rego());

        let op = OperationPolicies {
            mode: EvalMode::All,
            policies: vec![PolicySource {
                url: format!("file://{}", dir.path().display()),
                policy_path: None,
                rule: None,
            }],
            ..Default::default()
        };
        let chain = build_policy_chain(&op, "mcp/fetch", "data.mcp.test.allow").unwrap();
        assert_eq!(chain.evaluators.len(), 1);
    }

    #[test]
    fn test_build_chain_remote_url() {
        let op = OperationPolicies {
            mode: EvalMode::Any,
            policies: vec![PolicySource {
                url: "http://localhost:8181".to_string(),
                policy_path: Some("custom/path".to_string()),
                rule: None,
            }],
            ..Default::default()
        };
        let chain = build_policy_chain(&op, "mcp/fetch", "data.mcp.fetch.allow").unwrap();
        assert_eq!(chain.evaluators.len(), 1);
        assert_eq!(chain.mode, EvalMode::Any);
    }

    #[test]
    fn test_build_chain_invalid_scheme() {
        let op = OperationPolicies {
            mode: EvalMode::All,
            policies: vec![PolicySource {
                url: "ftp://example.com/policy.rego".to_string(),
                policy_path: None,
                rule: None,
            }],
            ..Default::default()
        };
        let result = build_policy_chain(&op, "mcp/fetch", "data.mcp.fetch.allow");
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Unsupported policy URL scheme"));
    }

    // ── PoliciesConfig deserialization ────────────────────────────────────

    #[test]
    fn test_policies_config_deserialize() {
        let json = r#"{
            "fetch": {
                "mode": "all",
                "policies": [
                    {"url": "http://opa:8181", "policy_path": "mcp/fetch"},
                    {"url": "file:///etc/policies/fetch.rego"}
                ]
            },
            "modules": {
                "mode": "any",
                "policies": [
                    {"url": "file:///etc/policies/", "rule": "data.mcp.modules.allow"}
                ]
            }
        }"#;
        let config: PoliciesConfig = serde_json::from_str(json).unwrap();

        let fetch = config.fetch.unwrap();
        assert_eq!(fetch.mode, EvalMode::All);
        assert_eq!(fetch.policies.len(), 2);
        assert_eq!(fetch.policies[0].policy_path.as_deref(), Some("mcp/fetch"));

        let modules = config.modules.unwrap();
        assert_eq!(modules.mode, EvalMode::Any);
        assert_eq!(modules.policies.len(), 1);
        assert_eq!(modules.policies[0].rule.as_deref(), Some("data.mcp.modules.allow"));
    }

    #[test]
    fn test_policies_config_defaults() {
        let json = r#"{
            "fetch": {
                "policies": [{"url": "file:///tmp/test.rego"}]
            }
        }"#;
        let config: PoliciesConfig = serde_json::from_str(json).unwrap();
        let fetch = config.fetch.unwrap();
        assert_eq!(fetch.mode, EvalMode::All); // default
        assert!(config.modules.is_none());
        assert!(config.mcp_tools.is_none());
    }

    #[test]
    fn test_policies_config_mcp_tools() {
        let json = r#"{
            "mcp_tools": {
                "mode": "all",
                "policies": [
                    {"url": "file:///etc/policies/mcp_tools.rego", "rule": "data.mcp.tools.allow"}
                ]
            }
        }"#;
        let config: PoliciesConfig = serde_json::from_str(json).unwrap();
        assert!(config.fetch.is_none());
        assert!(config.modules.is_none());
        assert!(config.filesystem.is_none());
        let mcp_tools = config.mcp_tools.unwrap();
        assert_eq!(mcp_tools.mode, EvalMode::All);
        assert_eq!(mcp_tools.policies.len(), 1);
        assert_eq!(mcp_tools.policies[0].rule.as_deref(), Some("data.mcp.tools.allow"));
    }

    // ── Integration: local rego through build_policy_chain + evaluate ────

    #[tokio::test]
    async fn test_local_chain_end_to_end() {
        let dir = tempfile::tempdir().unwrap();
        write_rego_file(dir.path(), "fetch.rego", conditional_rego());

        let op = OperationPolicies {
            mode: EvalMode::All,
            policies: vec![PolicySource {
                url: format!("file://{}", dir.path().join("fetch.rego").display()),
                policy_path: None,
                rule: None, // will use default
            }],
            ..Default::default()
        };
        let chain = build_policy_chain(&op, "mcp/fetch", "data.mcp.fetch.allow").unwrap();

        let get_input = serde_json::json!({"method": "GET", "url": "https://example.com"});
        assert!(chain.evaluate(&get_input).await.unwrap());

        let post_input = serde_json::json!({"method": "POST", "url": "https://example.com"});
        assert!(!chain.evaluate(&post_input).await.unwrap());
    }

    // ── MCP tools policy tests ────────────────────────────────────────────

    fn mcp_tools_rego() -> &'static str {
        r#"
package mcp.tools

default allow = false

allow if {
    input.server == "math"
    input.tool == "add"
}

allow if {
    input.server == "utils"
}
"#
    }

    #[tokio::test]
    async fn test_mcp_tools_policy_allow() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_rego_file(dir.path(), "mcp_tools.rego", mcp_tools_rego());

        let op = OperationPolicies {
            mode: EvalMode::All,
            policies: vec![PolicySource {
                url: format!("file://{}", path.display()),
                policy_path: None,
                rule: None,
            }],
            ..Default::default()
        };
        let chain = build_policy_chain(&op, "mcp/tools", "data.mcp.tools.allow").unwrap();

        // Allowed: math.add
        let input = serde_json::json!({
            "operation": "mcp_call_tool",
            "server": "math",
            "tool": "add",
            "arguments": {"a": 1, "b": 2}
        });
        assert!(chain.evaluate(&input).await.unwrap());

        // Allowed: any tool on "utils" server
        let input = serde_json::json!({
            "operation": "mcp_call_tool",
            "server": "utils",
            "tool": "anything",
            "arguments": null
        });
        assert!(chain.evaluate(&input).await.unwrap());
    }

    #[tokio::test]
    async fn test_mcp_tools_policy_deny() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_rego_file(dir.path(), "mcp_tools.rego", mcp_tools_rego());

        let op = OperationPolicies {
            mode: EvalMode::All,
            policies: vec![PolicySource {
                url: format!("file://{}", path.display()),
                policy_path: None,
                rule: None,
            }],
            ..Default::default()
        };
        let chain = build_policy_chain(&op, "mcp/tools", "data.mcp.tools.allow").unwrap();

        // Denied: math.subtract (only math.add is allowed)
        let input = serde_json::json!({
            "operation": "mcp_call_tool",
            "server": "math",
            "tool": "subtract",
            "arguments": {"a": 5, "b": 3}
        });
        assert!(!chain.evaluate(&input).await.unwrap());

        // Denied: unknown server
        let input = serde_json::json!({
            "operation": "mcp_call_tool",
            "server": "secret",
            "tool": "get_password",
            "arguments": null
        });
        assert!(!chain.evaluate(&input).await.unwrap());
    }

    #[tokio::test]
    async fn test_mcp_tools_policy_no_chain_denies_all() {
        // Empty chains cannot authorize calls.
        let chain = PolicyChain::new(vec![], EvalMode::All);
        let input = serde_json::json!({
            "operation": "mcp_call_tool",
            "server": "anything",
            "tool": "whatever",
            "arguments": null
        });
        assert!(!chain.evaluate(&input).await.unwrap());
    }
    #[test]
    fn test_policies_config_subprocess() {
        let json = r#"{
            "subprocess": {
                "mode": "all",
                "policies": [
                    {"url": "file:///etc/policies/subprocess.rego", "rule": "data.mcp.subprocess.allow"}
                ]
            }
        }"#;
        let config: PoliciesConfig = serde_json::from_str(json).unwrap();
        assert!(config.fetch.is_none());
        assert!(config.modules.is_none());
        assert!(config.filesystem.is_none());
        assert!(config.mcp_tools.is_none());
        let subprocess = config.subprocess.unwrap();
        assert_eq!(subprocess.mode, EvalMode::All);
        assert_eq!(subprocess.policies.len(), 1);
        assert_eq!(subprocess.policies[0].rule.as_deref(), Some("data.mcp.subprocess.allow"));
    }

    #[test]
    fn test_policies_config_run_js_file() {
        let json = r#"{
            "run_js_file": {
                "mode": "any",
                "policies": [
                    {"url": "file:///etc/policies/run_js_file.rego", "rule": "data.mcp.run_js_file.allow"}
                ]
            }
        }"#;
        let config: PoliciesConfig = serde_json::from_str(json).unwrap();
        assert!(config.fetch.is_none());
        assert!(config.modules.is_none());
        assert!(config.filesystem.is_none());
        assert!(config.mcp_tools.is_none());
        assert!(config.subprocess.is_none());
        let run_js_file = config.run_js_file.unwrap();
        assert_eq!(run_js_file.mode, EvalMode::Any);
        assert_eq!(run_js_file.policies.len(), 1);
        assert_eq!(run_js_file.policies[0].rule.as_deref(), Some("data.mcp.run_js_file.allow"));
    }

    // ── Subprocess policy tests ──────────────────────────────────────────

    fn subprocess_rego() -> &'static str {
        r#"
package mcp.subprocess

default allow = false

allow if {
    input.operation == "command_output"
    input.command == "echo"
}

allow if {
    input.operation == "exec"
    startswith(input.args[1], "echo")
}
"#
    }

    #[tokio::test]
    async fn test_subprocess_policy_allow() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_rego_file(dir.path(), "subprocess.rego", subprocess_rego());

        let op = OperationPolicies {
            mode: EvalMode::All,
            policies: vec![PolicySource {
                url: format!("file://{}", path.display()),
                policy_path: None,
                rule: None,
            }],
            ..Default::default()
        };
        let chain = build_policy_chain(&op, "mcp/subprocess", "data.mcp.subprocess.allow").unwrap();

        // Allowed: command_output for "echo"
        let input = serde_json::json!({
            "operation": "command_output",
            "command": "echo",
            "args": ["hello"]
        });
        assert!(chain.evaluate(&input).await.unwrap());

        // Allowed: exec with "echo hello"
        let input = serde_json::json!({
            "operation": "exec",
            "command": "/bin/sh",
            "args": ["-c", "echo hello"]
        });
        assert!(chain.evaluate(&input).await.unwrap());
    }

    #[tokio::test]
    async fn test_subprocess_policy_deny() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_rego_file(dir.path(), "subprocess.rego", subprocess_rego());

        let op = OperationPolicies {
            mode: EvalMode::All,
            policies: vec![PolicySource {
                url: format!("file://{}", path.display()),
                policy_path: None,
                rule: None,
            }],
            ..Default::default()
        };
        let chain = build_policy_chain(&op, "mcp/subprocess", "data.mcp.subprocess.allow").unwrap();

        // Denied: command_output for "rm"
        let input = serde_json::json!({
            "operation": "command_output",
            "command": "rm",
            "args": ["-rf", "/"]
        });
        assert!(!chain.evaluate(&input).await.unwrap());

        // Denied: exec with "rm -rf /"
        let input = serde_json::json!({
            "operation": "exec",
            "command": "/bin/sh",
            "args": ["-c", "rm -rf /"]
        });
        assert!(!chain.evaluate(&input).await.unwrap());
    }

    // ── Remote evaluator: transport failures ─────────────────────────────

    /// What the stand-in OPA does with each connection it accepts, in order.
    /// After the list, it keeps doing the last.
    #[derive(Clone, Copy)]
    enum Reply {
        /// Read the request, then close without answering.
        Hang,
        /// Answer with this status and body.
        Http(u16, &'static str),
    }

    /// A stand-in OPA on a local port: its URL and how many requests it got.
    async fn stand_in(replies: Vec<Reply>) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { return };
                let n = count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let reply = replies[n.min(replies.len() - 1)];
                tokio::spawn(async move {
                    // The whole request: headers, then a body of Content-Length.
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    loop {
                        let Ok(read) = socket.read(&mut chunk).await else { return };
                        if read == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..read]);
                        let text = String::from_utf8_lossy(&buf).to_lowercase();
                        if let Some(end) = text.find("\r\n\r\n") {
                            let length = text[..end]
                                .lines()
                                .find_map(|l| l.strip_prefix("content-length:"))
                                .and_then(|v| v.trim().parse::<usize>().ok())
                                .unwrap_or(0);
                            if buf.len() >= end + 4 + length {
                                break;
                            }
                        }
                    }
                    if let Reply::Http(status, body) = reply {
                        let response = format!(
                            "HTTP/1.1 {} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            status,
                            body.len(),
                            body
                        );
                        let _ = socket.write_all(response.as_bytes()).await;
                    }
                    // Dropping the socket closes it: for Hang, with no answer.
                });
            }
        });
        (url, seen)
    }

    const ALLOW: &str = r#"{"result":{"allow":true}}"#;
    const DENY: &str = r#"{"result":{"allow":false}}"#;

    fn approved_client(url: String) -> OpaClient {
        let mut client = OpaClient::new(url);
        let dir = tempfile::tempdir().unwrap();
        let path = write_rego_file(dir.path(), "allow.rego", allow_rego());
        client.approval = Some(std::sync::Arc::new(
            LocalPolicyEvaluator::from_file(path, "data.mcp.test.allow".into()).unwrap(),
        ));
        client
    }

    async fn ask(replies: Vec<Reply>) -> (Result<bool, String>, usize) {
        let (url, seen) = stand_in(replies).await;
        let result = approved_client(url)
            .evaluate("mcp/test", &serde_json::json!({"tool": "x"}))
            .await;
        (result, seen.load(std::sync::atomic::Ordering::SeqCst))
    }

    #[tokio::test]
    async fn test_remote_connection_closed_without_an_answer_is_asked_once_more() {
        let (result, requests) = ask(vec![Reply::Hang, Reply::Http(200, ALLOW)]).await;
        assert_eq!(result, Ok(true));
        assert_eq!(requests, 2);
    }

    #[tokio::test]
    async fn test_remote_server_away_is_asked_once_more() {
        for status in [502, 503, 504] {
            let (result, requests) = ask(vec![Reply::Http(status, ""), Reply::Http(200, ALLOW)]).await;
            assert_eq!(result, Ok(true), "after a {}", status);
            assert_eq!(requests, 2);
        }
    }

    #[tokio::test]
    async fn test_remote_second_failure_is_the_answer() {
        let (result, requests) = ask(vec![Reply::Hang]).await;
        let message = result.unwrap_err();
        assert!(message.contains("OPA request failed") && message.contains("and again"), "{}", message);
        assert_eq!(requests, 2);

        let (result, requests) = ask(vec![Reply::Hang, Reply::Http(503, "")]).await;
        assert!(result.unwrap_err().contains("HTTP 503"));
        assert_eq!(requests, 2);
    }

    #[tokio::test]
    async fn test_remote_decision_is_never_asked_for_twice() {
        // A denial is an answer. So is an allow, an undefined result, and an
        // error of OPA's own: none is a reason to ask another replica.
        let (result, requests) = ask(vec![Reply::Http(200, DENY), Reply::Http(200, ALLOW)]).await;
        assert_eq!((result, requests), (Ok(false), 1));

        let (result, requests) = ask(vec![Reply::Http(200, ALLOW), Reply::Http(200, DENY)]).await;
        assert_eq!((result, requests), (Ok(true), 1));

        let (result, requests) = ask(vec![Reply::Http(200, "{}"), Reply::Http(200, ALLOW)]).await;
        assert!(result.is_err());
        assert_eq!(requests, 1);

        for status in [400, 401, 404, 500] {
            let (result, requests) = ask(vec![Reply::Http(status, "{}"), Reply::Http(200, ALLOW)]).await;
            assert!(result.unwrap_err().contains(&format!("HTTP {}", status)));
            assert_eq!(requests, 1, "after a {}", status);
        }

        let (result, requests) = ask(vec![Reply::Http(200, "not json"), Reply::Http(200, ALLOW)]).await;
        assert!(result.unwrap_err().contains("Failed to parse OPA response"));
        assert_eq!(requests, 1);
    }

    #[tokio::test]
    async fn test_remote_nothing_listening_fails_fast_twice() {
        // A port nothing listens on: refused at once, both times.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let started = std::time::Instant::now();
        let result = approved_client(url)
            .evaluate("mcp/test", &serde_json::json!({}))
            .await;
        assert!(result.unwrap_err().contains("and again"));
        assert!(started.elapsed() < std::time::Duration::from_secs(3));
    }
}
