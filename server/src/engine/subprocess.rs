//! OPA-gated subprocess execution for the JavaScript runtime.
//!
//! Provides two subprocess APIs, both policy-gated via OPA:
//!
//! **Deno.Command** (Deno subprocess API):
//! ```js
//! const cmd = new Deno.Command("echo", { args: ["hello"] });
//! const { code, stdout, stderr } = await cmd.output();
//! console.log(new TextDecoder().decode(stdout));
//! ```
//!
//! **child_process.exec** (Node.js-compatible):
//! ```js
//! const { stdout, stderr } = await child_process.exec("echo hello");
//! const result = await child_process.exec("ls -la", { cwd: "/tmp" });
//! ```
//!
//! Every subprocess invocation is evaluated against an OPA policy chain
//! before execution. The policy input includes the command, arguments,
//! working directory, and environment variables.

use std::cell::RefCell;
use std::collections::HashMap;
use std::process::{ExitStatus, Stdio};
use std::rc::Rc;
use std::sync::Arc;

use deno_core::{JsRuntime, OpState, op2};
use deno_error::JsErrorBox;
use serde::Serialize;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

use super::hooks::{HookChain, PostOutcome, PreOutcome};
use super::native_io::{MAX_SUBPROCESS_STREAM_BYTES, NativeIoBudget, run_native_io_task};
use super::opa::PolicyChain;

// ── Configuration ────────────────────────────────────────────────────────

const DEFAULT_SUBPROCESS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Configuration for subprocess execution. Stored in deno_core's `OpState`.
#[derive(Clone, Debug)]
pub struct SubprocessConfig {
    pub hooks: Arc<HookChain>,
    pub timeout: Option<std::time::Duration>,
}

impl SubprocessConfig {
    /// Create from a full [`HookChain`] (used with `--policies-json`).
    pub fn new_with_hooks(hooks: Arc<HookChain>) -> Self {
        Self {
            hooks,
            timeout: Some(DEFAULT_SUBPROCESS_TIMEOUT),
        }
    }

    /// Create from a bare [`PolicyChain`], wrapped as the sole pre hook.
    pub fn new(chain: Arc<PolicyChain>) -> Self {
        Self::new_with_hooks(Arc::new(HookChain::from_policy("subprocess", chain)))
    }

    pub fn with_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }
}

fn configured_timeout(timeout: Option<std::time::Duration>) -> std::time::Duration {
    timeout.unwrap_or(DEFAULT_SUBPROCESS_TIMEOUT)
}

async fn await_with_timeout<T>(
    label: &str,
    command: &str,
    timeout: std::time::Duration,
    task: impl std::future::Future<Output = Result<T, String>>,
) -> Result<T, String> {
    tokio::time::timeout(timeout, task).await.map_err(|_| {
        format!(
            "{label}: '{command}' timed out after {} seconds",
            timeout.as_secs()
        )
    })?
}

// ── Policy input ─────────────────────────────────────────────────────────

#[derive(Serialize)]
struct SubprocessPolicyInput {
    /// The launch operation is "command_output" or "exec".
    operation: String,
    /// The command to execute.
    command: String,
    /// Arguments to the command.
    args: Vec<String>,
    /// Working directory (if specified).
    #[serde(skip_serializing_if = "Option::is_none")]
    cwd: Option<String>,
    /// Environment variables (if specified).
    #[serde(skip_serializing_if = "Option::is_none")]
    env: Option<HashMap<String, String>>,
    stdin: Option<Vec<u8>>,
}

// ── Async deno_core ops ──────────────────────────────────────────────────

