//! HTTP+SSE has separate requests for stream establishment and each message.
//! Exercise that whole boundary, including prompt and watch down-conversion.
use super::{authenticate, server, stdio_source, subscriptions};
use reqwest::{Client, Response, StatusCode};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::{sleep, timeout};

struct Stream {
    connection: Response,
    buffer: String,
    http: Client,
    endpoint: String,
    token: String,
}

impl Stream {
    async fn event(&mut self) -> String {
        loop {
            if let Some(end) = self.buffer.find("\n\n") {
                let frame = self.buffer.drain(..end + 2).collect::<String>();
                if let Some(data) = frame.lines().find_map(|l| l.strip_prefix("data:")) {
                    return data.trim().to_owned();
                }
            }
            let chunk = self
                .connection
                .chunk()
                .await
                .unwrap()
                .expect("SSE disconnected");
            self.buffer.push_str(std::str::from_utf8(&chunk).unwrap());
        }
    }

    async fn next(&mut self) -> Value {
        serde_json::from_str(&self.event().await).unwrap()
    }

    async fn send(&self, request: Value) {
        let status = self
            .http
            .post(&self.endpoint)
            .bearer_auth(&self.token)
            .json(&request)
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(status, StatusCode::ACCEPTED);
    }

    async fn call(&mut self, method: &str, params: Value) -> Value {
        self.send(json!({"jsonrpc":"2.0","method":method,"id":17,"params":params}))
            .await;
        let result = self.next().await;
        assert_eq!(result["id"], 17, "{result}");
        result
    }
}

