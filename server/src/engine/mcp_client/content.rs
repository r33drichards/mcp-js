//! The guest content and interactive tool bridge. None of this state is stored in the JS heap.
use super::{McpConfig, McpToolProvider};
use crate::engine::hooks::io::mcp_proxy_feature;
use crate::engine::native_io::{MAX_NETWORK_BODY_BYTES, NativeIoBudget};
use crate::mcp_proxy::{self, Caller, GuestCallbacks, GuestEvent, GuestOptions};
use deno_core::{OpState, op2};
use deno_error::JsErrorBox;
use serde_json::Value;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

const MAX_CALLS: usize = 32;
const MAX_IN_FLIGHT: usize = 4;

pub(in crate::engine) struct Grant {
    caller: Caller,
    stopped: CancellationToken,
    usage: Mutex<Usage>,
}

struct Usage {
    remaining_bytes: usize,
    calls: usize,
    pending: HashMap<u32, CancellationToken>,
    events: HashMap<u32, Events>,
}

struct Events {
    receiver: mpsc::Receiver<GuestEvent>,
    reply: Option<oneshot::Sender<Value>>,
    cancel: CancellationToken,
}

impl Grant {
    pub(in crate::engine) fn new(
        caller: Caller,
        stopped: CancellationToken,
        heap_bytes: usize,
    ) -> Self {
        Self {
            caller,
            stopped,
            usage: Mutex::new(Usage {
                remaining_bytes: heap_bytes.min(MAX_NETWORK_BODY_BYTES),
                calls: 0,
                pending: HashMap::new(),
                events: HashMap::new(),
            }),
        }
    }

    fn begin(&self, id: u32, bytes: usize) -> Result<Call<'_>, JsErrorBox> {
        let mut usage = self.usage.lock().unwrap();
        if self.stopped.is_cancelled() {
            return Err(JsErrorBox::generic("cancelled"));
        }
        if usage.pending.contains_key(&id) {
            return Err(JsErrorBox::generic("invalid_input"));
        }
        if usage.calls >= MAX_CALLS
            || usage.pending.len() >= MAX_IN_FLIGHT
            || usage.remaining_bytes <= bytes
        {
            return Err(JsErrorBox::generic("limit"));
        }
        usage.remaining_bytes -= bytes;
        usage.calls += 1;
        let cancel = self.stopped.child_token();
        usage.pending.insert(id, cancel.clone());
        Ok(Call {
            grant: self,
            id,
            cancel,
        })
    }

    fn charge(&self, bytes: usize) -> Result<(), JsErrorBox> {
        let mut usage = self.usage.lock().unwrap();
        let Some(remaining) = usage.remaining_bytes.checked_sub(bytes) else {
            usage.remaining_bytes = 0;
            return Err(JsErrorBox::generic("limit"));
        };
        usage.remaining_bytes = remaining;
        Ok(())
    }

    fn cancel(&self, id: u32) {
        if let Some(token) = self.usage.lock().unwrap().pending.get(&id) {
            token.cancel();
        }
    }
}

struct Call<'a> {
    grant: &'a Grant,
    id: u32,
    cancel: CancellationToken,
}

impl Call<'_> {
    fn finish(&self, result: Value) -> Result<String, JsErrorBox> {
        if self.cancel.is_cancelled() {
            return Err(JsErrorBox::generic("cancelled"));
        }
        let json = result.to_string();
        self.grant.charge(json.len())?;
        Ok(json)
    }
}

impl Drop for Call<'_> {
    fn drop(&mut self) {
        // Also wakes the manager's request when V8 disposes an outstanding op.
        self.cancel.cancel();
        let mut usage = self.grant.usage.lock().unwrap();
        usage.pending.remove(&self.id);
        usage.events.remove(&self.id);
    }
}

// Keep the list closed even if the native router gains more methods. Reject
// raw ops carrying protocol metadata, task settings or continuation state.
fn validate(method: &str, params: &Value) -> bool {
    let Some(fields) = params.as_object() else {
        return false;
    };
    let only = |keys: &[&str]| fields.keys().all(|k| keys.contains(&k.as_str()));
    let required = |key: &str| params[key].as_str().is_some_and(|s| !s.is_empty());
    match method {
        "resources/list" | "resources/templates/list" | "skills/list" | "prompts/list" => {
            only(&["cursor"]) && fields.get("cursor").is_none_or(Value::is_string)
        }
        "resources/read" | "skills/get" => only(&["uri"]) && required("uri"),
        "tools/call" => {
            only(&["name", "arguments"])
                && required("name")
                && fields.get("arguments").is_some_and(Value::is_object)
        }
        "prompts/get" => {
            only(&["name", "arguments"])
                && required("name")
                && fields.get("arguments").is_none_or(|v| {
                    v.as_object()
                        .is_some_and(|args| args.values().all(Value::is_string))
                })
        }
        "completion/complete" => {
            only(&["ref", "argument", "context"])
                && serde_json::from_value::<rmcp::model::CompleteRequestParams>(params.clone())
                    .is_ok()
        }
        _ => false,
    }
}

