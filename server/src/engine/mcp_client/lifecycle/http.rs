//! Add translated Events headers and preserve the POST that owns a log frame.
//! The SDK's HTTP backend still handles OAuth, the MCP protocol headers,
//! response size limits, SSE parsing, session management and cancellation.
use super::Progress;
use crate::service_io::ServiceIo;
use futures::{StreamExt, stream::BoxStream};
use http::{HeaderName, HeaderValue};
use rmcp::{
    model::{ClientJsonRpcMessage, ClientRequest, GetMeta},
    transport::streamable_http_client::{
        SseError, StreamableHttpClient, StreamableHttpError, StreamableHttpPostResponse,
        StreamableHttpResponseLimits,
    },
};
use rmcp_reqwest::{Client, Error, StatusCode, redirect::Policy};
use sse_stream::Sse;
use std::{collections::HashMap, sync::Arc};

type Headers = HashMap<HeaderName, HeaderValue>;
type Response = Result<StreamableHttpPostResponse, StreamableHttpError<Error>>;
type Stream = Result<BoxStream<'static, Result<Sse, SseError>>, StreamableHttpError<Error>>;

/// Only the typed Events router may populate this in-process extension.
/// Inbound headers and guest arguments are never used as a header map.
#[derive(Clone, Debug)]
pub(crate) struct EventHeaders(pub Headers);

fn add_event_headers(message: &ClientJsonRpcMessage, headers: &mut Headers) {
    let ClientJsonRpcMessage::Request(request) = message else {
        return;
    };
    let ClientRequest::CustomRequest(custom) = &request.request else {
        return;
    };
    if !matches!(
        custom.method.as_str(),
        "events/poll" | "events/stream" | "events/subscribe" | "events/unsubscribe"
    ) {
        return;
    }
    if let Some(derived) = custom.extensions.get::<EventHeaders>() {
        for (name, value) in &derived.0 {
            if name == "mcp-name" || name.as_str().starts_with("mcp-param-") {
                headers.insert(name.clone(), value.clone());
            }
        }
    }
}

#[derive(Clone)]
pub(super) struct ProxyHttp {
    inner: Client,
    io: ServiceIo,
    alias: String,
    progress: Arc<Progress>,
}

impl ProxyHttp {
    pub(super) fn new(
        io: &ServiceIo,
        alias: &str,
        progress: Arc<Progress>,
    ) -> Result<Self, String> {
        // Match rmcp's private default_http_client. In particular a cross-origin
        // redirect cannot receive any configured credentials or derived headers.
        let inner = Client::builder()
            .pool_max_idle_per_host(0)
            .redirect(Policy::custom(|attempt| {
                if !matches!(
                    attempt.status(),
                    StatusCode::TEMPORARY_REDIRECT | StatusCode::PERMANENT_REDIRECT
                ) || !attempt
                    .previous()
                    .first()
                    .is_some_and(|first| first.origin() == attempt.url().origin())
                {
                    attempt.stop()
                } else if attempt.previous().len() > 10 {
                    attempt.error("Too many MCP redirects")
                } else {
                    attempt.follow()
                }
            }))
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self {
            inner,
            io: io.clone(),
            alias: alias.to_owned(),
            progress,
        })
    }
}

impl StreamableHttpClient for ProxyHttp {
    type Error = Error;

    async fn post_message(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session: Option<Arc<str>>,
        auth: Option<String>,
        headers: Headers,
    ) -> Response {
        self.post_message_with_response_limits(
            uri,
            message,
            session,
            auth,
            headers,
            Default::default(),
        )
        .await
    }

    async fn post_message_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session: Option<Arc<str>>,
        auth: Option<String>,
        headers: Headers,
        max: usize,
    ) -> Response {
        let mut limits = StreamableHttpResponseLimits::default();
        limits.max_sse_event_size = max;
        self.post_message_with_response_limits(uri, message, session, auth, headers, limits)
            .await
    }

    async fn post_message_with_response_limits(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session: Option<Arc<str>>,
        auth: Option<String>,
        mut headers: Headers,
        limits: StreamableHttpResponseLimits,
    ) -> Response {
        add_event_headers(&message, &mut headers);
        let owner = match &message {
            ClientJsonRpcMessage::Request(request)
                if session.is_none() && request.request.get_meta().log_level().is_some() =>
            {
                Some(request.id.clone())
            }
            _ => None,
        };
        let response = self
            .inner
            .post_message_with_response_limits(uri, message, session, auth, headers, limits)
            .await?;
        let Some(id) = owner else { return Ok(response) };
        let StreamableHttpPostResponse::Sse(stream, None) = response else {
            return Ok(response);
        };
        // Before SDK multiplexing, a POST stream is the authoritative link
        // between a notification and its owner. Never infer it from a token
        // supplied by a source or from the number of outstanding requests.
        let relay = self.clone();
        let mut active = true;
        let stream = stream.inspect(move |frame| {
            if !active {
                return;
            }
            active = match frame {
                Ok(frame) => frame.data.as_deref().is_none_or(|data| {
                    relay.progress.log_frame(&id, data, &relay.io, &relay.alias)
                }),
                Err(_) => false,
            };
        });
        Ok(StreamableHttpPostResponse::Sse(stream.boxed(), None))
    }

    async fn delete_session(
        &self,
        uri: Arc<str>,
        session: Arc<str>,
        auth: Option<String>,
        headers: Headers,
    ) -> Result<(), StreamableHttpError<Error>> {
        self.inner.delete_session(uri, session, auth, headers).await
    }

    async fn get_stream(
        &self,
        uri: Arc<str>,
        session: Option<Arc<str>>,
        last: Option<String>,
        auth: Option<String>,
        headers: Headers,
    ) -> Stream {
        self.inner
            .get_stream(uri, session, last, auth, headers)
            .await
    }

    async fn get_stream_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        session: Option<Arc<str>>,
        last: Option<String>,
        auth: Option<String>,
        headers: Headers,
        max: usize,
    ) -> Stream {
        self.inner
            .get_stream_with_max_sse_event_size(uri, session, last, auth, headers, max)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::model::{CustomRequest, RequestId};

    #[test]
    fn only_named_events_take_derived_name_and_parameter_headers() {
        for method in ["events/poll", "events/stream", "events/list", "tools/call"] {
            let mut request = CustomRequest::new(method, None);
            request.extensions.insert(EventHeaders(HashMap::from([
                (
                    HeaderName::from_static("mcp-name"),
                    HeaderValue::from_static("updates"),
                ),
                (
                    HeaderName::from_static("mcp-param-topic"),
                    HeaderValue::from_static("docs"),
                ),
                (
                    HeaderName::from_static("authorization"),
                    HeaderValue::from_static("denied"),
                ),
            ])));
            let message = ClientJsonRpcMessage::request(
                ClientRequest::CustomRequest(request),
                RequestId::Number(1),
            );
            let mut headers = Headers::new();
            add_event_headers(&message, &mut headers);
            if matches!(method, "events/poll" | "events/stream") {
                assert_eq!(headers.len(), 2);
                assert_eq!(headers[&HeaderName::from_static("mcp-name")], "updates");
                assert_eq!(headers[&HeaderName::from_static("mcp-param-topic")], "docs");
            } else {
                assert!(headers.is_empty());
            }
        }
    }
}
