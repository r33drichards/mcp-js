//! The guest API and direct MCP forwarding use the same request-scoped
//! catalog and invocation path. Only the host knows the URLs and credentials.
use std::collections::{BTreeMap, HashSet};
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use rmcp::model::{CallToolResult, ContentBlock, ErrorCode, ErrorData, ResultType, Tool};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use url::Url;

use super::{
    MAX_UPLOAD, Network, RequestBudget,
    session::{Credential, OAuth, Session, Transport, internal, secure_or_loopback},
};
use crate::{
    ExecutionContext, ExecutionHost, embedded::ToolHost, executions::Executions, mcp::ToolProvider,
    policy::Policy,
};

#[path = "../shared/engine/mcp_client/bearer.rs"]
mod bearer;
#[path = "../shared/engine/mcp_client/catalog.rs"]
mod catalog;
#[path = "../shared/mcp_proxy/tools/schema.rs"]
mod schema;

const CONFIG: &str = "Invalid MCP_JS_SERVERS configuration";
const DENIED: &str = "MCP operation denied by policy";
const UNKNOWN: &str = "Unknown or unavailable MCP tool";
const INVALID: &str = "Invalid downstream MCP tool catalog";
const BAD_ARGS: &str = "Invalid MCP tool arguments";
const LIMIT: usize = 1024 * 1024;

fn valid_alias(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_lowercase())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && name.len() <= 125
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    name: String,
    transport: String,
    url: String,
    bearer_token: Option<String>,
    oauth: Option<OAuthConfig>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OAuthConfig {
    issuer: String,
    client_id: String,
    client_secret: String,
    scope: Option<String>,
    resource: Option<String>,
}

fn credential_text(value: &str, max: usize) -> bool {
    !value.is_empty() && value.len() <= max && value.bytes().all(|b| b.is_ascii_graphic())
}

impl OAuthConfig {
    fn credential(self) -> Result<Credential, &'static str> {
        let issuer = Url::parse(&self.issuer).map_err(|_| CONFIG)?;
        if !super::web_url(&issuer)
            || !secure_or_loopback(&issuer)
            || issuer.query().is_some()
            || issuer.fragment().is_some()
            || !credential_text(&self.client_id, 256)
            || !credential_text(&self.client_secret, 8192)
            || self.scope.as_deref().is_some_and(|s| {
                s.is_empty()
                    || s.len() > 1024
                    || !s.bytes().all(|b| b.is_ascii_graphic() || b == b' ')
            })
            || self
                .resource
                .as_deref()
                .is_some_and(|r| !credential_text(r, 2048))
        {
            return Err(CONFIG);
        }
        Ok(Credential::OAuth(Rc::new(OAuth::new(
            issuer,
            self.client_id,
            self.client_secret,
            self.scope,
            self.resource,
        ))))
    }
}

impl Config {
    fn parse(raw: &str) -> Result<Vec<Self>, &'static str> {
        if raw.len() > 64 * 1024 {
            return Err(CONFIG);
        }
        let servers: Vec<Self> = serde_json::from_str(raw).map_err(|_| CONFIG)?;
        if servers.is_empty() || servers.len() > 16 {
            return Err(CONFIG);
        }
        Ok(servers)
    }

    fn connect(self, network: Network) -> Result<(String, Source), &'static str> {
        let url = Url::parse(&self.url).map_err(|_| CONFIG)?;
        if self.transport != "http"
            || !super::web_url(&url)
            || url.fragment().is_some()
            || !valid_alias(&self.name)
        {
            return Err(CONFIG);
        }
        let credential = match (self.bearer_token, self.oauth) {
            (None, None) => None,
            // Both credential types deliver a bearer token to this endpoint.
            _ if !bearer::valid_endpoint(&url) => return Err(CONFIG),
            (Some(token), None) if bearer::valid_token(&token) => Some(Credential::Bearer(token)),
            (None, Some(oauth)) => Some(oauth.credential()?),
            _ => return Err(CONFIG),
        };
        Ok((
            self.name,
            Source::new(Session::new(network, url, credential)),
        ))
    }
}

