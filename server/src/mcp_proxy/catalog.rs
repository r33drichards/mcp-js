//! Catalog traversal and short-lived cursors. State lives on the manager, not
//! the HTTP request. A reconnection changes the generation and invalidates
//! outstanding positions without ever submitting them to the replacement.
use super::*;
use std::collections::HashMap;
use uuid::Uuid;

const CURSOR_TTL: Duration = Duration::from_secs(300);
const MAX_CURSORS: usize = 4096;
const MAX_OPAQUE_BYTES: usize = 8192;
const MAX_INLINE_PAGES: usize = 64;

#[derive(Clone, Eq, PartialEq, Serialize)]
struct Scope {
    caller: Caller,
    method: &'static str,
    target: Option<String>,
    directory: Option<String>,
    catalog: Vec<(String, u64, String)>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Position {
    alias: String,
    cursor: String,
}

struct Handle {
    scope: Scope,
    position: Position,
    expires: Instant,
}

#[derive(Default)]
pub(super) struct Cursors(Mutex<HashMap<String, Handle>>);

impl std::fmt::Debug for Cursors {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cursors")
            .field("count", &self.0.lock().unwrap().len())
            .finish()
    }
}

fn bad_cursor() -> ErrorData {
    ErrorData::invalid_params("Invalid or expired MCP proxy cursor", None)
}

impl Cursors {
    pub(super) fn invalidate(&self, alias: &str) {
        self.0
            .lock()
            .unwrap()
            .retain(|_, h| !h.scope.catalog.iter().any(|(source, ..)| source == alias));
    }
    fn save(&self, scope: Scope, position: Position) -> Result<String, ErrorData> {
        let now = Instant::now();
        let mut handles = self.0.lock().unwrap();
        handles.retain(|_, h| h.expires > now);
        if handles.len() >= MAX_CURSORS {
            return Err(ErrorData::internal_error(
                "MCP cursor capacity reached",
                None,
            ));
        }
        let id = Uuid::new_v4().to_string();
        handles.insert(
            id.clone(),
            Handle {
                scope,
                position,
                expires: now + CURSOR_TTL,
            },
        );
        Ok(id)
    }

    fn resume(&self, scope: &Scope, id: &str) -> Result<Position, ErrorData> {
        let mut handles = self.0.lock().unwrap();
        let handle = handles.get(id).ok_or_else(bad_cursor)?;
        if handle.expires <= Instant::now() {
            handles.remove(id);
            return Err(bad_cursor());
        }
        if handle.scope != *scope {
            return Err(bad_cursor());
        }
        Ok(handle.position.clone())
    }
}

const REVISIONS: &str = "mcp-proxy-catalog-v1";
const REVISION: &[u8] = b"revision";

/// Single-process stdio and JS handles deliberately stay in memory. Only
/// authenticated HTTP page positions can move between shared-store replicas.
/// A deployment-wide revision invalidates old pages on catalog changes even
/// if the next request lands on a different replica.
struct Pages<'a> {
    state: &'a ProxyState,
    portable: tokio::sync::OnceCell<Option<positions::Positions>>,
    scope: Scope,
}

impl<'a> Pages<'a> {
    fn new(state: &'a ProxyState, scope: Scope) -> Self {
        Self {
            state,
            portable: Default::default(),
            scope,
        }
    }

    /// Single-page requests and denied methods need no storage. Pin the
    /// revision across a resume and the next outgoing continuation.
    async fn cipher(&self) -> Result<Option<&positions::Positions>, ErrorData> {
        let scope = &self.scope;
        let cipher = self
            .portable
            .get_or_try_init(|| async {
                if scope.caller.transport != Transport::Http
                    || scope.caller.subject.is_none()
                    || scope.caller.execution_id.is_some()
                    || scope.catalog.is_empty()
                {
                    return Ok::<_, ErrorData>(None);
                }
                let Some(store) = self.state.store.shared().await? else {
                    return Ok(None);
                };
                let revision = store
                    .get(REVISIONS, REVISION)
                    .await
                    .map_err(|_| unavailable())?;
                let cipher = positions::Positions::for_scope(
                    store.as_ref(),
                    json!(["catalog", scope, revision]),
                )
                .await?;
                Ok(Some(cipher))
            })
            .await?;
        Ok(cipher.as_ref())
    }

