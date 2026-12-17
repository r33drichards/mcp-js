//! UniFFI entry point for hosts that do not link V8, including WASIX Codex.
uniffi::setup_scaffolding!();
mod runtime;
pub use runtime::{EmbeddedError, EmbeddedRuntime, QuickJsConfig};

#[derive(Clone, Debug, uniffi::Record)]
pub struct ToolDefinition {
    pub name: String,
    pub description: Option<String>,
    pub input_schema_json: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn call(runtime: &EmbeddedRuntime, name: &str, input: Value) -> Value {
        let text = runtime.call_tool(name.into(), input.to_string()).unwrap();
        let result: Value = serde_json::from_str(&text).unwrap();
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
    }

    #[test]
    fn handles_keep_separate_history_artifacts_and_scripts() {
        let runtime = EmbeddedRuntime::quickjs(QuickJsConfig {
            init_script: Some("globalThis.n = 21".into()),
            pre_run_script: Some("globalThis.answer = n * 2".into()),
            ..Default::default()
        })
        .unwrap();
        let peer = EmbeddedRuntime::quickjs(Default::default()).unwrap();
        let output = call(
            &runtime,
            "run_js",
            json!({"code":"const y: number = answer; console.log(y); artifact('a', 'text/plain', String(y))"}),
        );
        assert_eq!(output["output"], "42", "{output}");
        let id = output["execution_id"].as_str().unwrap();
        assert_eq!(
            call(&runtime, "list_executions", json!({}))["executions"][0]["execution_id"],
            id
        );
        assert_eq!(
            call(&runtime, "get_execution_output", json!({"execution_id":id}))["data"],
            "42"
        );
        assert_eq!(
            call(&runtime, "get_artifact", json!({"key":"a"}))["execution_id"],
            id
        );
        assert_eq!(
            call(&peer, "list_executions", json!({}))["executions"],
            json!([])
        );
        assert_eq!(
            call(&peer, "list_artifacts", json!({}))["artifacts"],
            json!([])
        );
        assert_eq!(
            call(
                &peer,
                "run_js",
                json!({"code":"console.log(typeof answer,typeof fs,typeof fetch,typeof mcp)"})
            )["output"],
            "undefined undefined undefined undefined"
        );
        let tools = futures::executor::block_on(runtime.list_tools_async()).unwrap();
        assert!(tools.iter().any(|tool| tool.name == "run_js"));
    }

    #[test]
    fn invalid_configuration_and_calls_fail_closed() {
        let servers = json!([{
            "name":"a", "transport":"http", "url":"https://example.org",
            "bearer_token":"test-secret"
        }]);
        let configured = |policy| {
            EmbeddedRuntime::quickjs(QuickJsConfig {
                servers: Some(servers.to_string()),
                policy,
                ..Default::default()
            })
        };
        assert!(matches!(
            configured(None),
            Err(EmbeddedError::Configuration { .. })
        ));
        assert!(matches!(
            configured(Some("invalid".into())),
            Err(EmbeddedError::Configuration { .. })
        ));
        let insecure = QuickJsConfig {
            servers: Some(servers.to_string().replace("https:", "http:")),
            policy: Some("package mcp.wasi\ndefault allow := false".into()),
            ..Default::default()
        };
        assert!(matches!(
            EmbeddedRuntime::quickjs(insecure),
            Err(EmbeddedError::Configuration { .. })
        ));
        let runtime = EmbeddedRuntime::quickjs(Default::default()).unwrap();
        let nested = futures::executor::block_on(async { runtime.list_tools() });
        assert!(matches!(nested, Err(EmbeddedError::Operation { .. })));
        for (name, args) in [("run_js", "!"), ("run_js", "[]"), ("missing", "{}")] {
            assert!(runtime.call_tool(name.into(), args.into()).is_err());
        }
    }
}