/// Async op: Run a command to completion (Deno.Command.output() equivalent).
/// Called from JS via `Deno.core.ops.op_subprocess_output(command, args_json, options_json)`.
/// Returns a JSON string with {code, stdout, stderr}.
#[op2]
#[string]
async fn op_subprocess_output(
    state: Rc<RefCell<OpState>>,
    #[string] command: String,
    #[string] args_json: String,
    #[string] options_json: String,
) -> Result<String, JsErrorBox> {
    let (hooks, timeout, native_io_budget) = extract_runtime_config(&state)?;

    run_native_io_task(async move {
        let display = command.clone();
        await_with_timeout("subprocess", &display, timeout, async move {
            let args: Vec<String> = serde_json::from_str(&args_json)
                .map_err(|e| format!("subprocess: invalid args JSON: {}", e))?;
            let options: SubprocessOptions = serde_json::from_str(&options_json)
                .map_err(|e| format!("subprocess: invalid options JSON: {}", e))?;
            let _native_io_permit = native_io_budget.reserve_operation("subprocess").await?;

            if hooks.has_stack() {
                return run_stack_mode(&hooks, "command_output", &command, &args, &options).await;
            }

            let (eff, eff_input) =
                run_pre_hooks(&hooks, "command_output", &command, &args, &options).await?;
            let result = execute_subprocess_effective(&hooks, eff_input.clone(), None).await?;
            run_post_hooks(&hooks, "command_output", &eff.command, &eff_input, result).await
        })
        .await
    })
    .await
    .map_err(|e| JsErrorBox::generic(format!("subprocess task join error: {}", e)))?
    .map_err(|e: String| JsErrorBox::generic(e))
}

/// Sync op: Run a command to completion (Deno.Command.outputSync() equivalent).
#[op2]
#[string]
fn op_subprocess_output_sync(
    state: &mut OpState,
    #[string] command: String,
    #[string] args_json: String,
    #[string] options_json: String,
) -> Result<String, JsErrorBox> {
    let (hooks, timeout) = {
        let config = state.try_borrow::<SubprocessConfig>().ok_or_else(|| {
            JsErrorBox::generic("subprocess: internal error — no subprocess config available")
        })?;
        (config.hooks.clone(), configured_timeout(config.timeout))
    };
    let native_io_budget = state
        .try_borrow::<NativeIoBudget>()
        .cloned()
        .unwrap_or_else(NativeIoBudget::fallback);
    let args: Vec<String> = serde_json::from_str(&args_json)
        .map_err(|e| JsErrorBox::generic(format!("subprocess: invalid args JSON: {e}")))?;
    let options: SubprocessOptions = serde_json::from_str(&options_json)
        .map_err(|e| JsErrorBox::generic(format!("subprocess: invalid options JSON: {e}")))?;
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("subprocess: failed to create synchronous runtime: {e}"))?;
        let display = command.clone();
        runtime.block_on(await_with_timeout(
            "subprocess",
            &display,
            timeout,
            async move {
                let _native_io_permit = native_io_budget.reserve_operation("subprocess").await?;
                if hooks.has_stack() {
                    return run_stack_mode(&hooks, "command_output", &command, &args, &options)
                        .await;
                }
                let (eff, input) =
                    run_pre_hooks(&hooks, "command_output", &command, &args, &options).await?;
                let result = execute_subprocess_effective(&hooks, input.clone(), None).await?;
                run_post_hooks(&hooks, "command_output", &eff.command, &input, result).await
            },
        ))
    })
    .join()
    .map_err(|_| JsErrorBox::generic("subprocess: synchronous thread panicked"))?
    .map_err(JsErrorBox::generic)
}

