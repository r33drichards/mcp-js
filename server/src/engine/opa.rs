use std::path::Path;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};


#[derive(Clone, Debug)]
pub struct OpaClient {
    base_url: String,
    client: reqwest::Client,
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

const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

enum Failure {
    Transport(String),
    Answer(String),
}

impl OpaClient {
    pub fn new(base_url: String) -> Self {
        let client = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .connect_timeout(CONNECT_TIMEOUT)
            .build()
            .expect("Failed to create OPA HTTP client");
        Self { base_url, client }
    }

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

        Ok(opa_resp
            .result
            .and_then(|r| r.allow)
            .unwrap_or(false))
    }
}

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


#[derive(Debug)]
pub struct LocalPolicyEvaluator {
    engine: Mutex<regorus::Engine>,
    eval_rule: String,
}

impl LocalPolicyEvaluator {
    pub fn from_file<P: AsRef<Path>>(path: P, eval_rule: String) -> Result<Self, String> {
        let path = path.as_ref();
        let source = std::fs::read_to_string(path)
            .map_err(|e| format!("Failed to read rego file '{}': {}", path.display(), e))?;
        let mut engine = regorus::Engine::new();
        engine
            .add_policy(path.display().to_string(), source)
            .map_err(|e| format!("Failed to parse rego file '{}': {}", path.display(), e))?;
        Ok(Self {
            engine: Mutex::new(engine),
            eval_rule,
        })
    }

    pub fn from_directory<P: AsRef<Path>>(dir: P, eval_rule: String) -> Result<Self, String> {
        let dir = dir.as_ref();
        let mut entries: Vec<_> = std::fs::read_dir(dir)
            .map_err(|e| format!("Failed to read policy directory '{}': {}", dir.display(), e))?
            .filter_map(|e| e.ok())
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

        Ok(Self {
            engine: Mutex::new(engine),
            eval_rule,
        })
    }

    fn evaluate_policy(&self, input: &serde_json::Value) -> Result<bool, String> {
        let input_clone = input.clone();
        let eval_rule = self.eval_rule.clone();

        let mut engine = self.engine.lock().map_err(|e| format!("Policy engine lock poisoned: {}", e))?;

        let regorus_input = regorus::Value::from(input_clone);
        engine.set_input(regorus_input);

        let result = engine
            .eval_rule(eval_rule.clone())
            .map_err(|e| format!("Rego eval failed for rule '{}': {}", eval_rule, e))?;

        engine.set_input(regorus::Value::new_object());

        Ok(result == regorus::Value::from(true))
    }
}


#[derive(Debug)]
pub enum PolicyEvaluatorKind {
    Remote(RemotePolicyEvaluator),
    Local(LocalPolicyEvaluator),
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


#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EvalMode {
    All,
    Any,
}

impl Default for EvalMode {
    fn default() -> Self {
        Self::All
    }
}

#[derive(Debug)]
pub struct PolicyChain {
    evaluators: Vec<PolicyEvaluatorKind>,
    mode: EvalMode,
}

impl PolicyChain {
    pub fn new(evaluators: Vec<PolicyEvaluatorKind>, mode: EvalMode) -> Self {
        Self { evaluators, mode }
    }

    pub fn allow_all() -> Self {
        Self::new(vec![PolicyEvaluatorKind::AllowAll], EvalMode::All)
    }

    pub(super) fn has_evaluators(&self) -> bool {
        !self.evaluators.is_empty()
    }

    pub async fn evaluate(&self, input: &serde_json::Value) -> Result<bool, String> {
        if self.evaluators.is_empty() {
            return Ok(true);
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


#[derive(Debug, Clone, Deserialize)]
pub struct PoliciesConfig {
    pub fetch: Option<OperationPolicies>,
    pub websocket: Option<OperationPolicies>,
    pub http2: Option<OperationPolicies>,
    pub modules: Option<OperationPolicies>,
    pub filesystem: Option<OperationPolicies>,
    pub fs_snapshot: Option<OperationPolicies>,
    pub mcp_tools: Option<OperationPolicies>,
    pub subprocess: Option<OperationPolicies>,
    pub run_js_file: Option<OperationPolicies>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct OperationPolicies {
    #[serde(default)]
    pub mode: EvalMode,
    #[serde(default)]
    pub policies: Vec<PolicySource>,
    #[serde(default)]
    pub pre: Vec<super::hooks::HookSource>,
    #[serde(default)]
    pub post: Vec<super::hooks::HookSource>,
    #[serde(default)]
    pub stack: Vec<super::hooks::StackEntry>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PolicySource {
    pub url: String,
    pub policy_path: Option<String>,
    pub rule: Option<String>,
}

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
                "Unsupported policy URL scheme: '{}'. Use http://, https://, or file://",
                source.url
            ));
        }
    }

