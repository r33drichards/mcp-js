#![cfg(feature = "network")]
use mcp_js_runtime::{Config, FetchCredential, FetchHeader, QuickJs};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
};

fn rule(origin: &str) -> FetchHeader {
    FetchHeader {
        origin: origin.into(),
        methods: vec!["GET".into()],
        header: "X-Key".into(),
        credential: FetchCredential::Static {
            value: "host-secret".into(),
            override_existing: true,
        },
    }
}

#[test]
fn invalid_rules_fail_before_execution() {
    for (origin, name) in [
        ("https://a.example", "Host"),
        ("https://a.example", "Content-Length"),
        ("http://a.example", "X-Key"),
        ("https://b.example", "X-Key"),
        ("https://a.example/path", "X-Key"),
    ] {
        let mut header = rule(origin);
        header.header = name.into();
        assert!(
            QuickJs::new(Config {
                fetch: Some("https://a.example,http://a.example".into()),
                fetch_headers: vec![header],
                ..Default::default()
            })
            .is_err()
        );
    }
}

#[test]
fn credentials_only_reach_approved_fetch_requests() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let other = TcpListener::bind("127.0.0.1:0").unwrap();
    let second = format!("http://{}", other.local_addr().unwrap());
    let runtime = QuickJs::new(Config {
        fetch: Some(format!("{origin},{second}")),
        policy: Some(
            r#"package mcp.wasi
default allow := false
allow if { input.capability == "run_js" }
allow if { input.capability == "fetch"; input.url_parsed.path != "/deny" }"#
                .into(),
        ),
        fetch_headers: vec![
            rule(&origin),
            FetchHeader {
                header: "Authorization".into(),
                credential: FetchCredential::OAuth {
                    token_url: format!("{origin}/token"),
                    client_id: "app".into(),
                    client_secret: "pass".into(),
                    scope: None,
                },
                ..rule(&origin)
            },
        ],
        ..Default::default()
    })
    .unwrap();
    let server = std::thread::spawn(move || {
        for (i, socket) in [
            &listener, &listener, &listener, &listener, &listener, &other,
        ]
        .into_iter()
        .enumerate()
        {
            let (mut stream, _) = socket.accept().unwrap();
            let mut reader = BufReader::new(&stream);
            let mut head = String::new();
            while !head.ends_with("\r\n\r\n") {
                assert!(reader.read_line(&mut head).unwrap() > 0);
            }
            let head = head.to_ascii_lowercase();
            let mut status = "200 OK";
            let mut body = "ok";
            match i {
                0 => {
                    assert!(
                        head.starts_with("post /token ")
                            && !head.contains("authorization:")
                            && !head.contains("x-key")
                    );
                    const EXPECTED: &[u8] =
                        b"grant_type=client_credentials&client_id=app&client_secret=pass";
                    let mut form = [0; EXPECTED.len()];
                    reader.read_exact(&mut form).unwrap();
                    assert_eq!(&form, EXPECTED);
                    body =
                        r#"{"access_token":"host-token","token_type":"Bearer","expires_in":120}"#;
                }
                1..=3 => {
                    assert!(head.contains("x-key: host-secret") && !head.contains("placeholder"));
                    assert_eq!(head.matches("x-key:").count(), 1);
                    if i == 2 {
                        assert!(head.contains("authorization: caller"));
                    } else {
                        assert!(head.contains("authorization: bearer host-token"));
                    }
                    if i == 3 {
                        status = "302 Found\r\nLocation: /redirected";
                    }
                }
                _ => {
                    assert!(!head.contains("x-key") && !head.contains("authorization"));
                }
            }
            write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });
    let code = format!(
        r#"
        try {{ await fetch('{origin}/deny'); }} catch {{ console.log('denied'); }}
        const req=new Request('{origin}/ok',{{headers:{{'X-Key':'placeholder'}}}});
        console.log(await (await fetch(req)).text(),req.headers.get('x-key'));
        await fetch('{origin}/caller',{{headers:{{authorization:'caller'}}}});
        try {{ await fetch('{origin}/redirect'); }} catch {{ console.log('redirect blocked'); }}
        await fetch('{origin}/post',{{method:'POST'}});
        await fetch('{second}/other');
        console.log('done');
    "#
    );
    let result = runtime.call_tool("run_js", json!({"code":code})).unwrap();
    let reply: Value =
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(
        reply["output"], "denied\nok placeholder\nredirect blocked\ndone",
        "{reply}"
    );
    server.join().unwrap();
}
