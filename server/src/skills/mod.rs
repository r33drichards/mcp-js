//! Public MCP Skills catalog. One instance per deployment owner, shared by
//! public services only. A request constructs its own authorized view.
mod author;
pub use author::tools;
mod index;
mod snapshot;
mod view;
mod yaml;

use crate::config::SkillsConfig;
use crate::engine::{
    Engine,
    fs_labels::{self, CaId},
    hooks::PreOutcome,
    parse_ca_hex,
};
use crate::service_io::ServiceIo;
use crate::session::AuthenticatedPrincipal;
use anyhow::{Result, ensure};
use index::{Index, check_path};
use rmcp::{ErrorData, RoleServer, model::ProtocolVersion, service::RequestContext};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc};
use tokio::sync::{Mutex, Semaphore};

const MANAGED_ROOT: &str = "/work/skills";
const REVISION: &str = "io.github.r33drichards.mcp-js/revision";

/// URI authorities owned by the local Skills catalog.
pub(crate) fn reserved_alias(alias: &str) -> bool {
    matches!(alias, "host" | "fs" | "agent")
}

impl SkillsConfig {
    pub(crate) fn validate(&self, http: bool, authenticated: bool) -> Result<()> {
        ensure!(
            self.host_dir.is_some() || self.snapshot.is_some() || self.agent.is_some(),
            "skills needs at least one source"
        );
        if let Some(path) = &self.host_dir {
            ensure!(
                !path.trim().is_empty() && !path.split('/').any(|s| s == ".."),
                "invalid skills.host_dir"
            );
        }
        if let Some(snapshot) = &self.snapshot {
            ensure!(
                snapshot.root.starts_with('/'),
                "skills.snapshot.root must be absolute"
            );
            check_path(&snapshot.root[1..])?;
            ensure!(
                snapshot.label.is_some() != snapshot.ca_id.is_some(),
                "skills.snapshot needs exactly one of label and ca_id"
            );
            if let Some(label) = &snapshot.label {
                ensure!(
                    !label.trim().is_empty()
                        && !fs_labels::reserved(label)
                        && !label.contains('\0'),
                    "invalid or reserved skill label"
                );
            }
            if let Some(id) = &snapshot.ca_id {
                ensure!(
                    parse_ca_hex(id).is_some(),
                    "skills.snapshot.ca_id must be 64 hex digits"
                );
            }
        }
        if let Some(agent) = &self.agent {
            ensure!(
                (1..=64).contains(&agent.id.len())
                    && agent.id.as_bytes()[0].is_ascii_alphanumeric()
                    && agent
                        .id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
                "invalid skills.agent.id"
            );
            ensure!(
                !http || !agent.allow_edits || authenticated,
                "HTTP skill edits require the verified deployment owner (--jwks-url)"
            );
        }
        Ok(())
    }
}

struct Source {
    kind: &'static str,
    prefix: String,
    root: String,
    label: Option<String>,
    pinned: Option<CaId>,
    host: Option<Arc<Index>>,
    // Owner, namespace and subtree are fixed by this Source. Keep at most
    // one immutable head / caller pair per source.
    cache: Mutex<Option<snapshot::Cached>>,
}

impl Source {
    fn new(kind: &'static str, root: String) -> Self {
        Self {
            kind,
            root,
            prefix: format!("skill://{kind}"),
            label: None,
            pinned: None,
            host: None,
            cache: Mutex::new(None),
        }
    }
    fn contains(&self, uri: &str) -> bool {
        uri == self.prefix
            || uri
                .strip_prefix(&self.prefix)
                .is_some_and(|s| s.starts_with('/'))
    }
}

pub struct Catalog {
    engine: Arc<Engine>,
    sources: Vec<Source>,
    http: bool,
    edits: bool,
    scans: Semaphore,
    cursor_key: [u8; 32],
}

pub(crate) struct Caller {
    principal: Value,
    headers: Value,
    session: Option<String>,
    fingerprint: blake3::Hash,
    trusted: bool,
}

