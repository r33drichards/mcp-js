//! Exercise both signed HTTPS legs through a TLS terminator on loopback.
//! The producer and receiver outlive both proxy processes.
use super::{PYTHON, VERSION, launch_http, modify_policies, server};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::{process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
    time::{sleep, timeout},
};

const SCRIPT: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/mcp_webhooks.py"
);
const NAME: &str = "east__issue";
const EVENTS: &str = "io.modelcontextprotocol/events";

struct Receiver {
    _peer: Child,
    root: tempfile::TempDir,
    origin: String,
    http: String,
    client: reqwest::Client,
}

impl Receiver {
    async fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let mut peer = Command::new(PYTHON)
            .arg(SCRIPT)
            .arg(root.path())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut stdout = BufReader::new(peer.stdout.take().unwrap()).lines();
        let line = stdout.next_line().await.unwrap().unwrap();
        let info: Value = serde_json::from_str(&line).unwrap();
        Self {
            _peer: peer,
            root,
            origin: info["origin"].as_str().unwrap().into(),
            http: info["http"].as_str().unwrap().into(),
            client: reqwest::Client::new(),
        }
    }

    fn registration(&self, key: u8) -> Value {
        json!({"name": NAME, "arguments":{}, "cursor":null, "ttlMs":300_000, "delivery":{
            "mode":"webhook", "url":format!("{}/consumer",self.origin),
            "secret":format!("whsec_{}", STANDARD.encode([key; 32]))
        }})
    }

    async fn control(&self, request: Value) -> Value {
        self.client
            .post(format!("{}/control", self.http))
            .json(&request)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    async fn observe(&self, ready: impl Fn(&Value) -> bool) -> Value {
        timeout(Duration::from_secs(25), async {
            loop {
                let record = self.control(json!({})).await;
                if ready(&record) {
                    break record;
                }
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("webhook delivery did not reach expected state")
    }

    async fn proxy(&self, revoked: bool) -> Proxy {
        let dir = self.root.path();
        let sources = json!([{
            "name":"east", "transport":"http", "url":format!("{}/mcp", self.http),
            "webhooks":{
                "receiver_origin":self.origin, "destinations":[format!("{}/consumer",self.origin)],
                "key_env":"MCP_TEST_WEBHOOK_KEY",
                "ca_pem":std::fs::read_to_string(dir.join("ca.pem")).unwrap()
            }
        }]);
        let mut command = server(dir, false, sources, false);
        if revoked {
            modify_policies(dir, |policies| {
                policies["mcp_proxy"] = json!({"policies":[{
                    "url":r#"inline:rego:package revoked
                        import rego.v1
                        default allow := true
                        allow := false if { input.operation == "notifications/events/webhook" }"#,
                    "rule":"data.revoked.allow"
                }]});
            });
        }
        command
            .arg("--sqlite-path")
            .arg(dir.join("hooks.sqlite"))
            .env("MCP_TEST_WEBHOOK_KEY", STANDARD.encode([22; 32]));
        let (child, url, token) = launch_http(command).await;
        let port = reqwest::Url::parse(&url).unwrap().port().unwrap();
        self.control(json!({"proxy":port})).await;
        Proxy {
            child,
            url,
            token,
            client: self.client.clone(),
        }
    }
}

struct Proxy {
    child: Child,
    url: String,
    token: String,
    client: reqwest::Client,
}

impl Proxy {
    async fn rpc(&self, method: &str, mut params: Value) -> Value {
        params["_meta"] = json!({
            "io.modelcontextprotocol/protocolVersion":VERSION,
            "io.modelcontextprotocol/clientInfo":{"name":"receiver","version":"1"},
            "io.modelcontextprotocol/clientCapabilities":{"extensions":{EVENTS:{}}}
        });
        let mut request = self
            .client
            .post(&self.url)
            .bearer_auth(&self.token)
            .header("Accept", "application/json, text/event-stream")
            .header("MCP-Protocol-Version", VERSION)
            .header("Mcp-Method", method);
        if let Some(name) = params["name"].as_str() {
            request = request.header("Mcp-Name", name);
        }
        let response = request
            .json(&json!({
                "jsonrpc":"2.0", "id":1, "method":method,"params":params
            }))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        let data = response
            .lines()
            .find_map(|l| l.strip_prefix("data:"))
            .unwrap_or(&response);
        serde_json::from_str(data)
            .unwrap_or_else(|_| panic!("invalid {method} response: {response}"))
    }
}

fn attempts(record: &Value) -> &[Value] {
    record["attempts"].as_array().unwrap()
}

fn event(id: &str) -> Value {
    json!({"id":format!("msg_{id}"),"payload":{
        "eventId":id, "name":"issue", "timestamp":"2026-08-01T12:01:00Z",
        "data":{"state":"closed"}, "cursor":format!("after-{id}")
    }})
}

#[tokio::test]
async fn refresh_reports_suspension_then_reactivates_pending_delivery() {
    timeout(Duration::from_secs(45), async {
        let receiver = Receiver::new().await;
        let mut proxy = receiver.proxy(false).await;
        let subscribe = || proxy.rpc("events/subscribe", receiver.registration(11));
        let granted = subscribe().await;
        assert!(granted["result"]["id"].is_string(), "{granted}");
        // All five failed attempts belong to one message. No other event is
        // needed to wake the queue once the consumer refreshes the lease.
        let failed = receiver
            .observe(|r| attempts(r).iter().filter(|a| a["status"] == 503).count() >= 5)
            .await;
        let id = &attempts(&failed)[1]["id"];
        assert!(attempts(&failed)[1..].iter().all(|a| a["id"] == *id));
        receiver.control(json!({"blocked":false})).await;
        let resumed = subscribe().await;
        let status = &resumed["result"]["deliveryStatus"];
        assert_eq!(status["active"], false, "{resumed}");
        assert_eq!(status["lastError"], "http_5xx");
        assert!(status["failedSince"].is_string());

        let delivered = receiver
            .observe(|r| {
                attempts(r)
                    .iter()
                    .any(|a| a["id"] == *id && a["status"] == 200)
            })
            .await;
        assert_eq!(
            attempts(&delivered)
                .iter()
                .filter(|a| a["body"]["type"] == "verification")
                .count(),
            1
        );
        let healthy = subscribe().await;
        let status = &healthy["result"]["deliveryStatus"];
        assert_eq!(status["active"], true, "{healthy}");
        assert_eq!(status.get("lastError"), Some(&Value::Null));
        assert!(status["lastDeliveryAt"].is_string());
        proxy.child.kill().await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn permanent_rejection_skips_one_event_and_revocation_discards_the_queue() {
    timeout(Duration::from_secs(45), async {
        let receiver = Receiver::new().await;
        receiver.control(json!({"permanentFirst":true})).await;
        let mut proxy = receiver.proxy(false).await;
        let granted = proxy
            .rpc("events/subscribe", receiver.registration(11))
            .await;
        assert!(granted["result"]["id"].is_string(), "{granted}");

        // The receiver declines the first delivery with 410. The following
        // event must reach the receiver even while it would be retrying.
        assert_eq!(receiver.control(event("second")).await, 202);
        let record = receiver
            .observe(|r| {
                attempts(r)
                    .iter()
                    .any(|a| a["body"]["eventId"] == "second" && a["status"] == 503)
            })
            .await;
        let first: Vec<_> = attempts(&record)
            .iter()
            .filter(|a| a["body"]["eventId"] == "first")
            .collect();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0]["status"], 410);
        let refreshed = proxy
            .rpc("events/subscribe", receiver.registration(11))
            .await;
        assert_eq!(
            refreshed["result"]["deliveryStatus"]["lastError"],
            "http_5xx"
        );
        proxy.child.kill().await.unwrap();

        receiver.control(json!({"blocked":false})).await;
        let mut revoked = receiver.proxy(true).await;
        let closed = receiver.observe(|r| r["unsubscribes"] == 1).await;
        assert!(
            !attempts(&closed)
                .iter()
                .any(|a| a["body"]["eventId"].is_string() && a["status"] == 200)
        );
        assert!(receiver.control(event("late")).await.as_u64().unwrap() >= 400);
        revoked.child.kill().await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn shorter_producer_lease_is_renewed_until_consumer_expiry() {
    timeout(Duration::from_secs(35), async {
        let receiver = Receiver::new().await;
        receiver.control(json!({"leaseMs":1_000})).await;
        let mut proxy = receiver.proxy(false).await;
        let mut registration = receiver.registration(11);
        registration["ttlMs"] = json!(4_500);
        let granted = proxy.rpc("events/subscribe", registration).await;
        assert!(granted["result"]["refreshBefore"].is_string(), "{granted}");
        // A retriable 503 keeps the queue nonempty when the customer lease
        // expires. Only the producer lease may have been auto-renewed.
        let expired = receiver.observe(|r| r["unsubscribes"] == 1).await;
        assert!(expired["subscribes"].as_u64().unwrap() > 1);
        assert!(attempts(&expired).iter().any(|a| a["status"] == 503));
        receiver.control(json!({"blocked":false})).await;
        assert!(receiver.control(event("expired")).await.as_u64().unwrap() >= 400);
        proxy.child.kill().await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn signed_delivery_recovers_rotates_and_stops_after_cleanup() {
    timeout(Duration::from_secs(75), async {
        let receiver = Receiver::new().await;
        let mut proxy = receiver.proxy(false).await;
        let types = proxy.rpc("events/list", json!({})).await;
        assert_eq!(
            types["result"]["events"][0]["delivery"],
            json!(["webhook"]),
            "{types}"
        );
        let mut invalid = receiver.registration(11);
        invalid["delivery"]["url"] = json!(format!("{}/other", receiver.origin));
        assert!(proxy.rpc("events/subscribe", invalid).await["error"].is_object());
        assert!(attempts(&receiver.control(json!({})).await).is_empty());

        receiver.control(json!({"rejectChallenge":true})).await;
        let rejected = proxy
            .rpc("events/subscribe", receiver.registration(11))
            .await;
        assert_eq!(rejected["error"]["code"], -32027, "{rejected}");
        assert_eq!(rejected["error"]["data"]["reason"], "challenge_failed");
        let record = receiver.control(json!({"rejectChallenge":false})).await;
        assert_eq!(record["subscribes"], 0);

        let subscribed = proxy
            .rpc("events/subscribe", receiver.registration(11))
            .await;
        let result = &subscribed["result"];
        assert!(result["refreshBefore"].is_string(), "{subscribed}");
        assert_eq!(result.get("cursor"), Some(&Value::Null));
        let id = result["id"].as_str().unwrap();
        assert_ne!(id, "source-registration");
        let record = receiver
            .observe(|r| attempts(r).iter().any(|a| a["status"] == 503))
            .await;
        assert_eq!(record["challenges"], 1);
        assert!(record["corrupt"].as_u64().unwrap() >= 400);
        assert_eq!(record["early"], 202);
        assert_eq!(record["duplicate"], 204);
        let challenge = &attempts(&record)[0];
        assert_eq!(challenge["body"]["type"], "verification");
        assert_eq!(challenge["subscription"], id);
        assert_eq!(challenge["signers"], json!([11]));
        let failed = &attempts(&record)[1];
        assert_ne!(failed["id"], "msg_first");
        assert_eq!(failed["body"]["name"], NAME);
        assert_eq!(failed["body"]["eventId"], "first");
        assert_eq!(failed["body"]["data"], json!({"state":"open"}));
        assert_ne!(failed["body"]["cursor"], "after-first");

        // Keep the receiver unavailable until the old process has stopped.
        let refresh = proxy
            .rpc("events/subscribe", receiver.registration(12))
            .await;
        assert_eq!(refresh["result"]["id"], id, "{refresh}");
        assert_eq!(refresh["result"]["deliveryStatus"]["lastError"], "http_5xx");
        assert_eq!(refresh["result"].get("cursor"), Some(&Value::Null));
        proxy.child.kill().await.unwrap();
        // The durable registration, queue and old rotation key must remain
        // encrypted in the database and any uncheckpointed SQLite journal.
        for entry in std::fs::read_dir(receiver.root.path()).unwrap() {
            let entry = entry.unwrap();
            if entry
                .file_name()
                .to_string_lossy()
                .starts_with("hooks.sqlite")
            {
                let bytes = std::fs::read(entry.path()).unwrap();
                for marker in [b"whsec_".as_slice(), b"after-first", b"source-registration"] {
                    assert!(!bytes.windows(marker.len()).any(|window| window == marker));
                }
            }
        }
        receiver.control(json!({"blocked":false})).await;
        let mut proxy = receiver.proxy(false).await;
        let replay = receiver
            .observe(|r| {
                attempts(r)
                    .iter()
                    .any(|a| a["body"]["eventId"] == "first" && a["status"] == 200)
            })
            .await;
        let accepted = attempts(&replay)
            .iter()
            .find(|a| a["body"]["eventId"] == "first" && a["status"] == 200)
            .unwrap();
        assert_eq!(accepted["subscription"], id);
        assert_eq!(accepted["id"], failed["id"]);
        assert_eq!(accepted["body"], failed["body"]);
        assert_eq!(accepted["signers"], json!([11, 12]));

        let gap = json!({"id":"msg_gap_after","payload":{"type":"gap","cursor":"source-gap"}});
        assert_eq!(receiver.control(gap.clone()).await, 202);
        let record = receiver
            .observe(|r| attempts(r).iter().any(|a| a["body"]["type"] == "gap"))
            .await;
        let last = attempts(&record).last().unwrap();
        assert_eq!(last["body"]["type"], "gap");
        assert_ne!(last["body"]["cursor"], "source-gap");
        assert_eq!(
            attempts(&record)
                .iter()
                .filter(|a| a["body"]["eventId"] == "first" && a["status"] == 200)
                .count(),
            1
        );

        let cancel = json!({"name":NAME,"arguments":{},
            "delivery":{"url":format!("{}/consumer", receiver.origin)}});
        let stopped = proxy.rpc("events/unsubscribe", cancel).await;
        assert!(stopped["result"].is_object(), "{stopped}");
        receiver.observe(|r| r["unsubscribes"] == 1).await;
        assert!(receiver.control(gap).await.as_u64().unwrap() >= 400);

        let fresh = proxy
            .rpc("events/subscribe", receiver.registration(12))
            .await;
        assert_eq!(fresh["result"]["id"], id, "{fresh}");
        let terminal = json!({"id":"msg_terminated_end","payload":{"type":"terminated",
            "error":{"code":-32024,"message":"private reason"}}});
        assert_eq!(receiver.control(terminal).await, 202);
        let record = receiver
            .observe(|r| {
                attempts(r)
                    .iter()
                    .any(|a| a["body"]["type"] == "terminated")
            })
            .await;
        let end = &attempts(&record).last().unwrap()["body"];
        assert_eq!(end["error"]["code"], -32024);
        assert!(!end.to_string().contains("private reason"));
        proxy.child.kill().await.unwrap();
    })
    .await
    .unwrap();
}