fn guest_error(error: rmcp::ErrorData) -> JsErrorBox {
    // Never include a peer's error payload, an authorization decision's
    // internals, or details of the transport in a guest-visible exception.
    JsErrorBox::generic(match error.code.0 {
        -32001 => "denied",
        -32601 => "unsupported",
        -32602 if error == GuestCallbacks::invalid_answer() => "invalid_input",
        -32602 | -32002 => "not_found",
        -32800 => "cancelled",
        _ => "transport",
    })
}

#[op2(fast)]
pub(super) fn op_mcp_proxy_cancel(state: &mut OpState, id: u32) {
    if let Some(grant) = state
        .try_borrow::<McpConfig>()
        .and_then(|c| c.content.as_ref())
    {
        grant.cancel(id);
    }
}

// Each callback must answer before the next can be exposed. The receiver
// leaves OpState while waiting, so a second poll cannot steal its event.
#[op2]
#[string]
pub(super) async fn op_mcp_proxy_event(
    state: Rc<RefCell<OpState>>,
    id: u32,
    #[string] response: String,
) -> Result<String, JsErrorBox> {
    let grant = state
        .borrow()
        .try_borrow::<McpConfig>()
        .and_then(|config| config.content.clone())
        .ok_or_else(|| JsErrorBox::generic("denied"))?;
    let Some(mut events) = grant.usage.lock().unwrap().events.remove(&id) else {
        return Ok(String::new());
    };
    if events.cancel.is_cancelled() {
        return Ok(String::new());
    }
    if let Some(reply) = events.reply.take() {
        if response.len() > mcp_proxy::MAX_REQUEST_BYTES {
            return Err(JsErrorBox::generic("limit"));
        }
        grant.charge(response.len())?;
        let value =
            serde_json::from_str(&response).map_err(|_| JsErrorBox::generic("invalid_input"))?;
        if reply.send(value).is_err() {
            return Ok(String::new());
        }
    }
    let event = tokio::select! {
        biased;
        _ = events.cancel.cancelled() => None,
        event = events.receiver.recv() => event,
    };
    let Some(event) = event else {
        return Ok(String::new());
    };
    let json = event.value.to_string();
    grant.charge(json.len())?;
    events.reply = Some(event.reply);
    grant.usage.lock().unwrap().events.insert(id, events);
    Ok(json)
}

