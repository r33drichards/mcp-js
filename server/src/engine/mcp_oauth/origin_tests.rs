use super::*;
use axum::{
    Json, Router,
    routing::{get, post},
};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::net::TcpListener;

pub(super) fn trusted_origin(server: &str, endpoint: &str, origin: &str) -> OAuthTrustedOrigin {
    serde_json::from_value(json!({
        "authorization_server_origin": server,
        "endpoint": endpoint,
        "origin": origin
    }))
    .unwrap()
}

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

    let exact = [trusted_origin(&server, "token", &origin)];
    let wrong_server = [trusted_origin("https://other.example", "token", &origin)];
    let wrong_endpoint = [trusted_origin(&server, "authorization", &origin)];
    // Even a blanket I/O approval cannot supply a missing origin exception.
    // Only the final case may contact the token server.
    for (trusted_origins, permit_exchange, expected_error) in [
        (&[][..], true, Some("metadata")),
        (&wrong_server[..], true, Some("metadata")),
        (&wrong_endpoint[..], true, Some("metadata")),
        (&exact[..], false, Some("identity.exchange")),
        (&exact[..], true, None),
    ] {
        let io = ServiceIo::native(move |input| {
            let allow = permit_exchange || input["operation"] != "identity.exchange";
            Ok(Some(json!({"allow": allow})))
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
                trusted_origins,
                None,
                cache.to_str(),
                complete_login,
            ),
        )
        .await
        .unwrap();
        if let Some(stage) = expected_error {
            let error = result.unwrap_err();
            assert!(error.contains(stage), "{error}");
            assert_eq!(posts.load(Ordering::SeqCst), 0);
        } else {
            assert_eq!(result.unwrap(), "test-access");
            assert_eq!(posts.load(Ordering::SeqCst), 1);
        }
    }
    issuer_task.abort();
    token_task.abort();
}

#[tokio::test]
async fn trusted_registration_origin_cannot_authorize_a_redirect_to_another_origin() {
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
    let io = ServiceIo::for_tests();
    let trusted_origins = [trusted_origin(
        "https://auth.example",
        "registration",
        &origin,
    )];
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
        discovered.validate_metadata(&trusted_origins).unwrap();
        let result = register_dynamic_client(
            &io,
            &discovered.metadata,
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
