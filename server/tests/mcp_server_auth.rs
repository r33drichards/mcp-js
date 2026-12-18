//! Configuration compatibility tests for downstream HTTP MCP servers.

use server::engine::mcp_client::{McpServerAuth, McpServerConfig, McpServerTransport};

#[test]
fn bearer_config_accepts_only_environment_references_and_secure_http_targets() {
    let mut source = serde_json::json!({
        "name":"chat", "transport":"http", "url":"https://chat.example/mcp",
        "auth":{"type":"bearer", "bearer_env":"CHAT_TOKEN_1"}
    });
    let parse =
        |source: &serde_json::Value| serde_json::from_value::<McpServerConfig>(source.clone());
    for url in [
        "https://chat.example/mcp",
        "http://localhost/mcp",
        "http://127.0.0.1:80/mcp",
        "http://[::1]/mcp",
    ] {
        source["url"] = url.into();
        let config = parse(&source).unwrap();
        config.validate_for_connection().unwrap();
        assert_eq!(serde_json::to_value(&config).unwrap(), source);
    }
    for url in [
        "http://chat.example/mcp",
        "ftp://localhost/mcp",
        "https://user:pass@chat.example/mcp",
        "https://chat.example/mcp#secret",
    ] {
        source["url"] = url.into();
        assert!(parse(&source).unwrap().validate_for_connection().is_err());
    }
    source["url"] = "https://chat.example/mcp".into();
    for name in ["", "1TOKEN", "TOKEN=value", "TOKEN\n", "Bearer literal"] {
        source["auth"]["bearer_env"] = name.into();
        assert!(parse(&source).unwrap().validate_for_connection().is_err());
    }
    source["auth"] = serde_json::json!({"type":"bearer", "token":"inline"});
    assert!(parse(&source).is_err());
    source["auth"] = serde_json::json!({"type":"bearer", "bearer_env":"CHAT_TOKEN"});
    source["command"] = "example".into();
    for transport in ["stdio", "sse"] {
        source["transport"] = transport.into();
        assert!(parse(&source).unwrap().validate_for_connection().is_err());
    }
}

#[test]
fn deserializes_minimal_http_oauth_browser_config() {
    let config: McpServerConfig = serde_json::from_str(
        r#"{
            "name": "calendar",
            "transport": "http",
            "url": "https://calendar.example.com/mcp",
            "auth": { "type": "oauth_browser" }
        }"#,
    )
    .expect("minimal HTTP OAuth browser configuration should deserialize");

    assert!(matches!(
        config.transport,
        McpServerTransport::Http { ref url }
            if url == "https://calendar.example.com/mcp"
    ));
    assert!(matches!(
        config.auth,
        Some(McpServerAuth::OauthBrowser {
            scope: None,
            client_id: None,
            client_secret: None,
            authorization_server: None,
            ref trusted_origins,
            redirect_port: None,
            token_cache: None,
        }) if trusted_origins.is_empty()
    ));
    let serialized = serde_json::to_value(&config).unwrap();
    assert!(serialized["auth"].get("trusted_origins").is_none());
}

#[test]
fn oauth_trusted_origins_round_trip_as_canonical_endpoint_grants() {
    let rules: Vec<_> = ["authorization", "token", "registration"]
        .into_iter()
        .map(|endpoint| {
            serde_json::json!({
                "authorization_server_origin": "https://login.example.com",
                "endpoint": endpoint,
                "origin": "https://provider.example.com"
            })
        })
        .collect();
    let mut source = serde_json::json!({
        "name": "calendar", "transport": "http", "url": "https://calendar.example.com/mcp",
        "auth": {"type": "oauth_browser", "trusted_origins": rules}
    });
    source["auth"]["trusted_origins"][0]["origin"] = "https://provider.example.com:443/".into();
    let config: McpServerConfig = serde_json::from_value(source).unwrap();
    config.validate_for_connection().unwrap();
    let encoded = serde_json::to_value(&config).unwrap();
    assert_eq!(encoded["auth"]["trusted_origins"], serde_json::json!(rules));
    let decoded: McpServerConfig = serde_json::from_value(encoded.clone()).unwrap();
    assert_eq!(serde_json::to_value(decoded).unwrap(), encoded);
}