/// Async op: Execute a shell command (Node.js child_process.exec equivalent).
/// Called from JS via `Deno.core.ops.op_subprocess_exec(command, options_json)`.
/// Returns a JSON string with {code, stdout, stderr}.
#[op2]
#[string]
async fn op_subprocess_exec(
    state: Rc<RefCell<OpState>>,
    #[string] command: String,
    #[string] options_json: String,
) -> Result<String, JsErrorBox> {
    let (hooks, timeout, native_io_budget) = extract_runtime_config(&state)?;

    run_native_io_task(async move {
        let display = command.clone();
        await_with_timeout("subprocess", &display, timeout, async move {
            let options: SubprocessOptions = serde_json::from_str(&options_json)
                .map_err(|e| format!("subprocess.exec: invalid options JSON: {}", e))?;
            let _native_io_permit = native_io_budget
                .reserve_operation("subprocess.exec")
                .await?;

            // For exec(), the command is run via shell. We pass it as a single
            // string to the shell, so args in the policy input is the full command.
            let shell = if cfg!(target_os = "windows") {
                "cmd"
            } else {
                "/bin/sh"
            };
            let shell_arg = if cfg!(target_os = "windows") {
                "/C"
            } else {
                "-c"
            };

            if hooks.has_stack() {
                return run_stack_mode(
                    &hooks,
                    "exec",
                    shell,
                    &[shell_arg.to_string(), command.clone()],
                    &options,
                )
                .await;
            }

            let (eff, eff_input) = run_pre_hooks(
                &hooks,
                "exec",
                shell,
                &[shell_arg.to_string(), command.clone()],
                &options,
            )
            .await?;
            let encoding = options.encoding.as_deref().unwrap_or("utf8").to_string();
            let result =
                execute_subprocess_effective(&hooks, eff_input.clone(), Some(&encoding)).await?;

            // Post-hook messages name what actually ran: the effective shell
            // command a pre hook may have rewritten, not the original string.
            let effective_display = eff
                .args
                .get(1)
                .cloned()
                .unwrap_or_else(|| eff.command.clone());
            run_post_hooks(&hooks, "exec", &effective_display, &eff_input, result).await
        })
        .await
    })
    .await
    .map_err(|e| JsErrorBox::generic(format!("subprocess task join error: {}", e)))?
    .map_err(|e: String| JsErrorBox::generic(e))
}

// ── Extension registration ──────────────────────────────────────────────

crate::engine::hooks::inventory::registered_extension!(
    subprocess_ext,
    ops = [
        op_subprocess_output,
        op_subprocess_output_sync,
        op_subprocess_exec
    ],
);

pub fn create_extension() -> deno_core::Extension {
    subprocess_ext::init()
}

// ── Inject subprocess JS wrappers into the global scope ─────────────────

pub fn inject_subprocess(runtime: &mut JsRuntime) -> Result<(), String> {
    runtime
        .execute_script("<subprocess-setup>", SUBPROCESS_JS_WRAPPER.to_string())
        .map_err(|e| format!("Failed to install subprocess wrapper: {}", e))?;
    Ok(())
}

