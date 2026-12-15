//! Runtime storage bootstrap shared by the CLI and embedded library hosts.

mod mcp;
pub use mcp::McpSourceConfig;
pub(crate) use mcp::{ProxyConfig, valid_alias};

use crate::owner_storage::{ClusterStorage, OwnerStorage};
use std::sync::Arc;

use anyhow::{Result, anyhow, bail};

use crate::cli::StoreKind;
use crate::cluster::ClusterNode;
use crate::engine::execution::ExecutionRegistry;
use crate::engine::fs_labels::LabelStore;
use crate::engine::fs_store::FsStore;
use crate::engine::heap_storage::{
    AnyHeapStorage, HeapStorage,
};
use crate::engine::heap_tags::HeapTagStore;
use crate::engine::session_log::{ForkOutcome, SessionLog};
use std::collections::{HashMap, HashSet};

use serde::Deserialize;

use crate::engine::fetch::{HeaderInjection, HeaderRule, OAuthClientCredentialsConfig};
use crate::engine::mcp_client::{McpServerConfig, McpServerTransport, StubConfig};
use crate::engine::opa::OperationPolicies;
use crate::engine::wasm_stub::WasmStubConfig;
use crate::engine::{
    DEFAULT_WASM_MAX_BYTES, Engine, HardeningConfig, RuntimeError, WasmModule, initialize_v8,
    strip_typescript_types,
};

/// Embedded-feature configuration (hardening, WASM modules, prompt overrides),
/// expressed directly in the engine's native types.
pub struct FeatureBootstrapConfig {
    pub wasm_default_max_bytes: usize,
    pub hardening: HardeningConfig,
    pub wasm_modules: Vec<WasmModule>,
    pub wasm_stubs: WasmStubConfig,
    pub instructions_override: Option<String>,
    pub run_js_description_override: Option<String>,
    pub init_script: Option<String>,
    pub pre_run_script: Option<String>,
    pub public_url: Option<String>,
}

impl Default for FeatureBootstrapConfig {
    fn default() -> Self {
        Self {
            wasm_default_max_bytes: DEFAULT_WASM_MAX_BYTES,
            hardening: HardeningConfig::default(),
            wasm_modules: Vec::new(),
            wasm_stubs: WasmStubConfig::default(),
            instructions_override: None,
            run_js_description_override: None,
            init_script: None,
            pre_run_script: None,
            public_url: None,
        }
    }
}

/// Per-operation OPA policy chains, in the engine's native policy types.
/// Deserializes the same JSON shape `--policies-json` always used.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyBootstrapConfig {
    pub service: Option<OperationPolicies>,
    pub wasm: Option<OperationPolicies>,
    pub runtime: Option<OperationPolicies>,
    pub hook_filesystem: Option<OperationPolicies>,
    pub hook_fetch: Option<OperationPolicies>,
    pub evaluator: Option<crate::engine::opa::PolicySource>,
    pub timers: Option<OperationPolicies>,
    pub tcp: Option<OperationPolicies>,
    pub udp: Option<OperationPolicies>,
    pub console: Option<OperationPolicies>,
    pub artifacts: Option<OperationPolicies>,
    pub entropy: Option<OperationPolicies>,
    pub oauth: Option<OperationPolicies>,

    pub fetch: Option<OperationPolicies>,
    pub websocket: Option<OperationPolicies>,
    pub http2: Option<OperationPolicies>,
    pub modules: Option<OperationPolicies>,
    pub filesystem: Option<OperationPolicies>,
    pub fs_snapshot: Option<OperationPolicies>,
    pub skills: Option<OperationPolicies>,
    pub mcp_tools: Option<OperationPolicies>,
    pub mcp_proxy: Option<OperationPolicies>,
    pub subprocess: Option<OperationPolicies>,
    pub run_js_file: Option<OperationPolicies>,
}

/// Validate the final clap value after CLI, environment and file resolution.
pub fn skills_config(
    cli: &crate::cli::Cli,
    policies: &PolicyBootstrapConfig,
) -> Result<Option<crate::config::SkillsConfig>> {
    let Some(value) = &cli.skills_config else {
        return Ok(None);
    };
    if cli.sse_port.is_some() {
        bail!("Skills require stdio or --http-port instead of --sse-port");
    }
    let contents = if value.trim_start().starts_with('{') {
        value.clone()
    } else {
        std::fs::read_to_string(value).map_err(|e| anyhow!("reading --skills-config: {e}"))?
    };
    let config: crate::config::SkillsConfig =
        serde_json::from_str(&contents).map_err(|e| anyhow!("invalid --skills-config: {e}"))?;
    config.validate(cli.http_port.is_some(), cli.jwks_url.is_some())?;
    if policies.skills.is_none() {
        bail!("Skills require an explicit skills policy");
    }
    if (config.snapshot.is_some() || config.agent.is_some())
        && (!cli.fs_enabled() || policies.filesystem.is_none() || policies.fs_snapshot.is_none())
    {
        bail!("Snapshot and agent skills require --fs-store, filesystem and fs_snapshot policies");
    }
    Ok(Some(config))
}

/// Host-selected module files have their own gate, independent of guest fs.
pub struct WasmReader(Option<Arc<crate::engine::hooks::HookChain>>);

impl WasmReader {
    pub fn new(config: Option<OperationPolicies>) -> Result<Self, RuntimeError> {
        if config.is_some() {
            initialize_v8();
        }
        build_op_hooks(
            &Default::default(),
            config,
            "wasm",
            "mcp/wasm",
            "data.mcp.wasm.allow",
            crate::engine::hooks::HookCaps {
                input_mutation: false,
                post: true,
            },
        )
        .map(Self)
    }

    pub fn read(&self, name: &str, path: &str) -> Result<Vec<u8>, String> {
        let input = serde_json::json!({"operation":"load","name":name,"path":path});
        crate::engine::hooks::io::run_sync(self.0.clone(), "wasm", input, || {
            std::fs::read(path).map_err(|e| deno_error::JsErrorBox::generic(e.to_string()))
        })
        .map_err(|e| e.to_string())
    }
}

/// How `run_js` may read code from server-side file paths.
#[derive(Clone, Copy, Debug, Default)]
pub enum RunJsFileAccess {
    #[default]
    Disabled,
    AllowAll,
    Policy,
}

/// Sandbox capabilities granted to executions.
#[derive(Default)]
pub struct CapabilityBootstrapConfig {
    pub fetch_header_rules: Vec<HeaderRule>,
    pub filesystem_passthrough: bool,
    pub allow_external_modules: bool,
    pub run_js_file_access: RunJsFileAccess,
}

#[derive(Clone)]
pub struct RuntimeBootstrap {
    storage: StorageBootstrapConfig,
    mcp_proxy_hooks: Option<Arc<crate::engine::hooks::HookChain>>,
    engine: Engine,
    cluster_node: Option<Arc<ClusterNode>>,
}

/// A host can publish a complete policy replacement without mutating an
/// in-flight engine. Keep the storage and lifecycle handles shared.
pub struct RuntimeRegistry {
    base: RuntimeBootstrap,
    current: std::sync::RwLock<Arc<Engine>>,
}

impl RuntimeRegistry {
    pub fn new(base: RuntimeBootstrap, policies: PolicyBootstrapConfig, capabilities: CapabilityBootstrapConfig) -> Result<Self, RuntimeError> {
        let initial = base.clone().with_policy_config(policies, capabilities)?.build();
        if let Some(manager) = initial.mcp_client_manager() {
            manager.proxy.publish_background_hooks();
        }
        Ok(Self { base, current: std::sync::RwLock::new(initial) })
    }

