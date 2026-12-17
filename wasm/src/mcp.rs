//! A stateless subset of the native MCP service, shared by stdio and WCGI.
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ContentBlock, CustomNotification, CustomRequest,
    DiscoverResult, ErrorCode, ErrorData, Implementation, InitializeResult, JsonRpcMessage,
    ProtocolVersion, ServerCapabilities,
};
use serde_json::{Value, json};

use crate::{engine, policy};

const INSTRUCTIONS: &str = concat!(
    "Run inline JavaScript or TypeScript in a fresh QuickJS context. ",
    "Use console.log for output. Supports top-level await and timers. ",
    "Use artifact(key, mime, data) to return a string or bytes with the result. ",
    "Supports Web APIs and bundled ESM including node:buffer and node:util. ",
    "If enabled, use fs or node:fs/promises under /data. ",
    "Host policy applies. No subprocesses."
);

fn instructions() -> String {
    let mut text = INSTRUCTIONS.to_owned();
    if cfg!(feature = "wasix") && std::env::var_os("MCP_JS_FETCH").is_some() {
        text.push_str(" fetch() is available for configured origins.");
    }
    if cfg!(feature = "wasix") && std::env::var_os("MCP_JS_IMPORTS").is_some() {
        text.push_str(" Remote imports are available for configured origins.");
    }
    text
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
        "tools/list" => Ok(json!({
            "tools": [{
                "name": "run_js",
                "description": instructions(),
                "inputSchema": engine::input_schema()
            }]
        })),
        "tools/call" => {
            let call: CallToolRequestParams =
                serde_json::from_value(params).map_err(invalid_params)?;
            if call.name != "run_js" {
                return Err(ErrorData::invalid_params("Unknown tool", None));
            }
            let args = Value::Object(call.arguments.unwrap_or_default());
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
