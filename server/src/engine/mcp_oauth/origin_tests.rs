use super::*;
use axum::{
    Json, Router,
    routing::{get, post},
};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::net::TcpListener;

fn complete_login(authorization_url: &str) -> std::io::Result<()> {
    let url = url::Url::parse(authorization_url).unwrap();
    let args: std::collections::HashMap<_, _> = url.query_pairs().collect();
    let mut callback = url::Url::parse(&args["redirect_uri"]).unwrap();
    callback
        .query_pairs_mut()
        .append_pair("code", "test-code")
        .append_pair("state", &args["state"]);
    tokio::spawn(reqwest::get(callback));
    Ok(())
}

#[tokio::test]
async fn split_token_origin_requires_both_explicit_trust_and_exchange_permission() {
    let issuer = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tokens = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = format!("http://{}", issuer.local_addr().unwrap());
    let origin = format!("http://{}", tokens.local_addr().unwrap());
    let discovery = Router::new()
        .route(
            "/mcp",
            get(Json(json!({"authorization_servers": [&server]}))),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(Json(json!({
                "issuer": server,
                "authorization_endpoint": format!("{server}/authorize"),
                "token_endpoint": format!("{origin}/token"),
                "response_types_supported": ["code"],
                "code_challenge_methods_supported": ["S256"]
            }))),
        );
    let posts = Arc::new(AtomicUsize::new(0));
    let count = posts.clone();
    let exchange = Router::new().route(
        "/token",
        post(move || async move {
            count.fetch_add(1, Ordering::SeqCst);
            Json(json!({"access_token":"test-access", "token_type":"Bearer", "expires_in":3600}))
        }),
    );
    let issuer_task = tokio::spawn(async move { axum::serve(issuer, discovery).await.unwrap() });
    let token_task = tokio::spawn(async move { axum::serve(tokens, exchange).await.unwrap() });

    // Zero grants, one grant revoked after discovery, an exchange veto,
    // and a fully approved exchange. Only the last may contact /token.
    for (grants, permit_exchange) in [(0, true), (1, true), (2, false), (2, true)] {
        let grant = json!({
            "authorization_server_origin": server, "endpoint": "token", "origin": origin
        });
        let checks = AtomicUsize::new(0);
        let io = ServiceIo::native(move |input| {
            let decision = match input["operation"].as_str() {
                Some("identity.trustOrigin") if checks.fetch_add(1, Ordering::SeqCst) < grants => {
                    json!({"allow": true, "trust_origin": grant})
                }
                Some("identity.exchange") => json!({"allow": permit_exchange}),
                _ => json!({"allow": true}),
            };
            Ok(Some(decision))
        })
        .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let cache = directory.path().join("tokens.json");
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            resolve_browser_oauth_with_opener(
                &io,
                "calendar",
                &format!("{server}/mcp"),
                None,
                Some("public-client"),
                None,
                None,
                None,
                cache.to_str(),
                complete_login,
            ),
        )
        .await
        .unwrap();
        if grants == 0 {
            assert!(result.unwrap_err().contains("metadata discovery"));
        } else if grants == 1 {
            assert!(result.unwrap_err().contains("identity.trustOrigin"));
        } else if !permit_exchange {
            assert!(result.unwrap_err().contains("identity.exchange"));
        } else {
            assert_eq!(result.unwrap(), "test-access");
        }
        assert_eq!(
            posts.load(Ordering::SeqCst),
            usize::from(grants == 2 && permit_exchange)
        );
    }
    issuer_task.abort();
    token_task.abort();
}

#[tokio::test]
async fn registration_grant_cannot_authorize_a_redirect_to_another_origin() {
    use axum::response::Redirect;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new()
        .route("/same", post(Redirect::temporary("/client")))
        .route(
            "/other",
            post(Redirect::temporary("https://third.example/client")),
        )
        .route("/client", post(Json(json!({"client_id": "registered"}))));
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let io = ServiceIo::native(|input| {
        Ok(Some(if input["operation"] == TRUST_ORIGIN {
            json!({"allow": true, "trust_origin": input["metadata"]})
        } else {
            json!({"allow": true})
        }))
    })
    .unwrap();
    for path in ["same", "other"] {
        let discovered = DiscoveredAuthorization {
            authorization_server: url::Url::parse("https://auth.example").unwrap(),
            metadata: serde_json::from_value(json!({
                "authorization_endpoint": "https://auth.example/authorize",
                "token_endpoint": "https://auth.example/token",
                "registration_endpoint": format!("{origin}/{path}")
            }))
            .unwrap(),
        };
        discovered.validate_metadata(&io).unwrap();
        let result = register_dynamic_client(
            &io,
            &discovered,
            &client,
            "test",
            "http://localhost/callback",
            &[],
        )
        .await;
        if path == "same" {
            assert_eq!(result.unwrap().client_id, "registered");
        } else {
            assert_eq!(
                result.err().unwrap(),
                "cross-origin OAuth registration redirect"
            );
        }
    }
    task.abort();
}