    pub fn snapshot(&self) -> Arc<Engine> {
        self.current.read().expect("runtime registry poisoned").clone()
    }

    pub fn reload(&self, policies: PolicyBootstrapConfig, capabilities: CapabilityBootstrapConfig) -> Result<(), RuntimeError> {
        let replacement = self.base.clone().with_policy_config(policies, capabilities)?.build();
        let mut current = self.current.write().map_err(|_| RuntimeError::Operation {
            message: "runtime registry poisoned".into(),
        })?;
        if let Some(manager) = replacement.mcp_client_manager() {
            manager.proxy.publish_background_hooks();
        }
        *current = replacement;
        Ok(())
    }
}

impl RuntimeBootstrap {
    pub fn with_worker_stdio(mut self) -> Self {
        self.engine = self.engine.with_worker_stdio();
        self
    }

    pub fn with_execution_worker(
        mut self,
        worker: crate::engine::execution_worker::ExecutionWorkerConfig,
    ) -> Self {
        self.engine = self.engine.with_execution_worker(worker);
        self
    }

    pub fn with_feature_config(
        mut self,
        config: FeatureBootstrapConfig,
    ) -> Result<Self, RuntimeError> {
        if self.engine.heap_enabled() && !config.wasm_modules.is_empty() {
            return Err(RuntimeError::InvalidConfig {
                message: "WASM modules are incompatible with heap persistence".to_string(),
            });
        }
        if config.wasm_stubs.prefix.is_empty() {
            return Err(RuntimeError::InvalidConfig {
                message: "WASM stub prefix cannot be empty".to_string(),
            });
        }

        let mut names = HashSet::new();
        for module in &config.wasm_modules {
            validate_wasm_module_name(&module.name)?;
            if !names.insert(module.name.clone()) {
                return Err(RuntimeError::InvalidConfig {
                    message: format!("duplicate WASM module name: '{}'", module.name),
                });
            }
        }

        self.engine = self
            .engine
            .with_wasm_default_max_bytes(config.wasm_default_max_bytes)
            .with_hardening(config.hardening);
        if !config.wasm_modules.is_empty() {
            self.engine = self
                .engine
                .with_wasm_modules(config.wasm_modules)
                .with_wasm_stub_config(config.wasm_stubs);
        }
        if let Some(text) = config.instructions_override {
            self.engine = self.engine.with_instructions_override(text);
        }
        if let Some(text) = config.run_js_description_override {
            self.engine = self.engine.with_run_js_description_override(text);
        }
        if let Some(source) = config.init_script {
            let js = strip_typescript_types(&source).map_err(|error| RuntimeError::InvalidConfig {
                message: format!("--init-script: {error}"),
            })?;
            tracing::info!("Init script configured ({} bytes)", js.len());
            self.engine = self.engine.with_init_script(js);
        }
        if let Some(source) = config.pre_run_script {
            let js = strip_typescript_types(&source).map_err(|error| RuntimeError::InvalidConfig {
                message: format!("--pre-run-script: {error}"),
            })?;
            tracing::info!("Pre-run script configured ({} bytes)", js.len());
            self.engine = self.engine.with_pre_run_script(js);
        }
        if let Some(url) = config.public_url {
            self.engine = self.engine.with_public_url(url);
        }
        Ok(self)
    }

