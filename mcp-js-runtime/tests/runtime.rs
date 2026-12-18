//! A client of the public Rust API, with no process or binding layer.
use async_trait::async_trait;
use futures::executor::block_on;
use mcp_js_runtime::{Backend, Config, Runtime, RuntimeError, ToolDefinition};
use serde_json::{Value, json};

fn run(runtime: &Runtime, code: &str) -> Value {
    let reply = runtime.call_tool("run_js", json!({"code": code})).unwrap();
    serde_json::from_str(reply["content"][0]["text"].as_str().unwrap()).unwrap()
}

#[test]
fn native_handles_share_state_only_when_cloned() {
    let runtime = Runtime::quickjs(Config::default()).unwrap();
    let output = run(
        &runtime,
        "const n: number = 42; console.log(n); artifact('n', 'text/plain', String(n))",
    );
    assert_eq!(output["output"], "42");
    let handle = runtime.clone();
    drop(runtime);
    let (output, key) = std::thread::spawn(move || {
        let id = output["execution_id"].as_str().unwrap();
        let page =
            block_on(handle.call_tool_async("get_execution_output", json!({"execution_id":id})))
                .unwrap();
        let stored = handle
            .call_tool("get_artifact", json!({"key":"n"}))
            .unwrap();
        (page, stored)
    })
    .join()
    .unwrap();
    let data: Value = serde_json::from_str(output["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(data["data"], "42");
    assert_eq!(key["content"][1]["text"], "42");

    let peer = Runtime::quickjs(Config::default()).unwrap();
    assert!(peer.call_tool("get_artifact", json!({"key":"n"})).is_err());
    assert_eq!(
        run(&peer, "console.log(typeof fs, typeof mcp, typeof fetch)")["output"],
        "undefined undefined undefined"
    );
}

struct Echo;

#[async_trait]
impl Backend for Echo {
    async fn list(&self) -> Result<Vec<ToolDefinition>, RuntimeError> {
        Ok(vec![ToolDefinition {
            name: "echo".into(),
            description: None,
            input_schema: json!({"type":"object"}),
        }])
    }

    async fn call(&self, name: &str, arguments: Value) -> Result<Value, RuntimeError> {
        assert_eq!(name, "echo");
        Ok(json!({"content":[], "structuredContent":arguments}))
    }
}

#[test]
fn custom_backend_receives_typed_arguments_through_both_interfaces() {
    let runtime = Runtime::new(Echo);
    assert_eq!(
        runtime.list_tools().unwrap(),
        block_on(runtime.list_tools_async()).unwrap()
    );
    let input = json!({"text":"hello"});
    let output = runtime.call_tool("echo", input.clone()).unwrap();
    assert_eq!(output["structuredContent"], input);
    assert_eq!(
        output,
        block_on(runtime.call_tool_async("echo", input)).unwrap()
    );
    assert!(runtime.call_tool("echo", json!([])).is_err());
}