/// Local calls share the same catalog checks, result filtering, deadline and
/// request budget as HTTP calls. Private host errors never enter guest code.
struct Delegate {
    budget: Arc<RequestBudget>,
    deadline: Instant,
    host: Arc<dyn ToolHost>,
}

impl Delegate {
    fn dispatch<T>(
        &self,
        operation: impl FnOnce(&dyn ToolHost, Instant) -> Result<T, String>,
    ) -> Result<T, ErrorData> {
        self.budget.reserve().map_err(internal)?;
        let deadline = self.deadline;
        let expired = || internal("Host tool deadline exceeded");
        if Instant::now() >= deadline {
            return Err(expired());
        }
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            operation(self.host.as_ref(), deadline)
        }));
        if Instant::now() >= deadline {
            return Err(expired());
        }
        match result {
            Ok(Ok(value)) => Ok(value),
            _ => Err(internal("Host tool request failed")),
        }
    }
}

impl Transport for Delegate {
    fn list(&self, _: Value) -> Result<Value, ErrorData> {
        let tools = self.dispatch(|host, deadline| host.list_tools(deadline))?;
        Ok(json!({"tools":tools}))
    }

    fn call(&self, name: &str, arguments: Value) -> Result<Value, ErrorData> {
        if arguments.to_string().len() > MAX_UPLOAD {
            return Err(ErrorData::invalid_params(
                "Host tool arguments exceed 256 KiB",
                None,
            ));
        }
        let result = self.dispatch(|host, deadline| host.call_tool(name, arguments, deadline))?;
        if result.to_string().len() > LIMIT {
            return Err(internal("Host tool result exceeds 1 MiB"));
        }
        Ok(result)
    }
}

struct Source<T: ?Sized = dyn Transport> {
    transport: Box<T>,
    catalog: OnceLock<Result<Vec<Tool>, ErrorData>>,
}

impl Source {
    fn new(transport: impl Transport + 'static) -> Self {
        Self::from_box(Box::new(transport))
    }
}

impl<T: Transport + ?Sized> Source<T> {
    fn from_box(transport: Box<T>) -> Self {
        Self {
            transport,
            catalog: OnceLock::new(),
        }
    }

    fn descriptors(&self, alias: &str) -> Result<impl Iterator<Item = Value>, ErrorData> {
        Ok(self.tools()?.iter().map(move |tool| {
            json!({"server":alias, "name":tool.name,
                "description":tool.description, "inputSchema":tool.input_schema})
        }))
    }

    fn tools(&self) -> Result<&[Tool], ErrorData> {
        self.catalog
            .get_or_init(|| self.discover())
            .as_deref()
            .map_err(Clone::clone)
    }

    fn discover(&self) -> Result<Vec<Tool>, ErrorData> {
        let mut tools = Vec::new();
        let mut seen = HashSet::new();
        let mut params = json!({});
        let mut bytes = 0;
        loop {
            let mut page = self.transport.list(params)?;
            bytes += page.to_string().len();
            let items = page["tools"]
                .as_array_mut()
                .ok_or_else(|| internal(INVALID))?;
            if bytes > LIMIT || tools.len() + items.len() > 256 {
                return Err(internal("Downstream MCP catalog too large"));
            }
            for item in items.drain(..) {
                // Count even malformed descriptors when deciding ambiguity.
                let name = item["name"].as_str().unwrap_or_default().to_owned();
                let tool = serde_json::from_value(item).unwrap_or_else(|_| {
                    let mut invalid = Tool::default();
                    invalid.name = name.into();
                    invalid
                });
                tools.push(tool);
            }
            match page.get("nextCursor") {
                None | Some(Value::Null) => break,
                Some(Value::String(cursor)) if seen.insert(cursor.clone()) => {
                    params = json!({"cursor":cursor});
                }
                _ => return Err(internal(INVALID)),
            }
        }
        Ok(catalog::unique_tools(&tools)
            .filter(|t| catalog::model_visible(t) && catalog::has_object_input(t))
            .filter(|t| {
                schema::validator(&t.input_schema).is_some()
                    && t.output_schema
                        .as_ref()
                        .is_none_or(|s| schema::validator(s).is_some())
            })
            .cloned()
            .collect())
    }

