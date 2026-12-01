//! Stateless Bun execution in an isolated Linux container.

use std::io;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::time::{Instant, sleep_until};
use tokio_util::sync::CancellationToken;

use super::console::ConsoleLogState;

pub(crate) const IMAGE: &str = "oven/bun:1.4.4-alpine";
const OUTPUT_LIMIT: usize = 1024 * 1024;
const DIAGNOSTIC_LIMIT: usize = 4096;
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(3);
const GUEST_USER: &str = "65534:65534";

pub(super) enum ExecutionError {
    Failed(String),
    TimedOut,
    Cancelled,
}

pub(super) async fn execute(
    code: String,
    memory_bytes: usize,
    timeout: Duration,
    cancelled: CancellationToken,
    console: &ConsoleLogState,
) -> Result<String, ExecutionError> {
    let name = format!("mcp-v8-bun-{}", uuid::Uuid::new_v4());
    let deadline = Instant::now()
        .checked_add(timeout)
        .ok_or_else(|| ExecutionError::Failed("Bun execution timeout is too large".to_owned()))?;

    tokio::select! {
        biased;
        _ = cancelled.cancelled() => return Err(ExecutionError::Cancelled),
        _ = sleep_until(deadline) => return Err(ExecutionError::TimedOut),
        result = check_docker() => result?,
    }

    let result = {
        let creation = finish_creation(create(&name, memory_bytes, timeout)?);
        tokio::pin!(creation);
        let result = tokio::select! {
            biased;
            _ = cancelled.cancelled() => Err(ExecutionError::Cancelled),
            _ = sleep_until(deadline) => Err(ExecutionError::TimedOut),
            result = &mut creation => result,
        };
        if matches!(
            result,
            Err(ExecutionError::TimedOut | ExecutionError::Cancelled)
        ) {
            // The daemon may still be creating the named container. Give
            // creation time to finish so removal can find it. No code has
            // been sent, and the interrupted container is never started.
            let _ = tokio::time::timeout(CLEANUP_TIMEOUT, creation).await;
        }
        result
    };

    let result = match result {
        Ok(()) => tokio::select! {
            biased;
            _ = cancelled.cancelled() => Err(ExecutionError::Cancelled),
            _ = sleep_until(deadline) => Err(ExecutionError::TimedOut),
            result = run(&name, code.as_bytes(), console) => result,
        },
        Err(error) => Err(error),
    };

    // Remove the container and any guest subprocesses before returning. The
    // watchdog also removes itself if the host or Docker attachment disappears.
    if let Err(error) = remove(&name).await {
        tracing::warn!(container = name, %error, "Bun container cleanup failed");
        if result.is_ok() {
            return Err(ExecutionError::Failed(error));
        }
    }
    result
}

fn docker() -> Command {
    let mut command = Command::new("docker");
    command.kill_on_drop(true);
    command
}

async fn check_docker() -> Result<(), ExecutionError> {
    // Some Docker daemons accept resource flags but ignore them. The CLI's
    // typed info exposes CPUCfsQuota even when its JSON omits a false value.
    let output = docker()
        .args([
            "info",
            "--format",
            "{{if and (eq .OSType \"linux\") .CPUCfsQuota .MemoryLimit .SwapLimit .PidsLimit}}enabled{{end}}",
        ])
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|error| ExecutionError::Failed(format!("Could not run Docker for Bun: {error}")))?;
    if !output.status.success() {
        let detail = diagnostic(&output.stderr);
        return Err(ExecutionError::Failed(format!(
            "Could not access Docker for Bun: {detail}"
        )));
    }
    if output.stdout.trim_ascii() == b"enabled" {
        return Ok(());
    }
    Err(ExecutionError::Failed(
        "Bun requires a Linux Docker daemon with cgroup CPU, memory, swap, and PID limits enabled"
            .to_owned(),
    ))
}

fn create(name: &str, memory_bytes: usize, timeout: Duration) -> Result<Child, ExecutionError> {
    let memory = memory_bytes.to_string();
    // Allow the host to report its deadline first. Only the trusted image's
    // sleep command runs as root. Its exit destroys the guest's PID namespace,
    // and the guest's separate UID cannot signal the watchdog.
    let watchdog = timeout.as_secs().saturating_add(2).to_string();
    let mut command = docker();
    command.args([
        "create",
        "--name",
        name,
        "--rm",
        "--pull=never",
        "--init",
        "--network=none",
        "--ipc=none",
        "--cap-drop=ALL",
        "--security-opt=no-new-privileges=true",
        "--read-only",
        "--user=0:0",
        "--pids-limit=64",
        "--cpus=1",
        "--memory",
        &memory,
        "--memory-swap",
        &memory,
        "--log-driver=none",
        "--no-healthcheck",
        "--entrypoint=/bin/busybox",
    ]);
    // Docker can inject credentials in proxy URLs from its client config.
    for variable in [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "FTP_PROXY",
        "ALL_PROXY",
        "NO_PROXY",
    ] {
        command.arg("--env").arg(format!("{variable}="));
        command
            .arg("--env")
            .arg(format!("{}=", variable.to_ascii_lowercase()));
    }
    command
        .args([IMAGE, "sleep", &watchdog])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| ExecutionError::Failed(format!("Could not run Docker for Bun: {error}")))
}