async fn exercise(enabled: bool, stateful: bool) {
    let dir = tempfile::tempdir().unwrap();
    let (west, mut watches) = subscriptions::source("west").await;
    let mut east = stdio_source(dir.path(), "east");
    east["compatibility"] = json!(["roots", "sampling"]);
    let tool_source = json!({
        "name":"zulu", "transport":"stdio", "command":super::PYTHON,
        "args":[concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/direct_tools.py"),
                "zulu",dir.path().join("zulu")]
    });
    let mut command = server(
        dir.path(),
        stateful,
        json!([east, west, tool_source]),
        false,
    );
    super::modify_policies(dir.path(), |policies| {
        policies["mcp_tools"] = json!({
            "pre":[{"url":"inline:js:function pre(i) { return i.arguments.query !== 'veto' ? {allow:true} : false }"}]
        });
    });
    let token = authenticate(&mut command).await;
    let address = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    command.arg("--sse-port").arg(address.port().to_string());
    if enabled {
        command.arg("--sse-proxy");
    }
    let mut child = command.spawn().unwrap();
    while tokio::net::TcpStream::connect(address).await.is_err() {
        assert!(child.try_wait().unwrap().is_none(), "SSE startup failed");
        sleep(Duration::from_millis(25)).await;
    }
    let http = Client::new();
    let url = format!("http://{address}/sse");
    assert_eq!(
        http.get(&url).send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    let connection = http
        .get(&url)
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let mut client = Stream {
        connection,
        http,
        buffer: String::new(),
        endpoint: String::new(),
        token,
    };
    let path = client.event().await;
    assert!(path.starts_with("/message?sessionId="));
    client.endpoint = format!("http://{address}{path}");
    let ping = json!({"jsonrpc":"2.0","id":0,"method":"ping"});
    assert_eq!(
        client
            .http
            .post(&client.endpoint)
            .json(&ping)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let init = client.call("initialize", json!({
        "protocolVersion":"2025-03-26","capabilities":{"roots":{},"sampling":{}},"clientInfo":{"name":"fixture","version":"1"}
    })).await;
    let caps = &init["result"]["capabilities"];
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26", "{init}");
    assert!(caps["resources"].is_object());
    assert!(caps["tools"].is_object());
    assert!(caps.get("extensions").is_none() && caps.get("tasks").is_none());
    assert_eq!(caps["prompts"].is_object(), enabled);
    assert_eq!(
        caps["resources"]["subscribe"].as_bool().unwrap_or_default(),
        enabled
    );
    client
        .send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
        .await;
    let docs = client.call("resources/list", json!({})).await;
    let resources = docs["result"]["resources"].as_array().unwrap();
    assert_eq!(
        resources
            .iter()
            .filter(|r| r["uri"].as_str().unwrap().starts_with("docs://"))
            .count(),
        4
    );
    assert!(docs["result"].get("ttlMs").is_none());
    if !enabled {
        assert_eq!(resources.len(), 4);
        return;
    }
    // The source speaks modern MCP. The adapter keeps both callbacks
    // on this initialized session, with no modern handle on the SSE wire.
    client
        .send(json!({"jsonrpc":"2.0","method":"resources/read","id":33,
        "params":{"uri":"east+memo:sample"}}))
        .await;
    for method in ["sampling/createMessage", "roots/list"] {
        let callback = client.next().await;
        assert_eq!(callback["method"], method, "{callback}");
        let result = if method == "roots/list" {
            json!({"roots":[{"uri":"file:///project"}]})
        } else {
            json!({"role":"assistant","model":"model-a","content":{"type":"text","text":"reply"}})
        };
        let response = json!({"jsonrpc":"2.0","id":callback["id"],"result":result});
        client.send(response.clone()).await;
        assert_eq!(
            client
                .http
                .post(&client.endpoint)
                .bearer_auth(&client.token)
                .json(&response)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
    }
    let read = client.next().await;
    assert_eq!(read["id"], 33);
    assert_eq!(read["result"]["contents"][0]["text"], "complete", "{read}");
    for method in [
        "skills/list",
        "subscriptions/listen",
        "tasks/get",
        "server/discover",
    ] {
        let result = client.call(method, json!({})).await;
        assert_eq!(result["error"]["code"], -32601, "{result}");
    }
    let tools = client.call("tools/list", json!({})).await;
    assert!(
        tools["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == "run_js")
    );
    let listed = tools["result"]["tools"].as_array().unwrap();
    let direct = listed.iter().find(|t| t["name"] == "zulu__search").unwrap();
    assert!(direct.get("_meta").is_none() && direct.get("outputSchema").is_none());
    let search = |query: &str| json!({"name":"zulu__search","arguments":{"query":query}});
    assert!(
        client
            .call("tools/call", search("veto"))
            .await
            .get("error")
            .is_some()
    );
    let result = client.call("tools/call", search("legacy")).await;
    assert_eq!(result["result"]["content"][0]["text"], "legacy", "{result}");
    assert_eq!(result["result"]["content"][2]["text"], "zulu+docs://readme");
    assert!(result["result"].get("structuredContent").is_none());
    assert_eq!(
        std::fs::read_to_string(dir.path().join("zulu"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    let uri = "east+memo:http-only";
    let result = client.call("resources/read", json!({"uri":uri})).await;
    assert_eq!(result["result"]["contents"][0]["text"], "east", "{result}");
    assert_eq!(result["result"]["contents"][0]["uri"], uri);
    assert!(result["result"].get("resultType").is_none());
    let denied = client
        .call("resources/read", json!({"uri":"east+memo:denied"}))
        .await;
    assert_eq!(denied["error"]["code"], -32001);
    let prompt = client
        .call("prompts/get", json!({"name":"east__review"}))
        .await;
    assert_eq!(
        prompt["result"]["messages"][0]["content"]["text"], "east+docs://readme",
        "{prompt}"
    );
    let qualified = "west+docs://readme";
    for disconnect in [false, true] {
        client.send(json!({"jsonrpc":"2.0","id":25,"method":"resources/subscribe","params":{"uri":qualified}})).await;
        let first = client.next().await;
        assert!(first.get("error").is_none(), "{first}");
        let second = client.next().await;
        let (ack, update) = if first.get("id").is_some() {
            (first, second)
        } else {
            (second, first)
        };
        assert_eq!(ack["result"], json!({}));
        assert_eq!(update["method"], "notifications/resources/updated");
        assert_eq!(update["params"], json!({"uri":qualified}));
        let watch = watches.recv().await.unwrap();
        if disconnect {
            let Stream {
                http,
                token,
                endpoint,
                connection,
                ..
            } = client;
            drop(connection);
            watch.closed.await.unwrap();
            assert_eq!(
                http.post(endpoint)
                    .bearer_auth(token)
                    .json(&ping)
                    .send()
                    .await
                    .unwrap()
                    .status(),
                StatusCode::NOT_FOUND
            );
            break;
        }
        let result = client
            .call("resources/unsubscribe", json!({"uri":qualified}))
            .await;
        assert_eq!(result["result"], json!({}));
        watch.closed.await.unwrap();
    }
}

#[tokio::test]
async fn legacy_sse_is_local_by_default_and_binds_opted_in_requests_to_the_stream() {
    for (enabled, stateful) in [(false, false), (true, false), (true, true)] {
        timeout(Duration::from_secs(45), exercise(enabled, stateful))
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn sse_proxy_requires_both_the_legacy_listener_and_authentication() {
    let dir = tempfile::tempdir().unwrap();
    for args in [vec!["--sse-proxy"], vec!["--sse-proxy", "--sse-port", "0"]] {
        let mut command = server(dir.path(), false, json!([]), false);
        let output = timeout(Duration::from_secs(10), command.args(args).output())
            .await
            .unwrap()
            .unwrap();
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains("--sse-proxy requires --sse-port and --jwks-url")
        );
    }
}
