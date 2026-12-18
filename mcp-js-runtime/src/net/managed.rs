//! The guest API and direct MCP forwarding use the same request-scoped
//! catalog and invocation path. Only the host knows the URLs and credentials.
use std::cell::{OnceCell, RefCell};
use std::collections::{BTreeMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rmcp::model::{CallToolResult, ContentBlock, ErrorCode, ErrorData, ResultType, Tool};
use serde::Deserialize;
use serde_json::{Value, json};
use url::Url;

use super::{
    Network,
    session::{Credential, OAuth, Session, Transport, internal, secure_or_loopback},
};
use crate::{embedded::ToolHost, executions::Executions, mcp::ToolProvider, policy::Policy};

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
        if self.bearer_token.is_some() && self.oauth.is_some() {
            return Err(CONFIG);
        }
        let credential = match (self.bearer_token, self.oauth) {
            (Some(token), None) => {
                if !bearer::valid_token(&token) || !bearer::valid_endpoint(&url) {
                    return Err(CONFIG);
                }
                Some(Credential::Bearer(token))
            }
            (None, Some(oauth)) => Some(oauth.credential()?),
            (None, None) => None,
            (Some(_), Some(_)) => unreachable!(),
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
    network: Network,
    host: Arc<dyn ToolHost>,
}

impl Delegate {
    fn dispatch<T>(
        &self,
        operation: impl FnOnce(&dyn ToolHost, Instant) -> Result<T, String>,
    ) -> Result<T, ErrorData> {
        self.network.reserve().map_err(internal)?;
        let deadline = self.network.0.deadline;
        let expired = || internal("Host tool deadline exceeded");
        if Instant::now() >= deadline {
            return Err(expired());
        }
        let result = operation(self.host.as_ref(), deadline);
        if Instant::now() >= deadline {
            return Err(expired());
        }
        result.map_err(|_| internal("Host tool request failed"))
    }
}

impl Transport for Delegate {
    fn list(&mut self, _: Value) -> Result<Value, ErrorData> {
        let tools = self.dispatch(|host, deadline| host.list_tools(deadline))?;
        Ok(json!({"tools":tools}))
    }

    fn call(&mut self, name: &str, arguments: Value) -> Result<Value, ErrorData> {
        let result = self.dispatch(|host, deadline| host.call_tool(name, arguments, deadline))?;
        if result.to_string().len() > LIMIT {
            return Err(internal("Host tool result exceeds 1 MiB"));
        }
        Ok(result)
    }
}

struct Source {
    transport: RefCell<Box<dyn Transport>>,
    catalog: OnceCell<Result<Vec<Tool>, ErrorData>>,
}

impl Source {
    fn new(transport: impl Transport + 'static) -> Self {
        Self {
            transport: RefCell::new(Box::new(transport)),
            catalog: OnceCell::new(),
        }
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
            let mut page = self.transport.borrow_mut().list(params)?;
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
        let reply = self.transport.borrow_mut().call(name, args)?;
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
                network: network.clone(),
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
            for tool in source.tools()? {
                tools.push(json!({"server":alias, "name":tool.name,
                    "description":tool.description, "inputSchema":tool.input_schema}));
            }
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