async fn finish_creation(child: Child) -> Result<(), ExecutionError> {
    let output = child.wait_with_output().await.map_err(|error| {
        ExecutionError::Failed(format!("Could not create Bun container: {error}"))
    })?;
    if output.status.success() {
        Ok(())
    } else {
        let detail = diagnostic(&output.stderr);
        Err(ExecutionError::Failed(format!(
            "Could not create Bun container. Verify Docker is available and `{IMAGE}` is installed locally: {detail}",
        )))
    }
}

async fn run(name: &str, code: &[u8], console: &ConsoleLogState) -> Result<String, ExecutionError> {
    let output = docker()
        .args(["start", name])
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|error| {
            ExecutionError::Failed(format!("Could not start Bun container: {error}"))
        })?;
    if !output.status.success() {
        let detail = diagnostic(&output.stderr);
        return Err(ExecutionError::Failed(format!(
            "Could not start Bun container: {detail}"
        )));
    }
    let mut child = docker()
        .args([
            "exec",
            "--interactive",
            "--user",
            GUEST_USER,
            name,
            "bun",
            "run",
            "--smol",
            "--no-install",
            "--no-env-file",
            "-",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| ExecutionError::Failed(format!("Could not execute Bun: {error}")))?;

    let mut input = child.stdin.take().expect("Docker stdin is piped");
    let output = child.stdout.take().expect("Docker stdout is piped");
    let errors = child.stderr.take().expect("Docker stderr is piped");
    let send_code = async move {
        match input.write_all(code).await {
            // A startup failure may close stdin early. Its stderr and exit
            // status are more informative than the broken pipe.
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
            result => result,
        }
    };
    let (_, _, stderr, status) = tokio::try_join!(
        send_code,
        capture(output, false, console),
        capture(errors, true, console),
        child.wait(),
    )
    .map_err(|error| ExecutionError::Failed(format!("Bun container I/O: {error}")))?;
    exit_result(status, &stderr)
}

async fn capture(
    mut stream: impl AsyncRead + Unpin,
    stderr: bool,
    console: &ConsoleLogState,
) -> io::Result<Vec<u8>> {
    let mut read_buffer = [0u8; 8192];
    let mut remaining = OUTPUT_LIMIT;
    let mut diagnostic = Vec::new();
    loop {
        let read = stream.read(&mut read_buffer).await?;
        if read == 0 {
            return Ok(diagnostic);
        }
        let accepted = read.min(remaining);
        let bytes = &read_buffer[..accepted];
        if stderr {
            let prefix = accepted.min(DIAGNOSTIC_LIMIT - diagnostic.len());
            diagnostic.extend_from_slice(&bytes[..prefix]);
            console.write_stderr(bytes);
        } else {
            console.write(bytes);
        }
        remaining -= accepted;
        if accepted < read {
            let stream = if stderr { "stderr" } else { "stdout" };
            return Err(io::Error::other(format!(
                "{stream} exceeded {OUTPUT_LIMIT} bytes"
            )));
        }
    }
}

fn exit_result(status: ExitStatus, stderr: &[u8]) -> Result<String, ExecutionError> {
    if status.success() {
        return Ok(String::new());
    }
    let detail = diagnostic(stderr);
    let message = if detail.is_empty() {
        format!("Bun container terminated with {status}")
    } else {
        format!("Bun container terminated with {status}: {detail}")
    };
    Err(ExecutionError::Failed(message))
}

fn diagnostic(bytes: &[u8]) -> String {
    String::from_utf8_lossy(&bytes[..bytes.len().min(DIAGNOSTIC_LIMIT)])
        .trim()
        .to_owned()
}

async fn remove(name: &str) -> Result<(), String> {
    let output = tokio::time::timeout(
        CLEANUP_TIMEOUT,
        docker()
            .args(["rm", "--force", name])
            .stdin(Stdio::null())
            .output(),
    )
    .await
    .map_err(|_| "Timed out removing Bun container".to_owned())?
    .map_err(|error| format!("Could not remove Bun container: {error}"))?;
    let detail = diagnostic(&output.stderr);
    if output.status.success()
        || detail.contains("No such container")
        || detail.contains("removal of container") && detail.contains("already in progress")
    {
        return Ok(());
    }
    Err(format!("Could not remove Bun container: {detail}"))
}
