#[path = "support/approval.rs"]
mod approval;

use std::sync::Once;

use server::engine::{
    ExecutionConfig, execute_stateless, initialize_v8,
    subprocess::SubprocessConfig,
};

static INIT: Once = Once::new();

#[cfg(unix)]
#[test]
fn subprocess_environment_is_explicit_only() {
    const WORKER: &str = "MCP_SUBPROCESS_ENV_TEST_WORKER";
    const HOST_SECRET: &str = "MCP_SUBPROCESS_HOST_SECRET";

    if std::env::var_os(WORKER).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("subprocess_environment_is_explicit_only")
            .arg("--exact")
            .arg("--test-threads=1")
            .arg("--nocapture")
            .env(WORKER, "1")
            .env(HOST_SECRET, "must-not-reach-child")
            .output()
            .expect("spawn subprocess environment test worker");
        assert!(
            output.status.success(),
            "subprocess environment test worker failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        return;
    }

    INIT.call_once(initialize_v8);
    let policy = approval::policy();
    let subprocess = SubprocessConfig::new(policy);
    let code = r#"
        const condition =
            'test -z "${MCP_SUBPROCESS_HOST_SECRET+x}" && ' +
            'test "$MCP_SUBPROCESS_ALLOWED" = visible';
        const options = { env: { MCP_SUBPROCESS_ALLOWED: 'visible' } };

        const direct = await new Deno.Command('/bin/sh', {
            args: ['-c', condition],
            ...options,
        }).output();
        if (!direct.success) {
            throw new Error('Deno.Command received ambient or lost explicit environment');
        }

        const shell = await child_process.exec(condition, options);
        if (!shell.success) {
            throw new Error('child_process.exec received ambient or lost explicit environment');
        }
    "#;
    let (result, _) = execute_stateless(
        code,
        ExecutionConfig::new(64 * 1024 * 1024)
            .io_hooks(approval::network())
            .maybe_subprocess_config(Some(&subprocess)),
    );
    assert!(
        result.is_ok(),
        "subprocess environment isolation failed: {result:?}"
    );
}

#[test]
fn subprocess_runs_without_fetch_or_filesystem_config() {
    INIT.call_once(initialize_v8);
    let policy = approval::policy();
    let subprocess = SubprocessConfig::new(policy);
    let code = r#"
        const output = await new Deno.Command('printf', { args: ['hello'] }).output();
        if (output.code !== 0 || new TextDecoder().decode(output.stdout) !== 'hello') {
            throw new Error('unexpected subprocess output');
        }
    "#;
    let (result, _) = execute_stateless(
        code,
        ExecutionConfig::new(64 * 1024 * 1024)
            .io_hooks(approval::network())
            .maybe_subprocess_config(Some(&subprocess)),
    );
    assert!(result.is_ok(), "subprocess execution failed: {result:?}");
}


#[test]
fn child_process_fork_relays_node_ipc() {
    INIT.call_once(initialize_v8);
    let policy = approval::policy();
    let subprocess = SubprocessConfig::new(policy);
    let child = std::env::temp_dir().join(format!(
        "mcp-node-fork-child-{}-{}.mjs",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
    ));
    std::fs::write(
        &child,
        "process.on('message', (message) => { if (process.argv[2] !== 'silent') process.send(message); });\n",
    )
    .unwrap();
    let child_path = serde_json::to_string(child.to_str().unwrap()).unwrap();
    let victim = child.with_extension("victim");
    std::fs::write(&victim, "keep").unwrap();
    let victim_path = serde_json::to_string(victim.to_str().unwrap()).unwrap();
    // Nix may place node outside the default executable search path. Resolve
    // the test executable in the harness without passing its PATH to the child.
    let node = std::process::Command::new("node")
        .args(["-p", "process.execPath"])
        .output()
        .expect("the IPC integration test requires Node.js");
    assert!(node.status.success(), "could not resolve the Node.js executable");
    let node_path = String::from_utf8(node.stdout).unwrap();
    let node_path = serde_json::to_string(node_path.trim_end()).unwrap();
    let code = format!(
        r#"
        globalThis.__NODE_TEST_EXEC_PATH__ = {node_path};
        const {{ fork }} = await import('node:child_process');
        const {{ once }} = await import('node:events');
        const child = fork({child_path});
        child.send({{ hello: 'world' }});
        const [message] = await once(child, 'message');
        if (message?.hello !== 'world') throw new Error('fork IPC did not round-trip');
        child.disconnect();
        await once(child, 'exit');

        const silent = fork({child_path}, ['silent']);
        silent._controlPath = {victim_path};
        silent.send('no reply');
        silent.disconnect();
        await once(silent, 'exit');
        "#,
    );
    let (result, _) = execute_stateless(
        &code,
        ExecutionConfig::new(64 * 1024 * 1024)
            .io_hooks(approval::network())
            .maybe_subprocess_config(Some(&subprocess)),
    );
    let victim_contents = std::fs::read_to_string(&victim).unwrap();
    let _ = std::fs::remove_file(child);
    let _ = std::fs::remove_file(victim);
    assert!(result.is_ok(), "child_process fork failed: {result:?}");
    assert_eq!(victim_contents, "keep", "fork control path escaped private state");
}
