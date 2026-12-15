//! Optional SEP-2577 compatibility on modern multi-round requests. Capabilities
//! are offered on one authorized request and never installed on the shared peer.
#![allow(deprecated)]

use super::*;

const ROOTS: &str = "roots/list";
const SAMPLING: &str = "sampling/createMessage";
const MAX_ROOTS: usize = 32;
const MAX_MESSAGES: usize = 8;
const MAX_TOKENS: u32 = 2048;

#[derive(Default)]
pub(super) struct Allowed {
    roots: bool,
    pub(super) sampling: bool,
}

impl Scope {
    fn input_policy(&self, phase: &str) -> Value {
        json!({"method":self.method, "target":self.id, "phase":phase})
    }
}

impl Allowed {
    pub(super) async fn negotiate(
        route: &Route<'_>,
        scope: &Scope,
        host: &ClientCapabilities,
    ) -> Self {
        // Task updates have their own durable input protocol. Neither Apps nor
        // tasks have the same single-request host as an interactive call.
        if scope.owner.app_source.is_some()
            || (scope.method == "tools/call"
                && host.supports_tasks()
                && supports(
                    route.router.manager,
                    route.alias,
                    &route.source.info,
                    "tasks/get",
                ))
        {
            return Self::default();
        }
        let offer = scope.input_policy("offer");
        let allowed = async |method| {
            route.check(method, None, Some(&offer)).await.is_ok()
                && route.approve(method, false).await.is_ok()
        };
        Self {
            roots: host.roots.is_some() && allowed(ROOTS).await,
            sampling: host.sampling.is_some() && allowed(SAMPLING).await,
        }
    }

    pub(super) fn apply(&self, caps: &mut ClientCapabilities) {
        // Omit listChanged, context and tools even if the host offers them.
        caps.roots = self.roots.then(RootsCapabilities::default);
        caps.sampling = self.sampling.then(SamplingCapability::default);
    }

    pub(super) async fn check(
        &self,
        route: &Route<'_>,
        scope: &Scope,
        request: &InputRequest,
    ) -> Result<(), ErrorData> {
        let mut args = scope.input_policy("request");
        let method = match request {
            InputRequest::ListRoots(_) if self.roots => ROOTS,
            InputRequest::CreateMessage(r) if self.sampling => {
                args["request"] = json!(r.params);
                SAMPLING
            }
            _ => return Err(input_unsupported()),
        };
        route.check(method, None, Some(&args)).await?;
        route.approve(method, false).await
    }
}

/// Accept only canonical absolute local file URIs. Round-trip the path without
/// touching the filesystem. The proxy does not resolve symlinks or read files.
fn file_root(uri: &str) -> bool {
    if !uri.starts_with("file:///") || uri.starts_with("file:////") {
        return false;
    }
    let Ok(url) = url::Url::parse(uri) else {
        return false;
    };
    let Ok(path) = url.to_file_path() else {
        return false;
    };
    path.to_str()
        .is_some_and(|s| !s.contains(['\0', '\\']) && !s.contains(char::is_control))
        && url::Url::from_file_path(path).is_ok_and(|normalized| normalized.as_str() == uri)
}

fn model(params: &CreateMessageRequestParams) -> Result<&str, ErrorData> {
    let hints = params
        .model_preferences
        .as_ref()
        .and_then(|p| p.hints.as_deref())
        .ok_or_else(denied)?;
    let [hint] = hints else { return Err(denied()) };
    hint.name
        .as_deref()
        .filter(|name| {
            (1..=128).contains(&name.len())
                && name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"./:-_".contains(&c))
        })
        .ok_or_else(denied)
}

fn text(message: &mut SamplingMessage) -> Result<(), ErrorData> {
    let SamplingContent::Single(SamplingMessageContentBlock::Text(block)) = &mut message.content
    else {
        return Err(input_unsupported());
    };
    block.meta = None;
    block.annotations = None;
    message.meta = None;
    Ok(())
}

pub(super) fn prepare(request: &mut InputRequest) -> Result<(), ErrorData> {
    match request {
        InputRequest::ListRoots(r) => r.extensions = Extensions::default(),
        InputRequest::CreateMessage(r) => {
            r.extensions = Extensions::default();
            let p = &mut r.params;
            if !matches!(p.include_context, None | Some(ContextInclusion::None))
                || p.tools.is_some()
                || p.tool_choice.is_some()
                || !(1..=MAX_TOKENS).contains(&p.max_tokens)
                || !(1..=MAX_MESSAGES).contains(&p.messages.len())
                || p.temperature.is_some_and(|t| !(0.0..=1.0).contains(&t))
            {
                return Err(denied());
            }
            model(p)?;
            p.meta = None;
            p.metadata = None;
            p.include_context = None;
            for msg in &mut p.messages {
                text(msg)?;
            }
            bounded(p, 32 * 1024)?;
        }
        _ => return Err(input_unsupported()),
    }
    Ok(())
}

