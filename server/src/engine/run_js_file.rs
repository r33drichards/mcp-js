//! Policy-gated file loading for the `run_js` tool.
//!
//! When a caller supplies a `file` path instead of inline `code`, the server
//! reads that file **from its own filesystem** and executes its contents.
//! Because this is a host-side read driven by caller input, it is OFF by
//! default and unlocked only by one of:
//!
//!   - `--allow-run-js-file` — allow reading any path the server process can
//!     access (the easy "allow all" switch), or
//!   - a `run_js_file` policy in `--policies-json` — a Rego/OPA chain decides,
//!     per path, which files may be read (e.g. restrict to a directory).
//!
//! The path is canonicalized (symlinks and `..` resolved) before policy
//! evaluation and reading, so a policy that authorizes by directory prefix
//! cannot be bypassed with `../` segments.

use std::sync::Arc;

use serde::Serialize;

use super::hooks::{HookChain, PreOutcome};

/// How `run_js` file-path reads are authorized.
#[derive(Clone, Debug)]
pub enum RunJsFilePolicy {
    /// Allow reading any path the server process can access
    /// (`--allow-run-js-file`).
    AllowAll,
    /// Evaluate each path against a hook chain — pre hooks (which may deny
    /// the read or rewrite the path) followed by the policy chain
    /// (`run_js_file` in `--policies-json`).
    Policy(Arc<HookChain>),
}

/// Input handed to a `run_js_file` policy for each read.
#[derive(Serialize)]
struct RunJsFilePolicyInput<'a> {
    /// Always `"read"` — the only operation on a script file.
    operation: &'a str,
    /// Canonicalized (symlink- and `..`-resolved) absolute path.
    path: &'a str,
    /// `X-MCP-*` headers from the MCP session, when available.
    #[serde(skip_serializing_if = "Option::is_none")]
    mcp_headers: Option<&'a serde_json::Value>,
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
        // Canonicalize first so policies (and our own checks) see the real,
        // symlink-resolved path rather than caller-controlled `..` segments.
        // This also surfaces a clear not-found error before policy evaluation.
        let canonical = tokio::fs::canonicalize(path)
            .await
            .map_err(|e| format!("run_js file '{}': {}", path, e))?;
        let canonical_str = canonical.into_os_string().into_string().map_err(|_| "non-UTF-8 source path")?;

        let initial = tokio::fs::symlink_metadata(&canonical_str)
            .await
            .map_err(|e| format!("run_js file '{path}': {e}"))?;
        let mut effective_path = canonical_str.clone();
        if let RunJsFilePolicy::Policy(chain) = self {
            let input = serde_json::to_value(RunJsFilePolicyInput {
                operation: "read",
                path: &canonical_str,
                mcp_headers,
            })
            .map_err(|e| format!("run_js file policy input error: {}", e))?;

            // When a pre hook rewrites the path, the normalizer re-canonicalizes
            // it immediately, so later hooks — and the policy, which runs last —
            // keep the "policies see canonicalized paths" invariant.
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
                input["path"] = serde_json::json!(canonical.into_os_string().into_string().map_err(|_| "non-UTF-8 source path")?);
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

        let expected = if effective_path == canonical_str {
            initial
        } else {
            tokio::fs::symlink_metadata(&effective_path)
                .await
                .map_err(|e| format!("run_js file '{effective_path}': {e}"))?
        };
        tokio::task::spawn_blocking(move || read_authorized_source(&effective_path, &expected))
            .await
            .map_err(|e| format!("run_js file task: {e}"))?
            .map_err(|e| format!("run_js file '{}': {}", path, e))
    }
}

#[cfg(unix)]
fn read_authorized_source(path: &str, expected: &std::fs::Metadata) -> std::io::Result<String> {
    use std::io::Read;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::path::{Component, Path};

    // Keep each parent open while resolving its child. Never follow a link
    // substituted after the policy authorized the canonical absolute path.
    let mut parts = Path::new(path).components().peekable();
    if parts.next() != Some(Component::RootDir) {
        return Err(std::io::ErrorKind::PermissionDenied.into());
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let dir_flags = libc::O_PATH | libc::O_DIRECTORY;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let dir_flags = libc::O_RDONLY | libc::O_DIRECTORY;
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new().read(true).custom_flags(dir_flags).open("/")?;
    while let Some(component) = parts.next() {
        let Component::Normal(name) = component else {
            return Err(std::io::ErrorKind::PermissionDenied.into());
        };
        let name = std::ffi::CString::new(name.as_encoded_bytes())?;
        let access = if parts.peek().is_some() {
            dir_flags
        } else {
            libc::O_RDONLY | libc::O_NONBLOCK
        };
        let flags = access | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: the parent and NUL-terminated name live through openat.
        let fd = unsafe { libc::openat(file.as_raw_fd(), name.as_ptr(), flags) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: openat returned a new descriptor, transferred exactly once.
        file = unsafe { std::fs::File::from_raw_fd(fd) };
    }
    use std::os::unix::fs::MetadataExt;
    let actual = file.metadata()?;
    if (actual.dev(), actual.ino()) != (expected.dev(), expected.ino()) {
        return Err(std::io::ErrorKind::PermissionDenied.into());
    }
    if !actual.is_file() {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    let mut source = String::new();
    file.read_to_string(&mut source)?;
    Ok(source)
}

#[cfg(not(unix))]
fn read_authorized_source(_path: &str, _expected: &std::fs::Metadata) -> std::io::Result<String> {
    Err(std::io::ErrorKind::Unsupported.into())
}

#[cfg(test)]
mod tests {

    #[cfg(unix)]
    #[test]
    fn security_regression_source_requires_link_free_components() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(root.join("src/main.js"), "42").unwrap();
        std::os::unix::fs::symlink("src", root.join("redirect")).unwrap();
        std::os::unix::fs::symlink("src/main.js", root.join("link")).unwrap();
        let expected = std::fs::metadata(root.join("src/main.js")).unwrap();
        let read = |name: &str| super::read_authorized_source(root.join(name).to_str().unwrap(), &expected);
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::PermissionsExt;
            let src = root.join("src");
            std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o111)).unwrap();
            let result = read("src/main.js");
            std::fs::set_permissions(src, std::fs::Permissions::from_mode(0o700)).unwrap();
            assert_eq!(result.unwrap(), "42");
        }
        assert_eq!(read("src/main.js").unwrap(), "42");
        assert!(read("redirect/main.js").is_err());
        assert!(read("link").is_err());
        std::fs::rename(root.join("src/main.js"), root.join("previous")).unwrap();
        std::fs::write(root.join("src/main.js"), "replacement").unwrap();
        assert!(read("src/main.js").is_err());
    }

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
        assert!(err.contains("denied by policy (run_js_file policy)"), "got: {err}");
    }
}
