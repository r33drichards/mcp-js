use super::*;

fn requests() -> InputRequests {
    serde_json::from_value(json!({
        "count": { "method": "elicitation/create", "params": {
            "mode": "form", "message": "Choose a count",
            "_meta":{"baggage":"private"},
            "requestedSchema": { "type":"object", "properties": {
                "n": { "type":"integer", "minimum": 1, "maximum": 10 }
            }, "required":["n"] }
        } },
        "consent": { "method": "elicitation/create", "params": {
            "mode": "url", "message":"Continue", "url":"https://example.test/consent"
        } }
    }))
    .unwrap()
}

fn responses(value: Value) -> InputResponses {
    serde_json::from_value(value).unwrap()
}

#[test]
fn validates_answers_and_rebuilds_both_directions_without_control_metadata() {
    let mut requests = requests();
    prepare_requests("east", &mut requests).unwrap();
    let params = &json!(requests)["count"]["params"];
    assert_eq!(params["message"], "[east] Choose a count");
    assert!(params.get("_meta").is_none());
    assert_eq!(
        json!(requests)["consent"]["params"]["url"],
        "https://example.test/consent"
    );
    let accepted = json!({
        "count":{"action":"accept", "content":{"n":3}, "_meta":{"baggage":"private"}},
        "consent":{"action":"accept"}
    });
    let forwarded = answers(&requests, responses(accepted.clone()), false).unwrap();
    assert_eq!(
        forwarded["count"],
        json!({"action":"accept","content":{"n":3}})
    );
    assert_eq!(forwarded["consent"], json!({"action":"accept"}));
    for content in [
        json!({"n":"3"}),
        json!({}),
        json!({"n":11}),
        json!({"n":2,"extra":false}),
    ] {
        let mut bad = accepted.clone();
        bad["count"]["content"] = content;
        assert!(answers(&requests, responses(bad), false).is_err());
    }
    for key in ["count", "consent"] {
        let mut bad = accepted.clone();
        bad[key] = json!({"action":"decline","content":{"n":3}});
        assert!(answers(&requests, responses(bad), false).is_err());
    }
    let declined = json!({"count":{"action":"cancel"},"consent":{"action":"decline"}});
    let forwarded = answers(&requests, responses(declined.clone()), false).unwrap();
    assert_eq!(json!(forwarded), declined);
}

#[test]
fn task_updates_allow_partial_answers_and_ignore_already_satisfied_keys() {
    let requests = requests();
    let partial =
        responses(json!({"count":{"action":"accept","content":{"n":4}}, "unknown":false}));
    assert!(answers(&requests, partial.clone(), false).is_err());
    let accepted = task_responses(&requests, partial).unwrap();
    assert_eq!(accepted.len(), 1);
    assert_eq!(accepted["count"]["content"]["n"], 4);
    assert!(
        task_responses(&InputRequests::new(), accepted)
            .unwrap()
            .is_empty()
    );
    let bad = responses(json!({"consent":{"action":"accept", "content": {}}}));
    assert!(task_responses(&requests, bad).is_err());
}

#[test]
fn rejects_sensitive_forms_unrelated_callbacks_and_unsafe_urls() {
    let mut data = json!(requests());
    for url in [
        "file:///tmp",
        "https://user:pass@example.test/",
        "https://wrong host",
        "http://example.test/",
    ] {
        data["consent"]["params"]["url"] = json!(url);
        let mut input = serde_json::from_value(data.clone()).unwrap();
        assert!(prepare_requests("east", &mut input).is_err());
    }
    let mut data = json!(requests());
    data["count"]["params"]["requestedSchema"]["properties"]["api_key"] = json!({"type":"string"});
    let mut input = serde_json::from_value(data).unwrap();
    assert_eq!(
        prepare_requests("east", &mut input).unwrap_err().code,
        ErrorCode(-32001)
    );

    let roots = serde_json::from_value(json!({"roots":{"method":"roots/list"}})).unwrap();
    assert!(task_responses(&roots, responses(json!({"roots":{"roots":[]}}))).is_err());
}

fn waiting() -> Waiting {
    Waiting {
        series: Series {
            scope: Scope {
                owner: Caller {
                    transport: Transport::Http,
                    issuer: Some("issuer".into()),
                    subject: Some("reader".into()),
                    execution_id: None,
                    app_source: None,
                },
                source: "west".into(),
                generation: 7,
                method: "prompts/get",
                id: "review".into(),
                args: Some(json!({"repo":"repo-1"})),
            },
            request_ids: vec![RequestId::Number(1)],
            sampled: false,
            expires: Instant::now() + TTL,
        },
        requests: requests(),
        state: None,
        parked: None,
    }
}

#[test]
fn one_owner_one_operation_one_successful_claim() {
    let pending = Pending::default();
    let scope = waiting().series.scope;
    let token = pending.save(waiting()).unwrap();
    let next = RequestId::Number(2);
    assert!(
        pending
            .claim(&token, &scope, &RequestId::Number(1))
            .is_err()
    );
    let mut foreign = scope.clone();
    foreign.owner.subject = Some("other".into());
    for wrong in [
        foreign,
        Scope {
            source: "east".into(),
            ..scope.clone()
        },
        Scope {
            generation: 8,
            ..scope.clone()
        },
        Scope {
            args: None,
            ..scope.clone()
        },
        Scope {
            method: "tools/call",
            ..scope.clone()
        },
    ] {
        assert!(pending.claim(&token, &wrong, &next).is_err());
    }
    std::thread::scope(|threads| {
        let claim = || pending.claim(&token, &scope, &next);
        let first = threads.spawn(claim);
        let second = threads.spawn(claim);
        let results = [first.join().unwrap(), second.join().unwrap()];
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
        assert!(
            results
                .into_iter()
                .flatten()
                .next()
                .unwrap()
                .state
                .is_none()
        );
    });
    assert!(pending.0.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn round_lifetime_is_absolute_and_bounded() {
    let pending = Pending::default();
    let mut last = waiting();
    last.series.request_ids = vec![RequestId::Number(1); DEFAULT_MRTR_MAX_ROUNDS];
    assert!(pending.save(last).is_err());

    let mut state_only = waiting();
    state_only.requests.clear();
    state_only.state = Some(String::new());
    let scope = state_only.series.scope.clone();
    let token = pending.save(state_only).unwrap();
    let mut claimed = pending
        .claim(&token, &scope, &RequestId::Number(2))
        .unwrap();
    assert_eq!(claimed.state.as_deref(), Some(""));
    assert!(
        answers(&claimed.requests, InputResponses::new(), false)
            .unwrap()
            .is_empty()
    );
    tokio::time::advance(TTL / 2).await;
    claimed.series.request_ids.push(RequestId::Number(2));
    let replacement = pending.save(claimed).unwrap();
    assert_ne!(token, replacement);
    tokio::time::advance(TTL / 2).await;
    assert!(
        pending
            .claim(&replacement, &scope, &RequestId::Number(3))
            .is_err()
    );
    assert!(pending.0.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn deadline_reaps_an_abandoned_handle_without_a_follow_up_request() {
    let pending = Pending::default();
    let abandoned = pending.save(waiting()).unwrap();
    let live = pending.save(waiting()).unwrap();
    pending.release_at(abandoned.clone(), Instant::now() + DEADLINE);
    tokio::time::advance(DEADLINE).await;
    tokio::task::yield_now().await;
    let entries = pending.0.lock().unwrap();
    assert!(!entries.contains_key(&abandoned));
    assert!(entries.contains_key(&live));
}