#[op2]
#[string]
pub(super) async fn op_mcp_proxy(
    state: Rc<RefCell<OpState>>,
    id: u32,
    #[string] server: String,
    #[string] method: String,
    #[string] params_json: String,
    #[string] options_json: Option<String>,
) -> Result<String, JsErrorBox> {
    let size = server.len()
        + method.len()
        + params_json.len()
        + options_json.as_deref().map_or(0, str::len);
    if size > mcp_proxy::MAX_REQUEST_BYTES {
        return Err(JsErrorBox::generic("limit"));
    }
    let options: GuestOptions = options_json
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|_| JsErrorBox::generic("invalid_input"))?
        .unwrap_or_default();
    let interactive = options.progress || options.form || options.url;
    if interactive
        && !matches!(
            method.as_str(),
            "resources/read" | "prompts/get" | "tools/call"
        )
    {
        return Err(JsErrorBox::generic("invalid_input"));
    }
    let (manager, grant, budget, hooks) = {
        let state = state.borrow();
        let Some(McpConfig {
            provider: McpToolProvider::Upstream(manager),
            content: Some(grant),
            hooks,
        }) = state.try_borrow::<McpConfig>()
        else {
            return Err(JsErrorBox::generic("denied"));
        };
        let proxy = manager.proxy();
        let allowed = if method == "tools/call" {
            interactive && hooks.is_some()
        } else {
            mcp_proxy_feature(&method).is_some_and(|f| proxy.enabled(&server, f))
        };
        if !allowed
            || !proxy.enabled(&server, "javascript")
            || (options.progress && !proxy.enabled(&server, "progress"))
            || ((options.form || options.url) && !proxy.enabled(&server, "elicitation"))
        {
            return Err(JsErrorBox::generic("denied"));
        }
        let budget = state
            .try_borrow::<NativeIoBudget>()
            .cloned()
            .unwrap_or_else(NativeIoBudget::fallback);
        (manager.clone(), Arc::clone(grant), budget, hooks.clone())
    };
    let params =
        serde_json::from_str(&params_json).map_err(|_| JsErrorBox::generic("invalid_input"))?;
    if !validate(&method, &params) {
        return Err(JsErrorBox::generic("invalid_input"));
    }
    let call = grant.begin(id, size)?;
    let callbacks = interactive.then(|| {
        let (callbacks, receiver) = GuestCallbacks::new(options, hooks);
        grant.usage.lock().unwrap().events.insert(
            id,
            Events {
                receiver,
                reply: None,
                cancel: call.cancel.clone(),
            },
        );
        callbacks
    });
    let _permit = tokio::select! {
        biased;
        _ = call.cancel.cancelled() => return Err(JsErrorBox::generic("cancelled")),
        permit = budget.reserve_mcp_response() => permit.map_err(|_| JsErrorBox::generic("limit"))?,
    };
    let caller = grant.caller.clone();
    let cancel = call.cancel.clone();
    let response = manager
        .runtime()
        .spawn(async move {
            mcp_proxy::javascript(
                &manager,
                &caller,
                &server,
                &method,
                params,
                cancel,
                callbacks.as_ref(),
            )
            .await
        })
        .await
        .map_err(|_| JsErrorBox::generic("transport"))?
        .map_err(guest_error)?;
    call.finish(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bootstrap::ProxyConfig;
    use crate::engine::{self, ExecutionConfig, mcp_client::McpClientManager};
    use crate::service_io::ServiceIo;
    use serde_json::json;

    const HEAP_BYTES: usize = 16 * 1024 * 1024;

    fn caller() -> Caller {
        serde_json::from_value(json!({"transport":"stdio","execution_id":"one"})).unwrap()
    }

    fn manager() -> McpClientManager {
        let mut manager = McpClientManager::from_tools_for_test(HashMap::new());
        manager.proxy = ProxyConfig::for_tests(&["east", "west"], ServiceIo::for_tests());
        manager
    }

    #[test]
    fn rejects_raw_methods_metadata_and_invalid_arguments() {
        for (method, params) in [
            ("tools/call", json!({"name":"echo"})),
            ("resources/read", json!({"uri":"x:y","_meta":{}})),
            ("resources/read", json!({"uri":"x:y","requestState":"one"})),
            ("resources/list", json!({"cursor":false})),
            ("skills/get", json!({})),
            ("prompts/get", json!({"name":"a","arguments":["hi"]})),
            ("completion/complete", json!({"argument":{"value":"hi"}})),
        ] {
            assert!(!validate(method, &params), "{method}");
        }
        assert!(validate("resources/list", &json!({"cursor":""})));
        assert!(validate(
            "completion/complete",
            &json!({
                "ref":{"type":"ref/prompt","name":"review"},
                "argument":{"name":"kind","value":"a"},
                "context":{"arguments":{"language":"fr"}}
            })
        ));
    }

    #[test]
    fn individual_cancellation_teardown_and_limits_are_execution_local() {
        let shutdown = CancellationToken::new();
        let grant = Grant::new(caller(), shutdown.clone(), 100);
        let a = grant.begin(1, 10).unwrap();
        let b = grant.begin(2, 10).unwrap();
        assert!(grant.begin(1, 10).is_err());
        let c = grant.begin(3, 10).unwrap();
        let d = grant.begin(4, 10).unwrap();
        assert!(grant.begin(5, 10).is_err());
        grant.cancel(1);
        assert!(a.cancel.is_cancelled());
        assert!(a.finish(json!("late")).is_err());
        assert!(!b.cancel.is_cancelled());
        assert!(b.finish(json!("x".repeat(60))).is_err());
        let token = c.cancel.clone();
        drop(c);
        assert!(token.is_cancelled());
        assert!(grant.begin(5, 1).is_err());
        shutdown.cancel();
        assert!(d.cancel.is_cancelled());
        assert!(grant.begin(6, 1).is_err());
        drop((a, b, d));
        assert!(grant.usage.lock().unwrap().pending.is_empty());
        let fresh = Grant::new(caller(), CancellationToken::new(), 100);
        for _ in 0..MAX_CALLS {
            drop(fresh.begin(0, 1).unwrap());
        }
        assert!(fresh.begin(0, 1).is_err());
    }

    #[test]
    fn a_saved_guest_method_cannot_retain_authority() {
        engine::initialize_v8();
        let upstream = McpToolProvider::Upstream(manager());
        assert!(McpConfig::for_provider(upstream.clone(), None).is_none());
        let grant = Grant::new(caller(), CancellationToken::new(), HEAP_BYTES);
        let config = McpConfig::for_execution(upstream, None, Some(grant)).unwrap();
        let (result, _) = engine::execute_stateful(
            r#"
            if (typeof mcp.readResource !== 'function' || typeof mcp.listPrompts !== 'function' ||
                'callTool' in mcp || 'listTools' in mcp || 'servers' in mcp) throw Error('wrong grants');
            globalThis.savedRead = mcp.readResource;
            const ops = Deno.core.ops;
            for (const invoke of [
                () => ops.op_mcp_call_tool("east", "echo", "{}"),
                () => ops.op_mcp_list_servers(),
                () => ops.op_mcp_list_tools("east"),
                () => ops.op_mcp_proxy(7, "east", "tools/call", "{}"),
                () => ops.op_mcp_proxy(8, "west", "prompts/list", "{}"),
            ]) {
                try { await invoke(); } catch { continue; }
                throw Error('unexpected raw op success');
            }
        "#,
            None,
            ExecutionConfig::new(HEAP_BYTES).maybe_mcp_config(Some(&config)),
        );
        let (_, wrapped, _) = result.unwrap();
        let (restored, _) = engine::execute_stateful(
            r#"
            if (typeof mcp !== 'undefined') throw Error('stale grant');
            let denied = false;
            try { await savedRead("east", "docs://readme"); }
            catch (e) {
                denied = e.name === 'McpProxyError' && e.code === 'denied' &&
                    e.server === "east" && e.method === "resources/read";
            }
            if (!denied) throw Error('saved method retained authority');
        "#,
            Some(engine::unwrap_snapshot(&wrapped).unwrap()),
            ExecutionConfig::new(HEAP_BYTES),
        );
        restored.unwrap();
    }

    #[tokio::test]
    async fn host_provider_is_exclusive_even_with_same_name_connected_tool() {
        use engine::host_tools::HostToolRun;
        use engine::{
            Engine, ToolCallRequest, ToolDefinition, execution::ExecutionRegistry, opa::PolicyChain,
        };
        use rmcp::model::Tool;
        engine::initialize_v8();
        let host = HostToolRun::create(
            "east".into(),
            vec![ToolDefinition {
                name: "echo".into(),
                description: Some("host".into()),
                input_schema_json: "{}".into(),
            }],
        )
        .unwrap();
        let mut connected = McpClientManager::from_tools_for_test(HashMap::from([(
            "east".to_string(),
            vec![
                Tool::new("echo", "upstream", Arc::default()),
                Tool::new("other", "upstream", Arc::default()),
            ],
        )]));
        connected.proxy = manager().proxy;
        let runtime = Engine::new_stateless(HEAP_BYTES, 5, 1)
            .with_execution_registry(Arc::new(ExecutionRegistry::in_memory().unwrap()))
            .with_mcp_client_manager(connected)
            .with_mcp_tools_policy_chain(Arc::new(PolicyChain::allow_all()));
        let request = ToolCallRequest {
            name: "run_js".into(),
            arguments_json: json!({"code": r#"
                const tools = mcp.listTools("east");
                if (tools.length !== 1 || tools[0].description !== "host" || mcp.readResource)
                    throw Error("wrong provider");
                const reply = await mcp.callTool("east", "echo");
                if (reply.content[0].text !== "hello") throw Error("wrong result");
                let missed = false;
                try { await mcp.callTool("east", "other"); }
                catch (e) { missed = e.message.includes("Unknown host tool"); }
                if (!missed) throw Error("unexpected fallback");
            "#})
            .to_string(),
            session_id: None,
            mcp_headers: None,
            host_tools: Some(host.clone()),
        };
        let (result, ()) = tokio::join!(
            mcp_proxy::JS_CALLER.scope(caller(), runtime.invoke_tool_response(request)),
            async {
                let call = host.next_call().await.unwrap();
                assert_eq!(call.name, "echo");
                assert!(host.respond(call.id, "hello".into(), false));
            },
        );
        let result = result.unwrap().json;
        assert_eq!(result["status"], "completed", "{result}");
    }
}