impl Catalog {
    pub async fn open(
        config: SkillsConfig,
        engine: Arc<Engine>,
        service: ServiceIo,
        http: bool,
    ) -> Result<Arc<Self>> {
        ensure!(
            engine
                .skills_hooks
                .as_ref()
                .is_some_and(|h| h.has_pre_authorizer()),
            "skills requires an authorizing policy"
        );
        if config.snapshot.is_some() || config.agent.is_some() {
            ensure!(
                engine.has_snapshot_policy()
                    && engine.skill_fs_config().is_some()
                    && engine.fs_store().is_some()
                    && engine.label_store().is_some(),
                "Skills require snapshot storage and authorizing filesystem and fs_snapshot policies"
            );
        }
        service
            .check("runtime.entropy", json!({"purpose":"skills.cursor"}))
            .map_err(anyhow::Error::msg)?;
        let mut sources = vec![];
        if let Some(root) = config.host_dir {
            let mut source = Source::new("host", root.clone());
            let index = tokio::task::spawn_blocking(move || index::host(&root, &service)).await??;
            source.host = Some(Arc::new(index));
            sources.push(source);
        }
        if let Some(snapshot) = config.snapshot {
            let mut source = Source::new("fs", snapshot.root);
            source.label = snapshot.label;
            source.pinned = snapshot.ca_id.as_deref().and_then(parse_ca_hex);
            if let Some(id) = source.pinned {
                engine.fs_store().unwrap().gc_roots.write().await.insert(id);
            }
            sources.push(source);
        }
        let edits = config.agent.as_ref().is_some_and(|agent| agent.allow_edits);
        if let Some(agent) = config.agent {
            let mut source = Source::new("agent", MANAGED_ROOT.into());
            source.prefix = format!("skill://agent/{}", agent.id);
            source.label = Some(format!("{}{}", fs_labels::SKILL_PREFIX, agent.id));
            sources.push(source);
        }
        Ok(Arc::new(Self {
            engine,
            sources,
            http,
            edits,
            scans: Semaphore::new(4),
            cursor_key: rand::random(),
        }))
    }

    pub(crate) fn caller(
        &self,
        context: &RequestContext<RoleServer>,
        session: Option<&str>,
    ) -> Result<Caller, ErrorData> {
        if context.meta.protocol_version() != Some(ProtocolVersion::V_2026_07_28)
            || context.meta.client_info().is_none()
            || context.meta.client_capabilities().is_none()
        {
            return Err(ErrorData::invalid_params(
                "Skills require 2026-07-28 request _meta with clientInfo and clientCapabilities",
                None,
            ));
        }
        // Never reuse initialize headers for authorization. Sessionless requests
        // carry their own HTTP parts, including the verifier's extension.
        let parts = context.extensions.get::<axum::http::request::Parts>();
        if self.http != parts.is_some() {
            return Err(invalid());
        }
        let principal = parts.and_then(|p| p.extensions.get::<AuthenticatedPrincipal>());
        let trusted = !self.http || principal.is_some();
        let principal = match principal {
            Some(p) => json!({"issuer":p.issuer(), "subject":p.subject()}),
            None if !self.http => json!({"transport":"stdio"}),
            None => Value::Null,
        };
        let mut headers = BTreeMap::new();
        if let Some(parts) = parts {
            for (name, value) in &parts.headers {
                if let Some(key) = name.as_str().strip_prefix("x-mcp-") {
                    headers.insert(key, value.to_str().map_err(|_| invalid())?);
                }
            }
        }
        let session = headers
            .get("session-id")
            .copied()
            .or(session)
            .map(str::to_owned);
        let fingerprint = blake3::keyed_hash(
            &self.cursor_key,
            &serde_json::to_vec(&(&principal, &headers, &session, context.meta.client_info()))
                .map_err(internal)?,
        );
        Ok(Caller {
            principal,
            headers: json!(headers),
            session,
            fingerprint,
            trusted,
        })
    }

    async fn allowed(
        &self,
        caller: &Caller,
        source: &Source,
        operation: &str,
        uri: &str,
    ) -> Result<bool> {
        let hooks = self.engine.skills_hooks.as_ref().expect("validated policy");
        let input = json!({"operation":operation, "source":source.kind, "uri":uri, "label":source.label,
            "principal":caller.principal, "session_id":caller.session, "mcp_headers":caller.headers});
        if hooks.has_stack() {
            return Ok(hooks.run_stack_gate(input, |_| Ok(())).await.is_ok());
        }
        Ok(matches!(
            hooks.run_pre(input).await.map_err(anyhow::Error::msg)?,
            PreOutcome::Allow(_)
        ))
    }
}

// A revision commits to the sorted manifest, including each file URI and
// digest. The label head is still the CAS token for publishing the whole FS.
fn revision(uri: &str, resources: &rmcp::model::SkillResources) -> String {
    let manifest = serde_json::to_vec(&(uri, resources)).expect("serializable skill manifest");
    blake3::hash(&manifest).to_hex().to_string()
}

fn invalid() -> ErrorData {
    ErrorData::invalid_params(
        "Unknown or inaccessible skill resource, wrong resource kind or invalid cursor",
        None,
    )
}

fn internal<E>(_: E) -> ErrorData {
    ErrorData::internal_error("Could not load the skill catalog", None)
}
