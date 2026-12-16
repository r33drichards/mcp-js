//! Black-box SEP-2640 tests. No SDK types are used to decode the wire.
#[path = "support/approval.rs"]
mod approval;
#[path = "support/jwks.rs"]
mod jwks;
#[path = "support/s3.rs"]
mod s3;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use jwks::*;
use reqwest::Client;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fs, path::Path, process::Stdio, sync::atomic::Ordering};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::Mutex,
    time::{Duration, sleep, timeout},
};

const VERSION: &str = "2026-07-28";
const EXT: &str = "io.modelcontextprotocol/skills";
const REV: &str = "io.github.r33drichards.mcp-js/revision";
const HOST: &str = "skill://host/daily/SKILL.md";
const SHARED: &str = "skill://fs/daily/SKILL.md";
const AGENT: &str = "skill://agent/notebook/daily/SKILL.md";
const LABEL: &str = "__mcp_skills__/notebook";
const DAILY: &str = "---\nname: daily\ndescription: Summarize the day.\n---\nList decisions.\n";

fn meta() -> Value {
    json!({"io.modelcontextprotocol/protocolVersion":VERSION,
        "io.modelcontextprotocol/clientInfo":{"name":"skills-test","version":"1"},
        "io.modelcontextprotocol/clientCapabilities":{}})
}