#[test]
fn oauth_origin_exceptions_cannot_override_an_authorization_server_pin() {
    let config = |server: &str, endpoint: &str| {
        serde_json::from_value::<McpServerConfig>(serde_json::json!({
            "name":"calendar", "transport":"http", "url":"https://calendar.example/mcp",
            "auth": {
                "type":"oauth_browser",
                "authorization_server":"https://login.example/tenant",
                "trusted_origins":[{
                    "authorization_server_origin":server,
                    "endpoint":endpoint,
                    "origin":"https://api.example"
                }]
            }
        }))
        .unwrap()
    };
    config("https://login.example", "authorization")
        .validate_for_connection()
        .unwrap();
    for (server, endpoint) in [
        ("https://other.example", "registration"),
        ("https://login.example", "token"),
    ] {
        let error = config(server, endpoint)
            .validate_for_connection()
            .unwrap_err();
        assert!(error.contains("trusted_origins"));
    }
}

#[test]
fn oauth_rejects_invalid_trusted_origins_during_deserialization() {
    let rule = serde_json::json!({
        "authorization_server_origin": "https://login.example.com",
        "endpoint": "token",
        "origin": "https://tokens.example.com"
    });
    let reject = |invalid: serde_json::Value| {
        let source = serde_json::json!({
            "name": "calendar", "transport": "http", "url": "https://calendar.example.com/mcp",
            "auth": {"type": "oauth_browser", "trusted_origins": [invalid]}
        });
        assert!(
            serde_json::from_value::<McpServerConfig>(source).is_err(),
            "accepted invalid rule {invalid}"
        );
    };
    for field in ["authorization_server_origin", "origin"] {
        for value in [
            "http://remote.example.com",
            "https://user@provider.example.com",
            "https://user:password@provider.example.com",
            "https://provider.example.com/token",
            "https://provider.example.com/token/..",
            "https://provider.example.com/?url=https://elsewhere.example.com",
            "https://provider.example.com?query",
            "https://provider.example.com#fragment",
            "https://*.example.com",
            "https://%2A.example.com",
            "*",
        ] {
            let mut invalid = rule.clone();
            invalid[field] = value.into();
            reject(invalid);
        }
    }
    for key in ["endpoint", "unexpected"] {
        let mut invalid = rule.clone();
        invalid[key] = "issuer".into();
        reject(invalid);
    }
    for required in ["authorization_server_origin", "endpoint", "origin"] {
        let mut invalid = rule.clone();
        invalid.as_object_mut().unwrap().remove(required);
        reject(invalid);
    }
}

#[test]
fn deserializes_fully_specified_http_oauth_browser_config() {
    let config: McpServerConfig = serde_json::from_str(
        r#"{
            "name": "calendar",
            "transport": "http",
            "url": "https://calendar.example.com/mcp",
            "auth": {
                "type": "oauth_browser",
                "scope": ["calendar.read", "calendar.write"],
                "client_id": "calendar-cli",
                "client_secret": "secret",
                "authorization_server": "https://login.example.com",
                "redirect_port": 8080,
                "token_cache": "/tmp/calendar-tokens.json"
            }
        }"#,
    )
    .expect("fully specified HTTP OAuth browser configuration should deserialize");

    config
        .validate_for_connection()
        .expect("a confidential client with an authorization-server pin should be accepted");

    assert!(matches!(
        config.auth,
        Some(McpServerAuth::OauthBrowser {
            scope: Some(ref scope),
            client_id: Some(ref client_id),
            client_secret: Some(ref client_secret),
            authorization_server: Some(ref authorization_server),
            ref trusted_origins,
            redirect_port: Some(8080),
            token_cache: Some(ref token_cache),
        }) if scope == &["calendar.read", "calendar.write"]
            && client_id == "calendar-cli"
            && client_secret == "secret"
            && authorization_server == "https://login.example.com"
            && trusted_origins.is_empty()
            && token_cache == "/tmp/calendar-tokens.json"
    ));
}