    fn invoke(&self, name: &str, args: Value) -> Result<Value, ErrorData> {
        let tool = self
            .tools()?
            .iter()
            .find(|t| t.name == name)
            .ok_or_else(unknown)?;
        if !schema::validator(&tool.input_schema).is_some_and(|v| v.is_valid(&args)) {
            return Err(ErrorData::invalid_params(BAD_ARGS, None));
        }
        let reply = self.transport.call(name, args)?;
        let mut result: CallToolResult = serde_json::from_value(reply)
            .map_err(|_| internal("Invalid downstream MCP tool result"))?;
        if let Some(output) = &tool.output_schema {
            let valid = match &result.structured_content {
                Some(data) => schema::validator(output).is_some_and(|v| v.is_valid(data)),
                None => result.is_error == Some(true),
            };
            if !valid {
                return Err(internal("Invalid structured tool result"));
            }
        }
        result.is_error.get_or_insert(false);
        result.meta = None;
        result.result_type = Some(ResultType::COMPLETE);
        // No resource proxy or UI bridge is exposed on this surface.
        result.content.retain_mut(|block| {
            let meta = match block {
                ContentBlock::Text(item) => &mut item.meta,
                ContentBlock::Image(item) => &mut item.meta,
                ContentBlock::Audio(item) => &mut item.meta,
                _ => return false,
            };
            *meta = None;
            true
        });
        Ok(json!(result))
    }
}

/// The synchronous MCP adapter for an engine implementing [crate::Backend].
///
/// Create one per execution and apply the engine's policy to the effective
/// server, tool and arguments before calling these methods. Discovery is
/// lazy and shared across threads. Calls use the same descriptor checks,
/// schema validation, request budget and result filtering as QuickJS.
pub struct ExecutionTools {
    alias: String,
    context: ExecutionContext,
    source: Source<Delegate>,
}

impl ExecutionTools {
    pub fn new(host: Arc<dyn ExecutionHost>, context: ExecutionContext) -> Result<Self, String> {
        let alias = host.name();
        if !valid_alias(alias) {
            return Err("Invalid MCP host alias".into());
        }
        Ok(Self {
            alias: alias.to_owned(),
            source: Source::from_box(Box::new(Delegate {
                budget: Arc::default(),
                deadline: context.deadline,
                host: context.dispatcher(host),
            })),
            context,
        })
    }

    /// JSON for the guest's `mcp.servers` property.
    pub fn servers(&self) -> String {
        json!([self.alias]).to_string()
    }

    fn active(&self) -> Result<(), String> {
        if self.context.is_cancelled() {
            return Err("Execution cancelled".into());
        }
        if Instant::now() >= self.context.deadline {
            return Err("Host tool deadline exceeded".into());
        }
        Ok(())
    }

    /// JSON for `mcp.listTools`. An empty server selects all available tools.
    pub fn list(&self, server: &str) -> Result<String, String> {
        self.active()?;
        if !server.is_empty() && server != self.alias {
            return Err("Unknown MCP server".into());
        }
        let descriptors = self
            .source
            .descriptors(&self.alias)
            .and_then(|items| bounded(items.collect()))
            .map_err(|error| error.message.into_owned())?;
        self.active()?;
        Ok(Value::Array(descriptors).to_string())
    }

    /// Invoke one authorized tool and return its guest-visible MCP result.
    pub fn call(
        &self,
        server: &str,
        name: &str,
        arguments: Map<String, Value>,
    ) -> Result<Value, String> {
        self.active()?;
        if server != self.alias {
            return Err(UNKNOWN.into());
        }
        let result = self
            .source
            .invoke(name, Value::Object(arguments))
            .map_err(|error| error.message.into_owned())?;
        self.active()?;
        Ok(result)
    }
}

#[derive(Clone)]
pub(super) struct Client {
    policy: Policy,
    sources: Rc<BTreeMap<String, Source>>,
}

