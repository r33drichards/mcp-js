//! A stateless subset of the native MCP service, shared by stdio and WCGI.
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ContentBlock, CustomNotification, CustomRequest,
    DiscoverResult, ErrorCode, ErrorData, Implementation, InitializeResult, JsonRpcMessage,
    ProtocolVersion, ServerCapabilities,
};
use serde_json::{Value, json};

use crate::{
    engine,
    host::{Host, Profile},
    policy,
};

const INSTRUCTIONS: &str = concat!(
    "Run inline JavaScript or TypeScript in a fresh QuickJS context. ",
    "Use console.log for output. Supports top-level await and timers. ",
    "Use artifact(key, mime, data) to return a string or bytes with the result. ",
    "Supports Web APIs and bundled ESM including node:buffer and node:util. ",
    "If enabled, use fs or node:fs/promises under /data. ",
    "Host policy applies. No subprocesses."
);

fn instructions() -> String {
    let mut text = format!("{INSTRUCTIONS}{}", Host::instructions());
    for provider in providers() {
        text.push_str(provider.guest_usage());
    }
    text
}

/// Each provider owns a disjoint namespace. Route calls without probing
/// downstream catalogs when running a local tool.
pub trait ToolProvider {
    fn guest_usage(&self) -> &'static str {
        ""
    }
    fn install(&self, _ctx: &rquickjs::Ctx<'_>, _host: &Host) -> rquickjs::Result<()> {
        Ok(())
    }

    fn accepts(&self, name: &str) -> bool;
    fn list(&self, claims: &Value) -> Result<Vec<Value>, ErrorData>;
    fn call(&self, name: &str, args: Value, claims: &Value) -> Result<Value, ErrorData>;
}

pub fn providers() -> impl Iterator<Item = &'static dyn ToolProvider> {
    std::iter::once(&RunJs as &dyn ToolProvider).chain(Host::forwarding())
}

struct RunJs;

impl ToolProvider for RunJs {
    fn accepts(&self, name: &str) -> bool {
        name == "run_js"
    }

    fn list(&self, _: &Value) -> Result<Vec<Value>, ErrorData> {
        Ok(vec![json!({
            "name": "run_js",
            "description": instructions(),
            "inputSchema": engine::input_schema()
        })])
    }

    fn call(&self, _: &str, args: Value, claims: &Value) -> Result<Value, ErrorData> {
        let input = serde_json::from_value(args).map_err(invalid_params)?;
        let run = engine::run_js(input, claims).map_err(|error| match error {
            policy::Error::Config => ErrorData::internal_error(error.message(), None),
            policy::Error::Denied => ErrorData::new(ErrorCode(-32003), error.message(), None),
        })?;
        let mut payload = json!(run.result);
        if !run.artifacts.is_empty() {
            payload["artifacts"] = json!(run.artifacts.metadata());
        }
        let mut content = vec![ContentBlock::json(payload)?];
        content.extend(run.artifacts.content());
        Ok(json!(CallToolResult::success(content)))
    }
}

type Message = JsonRpcMessage<CustomRequest, Value, CustomNotification>;

pub fn invalid_request(message: &'static str) -> Value {
    json!({"jsonrpc":"2.0", "id":null, "error":ErrorData::invalid_request(message, None)})
}

pub fn handle(input: &[u8], claims: &Value) -> Option<Value> {
    let message = match serde_json::from_slice::<Message>(input) {
        Ok(Message::Request(message)) => message,
        Ok(_) => return None, // No response or execution for notifications.
        Err(e) if e.is_data() => return Some(invalid_request("Invalid MCP message")),
        Err(_) => {
            let error = ErrorData::parse_error("Invalid JSON", None);
            return Some(json!({"jsonrpc":"2.0", "id":null, "error":error}));
        }
    };
    Some(match dispatch(message.request, claims) {
        Ok(result) => json!(Message::response(result, message.id)),
        Err(error) => json!(Message::error(error, Some(message.id))),
    })
}

fn dispatch(request: CustomRequest, claims: &Value) -> Result<Value, ErrorData> {
    let supported = ProtocolVersion::known_up_to(&ProtocolVersion::LATEST_WITH_INITIALIZE);
    let mut capabilities = ServerCapabilities::default();
    capabilities.tools = Some(Default::default());
    let info = || {
        InitializeResult::new(capabilities)
            .with_server_info(Implementation::new(
                "mcp-js-wasi",
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(instructions())
    };
    let params = request.params.unwrap_or(Value::Null);
    match request.method.as_str() {
        "initialize" => {
            let version = supported
                .iter()
                .find(|v| params["protocolVersion"] == v.as_str())
                .cloned()
                .unwrap_or(ProtocolVersion::LATEST_WITH_INITIALIZE);
            Ok(json!(info().with_protocol_version(version)))
        }
        "server/discover" => Ok(json!(DiscoverResult::from_server_info(
            supported.to_vec(),
            info()
        ))),
        "ping" => Ok(json!({})),
        "tools/list" => {
            let mut tools = Vec::new();
            for provider in providers() {
                tools.extend(provider.list(claims)?);
            }
            Ok(json!({"tools": tools}))
        }
        "tools/call" => {
            let call: CallToolRequestParams =
                serde_json::from_value(params).map_err(invalid_params)?;
            if call.request_state.is_some() || call.input_responses.is_some() {
                return Err(ErrorData::invalid_params(
                    "Interactive tool continuations unsupported",
                    None,
                ));
            }
            let provider = providers()
                .find(|provider| provider.accepts(&call.name))
                .ok_or_else(|| ErrorData::invalid_params("Unknown tool", None))?;
            provider.call(
                &call.name,
                Value::Object(call.arguments.unwrap_or_default()),
                claims,
            )
        }
        _ => Err(ErrorData::new(
            ErrorCode::METHOD_NOT_FOUND,
            "Method not found",
            None,
        )),
    }
}

fn invalid_params(error: serde_json::Error) -> ErrorData {
    ErrorData::invalid_params(error.to_string(), None)
}
