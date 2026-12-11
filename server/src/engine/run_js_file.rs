use std::sync::Arc;

use serde::Serialize;

use super::hooks::{HookChain, PreOutcome};

#[derive(Clone, Debug)]
pub enum RunJsFilePolicy {
    AllowAll,
    Policy(Arc<HookChain>),
}

#[derive(Serialize)]
struct RunJsFilePolicyInput<'a> {
    operation: &'a str,
    path: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    mcp_headers: Option<&'a serde_json::Value>,
}

impl RunJsFilePolicy {
    pub async fn read(
        &self,
        path: &str,
        mcp_headers: Option<&serde_json::Value>,
    ) -> Result<String, String> {
        let canonical = tokio::fs::canonicalize(path)
            .await
            .map_err(|e| format!("run_js file '{}': {}", path, e))?;
        let canonical_str = canonical.to_string_lossy().into_owned();

        let mut effective_path = canonical_str.clone();
        if let RunJsFilePolicy::Policy(chain) = self {
            let input = serde_json::to_value(RunJsFilePolicyInput {
                operation: "read",
                path: &canonical_str,
                mcp_headers,
            })
            .map_err(|e| format!("run_js file policy input error: {}", e))?;

            fn canonicalize_path(input: &mut serde_json::Value) -> Result<(), String> {
                let path = input
                    .get("path")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| {
                        "run_js file: pre hook produced an input without a string 'path'"
                            .to_string()
                    })?
                    .to_string();
                let canonical = std::fs::canonicalize(&path)
                    .map_err(|e| format!("run_js file '{}': {}", path, e))?;
                input["path"] = serde_json::json!(canonical.to_string_lossy().into_owned());
                Ok(())
            }
            if chain.has_stack() {
                let effective = chain
                    .run_stack_gate(input, canonicalize_path)
                    .await
                    .map_err(|e| format!("run_js file: {}", e))?;
                effective_path = effective
                    .get("path")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| {
                        "run_js file: effective input lost its 'path'".to_string()
                    })?
                    .to_string();
            } else {
                let outcome = chain
                    .run_pre_with(input, canonicalize_path)
                    .await
                    .map_err(|e| format!("run_js file hook chain error: {}", e))?;

                match outcome {
                    PreOutcome::Allow(effective) => {
                        super::hooks::verify_operation(&effective, "read", "run_js file")?;
                        effective_path = effective
                            .get("path")
                            .and_then(|v| v.as_str())
                            .ok_or_else(|| {
                                "run_js file: effective input lost its 'path'".to_string()
                            })?
                            .to_string();
                    }
                    PreOutcome::Deny(deny) => {
                        return Err(format!(
                            "run_js file '{}' {} (run_js_file policy)",
                            canonical_str, deny
                        ));
                    }
                }
            }
        }

        tokio::fs::read_to_string(&effective_path)
            .await
            .map_err(|e| format!("run_js file '{}': {}", effective_path, e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::opa::{EvalMode, LocalPolicyEvaluator, PolicyChain, PolicyEvaluatorKind};

    #[tokio::test]
    async fn test_allow_all_reads_any_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("script.js");
        std::fs::write(&path, "console.log(1 + 1);\n").unwrap();

        let policy = RunJsFilePolicy::AllowAll;
        let code = policy
            .read(path.to_str().unwrap(), None)
            .await
            .expect("allow-all should read the file");
        assert_eq!(code, "console.log(1 + 1);\n");
    }

    #[tokio::test]
    async fn test_missing_file_errors() {
        let policy = RunJsFilePolicy::AllowAll;
        let err = policy
            .read("/no/such/file/here.js", None)
            .await
            .expect_err("missing file should error");
        assert!(err.contains("/no/such/file/here.js"), "got: {err}");
    }

    fn rego_allow_under_dir(dir: &str) -> String {
        format!(
            r#"
package mcp.run_js_file

default allow = false

allow if {{
    startswith(input.path, "{}")
}}
"#,
            dir
        )
    }

    fn chain_from_rego(dir: &std::path::Path, rego: &str) -> Arc<HookChain> {
        let rego_path = dir.join("run_js_file.rego");
        std::fs::write(&rego_path, rego).unwrap();
        let eval =
            LocalPolicyEvaluator::from_file(&rego_path, "data.mcp.run_js_file.allow".to_string())
                .unwrap();
        let policy = Arc::new(PolicyChain::new(
            vec![PolicyEvaluatorKind::Local(eval)],
            EvalMode::All,
        ));
        Arc::new(HookChain::from_policy("run_js_file", policy))
    }

    #[tokio::test]
    async fn test_policy_allows_path_in_directory() {
        let dir = tempfile::tempdir().unwrap();
        let allowed_dir = dir.path().join("allowed");
        std::fs::create_dir(&allowed_dir).unwrap();
        let script = allowed_dir.join("ok.js");
        std::fs::write(&script, "console.log('ok');\n").unwrap();

        let canonical_allowed = std::fs::canonicalize(&allowed_dir).unwrap();
        let chain = chain_from_rego(
            dir.path(),
            &rego_allow_under_dir(&canonical_allowed.to_string_lossy()),
        );

        let policy = RunJsFilePolicy::Policy(chain);
        let code = policy
            .read(script.to_str().unwrap(), None)
            .await
            .expect("policy should allow file under the allowed dir");
        assert_eq!(code, "console.log('ok');\n");
    }

    #[tokio::test]
    async fn test_policy_denies_path_outside_directory() {
        let dir = tempfile::tempdir().unwrap();
        let allowed_dir = dir.path().join("allowed");
        std::fs::create_dir(&allowed_dir).unwrap();
        let outside = dir.path().join("secret.js");
        std::fs::write(&outside, "console.log('secret');\n").unwrap();

        let canonical_allowed = std::fs::canonicalize(&allowed_dir).unwrap();
        let chain = chain_from_rego(
            dir.path(),
            &rego_allow_under_dir(&canonical_allowed.to_string_lossy()),
        );

        let policy = RunJsFilePolicy::Policy(chain);
        let err = policy
            .read(outside.to_str().unwrap(), None)
            .await
            .expect_err("policy should deny file outside the allowed dir");
        assert!(err.contains("denied by policy (run_js_file policy)"), "got: {err}");
    }
}