impl Client {
    pub(super) fn new(network: Network) -> Result<Self, &'static str> {
        let settings = &network.0.policy.settings;
        let servers = settings
            .config
            .servers
            .as_deref()
            .map(Config::parse)
            .transpose()?
            .unwrap_or_default();
        let downstream = servers
            .into_iter()
            .map(|server| server.connect(network.clone()));
        let local = settings.tool_host.iter().map(|host| {
            let name = host.name();
            if !valid_alias(name) {
                return Err("Invalid MCP host alias");
            }
            let delegate = Delegate {
                budget: network.0.budget.clone(),
                deadline: network.0.deadline,
                host: host.clone(),
            };
            Ok((name.to_owned(), Source::new(delegate)))
        });
        let mut sources = BTreeMap::new();
        for entry in downstream.chain(local) {
            let (name, source) = entry?;
            if sources.insert(name, source).is_some() {
                return Err(CONFIG);
            }
        }
        Ok(Self {
            policy: network.0.policy.clone(),
            sources: Rc::new(sources),
        })
    }

    fn authorize(&self, input: Value) -> Result<(), ErrorData> {
        self.policy
            .allow("mcp_tools", &input)
            .then_some(())
            .ok_or_else(denied)
    }

    pub(super) fn servers(&self) -> Result<Value, ErrorData> {
        self.authorize(json!({"operation":"list_servers"}))?;
        Ok(json!(self.sources.keys().collect::<Vec<_>>()))
    }

    pub(super) fn list(&self, server: &str) -> Result<Value, ErrorData> {
        self.authorize(json!({"operation":"list_tools", "server_name":server}))?;
        if !server.is_empty() && !self.sources.contains_key(server) {
            return Err(ErrorData::invalid_params("Unknown MCP server", None));
        }
        let mut tools = Vec::new();
        for (alias, source) in self
            .sources
            .iter()
            .filter(|(s, _)| server.is_empty() || *s == server)
        {
            tools.extend(source.descriptors(alias)?);
        }
        bounded(tools).map(Value::Array)
    }

    pub(super) fn call(&self, server: &str, tool: &str, args: Value) -> Result<Value, ErrorData> {
        self.authorize(json!({"operation":"mcp_call_tool", "server":server,
            "tool":tool, "arguments":args}))?;
        self.sources
            .get(server)
            .ok_or_else(unknown)?
            .invoke(tool, args)
    }

    fn proxy(
        &self,
        claims: &Value,
        server: &str,
        method: &str,
        name: Option<&str>,
        args: Option<&Value>,
    ) -> bool {
        let transport = self.policy.settings.transport;
        let mut input = json!({"server":server, "operation":method, "method":method,
            "surface":"mcp", "caller":{"transport":transport}});
        for (claim, field) in [("iss", "issuer"), ("sub", "subject")] {
            if let Some(value) = claims[claim].as_str() {
                input["caller"][field] = value.into();
            }
        }
        if let Some(name) = name {
            input["name"] = name.into();
        }
        if let Some(args) = args {
            input["arguments"] = args.clone();
        }
        self.policy.allow("mcp_proxy", &input)
    }
}

fn bounded(tools: Vec<Value>) -> Result<Vec<Value>, ErrorData> {
    if serde_json::to_vec(&tools)
        .map_err(|_| internal(INVALID))?
        .len()
        > LIMIT
    {
        return Err(internal("MCP catalog exceeds 1 MiB"));
    }
    Ok(tools)
}

pub(super) struct Forwarder;

fn denied() -> ErrorData {
    ErrorData::new(ErrorCode(-32001), DENIED, None)
}

fn unknown() -> ErrorData {
    ErrorData::invalid_params(UNKNOWN, None)
}

fn qualified(server: &str, name: &str) -> Option<String> {
    schema::qualified_name(server, name, &["runjs__"])
}

fn client(service: &Executions) -> Result<Client, ErrorData> {
    let policy = service.policy().map_err(|e| internal(e.message()))?;
    let network =
        Network::new(policy, Instant::now() + Duration::from_secs(30)).map_err(internal)?;
    Client::new(network).map_err(internal)
}

