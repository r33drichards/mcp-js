//! Standard Webhooks v1, as profiled by Events beta. Authenticate the exact
//! source bytes before parsing. Only the re-encoded public body is signed for
//! the receiver, using its own key, subscription ID and stable message ID.

use crate::mcp_proxy::{invalid, routing};
use base64::{
    Engine,
    prelude::{BASE64_STANDARD, BASE64_URL_SAFE_NO_PAD},
};
use http::{HeaderMap, HeaderValue, header::CONTENT_TYPE};
use ring::hmac;
use rmcp::{
    ErrorData,
    model::{JsonObject, MetaObject},
};
use serde::Deserialize;
use serde_json::{Value, json};
use subtle::ConstantTimeEq;

pub(super) const MAX_BODY: usize = 256 * 1024;
const ID: &str = "webhook-id";
const TIMESTAMP: &str = "webhook-timestamp";
const SIGNATURE: &str = "webhook-signature";
const SUBSCRIPTION: &str = "x-mcp-subscription-id";

fn key(secret: &str) -> Result<hmac::Key, ErrorData> {
    let encoded = secret.strip_prefix("whsec_").ok_or_else(invalid)?;
    if !(32..=88).contains(&encoded.len()) {
        return Err(invalid());
    }
    let bytes = BASE64_STANDARD.decode(encoded).map_err(|_| invalid())?;
    if !(24..=64).contains(&bytes.len()) {
        return Err(invalid());
    }
    Ok(hmac::Key::new(hmac::HMAC_SHA256, &bytes))
}

pub(super) fn valid_secret(secret: &str) -> bool {
    key(secret).is_ok()
}

/// The proxy is the subscribing client on the source leg only.
pub(super) fn new_secret() -> String {
    format!(
        "whsec_{}",
        BASE64_STANDARD.encode(rand::random::<[u8; 32]>())
    )
}

pub(super) fn challenge() -> String {
    BASE64_URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>())
}

pub(super) fn verify_echo(challenge: &str, bytes: &[u8]) -> bool {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Echo {
        challenge: String,
    }
    !challenge.is_empty()
        && bytes.len() <= 4096
        && serde_json::from_slice::<Echo>(bytes)
            .is_ok_and(|echo| challenge.as_bytes().ct_eq(echo.challenge.as_bytes()).into())
}

pub(super) fn message_id(body: &Value) -> String {
    let token = uuid::Uuid::new_v4().simple();
    match body["type"].as_str() {
        Some(kind @ ("verification" | "gap" | "terminated")) => format!("msg_{kind}_{token}"),
        _ => format!("msg_{token}"),
    }
}

fn valid_id(id: &str) -> bool {
    (1..=256).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn valid_subscription(id: &str) -> bool {
    (1..=1024).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_graphic() && b != b',')
}

fn mac(secret: &str, id: &str, timestamp: &str, body: &[u8]) -> Result<hmac::Tag, ErrorData> {
    let mut h = hmac::Context::with_key(&key(secret)?);
    h.update(id.as_bytes());
    h.update(b".");
    h.update(timestamp.as_bytes());
    h.update(b".");
    h.update(body);
    Ok(h.sign())
}

/// Call afresh for each attempt, keeping only the message ID stable.
pub(super) fn sign(
    subscription: &str,
    id: &str,
    body: &[u8],
    secret: &str,
    previous: Option<&str>,
    now: i64,
) -> Result<HeaderMap, ErrorData> {
    if !valid_subscription(subscription) || !valid_id(id) || body.len() > MAX_BODY || now < 0 {
        return Err(invalid());
    }
    let timestamp = now.to_string();
    let mut signature = String::new();
    for secret in [Some(secret), previous].into_iter().flatten() {
        if !signature.is_empty() {
            signature.push(' ');
        }
        signature.push_str("v1,");
        BASE64_STANDARD.encode_string(mac(secret, id, &timestamp, body)?.as_ref(), &mut signature);
    }
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    for (name, value) in [
        (ID, id),
        (TIMESTAMP, &timestamp),
        (SUBSCRIPTION, subscription),
        (SIGNATURE, &signature),
    ] {
        let mut value = HeaderValue::from_str(value).map_err(|_| invalid())?;
        value.set_sensitive(matches!(name, SIGNATURE | SUBSCRIPTION));
        headers.insert(name, value);
    }
    Ok(headers)
}