fn policies(storage: bool) -> String {
    let grant = json!({"policies":[{"url":"inline:rego:package fixture\ndefault allow = true","rule":"data.fixture.allow"}]});
    let mut policies = json!({"skills":{"policies":[{"url":format!(r#"inline:rego:package mcp.skills
default allow = false
allow if {{
    input.principal.transport == "stdio"
}}
allow if {{
    input.principal.subject == "{EXPECTED_SUBJECT}"
    not blocked
}}
blocked if {{ input.mcp_headers.deny == "all" }}
blocked if {{ input.mcp_headers.deny == "file"; endswith(input.uri, "/asset.bin") }}
blocked if {{ input.mcp_headers.deny == "writes"; input.operation in {{"edit","register"}} }}
"#)}]}});
    if storage {
        policies["filesystem"] = grant.clone();
        policies["fs_snapshot"] = grant;
    }
    approval::merge(policies)
}

struct Server {
    child: Child,
    client: Client,
    url: String,
    pipes: Option<Mutex<(ChildStdin, BufReader<ChildStdout>)>>,
    jwks: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some(task) = &self.jwks {
            task.abort();
        }
    }
}

impl Server {
    async fn start(
        dir: &Path,
        http: bool,
        config: Value,
        sqlite: bool,
        s3: Option<&s3::S3>,
    ) -> Self {
        let storage = config.get("snapshot").is_some() || config.get("agent").is_some();
        let mut command = Command::new(env!("CARGO_BIN_EXE_server"));
        command
            .current_dir(dir)
            .kill_on_drop(true)
            .args(["--heap-store", "none", "--session-db-path"])
            .arg(dir.join("local"))
            .arg("--policies-json")
            .arg(
                fs::read_to_string(dir.join("policies.json")).unwrap_or_else(|_| policies(storage)),
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(
                fs::File::create(dir.join("stderr.log")).unwrap(),
            ));
        if !config.is_null() {
            let path = dir.join("server.json");
            fs::write(&path, json!({"skills":config}).to_string()).unwrap();
            command.arg("--config").arg(path);
        }
        if storage {
            command.args([
                "--fs-store",
                if s3.is_some() { "s3" } else { "dir" },
                "--fs-passthrough",
            ]);
            if sqlite {
                command.arg("--sqlite-path").arg(dir.join("db.sqlite"));
            }
            if let Some(objects) = s3 {
                objects.configure(&mut command);
                command
                    .arg("--cache-dir")
                    .arg(dir.join(uuid::Uuid::new_v4().to_string()));
            }
        }
        let mut url = String::new();
        let mut jwks = None;
        if http {
            let (keys, task) = start_jwks_server().await;
            jwks = Some(task);
            let port = std::net::TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
                .port();
            url = format!("http://127.0.0.1:{port}");
            command.args([
                "--http-port",
                &port.to_string(),
                "--bind-host",
                "127.0.0.1",
                "--jwks-url",
                &keys,
                "--allow-insecure-loopback-jwks",
                "--jwks-issuer",
                EXPECTED_ISSUER,
                "--jwks-audience",
                EXPECTED_AUDIENCE,
                "--jwks-subject",
                EXPECTED_SUBJECT,
                "--jwks-algorithm",
                "HS256",
            ]);
        }
        let mut child = command.spawn().unwrap();
        let pipes = if http {
            timeout(Duration::from_secs(15), async {
                loop {
                    assert!(
                        child.try_wait().unwrap().is_none(),
                        "server exited during startup: {}",
                        fs::read_to_string(dir.join("stderr.log")).unwrap()
                    );
                    if tokio::net::TcpStream::connect(url.strip_prefix("http://").unwrap())
                        .await
                        .is_ok()
                    {
                        break;
                    }
                    sleep(Duration::from_millis(30)).await;
                }
            })
            .await
            .expect("HTTP ready");
            None
        } else {
            Some(Mutex::new((
                child.stdin.take().unwrap(),
                BufReader::new(child.stdout.take().unwrap()),
            )))
        };
        let client = Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .unwrap();
        Self {
            child,
            url,
            client,
            pipes,
            jwks,
        }
    }

    async fn stop(mut self) {
        if self.pipes.take().is_none() {
            #[cfg(unix)]
            unsafe {
                libc::kill(self.child.id().unwrap() as i32, libc::SIGINT);
            }
        }
        if timeout(Duration::from_secs(5), self.child.wait())
            .await
            .is_err()
        {
            self.child.kill().await.unwrap();
        }
    }

    fn post(&self, client: &Client, message: &Value, token: &str) -> reqwest::RequestBuilder {
        let method = message["method"].as_str().unwrap();
        let req = client
            .post(format!("{}/mcp", self.url))
            .bearer_auth(token)
            .header("accept", "application/json, text/event-stream")
            .header("mcp-protocol-version", VERSION)
            .header("mcp-method", method)
            .json(message);
        match method {
            "tools/call" => req.header("mcp-name", message["params"]["name"].as_str().unwrap()),
            "resources/read" => req.header("mcp-name", message["params"]["uri"].as_str().unwrap()),
            _ => req,
        }
    }

    async fn request(&self, method: &str, mut params: Value, deny: &str) -> Value {
        if params.get("_meta").is_none() {
            params["_meta"] = meta();
        }
        let message = json!({"jsonrpc":"2.0","id":1,"method":method,"params":params});
        if let Some(pipes) = &self.pipes {
            let mut pipes = pipes.lock().await;
            pipes
                .0
                .write_all(format!("{message}\n").as_bytes())
                .await
                .unwrap();
            let mut line = String::new();
            timeout(Duration::from_secs(30), pipes.1.read_line(&mut line))
                .await
                .unwrap()
                .unwrap();
            return serde_json::from_str(&line)
                .unwrap_or_else(|_| panic!("bad response to {method}: {line}"));
        }
        let mut request = self.post(&self.client, &message, &valid_token());
        if !deny.is_empty() {
            request = request.header("x-mcp-deny", deny);
        }
        let response = request.send().await.unwrap();
        let status = response.status();
        let body = response.text().await.unwrap();
        let data = body
            .lines()
            .find_map(|l| l.strip_prefix("data:"))
            .unwrap_or(&body);
        let response: Value =
            serde_json::from_str(data).unwrap_or_else(|_| panic!("{method}: {status} {body}"));
        assert!(
            status.is_success() || response["error"]["code"].is_number(),
            "{method}: {status} {body}"
        );
        response
    }

    async fn rpc(&self, method: &str, params: Value) -> Value {
        let wire = self.request(method, params, "").await;
        assert!(wire.get("error").is_none(), "{method}: {wire}");
        let result = &wire["result"];
        let schema = match method {
            "skills/get" => "GetSkillResult",
            "skills/list" => "ListSkillsResult",
            "resources/directory/read" => "ReadResourceDirectoryResult",
            "resources/read" => "ReadResourceResult",
            _ => "",
        };
        if !schema.is_empty() || method == "resources/list" {
            assert_eq!(result["resultType"], "complete");
            assert_eq!(result["ttlMs"], 0);
            assert_eq!(result["cacheScope"], "private");
            if !schema.is_empty() {
                let mut doc: Value =
                    serde_json::from_str(include_str!("fixtures/skills/schema.json")).unwrap();
                doc["$ref"] = json!(format!("#/$defs/{schema}"));
                let validator = jsonschema::validator_for(&doc).unwrap();
                validator.validate(result).unwrap();
            }
        }
        result.clone()
    }

    async fn tool(&self, name: &str, arguments: Value) -> Value {
        let result = self
            .rpc("tools/call", json!({"name":name,"arguments":arguments}))
            .await;
        assert_ne!(result["isError"], true, "{name}: {result}");
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
    }

    async fn read(&self, uri: &str) -> Vec<u8> {
        let r = self.rpc("resources/read", json!({"uri":uri})).await;
        assert_eq!(r["contents"].as_array().unwrap().len(), 1);
        let content = &r["contents"][0];
        assert_eq!(content["uri"], uri);
        if uri.ends_with("SKILL.md") {
            assert_eq!(content["mimeType"], "text/markdown");
        }
        if let Some(text) = content["text"].as_str() {
            text.as_bytes().to_vec()
        } else {
            STANDARD.decode(content["blob"].as_str().unwrap()).unwrap()
        }
    }

    async fn invalid(&self, method: &str, params: Value) {
        let wire = self.request(method, params, "").await;
        assert_eq!(wire["error"]["code"], -32602, "{method}: {wire}");
    }
}

fn fixture(root: &Path) {
    fs::create_dir_all(root.join("daily/references/empty")).unwrap();
    fs::create_dir_all(root.join("daily/nested")).unwrap();
    fs::write(root.join("daily/SKILL.md"), DAILY).unwrap();
    fs::write(root.join("daily/asset.bin"), [0, 255, 2]).unwrap();
    fs::write(root.join("daily/references/note.md"), "note").unwrap();
    fs::write(root.join("daily/nested/SKILL.md"),"---\nname: nested\ndescription: Nested skill\nmetadata: {key: value}\nallowed-tools: example\n---\n").unwrap();
    for i in 0..32 {
        let path = root.join(format!("other-{i}"));
        fs::create_dir_all(&path).unwrap();
        fs::write(
            path.join("SKILL.md"),
            format!("---\nname: other-{i}\ndescription: Other\n---\n"),
        )
        .unwrap();
    }
}

#[tokio::test]
async fn discovery_and_verified_reads_on_both_transports() {
    for http in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let root = dir.join("host");
        fs::create_dir(&root).unwrap();
        let server = Server::start(dir, http, Value::Null, false, None).await;
        let info = server.rpc("server/discover", json!({})).await;
        assert!(info["capabilities"]["extensions"][EXT].is_null());
        assert_eq!(
            server.request("skills/list", json!({}), "").await["error"]["code"],
            -32601
        );
        server.stop().await;

        let config = json!({"host_dir":root});
        let server = Server::start(dir, http, config.clone(), false, None).await;
        let info = server.rpc("server/discover", json!({})).await;
        assert_eq!(
            info["capabilities"]["extensions"][EXT]["directoryRead"], true,
            "{info}"
        );
        assert!(info["capabilities"]["resources"].is_object());
        assert_eq!(
            server.rpc("skills/list", json!({})).await["skills"],
            json!([])
        );
        fixture(&root);
        assert_eq!(
            server.rpc("skills/list", json!({})).await["skills"],
            json!([])
        );
        server.stop().await;
        let server = Server::start(dir, http, config, false, None).await;
        let skill = server.rpc("skills/get", json!({"uri":HOST})).await["skill"].clone();
        let page = server.rpc("skills/list", json!({})).await;
        let cursor = &page["nextCursor"];
        assert!(cursor.is_string());
        let last = server.rpc("skills/list", json!({"cursor":cursor})).await;
        assert!(last["nextCursor"].is_null());
        assert_eq!(page["skills"][0], skill);
        let entries = page["skills"]
            .as_array()
            .unwrap()
            .iter()
            .chain(last["skills"].as_array().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(entries.len(), 34);
        let mut partial = meta();
        partial
            .as_object_mut()
            .unwrap()
            .remove("io.modelcontextprotocol/clientCapabilities");
        server
            .invalid("skills/list", json!({"_meta":partial}))
            .await;
        assert!(
            entries
                .windows(2)
                .all(|p| p[0]["uri"].as_str() < p[1]["uri"].as_str())
        );
        for (entry, paths) in [
            (
                entries[0],
                vec![
                    "SKILL.md",
                    "references/note.md",
                    "nested/SKILL.md",
                    "asset.bin",
                ],
            ),
            (entries[1], vec!["nested/SKILL.md"]),
        ] {
            let expected = paths
                .iter()
                .map(|path| {
                    (
                        format!("skill://host/daily/{path}"),
                        fs::read(root.join("daily").join(path)).unwrap(),
                    )
                })
                .collect::<BTreeMap<_, _>>();
            let files = entry["resources"].as_array().unwrap();
            assert_eq!(files.len(), expected.len());
            let mut actual = BTreeMap::new();
            for file in files {
                let uri = file["uri"].as_str().unwrap();
                let bytes = server.read(uri).await;
                assert_eq!(file["size"], bytes.len());
                assert_eq!(
                    file["digest"],
                    format!("sha256:{:x}", Sha256::digest(&bytes))
                );
                actual.insert(uri.to_owned(), bytes);
            }
            assert_eq!(actual, expected);
            let md = std::str::from_utf8(&actual[entry["uri"].as_str().unwrap()]).unwrap();
            let parsed: Value = serde_yaml::from_str(md.split("---").nth(1).unwrap()).unwrap();
            assert_eq!(entry["frontmatter"], parsed);
        }
        let list = server.rpc("resources/list", json!({})).await;
        assert!(list["nextCursor"].is_string());
        assert!(
            list["resources"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["uri"] == HOST)
        );
        let rest = server
            .rpc("resources/list", json!({"cursor":list["nextCursor"]}))
            .await;
        assert!(rest["nextCursor"].is_null());
        let visible = [list, rest]
            .iter()
            .flat_map(|page| page["resources"].as_array().unwrap())
            .map(|r| r["uri"].as_str().unwrap().to_owned())
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(visible.len(), entries.len() + 4);
        assert!(
            entries
                .iter()
                .all(|s| visible.contains(s["uri"].as_str().unwrap()))
        );
        assert!(!server.read("docs://readme").await.is_empty());
        let root_page = server
            .rpc("resources/directory/read", json!({"uri":"skill://host"}))
            .await;
        let dir_cursor = &root_page["nextCursor"];
        assert!(dir_cursor.is_string());
        let final_page = server
            .rpc(
                "resources/directory/read",
                json!({"uri":"skill://host","cursor":dir_cursor}),
            )
            .await;
        assert_eq!(final_page["resources"].as_array().unwrap().len(), 1);
        assert!(final_page["nextCursor"].is_null());
        server
            .invalid(
                "resources/directory/read",
                json!({"uri":"skill://host/daily","cursor":dir_cursor}),
            )
            .await;
        if http {
            // Same visible entries but a different policy context.
            assert_eq!(
                server
                    .request("skills/list", json!({"cursor":cursor}), "other")
                    .await["error"]["code"],
                -32602
            );
        }
        let children = server
            .rpc(
                "resources/directory/read",
                json!({"uri":"skill://host/daily"}),
            )
            .await;
        assert_eq!(children["resources"].as_array().unwrap().len(), 4);
        assert_eq!(children["resources"][2]["mimeType"], "inode/directory");
        assert_eq!(children["resources"][2]["uri"], "skill://host/daily/nested");
        assert_eq!(
            server
                .rpc(
                    "resources/directory/read",
                    json!({"uri":"skill://host/daily/references/empty"})
                )
                .await["resources"],
            json!([])
        );
        server
            .invalid("resources/list", json!({"cursor":cursor}))
            .await;
        server
            .invalid("resources/directory/read", json!({"uri":HOST}))
            .await;
        for uri in [
            "skill://host/daily",
            "skill://host/daily/../SKILL.md",
            "skill://host/daily%2fSKILL.md",
            "skill://host/missing/SKILL.md",
            "docs://unknown",
        ] {
            server.invalid("resources/read", json!({"uri":uri})).await;
            server.invalid("skills/get", json!({"uri":uri})).await;
        }
        if http {
            for (method, uri) in [
                ("skills/get", HOST),
                ("resources/read", HOST),
                ("resources/directory/read", "skill://host/daily"),
            ] {
                assert_eq!(
                    server.request(method, json!({"uri":uri}), "all").await["error"]["code"],
                    -32602
                );
            }
            assert_eq!(
                server
                    .request("skills/get", json!({"uri":HOST}), "file")
                    .await["error"]["code"],
                -32602
            );
            assert_eq!(
                server.request("skills/list", json!({}), "all").await["result"]["skills"],
                json!([])
            );
        }
        server.stop().await;
    }
}

fn registration(asset: &[u8]) -> Value {
    json!({"name":"daily","files":[{"path":"SKILL.md","text":DAILY},{"path":"asset.bin","blob":STANDARD.encode(asset)}]})
}

fn edit(rev: &Value, text: &str) -> Value {
    json!({"uri":AGENT,"expectedRevision":rev,"files":[
        {"path":"SKILL.md","text":format!("{DAILY}{text}")},
        {"path":"references/format.md","text":text}]})
}

#[tokio::test]
async fn acknowledged_skill_edit_survives_immediate_stdio_termination() {
    let dir = tempfile::tempdir().unwrap();
    let config = json!({"agent":{"id":"notebook","allow_edits":true}});
    let mut server = Server::start(dir.path(), false, config.clone(), false, None).await;
    let created = server.tool("register_skill", registration(b"asset")).await;
    let updated = server
        .tool("edit_skill", edit(&created["revision"], "updated"))
        .await;
    // A stdio client can terminate its child as soon as it receives the reply.
    // Do not give sled a graceful shutdown or rely on its periodic flush.
    server.child.kill().await.unwrap();

    let reader = Server::start(dir.path(), false, config, false, None).await;
    let manifest = reader.rpc("skills/get", json!({"uri":AGENT})).await;
    assert_eq!(manifest["skill"]["_meta"][REV], updated["revision"]);
    assert_eq!(
        reader.read(AGENT).await,
        format!("{DAILY}updated").as_bytes()
    );
    reader.stop().await;
}

#[tokio::test]
async fn failed_label_flush_reports_an_uncertain_publication() {
    let dir = tempfile::tempdir().unwrap();
    let mut policy: Value = serde_json::from_str(&policies(true)).unwrap();
    policy["service"] = json!({"policies":[{"url":r#"inline:rego:package mcp.service
default allow = true
allow = false if {
    input.operation == "metadataFlush"
    input.metadata.domain == "labels"
}
"#}]});
    fs::write(dir.path().join("policies.json"), policy.to_string()).unwrap();
    let config = json!({"agent":{"id":"notebook","allow_edits":true}});
    let server = Server::start(dir.path(), false, config, false, None).await;
    let result = server
        .rpc(
            "tools/call",
            json!({"name":"register_skill","arguments":registration(b"asset")}),
        )
        .await;
    assert_eq!(result["isError"], true);
    assert!(
        result["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("outcome unknown")
    );
    // The CAS took effect. Callers must reconcile instead of replaying it.
    assert_eq!(server.read(AGENT).await, DAILY.as_bytes());
    server.stop().await;
}

async fn seed(server: &Server, version: &str) -> String {
    let text = serde_json::to_string(&format!("{DAILY}{version}")).unwrap();
    let code = format!("await fs.writeFile('/work/skills/daily/SKILL.md', {text});");
    let result = server
        .tool("run_js", json!({"code":code,"wait":true}))
        .await;
    assert_eq!(result["status"], "completed", "{result}");
    result["fs"].as_str().unwrap().to_owned()
}

async fn check_tools(server: &Server, enabled: bool) {
    let listed = server.rpc("tools/list", json!({})).await;
    let docs: Value = serde_json::from_slice(&server.read("docs://tools").await).unwrap();
    for catalog in [listed, docs] {
        for name in ["register_skill", "edit_skill"] {
            assert_eq!(
                catalog["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|t| t["name"] == name),
                enabled
            );
        }
    }
}

#[tokio::test]
async fn mixed_sources_publication_pinning_and_cold_restart() {
    for (http, sqlite, remote) in [
        (false, false, false),
        (true, true, false),
        (false, true, true),
        (true, false, true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("skills");
        fixture(&root);
        let s3 = if remote {
            Some(s3::S3::start().await)
        } else {
            None
        };
        let mut config = json!({"host_dir":root,"snapshot":{"label":"handbook","root":"/work/skills"},
            "agent":{"id":"notebook","allow_edits":true}});
        let server = Server::start(dir.path(), http, config.clone(), sqlite, s3.as_ref()).await;
        let first = seed(&server, "one").await;
        server
            .invalid("resources/read", json!({"uri":SHARED}))
            .await;
        let result = server
            .tool("fs_push", json!({"label":"handbook","ca_id":first}))
            .await;
        assert_eq!(result["status"], "advanced", "{result}");
        assert_eq!(server.read(HOST).await, DAILY.as_bytes());
        let second = seed(&server, "two").await;
        assert_eq!(server.read(SHARED).await, format!("{DAILY}one").as_bytes());
        server
            .invalid(
                "resources/read",
                json!({"uri":"skill://fs/daily/asset.bin"}),
            )
            .await;
        let old = server.rpc("skills/list", json!({})).await;
        assert!(old["nextCursor"].is_string());
        let result = server
            .tool(
                "fs_push",
                json!({"label":"handbook","ca_id":second,"expected":first}),
            )
            .await;
        assert_eq!(result["status"], "advanced", "{result}");
        server
            .invalid("skills/list", json!({"cursor":old["nextCursor"]}))
            .await;
        assert_eq!(server.read(SHARED).await, format!("{DAILY}two").as_bytes());

        check_tools(&server, true).await;
        let asset = (0..130_000).map(|i| i as u8).collect::<Vec<_>>();
        let published = server.tool("register_skill", registration(&asset)).await;
        assert_eq!(published["uri"], AGENT);
        let get = server.rpc("skills/get", json!({"uri":AGENT})).await;
        let revision = &get["skill"]["_meta"][REV];
        assert_eq!(*revision, published["revision"]);
        for uri in [HOST, SHARED, "skill://agent/foreign/daily/SKILL.md"] {
            let mut args = edit(revision, "invalid");
            args["uri"] = json!(uri);
            let response = server
                .rpc("tools/call", json!({"name":"edit_skill","arguments":args}))
                .await;
            assert_eq!(response["isError"], true);
        }
        for (name, path, arguments) in [
            ("fs_label", "labels", json!({"name":LABEL,"ca_id":first})),
            (
                "fs_push",
                "push",
                json!({"label":LABEL,"ca_id":first,"force":true}),
            ),
            (
                "fs_reset",
                "reset",
                json!({"label":LABEL,"ca_id":first,"allow_unlogged":true}),
            ),
        ] {
            assert!(server.tool(name, arguments.clone()).await["error"].is_string());
            if http {
                let r = server
                    .client
                    .post(format!("{}/api/fs/{path}", server.url))
                    .bearer_auth(valid_token())
                    .json(&arguments)
                    .send()
                    .await
                    .unwrap();
                assert!(!r.status().is_success(), "{path}");
            }
        }
        let mounted = server
            .tool("run_js", json!({"fs":LABEL,"code":"1","wait":true}))
            .await;
        assert!(mounted["error"].is_string(), "{mounted}");
        let updated = server
            .tool("edit_skill", edit(revision, "List decisions and owners."))
            .await;
        assert_ne!(updated["revision"], *revision);
        assert_eq!(
            server
                .read("skill://agent/notebook/daily/references/format.md")
                .await,
            b"List decisions and owners."
        );
        assert_eq!(server.read(SHARED).await, format!("{DAILY}two").as_bytes());
        assert_eq!(
            fs::read(root.join("daily/SKILL.md")).unwrap(),
            DAILY.as_bytes()
        );
        server.stop().await;
        if let Some(s3) = &s3 {
            s3.objects.gets.lock().unwrap().clear();
        }
        config["snapshot"] = json!({"ca_id":first,"root":"/work/skills"});
        config["agent"] = json!({"id":"notebook"});
        let server = Server::start(dir.path(), http, config, sqlite, s3.as_ref()).await;
        assert_eq!(
            server.read("skill://agent/notebook/daily/asset.bin").await,
            asset
        );
        if let Some(s3) = &s3 {
            let gets = s3.objects.gets.lock().unwrap();
            for kind in ["fstree", "fschunk"] {
                assert!(
                    gets.iter().any(|key| key.contains(kind)),
                    "{kind}: {gets:?}"
                );
            }
        }
        assert_eq!(server.read(SHARED).await, format!("{DAILY}one").as_bytes());
        assert_eq!(
            server.rpc("skills/get", json!({"uri":AGENT})).await["skill"]["_meta"][REV],
            updated["revision"]
        );
        check_tools(&server, false).await;
        for name in ["register_skill", "edit_skill"] {
            server
                .invalid("tools/call", json!({"name":name,"arguments":{}}))
                .await;
        }
        server.stop().await;
    }
}

fn tool_params(name: &str, arguments: Value) -> Value {
    json!({"name":name,"arguments":arguments})
}

async fn race(server: &Server, name: &str, left: Value, right: Value) -> Value {
    let (a, b) = tokio::join!(
        server.rpc("tools/call", tool_params(name, left)),
        server.rpc("tools/call", tool_params(name, right))
    );
    assert_ne!(a["isError"], b["isError"], "{a} {b}");
    let (win, lose) = if a["isError"] == true { (b, a) } else { (a, b) };
    assert!(
        lose["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Refresh"),
        "{lose}"
    );
    serde_json::from_str(win["content"][0]["text"].as_str().unwrap()).unwrap()
}

#[tokio::test]
async fn concurrent_edits_upload_failures_and_denials() {
    let tmp = tempfile::tempdir().unwrap();
    let s3 = s3::S3::start().await;
    let server = Server::start(
        tmp.path(),
        true,
        json!({"agent":{"id":"notebook","allow_edits":true}}),
        false,
        Some(&s3),
    )
    .await;
    let url = &server.url;
    let other = token(
        EXPECTED_ISSUER,
        EXPECTED_AUDIENCE,
        "other",
        true,
        jsonwebtoken::Algorithm::HS256,
    );
    let request = json!({"jsonrpc":"2.0","id":1,"method":"skills/list","params":{"_meta":meta()}});
    assert_eq!(
        server
            .post(&server.client, &request, &other)
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    let created = race(
        &server,
        "register_skill",
        registration(b"first"),
        registration(b"second"),
    )
    .await;
    let rev = &created["revision"];
    let updated = race(
        &server,
        "edit_skill",
        edit(rev, "first"),
        edit(rev, "second"),
    )
    .await;
    let current = server.rpc("skills/get", json!({"uri":AGENT})).await;
    assert_eq!(current["skill"]["_meta"][REV], updated["revision"]);
    let retry = server
        .tool("edit_skill", edit(&current["skill"]["_meta"][REV], "retry"))
        .await;
    let rev = &retry["revision"];
    let stable = server.rpc("skills/get", json!({"uri":AGENT})).await;
    assert_eq!(
        server
            .request("skills/get", json!({"uri":AGENT}), "file")
            .await["error"]["code"],
        -32602
    );
    assert_eq!(
        server
            .request("resources/read", json!({"uri":AGENT}), "file")
            .await["error"]["code"],
        -32602
    );
    assert_eq!(
        server.request("skills/list", json!({}), "file").await["result"]["skills"],
        json!([])
    );
    let denied = server.request("tools/list", json!({}), "writes").await;
    assert!(!denied.to_string().contains("edit_skill"));
    let docs = server
        .request("resources/read", json!({"uri":"docs://tools"}), "writes")
        .await;
    assert!(docs["result"]["contents"][0]["text"].is_string());
    assert!(!docs.to_string().contains("edit_skill"));
    assert_eq!(
        server
            .request(
                "tools/call",
                tool_params("edit_skill", edit(rev, "forbidden")),
                "writes"
            )
            .await["result"]["isError"],
        true
    );

    let objects = &s3.objects;
    objects.fail_put.store(true, Ordering::SeqCst);
    let failed = server
        .rpc(
            "tools/call",
            tool_params("edit_skill", edit(rev, "failed upload")),
        )
        .await;
    assert_eq!(failed["isError"], true, "{failed}");
    objects.fail_put.store(false, Ordering::SeqCst);
    assert_eq!(server.rpc("skills/get", json!({"uri":AGENT})).await, stable);

    let count = objects.put_started.load(Ordering::SeqCst);
    objects.hold_put.store(true, Ordering::SeqCst);
    let write = server.tool("edit_skill", edit(rev, "complete"));
    let read = async {
        timeout(Duration::from_secs(10), async {
            while objects.put_started.load(Ordering::SeqCst) == count {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(server.rpc("skills/get", json!({"uri":AGENT})).await, stable);
        assert_eq!(
            server
                .read("skill://agent/notebook/daily/references/format.md")
                .await,
            b"retry"
        );
        objects.hold_put.store(false, Ordering::SeqCst);
    };
    let (written, _) = tokio::join!(write, read);
    assert_eq!(
        server.read(AGENT).await,
        format!("{DAILY}complete").as_bytes()
    );
    assert_eq!(
        server
            .read("skill://agent/notebook/daily/references/format.md")
            .await,
        b"complete"
    );

    // A second client discards the response. Reconcile through skills/get
    // without replaying the edit, then verify the atomic reflog after shutdown.
    let message = json!({"jsonrpc":"2.0","id":2,"method":"tools/call",
        "params":{"_meta":meta(),"name":"edit_skill","arguments":edit(&written["revision"],"ack lost")}});
    let second = Client::new();
    drop(
        server
            .post(&second, &message, &valid_token())
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap(),
    );
    let final_skill = server.rpc("skills/get", json!({"uri":AGENT})).await;
    assert_ne!(
        final_skill["skill"]["_meta"][REV], written["revision"],
        "{url}"
    );
    assert_eq!(
        server.read(AGENT).await,
        format!("{DAILY}ack lost").as_bytes()
    );
    server.stop().await;
    let owner = fs::read_dir(tmp.path().join("local/owners/v1"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let labels =
        server::engine::fs_labels::LabelStore::new(owner.join("fs-labels").to_str().unwrap())
            .unwrap();
    let log = labels.log(LABEL).await.unwrap();
    assert_eq!(
        log.len(),
        5,
        "one publication for each winner, retry, held upload and lost acknowledgement"
    );
    assert_eq!(
        labels.resolve(LABEL).await.unwrap(),
        Some(log.last().unwrap().to)
    );
    assert!(log.windows(2).all(|p| p[1].from == Some(p[0].to)));
}

#[tokio::test]
async fn stale_revision_merges_independent_lines_after_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let config = json!({"agent":{"id":"notebook","allow_edits":true}});
    let server = Server::start(tmp.path(), false, config.clone(), false, None).await;
    let daily = server
        .tool("register_skill", registration(b"initial"))
        .await;
    let changed = DAILY.replace("Summarize the day.", "Summarize decisions.");
    let replace = |text: &str| {
        json!({"uri":AGENT,"expectedRevision":daily["revision"],
        "files":[{"path":"SKILL.md","text":text}]})
    };
    server.tool("edit_skill", replace(&changed)).await;
    server.stop().await;

    let server = Server::start(tmp.path(), false, config, false, None).await;
    server
        .tool("edit_skill", replace(&format!("{DAILY}Add owners.\n")))
        .await;
    assert_eq!(
        server.read(AGENT).await,
        format!("{changed}Add owners.\n").as_bytes()
    );
    let result = server
        .rpc(
            "tools/call",
            tool_params(
                "edit_skill",
                replace(&DAILY.replace("Summarize the day.", "List costs.")),
            ),
        )
        .await;
    assert_eq!(result["isError"], true);
    assert!(
        result["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains(AGENT)
    );
    assert_eq!(
        server.read(AGENT).await,
        format!("{changed}Add owners.\n").as_bytes()
    );
    server.stop().await;
}

#[tokio::test]
async fn independent_overlays_merge_and_conflicting_batches_are_atomic() {
    let tmp = tempfile::tempdir().unwrap();
    let s3 = s3::S3::start().await;
    let server = Server::start(
        tmp.path(),
        true,
        json!({"agent":{"id":"notebook","allow_edits":true}}),
        false,
        Some(&s3),
    )
    .await;
    let daily = server
        .tool("register_skill", registration(b"initial"))
        .await;
    let weekly_text = DAILY.replace("name: daily", "name: weekly");
    let weekly = server
        .tool(
            "register_skill",
            json!({"name":"weekly","files":[
        {"path":"SKILL.md","text":weekly_text}]}),
        )
        .await;
    // Block both detached pushes before either can move the label. One CAS
    // must lose and rebuild its overlay on top of the winning snapshot.
    let objects = &s3.objects;
    let before = objects.put_started.load(Ordering::SeqCst);
    objects.hold_put.store(true, Ordering::SeqCst);
    let release = async {
        timeout(Duration::from_secs(10), async {
            while objects.put_started.load(Ordering::SeqCst) < before + 2 {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        objects.hold_put.store(false, Ordering::SeqCst);
    };
    let (updated, _, _) = tokio::join!(
        server.tool("edit_skill", edit(&daily["revision"], "daily change")),
        server.tool(
            "edit_skill",
            json!({"uri":weekly["uri"],"expectedRevision":weekly["revision"],
            "files":[{"path":"SKILL.md","text":format!("{weekly_text}weekly change")}]})
        ),
        release
    );
    assert_eq!(
        server.read(weekly["uri"].as_str().unwrap()).await,
        format!("{weekly_text}weekly change").as_bytes()
    );
    assert_eq!(
        server.rpc("skills/get", json!({"uri":AGENT})).await["skill"]["_meta"][REV],
        updated["revision"]
    );

    // The agent branched before either publication. Only its asset changed.
    let overlay = json!({"uri":AGENT,"expectedRevision":daily["revision"],
        "files":[{"path":"asset.bin","text":"merged asset"}]});
    let mut invalid = overlay.clone();
    invalid["expectedRevision"] = json!("0".repeat(64));
    let denied = server
        .rpc("tools/call", tool_params("edit_skill", invalid))
        .await;
    assert_eq!(denied["isError"], true);
    let merged = server.tool("edit_skill", overlay.clone()).await;
    assert_eq!(server.tool("edit_skill", overlay.clone()).await, merged);
    assert_eq!(
        server.read(AGENT).await,
        format!("{DAILY}daily change").as_bytes()
    );
    assert_eq!(
        server.read("skill://agent/notebook/daily/asset.bin").await,
        b"merged asset"
    );

    let mut conflict = overlay;
    conflict["files"] = json!([{"path":"aaa","text":"must stay private"},
        {"path":"asset.bin","text":"divergent"}]);
    let rejected = server
        .rpc("tools/call", tool_params("edit_skill", conflict))
        .await;
    assert_eq!(rejected["isError"], true);
    assert!(
        rejected["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("daily/asset.bin")
    );
    assert_eq!(
        server.rpc("skills/get", json!({"uri":AGENT})).await["skill"]["_meta"][REV],
        merged["revision"]
    );
    server.stop().await;
}

#[tokio::test]
async fn invalid_batches_and_policy_redirects_cannot_change_a_publication() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let config = json!({"agent":{"id":"notebook","allow_edits":true}});
    let server = Server::start(dir, false, config.clone(), false, None).await;
    let published = server
        .tool("register_skill", registration(b"unchanged"))
        .await;
    let original = server.rpc("skills/get", json!({"uri":AGENT})).await;
    for files in [
        json!([]),
        json!([{"path":"SKILL.md","text":"missing frontmatter"}]),
        json!([{"path":"../outside","text":"invalid"}]),
        json!([{"path":"nested/SKILL.md","text":DAILY}]),
        json!([{"path":"asset.bin","text":"","blob":""}]),
        json!([{"path":"asset.bin","blob":"not base64"}]),
        json!([{"path":"asset.bin","text":"one"},{"path":"asset.bin","text":"two"}]),
        json!([{"path":"asset.bin/child","text":"conflict"}]),
    ] {
        let args = json!({"uri":AGENT,"expectedRevision":published["revision"],"files":files});
        let result = server
            .rpc("tools/call", tool_params("edit_skill", args))
            .await;
        assert_eq!(result["isError"], true, "{result}");
    }
    assert_eq!(
        server.rpc("skills/get", json!({"uri":AGENT})).await,
        original
    );
    let next = server
        .tool(
            "register_skill",
            json!({"name":"other","files":[{"path":"SKILL.md",
        "text":DAILY.replace("name: daily","name: other")}]}),
        )
        .await;
    assert!(next["uri"].is_string());
    assert_eq!(
        server.rpc("skills/get", json!({"uri":AGENT})).await,
        original
    );
    let edited = server
        .tool("edit_skill", edit(&published["revision"], "merged"))
        .await;
    let latest = server.rpc("skills/get", json!({"uri":AGENT})).await;
    assert_eq!(latest["skill"]["_meta"][REV], edited["revision"]);
    assert_eq!(
        server.rpc("skills/get", json!({"uri":next["uri"]})).await["skill"]["_meta"][REV],
        next["revision"]
    );
    server.stop().await;
    // A pre hook attempts to redirect a member to an unrelated path. The
    // snapshot reader withholds the complete bundle, including SKILL.md.
    let mut p: Value = serde_json::from_str(&policies(true)).unwrap();
    p["filesystem"]["pre"] = json!([{"url":r#"inline:js:function pre(input) {
        if (input.operation === 'readFile' && input.path.endsWith('/asset.bin')) {
            return {input: {...input, path: '/outside'}};
        }
    }"#}]);
    fs::write(dir.join("policies.json"), p.to_string()).unwrap();
    let server = Server::start(dir, false, config.clone(), false, None).await;
    server.invalid("resources/read", json!({"uri":AGENT})).await;
    assert_eq!(
        server.rpc("skills/list", json!({})).await["skills"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    server.stop().await;

    let mut p: Value = serde_json::from_str(&policies(true)).unwrap();
    p["fs_snapshot"] = json!({"policies":[{"url":"inline:rego:package mcp.fs_snapshot\nallow if { input.op == \"pull\" }"}]});
    fs::write(dir.join("policies.json"), p.to_string()).unwrap();
    let server = Server::start(dir, false, config, false, None).await;
    let result = server
        .rpc(
            "tools/call",
            tool_params("edit_skill", edit(&latest["skill"]["_meta"][REV], "denied")),
        )
        .await;
    assert_eq!(result["isError"], true);
    assert_eq!(server.rpc("skills/get", json!({"uri":AGENT})).await, latest);
    server.stop().await;
}

#[tokio::test]
async fn invalid_configuration_fails_before_serving() {
    let dir = tempfile::tempdir().unwrap();
    for (config, flags) in [
        (json!({}), vec![]),
        (json!({"host_dir":""}), vec![]),
        (json!({"host_dir":"."}), vec!["--sse-port", "6001"]),
        (json!({"agent":{"id":"../name"}}), vec![]),
        (
            json!({"agent":{"id":"notebook","allow_edits":true}}),
            vec!["--http-port", "6001"],
        ),
        (json!({"agent":{"id":"notebook"}}), vec![]),
        (
            json!({"snapshot":{"root":"/work/skills","label":"x","ca_id":"0".repeat(64)}}),
            vec![],
        ),
        (
            json!({"snapshot":{"root":"/work/skills","ca_id":"invalid"}}),
            vec![],
        ),
        (
            json!({"snapshot":{"root":"/work/../skills","label":"test"}}),
            vec![],
        ),
    ] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_server"));
        command
            .kill_on_drop(true)
            .current_dir(dir.path())
            .args(flags)
            .arg("--policies-json")
            .arg(policies(true))
            .env("MCP_V8_SKILLS_CONFIG", config.to_string());
        let output = timeout(Duration::from_secs(10), command.output())
            .await
            .unwrap()
            .unwrap();
        let err = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success() && err.to_lowercase().contains("skill"),
            "{config} {err}"
        );
    }
}

#[tokio::test]
async fn unavailable_snapshot_does_not_fall_back_to_host_or_return_an_empty_list() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("host");
    fixture(&root);
    let config = json!({"host_dir":root,
        "snapshot":{"root":"/work/skills","ca_id":"ab".repeat(32)}});
    let server = Server::start(tmp.path(), false, config, false, None).await;
    for (method, params) in [
        ("skills/list", json!({})),
        ("skills/get", json!({"uri":SHARED})),
        ("resources/read", json!({"uri":SHARED})),
    ] {
        let result = server.request(method, params, "").await;
        assert_eq!(result["error"]["code"], -32603, "{result}");
    }
    assert_eq!(server.read(HOST).await, DAILY.as_bytes());
    server.stop().await;
}