impl ToolProvider for Forwarder {
    fn guest_usage(&self) -> &'static str {
        " Use mcp.servers, mcp.listTools(server) and await mcp.callTool(server, tool, args) as policy permits."
    }

    fn install(&self, ctx: &rquickjs::Ctx<'_>, host: &Network) -> rquickjs::Result<()> {
        let client =
            Client::new(host.clone()).map_err(|e| rquickjs::Exception::throw_message(ctx, e))?;
        super::guest::install(ctx, client)
    }

    fn accepts(&self, name: &str) -> bool {
        name.contains("__")
    }

    fn list(&self, service: &Executions) -> Result<Vec<Value>, ErrorData> {
        let claims = &service.claims;
        let client = client(service)?;
        let mut tools = Vec::new();
        for (alias, source) in client.sources.iter() {
            if !client.proxy(claims, alias, "tools/list", None, None) {
                continue;
            }
            // A broken source must not take run_js or other sources offline.
            let Ok(catalog) = source.tools() else {
                continue;
            };
            for tool in catalog {
                let Some(name) = qualified(alias, &tool.name) else {
                    continue;
                };
                if !client.proxy(claims, alias, "tools/list", Some(&tool.name), None) {
                    continue;
                }
                let mut tool = tool.clone();
                tool.name = name.into();
                tool.meta = None;
                tools.push(json!(tool));
            }
        }
        bounded(tools)
    }

    fn call(&self, name: &str, args: Value, service: &Executions) -> Result<Value, ErrorData> {
        let claims = &service.claims;
        let (alias, tool) = name
            .split_once("__")
            .filter(|(alias, tool)| qualified(alias, tool).is_some())
            .ok_or_else(unknown)?;
        let client = client(service)?;
        if !client.proxy(claims, alias, "tools/call", Some(tool), Some(&args)) {
            return Err(denied());
        }
        client.call(alias, tool, args)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct Host {
        catalogs: AtomicUsize,
        calls: AtomicUsize,
    }

    impl ExecutionHost for Host {
        fn list_tools(&self, _: &ExecutionContext) -> Result<Vec<Value>, String> {
            self.catalogs.fetch_add(1, Ordering::Relaxed);
            Ok(vec![json!({"name":"echo","inputSchema":{"type":"object"}})])
        }

        fn call_tool(&self, _: &str, _: Value, ctx: &ExecutionContext) -> Result<Value, String> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            Ok(json!({
                "content":[{"type":"text","text":ctx.call_id,"_meta":{"private":true}}],
                "structuredContent":{"id":ctx.execution_id},
                "isError":true,
                "_meta":{"private":true}
            }))
        }
    }

    #[test]
    fn concurrent_host_calls_share_the_catalog_and_execution_budget() {
        let host = Arc::new(Host::default());
        let context = ExecutionContext {
            execution_id: "id".into(),
            call_id: "outer".into(),
            deadline: Instant::now() + Duration::from_secs(10),
            cancelled: Arc::default(),
        };
        let tools = ExecutionTools::new(host.clone(), context.clone()).unwrap();
        assert!(tools.call("other", "echo", Map::new()).is_err());
        assert_eq!(host.catalogs.load(Ordering::Relaxed), 0);

        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for _ in 0..5 {
                        match tools.call("host", "echo", Map::new()) {
                            Ok(reply) => {
                                assert_eq!(reply["content"][0]["text"], "outer");
                                assert_eq!(reply["structuredContent"]["id"], "id");
                                assert_eq!(reply["isError"], true);
                                assert!(!reply.to_string().contains("private"));
                            }
                            Err(error) => assert!(error.contains("request limit exceeded")),
                        }
                    }
                });
            }
        });
        assert_eq!(host.catalogs.load(Ordering::Relaxed), 1);
        assert_eq!(
            host.calls.load(Ordering::Relaxed),
            super::super::MAX_REQUESTS - 1
        );
        assert!(tools.list("host").is_ok());
        context.cancelled.store(true, Ordering::Release);
        assert!(tools.list("host").is_err());
    }
}
