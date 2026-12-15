//! Configuration and the two independent gates for proxied MCP requests.

use crate::engine::RuntimeError;
use crate::engine::hooks::{
    HookCaps, HookChain, HookPermissions,
    io::{Attempt, mcp_proxy_feature},
};
use crate::engine::mcp_client::McpServerConfig;
use crate::engine::opa::OperationPolicies;
use crate::mcp_proxy::events::webhooks::WebhookConfig;
use crate::service_io::ServiceIo;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, RwLock};

/// Structured configuration adds optional proxy features without changing
/// the API for hosts constructing `McpServerConfig` directly.
#[derive(Clone, Debug, Deserialize)]
pub struct McpSourceConfig {
    #[serde(flatten, deserialize_with = "source_server")]
    pub server: McpServerConfig,
    #[serde(default)]
    pub webhooks: Option<WebhookConfig>,
    #[serde(default)]
    pub compatibility: Vec<String>,
    #[serde(default)]
    pub trusted: bool,
}

// The flattened transport ignores extra keys. Never silently discard an
// old restriction and expose the source under a broader caller hook.
fn source_server<'de, D: serde::Deserializer<'de>>(input: D) -> Result<McpServerConfig, D::Error> {
    let fields = serde_json::Map::deserialize(input)?;
    if fields.contains_key("proxy") {
        return Err(serde::de::Error::custom(
            "remove the per-server `proxy` list and use `policies.mcp_proxy` to approve or deny requests by server and method",
        ));
    }
    serde_json::from_value(Value::Object(fields)).map_err(serde::de::Error::custom)
}

impl From<McpServerConfig> for McpSourceConfig {
    fn from(server: McpServerConfig) -> Self {
        Self {
            server,
            webhooks: None,
            compatibility: Vec::new(),
            trusted: false,
        }
    }
}

pub(super) async fn open_store(
    mut config: super::StorageBootstrapConfig,
    owner: crate::owner_storage::OwnerStorage,
    io: ServiceIo,
) -> Result<Arc<dyn mcp_metadata_store::MetadataStore>, String> {
    if config.dynamodb_table.is_none() && config.sqlite_path.is_none() {
        let base = std::path::Path::new(&config.session_db_path);
        crate::engine::heap_storage::StorageGuard::new(io.clone(), "sqlite", "mcp_proxy")
            .check("storageOpen")
            .map_err(|e| e.to_string())?;
        tokio::fs::create_dir_all(base)
            .await
            .map_err(|_| "Unable to create MCP proxy store directory")?;
        config.sqlite_path = Some(base.join("mcp-proxy.sqlite").to_string_lossy().into_owned());
    }
    super::configured_metadata(&config, "mcp_proxy", &owner, &io)
        .await
        .ok()
        .flatten()
        .ok_or_else(|| "Unable to open MCP proxy store".to_owned())
}

pub(crate) fn valid_alias(alias: &str) -> bool {
    alias.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && alias
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

pub(super) fn build_proxy_hooks(
    permissions: &HookPermissions,
    config: Option<OperationPolicies>,
) -> Result<Option<Arc<HookChain>>, RuntimeError> {
    let hooks = super::build_op_hooks(
        permissions,
        config,
        "mcp_proxy",
        "mcp/proxy",
        "data.mcp.proxy.allow",
        HookCaps {
            input_mutation: false,
            post: false,
        },
    )?;
    if hooks
        .as_ref()
        .is_some_and(|chain| !chain.has_pre_authorizer())
    {
        return Err(RuntimeError::InvalidConfig {
            message: "mcp_proxy requires policies, pre hooks, or an authorizing stack layer".into(),
        });
    }
    Ok(hooks)
}

/// Connection prerequisites only. A matching source never grants access
/// to an operation. The hook chain authorizes the actual caller input.
#[derive(Clone)]
struct Source {
    trusted: bool,
    compatibility: Vec<String>,
    webhooks: Option<WebhookConfig>,
}

#[derive(Clone, Default)]
pub(crate) struct ProxyConfig {
    sources: BTreeMap<String, Source>,
    reserved_keys: HashSet<String>,
    has_tools: bool,
    durable: bool,
    hooks: Option<Arc<HookChain>>,
    // Each request pins its engine snapshot. The manager's catalog watch
    // outlives those snapshots and must use the latest published policy.
    background: Arc<RwLock<Option<Arc<HookChain>>>>,
    io: ServiceIo,
}

impl std::fmt::Debug for ProxyConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProxyConfig")
            .field("sources", &self.sources.keys())
            .finish_non_exhaustive()
    }
}

