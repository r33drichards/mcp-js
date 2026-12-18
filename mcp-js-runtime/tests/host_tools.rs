//! Exercise the embedding API without a model, MCP endpoint or credentials.
#![cfg(feature = "network")]

use mcp_js_runtime::{Config, QuickJs, Runtime, ToolHost};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Instant,
};

const GUEST: &str = r#"
package mcp.wasi
default allow := false
allow if { input.capability == "run_js" }
allow if { input.capability == "mcp_tools"; input.operation in {"list_servers","list_tools"} }
allow if {
    input.capability == "mcp_tools"
    input.operation == "mcp_call_tool"
    input.server == "host"
    input.tool == "echo"
    input.arguments.text != "private"
}
"#;

const PROXY: &str = r#"
allow if {
    input.capability == "mcp_proxy"
    input.caller.transport == "embedded"
    input.server == "host"
    input.method in {"tools/list","tools/call"}
}
"#;

#[derive(Default)]
struct Host {
    catalogs: AtomicUsize,
    calls: Mutex<Vec<String>>,
}

impl ToolHost for Host {
    fn list_tools(&self, deadline: Instant) -> Result<Vec<Value>, String> {
        assert!(deadline > Instant::now());
        self.catalogs.fetch_add(1, Ordering::Relaxed);
        Ok(vec![json!({
            "name": "echo",
            "inputSchema": {
                "type": "object",
                "properties": {"text": {"type": "string"}},
                "required": ["text"]
            }
        })])
    }

    fn call_tool(&self, name: &str, arguments: Value, deadline: Instant) -> Result<Value, String> {
        assert!(deadline > Instant::now());
        assert_eq!(name, "echo");
        let text = arguments["text"].as_str().unwrap();
        self.calls.lock().unwrap().push(text.into());
        match text {
            "error" => Err("private host diagnostic".into()),
            _ => Ok(json!({
                "content": [{"type":"text", "text":text}],
                "_meta":{"secret":"private host metadata"}
            })),
        }
    }
}

fn config(extra: &str) -> Config {
    Config {
        policy: Some(format!("{GUEST}{extra}")),
        ..Default::default()
    }
}

#[test]
fn managed_credentials_require_https_or_loopback() {
    let accepts = |url: &str, auth: &Value| {
        let mut server = json!({"name":"east","transport":"http","url":url});
        server
            .as_object_mut()
            .unwrap()
            .extend(auth.as_object().unwrap().clone());
        QuickJs::new(Config {
            servers: Some(json!([server]).to_string()),
            ..config("")
        })
        .is_ok()
    };
    let oauth = json!({"oauth":{
        "issuer":"https://issuer.example", "client_id":"client", "client_secret":"test"
    }});
    for auth in [oauth, json!({"bearer_token":"test"})] {
        assert!(!accepts("http://east.example/mcp", &auth));
        assert!(accepts("https://east.example/mcp", &auth));
        assert!(accepts("http://127.0.0.1/mcp", &auth));
    }
    assert!(accepts("http://east.example/mcp", &json!({})));
}

#[test]
fn scripts_and_forwarding_reuse_the_same_dispatcher() {
    let host = Arc::new(Host::default());
    let runtime = Runtime::with_tools(config(PROXY), host.clone()).unwrap();
    assert_eq!(host.catalogs.load(Ordering::Relaxed), 0);
    let tools = runtime.list_tools().unwrap();
    assert!(tools.iter().any(|tool| tool.name == "host__echo"));
    let direct = runtime
        .call_tool("host__echo", json!({"text":"direct"}))
        .unwrap();
    assert_eq!(direct["content"][0]["text"], "direct");
    assert!(direct.get("_meta").is_none());
    let script = runtime
        .call_tool(
            "run_js",
            json!({"code":r#"
        const [server] = mcp.servers;
        const [tool] = mcp.listTools(server);
        const reply = await mcp.callTool(server, tool.name, {text: "guest"});
        console.log(reply.content[0].text, typeof fetch, typeof fs);
    "#}),
        )
        .unwrap();
    let output: Value =
        serde_json::from_str(script["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(output["output"], "guest undefined undefined", "{output}");
    assert_eq!(host.catalogs.load(Ordering::Relaxed), 3);
    assert_eq!(*host.calls.lock().unwrap(), ["direct", "guest"]);
}

#[test]
fn policy_and_schema_block_calls_and_host_errors_are_private() {
    let host = Arc::new(Host::default());
    assert!(QuickJs::with_tools(Config::default(), host.clone()).is_err());
    assert!(
        QuickJs::with_tools(
            Config {
                servers: Some("[]".into()),
                ..config(PROXY)
            },
            host.clone()
        )
        .is_err()
    );
    let guest_only = QuickJs::with_tools(config(""), host.clone()).unwrap();
    assert!(
        guest_only
            .call_tool("host__echo", json!({"text":"disabled"}))
            .is_err()
    );
    let engine = QuickJs::with_tools(config(PROXY), host.clone()).unwrap();
    assert!(
        engine
            .call_tool("host__echo", json!({"text":"private"}))
            .is_err()
    );
    assert_eq!(host.catalogs.load(Ordering::Relaxed), 0);
    assert!(engine.call_tool("host__echo", json!({"text":42})).is_err());
    assert!(host.calls.lock().unwrap().is_empty());
    let error = engine
        .call_tool("host__echo", json!({"text":"error"}))
        .unwrap_err();
    assert!(!error.contains("private"));
    assert_eq!(*host.calls.lock().unwrap(), ["error"]);
}

#[test]
fn a_script_cannot_renew_the_host_call_budget() {
    let host = Arc::new(Host::default());
    let engine = QuickJs::with_tools(config(""), host.clone()).unwrap();
    let result = engine
        .call_tool(
            "run_js",
            json!({"code":r#"
        for (let i = 0; i < 17; ++i) {
            await mcp.callTool("host", "echo", {text: String(i)});
        }
    "#}),
        )
        .unwrap();
    assert!(
        result.to_string().contains("request limit exceeded"),
        "{result}"
    );
    assert_eq!(host.catalogs.load(Ordering::Relaxed), 1);
    assert_eq!(host.calls.lock().unwrap().len(), 15);
}