fn single<'a>(headers: &'a HeaderMap, name: &str) -> Result<&'a str, ErrorData> {
    let mut values = headers.get_all(name).iter();
    let value = values.next().ok_or_else(invalid)?;
    if values.next().is_some() {
        return Err(invalid());
    }
    value.to_str().map_err(|_| invalid())
}

pub(super) struct Delivery {
    pub id: String,
    pub subscription: String,
    pub body: Body,
}

pub(super) enum Body {
    Verification {
        challenge: String,
    },
    Occurrence {
        event: Value,
        cursor: Option<String>,
    },
    Gap {
        cursor: Option<String>,
    },
    Terminated {
        error: ErrorData,
    },
}

pub(super) fn verify(
    headers: &HeaderMap,
    body: &[u8],
    secret: &str,
    now: i64,
) -> Result<Delivery, ErrorData> {
    let id = single(headers, ID)?;
    let subscription = single(headers, SUBSCRIPTION)?;
    let timestamp = single(headers, TIMESTAMP)?;
    let signature = single(headers, SIGNATURE)?;
    let media = single(headers, CONTENT_TYPE.as_str())?
        .split(';')
        .next()
        .unwrap_or_default();
    if !media.trim().eq_ignore_ascii_case("application/json")
        || headers.contains_key("content-encoding")
        || !valid_id(id)
        || !valid_subscription(subscription)
        || body.len() > MAX_BODY
        || signature.len() > 4096
        || timestamp.len() > 19
        || !timestamp.bytes().all(|b| b.is_ascii_digit())
        || now.abs_diff(timestamp.parse::<i64>().map_err(|_| invalid())?) > 300
    {
        return Err(invalid());
    }
    let expected = mac(secret, id, timestamp, body)?;
    // Rotation may include multiple v1 tags or an additional v1a signature.
    // Unrecognized schemes never substitute for an authenticated v1 tag.
    if !signature
        .split(' ')
        .filter_map(|s| s.strip_prefix("v1,"))
        .any(|s| {
            s.len() == 44
                && BASE64_STANDARD
                    .decode(s)
                    .is_ok_and(|tag| expected.as_ref().ct_eq(&tag).into())
        })
    {
        return Err(invalid());
    }
    Ok(Delivery {
        id: id.to_owned(),
        subscription: subscription.to_owned(),
        body: decode(id, body)?,
    })
}