#[test]
fn keeps_stdio_transport_when_auth_is_present() {
    let config: McpServerConfig = serde_json::from_str(
        r#"{
            "name": "legacy",
            "transport": "stdio",
            "command": "legacy-mcp",
            "auth": { "type": "oauth_browser" }
        }"#,
    )
    .expect("stdio auth is retained in configuration and ignored by the transport");

    assert!(matches!(
        config.transport,
        McpServerTransport::Stdio { ref command, .. } if command == "legacy-mcp"
    ));
    assert!(matches!(
        config.auth,
        Some(McpServerAuth::OauthBrowser { .. })
    ));
}

#[test]
fn keeps_legacy_sse_config_working() {
    let config: McpServerConfig = serde_json::from_str(
        r#"{
            "name": "legacy-sse",
            "transport": "sse",
            "url": "https://legacy.example.com/sse"
        }"#,
    )
    .expect("legacy SSE configuration should still deserialize");

    assert!(matches!(
        config.transport,
        McpServerTransport::Sse { ref url } if url == "https://legacy.example.com/sse"
    ));
    assert!(config.auth.is_none());
}

#[test]
fn permits_http_oauth_but_keeps_sse_auth_fail_closed() {
    let http: McpServerConfig = serde_json::from_str(
        r#"{
            "name": "protected-http",
            "transport": "http",
            "url": "https://protected.example.com/mcp",
            "auth": { "type": "oauth_browser" }
        }"#,
    )
    .expect("HTTP auth configuration should deserialize");
    http.validate_for_connection()
        .expect("HTTP OAuth runtime is available");

    let sse: McpServerConfig = serde_json::from_str(
        r#"{
            "name": "protected-sse",
            "transport": "sse",
            "url": "https://protected.example.com/mcp",
            "auth": { "type": "oauth_browser" }
        }"#,
    )
    .expect("SSE auth configuration should deserialize");
    let error = sse
        .validate_for_connection()
        .expect_err("SSE auth must remain fail closed");
    assert!(error.contains("OAuth runtime support is not implemented"));
    assert!(error.contains("SSE"));
}

#[test]
fn permits_stdio_auth_configuration_for_legacy_compatibility() {
    let config: McpServerConfig = serde_json::from_str(
        r#"{
            "name": "legacy",
            "transport": "stdio",
            "command": "legacy-mcp",
            "auth": { "type": "oauth_browser" }
        }"#,
    )
    .expect("stdio auth configuration should deserialize");

    config
        .validate_for_connection()
        .expect("stdio auth remains ignored with a warning for compatibility");
}

#[test]
fn debug_output_redacts_oauth_client_secrets() {
    let config: McpServerConfig = serde_json::from_str(
        r#"{
            "name": "calendar",
            "transport": "http",
            "url": "https://calendar.example.com/mcp",
            "auth": {
                "type": "oauth_browser",
                "client_id": "calendar-cli",
                "client_secret": "client-secret",
                "authorization_server": "https://login.example.com"
            }
        }"#,
    )
    .expect("OAuth configuration should deserialize");

    let debug = format!("{config:?}");
    assert!(!debug.contains("client-secret"));
    assert!(debug.contains("[REDACTED]"));
}

#[test]
fn rejects_client_secret_without_client_id() {
    let config: McpServerConfig = serde_json::from_str(
        r#"{
            "name": "calendar",
            "transport": "http",
            "url": "https://calendar.example.com/mcp",
            "auth": {
                "type": "oauth_browser",
                "client_secret": "orphan-secret"
            }
        }"#,
    )
    .expect("configuration should deserialize before connection validation");

    let error = config
        .validate_for_connection()
        .expect_err("client_secret without client_id must fail closed");
    assert!(error.contains("client_secret"));
    assert!(error.contains("client_id"));
}

#[test]
fn rejects_client_secret_without_authorization_server_pin() {
    let config: McpServerConfig = serde_json::from_str(
        r#"{
            "name": "calendar",
            "transport": "http",
            "url": "https://calendar.example.com/mcp",
            "auth": {
                "type": "oauth_browser",
                "client_id": "calendar-cli",
                "client_secret": "client-secret"
            }
        }"#,
    )
    .expect("configuration should deserialize before connection validation");

    let error = config
        .validate_for_connection()
        .expect_err("client_secret without authorization_server must fail closed");
    assert!(error.contains("client_secret"));
    assert!(error.contains("authorization_server"));
}
