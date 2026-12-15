use super::*;
use crate::{bootstrap::ProxyConfig, engine::mcp_client::McpClientManager};
use axum::{Json, Router, routing::post};
use serde_json::Value;
use std::sync::{Mutex, atomic::AtomicUsize};

/// HTTP peers can change capabilities without closing a transport. Simulate a
/// restart from a bare resource catalog to one with two pages of tools.
#[tokio::test]
async fn resource_only_probe_and_reconnect_publish_the_entire_catalog() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let version = Arc::new(AtomicUsize::new(0));
    let app = Router::new().route("/mcp", post({
        let calls = calls.clone();
        let version = version.clone();
        move |Json(request): Json<Value>| {
            let version = version.load(Ordering::Relaxed);
            let method = request["method"].as_str().unwrap().to_string();
            calls.lock().unwrap().push(method.clone());
            async move {
                let id = &request["id"];
                let mut result = json!({"resultType":"complete","ttlMs":60000,"cacheScope":"public"});
                match method.as_str() {
                    "server/discover" => {
                        result["supportedVersions"] = json!(["2026-07-28"]);
                        result["capabilities"] = json!({"resources":{}});
                        if version > 0 { result["capabilities"]["tools"] = json!({}); }
                    }
                    "tools/list" if version > 0 => {
                        if request["params"]["cursor"] == "" {
                            result["tools"] = json!([{"name":format!("v{version}"),"inputSchema":{"type":"object"}}]);
                        } else {
                            result["tools"] = json!([]);
                            result["nextCursor"] = json!("");
                        }
                    }
                    _ => return Json(json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"unknown method"}}))
                }
                Json(json!({"jsonrpc":"2.0","id":id,"result":result}))
            }
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let fixture = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let deny = Arc::new(AtomicUsize::new(0));
    let io = ServiceIo::native({
        let deny = deny.clone();
        move |input| {
            let allowed = match deny.load(Ordering::Relaxed) {
                1 => input["operation"] != "mcp.discover",
                2 => {
                    input["operation"] != "mcp.discover"
                        || input["metadata"]["continuation"] != true
                }
                3 => input["operation"] != "mcp.receive",
                _ => true,
            };
            Ok(Some(json!({"allow":allowed})))
        }
    })
    .unwrap();
    let proxy = ProxyConfig::for_tests(&["east"], io.clone());
    let manager = McpClientManager::connect_with_proxy(
        vec![McpServerConfig {
            name: "east".into(),
            auth: None,
            transport: McpServerTransport::Http { url },
        }],
        io,
        proxy,
    )
    .await
    .unwrap();
    let server = manager.servers["east"].connection().unwrap();
    let first = manager.source("east").unwrap();
    assert_eq!(manager.server_names(), ["east"]);
    assert!(manager.list_tools(Some("east")).unwrap().is_empty());
    assert!(manager.stub_tools().is_empty());
    assert!(server.probe(&first).await.unwrap());
    assert!(server.probe(&first).await.unwrap());
    deny.store(1, Ordering::Relaxed);
    assert!(server.probe(&first).await.is_err());
    assert_eq!(*calls.lock().unwrap(), ["server/discover"; 3]);

    deny.store(0, Ordering::Relaxed);
    let isolated = manager
        .isolated("east", first.generation, None)
        .await
        .unwrap();
    assert!(!isolated.source.peer.is_transport_closed());
    version.store(1, Ordering::Relaxed);
    assert!(!server.probe(&first).await.unwrap());
    server.reconnect(first.generation).await.unwrap();
    timeout(PROBE_TIMEOUT, async {
        while !isolated.source.peer.is_transport_closed() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("isolated channel survived its owning generation");
    let second = manager.source("east").unwrap();
    assert_ne!(first.generation, second.generation);
    assert!(second.info.capabilities.tools.is_some());
    assert_eq!(manager.list_tools(Some("east")).unwrap()[0].name, "v1");
    assert_eq!(manager.stub_tools()[0].name, "runjs__east__v1");

    let count = calls.lock().unwrap().len();
    server.reconnect(first.generation).await.unwrap();
    assert!(server.refresh_tools(first.generation).await.is_err());
    assert_eq!(calls.lock().unwrap().len(), count);

    version.store(2, Ordering::Relaxed);
    deny.store(2, Ordering::Relaxed);
    assert!(server.refresh_tools(second.generation).await.is_err());
    assert_eq!(calls.lock().unwrap().len(), count + 1);
    // Implicit content-only policies can still use this source when a tool
    // page is denied. They must not retain an incomplete catalog.
    assert!(
        discover_tools(&second, "east", &server.io, true)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(manager.list_tools(None).unwrap()[0].name, "v1");
    deny.store(0, Ordering::Relaxed);
    assert!(server.refresh_tools(second.generation).await.unwrap());
    assert_eq!(manager.list_tools(None).unwrap()[0].name, "v2");
    assert!(
        manager
            .stub_call_response("runjs__east__v1", None)
            .is_none()
    );
    assert!(
        manager
            .stub_call_response("runjs__east__v2", None)
            .is_some()
    );
    // A refusal in the receive loop closes the peer. Even if the refusal
    // is transient, this failed operation cannot authorize recovery itself.
    deny.store(3, Ordering::Relaxed);
    let _ = server.probe(&second).await;
    timeout(PROBE_TIMEOUT, async {
        while !second.peer.is_transport_closed() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let count = calls.lock().unwrap().len();
    assert!(server.probe(&second).await.is_err());
    deny.store(0, Ordering::Relaxed);
    assert!(server.reconnect(second.generation).await.is_err());
    assert_eq!(calls.lock().unwrap().len(), count);
    assert!(!server.probe(&second).await.unwrap());

    assert_eq!(manager.shutdown().await, 1);
    assert!(manager.source("east").is_none());
    fixture.abort();
}

#[tokio::test(start_paused = true)]
async fn ignored_discover_falls_back_but_existing_sources_initialize_immediately() {
    use rmcp::transport::async_rw::AsyncRwTransport;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    for opted_in in [false, true] {
        let io = ServiceIo::for_tests();
        let config = McpServerConfig {
            name: "legacy".into(),
            auth: None,
            transport: McpServerTransport::Stdio {
                command: String::new(),
                args: vec![],
                env: Default::default(),
            },
        };
        let (local, remote) = tokio::io::duplex(4096);
        let (reader, writer) = tokio::io::split(local);
        let signals = Arc::new(ConnectionSignals::default());
        let started = tokio::time::Instant::now();
        let client = handshake(
            AsyncRwTransport::new_client(reader, writer),
            &config,
            &io,
            opted_in,
            &signals,
            (),
        );
        let peer = async {
            let (reader, mut writer) = tokio::io::split(remote);
            let mut lines = BufReader::new(reader).lines();
            let mut methods = Vec::new();
            loop {
                let line = lines.next_line().await.unwrap().unwrap();
                let msg: Value = serde_json::from_str(&line).unwrap();
                let method = msg["method"].as_str().unwrap();
                methods.push(method.to_owned());
                match method {
                    "server/discover" => continue,
                    "initialize" => {
                        let result = json!({
                            "protocolVersion":"2025-11-25","capabilities":{"resources":{}},
                            "serverInfo":{"name":"legacy","version":"1"}
                        });
                        let reply = json!({"jsonrpc":"2.0","id":msg["id"],"result":result});
                        writer
                            .write_all(format!("{reply}\n").as_bytes())
                            .await
                            .unwrap();
                    }
                    "notifications/initialized" => break,
                    _ => panic!("unexpected request {method}"),
                }
            }
            methods
        };
        let (service, methods) = tokio::join!(client, peer);
        let service = service.unwrap();
        assert!(
            service
                .peer_info()
                .unwrap()
                .protocol_version
                .has_initialize()
        );
        if opted_in {
            assert_eq!(
                methods,
                ["server/discover", "initialize", "notifications/initialized"]
            );
            assert_eq!(started.elapsed(), Duration::from_secs(10));
        } else {
            assert_eq!(methods, ["initialize", "notifications/initialized"]);
            assert!(started.elapsed().is_zero());
        }
    }
}

#[tokio::test]
async fn tool_watch_refreshes_js_and_stubs_without_an_upstream_listener() {
    use rmcp::{
        ErrorData, RoleServer, ServerHandler,
        model::{ListToolsResult, ServerCapabilities, ServerConfig, SubscriptionFilter},
        service::{RequestContext, SubscriptionContext, SubscriptionSink},
        transport::{
            StreamableHttpServerConfig, StreamableHttpService,
            streamable_http_server::session::local::LocalSessionManager,
        },
    };
    use tokio::sync::mpsc;

    #[derive(Clone)]
    struct Source {
        version: Arc<AtomicUsize>,
        watches: mpsc::UnboundedSender<SubscriptionSink>,
        requests: mpsc::UnboundedSender<usize>,
    }
    impl ServerHandler for Source {
        fn get_info(&self) -> ServerConfig {
            ServerConfig::new(
                ServerCapabilities::builder()
                    .enable_tools()
                    .enable_tool_list_changed()
                    .build(),
            )
        }

        async fn list_tools(
            &self,
            _: Option<PaginatedRequestParams>,
            _: RequestContext<RoleServer>,
        ) -> Result<ListToolsResult, ErrorData> {
            let version = self.version.load(Ordering::SeqCst);
            self.requests.send(version).unwrap();
            Ok(ListToolsResult::with_all_items(vec![Tool::new(
                format!("v{version}"),
                "",
                json!({"type":"object"}).as_object().unwrap().clone(),
            )]))
        }

        fn accepted_subscription_filter(
            &self,
            filter: &SubscriptionFilter,
        ) -> Option<SubscriptionFilter> {
            assert_eq!(filter.tools_list_changed, Some(true));
            Some(filter.clone())
        }

        async fn listen(&self, context: SubscriptionContext) -> Result<(), ErrorData> {
            self.watches.send(context.sink().clone()).unwrap();
            context.cancelled().await;
            Ok(())
        }
    }

    timeout(Duration::from_secs(10), async {
        let version = Arc::new(AtomicUsize::new(1));
        let (watches, mut sinks) = mpsc::unbounded_channel();
        let (requests, mut fetches) = mpsc::unbounded_channel();
        let source = Source {
            version: version.clone(),
            watches,
            requests,
        };
        let service = StreamableHttpService::new(
            move || Ok(source.clone()),
            LocalSessionManager::default().into(),
            StreamableHttpServerConfig::default(),
        );
        let app = Router::new().nest_service("/mcp", service);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let fixture = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let io = ServiceIo::for_tests();
        let proxy = ProxyConfig::for_tests(&["east"], io.clone());
        let manager = McpClientManager::connect_with_proxy(
            vec![McpServerConfig {
                name: "east".into(),
                auth: None,
                transport: McpServerTransport::Http { url },
            }],
            io,
            proxy,
        )
        .await
        .unwrap();
        assert_eq!(fetches.recv().await, Some(1));
        assert_eq!(manager.stub_tools()[0].name, "runjs__east__v1");
        let sink = sinks.recv().await.unwrap();
        assert_eq!(fetches.recv().await, Some(1)); // Refresh after admission.
        version.store(2, Ordering::SeqCst);
        sink.notify_tool_list_changed().await.unwrap();
        assert_eq!(fetches.recv().await, Some(2));
        while manager.list_tools(None).unwrap()[0].name != "v2" {
            tokio::task::yield_now().await;
        }
        assert_eq!(manager.stub_tools()[0].name, "runjs__east__v2");
        assert_eq!(manager.shutdown().await, 1);
        fixture.abort();
    })
    .await
    .unwrap();
}

#[test]
fn durable_source_identity_binds_the_endpoint_and_canonicalizes_the_environment() {
    let identity = |command, env| {
        source_identity(&McpServerConfig {
            name: "east".into(),
            transport: McpServerTransport::Stdio {
                command,
                args: vec!["serve".into()],
                env,
            },
            auth: None,
        })
        .unwrap()
    };
    let entries = [("A".to_string(), "1".into()), ("B".into(), "2".into())];
    let first = identity("source".into(), entries.clone().into());
    assert_eq!(
        first,
        identity("source".into(), entries.clone().into_iter().rev().collect())
    );
    assert_ne!(first, identity("different".into(), entries.into()));
    assert_ne!(first, identity("source".into(), Default::default()));
}

#[test]
fn stdio_removes_operator_webhook_keys_without_touching_parent_environment() {
    let mode = ClientMode {
        excluded_env: Arc::from(["EAST_KEY".to_owned(), "WEST_KEY".to_owned()]),
        ..Default::default()
    };
    let env = [
        ("EAST_KEY".into(), "override".into()),
        ("ORDINARY".into(), "ok".into()),
    ]
    .into();
    let cmd = mode.stdio_command("source", &[], &env);
    let vars = cmd
        .as_std()
        .get_envs()
        .map(|(k, v)| (k.to_str().unwrap(), v.and_then(|s| s.to_str())))
        .collect::<std::collections::HashMap<_, _>>();
    assert_eq!(vars["EAST_KEY"], None);
    assert_eq!(vars["WEST_KEY"], None);
    assert_eq!(vars["ORDINARY"], Some("ok"));
}
