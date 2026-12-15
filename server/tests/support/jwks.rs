use jsonwebtoken::{EncodingKey, Header, encode};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const HMAC_SECRET: &[u8] = b"jwks-auth-e2e-shared-secret-0123456789abcdef";
const KEY_ID: &str = "jwks-auth-e2e-key";
pub const EXPECTED_ISSUER: &str = "https://issuer.example/";
pub const EXPECTED_AUDIENCE: &str = "mcp-v8";
pub const EXPECTED_SUBJECT: &str = "service-account-mcp-v8";

// ── Minimal JWKS endpoint ──────────────────────────────────────────────────
//
// Serves one symmetric (oct / HS256) JWK over hand-rolled HTTP/1.1 — enough
// for the server's `JwksKeyStore` (a plain reqwest GET) without pulling a
// web framework into dev-dependencies.

fn jwks_body() -> String {
    use base64::Engine as _;
    let k = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(HMAC_SECRET);
    json!({
        "keys": [{
            "kty": "oct",
            "kid": KEY_ID,
            "alg": "HS256",
            "k": k,
        }]
    })
    .to_string()
}

pub async fn start_jwks_server() -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind jwks listener");
    let url = format!("http://{}/jwks.json", listener.local_addr().unwrap());
    let body = jwks_body();
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let body = body.clone();
            tokio::spawn(async move {
                // Drain the request head; the path doesn't matter.
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (url, task)
}

pub fn token(
    issuer: &str,
    audience: &str,
    subject: &str,
    include_expiration: bool,
    algorithm: jsonwebtoken::Algorithm,
) -> String {
    let mut header = Header::new(algorithm);
    header.kid = Some(KEY_ID.to_string());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut claims = json!({
        "sub": subject,
        "iss": issuer,
        "aud": audience,
        "iat": now,
        "jti": uuid::Uuid::new_v4().to_string(),
    });
    if include_expiration {
        claims["exp"] = json!(now + 3600);
    }
    encode(&header, &claims, &EncodingKey::from_secret(HMAC_SECRET)).expect("encode jwt")
}

/// Mint an HS256 token bound to this test service's issuer and audience.
pub fn valid_token() -> String {
    token(
        EXPECTED_ISSUER,
        EXPECTED_AUDIENCE,
        EXPECTED_SUBJECT,
        true,
        jsonwebtoken::Algorithm::HS256,
    )
}