    async fn save(self, position: Position) -> Result<String, ErrorData> {
        let Some(cipher) = self.cipher().await? else {
            return self.state.cursors.save(self.scope, position);
        };
        let expires = chrono::Utc::now().timestamp() + CURSOR_TTL.as_secs() as i64;
        cipher.seal(serde_json::to_string(&(expires, position)).map_err(|_| bad_cursor())?)
    }

    async fn resume(&self, id: &str) -> Result<Position, ErrorData> {
        let Some(cipher) = self.cipher().await? else {
            return self.state.cursors.resume(&self.scope, id);
        };
        let clear = cipher.open(id).map_err(|_| bad_cursor())?;
        let (expires, position): (i64, Position) =
            serde_json::from_str(&clear).map_err(|_| bad_cursor())?;
        if expires <= chrono::Utc::now().timestamp() {
            return Err(bad_cursor());
        }
        Ok(position)
    }
}

pub(super) async fn invalidate(state: &ProxyState, alias: &str) -> Result<(), ErrorData> {
    state.cursors.invalidate(alias);
    if let Some(store) = state.store.shared().await? {
        store
            .put(mcp_metadata_store::Write::new(
                REVISIONS,
                REVISION,
                Uuid::new_v4().into_bytes(),
            ))
            .await
            .map_err(|_| unavailable())?;
    }
    Ok(())
}

/// The SDK's list result types have separate concrete fields. Keep one
/// traversal algorithm and use typed per-method adapters at the I/O boundary.
pub(crate) trait Catalog: Sized + Serialize + Send {
    const METHOD: &'static str;
    type Item: Send + Serialize;
    fn finish(items: Vec<Self::Item>, cursor: Option<String>) -> Self;
    fn fetch(
        route: &Route<'_>,
        cursor: Option<String>,
    ) -> impl Future<Output = Result<(Vec<Self::Item>, Option<String>), ErrorData>> + Send;
}

macro_rules! catalog {
    ($result:ty, $method:literal, $call:ident, $items:ident: $item:ty, $map:ident) => {
        impl Catalog for $result {
            const METHOD: &'static str = $method;
            type Item = $item;

            fn finish(items: Vec<$item>, cursor: Option<String>) -> Self {
                let mut result = Self::with_all_items(items)
                    .with_ttl_ms(0)
                    .with_cache_scope(CacheScope::Private);
                result.next_cursor = cursor;
                result
            }

            async fn fetch(
                route: &Route<'_>,
                cursor: Option<String>,
            ) -> Result<(Vec<Self::Item>, Option<String>), ErrorData> {
                let params = PaginatedRequestParams::default().with_cursor(cursor);
                let mut result = route
                    .source
                    .peer
                    .$call(Some(params))
                    .await
                    .map_err(upstream)?;
                bounded(&result, MAX_RESPONSE_BYTES)?;
                route.mapper().$map(&mut result.$items).await;
                Ok((result.$items, result.next_cursor))
            }
        }
    };
}
catalog!(ListResourcesResult, "resources/list", list_resources, resources: Resource, resources);
catalog!(ListResourceTemplatesResult, "resources/templates/list", list_resource_templates, resource_templates: ResourceTemplate, templates);
catalog!(ListSkillsResult, "skills/list", list_skills, skills: Skill, skills);
catalog!(ListPromptsResult, "prompts/list", list_prompts, prompts: Prompt, prompts);

