use super::*;
use rmcp::model::{
    CallToolRequestParams, CustomNotification, CustomRequest, DiscoverResult, Implementation,
    InitializeResult, JsonRpcMessage, ProtocolVersion, ServerCapabilities,
};

type Message = JsonRpcMessage<CustomRequest, Value, CustomNotification>;

pub fn invalid_request(message: &'static str) -> Value {
    json!({"jsonrpc":"2.0", "id":null, "error":ErrorData::invalid_request(message, None)})
}

pub fn handle(input: &[u8], service: &Executions) -> Option<Value> {
    let message = match serde_json::from_slice::<Message>(input) {
        Ok(Message::Request(message)) => message,
        Ok(_) => return None, // No response or execution for notifications.
        Err(e) if e.is_data() => return Some(invalid_request("Invalid MCP message")),
        Err(_) => {
            let error = ErrorData::parse_error("Invalid JSON", None);
            return Some(json!({"jsonrpc":"2.0", "id":null, "error":error}));
        }
    };
    Some(match dispatch(message.request, service) {
        Ok(result) => json!(Message::response(result, message.id)),
        Err(error) => json!(Message::error(error, Some(message.id))),
    })
}

fn dispatch(request: CustomRequest, service: &Executions) -> Result<Value, ErrorData> {
    let supported = ProtocolVersion::known_up_to(&ProtocolVersion::LATEST_WITH_INITIALIZE);
    let mut capabilities = ServerCapabilities::default();
    capabilities.tools = Some(Default::default());
    let info = || {
        InitializeResult::new(capabilities)
            .with_server_info(Implementation::new(
                "mcp-js-wasi",
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(instructions(service))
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
        "tools/list" => Ok(json!({"tools": list_tools(service)?})),
        "tools/call" => {
            let call: CallToolRequestParams =
                serde_json::from_value(params).map_err(invalid_params)?;
            if call.request_state.is_some() || call.input_responses.is_some() {
                return Err(ErrorData::invalid_params(
                    "Interactive tool continuations unsupported",
                    None,
                ));
            }
            call_tool(
                service,
                &call.name,
                Value::Object(call.arguments.unwrap_or_default()),
            )
        }
        _ => Err(ErrorData::new(
            ErrorCode::METHOD_NOT_FOUND,
            "Method not found",
            None,
        )),
    }
}
