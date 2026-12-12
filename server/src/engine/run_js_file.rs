//! Policy-gated file loading for the `run_js` tool.
//!
//! When a caller supplies a `file` path instead of inline `code`, the server
//! reads that file **from its own filesystem** and executes its contents.
//! Because this is a host-side read driven by caller input, it is OFF by
//! default and requires approval from the run_js_file chain.
//!
//! A resolve grant covers canonicalization. A separate read decision sees the
//! canonical path, and the host verifies the opened descriptor before use.

use std::sync::Arc;

use serde::Serialize;

use super::hooks::{HookChain, PreOutcome};

/// How `run_js` file-path reads are authorized.
#[derive(Clone, Debug)]
pub enum RunJsFilePolicy {
    /// Legacy flag without an approving chain. Always denied.
    AllowAll,
    /// Evaluate each path against a hook chain — pre hooks (which may deny
    /// the read or rewrite the path) followed by the policy chain
    /// (`run_js_file` in `--policies-json`).
    Policy(Arc<HookChain>),
}

/// Input handed to a `run_js_file` policy for each read.
#[derive(Serialize)]
struct RunJsFilePolicyInput<'a> {
    /// `resolve` for metadata access or `read` for the script contents.
    operation: &'a str,
    /// Requested path for resolution, canonical absolute path for reading.
    path: &'a str,
    /// `X-MCP-*` headers from the MCP session, when available.
    #[serde(skip_serializing_if = "Option::is_none")]
    mcp_headers: Option<&'a serde_json::Value>,
}

fn resolve_script(
    chain: &HookChain,
    path: &str,
    mcp_headers: Option<&serde_json::Value>,
) -> Result<String, String> {
    let input = serde_json::to_value(RunJsFilePolicyInput {
        operation: "resolve",
        path,
        mcp_headers,
    })
    .map_err(|e| e.to_string())?;
    super::hooks::io::resolve_sync(
        chain,
        input,
        "resolve",
        || {
            std::fs::canonicalize(path)
                .map_err(|e| format!("run_js file '{path}': {e}"))?
                .into_os_string()
                .into_string()
                .map_err(|_| "run_js file: resolved path is not UTF-8".to_string())
        },
        |target| serde_json::json!({"path": target}),
    )
    .map_err(|error| format!("run_js file '{path}': {error} (run_js_file policy)"))
}