    pub fn with_policy_config(
        mut self,
        policies: PolicyBootstrapConfig,
        capabilities: CapabilityBootstrapConfig,
    ) -> Result<Self, RuntimeError> {
        use crate::engine::hooks::HookCaps;

        if policies.service.is_some() {
            return Err(RuntimeError::InvalidConfig {
                message: "Supply service hooks before opening stores via build_storage_engine_with_service".into(),
            });
        }
        if policies.wasm.is_some() {
            return Err(RuntimeError::InvalidConfig {
                message: "Supply wasm hooks to WasmReader before loading modules".into(),
            });
        }
        if capabilities.allow_external_modules && policies.modules.is_none() {
            return Err(RuntimeError::InvalidConfig {
                message: "--allow-external-modules requires a modules policy or pre-hook".into(),
            });
        }
        // Missing categories in a replacement revoke the old authority.
        self.engine.clear_policy_config();

        // Per-operation capabilities: which executors apply a hook-mutated
        // input, and which produce a hookable output. Gate-only operations
        // still run pre hooks but fail closed if a hook attempts a mutation.
        const CAPS_GATE_ONLY: HookCaps = HookCaps {
            input_mutation: false,
            post: false,
        };
        const CAPS_FULL: HookCaps = HookCaps {
            input_mutation: true,
            post: true,
        };

        // Nested effects use local policies only, so they cannot recurse through
        // the user hook being evaluated or authorize their own network request.
        fn local(
            config: Option<OperationPolicies>,
            key: &str,
        ) -> Result<Option<Arc<crate::engine::opa::PolicyChain>>, RuntimeError> {
            let Some(config) = config else {
                return Ok(None);
            };
            if !config.pre.is_empty()
                || !config.post.is_empty()
                || !config.stack.is_empty()
                || config.policies.is_empty()
                || config
                    .policies
                    .iter()
                    .any(|p| !p.url.starts_with("file://") && !p.url.starts_with("inline:rego:"))
            {
                return Err(RuntimeError::InvalidConfig {
                    message: format!("{key} needs a nonempty local policies list"),
                });
            }
            crate::engine::opa::build_policy_chain(&config, "", &format!("data.mcp.{key}.allow"))
                .map(|chain| Some(Arc::new(chain)))
                .map_err(|message| RuntimeError::InvalidConfig { message })
        }
        let evaluator = policies
            .evaluator
            .map(|source| {
                use crate::engine::opa::LocalPolicyEvaluator;
                let rule = source.rule.unwrap_or_else(|| "data.mcp.evaluator.allow".into());
                if let Some(rego) = source.url.strip_prefix("inline:rego:") {
                    LocalPolicyEvaluator::from_source("evaluator.rego".into(), rego.into(), rule)
                } else if let Some(path) = source.url.strip_prefix("file://") {
                    LocalPolicyEvaluator::from_file(path, rule)
                } else {
                    return Err(RuntimeError::InvalidConfig {
                        message: "evaluator approval must be local Rego".into(),
                    });
                }
                .map(Arc::new)
                .map_err(|message| RuntimeError::InvalidConfig { message })
            })
            .transpose()?;
        let permissions = crate::engine::hooks::HookPermissions {
            filesystem: local(policies.hook_filesystem, "hook_filesystem")?,
            fetch: local(policies.hook_fetch, "hook_fetch")?,
            evaluator,
        };
        const CAPS_FIXED: HookCaps = HookCaps {
            input_mutation: false,
            post: true,
        };
        self.engine = self
            .engine
            .with_io_hooks(crate::engine::hooks::io::IoHooks {
                runtime: build_op_hooks(
                    &permissions,
                    policies.runtime,
                    "runtime",
                    "mcp/runtime",
                    "data.mcp.runtime.allow",
                    CAPS_FIXED,
                )?,
                timers: build_op_hooks(
                    &permissions,
                    policies.timers,
                    "timers",
                    "mcp/timers",
                    "data.mcp.timers.allow",
                    CAPS_FIXED,
                )?,
                tcp: build_op_hooks(
                    &permissions,
                    policies.tcp,
                    "tcp",
                    "mcp/tcp",
                    "data.mcp.tcp.allow",
                    CAPS_FIXED,
                )?,
                udp: build_op_hooks(
                    &permissions,
                    policies.udp,
                    "udp",
                    "mcp/udp",
                    "data.mcp.udp.allow",
                    CAPS_FIXED,
                )?,
                console: build_op_hooks(
                    &permissions,
                    policies.console,
                    "console",
                    "mcp/console",
                    "data.mcp.console.allow",
                    CAPS_FIXED,
                )?,
                artifacts: build_op_hooks(
                    &permissions,
                    policies.artifacts,
                    "artifacts",
                    "mcp/artifacts",
                    "data.mcp.artifacts.allow",
                    CAPS_FIXED,
                )?,
                entropy: build_op_hooks(
                    &permissions,
                    policies.entropy,
                    "entropy",
                    "mcp/entropy",
                    "data.mcp.entropy.allow",
                    CAPS_FIXED,
                )?,
            });
        let fetch_hooks = build_op_hooks(
            &permissions,
            policies.fetch,
            "fetch",
            "mcp/fetch",
            "data.mcp.fetch.allow",
            CAPS_FULL,
        )?;
        let websocket_hooks = build_op_hooks(
            &permissions,
            policies.websocket,
            "websocket",
            "mcp/websocket",
            "data.mcp.websocket.allow",
            CAPS_FIXED,
        )?;
        let http2_hooks = build_op_hooks(
            &permissions,
            policies.http2,
            "http2",
            "mcp/http2",
            "data.mcp.http2.allow",
            CAPS_FIXED,
        )?;
        let modules_hooks = build_op_hooks(
            &permissions,
            policies.modules,
            "modules",
            "mcp/modules",
            "data.mcp.modules.allow",
            CAPS_FIXED,
        )?;
        let fs_policy = policies
            .filesystem
            .map(|config| -> Result<_, String> {
                let summary = (
                    config.policies.len(),
                    config.pre.len(),
                    config.post.len(),
                    config.stack.len(),
                    config.mode,
                );
                let policy =
                    crate::engine::fs::NonemptyFsPolicy::from_operation_policies(config, permissions.clone())?;
                tracing::info!(
                    "filesystem hook chain: {} policy(ies), {} pre hook(s), {} post hook(s), {} stack layer(s), mode={:?}",
                    summary.0,
                    summary.1,
                    summary.2,
                    summary.3,
                    summary.4
                );
                Ok(policy)
            })
            .transpose()
            .map_err(|message| RuntimeError::InvalidConfig {
                message: format!("failed to build filesystem hook chain: {message}"),
            })?;
        self.engine.skills_hooks = build_op_hooks(
            &permissions,
            policies.skills,
            "skills",
            "mcp/skills",
            "data.mcp.skills.allow",
            CAPS_GATE_ONLY,
        )?;
        let fs_snapshot_hooks = build_op_hooks(
            &permissions,
            policies.fs_snapshot,
            "fs_snapshot",
            "mcp/fs_snapshot",
            "data.mcp.fs_snapshot.allow",
            CAPS_GATE_ONLY,
        )?;
        let mcp_tools_hooks = build_mcp_tools_hooks(&permissions, policies.mcp_tools)?;
        self.mcp_proxy_hooks = mcp::build_proxy_hooks(&permissions, policies.mcp_proxy)?;
        // A registry reload must not retain old proxy grants in the new
        // snapshot, even when the caller removed the policy altogether.
        if let Some(manager) = self.engine.mcp_client_manager() {
            let mut manager = (*manager).clone();
            manager.proxy.replace_hooks(self.mcp_proxy_hooks.clone(), mcp_tools_hooks.is_some());
            manager.proxy.validate_skill_aliases(self.engine.skills_hooks.is_some())?;
            self.engine = self.engine.with_mcp_client_manager(manager);
        }
        let subprocess_hooks = build_op_hooks(
            &permissions,
            policies.subprocess,
            "subprocess",
            "mcp/subprocess",
            "data.mcp.subprocess.allow",
            CAPS_FULL,
        )?;
        let run_js_file_hooks = build_op_hooks(
            &permissions,
            policies.run_js_file,
            "run_js_file",
            "mcp/run_js_file",
            "data.mcp.run_js_file.allow",
            CAPS_FULL,
        )?;
        let oauth = build_op_hooks(
            &permissions,
            policies.oauth,
            "oauth",
            "mcp/oauth",
            "data.mcp.oauth.allow",
            CAPS_FIXED,
        )?;
        let header_rules: Vec<_> = capabilities.fetch_header_rules.into_iter()
            .map(|rule| rule.with_oauth_hooks(oauth.clone()))
            .collect();

        if let Some(chain) = fetch_hooks {
            self.engine = self.engine.with_fetch_config(
                crate::engine::fetch::FetchConfig::new_with_hooks(chain)
                    .with_header_rules(header_rules.clone()),
            );
        }
        // Handshake/per-stream header injection reuses the fetch header rules
        // (the JS WebSocket and http2 APIs cannot read these headers, so
        // injected credentials stay outside the isolate).
        if let Some(chain) = websocket_hooks {
            self.engine = self.engine.with_websocket_config(
                crate::engine::websocket::WebSocketConfig::new_with_hooks(chain)
                    .with_header_rules(header_rules.clone()),
            );
        }
        if let Some(chain) = http2_hooks {
            self.engine = self.engine.with_http2_config(
                crate::engine::http2::Http2Config::new_with_hooks(chain)
                    .with_header_rules(header_rules),
            );
        }
        let fs_config = match (capabilities.filesystem_passthrough, fs_policy) {
            (true, Some(policy)) => Some(crate::engine::fs::FsConfig::new_read_through(policy)),
            (true, None) => {
                return Err(RuntimeError::InvalidConfig {
                    message: "--fs-passthrough requires a non-empty filesystem policy with policies, pre hooks, or a stack hook".to_string(),
                });
            }
            (false, Some(policy)) => Some(crate::engine::fs::FsConfig::new_with_policy(policy)),
            (false, None) if self.engine.fs_enabled() => {
                return Err(RuntimeError::InvalidConfig {
                    message: "filesystem snapshot storage requires a non-empty filesystem policy with policies, pre hooks, or a stack hook".to_string(),
                });
            }
            (false, None) => None,
        };
        if let Some(config) = fs_config {
            self.engine = self.engine.with_fs_config(config);
        }
        if let Some(chain) = fs_snapshot_hooks {
            self.engine = self.engine.with_fs_snapshot_hooks(chain);
        }
        self.engine = self.engine.with_module_loader_config(
            crate::engine::module_loader::ModuleLoaderConfig {
                allow_external: capabilities.allow_external_modules,
                hooks: modules_hooks,

                virtual_modules: None,
                virtual_commonjs_modules: None,
                virtual_files: None,
            },
        );
        if let Some(chain) = subprocess_hooks {
            self.engine = self.engine.with_subprocess_config(
                crate::engine::subprocess::SubprocessConfig::new_with_hooks(chain),
            );
        }
        match capabilities.run_js_file_access {
            RunJsFileAccess::AllowAll | RunJsFileAccess::Policy => {
                let chain = run_js_file_hooks.ok_or_else(|| RuntimeError::InvalidConfig {
                    message: "run_js_file_access=Policy requires a run_js_file policy".to_string(),
                })?;
                self.engine = self.engine.with_run_js_file_policy(
                    crate::engine::run_js_file::RunJsFilePolicy::Policy(chain),
                );
            }
            RunJsFileAccess::Disabled => {
                if let Some(chain) = run_js_file_hooks {
                    self.engine = self.engine.with_run_js_file_policy(
                        crate::engine::run_js_file::RunJsFilePolicy::Policy(chain),
                    );
                }
            }
        }
        if let Some(chain) = mcp_tools_hooks {
            self.engine = self.engine.with_mcp_tools_hooks(chain);
        }
        Ok(self)
    }