impl ProxyConfig {
    pub(super) fn new(
        sources: &[McpSourceConfig],
        hooks: Option<Arc<HookChain>>,
        io: ServiceIo,
        has_tools: bool,
        durable: bool,
    ) -> Result<Self, RuntimeError> {
        let mut configured = BTreeMap::new();
        let mut reserved_keys = HashSet::new();
        for source in sources {
            let alias = &source.server.name;
            let invalid = |reason: &str| RuntimeError::InvalidConfig {
                message: format!("MCP server '{alias}': {reason}"),
            };
            // Keep deployment keys out of every child environment, even
            // when no proxy operations have been authorized.
            if let Some(config) = &source.webhooks {
                config.validate().map_err(|reason| invalid(&reason))?;
                reserved_keys.insert(config.key_env.clone());
            }
            if hooks.is_none() {
                if !source.compatibility.is_empty() || source.webhooks.is_some() {
                    return Err(invalid(
                        "compatibility and webhooks require policies.mcp_proxy",
                    ));
                }
                continue;
            }
            if !valid_alias(alias) {
                return Err(invalid("proxy aliases must match [a-z][a-z0-9-]*"));
            }
            if !durable && source.webhooks.is_some() {
                return Err(invalid("webhooks require shared linearizable metadata"));
            }
            for (index, feature) in source.compatibility.iter().enumerate() {
                if !matches!(feature.as_str(), "logging" | "roots" | "sampling") {
                    return Err(invalid(&format!(
                        "unknown compatibility feature '{feature}'"
                    )));
                }
                if source.compatibility[..index].contains(feature) {
                    return Err(invalid(&format!(
                        "duplicate compatibility feature '{feature}'"
                    )));
                }
            }
            configured.insert(
                alias.clone(),
                Source {
                    trusted: source.trusted,
                    compatibility: source.compatibility.clone(),
                    webhooks: source.webhooks.clone(),
                },
            );
        }
        Ok(Self {
            sources: configured,
            reserved_keys,
            has_tools,
            durable,
            background: Arc::new(RwLock::new(hooks.clone())),
            hooks,
            io,
        })
    }

    pub(super) fn replace_hooks(&mut self, hooks: Option<Arc<HookChain>>, has_tools: bool) {
        self.hooks = hooks;
        self.has_tools = has_tools;
    }

    pub(super) fn publish_background_hooks(&self) {
        *self.background.write().expect("MCP proxy hooks poisoned") = self.hooks.clone();
    }

    pub(crate) async fn authorize_background(&self, alias: &str) -> bool {
        if !self.sources.contains_key(alias) {
            return false;
        }
        let hooks = self.background.read().ok().and_then(|guard| guard.clone());
        for method in ["subscriptions/listen", "tools/list"] {
            let mut input = json!({
                "surface": "background", "server": alias,
                "operation": method, "method": method,
            });
            if method == "subscriptions/listen" {
                input["arguments"] = json!({"toolsListChanged":true});
            }
            if Attempt::begin(hooks.clone(), "mcp_proxy", input)
                .await
                .is_err()
            {
                return false;
            }
        }
        true
    }

    pub(crate) fn content_only(&self, alias: &str) -> bool {
        !self.has_tools && self.opted_in(alias)
    }

    pub(crate) fn webhook_key_names(&self) -> impl Iterator<Item = &str> {
        self.reserved_keys.iter().map(String::as_str)
    }

    pub(crate) fn webhooks(&self, alias: &str) -> Option<&WebhookConfig> {
        self.hooks.as_ref()?;
        self.sources.get(alias)?.webhooks.as_ref()
    }

    pub(crate) fn servers(&self) -> impl Iterator<Item = &str> {
        self.sources
            .keys()
            .filter(|_| self.hooks.is_some())
            .map(String::as_str)
    }

    /// Local and upstream skills share the authority in skill:// URIs.
    pub(super) fn validate_skill_aliases(&self, local_skills: bool) -> Result<(), RuntimeError> {
        if local_skills
            && let Some(alias) = self
                .servers()
                .find(|name| crate::skills::reserved_alias(name))
        {
            return Err(RuntimeError::InvalidConfig {
                message: format!("MCP proxy alias '{alias}' is reserved for local skills"),
            });
        }
        Ok(())
    }

