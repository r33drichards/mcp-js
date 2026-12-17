//! WCGI bearer authentication. Key material comes only from the operator.
use std::{collections::BTreeMap, env};

use jsonwebtoken::{
    Algorithm, DecodingKey, Validation, decode, decode_header, get_current_timestamp,
    jwk::{AlgorithmParameters, JwkSet, KeyAlgorithm, KeyOperations, PublicKeyUse},
};
use serde_json::{Value, json};
use subtle::ConstantTimeEq;

type Rejection = (&'static str, Value);

fn unauthorized() -> Rejection {
    ("401 Unauthorized", json!({"error":"Unauthorized"}))
}

fn invalid_config() -> Rejection {
    (
        "503 Service Unavailable",
        json!({"error":"Configure an RS256 MCP_JS_JWKS, MCP_JS_ISSUER and MCP_JS_AUDIENCE"}),
    )
}

/// Allow key rotation but never resolve an ambiguous kid by key order.
fn signing_keys(raw: &str) -> Option<BTreeMap<String, DecodingKey>> {
    if raw.len() > 1024 * 1024 {
        return None;
    }
    let set: JwkSet = serde_json::from_str(raw).ok()?;
    if set.keys.len() > 100 {
        return None;
    }
    let mut keys = BTreeMap::new();
    for jwk in set.keys {
        let meta = &jwk.common;
        if !matches!(jwk.algorithm, AlgorithmParameters::RSA(_))
            || !matches!(meta.key_algorithm, None | Some(KeyAlgorithm::RS256))
            || !matches!(meta.public_key_use, None | Some(PublicKeyUse::Signature))
            || meta
                .key_operations
                .as_ref()
                .is_some_and(|ops| !ops.contains(&KeyOperations::Verify))
        {
            continue;
        }
        let key = DecodingKey::from_jwk(&jwk).ok()?;
        let kid = jwk.common.key_id?;
        if kid.trim().is_empty() || keys.insert(kid, key).is_some() {
            return None;
        }
    }
    (!keys.is_empty()).then_some(keys)
}

fn verify_jwt(token: &str, jwks: &str, issuer: &str, audience: &str) -> Result<Value, Rejection> {
    let keys = signing_keys(jwks).ok_or_else(invalid_config)?;
    let header = decode_header(token).map_err(|_| unauthorized())?;
    if header.alg != Algorithm::RS256 {
        return Err(unauthorized());
    }
    let kid = header.kid.ok_or_else(unauthorized)?;
    let key = keys.get(&kid).ok_or_else(unauthorized)?;
    let mut validation = Validation::new(Algorithm::RS256);
    validation.set_required_spec_claims(&["exp", "iss", "aud"]);
    validation.set_issuer(&[issuer]);
    validation.set_audience(&[audience]);
    validation.leeway = 0;
    validation.validate_nbf = true;
    let claims = decode::<Value>(token, key, &validation)
        .map_err(|_| unauthorized())?
        .claims;

    // jsonwebtoken 9 also permits issuer arrays, a malformed optional nbf,
    // and exp equal to the current second. Enforce the stricter profile here.
    if claims["iss"] != issuer
        || claims.get("nbf").is_some_and(|nbf| !nbf.is_u64())
        || claims["exp"]
            .as_u64()
            .is_none_or(|exp| exp <= get_current_timestamp())
    {
        return Err(unauthorized());
    }
    Ok(claims)
}

/// Any JWT setting selects JWT mode, even if missing or malformed peers
/// make that mode unusable. A shared secret must never bypass validation.
pub fn authenticate() -> Result<Value, Rejection> {
    let auth = env::var("HTTP_AUTHORIZATION").unwrap_or_default();
    let bearer = auth.strip_prefix("Bearer ").unwrap_or_default();
    let jwt = ["MCP_JS_JWKS", "MCP_JS_ISSUER", "MCP_JS_AUDIENCE"];
    if jwt.iter().any(|key| env::var_os(key).is_some()) {
        let [Some(jwks), Some(issuer), Some(audience)] =
            jwt.map(|key| env::var(key).ok().filter(|s| !s.trim().is_empty()))
        else {
            return Err(invalid_config());
        };
        return verify_jwt(bearer, &jwks, &issuer, &audience);
    }

    let token = env::var("MCP_JS_TOKEN").unwrap_or_default();
    if token.trim().len() < 32 {
        return Err((
            "503 Service Unavailable",
            json!({"error":"Configure MCP_JS_TOKEN"}),
        ));
    }
    if !bool::from(bearer.as_bytes().ct_eq(token.as_bytes())) {
        return Err(unauthorized());
    }
    Ok(json!({}))
}
