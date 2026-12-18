//! Per-execution request/response channel for tools implemented by a foreign host.
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use rmcp::model::Tool;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::mcp_client::{self, ToolInfo};
use super::{RuntimeError, ToolDefinition};

/// Bind host capabilities after the scheduler assigns the real execution ID
/// and starts its deadline. Neither the host nor its context enters a heap.
pub(crate) trait BindExecution: Send + Sync {
    /// Process-isolated workers can run plain scripts without local grants.
    fn requires_local_host(&self) -> bool {
        true
    }

    fn bind(
        self: Arc<Self>,
        id: &str,
        timeout: std::time::Duration,
        stopped: CancellationToken,
    ) -> Result<Bindings, String>;
}

#[derive(Default)]
pub(crate) struct Bindings {
    pub tools: Option<Arc<dyn GuestTools>>,
    pub events: Option<Arc<dyn mcp_client::ExecutionEvents>>,
}

/// Exclusive guest tool source behind the native MCP pre/post hooks.
#[async_trait::async_trait]
pub trait GuestTools: Send + Sync {
    fn list(&self, server: &str) -> Result<String, String>;
    fn servers(&self) -> String;
    async fn call(
        &self,
        server: &str,
        name: &str,
        arguments: serde_json::Map<String, Value>,
    ) -> Result<Value, String>;
    fn stop_calls(&self);
}

const MAX_CALLS: u32 = 32;
const DEFAULT_MAX_PAYLOAD_BYTES: u32 = 256 * 1024;

#[derive(Debug, uniffi::Record)]
pub struct HostToolCall {
    pub id: u32,
    pub name: String,
    pub arguments_json: String,
}

type Response = oneshot::Sender<(String, bool)>;

#[derive(Debug, uniffi::Object)]
pub struct HostToolRun {
    server: String,
    names: HashSet<String>,
    catalog: String,
    max_payload_bytes: usize,
    calls: AtomicU32,
    started: AtomicBool,
    requests: mpsc::Sender<HostToolCall>,
    receiver: tokio::sync::Mutex<mpsc::Receiver<HostToolCall>>,
    pending: Mutex<HashMap<u32, Response>>,
    closed: CancellationToken,
    stopped: CancellationToken,
}

#[uniffi::export]
impl HostToolRun {
    #[uniffi::constructor]
    pub fn create(server: String, tools: Vec<ToolDefinition>) -> Result<Arc<Self>, RuntimeError> {
        Self::create_with_max_payload_bytes(server, tools, DEFAULT_MAX_PAYLOAD_BYTES)
    }

    /// Set the per-message UTF-8 limit for arguments and responses on this run.
    #[uniffi::constructor]
    pub fn create_with_max_payload_bytes(
        server: String,
        tools: Vec<ToolDefinition>,
        max_payload_bytes: u32,
    ) -> Result<Arc<Self>, RuntimeError> {
        if max_payload_bytes == 0 {
            return Err(RuntimeError::InvalidConfig {
                message: "Host tool max payload bytes must be positive".into(),
            });
        }
        Self::new(server, tools, max_payload_bytes as usize)
            .map_err(|message| RuntimeError::InvalidConfig { message })
    }

    pub async fn next_call(&self) -> Option<HostToolCall> {
        let mut receiver = self.receiver.lock().await;
        tokio::select! {
            biased;
            _ = self.stopped.cancelled() => None,
            request = receiver.recv() => request,
        }
    }

    pub fn respond(&self, id: u32, payload: String, is_error: bool) -> bool {
        let Some(sender) = self.pending.lock().unwrap().remove(&id) else {
            return false;
        };
        let response = if payload.len() > self.max_payload_bytes {
            ("Host tool result exceeds the size limit".into(), true)
        } else {
            (payload, is_error)
        };
        sender.send(response).is_ok()
    }

    pub fn close(&self) {
        self.closed.cancel();
        self.stop_calls();
    }
}