    pub(crate) fn opted_in(&self, server: &str) -> bool {
        self.hooks.is_some() && self.sources.contains_key(server)
    }

    pub(crate) fn enabled(&self, server: &str, feature: &str) -> bool {
        let Some(source) = self.sources.get(server).filter(|_| self.hooks.is_some()) else {
            return false;
        };
        match feature {
            "resources" | "skills" | "prompts" | "completions" | "javascript" | "subscriptions"
            | "progress" | "elicitation" => true,
            "direct_tools" => self.has_tools,
            "tasks" => self.has_tools && self.durable,
            "apps" => self.has_tools && source.trusted,
            "events" | "event_streams" => self.durable,
            "event_webhooks" => self.durable && source.webhooks.is_some(),
            "logging" | "roots" | "sampling" => source.compatibility.iter().any(|f| f == feature),
            _ => false,
        }
    }

    fn permits(&self, server: &str, method: &str) -> bool {
        mcp_proxy_feature(method).is_some_and(|feature| self.enabled(server, feature))
    }

    /// Check the caller's fixed, translated request. This gate is also
    /// applied to each returned entry, without causing a remote attempt.
    pub(crate) async fn authorize(&self, input: Value) -> Result<(), String> {
        let server = input["server"].as_str().ok_or("missing MCP proxy source")?;
        let operation = input["operation"]
            .as_str()
            .ok_or("missing MCP proxy operation")?;
        let allowed = match input["surface"].as_str() {
            Some("mcp") => self.permits(server, operation),
            Some(surface @ ("app" | "bridge")) => {
                self.enabled(server, "apps")
                    && self.permits(server, operation)
                    && if surface == "app" {
                        input["caller"]["app_source"] == server
                    } else {
                        input["caller"]["app_source"].is_null()
                            && input["caller"]["execution_id"].is_null()
                    }
                    && input["caller"]["transport"] == "http"
                    && input["caller"]["subject"].is_string()
                    && matches!(
                        operation,
                        "tools/list" | "tools/call" | "resources/list" | "resources/read"
                    )
            }
            Some("js") if operation == "tools/call" => {
                input["caller"]["execution_id"].is_string() && self.guest_callbacks(server)
            }
            Some("js") => self.enabled(server, "javascript") && self.permits(server, operation),
            _ => false,
        };
        if !allowed {
            return Err("MCP proxy access denied".into());
        }
        Attempt::begin(self.hooks.clone(), "mcp_proxy", input)
            .await
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    fn guest_callbacks(&self, server: &str) -> bool {
        self.has_tools && self.enabled(server, "javascript")
    }

    pub(crate) async fn approve_guest_tool(
        &self,
        server: &str,
        continuation: bool,
    ) -> Result<(), String> {
        if !self.guest_callbacks(server) {
            return Err("JavaScript tool callbacks disabled".into());
        }
        self.approve_host(server, "tools/call", continuation)
    }

    /// Host-side approval is independent of the caller's authorization.
    /// Keep this check immediately before each attempt, including retries.
    pub(crate) async fn approve(
        &self,
        server: &str,
        method: &str,
        continuation: bool,
    ) -> Result<(), String> {
        if !self.permits(server, method) {
            return Err("MCP proxy operation disabled".into());
        }
        self.approve_host(server, method, continuation)
    }

    fn approve_host(&self, server: &str, method: &str, continuation: bool) -> Result<(), String> {
        self.io.check(
            "mcp.proxy",
            json!({
                "server": server, "method": method, "continuation": continuation,
            }),
        )
    }

    #[cfg(test)]
    pub(crate) fn for_tests(aliases: &[&str], io: ServiceIo) -> Self {
        let sources = aliases
            .iter()
            .map(|name| test_source(name))
            .collect::<Vec<_>>();
        let hooks = Arc::new(HookChain::from_policy(
            "mcp_proxy",
            Arc::new(crate::engine::opa::PolicyChain::allow_all()),
        ));
        Self::new(&sources, Some(hooks), io, true, true).unwrap()
    }
}

#[cfg(test)]
fn test_source(alias: &str) -> McpSourceConfig {
    serde_json::from_value(json!({
        "name":alias, "transport":"http", "url":"https://example.org/mcp"
    }))
    .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn example_hooks() -> Arc<HookChain> {
        let config = serde_json::from_value(json!({"policies": [{
            "url": format!("inline:rego:{}", include_str!("../../../policies/mcp_proxy.rego")),
        }]}))
        .unwrap();
        build_proxy_hooks(&Default::default(), Some(config))
            .unwrap()
            .unwrap()
    }

    #[test]
    fn legacy_sources_do_not_need_proxy_aliases_or_policy() {
        let source: McpSourceConfig = serde_json::from_value(json!({
            "name": "Legacy_Srv", "transport": "stdio", "command": "server"
        }))
        .unwrap();
        let proxy = ProxyConfig::new(&[source], None, ServiceIo::default(), true, true).unwrap();
        assert_eq!(proxy.servers().count(), 0);
    }

    #[test]
    fn local_skill_aliases_are_reserved_only_when_both_catalogs_are_enabled() {
        for alias in ["host", "fs", "agent"] {
            let mut proxy = ProxyConfig::for_tests(&[alias], ServiceIo::default());
            proxy.validate_skill_aliases(false).unwrap();
            let error = proxy.validate_skill_aliases(true).unwrap_err();
            assert!(error.to_string().contains(alias));
            proxy.replace_hooks(None, true);
            proxy.validate_skill_aliases(true).unwrap();
        }
        ProxyConfig::for_tests(&["host-files"], ServiceIo::default())
            .validate_skill_aliases(true)
            .unwrap();
    }

    #[test]
    fn retired_source_lists_fail_closed_instead_of_broadening_access() {
        for value in [json!([]), json!(["resources"]), Value::Null, json!(true)] {
            let err = serde_json::from_value::<McpSourceConfig>(json!({
                "name":"east", "transport":"stdio", "command":"example", "proxy":value
            }))
            .unwrap_err();
            assert!(err.to_string().contains("policies.mcp_proxy"), "{err}");
        }
    }

    #[test]
    fn modern_capabilities_are_candidates_only_when_prerequisites_are_met() {
        let mut east = test_source("east");
        let policy = Some(example_hooks());
        let configure = |source, tools, durable| {
            ProxyConfig::new(
                &[source],
                policy.clone(),
                ServiceIo::default(),
                tools,
                durable,
            )
            .unwrap()
        };
        let content = configure(east.clone(), false, true);
        for feature in [
            "resources",
            "skills",
            "prompts",
            "completions",
            "javascript",
            "subscriptions",
            "progress",
            "elicitation",
            "events",
            "event_streams",
        ] {
            assert!(content.enabled("east", feature), "{feature}");
        }
        for feature in [
            "direct_tools",
            "tasks",
            "apps",
            "event_webhooks",
            "roots",
            "sampling",
            "logging",
            "unknown",
        ] {
            assert!(!content.enabled("east", feature), "{feature}");
        }
        assert!(content.content_only("east"));
        let tools = configure(east.clone(), true, true);
        assert!(!tools.content_only("east"));
        assert!(tools.enabled("east", "direct_tools") && tools.enabled("east", "tasks"));
        assert!(!tools.enabled("east", "apps"));
        east.trusted = true;
        let cluster = configure(east, true, false);
        assert!(cluster.enabled("east", "apps") && cluster.enabled("east", "direct_tools"));
        assert!(!cluster.enabled("east", "tasks") && !cluster.enabled("east", "events"));
    }

    fn pre_hook(code: &str) -> Arc<HookChain> {
        crate::engine::initialize_v8();
        let config = serde_json::from_value(json!({"pre":[{
            "url":format!("inline:js:function pre(input) {{ {code} }}")
        }]}))
        .unwrap();
        build_proxy_hooks(&Default::default(), Some(config))
            .unwrap()
            .unwrap()
    }

    #[tokio::test]
    async fn guest_and_native_calls_can_be_decided_by_the_same_hook() {
        let mut proxy = ProxyConfig::for_tests(&["east"], ServiceIo::default());
        proxy.replace_hooks(
            Some(pre_hook("return {allow:input.surface === 'js'}")),
            true,
        );
        let mut input = json!({"operation":"tools/call","surface":"js","server":"east"});
        assert!(proxy.authorize(input.clone()).await.is_err());
        input["caller"] = json!({"execution_id":"run"});
        proxy.authorize(input.clone()).await.unwrap();
        input["surface"] = json!("mcp");
        assert!(proxy.authorize(input.clone()).await.is_err());
        proxy.replace_hooks(Some(pre_hook("return {allow:true}")), true);
        proxy.authorize(input.clone()).await.unwrap();
        proxy.replace_hooks(Some(pre_hook("return {allow:true}")), false);
        assert!(proxy.authorize(input).await.is_err());
    }

    #[tokio::test]
    async fn background_refresh_uses_only_published_approvals_for_both_methods() {
        let watch = ProxyConfig::for_tests(&["east"], ServiceIo::default());
        let mut replacement = watch.clone();
        assert!(watch.authorize_background("east").await);
        assert!(!watch.authorize_background("other").await);
        replacement.replace_hooks(
            Some(pre_hook("return {allow: input.method === 'tools/list'}")),
            true,
        );
        assert!(watch.authorize_background("east").await);
        replacement.publish_background_hooks();
        assert!(!watch.authorize_background("east").await);
        replacement.replace_hooks(
            Some(pre_hook(
                "return {allow: input.method === 'subscriptions/listen'}",
            )),
            true,
        );
        replacement.publish_background_hooks();
        assert!(!watch.authorize_background("east").await);
        replacement.replace_hooks(
            Some(pre_hook(
                "return {allow: input.surface === 'background' && !input.caller}",
            )),
            true,
        );
        replacement.publish_background_hooks();
        assert!(watch.authorize_background("east").await);
        replacement.replace_hooks(None, false);
        replacement.publish_background_hooks();
        assert!(!watch.authorize_background("east").await);
    }

    #[test]
    fn webhook_delivery_requires_a_configured_destination_and_permitted_mode() {
        let mut source: McpSourceConfig = serde_json::from_value(json!({
            "name":"east", "transport":"stdio", "command":"example",
            "webhooks":{
                "receiver_origin":"https://gateway.example.org",
                "key_env":"HOOKS_KEY",
                "destinations":["https://receiver.example.org/events"]
            }
        }))
        .unwrap();
        let configure = |source| {
            ProxyConfig::new(
                &[source],
                Some(example_hooks()),
                ServiceIo::default(),
                false,
                true,
            )
        };
        let auto = configure(source.clone()).unwrap();
        assert!(auto.enabled("east", "event_webhooks"));
        assert!(auto.webhooks("east").is_some());
        assert!(auto.permits("east", "events/subscribe"));
        assert_eq!(auto.webhook_key_names().collect::<Vec<_>>(), ["HOOKS_KEY"]);
        assert!(!format!("{auto:?}").contains("HOOKS_KEY"));
        assert!(
            ProxyConfig::new(
                &[source.clone()],
                Some(example_hooks()),
                ServiceIo::default(),
                true,
                false
            )
            .is_err()
        );
        source.webhooks = None;
        let plain = configure(source).unwrap();
        assert!(plain.webhooks("east").is_none());
        assert!(!plain.permits("east", "events/subscribe"));
    }

    #[test]
    fn invalid_proxy_aliases_fail_before_connecting() {
        let hooks = example_hooks();
        for name in ["", "East", "1east", "east+ssh", "e__ast", "é", "east."] {
            assert!(
                ProxyConfig::new(
                    &[test_source(name)],
                    Some(hooks.clone()),
                    ServiceIo::default(),
                    true,
                    true
                )
                .is_err(),
                "{name}"
            );
        }
    }

    #[tokio::test]
    async fn apps_require_a_trusted_source_and_verified_scope() {
        let hooks = Arc::new(HookChain::from_policy(
            "mcp_proxy",
            Arc::new(crate::engine::opa::PolicyChain::allow_all()),
        ));
        let configure = |source| {
            ProxyConfig::new(
                &[source],
                Some(hooks.clone()),
                ServiceIo::default(),
                true,
                true,
            )
        };
        let mut east = test_source("east");
        let untrusted = configure(east.clone()).unwrap();
        east.trusted = true;
        let config = configure(east).unwrap();
        let mut input = json!({
            "surface":"app", "operation":"tools/call", "server":"east",
            "caller":{"app_source":"east", "transport":"http", "subject":"owner"},
        });
        assert!(untrusted.authorize(input.clone()).await.is_err());
        config.authorize(input.clone()).await.unwrap();
        for key in ["app_source", "transport", "subject"] {
            let mut incomplete = input.clone();
            incomplete["caller"].as_object_mut().unwrap().remove(key);
            assert!(config.authorize(incomplete).await.is_err());
        }
        input["caller"]["app_source"] = json!("west");
        assert!(config.authorize(input).await.is_err());
    }

    #[tokio::test]
    async fn hooks_can_deny_one_mode_on_one_source() {
        let mut proxy = ProxyConfig::for_tests(&["east", "west"], ServiceIo::default());
        proxy.replace_hooks(
            Some(pre_hook(
                "return {allow: input.server !== 'east' || input.method !== 'events/stream'}",
            )),
            true,
        );
        for (server, method, allowed) in [
            ("east", "events/list", true),
            ("east", "events/poll", true),
            ("east", "events/stream", false),
            ("west", "events/stream", true),
            ("west", "events/webhook", false),
        ] {
            let input = json!({"server":server,"operation":method,"method":method,"surface":"mcp"});
            assert_eq!(proxy.authorize(input).await.is_ok(), allowed);
        }
    }

    #[test]
    fn deprecated_features_require_independent_compatibility_settings() {
        let mut chosen = test_source("east");
        let policy = Some(example_hooks());
        let configure =
            |source| ProxyConfig::new(&[source], policy.clone(), ServiceIo::default(), true, true);
        for (feature, method) in [
            ("roots", "roots/list"),
            ("sampling", "sampling/createMessage"),
            ("logging", "logging/setLevel"),
        ] {
            chosen.compatibility = vec![feature.into()];
            let proxy = configure(chosen.clone()).unwrap();
            assert!(proxy.permits("east", method));
            assert!(!proxy.enabled(
                "east",
                if feature == "roots" {
                    "logging"
                } else {
                    "roots"
                }
            ));
            chosen.compatibility.push(feature.into());
            assert!(configure(chosen.clone()).is_err());
        }
        chosen.compatibility = vec!["other".into()];
        assert!(configure(chosen).is_err());
    }

    #[test]
    fn empty_observer_or_post_only_chains_cannot_replace_an_authorizer() {
        let mut legacy = test_source("east");
        legacy.compatibility.push("logging".into());
        assert!(ProxyConfig::new(&[legacy], None, ServiceIo::default(), true, true).is_err());
        for config in [
            json!({}),
            json!({"post": [{"url": "https://policy.example/post"}]}),
            json!({"stack": ["@execute"]}),
        ] {
            let policy = serde_json::from_value(config).unwrap();
            assert!(build_proxy_hooks(&Default::default(), Some(policy)).is_err());
        }
    }

    #[tokio::test]
    async fn example_checks_source_surface_caller_and_original_identifier() {
        let sources = [test_source("west"), test_source("east")];
        let proxy = ProxyConfig::new(
            &sources,
            Some(example_hooks()),
            ServiceIo::default(),
            true,
            true,
        )
        .unwrap();
        assert_eq!(proxy.servers().collect::<Vec<_>>(), ["east", "west"]);
        let mut read = json!({
            "caller": {"transport": "stdio"}, "surface": "mcp", "server": "east",
            "operation": "resources/read", "uri": "docs://readme",
        });
        proxy.authorize(read.clone()).await.unwrap();
        for (key, wrong) in [
            ("caller", json!({"transport": "http"})),
            ("surface", json!("js")),
            ("server", json!("west")),
            ("uri", json!("east+docs://readme")),
            ("operation", json!("tools/call")),
        ] {
            let mut attempt = read.clone();
            attempt[key] = wrong;
            assert!(proxy.authorize(attempt).await.is_err(), "{key}");
        }
        read["uri"] = json!("skill://review/references/checklist.md");
        proxy.authorize(read.clone()).await.unwrap();
        let mut revoked = proxy.clone();
        revoked.hooks = None;
        assert!(!revoked.enabled("east", "resources"));
        assert!(revoked.authorize(read).await.is_err());
        assert!(
            proxy
                .approve("east", "resources/read", false)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn each_page_needs_separate_service_approval() {
        let service = ServiceIo::native(|input| {
            let allowed = input["operation"] == "mcp.discover" || input == &json!({
                "caller": "service", "operation": "mcp.proxy",
                "metadata": {"server":"east", "method":"resources/list", "continuation":false}
            });
            Ok(Some(json!({"allow": allowed})))
        }).unwrap();
        let proxy = ProxyConfig::for_tests(&["east"], service);
        proxy
            .approve("east", "resources/list", false)
            .await
            .unwrap();
        assert!(proxy.approve("east", "resources/list", true).await.is_err());
        assert!(
            proxy
                .approve("east", "resources/read", false)
                .await
                .is_err()
        );
        // Caller approval does not override the service denial above.
        proxy
            .authorize(json!({"operation":"resources/read", "server":"east", "surface":"js"}))
            .await
            .unwrap();
    }
}
