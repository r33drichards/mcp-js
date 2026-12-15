//! Multi-round resource reads over an initialized stdio pipe and separate HTTP
//! requests. Direct tool execution stays disabled throughout.
use super::{connect, resource_reads, server, stdio_source};
use rmcp::{
    ClientHandler, RoleClient,
    model::{
        ClientConfig, ClientRequest, ElicitationCapability, FormElicitationCapability,
        ProgressNotificationParam, ReadResourceRequest, ReadResourceRequestParams,
        ReadResourceResponse, UrlElicitationCapability,
    },
    service::{NotificationContext, PeerRequestOptions},
};
use serde_json::json;
use std::time::Duration;
use tokio::{sync::mpsc, time::timeout};

struct InteractiveClient(mpsc::Sender<ProgressNotificationParam>);

impl ClientHandler for InteractiveClient {
    fn get_info(&self) -> ClientConfig {
        let mut config = ClientConfig::default();
        config.capabilities.elicitation = Some(
            ElicitationCapability::new()
                .with_form(FormElicitationCapability::new())
                .with_url(UrlElicitationCapability::new()),
        );
        config
    }

    async fn on_progress(
        &self,
        params: ProgressNotificationParam,
        _: NotificationContext<RoleClient>,
    ) {
        self.0.send(params).await.unwrap();
    }
}

async fn check_rounds(http: bool) {
    let dir = tempfile::tempdir().unwrap();
    let source = stdio_source(dir.path(), "east");
    let command = server(dir.path(), http, json!([source]), false);
    let (tx, mut rx) = mpsc::channel(4);
    let (client, _child) = connect(command, http, InteractiveClient(tx)).await;

    let operation = ReadResourceRequestParams::new("east+memo:choose");
    let ReadResourceResponse::InputRequired(form) =
        client.read_resource_once(operation.clone()).await.unwrap()
    else {
        panic!("expected a form and a URL")
    };
    let requests = json!(form.input_requests);
    assert!(
        requests["choice"]["params"]["message"]
            .as_str()
            .unwrap()
            .starts_with("[east]")
    );
    assert_eq!(
        requests["open"]["params"]["url"],
        "https://fixture.example/confirm"
    );
    let state = form.request_state.unwrap();
    let answers = [
        (
            "choice".to_owned(),
            json!({"action":"accept", "content":{"language":"en"}}),
        ),
        ("open".to_owned(), json!({"action":"decline"})),
    ];
    // Changing the operation must neither send the answers nor claim this handle.
    let wrong = ReadResourceRequestParams::new("east+memo:other")
        .with_request_state(&state)
        .with_input_responses(answers.clone().into());
    assert!(client.read_resource_once(wrong).await.is_err());

    let retry = operation
        .clone()
        .with_request_state(&state)
        .with_input_responses(answers.into());
    let ReadResourceResponse::InputRequired(again) =
        client.read_resource_once(retry.clone()).await.unwrap()
    else {
        panic!("expected a state-only round")
    };
    assert!(again.input_requests.is_none());
    let next = again.request_state.unwrap();
    assert_ne!(next, state);
    assert_ne!(next, "source-state/one");
    assert!(client.read_resource_once(retry).await.is_err());

    // Two simultaneous retries of one handle can send exactly one request.
    let last = operation.with_request_state(next);
    let (a, b) = tokio::join!(
        client.read_resource_once(last.clone()),
        client.read_resource_once(last)
    );
    assert_ne!(a.is_ok(), b.is_ok());
    let ReadResourceResponse::Complete(result) = a.or(b).unwrap() else {
        panic!("expected completed read")
    };
    assert_eq!(json!(result.contents)[0]["text"], "resumed");

    // rmcp allocates an outer token for each cancellable request. Source tokens
    // must be independent even when using the same underlying connection.
    for _ in 0..2 {
        let request =
            ReadResourceRequest::new(ReadResourceRequestParams::new("east+memo:progress"));
        let handle = client
            .send_cancellable_request(
                ClientRequest::ReadResourceRequest(request),
                PeerRequestOptions::no_options(),
            )
            .await
            .unwrap();
        let token = handle.progress_token.clone();
        handle.await_response().await.unwrap();
        let update = timeout(Duration::from_secs(3), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(update.progress_token, token);
        assert_eq!(update.progress, 2.);
        assert_eq!(update.total, Some(3.));
        assert_eq!(update.message.as_deref(), Some("Reading"));
    }
    let reads = resource_reads(dir.path(), "east");
    assert_eq!(reads.len(), 5);
    let modes = &reads[0]["_meta"]["io.modelcontextprotocol/clientCapabilities"]["elicitation"];
    assert!(modes["form"].is_object() && modes["url"].is_object());
    assert!(reads[1].get("requestState").is_none());
    assert_eq!(reads[2]["requestState"], "source-state/one");
    assert!(reads[2].get("inputResponses").is_none());
    assert!(reads[3]["_meta"]["progressToken"].is_string());
    assert_ne!(
        reads[3]["_meta"]["progressToken"],
        reads[4]["_meta"]["progressToken"]
    );
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn progress_and_elicitation_are_scoped_to_one_read() {
    for http in [false, true] {
        timeout(Duration::from_secs(30), check_rounds(http))
            .await
            .unwrap();
    }
}