impl HostToolRun {
    fn new(
        server: String,
        tools: Vec<ToolDefinition>,
        max_payload_bytes: usize,
    ) -> Result<Arc<Self>, String> {
        let tools = parse_catalog(&server, tools)?;
        let names = tools.iter().map(|tool| tool.name.to_string()).collect();
        let catalog: Vec<_> = tools
            .iter()
            .map(|tool| ToolInfo::from_tool(&server, tool))
            .collect();
        let catalog = serde_json::to_string(&catalog).map_err(|error| error.to_string())?;
        let (requests, receiver) = mpsc::channel(MAX_CALLS as usize);
        Ok(Arc::new(Self {
            server,
            names,
            catalog,
            max_payload_bytes,
            calls: AtomicU32::new(0),
            started: AtomicBool::new(false),
            requests,
            receiver: receiver.into(),
            pending: Mutex::new(HashMap::new()),
            closed: CancellationToken::new(),
            stopped: CancellationToken::new(),
        }))
    }

    pub(super) fn start(&self) -> Result<(), RuntimeError> {
        if self.closed.is_cancelled() || self.started.swap(true, Ordering::Relaxed) {
            return Err(RuntimeError::Operation {
                message: "Host tool run can only be used once".into(),
            });
        }
        Ok(())
    }

    pub(super) fn stop_calls(&self) {
        self.stopped.cancel();
        self.pending.lock().unwrap().clear();
    }

    pub(super) async fn cancelled(&self) {
        self.closed.cancelled().await;
    }
}

impl BindExecution for HostToolRun {
    fn bind(
        self: Arc<Self>,
        _: &str,
        _: std::time::Duration,
        _: CancellationToken,
    ) -> Result<Bindings, String> {
        Ok(Bindings {
            tools: Some(self),
            events: None,
        })
    }
}

#[async_trait::async_trait]
impl GuestTools for HostToolRun {
    fn stop_calls(&self) {
        HostToolRun::stop_calls(self)
    }

    fn list(&self, server: &str) -> Result<String, String> {
        Ok(if server.is_empty() || server == self.server {
            self.catalog.clone()
        } else {
            "[]".into()
        })
    }

    fn servers(&self) -> String {
        json!([self.server]).to_string()
    }

    async fn call(
        &self,
        server: &str,
        name: &str,
        arguments: serde_json::Map<String, Value>,
    ) -> Result<Value, String> {
        if server != self.server || !self.names.contains(name) {
            return Err("Unknown host tool".into());
        }
        let arguments_json = Value::Object(arguments).to_string();
        if arguments_json.len() > self.max_payload_bytes {
            return Err("Host tool arguments exceed the size limit".into());
        }
        let id = self
            .calls
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                (count < MAX_CALLS).then_some(count + 1)
            })
            .map_err(|_| "Host tool call limit exceeded")?;
        let (sender, receiver) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, sender);
        let _pending = PendingCall(self, id);
        self.requests
            .try_send(HostToolCall {
                id,
                name: name.to_owned(),
                arguments_json,
            })
            .map_err(|_| "Host tool request queue unavailable")?;
        let (payload, is_error) = tokio::select! {
            _ = self.stopped.cancelled() => return Err("Host tool run closed".into()),
            result = receiver => result.map_err(|_| "Host tool response dropped")?,
        };
        Ok(json!({"content": [{"type": "text", "text": payload}], "isError": is_error}))
    }
}

fn parse_catalog(server: &str, tools: Vec<ToolDefinition>) -> Result<Vec<Tool>, String> {
    if server.is_empty() || server.contains("__") {
        return Err("Host tool server must be nonempty and cannot contain '__'".into());
    }
    let mut names = HashSet::new();
    tools
        .into_iter()
        .map(|tool| {
            if tool.name.is_empty() || !names.insert(tool.name.clone()) {
                return Err("Host tool names must be nonempty and unique".into());
            }
            let schema =
                serde_json::from_str::<serde_json::Map<String, Value>>(&tool.input_schema_json)
                    .map_err(|error| format!("Invalid object schema for {}: {error}", tool.name))?;
            Ok(Tool::new(
                tool.name,
                tool.description.unwrap_or_default(),
                schema,
            ))
        })
        .collect()
}