/// JavaScript wrapper providing both Deno.Command and child_process.exec APIs.
const SUBPROCESS_JS_WRAPPER: &str = r#"
(function() {
    // ── Base64 decode helper (for binary output from Deno.Command) ──────
    function base64ToUint8Array(base64) {
        var raw = '';
        var chars = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/';
        // Remove padding
        var stripped = base64.replace(/=+$/, '');
        for (var i = 0; i < stripped.length; i += 4) {
            var a = chars.indexOf(stripped[i]);
            var b = chars.indexOf(stripped[i + 1]);
            var c = chars.indexOf(stripped[i + 2]);
            var d = chars.indexOf(stripped[i + 3]);
            var n = (a << 18) | (b << 12) | ((c >= 0 ? c : 0) << 6) | (d >= 0 ? d : 0);
            raw += String.fromCharCode((n >> 16) & 0xFF);
            if (c >= 0) raw += String.fromCharCode((n >> 8) & 0xFF);
            if (d >= 0) raw += String.fromCharCode(n & 0xFF);
        }
        var bytes = new Uint8Array(raw.length);
        for (var j = 0; j < raw.length; j++) {
            bytes[j] = raw.charCodeAt(j);
        }
        return bytes;
    }

    // ── Deno.Command API ────────────────────────────────────────────────
    // https://docs.deno.com/api/deno/subprocess
    //
    // Usage:
    //   const cmd = new Deno.Command("echo", { args: ["hello"] });
    //   const { code, stdout, stderr, success } = await cmd.output();
    //
    //   // stdout/stderr are Uint8Array by default
    //   console.log(new TextDecoder().decode(stdout));

    function DenoCommand(command, options) {
        if (typeof command !== 'string') {
            throw new TypeError('Deno.Command: command must be a string');
        }
        this._command = command;
        this._options = options || {};
    }

    DenoCommand.prototype.output = async function() {
        var args = this._options.args || [];
        if (!Array.isArray(args)) {
            throw new TypeError('Deno.Command: args must be an array');
        }
        var argsJson = JSON.stringify(args.map(String));
        var optionsJson = JSON.stringify({
            cwd: this._options.cwd || null,
            env: this._options.env || null,
            stdin: this._options.stdin || null,
        });

        var rawResult = await Deno.core.ops.op_subprocess_output(
            this._command, argsJson, optionsJson
        );
        var result = JSON.parse(rawResult);

        return {
            code: result.code,
            success: result.success,
            stdout: base64ToUint8Array(result.stdout),
            stderr: base64ToUint8Array(result.stderr),
            signal: null,
        };
    };

    DenoCommand.prototype.outputSync = function() {
        var args = this._options.args || [];
        if (!Array.isArray(args)) {
            throw new TypeError('Deno.Command: args must be an array');
        }
        var argsJson = JSON.stringify(args.map(String));
        var optionsJson = JSON.stringify({
            cwd: this._options.cwd || null,
            env: this._options.env || null,
            stdin: this._options.stdin || null,
        });
        var rawResult = Deno.core.ops.op_subprocess_output_sync(
            this._command, argsJson, optionsJson
        );
        var result = JSON.parse(rawResult);
        return {
            code: result.code,
            success: result.success,
            stdout: base64ToUint8Array(result.stdout),
            stderr: base64ToUint8Array(result.stderr),
            signal: null,
        };
    };

    DenoCommand.prototype.spawn = function() {
        throw new Error('Deno.Command.spawn() is not yet supported; use output() instead');
    };

    // Attach to Deno namespace (create if needed)
    if (typeof globalThis.Deno === 'undefined') {
        globalThis.Deno = {};
    }
    globalThis.Deno.Command = DenoCommand;

    // ── child_process.exec API ──────────────────────────────────────────
    // https://docs.deno.com/api/node/child_process/~/exec
    //
    // Usage:
    //   const { stdout, stderr } = await child_process.exec("echo hello");
    //   const result = await child_process.exec("ls -la", { cwd: "/tmp" });
    //
    // Returns a Promise that resolves to { code, stdout, stderr, success }.
    // Encoding defaults to "utf8" (returns strings).
    // Set encoding to "buffer" to get base64-encoded binary output.

    globalThis.child_process = {
        exec: async function(command, options) {
            if (typeof command !== 'string') {
                throw new TypeError('child_process.exec: command must be a string');
            }
            var opts = options || {};
            var optionsJson = JSON.stringify({
                cwd: opts.cwd || null,
                env: opts.env || null,
                encoding: opts.encoding || 'utf8',
                timeout: opts.timeout || null,
            });

            var rawResult = await Deno.core.ops.op_subprocess_exec(
                command, optionsJson
            );
            var result = JSON.parse(rawResult);

            if (result.encoding === 'buffer') {
                result.stdout = base64ToUint8Array(result.stdout);
                result.stderr = base64ToUint8Array(result.stderr);
            }

            return {
                code: result.code,
                stdout: result.stdout,
                stderr: result.stderr,
                success: result.success,
            };
        },
    };
})();
"#;

// ── Helpers ──────────────────────────────────────────────────────────────

#[derive(Clone, serde::Deserialize)]
struct SubprocessOptions {
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    env: Option<HashMap<String, String>>,
    #[serde(default)]
    encoding: Option<String>,
    #[allow(dead_code)]
    #[serde(default)]
    timeout: Option<u64>,
    #[serde(default)]
    stdin: Option<Vec<u8>>,
}