    pub async fn with_upstream_mcp_config(
        self,
        servers: Vec<McpServerConfig>,
        stubs: StubConfig,
    ) -> Result<Self, RuntimeError> {
        self.with_upstream_mcp_sources(servers.into_iter().map(Into::into).collect(), stubs)
            .await
    }

    pub async fn with_upstream_mcp_sources(
        mut self,
        sources: Vec<McpSourceConfig>,
        stubs: StubConfig,
    ) -> Result<Self, RuntimeError> {
        if sources.is_empty() {
            return Ok(self);
        }
        if stubs.prefix.is_empty() {
            return Err(RuntimeError::InvalidConfig {
                message: "upstream MCP stub prefix cannot be empty".to_string(),
            });
        }

        let proxy = ProxyConfig::new(
            &sources,
            self.mcp_proxy_hooks.clone(),
            self.engine.service_io.clone(),
            self.engine.mcp_tools_hooks.is_some(),
            self.cluster_node.is_none(),
        )?;
        proxy.validate_skill_aliases(self.engine.skills_hooks.is_some())?;
        let servers: Vec<_> = sources.into_iter().map(|source| source.server).collect();
        let mut names = HashSet::new();
        for server in &servers {
            if !names.insert(server.name.clone()) {
                return Err(RuntimeError::InvalidConfig {
                    message: format!("duplicate MCP server name: '{}'", server.name),
                });
            }
            match &server.transport {
                McpServerTransport::Stdio { command, .. } if command.is_empty() => {
                    return Err(RuntimeError::InvalidConfig {
                        message: format!("stdio MCP server '{}' requires a command", server.name),
                    });
                }
                McpServerTransport::Sse { url } if url.is_empty() => {
                    return Err(RuntimeError::InvalidConfig {
                        message: format!("SSE MCP server '{}' requires a URL", server.name),
                    });
                }
                _ => {}
            }
        }

        let durable = proxy
            .servers()
            .any(|alias| proxy.enabled(alias, "tasks") || proxy.enabled(alias, "events"));
        let shared_pages = self.cluster_node.is_none()
            && (self.storage.dynamodb_table.is_some() || self.storage.sqlite_path.is_some())
            && proxy
                .servers()
                .any(|alias| proxy.enabled(alias, "resources") || proxy.enabled(alias, "prompts"));
        let manager = crate::engine::mcp_client::McpClientManager::connect_with_proxy(
            servers,
            self.engine.service_io.clone(),
            proxy,
        )
            .await
            .map_err(|message| RuntimeError::Initialization {
                message: format!("MCP server connection failed: {message}"),
            })?
            .with_stub_config(stubs);
        // A hook may deny every operation requiring storage. Defer opening
        // it until a request or configured webhook worker needs it.
        if durable || shared_pages {
            use futures::FutureExt;
            let config = self.storage.clone();
            let owner = self.engine.storage_owner.clone();
            let io = self.engine.service_io.clone();
            manager.state().store.defer(shared_pages, Box::new(move || {
                mcp::open_store(config.clone(), owner.clone(), io.clone()).boxed()
            }));
        }
        self.engine = self.engine.with_mcp_client_manager(manager);
        Ok(self)
    }

    pub fn build(self) -> Arc<Engine> {
        Engine::from_engine_with_cluster(self.engine, self.cluster_node)
    }

    pub(crate) fn build_with_runtime(self, tokio_runtime: tokio::runtime::Runtime) -> Arc<Engine> {
        Engine::from_engine_with_tokio_runtime(self.engine, tokio_runtime, self.cluster_node)
    }
}

fn build_mcp_tools_hooks(
    permissions: &crate::engine::hooks::HookPermissions,
    config: Option<OperationPolicies>,
) -> Result<Option<Arc<crate::engine::hooks::HookChain>>, RuntimeError> {
    build_op_hooks(
        permissions,
        config,
        "mcp_tools",
        "mcp/tools",
        "data.mcp.tools.allow",
        crate::engine::hooks::HookCaps { input_mutation: true, post: true },
    )
}

/// Build a hook chain (pre hooks → policies-as-final-pre-hook → post hooks,
/// or a layered stack) for one operation from its parsed config.
pub(crate) fn build_op_hooks(
    permissions: &crate::engine::hooks::HookPermissions,
    policies: Option<OperationPolicies>,
    operation: &str,
    default_remote_path: &str,
    default_local_rule: &str,
    caps: crate::engine::hooks::HookCaps,
) -> Result<Option<Arc<crate::engine::hooks::HookChain>>, RuntimeError> {
    let Some(config) = policies else {
        return Ok(None);
    };
    let chain = crate::engine::hooks::build_hook_chain(
        operation,
        &config,
        default_remote_path,
        default_local_rule,
        caps,
    )
    .and_then(|chain| {
        crate::engine::hooks::HookBuilder::from_chain(chain, caps)
            .permissions(permissions.clone())
            .build()
    })
    .map_err(|message| RuntimeError::InvalidConfig {
        message: format!("failed to build {operation} hook chain: {message}"),
    })?;
    tracing::info!(
        "{} hook chain: {} policy(ies), {} pre hook(s), {} post hook(s), {} stack layer(s), mode={:?}",
        operation,
        config.policies.len(),
        config.pre.len(),
        config.post.len(),
        config.stack.len(),
        config.mode
    );
    Ok(Some(Arc::new(chain)))
}

/// Build a validated fetch header rule from its parts. Exactly one of
/// `static_headers` or `oauth` must be provided.
pub fn fetch_header_rule(
    host: String,
    methods: Vec<String>,
    static_headers: Option<HashMap<String, String>>,
    oauth: Option<OAuthClientCredentialsConfig>,
) -> Result<HeaderRule, RuntimeError> {
    fetch_header_rule_for_origin(host, None, None, methods, static_headers, oauth)
}

/// Build a validated fetch header rule bound to an explicit origin. Missing
/// origin fields use the secure HTTPS default.
pub fn fetch_header_rule_for_origin(
    host: String,
    scheme: Option<String>,
    port: Option<u16>,
    methods: Vec<String>,
    static_headers: Option<HashMap<String, String>>,
    oauth: Option<OAuthClientCredentialsConfig>,
) -> Result<HeaderRule, RuntimeError> {
    let result = match (static_headers, oauth) {
        (Some(_), Some(_)) => {
            return Err(RuntimeError::InvalidConfig {
                message: format!(
                    "fetch header rule for host '{host}' cannot define both static_headers and oauth"
                ),
            });
        }
        (None, None) => {
            return Err(RuntimeError::InvalidConfig {
                message: format!(
                    "fetch header rule for host '{host}' must define static_headers or oauth"
                ),
            });
        }
        (Some(headers), None) => {
            HeaderRule::new(host, methods, HeaderInjection::Static { headers })
        }
        (None, Some(oauth)) => HeaderRule::oauth_client_credentials(host, methods, oauth),
    };
    result
        .and_then(|rule| rule.with_origin(scheme.unwrap_or_else(|| "https".to_string()), port))
        .map_err(|error| RuntimeError::InvalidConfig {
            message: format!("invalid fetch header rule: {error}"),
        })
}

