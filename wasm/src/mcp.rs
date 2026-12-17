//! MCP tools shared by the WASI stdio and WCGI transports.
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ContentBlock, CustomNotification, CustomRequest,
    DiscoverResult, ErrorCode, ErrorData, Implementation, InitializeResult, JsonRpcMessage,
    ProtocolVersion, ServerCapabilities,
};
use serde_json::{Value, json};

use crate::{
    artifact_service::ArtifactService,
    console_page::OutputQuery,
    engine,
    execution_service::ExecutionService,
    executions::{Error, Executions},
    host::{Host, Profile},
};

const INSTRUCTIONS: &str = concat!(
    "Run inline JavaScript or TypeScript in a fresh QuickJS context. ",
    "Use console.log for output. Supports top-level await and timers. ",
    "Use artifact(key, mime, data) to return a string or bytes with the result. ",
    "Supports Web APIs and bundled ESM including node:buffer and node:util. ",
    "If enabled, use fs or node:fs/promises under /data. ",
    "Host policy applies. No subprocesses."
);

fn instructions(service: &Executions) -> String {
    let mut text = format!(
        "{INSTRUCTIONS}{}",
        Host::instructions(&service.settings.config)
    );
    for provider in providers(service) {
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
    fn list(&self, service: &Executions) -> Result<Vec<Value>, ErrorData>;
    fn call(&self, name: &str, args: Value, service: &Executions) -> Result<Value, ErrorData>;
}

fn providers(service: &Executions) -> impl Iterator<Item = &'static dyn ToolProvider> + use<> {
    let readers: [&dyn ToolProvider; 3] = [&STATUS, &OUTPUT, &EXECUTIONS];
    let artifacts: [&dyn ToolProvider; 2] = [&GetArtifact, &ARTIFACTS];
    std::iter::once(&RunJs as &dyn ToolProvider)
        .chain(
            service
                .has_history()
                .then_some(readers)
                .into_iter()
                .flatten(),
        )
        .chain(
            service
                .has_artifacts()
                .then_some(artifacts)
                .into_iter()
                .flatten(),
        )
        .chain(Host::forwarding(&service.settings.config))
}

struct RunJs;

impl ToolProvider for RunJs {
    fn accepts(&self, name: &str) -> bool {
        name == "run_js"
    }

    fn list(&self, service: &Executions) -> Result<Vec<Value>, ErrorData> {
        Ok(vec![json!({
            "name": "run_js",
            "description": instructions(service),
            "inputSchema": engine::input_schema()
        })])
    }

    fn call(&self, _: &str, args: Value, service: &Executions) -> Result<Value, ErrorData> {
        let input = serde_json::from_value(args).map_err(invalid_params)?;
        let run = service.run(input).map_err(execution_error)?;
        let mut payload = json!(run.summary);
        if !run.artifacts.is_empty() {
            payload["artifacts"] = json!(run.artifacts.metadata());
        }
        let mut content = vec![ContentBlock::json(payload)?];
        content.extend(run.artifacts.content());
        Ok(json!(CallToolResult::success(content)))
    }
}

fn execution_error(error: Error) -> ErrorData {
    let code = match error {
        Error::InvalidId | Error::InvalidRange | Error::InvalidKey => ErrorCode::INVALID_PARAMS,
        Error::Denied => ErrorCode(-32003),
        Error::NotFound | Error::ArtifactMissing => ErrorCode(-32004),
        Error::Storage
        | Error::Commit
        | Error::Policy
        | Error::ArtifactStorage
        | Error::ArtifactFull => ErrorCode::INTERNAL_ERROR,
    };
    ErrorData::new(code, error.message(), None)
}

struct Catalog {
    name: &'static str,
    description: &'static str,
    read: fn(&Executions) -> Result<Value, Error>,
}

const EXECUTIONS: Catalog = Catalog {
    name: "list_executions",
    description: "List your retained executions, newest first, with status and timestamps.",
    read: |service| Ok(json!({"executions": service.execution_summaries()?})),
};

const ARTIFACTS: Catalog = Catalog {
    name: "list_artifacts",
    description: "List metadata for your stored artifacts, sorted by key.",
    read: |service| Ok(json!({"artifacts": service.artifact_catalog()?})),
};

impl ToolProvider for Catalog {
    fn accepts(&self, name: &str) -> bool {
        name == self.name
    }

    fn list(&self, _: &Executions) -> Result<Vec<Value>, ErrorData> {
        Ok(vec![json!({
            "name":self.name, "description":self.description,
            "inputSchema":{"type":"object","properties":{},"additionalProperties":false}
        })])
    }

    fn call(&self, _: &str, args: Value, service: &Executions) -> Result<Value, ErrorData> {
        if args != json!({}) {
            return Err(ErrorData::invalid_params("Expected no arguments", None));
        }
        let result = (self.read)(service).map_err(execution_error)?;
        Ok(json!(CallToolResult::success(vec![ContentBlock::json(
            result
        )?])))
    }
}