fn extract_runtime_config(
    state: &Rc<RefCell<OpState>>,
) -> Result<(Arc<HookChain>, std::time::Duration, NativeIoBudget), JsErrorBox> {
    let state = state.borrow();
    let config = state.try_borrow::<SubprocessConfig>().ok_or_else(|| {
        JsErrorBox::generic("subprocess: internal error — no subprocess config available")
    })?;
    let native_io_budget = state
        .try_borrow::<NativeIoBudget>()
        .cloned()
        .unwrap_or_else(NativeIoBudget::fallback);
    Ok((
        config.hooks.clone(),
        configured_timeout(config.timeout),
        native_io_budget,
    ))
}

/// The execution fields a pre hook may have mutated, extracted back out of
/// the effective hook-chain input.
#[derive(serde::Deserialize)]
struct EffectiveSubprocess {
    #[serde(default)]
    stdin: Option<Vec<u8>>,
    command: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    env: Option<HashMap<String, String>>,
}

struct CollectedOutput {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

async fn read_stream_limited<R>(
    mut reader: R,
    stream: &str,
    limit: usize,
) -> Result<Vec<u8>, String>
where
    R: AsyncRead + Unpin,
{
    let mut output = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let read = reader
            .read(&mut chunk)
            .await
            .map_err(|error| format!("subprocess: failed to read {stream}: {error}"))?;
        if read == 0 {
            return Ok(output);
        }
        if read > limit.saturating_sub(output.len()) {
            return Err(format!("subprocess: {stream} exceeds {limit}-byte limit"));
        }
        output.extend_from_slice(&chunk[..read]);
    }
}

async fn collect_output_limited(
    mut command: tokio::process::Command,
    input: Option<Vec<u8>>,
    command_name: &str,
) -> Result<CollectedOutput, String> {
    if input.is_some() {
        command.stdin(Stdio::piped());
    } else {
        command.stdin(Stdio::null());
    }
    command.stdout(Stdio::piped()).stderr(Stdio::piped());

    let mut child = command
        .spawn()
        .map_err(|error| format!("subprocess: failed to execute '{command_name}': {error}"))?;
    let stdin = child.stdin.take();
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "subprocess: failed to capture stdout".to_string())?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "subprocess: failed to capture stderr".to_string())?;

    let write_stdin = async move {
        if let (Some(mut stdin), Some(input)) = (stdin, input) {
            stdin
                .write_all(&input)
                .await
                .map_err(|error| format!("subprocess: failed to write stdin: {error}"))?;
        }
        Ok::<(), String>(())
    };
    let wait = async {
        child
            .wait()
            .await
            .map_err(|error| format!("subprocess: failed to wait: {error}"))
    };

    let collected = tokio::try_join!(
        write_stdin,
        read_stream_limited(stdout, "stdout", MAX_SUBPROCESS_STREAM_BYTES),
        read_stream_limited(stderr, "stderr", MAX_SUBPROCESS_STREAM_BYTES),
        wait,
    );

    match collected {
        Ok(((), stdout, stderr, status)) => Ok(CollectedOutput {
            status,
            stdout,
            stderr,
        }),
        Err(error) => {
            // An oversized or failed pipe must not leave a producer running.
            // kill() also waits for termination, so the child is reaped here.
            let _ = child.kill().await;
            Err(error)
        }
    }
}