fn validate_wasm_module_name(name: &str) -> Result<(), RuntimeError> {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return Err(RuntimeError::InvalidConfig {
            message: "WASM module name cannot be empty".to_string(),
        });
    };
    if !first.is_ascii_alphabetic() && first != '_' && first != '$' {
        return Err(RuntimeError::InvalidConfig {
            message: format!(
                "WASM module name '{}' must start with a letter, underscore, or dollar sign",
                name
            ),
        });
    }
    if let Some(invalid) = chars.find(|character| {
        !character.is_ascii_alphanumeric() && *character != '_' && *character != '$'
    }) {
        return Err(RuntimeError::InvalidConfig {
            message: format!(
                "WASM module name '{}' contains invalid character '{}'",
                name, invalid
            ),
        });
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub struct StorageBootstrapConfig {
    pub heap_store: StoreKind,
    pub heap_dir: Option<String>,
    pub fs_store: StoreKind,
    pub fs_dir: Option<String>,
    pub fs_labels_db: Option<String>,
    pub s3_bucket: Option<String>,
    pub cache_dir: Option<String>,
    pub session_db_path: String,
    pub dynamodb_table: Option<String>,
    pub sqlite_path: Option<String>,
    pub dynamodb_namespace: String,
    pub http_port: Option<u16>,
    pub execution_db_path: Option<String>,
    pub heap_memory_max_bytes: usize,
    pub execution_timeout_secs: u64,
    pub max_concurrent_executions: usize,
    pub session_id: Option<String>,
    pub session_fork_from: Option<String>,
}

impl StorageBootstrapConfig {
    pub fn heap_enabled(&self) -> bool {
        self.heap_store != StoreKind::None
    }

    pub fn fs_enabled(&self) -> bool {
        self.fs_store != StoreKind::None
    }
}

pub async fn build_storage_engine(
    config: StorageBootstrapConfig,
    cluster_node: Option<Arc<ClusterNode>>,
) -> Result<RuntimeBootstrap> {
    build_storage_engine_with_service(config, cluster_node, Default::default()).await
}

pub async fn build_storage_engine_with_service(
    config: StorageBootstrapConfig,
    cluster_node: Option<Arc<ClusterNode>>,
    service_io: crate::service_io::ServiceIo,
) -> Result<RuntimeBootstrap> {
    build_storage_engine_with_artifact_blobs(config, cluster_node, None, service_io).await
}

pub(crate) async fn build_storage_engine_with_artifact_blobs(
    config: StorageBootstrapConfig,
    cluster_node: Option<Arc<ClusterNode>>,
    artifact_blobs: Option<Arc<dyn mcp_metadata_store::runtime_tree::RuntimeBlobs>>,
    service_io: crate::service_io::ServiceIo,
) -> Result<RuntimeBootstrap> {
    let owner = OwnerStorage::default().with_service_io(service_io.clone());
    build_storage(config, cluster_node, owner, artifact_blobs, service_io).await
}

pub async fn build_storage_engine_for_owner(
    config: StorageBootstrapConfig,
    cluster_node: Option<Arc<ClusterNode>>,
    owner: OwnerStorage,
    service_io: crate::service_io::ServiceIo,
) -> Result<RuntimeBootstrap> {
    build_storage(config, cluster_node, owner, None, service_io).await
}

async fn build_storage(
    mut config: StorageBootstrapConfig,
    cluster_node: Option<Arc<ClusterNode>>,
    owner: OwnerStorage,
    artifact_blobs: Option<Arc<dyn mcp_metadata_store::runtime_tree::RuntimeBlobs>>,
    service_io: crate::service_io::ServiceIo,
) -> Result<RuntimeBootstrap> {
    config.fs_dir = owner.fs_dir(config.fs_store, config.fs_dir.as_deref(), &config.session_db_path);
    config.heap_dir = owner.heap_dir(config.heap_store, config.heap_dir.as_deref());
    config.fs_labels_db = config.fs_labels_db.as_deref().map(|path| owner.local(path));
    config.cache_dir = config.cache_dir.as_deref().map(|path| owner.local(path));
    config.execution_db_path = config.execution_db_path.as_deref().map(|path| owner.local(path));
    config.session_db_path = owner.local(&config.session_db_path);
    if config.sqlite_path.is_some() && (config.dynamodb_table.is_some() || cluster_node.is_some()) {
        bail!("SQLite metadata cannot be combined with DynamoDB metadata or Raft cluster mode");
    }
    if config.dynamodb_table.is_some() && cluster_node.is_some() {
        bail!("DynamoDB metadata and Raft cluster mode cannot be combined");
    }
    initialize_v8();
    let heap_enabled = config.heap_enabled();

    let mut engine = if heap_enabled {
        let heap_storage = build_heap_storage(&config, &owner, &service_io).await?;
        tracing::info!("Heap persistence: ENABLED");
        Engine::new_stateful(
            heap_storage,
            None,
            None,
            config.heap_memory_max_bytes,
            config.execution_timeout_secs,
            config.max_concurrent_executions,
        )
    } else {
        tracing::info!("Heap persistence: disabled");
        Engine::new_stateless(
            config.heap_memory_max_bytes,
            config.execution_timeout_secs,
            config.max_concurrent_executions,
        )
    };

    engine.service_io = service_io.clone();
    engine.storage_owner = owner.clone();
    let cluster_storage = cluster_node.as_ref().map(|node| ClusterStorage::new(node.clone(), owner));
    let engine = attach_session_log(engine, &config, cluster_storage.as_ref(), &service_io).await?;
    let engine = attach_heap_tags(engine, &config, cluster_storage.as_ref(), &service_io).await?;
    let engine = attach_filesystem(engine, &config, cluster_storage.as_ref(), &service_io).await?;
    Ok(RuntimeBootstrap {
        storage: config.clone(),
        mcp_proxy_hooks: None,
        engine: attach_execution_registry(engine, &config, artifact_blobs, &service_io).await?,
        cluster_node,
    })
}

async fn build_heap_storage(
    config: &StorageBootstrapConfig,
    owner: &OwnerStorage,
    service_io: &crate::service_io::ServiceIo,
) -> Result<AnyHeapStorage> {
    use crate::engine::heap_storage::BlobBackendConfig;
    let backend = match config.heap_store {
        StoreKind::S3 => BlobBackendConfig::S3 {
            bucket: config.s3_bucket.clone().ok_or_else(||anyhow!("--heap-store s3 requires --s3-bucket"))?,
            cache_dir: config.cache_dir.as_ref().map(Into::into),
        },
        StoreKind::Dir => BlobBackendConfig::Directory {
            path: config.heap_dir.clone().unwrap_or_else(||"/tmp/mcp-v8-heaps".into()).into(),
        },
        StoreKind::None => bail!("heap storage requested while heap persistence is disabled"),
    };
    backend.build_guarded(owner, service_io, "heap").await.map_err(|e| anyhow!(e))
}

async fn configured_metadata(
    config: &StorageBootstrapConfig,
    domain: &'static str,
    owner: &OwnerStorage,
    service_io: &crate::service_io::ServiceIo,
) -> Result<Option<Arc<dyn mcp_metadata_store::MetadataStore>>> {
    use crate::engine::heap_storage::{StorageGuard, guard_metadata};
    let backend = if config.sqlite_path.is_some() {
        "sqlite"
    } else if config.dynamodb_table.is_some() {
        "dynamodb"
    } else {
        "sled"
    };
    StorageGuard::new(service_io.clone(), backend, domain)
        .check("storageOpen")
        .map_err(|e| anyhow!(e))?;
    if let Some(path) = &config.sqlite_path {
        let path = path.clone();
        let namespace = owner.metadata(domain);
        let store = tokio::task::spawn_blocking(move ||
            mcp_metadata_store::SqliteStore::open(path, &namespace)
        ).await?.map_err(|e| anyhow!(e))?;
        return Ok(Some(guard_metadata(Arc::new(store), service_io.clone(), backend, domain)));
    }
    let Some(table) = &config.dynamodb_table else { return Ok(None); };
    let client = crate::engine::heap_storage::dynamo_client(service_io, domain)
        .await.map_err(|e| anyhow!(e))?;
    let namespace = owner.metadata(&format!("{}/{domain}", config.dynamodb_namespace));
    let store = mcp_metadata_store::DynamoDbStore::new(client, table, &namespace)
        .map_err(|e| anyhow!(e))?;
    let store = guard_metadata(Arc::new(store), service_io.clone(), backend, domain);
    // Probe permissions/table existence now, so an explicit backend fails
    // startup rather than silently falling back to a local store.
    store.get("__probe", b"ready").await.map_err(|e| anyhow!(e))?;
    Ok(Some(store))
}

async fn attach_session_log(
    engine: Engine,
    config: &StorageBootstrapConfig,
    cluster_node: Option<&ClusterStorage>,
    service_io: &crate::service_io::ServiceIo,
) -> Result<Engine> {
    if !config.heap_enabled() && !config.fs_enabled() {
        return Ok(engine);
    }
    let log = match if let Some(store) = configured_metadata(config, "sessions", &engine.storage_owner, service_io).await? {
        Ok(SessionLog::from_store(store).with_service_io(service_io.clone()))
    } else {
        SessionLog::new(&config.session_db_path).map(|store| store.with_sled_service_io(service_io.clone()))
    } {
        Ok(log) => log,
        Err(error) => {
            tracing::warn!(
                "Failed to open session log at {}: {}. Session logging disabled.",
                config.session_db_path,
                error
            );
            return Ok(engine);
        }
    };
    tracing::info!("Session log backend: {}", config.sqlite_path.as_deref().or(config.dynamodb_table.as_deref()).unwrap_or(&config.session_db_path));
    let log = if let Some(cluster_node) = cluster_node {
        tracing::info!("Session log will use Raft cluster for replication");
        log.with_cluster_storage(cluster_node.clone())
    } else {
        log
    };
    if let Some(from) = config.session_fork_from.as_deref() {
        fork_session(&log, from, config.session_id.as_deref()).await?;
    }
    Ok(engine.with_session_log(log))
}

async fn attach_heap_tags(
    engine: Engine,
    config: &StorageBootstrapConfig,
    cluster_node: Option<&ClusterStorage>,
    service_io: &crate::service_io::ServiceIo,
) -> Result<Engine> {
    if !config.heap_enabled() {
        return Ok(engine);
    }
    let path = format!("{}/heap-tags", config.session_db_path);
    match if let Some(store) = configured_metadata(config, "tags", &engine.storage_owner, service_io).await? {
        Ok(HeapTagStore::from_store(store).with_service_io(service_io.clone()))
    } else {
        HeapTagStore::new(&path).map(|store| store.with_sled_service_io(service_io.clone()))
    } {
        Ok(store) => {
            tracing::info!("Heap tag backend: {}", config.sqlite_path.as_deref().or(config.dynamodb_table.as_deref()).unwrap_or(&path));
            let store = if let Some(cluster_node) = cluster_node {
                store.with_cluster_storage(cluster_node.clone())
            } else {
                store
            };
            Ok(engine.with_heap_tag_store(store))
        }
        Err(error) => {
            tracing::warn!(
                "Failed to open heap tag store at {}: {}. Heap tagging disabled.",
                path,
                error
            );
            Ok(engine)
        }
    }
}

async fn attach_filesystem(
    engine: Engine,
    config: &StorageBootstrapConfig,
    cluster_node: Option<&ClusterStorage>,
    service_io: &crate::service_io::ServiceIo,
) -> Result<Engine> {
    if !config.fs_enabled() {
        return Ok(engine);
    }
    let store_dir = config
        .fs_dir
        .clone()
        .unwrap_or_else(|| format!("{}/fs-blobs", config.session_db_path));
    let labels_db = config
        .fs_labels_db
        .clone()
        .unwrap_or_else(|| format!("{}/fs-labels", config.session_db_path));
    use crate::engine::heap_storage::BlobBackendConfig;
    let backend = if config.fs_store == StoreKind::S3 {
        BlobBackendConfig::S3 {
            bucket: config.s3_bucket.clone().ok_or_else(||anyhow!("--fs-store s3 requires --s3-bucket"))?,
            cache_dir: config.cache_dir.as_ref().map(Into::into),
        }
    } else { BlobBackendConfig::Directory { path: store_dir.clone().into() } };
    let backend: Arc<dyn HeapStorage> = Arc::new(
        backend.build_guarded(&engine.storage_owner, service_io, "filesystem")
            .await.map_err(|e| anyhow!(e))?,
    );
    let store = Arc::new(FsStore::new(backend).with_service_io(service_io.clone()));
    match if let Some(store) = configured_metadata(config, "labels", &engine.storage_owner, service_io).await? {
        Ok(LabelStore::from_store(store).with_service_io(service_io.clone()))
    } else {
        LabelStore::new(&labels_db).map(|store| store.with_sled_service_io(service_io.clone()))
    } {
        Ok(labels) => {
            tracing::info!(
                "FS snapshots: ENABLED (blobs at {}, labels at {})",
                store_dir,
                config.sqlite_path.as_deref().or(config.dynamodb_table.as_deref()).unwrap_or(&labels_db)
            );
            let labels = if let Some(cluster_node) = cluster_node {
                tracing::info!("FS label writes will route through the Raft cluster leader");
                labels.with_cluster_storage(cluster_node.clone())
            } else {
                labels
            };
            Ok(engine.with_fs_snapshots(store, Arc::new(labels)))
        }
        Err(error) => {
            tracing::error!(
                "FS snapshots: failed to open label store at {}: {}. Disabled.",
                labels_db,
                error
            );
            Ok(engine)
        }
    }
}

async fn runtime_blobs(
    bucket: Option<String>, directory: std::path::PathBuf, cache_dir: Option<String>, owner: &OwnerStorage,
    service_io: &crate::service_io::ServiceIo,
) -> Result<Arc<dyn mcp_metadata_store::runtime_tree::RuntimeBlobs>, String> {
    use crate::engine::heap_storage::BlobBackendConfig;
    let config = match bucket {
        Some(bucket) => BlobBackendConfig::S3 { bucket, cache_dir: cache_dir.map(Into::into) },
        None => BlobBackendConfig::Directory { path: directory },
    };
    Ok(Arc::new(config.build_guarded(owner, service_io, "runtime").await?))
}

async fn attach_execution_registry(
    engine: Engine,
    config: &StorageBootstrapConfig,
    artifact_blobs: Option<Arc<dyn mcp_metadata_store::runtime_tree::RuntimeBlobs>>,
    service_io: &crate::service_io::ServiceIo,
) -> Result<Engine> {
    let service = service_io.clone();
    let owner = engine.storage_owner.clone();
    let payload_directory = std::path::Path::new(&config.session_db_path).join("runtime-blobs");
    let cache_dir = config.cache_dir.clone();
    if config.sqlite_path.is_some() {
        let store = configured_metadata(config, "runtime", &engine.storage_owner, service_io)
            .await?
            .ok_or_else(|| anyhow!("SQLite runtime metadata backend is unavailable"))?;
        let bucket = config.s3_bucket.clone();
        let remote = mcp_metadata_store::RuntimeStore::from_factory(async move {
            Ok((store, Some(runtime_blobs(bucket, payload_directory, cache_dir, &owner, &service).await?)))
        }).map_err(|error|anyhow!(error))?;
        return Ok(engine.with_execution_registry(Arc::new(ExecutionRegistry::from_runtime(remote).with_service_io(service_io.clone()))));
    }
    if let Some(table) = config.dynamodb_table.clone() {
        let namespace = owner.metadata(&format!("{}/runtime", config.dynamodb_namespace));
        let bucket = config.s3_bucket.clone();
        let remote = mcp_metadata_store::RuntimeStore::from_factory(async move {
            use crate::engine::heap_storage::{StorageGuard, dynamo_client, guard_metadata};
            StorageGuard::new(service.clone(), "dynamodb", "runtime").check("storageOpen")?;
            let client = dynamo_client(&service, "runtime").await?;
            let store = mcp_metadata_store::DynamoDbStore::new(client, table, &namespace)?;
            let store = guard_metadata(Arc::new(store), service.clone(), "dynamodb", "runtime");
            store.get("__probe", b"ready").await?;
            let blobs = Some(runtime_blobs(bucket, payload_directory, cache_dir, &owner, &service).await?);
            Ok((store, blobs))
        }).map_err(|e|anyhow!(e))?;
        return Ok(engine.with_execution_registry(Arc::new(ExecutionRegistry::from_runtime(remote).with_service_io(service_io.clone()))));
    }
    let optional = !config.heap_enabled() && !config.fs_enabled() && config.s3_bucket.is_none();
    if optional && (!service_io.is_configured()
        || (config.execution_db_path.is_none() && config.session_db_path.is_empty()))
    {
        let registry = ExecutionRegistry::in_memory()
            .and_then(|registry| registry.with_local_artifact_blobs(artifact_blobs))
            .map_err(|e| anyhow!(e))?;
        return Ok(engine.with_execution_registry(Arc::new(registry)));
    }
    let path = config
        .execution_db_path
        .clone()
        .unwrap_or_else(|| match config.http_port {
            Some(port) => format!("{}/executions-{}", config.session_db_path, port),
            None => format!("{}/executions", config.session_db_path),
        });
    let bucket = config.s3_bucket.clone();
    // A stateless host can run entirely in memory. In particular, a transport
    // grant does not require (or implicitly grant) a persistent execution DB.
    let registry = match ExecutionRegistry::new_with_service_io(&path, service_io.clone()) {
        Err(e) if optional && e.starts_with("service.storageOpen") => {
            ExecutionRegistry::in_memory()
        }
        Err(e) => Err(format!("{e}. Check whether another engine is using the data directory")),
        Ok(registry) => registry.with_local_blob_factory(async move {
            Ok(Some(runtime_blobs(bucket, payload_directory, cache_dir, &owner, &service).await?))
        }),
    }.and_then(|registry| registry.with_local_artifact_blobs(artifact_blobs))
        .map_err(|e| anyhow!(e))?;
    Ok(engine.with_execution_registry(Arc::new(registry)))
}

async fn fork_session(log: &SessionLog, from: &str, to: Option<&str>) -> Result<()> {
    let to = to.ok_or_else(|| {
        anyhow!("--session-fork-from requires --session-id (the new session to create)")
    })?;
    if from == to {
        bail!("--session-fork-from '{from}' must differ from --session-id '{to}'");
    }
    match log.fork(from, to).await.map_err(|error| anyhow!(error))? {
        ForkOutcome::Forked { heap, fs } => {
            tracing::info!(
                "Forked session '{to}' from '{from}' (heap {}, fs {:?})",
                heap,
                fs
            );
        }
        ForkOutcome::TargetExists => {
            tracing::info!("Session '{to}' already has history; not forking from '{from}'");
        }
        ForkOutcome::SourceEmpty => {
            tracing::warn!(
                "--session-fork-from '{from}' has no session history; '{to}' starts empty"
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(data_dir: &std::path::Path) -> StorageBootstrapConfig {
        StorageBootstrapConfig {
            heap_store: StoreKind::None,
            heap_dir: None,
            fs_store: StoreKind::None,
            fs_dir: None,
            fs_labels_db: None,
            s3_bucket: None,
            cache_dir: None,
            session_db_path: data_dir.to_string_lossy().into_owned(),
            dynamodb_table: None,
            sqlite_path: None,
            dynamodb_namespace: "mcp-v8".into(),
            http_port: None,
            execution_db_path: None,
            heap_memory_max_bytes: 8 * 1024 * 1024,
            execution_timeout_secs: 30,
            max_concurrent_executions: 1,
            session_id: None,
            session_fork_from: None,
        }
    }

    #[tokio::test]
    async fn builds_stateless_registry_without_persistence() {
        let data_dir = tempfile::tempdir().unwrap();
        let library = build_storage_engine(config(data_dir.path()), None)
            .await
            .unwrap()
            .build();
        assert!(!library.session_capable());
        assert!(library.list_executions().is_ok());
    }

    #[tokio::test]
    async fn builds_independent_directory_heap_and_filesystem_axes() {
        let data_dir = tempfile::tempdir().unwrap();
        let mut config = config(data_dir.path());
        config.heap_store = StoreKind::Dir;
        config.heap_dir = Some(data_dir.path().join("heaps").to_string_lossy().into_owned());
        config.fs_store = StoreKind::Dir;
        let library = build_storage_engine_with_service(config, None, crate::service_io::ServiceIo::for_tests())
            .await
            .unwrap()
            .with_policy_config(
                PolicyBootstrapConfig {
                    filesystem: Some(deny_all_filesystem_policy(data_dir.path())),
                    ..PolicyBootstrapConfig::default()
                },
                CapabilityBootstrapConfig::default(),
            )
            .unwrap()
            .build();
        assert!(library.heap_enabled());
        assert!(library.fs_enabled());
        assert!(library.host_filesystem_enabled());
        assert!(library.session_capable());
    }

    async fn configure_filesystem(
        data_dir: &std::path::Path,
        fs_store: StoreKind,
        filesystem: Option<OperationPolicies>,
        passthrough: bool,
    ) -> Result<RuntimeBootstrap, RuntimeError> {
        let mut storage = config(data_dir);
        storage.fs_store = fs_store;
        if fs_store == StoreKind::Dir {
            storage.fs_dir = Some(data_dir.join("fs-blobs").to_string_lossy().into_owned());
        }
        build_storage_engine_with_service(storage, None, crate::service_io::ServiceIo::for_tests())
            .await
            .unwrap()
            .with_policy_config(
                PolicyBootstrapConfig {
                    filesystem,
                    ..PolicyBootstrapConfig::default()
                },
                CapabilityBootstrapConfig {
                    filesystem_passthrough: passthrough,
                    ..CapabilityBootstrapConfig::default()
                },
            )
    }

    fn deny_all_filesystem_policy(data_dir: &std::path::Path) -> OperationPolicies {
        let policy = data_dir.join("filesystem.rego");
        std::fs::write(
            &policy,
            "package mcp.filesystem\ndefault allow = false\n",
        )
        .unwrap();
        serde_json::from_value(serde_json::json!({
            "policies": [{"url": format!("file://{}", policy.display())}]
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn filesystem_off_starts_without_policy_for_stateless_and_heap_only_engines() {
        for heap_store in [StoreKind::None, StoreKind::Dir] {
            let data_dir = tempfile::tempdir().unwrap();
            let mut storage = config(data_dir.path());
            storage.heap_store = heap_store;
            if heap_store == StoreKind::Dir {
                storage.heap_dir = Some(data_dir.path().join("heaps").to_string_lossy().into_owned());
            }
            let library = build_storage_engine_with_service(storage, None, crate::service_io::ServiceIo::for_tests())
                .await
                .unwrap()
                .with_policy_config(
                    PolicyBootstrapConfig::default(),
                    CapabilityBootstrapConfig::default(),
                )
                .unwrap()
                .build();

            assert_eq!(library.heap_enabled(), heap_store == StoreKind::Dir);
            assert!(!library.fs_enabled());
            assert!(!library.host_filesystem_enabled());
        }
    }

    #[tokio::test]
    async fn filesystem_snapshots_require_real_authority_without_passthrough() {
        let empty = || OperationPolicies::default();
        let executor_only =
            || serde_json::from_value(serde_json::json!({"stack": ["@execute"]})).unwrap();

        for (name, policy) in [
            ("missing", None),
            ("empty", Some(empty())),
            ("executor-only", Some(executor_only())),
        ] {
            let data_dir = tempfile::tempdir().unwrap();
            let result =
                configure_filesystem(data_dir.path(), StoreKind::Dir, policy, false).await;
            let error = match result {
                Ok(_) => panic!("{name} filesystem authority must be rejected for snapshots"),
                Err(error) => error,
            };
            assert!(
                error
                    .to_string()
                    .contains("requires a non-empty filesystem policy")
                    || error.to_string().contains("must declare policies"),
                "{name}: {error}"
            );
        }

        let data_dir = tempfile::tempdir().unwrap();
        let library = configure_filesystem(
            data_dir.path(),
            StoreKind::Dir,
            Some(deny_all_filesystem_policy(data_dir.path())),
            false,
        )
        .await
        .unwrap()
        .build();
        assert!(library.fs_enabled());
        assert!(library.host_filesystem_enabled());
    }

    #[tokio::test]
    async fn filesystem_passthrough_requires_real_authority_with_or_without_snapshots() {
        let empty = || OperationPolicies::default();
        let executor_only =
            || serde_json::from_value(serde_json::json!({"stack": ["@execute"]})).unwrap();
        for store in [StoreKind::None, StoreKind::Dir] {
            for (name, policy) in [
                ("missing", None),
                ("empty", Some(empty())),
                ("executor-only", Some(executor_only())),
            ] {
                let data_dir = tempfile::tempdir().unwrap();
                let result = configure_filesystem(data_dir.path(), store, policy, true).await;
                let error = match result {
                    Ok(_) => panic!("{name} filesystem authority must be rejected for {store}"),
                    Err(error) => error,
                };
                assert!(
                    error
                        .to_string()
                        .contains("requires a non-empty filesystem policy")
                        || error.to_string().contains("must declare policies"),
                    "{name} for {store}: {error}"
                );
            }

            let data_dir = tempfile::tempdir().unwrap();
            let library = configure_filesystem(
                data_dir.path(),
                store,
                Some(deny_all_filesystem_policy(data_dir.path())),
                true,
            )
            .await
            .unwrap()
            .build();
            assert!(library.host_filesystem_enabled());
            assert_eq!(library.fs_enabled(), store == StoreKind::Dir);
        }
    }

    #[tokio::test]
    async fn rejects_missing_s3_bucket_for_either_axis() {
        let data_dir = tempfile::tempdir().unwrap();
        let mut heap = config(data_dir.path());
        heap.heap_store = StoreKind::S3;
        assert!(build_storage_engine_with_service(heap, None, crate::service_io::ServiceIo::for_tests()).await.is_err());

        let mut fs = config(data_dir.path());
        fs.fs_store = StoreKind::S3;
        assert!(build_storage_engine_with_service(fs, None, crate::service_io::ServiceIo::for_tests()).await.is_err());
    }

    #[tokio::test]
    async fn configured_io_requires_a_possible_grant_at_startup() {
        let dir = tempfile::tempdir().unwrap();
        let base = build_storage_engine(config(dir.path()), None)
            .await
            .unwrap();
        let registry = RuntimeRegistry::new(base, Default::default(), Default::default()).unwrap();
        let original = registry.snapshot();
        for op in [
            "runtime",
            "timers",
            "tcp",
            "udp",
            "console",
            "artifacts",
            "entropy",
            "oauth",
            "fetch",
            "websocket",
            "http2",
            "modules",
            "filesystem",
            "fs_snapshot",
            "mcp_tools",
            "subprocess",
            "run_js_file",
            "hook_filesystem",
            "hook_fetch",
        ] {
            for invalid in [
                serde_json::json!({}),
                serde_json::json!({"policies": [], "pre": []}),
                serde_json::json!({"post": [{"url": "inline:rego:package test\npost := true"}]}),
                serde_json::json!({"stack": ["@execute"]}),
            ] {
                let policies = serde_json::from_value(serde_json::json!({(op): invalid})).unwrap();
                let error = registry.reload(policies, Default::default()).unwrap_err();
                assert!(error.to_string().contains(op), "{op} {invalid}: {error}");
                assert!(Arc::ptr_eq(&original, &registry.snapshot()));
            }
        }
        let external = CapabilityBootstrapConfig {
            allow_external_modules: true,
            ..Default::default()
        };
        assert!(registry.reload(Default::default(), external).is_err());
        let modules = serde_json::from_value(serde_json::json!({
            "modules": {"policies": [{"url": "inline:rego:package mcp.modules\ndefault allow = false"}]}
        })).unwrap();
        registry
            .reload(
                modules,
                CapabilityBootstrapConfig {
                    allow_external_modules: true,
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(WasmReader::new(Some(OperationPolicies::default())).is_err());
    }

    #[tokio::test]
    async fn mcp_tools_requires_pre_dispatch_authority() {
        assert!(
            build_mcp_tools_hooks(&Default::default(), None)
                .unwrap()
                .is_none()
        );
        for config in [
            r#"{}"#,
            r#"{"post":[{"url":"https://policy.example/mcp/post"}]}"#,
            r#"{"stack":["@execute"]}"#,
        ] {
            let config = serde_json::from_str(config).unwrap();
            assert!(build_mcp_tools_hooks(&Default::default(), Some(config)).is_err());
        }

        let dir = tempfile::tempdir().unwrap();
        let executor = dir.path().join("executor.js");
        std::fs::write(&executor, "function handle(input) { return {}; }").unwrap();
        let virtual_only = serde_json::from_value(serde_json::json!({
            "stack": [{"execute": {"url": format!("file://{}", executor.display())}}]
        })).unwrap();
        assert!(build_mcp_tools_hooks(&Default::default(), Some(virtual_only)).is_err());

        for config in [
            r#"{"pre":[{"url":"https://policy.example/mcp/pre"}]}"#,
            r#"{"policies":[{"url":"https://policy.example/mcp"}]}"#,
            r#"{"stack":[{"url":"https://policy.example/mcp/layer"},"@execute"]}"#,
        ] {
            let config = serde_json::from_str(config).unwrap();
            assert!(
                build_mcp_tools_hooks(&Default::default(), Some(config))
                    .unwrap()
                    .is_some()
            );
        }
    }
    #[tokio::test]
    async fn runtime_reload_replaces_all_chains_and_preserves_old_attempts() {
        let dir = tempfile::tempdir().unwrap();
        let base = build_storage_engine(config(dir.path()), None).await.unwrap();
        let policy = |source: &str| serde_json::from_value::<PolicyBootstrapConfig>(
            serde_json::json!({"console":{"pre":[{"url":source}]}})
        ).unwrap();
        let registry = RuntimeRegistry::new(base, policy("inline:js:function pre() {return {allow:true}}"), Default::default()).unwrap();
        let old = registry.snapshot();
        for invalid in ["inline:js:invalid !", "inline:js:fs.writeFile('x','y'); function pre() {}", "inline:rego:not valid"] {
            assert!(registry.reload(policy(invalid), Default::default()).is_err());
            assert!(Arc::ptr_eq(&old, &registry.snapshot()));
        }
        registry.reload(Default::default(), Default::default()).unwrap();
        assert!(!Arc::ptr_eq(&old, &registry.snapshot()));
        for (engine, allowed) in [(old,true), (registry.snapshot(),false)] {
            let result = engine.call_tool_async("run_js".into(), r#"{"code":"console.log(42)"}"#.into(), None, None).await.unwrap();
            let value: serde_json::Value = serde_json::from_str(&result).unwrap();
            assert_eq!(value["output"] == "42", allowed, "{result}");
        }
    }

}