struct GetArtifact;

impl ToolProvider for GetArtifact {
    fn guest_usage(&self) -> &'static str {
        " Stored artifacts are available through artifact.get(key) and artifact.list(), or the get_artifact and list_artifacts tools."
    }

    fn accepts(&self, name: &str) -> bool {
        name == "get_artifact"
    }

    fn list(&self, _: &Executions) -> Result<Vec<Value>, ErrorData> {
        Ok(vec![json!({
            "name":"get_artifact",
            "description":"Read a stored artifact by key. Returns metadata followed by its text, image or audio block.",
            "inputSchema":{"type":"object", "properties":{"key":{"type":"string","minLength":1,"maxLength":256}},
                "required":["key"],"additionalProperties":false}
        })])
    }

    fn call(&self, _: &str, args: Value, service: &Executions) -> Result<Value, ErrorData> {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Input {
            key: String,
        }
        let Input { key } = serde_json::from_value(args).map_err(invalid_params)?;
        let artifact = service.stored_artifact(&key).map_err(execution_error)?;
        let content = artifact.content();
        let mut metadata = json!(artifact.meta);
        metadata["encoding"] = json!(content.encoding());
        Ok(json!(CallToolResult::success(vec![
            ContentBlock::json(metadata)?,
            content.block()
        ])))
    }
}

struct Lookup {
    name: &'static str,
    usage: &'static str,
    description: &'static str,
    parameters: &'static [(&'static str, u64)],
    read: fn(&Executions, &str, Value) -> Result<Value, ErrorData>,
}

const STATUS: Lookup = Lookup {
    name: "get_execution",
    usage: " Pass the returned execution_id to get_execution for status and metadata.",
    description: "Look up terminal status, errors, timestamps and artifact metadata by execution_id.",
    parameters: &[],
    read: |service, id, args| {
        if args != json!({}) {
            return Err(ErrorData::invalid_params(
                "Expected only execution_id",
                None,
            ));
        }
        service
            .execution_info(id)
            .map(|info| json!(info))
            .map_err(execution_error)
    },
};

const OUTPUT: Lookup = Lookup {
    name: "get_execution_output",
    usage: " Use get_execution_output with that ID for paged console output.",
    description: "Read console output by execution_id. Lines start at 1. A byte_offset selects byte mode starting at 0. Resume with the matching next offset.",
    parameters: &[
        ("line_offset", 1),
        ("line_limit", 1),
        ("byte_offset", 0),
        ("byte_limit", 1),
    ],
    read: |service, id, args| {
        let query: OutputQuery = serde_json::from_value(args).map_err(invalid_params)?;
        service
            .execution_output(id, query)
            .map(|page| json!(page))
            .map_err(execution_error)
    },
};

impl ToolProvider for Lookup {
    fn guest_usage(&self) -> &'static str {
        self.usage
    }

    fn accepts(&self, name: &str) -> bool {
        name == self.name
    }

    fn list(&self, _: &Executions) -> Result<Vec<Value>, ErrorData> {
        let mut properties = json!({"execution_id":{"type":"string", "format":"uuid"}});
        for &(name, minimum) in self.parameters {
            properties[name] = json!({"type":"integer", "minimum":minimum});
        }
        Ok(vec![json!({
            "name": self.name,
            "description": self.description,
            "inputSchema": {"type":"object", "properties": properties,
                "required":["execution_id"], "additionalProperties": false}
        })])
    }

    fn call(&self, _: &str, mut args: Value, service: &Executions) -> Result<Value, ErrorData> {
        let id = args
            .as_object_mut()
            .and_then(|object| object.remove("execution_id"))
            .ok_or_else(|| ErrorData::invalid_params("Expected execution_id", None))?;
        let id = id
            .as_str()
            .ok_or_else(|| ErrorData::invalid_params("Expected execution_id", None))?;
        let value = (self.read)(service, id, args)?;
        Ok(json!(CallToolResult::success(vec![ContentBlock::json(
            value
        )?])))
    }
}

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

pub(crate) fn list_tools(service: &Executions) -> Result<Vec<Value>, ErrorData> {
    let mut tools = Vec::new();
    for provider in providers(service) {
        tools.extend(provider.list(service)?);
    }
    Ok(tools)
}

pub(crate) fn call_tool(
    service: &Executions,
    name: &str,
    arguments: Value,
) -> Result<Value, ErrorData> {
    providers(service)
        .find(|provider| provider.accepts(name))
        .ok_or_else(|| ErrorData::invalid_params("Unknown tool", None))?
        .call(name, arguments, service)
}

fn invalid_params(error: serde_json::Error) -> ErrorData {
    ErrorData::invalid_params(error.to_string(), None)
}