/// The real subprocess executor: run the effective command and produce the
/// result document `{code, stdout, stderr, success}` (stdout/stderr base64).
/// In layered-stack mode this is the innermost layer and may run more than
/// once (a layer may retry).
async fn execute_subprocess_effective(
    hooks: &HookChain,
    effective: serde_json::Value,
    encoding: Option<&str>,
) -> Result<serde_json::Value, String> {
    let eff: EffectiveSubprocess = serde_json::from_value(effective.clone())
        .map_err(|e| format!("subprocess: invalid effective input: {}", e))?;

    // The public APIs return a single buffered result. Authorize every
    // requested pipe, cwd and environment before launching so even a veto
    // on the last sub-operation leaves the command unstarted. Retry paths
    // call this executor again and therefore acquire their own decisions.
    let mut request = effective;
    request["parent_operation"] = request["operation"].clone();
    let mut attempts = Vec::new();
    for (op, required) in [
        ("cwd", eff.cwd.is_some()),
        ("env", eff.env.is_some()),
        ("stdin", eff.stdin.is_some()),
        ("stdout", true),
        ("stderr", true),
        ("status", true),
    ] {
        if required {
            hooks.transport_gate(&request, op).await?;
            if hooks.has_post() {
                attempts.push(op);
            }
        }
    }

    let mut cmd = tokio::process::Command::new(&eff.command);
    cmd.args(&eff.args);
    cmd.kill_on_drop(true);
    // `eff.env` is the complete child environment. Do not inherit ambient
    // server variables that the policy could not inspect.
    cmd.env_clear();
    if let Some(ref cwd) = eff.cwd {
        cmd.current_dir(cwd);
    }
    if let Some(ref env) = eff.env {
        cmd.envs(env);
    }

    let stdin_bytes = eff.stdin.as_ref().map_or(0, Vec::len);
    let output = collect_output_limited(cmd, eff.stdin, &eff.command).await?;
    for op in attempts {
        // This request is fixed. Reuse its buffer instead of retaining a
        // whole copy of stdin and the environment for each pipe.
        request["operation"] = serde_json::json!(op);
        let metadata = match op {
            "cwd" | "env" => serde_json::json!({"applied": true}),
            "stdin" => serde_json::json!({"bytes": stdin_bytes}),
            "stdout" => serde_json::json!({"bytes": output.stdout.len()}),
            "stderr" => serde_json::json!({"bytes": output.stderr.len()}),
            "status" => serde_json::json!({
                "code": output.status.code().unwrap_or(-1),
                "success": output.status.success(),
            }),
            _ => return Err("subprocess: unclassified operation".into()),
        };
        hooks.check_post(&request, metadata).await?;
    }

    let mut result = match encoding {
        // exec: honor the caller's encoding and echo it for the JS wrapper.
        Some(enc) => {
            let (stdout, stderr) = if enc == "buffer" {
                (base64_encode(&output.stdout), base64_encode(&output.stderr))
            } else {
                (
                    String::from_utf8_lossy(&output.stdout).to_string(),
                    String::from_utf8_lossy(&output.stderr).to_string(),
                )
            };
            serde_json::json!({ "stdout": stdout, "stderr": stderr, "encoding": enc })
        }
        // command_output: always base64 (the JS side decodes to Uint8Array).
        None => serde_json::json!({
            "stdout": base64_encode(&output.stdout),
            "stderr": base64_encode(&output.stderr),
        }),
    };
    result["code"] = serde_json::json!(output.status.code().unwrap_or(-1));
    result["success"] = serde_json::json!(output.status.success());
    Ok(result)
}

/// Layered-stack mode: the executor is the innermost layer; layers may
/// rewrite the command, short-circuit with a synthetic result, retry, or
/// transform the result document.
async fn run_stack_mode(
    hooks: &Arc<HookChain>,
    operation: &str,
    command: &str,
    args: &[String],
    options: &SubprocessOptions,
) -> Result<String, String> {
    let input = SubprocessPolicyInput {
        operation: operation.to_string(),
        command: command.to_string(),
        args: args.to_vec(),
        cwd: options.cwd.clone(),
        env: options.env.clone(),
        stdin: options.stdin.clone(),
    };
    let input_value = serde_json::to_value(&input)
        .map_err(|e| format!("subprocess.{}: failed to serialize input: {}", operation, e))?;
    // exec honors the caller's encoding; command_output is always base64.
    let encoding: Option<String> = if operation == "exec" {
        Some(
            options
                .encoding
                .clone()
                .unwrap_or_else(|| "utf8".to_string()),
        )
    } else {
        None
    };
    let attempts = hooks.clone();
    let executor: super::hooks::StackExecutor = std::sync::Arc::new(move |effective| {
        let hooks = attempts.clone();
        let encoding = encoding.clone();
        Box::pin(async move {
            execute_subprocess_effective(&hooks, effective, encoding.as_deref()).await
        }) as std::pin::Pin<Box<dyn std::future::Future<Output = _> + Send>>
    });
    let output = hooks
        .run_stack_full(input_value, |_| Ok(()), executor)
        .await?;
    Ok(output.to_string())
}