#[uniffi::export]
pub fn host_tool_stubs(
    server: String,
    tools: Vec<ToolDefinition>,
    prefix: Option<String>,
) -> Result<Vec<ToolDefinition>, RuntimeError> {
    let prefix = prefix.as_deref().unwrap_or(mcp_client::DEFAULT_STUB_PREFIX);
    let tools =
        parse_catalog(&server, tools).map_err(|message| RuntimeError::InvalidConfig { message })?;
    Ok(tools
        .iter()
        .map(|tool| {
            let stub = mcp_client::make_stub_tool(prefix, &server, tool);
            ToolDefinition {
                name: stub.name.into_owned(),
                description: stub.description.map(|description| description.into_owned()),
                input_schema_json: Value::Object(stub.input_schema.as_ref().clone()).to_string(),
            }
        })
        .collect())
}

#[uniffi::export]
pub fn host_tool_stub_instructions(
    server: String,
    tool: String,
    arguments_json: String,
) -> Result<String, RuntimeError> {
    let arguments =
        serde_json::from_str(&arguments_json).map_err(|error| RuntimeError::ToolCall {
            message: error.to_string(),
        })?;
    Ok(mcp_client::stub_call_instructions(
        &server,
        &tool,
        Some(&arguments),
    ))
}

struct PendingCall<'a>(&'a HostToolRun, u32);

impl Drop for PendingCall<'_> {
    fn drop(&mut self) {
        self.0.pending.lock().unwrap().remove(&self.1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn echo() -> Vec<ToolDefinition> {
        vec![ToolDefinition {
            name: "echo".into(),
            description: None,
            input_schema_json: r#"{"type":"object"}"#.into(),
        }]
    }

    #[test]
    fn default_and_explicit_limits_are_per_channel() {
        let default = HostToolRun::create("host".into(), echo()).unwrap();
        let custom = HostToolRun::create_with_max_payload_bytes("host".into(), echo(), 11).unwrap();
        assert_eq!(default.max_payload_bytes, 256 * 1024);
        assert_eq!(custom.max_payload_bytes, 11);
        assert!(matches!(
            HostToolRun::create_with_max_payload_bytes("host".into(), echo(), 0),
            Err(RuntimeError::InvalidConfig { .. })
        ));
    }

    #[tokio::test]
    async fn configurable_payload_limit_counts_utf8_and_includes_boundary() {
        // {"x":"é"} is 10 UTF-8 bytes, while {"x":"éé"} is 12.
        let channel =
            HostToolRun::create_with_max_payload_bytes("host".into(), echo(), 10).unwrap();
        let too_large = serde_json::from_str(r#"{"x":"éé"}"#).unwrap();
        assert_eq!(
            channel.call("host", "echo", too_large).await.unwrap_err(),
            "Host tool arguments exceed the size limit"
        );

        for (payload, expected_body, expected_error) in [
            ("ééééé", "ééééé", false),
            ("éééééx", "Host tool result exceeds the size limit", true),
        ] {
            let boundary = serde_json::from_str(r#"{"x":"é"}"#).unwrap();
            let (reply, ()) = tokio::join!(channel.call("host", "echo", boundary), async {
                let request = channel.next_call().await.unwrap();
                assert_eq!(request.arguments_json.len(), 10);
                assert!(channel.respond(request.id, payload.into(), false));
            });
            let reply = reply.unwrap();
            assert_eq!(reply["content"][0]["text"], expected_body);
            assert_eq!(reply["isError"], expected_error);
        }
    }
}