    Ok(PolicyChain::new(evaluators, op_policies.mode))
}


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
        write_rego_file(dir.path(), "a_base.rego", r#"
package mcp.test
default allow = false
allow if { input.ok == true }
"#);
        write_rego_file(dir.path(), "b_extra.rego", r#"
package mcp.test
allow if { input.admin == true }
"#);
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
    async fn test_chain_empty_allows() {
        let chain = PolicyChain::new(vec![], EvalMode::All);
        assert!(chain.evaluate(&serde_json::json!({})).await.unwrap());

        let chain = PolicyChain::new(vec![], EvalMode::Any);
        assert!(chain.evaluate(&serde_json::json!({})).await.unwrap());
    }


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
        assert_eq!(fetch.mode, EvalMode::All);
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


    #[tokio::test]
    async fn test_local_chain_end_to_end() {
        let dir = tempfile::tempdir().unwrap();
        write_rego_file(dir.path(), "fetch.rego", conditional_rego());

        let op = OperationPolicies {
            mode: EvalMode::All,
            policies: vec![PolicySource {
                url: format!("file://{}", dir.path().join("fetch.rego").display()),
                policy_path: None,
                rule: None,
            }],
            ..Default::default()
        };
        let chain = build_policy_chain(&op, "mcp/fetch", "data.mcp.fetch.allow").unwrap();

        let get_input = serde_json::json!({"method": "GET", "url": "https://example.com"});
        assert!(chain.evaluate(&get_input).await.unwrap());

        let post_input = serde_json::json!({"method": "POST", "url": "https://example.com"});
        assert!(!chain.evaluate(&post_input).await.unwrap());
    }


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

        let input = serde_json::json!({
            "operation": "mcp_call_tool",
            "server": "math",
            "tool": "add",
            "arguments": {"a": 1, "b": 2}
        });
        assert!(chain.evaluate(&input).await.unwrap());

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

        let input = serde_json::json!({
            "operation": "mcp_call_tool",
            "server": "math",
            "tool": "subtract",
            "arguments": {"a": 5, "b": 3}
        });
        assert!(!chain.evaluate(&input).await.unwrap());

        let input = serde_json::json!({
            "operation": "mcp_call_tool",
            "server": "secret",
            "tool": "get_password",
            "arguments": null
        });
        assert!(!chain.evaluate(&input).await.unwrap());
    }

    #[tokio::test]
    async fn test_mcp_tools_policy_no_chain_allows_all() {
        let chain = PolicyChain::new(vec![], EvalMode::All);
        let input = serde_json::json!({
            "operation": "mcp_call_tool",
            "server": "anything",
            "tool": "whatever",
            "arguments": null
        });
        assert!(chain.evaluate(&input).await.unwrap());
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

        let input = serde_json::json!({
            "operation": "command_output",
            "command": "echo",
            "args": ["hello"]
        });
        assert!(chain.evaluate(&input).await.unwrap());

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

        let input = serde_json::json!({
            "operation": "command_output",
            "command": "rm",
            "args": ["-rf", "/"]
        });
        assert!(!chain.evaluate(&input).await.unwrap());

        let input = serde_json::json!({
            "operation": "exec",
            "command": "/bin/sh",
            "args": ["-c", "rm -rf /"]
        });
        assert!(!chain.evaluate(&input).await.unwrap());
    }


    #[derive(Clone, Copy)]
    enum Reply {
        Hang,
        Http(u16, &'static str),
    }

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
                });
            }
        });
        (url, seen)
    }

    const ALLOW: &str = r#"{"result":{"allow":true}}"#;
    const DENY: &str = r#"{"result":{"allow":false}}"#;

    async fn ask(replies: Vec<Reply>) -> (Result<bool, String>, usize) {
        let (url, seen) = stand_in(replies).await;
        let result = OpaClient::new(url).evaluate("mcp/test", &serde_json::json!({"tool": "x"})).await;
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
        let (result, requests) = ask(vec![Reply::Http(200, DENY), Reply::Http(200, ALLOW)]).await;
        assert_eq!((result, requests), (Ok(false), 1));

        let (result, requests) = ask(vec![Reply::Http(200, ALLOW), Reply::Http(200, DENY)]).await;
        assert_eq!((result, requests), (Ok(true), 1));

        let (result, requests) = ask(vec![Reply::Http(200, "{}"), Reply::Http(200, ALLOW)]).await;
        assert_eq!((result, requests), (Ok(false), 1));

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
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let started = std::time::Instant::now();
        let result = OpaClient::new(url).evaluate("mcp/test", &serde_json::json!({})).await;
        assert!(result.unwrap_err().contains("and again"));
        assert!(started.elapsed() < std::time::Duration::from_secs(3));
    }
}