/// Run pre hooks + policy over the subprocess input. Returns the effective
/// (possibly hook-mutated) execution parameters and the effective input
/// document (for post hooks).
async fn run_pre_hooks(
    hooks: &HookChain,
    operation: &str,
    command: &str,
    args: &[String],
    options: &SubprocessOptions,
) -> Result<(EffectiveSubprocess, serde_json::Value), String> {
    let input = SubprocessPolicyInput {
        operation: operation.to_string(),
        command: command.to_string(),
        args: args.to_vec(),
        cwd: options.cwd.clone(),
        env: options.env.clone(),
        stdin: options.stdin.clone(),
    };

    let input_value = serde_json::to_value(&input).map_err(|e| {
        format!(
            "subprocess.{}: failed to serialize policy input: {}",
            operation, e
        )
    })?;

    let effective = match hooks
        .run_pre(input_value)
        .await
        .map_err(|e| format!("subprocess.{}: hook chain error: {}", operation, e))?
    {
        PreOutcome::Allow(v) => {
            super::hooks::verify_operation(&v, operation, &format!("subprocess.{}", operation))?;
            v
        }
        PreOutcome::Deny(deny) => {
            return Err(format!(
                "subprocess.{} {}: '{}' is not allowed",
                operation, deny, command
            ));
        }
    };

    let eff: EffectiveSubprocess = serde_json::from_value(effective.clone()).map_err(|e| {
        format!(
            "subprocess.{}: invalid effective input after pre hooks: {}",
            operation, e
        )
    })?;
    Ok((eff, effective))
}

/// Run post hooks over the result JSON ({code, stdout, stderr, success, ...};
/// stdout/stderr encoding matches what JS receives — base64 for buffers).
async fn run_post_hooks(
    hooks: &HookChain,
    operation: &str,
    command: &str,
    eff_input: &serde_json::Value,
    result: serde_json::Value,
) -> Result<String, String> {
    if !hooks.has_post() {
        return Ok(result.to_string());
    }
    match hooks.run_post(eff_input, result).await? {
        PostOutcome::Allow(v) => Ok(v.to_string()),
        PostOutcome::Deny(deny) => Err(format!(
            "subprocess.{} result {}: '{}'",
            operation, deny, command
        )),
    }
}