impl Router<'_> {
    pub(crate) async fn list<T: Catalog>(
        &self,
        request: Option<PaginatedRequestParams>,
        mut items: Vec<T::Item>,
    ) -> Result<T, ErrorData> {
        bounded(&request, MAX_REQUEST_BYTES)?;
        let method = T::METHOD;
        let sources: Vec<_> = if let Some(alias) = self.target {
            vec![self.route(alias, method)?]
        } else {
            self.manager
                .proxy()
                .servers()
                .filter_map(|alias| self.route(alias, method).ok())
                .collect()
        };
        let scope = Scope {
            caller: self.caller.clone(),
            target: self.target.map(str::to_owned),
            method,
            directory: None,
            catalog: sources
                .iter()
                .map(|s| {
                    (
                        s.alias.to_owned(),
                        s.source.generation,
                        s.source.identity.clone(),
                    )
                })
                .collect(),
        };
        let cursors = Pages::new(self.manager.state(), scope);
        let mut position = match request.and_then(|p| p.cursor) {
            Some(id) => Some(cursors.resume(&id).await?),
            None => None,
        };
        if position.is_some() {
            items.clear();
        }
        if sources.is_empty() && !matches!(method, "resources/list" | "resources/templates/list") {
            return Err(unavailable());
        }

        let mut pages = 0;
        for route in sources {
            if position.as_ref().is_some_and(|p| p.alias != route.alias) {
                continue;
            }
            let mut next = position.take().map(|p| p.cursor);
            loop {
                if let Err(err) = route.check(method, None, None).await {
                    // Omit an invisible contributor. A selected source or an
                    // outstanding continuation must instead fail explicitly.
                    if self.target.is_some() || next.is_some() {
                        return Err(err);
                    }
                    break;
                }
                pages += 1;
                if pages > MAX_INLINE_PAGES {
                    return Err(ErrorData::internal_error(
                        "MCP catalog page limit exceeded",
                        None,
                    ));
                }
                route.approve(method, next.is_some()).await?;
                let (page, cursor) = T::fetch(&route, next.take()).await?;
                items.extend(page);
                bounded(&items, MAX_RESPONSE_BYTES)?;
                let Some(cursor) = cursor else { break };
                if cursor.len() > MAX_OPAQUE_BYTES {
                    return Err(bad_cursor());
                }
                if self.caller.can_resume() {
                    let id = cursors
                        .save(Position {
                            alias: route.alias.to_owned(),
                            cursor,
                        })
                        .await?;
                    return Ok(T::finish(items, Some(id)));
                }
                // Anonymous HTTP has no cross-request owner. Finish bounded
                // catalogs inline without creating a transferable handle.
                next = Some(cursor);
            }
        }
        Ok(T::finish(items, None))
    }

    pub(crate) async fn directory(
        &self,
        request: ReadResourceDirectoryRequestParams,
    ) -> Result<ReadResourceDirectoryResult, ErrorData> {
        const METHOD: &str = "resources/directory/read";
        if !capabilities(Some(self.manager), self.modern, false).supports_directory_read() {
            return Err(unavailable());
        }
        bounded(&request, MAX_REQUEST_BYTES)?;
        let (alias, uri) = self.identifier(&request.uri, false, false)?;
        let route = self.route(alias, METHOD)?;
        let scope = Scope {
            caller: self.caller.clone(),
            method: METHOD,
            target: Some(alias.to_owned()),
            directory: Some(uri.clone()),
            catalog: vec![(
                alias.to_owned(),
                route.source.generation,
                route.source.identity.clone(),
            )],
        };
        let cursors = Pages::new(self.manager.state(), scope);
        let mut next = match request.cursor {
            Some(id) => Some(cursors.resume(&id).await?.cursor),
            None => None,
        };
        let mut items = Vec::new();
        for _ in 0..MAX_INLINE_PAGES {
            route.check(METHOD, Some(&uri), None).await?;
            route.check("resources/read", Some(&uri), None).await?;
            route.approve(METHOD, next.is_some()).await?;
            let mut params = ReadResourceDirectoryRequestParams::new(&uri);
            params.cursor = next.take();
            let mut page = route
                .source
                .peer
                .read_resource_directory(params)
                .await
                .map_err(upstream)?;
            bounded(&page, MAX_RESPONSE_BYTES)?;
            route.mapper().directory(&uri, &mut page.resources).await;
            items.extend(page.resources);
            bounded(&items, MAX_RESPONSE_BYTES)?;
            let Some(cursor) = page.next_cursor else {
                return Ok(ListResourcesResult::finish(items, None));
            };
            if cursor.len() > MAX_OPAQUE_BYTES {
                return Err(bad_cursor());
            }
            if self.caller.can_resume() {
                let id = cursors
                    .save(Position {
                        alias: alias.to_owned(),
                        cursor,
                    })
                    .await?;
                return Ok(ListResourcesResult::finish(items, Some(id)));
            }
            next = Some(cursor);
        }
        Err(ErrorData::internal_error(
            "MCP directory page limit exceeded",
            None,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope() -> Scope {
        Scope {
            caller: Caller {
                transport: Transport::Http,
                issuer: Some("example".into()),
                subject: Some("reader".into()),
                execution_id: None,
                app_source: None,
            },
            method: "resources/directory/read",
            target: Some("east".into()),
            directory: Some("skill://review/".into()),
            catalog: vec![("east".into(), 1, "source".into())],
        }
    }

    #[tokio::test(start_paused = true)]
    async fn empty_positions_are_bound_to_every_scope_field_and_expire() {
        let cursors = Cursors::default();
        let id = cursors
            .save(
                scope(),
                Position {
                    alias: "east".into(),
                    cursor: String::new(),
                },
            )
            .unwrap();
        let mut changes = vec![scope(); 7];
        changes[0].caller.subject = Some("other".into());
        changes[1].caller.issuer = Some("another".into());
        changes[2].caller.execution_id = Some("guest".into());
        changes[3].method = "resources/list";
        changes[4].directory = Some("skill://review/references/".into());
        changes[5].target = Some("west".into());
        changes[6].catalog[0].1 += 1;
        for changed in changes {
            assert_eq!(
                cursors.resume(&changed, &id).err().unwrap().code,
                ErrorCode::INVALID_PARAMS
            );
        }
        cursors.invalidate("west");
        assert_eq!(cursors.resume(&scope(), &id).unwrap().cursor, "");
        tokio::time::advance(CURSOR_TTL).await;
        assert_eq!(
            cursors.resume(&scope(), &id).err().unwrap().code,
            ErrorCode::INVALID_PARAMS
        );
        assert!(cursors.0.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn shared_pages_move_between_replicas_and_follow_catalog_invalidation() {
        let dir = tempfile::tempdir().unwrap();
        let first = ProxyState::default();
        let second = ProxyState::default();
        for state in [&first, &second] {
            let db = mcp_metadata_store::SqliteStore::open(dir.path().join("pages.db"), "owner")
                .unwrap();
            state.store.install(std::sync::Arc::new(db));
        }
        let id = Pages::new(&first, scope())
            .save(Position {
                alias: "east".into(),
                cursor: "private-token".into(),
            })
            .await
            .unwrap();
        assert!(!id.contains("private-token"));
        assert_eq!(
            Pages::new(&second, scope())
                .resume(&id)
                .await
                .unwrap()
                .cursor,
            "private-token"
        );
        let mut wrong = scope();
        wrong.catalog[0].2 = "replacement".into();
        assert!(Pages::new(&second, wrong).resume(&id).await.is_err());
        invalidate(&first, "east").await.unwrap();
        assert!(Pages::new(&second, scope()).resume(&id).await.is_err());
    }

    #[test]
    fn no_transferable_handles_for_anonymous_http() {
        let mut caller = scope().caller;
        caller.subject = None;
        assert!(!caller.can_resume());
        assert!(caller.for_js("unique-run").can_resume());
        caller.transport = Transport::Stdio;
        assert!(caller.can_resume());
    }
}