// Control and occurrence fields cannot be mixed. In particular an unknown
// control cannot fall back to an event just because it also has an eventId.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
enum Control {
    Verification { challenge: String },
    Gap { cursor: Value }, // The member is required even when null.
    Terminated { error: ErrorData },
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Payload {
    Control(Control),
    Occurrence {
        #[serde(rename = "eventId")]
        event_id: String,
        name: String,
        timestamp: String,
        data: JsonObject,
        cursor: Option<String>,
        #[serde(rename = "_meta")]
        meta: Option<MetaObject>,
    },
}

fn decode(id: &str, bytes: &[u8]) -> Result<Body, ErrorData> {
    let control = |prefix: &str| id.strip_prefix(prefix).is_some_and(|s| !s.is_empty());
    match serde_json::from_slice::<Payload>(bytes).map_err(|_| invalid())? {
        Payload::Control(Control::Verification { challenge })
            if control("msg_verification_") && (1..=4096).contains(&challenge.len()) =>
        {
            Ok(Body::Verification { challenge })
        }
        Payload::Control(Control::Gap { cursor }) if control("msg_gap_") => Ok(Body::Gap {
            cursor: serde_json::from_value(cursor).map_err(|_| invalid())?,
        }),
        Payload::Control(Control::Terminated { error })
            if control("msg_terminated_") && error.data.as_ref().is_none_or(Value::is_object) =>
        {
            Ok(Body::Terminated { error })
        }
        Payload::Occurrence {
            event_id,
            name,
            timestamp,
            data,
            cursor,
            mut meta,
        } if !event_id.is_empty() && chrono::DateTime::parse_from_rfc3339(&timestamp).is_ok() => {
            routing::filter_meta(&mut meta);
            let mut event =
                json!({"eventId":event_id, "name":name, "timestamp":timestamp,"data":data});
            if let Some(meta) = meta {
                event["_meta"] = json!(meta);
            }
            Ok(Body::Occurrence { event, cursor })
        }
        _ => Err(invalid()),
    }
}

/// Only the queue knows which position has been acknowledged. Never take a
/// cursor straight from the source body or forward a source challenge.
pub(super) fn transform(
    body: Body,
    original: &str,
    qualified: &str,
    payload: &jsonschema::Validator,
    safe_cursor: Option<String>,
) -> Result<Value, ErrorData> {
    match body {
        Body::Verification { .. } => Err(invalid()),
        Body::Occurrence { mut event, .. } => {
            if event["name"] != original || !payload.is_valid(&event["data"]) {
                return Err(invalid());
            }
            event["name"] = json!(qualified);
            event["cursor"] = json!(safe_cursor);
            Ok(event)
        }
        Body::Gap { .. } => Ok(json!({"type":"gap","cursor":safe_cursor})),
        Body::Terminated { error } => Ok(json!({
            "type":"terminated", "error":{"code":error.code,"message":"Event subscription terminated"}
        })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const SECRET: &str = "whsec_AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
    const NOW: i64 = 1_740_852_000;
    const MESSAGE: &str = "msg_verification_ab33";
    const RAW: &[u8] = b"{\"type\": \"verification\", \"challenge\":\"fresh\"}\n";

    #[test]
    fn signature_matches_independent_standard_webhooks_vector() {
        let headers = sign("source-1", MESSAGE, RAW, SECRET, None, NOW).unwrap();
        // Calculated independently using Python hmac.digest over the exact
        // bytes above, including the final newline and both spaces.
        assert_eq!(
            headers[SIGNATURE],
            "v1,aoxXerEYzqfqOMfoEHjWF2IbH0XEL8foOWp9TAyg4T4="
        );
        let delivery = verify(&headers, RAW, SECRET, NOW + 300).unwrap();
        assert_eq!(delivery.id, MESSAGE);
        assert_eq!(delivery.subscription, "source-1");
        assert!(matches!(delivery.body, Body::Verification { challenge } if challenge == "fresh"));
        assert!(verify(&headers, &RAW[..RAW.len() - 1], SECRET, NOW).is_err());
        assert!(verify(&headers, RAW, SECRET, NOW + 301).is_err());
        assert!(verify(&headers, RAW, SECRET, NOW - 301).is_err());
        assert!(verify(&headers, RAW, &new_secret(), NOW).is_err());
        for key in [ID, TIMESTAMP, SIGNATURE, SUBSCRIPTION, "content-type"] {
            let mut modified = headers.clone();
            modified.remove(key);
            assert!(verify(&modified, RAW, SECRET, NOW).is_err());
            modified = headers.clone();
            modified.append(key, headers[key].clone());
            assert!(verify(&modified, RAW, SECRET, NOW).is_err());
        }
        for (key, value) in [
            (ID, "msg_verification_ab34"),
            (ID, "msg.ab33"),
            (TIMESTAMP, "1740852001"),
            (TIMESTAMP, "+1740852000"),
            (SIGNATURE, "v1a,unsupported"),
            ("content-type", "text/plain"),
        ] {
            let mut modified = headers.clone();
            modified.insert(key, HeaderValue::from_static(value));
            assert!(verify(&modified, RAW, SECRET, NOW).is_err());
        }
    }

    #[test]
    fn rotation_allows_either_key_and_retries_sign_fresh_timestamps() {
        for n in [23, 24, 25, 63, 64, 65] {
            let secret = format!("whsec_{}", BASE64_STANDARD.encode(vec![1; n]));
            assert_eq!(valid_secret(&secret), (24..=64).contains(&n));
        }
        assert!(!valid_secret(&SECRET[6..]));
        assert!(!valid_secret(&format!("{SECRET}!")));
        let current = new_secret();
        let first = sign("dest", MESSAGE, RAW, &current, Some(SECRET), NOW).unwrap();
        let retry = sign("dest", MESSAGE, RAW, &current, None, NOW + 30).unwrap();
        assert_eq!(first[ID], retry[ID]);
        assert_ne!(first[SIGNATURE], retry[SIGNATURE]);
        assert_eq!(first[SIGNATURE].to_str().unwrap().split(' ').count(), 2);
        verify(&first, RAW, SECRET, NOW).unwrap();
        verify(&first, RAW, &current, NOW).unwrap();
        verify(&retry, RAW, &current, NOW + 30).unwrap();
        assert!(verify(&retry, RAW, SECRET, NOW + 30).is_err());
        assert!(sign("dest", MESSAGE, &vec![0; MAX_BODY + 1], SECRET, None, NOW).is_err());
    }

    fn translate(body: Body) -> Result<Value, ErrorData> {
        let schema = json!({"type":"object","required":["status"]});
        let payload = jsonschema::validator_for(&schema).unwrap();
        transform(body, "issue", "east__issue", &payload, Some("safe".into()))
    }

    #[test]
    fn occurrences_keep_public_data_and_use_only_the_queue_watermark() {
        let mut event = json!({
            "eventId":"not a header value", "name":"issue", "timestamp":"2026-01-01T00:00:00Z",
            "data":{"status":1}, "cursor":"raw-secret-position",
            "_meta":{"example.com/ok":true,"io.modelcontextprotocol/subscriptionId":1}
        });
        let read = |v: &Value| decode("msg_1", &serde_json::to_vec(v).unwrap());
        let body = read(&event).unwrap();
        assert!(
            matches!(&body, Body::Occurrence { cursor: Some(c), .. } if c == "raw-secret-position")
        );
        let public = translate(body).unwrap();
        assert_eq!(public["eventId"], event["eventId"]);
        assert_eq!(public["timestamp"], event["timestamp"]);
        assert_eq!(public["data"], event["data"]);
        assert_eq!(public["_meta"], json!({"example.com/ok":true}));
        assert_eq!(public["name"], "east__issue");
        assert_eq!(public["cursor"], "safe");
        assert_ne!(message_id(&public), message_id(&public));
        for (key, bad) in [
            ("name", json!("other")),
            ("data", json!({})),
            ("timestamp", json!("yesterday")),
            ("type", json!("unknown")),
            ("cursor", json!(42)),
        ] {
            let mut changed = event.clone();
            changed[key] = bad;
            assert!(read(&changed).and_then(translate).is_err(), "{key}");
        }
        event["cursor"] = Value::Null;
        assert!(matches!(
            read(&event).unwrap(),
            Body::Occurrence { cursor: None, .. }
        ));
    }

    #[test]
    fn controls_are_disjoint_and_verification_ends_at_the_receiver() {
        let nonce = challenge();
        let echo = serde_json::to_vec(&json!({"challenge":nonce})).unwrap();
        assert!(verify_echo(&nonce, &echo));
        assert!(!verify_echo(&challenge(), &echo));
        assert!(!verify_echo(&nonce, RAW));
        assert!(translate(decode(MESSAGE, RAW).unwrap()).is_err());
        let gap = decode("msg_gap_1", br#"{"type":"gap","cursor":null}"#).unwrap();
        assert!(matches!(gap, Body::Gap { cursor: None }));
        assert_eq!(
            translate(gap).unwrap(),
            json!({"type":"gap","cursor":"safe"})
        );
        let end = decode("msg_terminated_1",br#"{"type":"terminated","error":{"code":-32024,"message":"private","data":{"path":"hidden"}}}"#).unwrap();
        let public = translate(end).unwrap();
        assert_eq!(public["error"]["code"], -32024);
        assert!(!public.to_string().contains("private"));
        assert!(public["error"].get("data").is_none());
        assert!(message_id(&public).starts_with("msg_terminated_"));
        for bytes in [
            br#"{"type":"gap"}"#.as_slice(),
            br#"{"type":"gap","cursor":false}"#,
            br#"{"type":"gap","cursor":null,"eventId":"bad"}"#,
            RAW,
        ] {
            assert!(decode("msg_gap_1", bytes).is_err());
        }
    }
}