fn base64_encode(data: &[u8]) -> String {
    use std::fmt::Write;
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut result = String::with_capacity((data.len() + 2) / 3 * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        let _ = write!(result, "{}", CHARS[((n >> 18) & 0x3F) as usize] as char);
        let _ = write!(result, "{}", CHARS[((n >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            let _ = write!(result, "{}", CHARS[((n >> 6) & 0x3F) as usize] as char);
        } else {
            result.push('=');
        }
        if chunk.len() > 2 {
            let _ = write!(result, "{}", CHARS[(n & 0x3F) as usize] as char);
        } else {
            result.push('=');
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn veto_on_any_buffered_suboperation_prevents_launch() {
        use crate::engine::hooks::{Hook, HookBuilder, HookCaps};
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("started");
        for denied in ["cwd", "env", "stdin", "stdout", "stderr", "status"] {
            let chain = HookBuilder::new(
                "subprocess",
                HookCaps {
                    input_mutation: true,
                    post: true,
                },
            )
            .pre(Hook::native(move |input| {
                if input["operation"] != "command_output" {
                    assert_eq!(input["parent_operation"], "command_output");
                }
                Ok(Some(
                    serde_json::json!({"allow":input["operation"] != denied}),
                ))
            }))
            .build()
            .unwrap();
            let options = SubprocessOptions {
                stdin: Some(vec![1]),
                env: Some(HashMap::new()),
                cwd: Some(directory.path().to_string_lossy().into_owned()),
                timeout: None,
                encoding: None,
            };
            let args = vec!["-c".into(), ": >started".into()];
            let (_, input) = run_pre_hooks(&chain, "command_output", "/bin/sh", &args, &options)
                .await
                .unwrap();
            let err = execute_subprocess_effective(&chain, input, None)
                .await
                .unwrap_err();
            assert!(err.contains(denied), "{err}");
            assert!(!marker.exists());
        }
    }

    #[test]
    fn test_subprocess_policy_input_serialization() {
        let input = SubprocessPolicyInput {
            stdin: None,
            operation: "command_output".to_string(),
            command: "echo".to_string(),
            args: vec!["hello".to_string(), "world".to_string()],
            cwd: Some("/tmp".to_string()),
            env: None,
        };
        let json = serde_json::to_string(&input).unwrap();
        assert!(json.contains("\"operation\":\"command_output\""));
        assert!(json.contains("\"command\":\"echo\""));
        assert!(json.contains("\"args\":[\"hello\",\"world\"]"));
        assert!(json.contains("\"cwd\":\"/tmp\""));
        assert!(!json.contains("\"env\""));
    }

    #[test]
    fn subprocess_config_has_mandatory_default_timeout() {
        let config =
            SubprocessConfig::new_with_hooks(Arc::new(HookChain::permissive("subprocess")));
        assert_eq!(config.timeout, Some(DEFAULT_SUBPROCESS_TIMEOUT));
        assert_eq!(configured_timeout(None), DEFAULT_SUBPROCESS_TIMEOUT);
        let override_timeout = std::time::Duration::from_secs(5);
        assert_eq!(
            configured_timeout(config.with_timeout(override_timeout).timeout),
            override_timeout
        );
    }

    #[test]
    fn test_subprocess_policy_input_with_env() {
        let mut env = HashMap::new();
        env.insert("PATH".to_string(), "/usr/bin".to_string());
        let input = SubprocessPolicyInput {
            stdin: None,
            operation: "exec".to_string(),
            command: "/bin/sh".to_string(),
            args: vec!["-c".to_string(), "ls".to_string()],
            cwd: None,
            env: Some(env),
        };
        let json = serde_json::to_string(&input).unwrap();
        assert!(json.contains("\"env\":{\"PATH\":\"/usr/bin\"}"));
        assert!(!json.contains("\"cwd\""));
    }

    #[test]
    fn test_base64_encode() {
        assert_eq!(base64_encode(b"hello"), "aGVsbG8=");
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"a"), "YQ==");
        assert_eq!(base64_encode(b"ab"), "YWI=");
        assert_eq!(base64_encode(b"abc"), "YWJj");
        assert_eq!(base64_encode(b"Hello, World!"), "SGVsbG8sIFdvcmxkIQ==");
    }

    #[tokio::test]
    async fn bounded_reader_preserves_allowed_output() {
        let output = read_stream_limited(&b"abcdefgh"[..], "stdout", 8)
            .await
            .unwrap();
        assert_eq!(output, b"abcdefgh");
    }

    #[tokio::test]
    async fn bounded_reader_rejects_oversized_output() {
        let error = read_stream_limited(&b"abcdefghi"[..], "stderr", 8)
            .await
            .unwrap_err();
        assert_eq!(error, "subprocess: stderr exceeds 8-byte limit");
    }

    #[test]
    fn test_subprocess_options_deserialize() {
        let json = r#"{"cwd": "/tmp", "env": {"KEY": "val"}, "encoding": "utf8"}"#;
        let opts: SubprocessOptions = serde_json::from_str(json).unwrap();
        assert_eq!(opts.cwd.as_deref(), Some("/tmp"));
        assert_eq!(opts.env.as_ref().unwrap()["KEY"], "val");
        assert_eq!(opts.encoding.as_deref(), Some("utf8"));
    }

    #[test]
    fn test_subprocess_options_defaults() {
        let json = r#"{}"#;
        let opts: SubprocessOptions = serde_json::from_str(json).unwrap();
        assert!(opts.cwd.is_none());
        assert!(opts.env.is_none());
        assert!(opts.encoding.is_none());
    }
}