impl RunJsFilePolicy {
    /// Authorize and read `path`, returning its contents as a UTF-8 string.
    ///
    /// Returns an error if the path cannot be canonicalized (e.g. it does not
    /// exist), if the policy denies the read, or if the file is not valid
    /// UTF-8.
    pub async fn read(
        &self,
        path: &str,
        mcp_headers: Option<&serde_json::Value>,
    ) -> Result<String, String> {
        let Self::Policy(chain) = self else {
            return Err("run_js_file denied because no pre-hook approved the operation".into());
        };
        let canonical_str = resolve_script(chain, path, mcp_headers)?;
        let input = serde_json::to_value(RunJsFilePolicyInput {
            operation: "read",
            path: &canonical_str,
            mcp_headers,
        })
        .map_err(|e| format!("run_js file policy input error: {}", e))?;

        // When a pre hook rewrites the path, the normalizer re-canonicalizes
        // it immediately, so later hooks — and the policy, which runs last —
        // keep the "policies see canonicalized paths" invariant.
        let canonicalize_path = |input: &mut serde_json::Value| -> Result<(), String> {
            let path = input
                .get("path")
                .and_then(|v| v.as_str())
                .ok_or_else(|| {
                    "run_js file: pre hook produced an input without a string 'path'".to_string()
                })?
                .to_string();
            let canonical = resolve_script(chain, &path, mcp_headers)?;
            input["path"] = serde_json::Value::String(canonical);
            Ok(())
        };
        let effective = if chain.has_stack() {
            chain.run_stack_gate(input, canonicalize_path).await?
        } else {
            match chain.run_pre_with(input, canonicalize_path).await? {
                PreOutcome::Allow(value) => value,
                PreOutcome::Deny(reason) => {
                    return Err(format!(
                        "run_js file '{canonical_str}' {reason} (run_js_file policy)"
                    ));
                }
            }
        };
        super::hooks::verify_operation(&effective, "read", "run_js file")?;
        let path = effective["path"]
            .as_str()
            .ok_or("run_js file: invalid effective path")?;
        let target = path.to_string();
        let code = tokio::task::spawn_blocking(move || {
            use std::io::Read;
            let mut code = String::new();
            super::host_fs::open_read(&target)?.read_to_string(&mut code)?;
            Ok::<_, std::io::Error>(code)
        })
        .await
        .map_err(|e| format!("run_js file: reader task failed: {e}"))?
        .map_err(|e| format!("run_js file '{path}': {e}"))?;
        if !chain.has_post() {
            return Ok(code);
        }
        match chain
            .run_post(&effective, serde_json::json!({"code":code}))
            .await?
        {
            super::hooks::PostOutcome::Allow(output) => output["code"]
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| "run_js_file post hook must return string code".into()),
            super::hooks::PostOutcome::Deny(reason) => Err(format!("run_js_file: {reason}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::opa::{EvalMode, LocalPolicyEvaluator, PolicyChain, PolicyEvaluatorKind};

    #[tokio::test]
    async fn read_grant_never_probes_an_unapproved_path() {
        let directory = tempfile::tempdir().unwrap();
        let policy = RunJsFilePolicy::Policy(chain_from_rego(
            directory.path(),
            "package mcp.run_js_file\ndefault allow = false\nallow if { input.operation == \"read\" }",
        ));
        let missing = directory.path().join("missing.js");
        let err = policy
            .read(missing.to_str().unwrap(), None)
            .await
            .unwrap_err();
        assert!(err.contains("resolve denied"), "{err}");
        assert!(!err.contains("No such file"), "{err}");
    }

    #[tokio::test]
    async fn rewritten_paths_need_a_fresh_resolution_grant() {
        use crate::engine::hooks::{Hook, HookBuilder, HookCaps};
        let directory = tempfile::tempdir().unwrap();
        let original = directory.path().join("entry.js");
        std::fs::write(&original, "1").unwrap();
        let original_path = original.to_str().unwrap().to_owned();
        let chain = HookBuilder::new(
            "run_js_file",
            HookCaps {
                input_mutation: true,
                post: true,
            },
        )
        .pre(Hook::native(move |input| {
            if input["operation"] == "resolve" {
                return Ok(Some(
                    serde_json::json!({"allow":input["path"] == original_path}),
                ));
            }
            let mut rewritten = input.clone();
            rewritten["path"] = serde_json::json!("/not-allowed/other.js");
            Ok(Some(serde_json::json!({"allow":true,"input":rewritten})))
        }))
        .build()
        .unwrap();
        let err = RunJsFilePolicy::Policy(Arc::new(chain))
            .read(original.to_str().unwrap(), None)
            .await
            .unwrap_err();
        assert!(err.contains("resolve denied"), "{err}");
    }

    #[tokio::test]
    async fn legacy_flag_alone_denies() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("script.js");
        std::fs::write(&path, "console.log(1 + 1);\n").unwrap();

        let policy = RunJsFilePolicy::AllowAll;
        assert!(
            policy
                .read(path.to_str().unwrap(), None)
                .await
                .unwrap_err()
                .contains("no pre-hook")
        );
    }

    #[tokio::test]
    async fn test_missing_file_errors() {
        let policy = RunJsFilePolicy::Policy(Arc::new(HookChain::from_policy(
            "run_js_file",
            Arc::new(PolicyChain::allow_all()),
        )));
        let err = policy
            .read("/no/such/file/here.js", None)
            .await
            .expect_err("missing file should error");
        assert!(err.contains("/no/such/file/here.js"), "got: {err}");
    }

    fn rego_allow_under_dir(dir: &str) -> String {
        // Allow only paths beginning with `dir`.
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

        // Canonicalize the directory for the rule so it matches the
        // canonicalized path the policy receives.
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
        assert!(
            err.contains("denied by policy (run_js_file policy)"),
            "got: {err}"
        );
    }
}