fn sampling_result(
    p: &CreateMessageRequestParams,
    value: Value,
) -> Result<CreateMessageResult, ErrorData> {
    let mut result: CreateMessageResult = serde_json::from_value(value).map_err(|_| invalid())?;
    if result.model != model(p)?
        || result.message.role != Role::Assistant
        || !matches!(
            result.stop_reason.as_deref(),
            None | Some("endTurn" | "maxTokens" | "stopSequence")
        )
    {
        return Err(denied());
    }
    text(&mut result.message)?;
    bounded(&result, 32 * 1024)?;
    Ok(result)
}

pub(super) async fn answer(
    route: &Route<'_>,
    scope: &Scope,
    request: &InputRequest,
    value: Value,
) -> Result<Value, ErrorData> {
    let mut args = scope.input_policy("response");
    match request {
        InputRequest::ListRoots(_) => {
            let result: ListRootsResult = serde_json::from_value(value).map_err(|_| invalid())?;
            if result.roots.len() > MAX_ROOTS {
                return Err(invalid());
            }
            route.approve(ROOTS, true).await?;
            let mut roots = Vec::new();
            for root in result.roots {
                if file_root(&root.uri)
                    && route
                        .check(ROOTS, Some(&root.uri), Some(&args))
                        .await
                        .is_ok()
                {
                    // Only the URI was approved. Names and metadata are private.
                    roots.push(Root::new(root.uri));
                }
            }
            Ok(json!(ListRootsResult::new(roots)))
        }
        InputRequest::CreateMessage(r) => {
            let result = sampling_result(&r.params, value)?;
            args["request"] = json!(r.params);
            args["result"] = json!(result);
            route.check(SAMPLING, None, Some(&args)).await?;
            route.approve(SAMPLING, true).await?;
            Ok(json!(result))
        }
        _ => Err(input_unsupported()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_canonical_local_file_roots() {
        for valid in ["file:///work", "file:///my%20project", "file:///"] {
            assert!(file_root(valid), "{valid}");
        }
        for invalid in [
            "file:/work",
            "file://host/work",
            "file://localhost/work",
            "file:////host/work",
            "file:///work/../other",
            "file:///work/%2e%2e/other",
            "file:///work%2fother",
            "file:///work%5Cother",
            "file:///work%00",
            "file:///work?q=1",
            "file:///work#fragment",
            "https://example.com/path",
        ] {
            assert!(!file_root(invalid), "{invalid}");
        }
    }

    fn sampling() -> Value {
        json!({
            "method":"sampling/createMessage",
            "params":{
                "messages":[{"role":"user","content":{"type":"text","text":"Hello","_meta":{"baggage":"private"}}}],
                "modelPreferences":{"hints":[{"name":"test-v1"}]},
                "maxTokens":100,
                "includeContext":"none",
                "metadata":{"private":"secret"}
            }
        })
    }

    #[test]
    fn rejects_context_tools_excessive_size_and_ambiguous_models() {
        for (key, value) in [
            ("includeContext", json!("thisServer")),
            ("includeContext", json!("allServers")),
            ("maxTokens", json!(0)),
            ("maxTokens", json!(2049)),
            ("tools", json!([])),
            ("toolChoice", json!({"mode":"auto"})),
            ("modelPreferences", json!({})),
            (
                "modelPreferences",
                json!({"hints":[{"name":"a"},{"name":"b"}]}),
            ),
            ("messages", json!([])),
            (
                "messages",
                json!(vec![
                    sampling()["params"]["messages"][0].clone();
                    MAX_MESSAGES + 1
                ]),
            ),
        ] {
            let mut input = sampling();
            input["params"][key] = value;
            let mut request = serde_json::from_value(input).unwrap();
            assert!(prepare(&mut request).is_err(), "{key}");
        }
        let mut two: InputRequests =
            serde_json::from_value(json!({"a":sampling(),"b":sampling()})).unwrap();
        assert!(prepare_requests("east", &mut two).is_err());
    }

    #[test]
    fn binds_sampling_to_one_model_and_discards_private_metadata() {
        let mut request = serde_json::from_value(sampling()).unwrap();
        prepare(&mut request).unwrap();
        let sanitized = json!(request);
        assert!(sanitized["params"].get("metadata").is_none());
        assert!(sanitized["params"].get("includeContext").is_none());
        assert!(
            sanitized["params"]["messages"][0]["content"]
                .get("_meta")
                .is_none()
        );
        let InputRequest::CreateMessage(request) = request else {
            panic!()
        };
        let reply = json!({
            "role":"assistant","content":{"type":"text","text":"ok","_meta":{"ignore":true}},
            "model":"test-v1","stopReason":"endTurn","_meta":{"secret":true}
        });
        let accepted = sampling_result(&request.params, reply.clone()).unwrap();
        assert!(json!(accepted).get("_meta").is_none());
        assert!(json!(accepted)["content"].get("_meta").is_none());
        for (key, value) in [
            ("role", json!("user")),
            ("model", json!("other-model")),
            ("stopReason", json!("toolUse")),
            (
                "content",
                json!({"type":"tool_use","id":"1","name":"anything","input":{}}),
            ),
        ] {
            let mut bad = reply.clone();
            bad[key] = value;
            assert!(sampling_result(&request.params, bad).is_err(), "{key}");
        }
        assert!(sampling_result(&request.params, json!({"action":"decline"})).is_err());
    }
}
