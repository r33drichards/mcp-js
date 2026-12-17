//! Shared by startup, isolate registration and fixed-input dispatch.
//! A registered operation owns its policy key and action. Handlers supply
//! metadata and lazy work, never a policy key selected by guest input.
use super::{HookCaps, HookChain, HookPermissions};
use crate::engine::{
    RuntimeError,
    opa::{OperationPolicies, PolicySource},
};
use std::sync::Arc;

type Chain = Option<Arc<HookChain>>;
const FIXED: HookCaps = HookCaps {
    input_mutation: false,
    post: true,
};
const FULL: HookCaps = HookCaps {
    input_mutation: true,
    post: true,
};
const GATE_ONLY: HookCaps = HookCaps {
    input_mutation: false,
    post: false,
};

mod sealed {
    pub trait Registered {}
}

/// Only registry entries can select a policy field and operation name.
pub(crate) trait IoOperation: sealed::Registered {
    const KEY: &'static str;
    const ACTION: &'static str;
    fn chain(self, hooks: &IoHooks) -> Chain;
}

fn compile(
    permissions: &HookPermissions,
    config: Option<OperationPolicies>,
    key: &str,
    caps: HookCaps,
) -> Result<Chain, RuntimeError> {
    // Preserve the original upstream MCP policy paths.
    let path = match key {
        "mcp_tools" => "tools",
        "mcp_proxy" => "proxy",
        _ => key,
    };
    crate::bootstrap::build_op_hooks(
        permissions,
        config,
        key,
        &format!("mcp/{path}"),
        &format!("data.mcp.{path}.allow"),
        caps,
    )
}

// Resolve the source feature and enumerate fixed proxy actions from the
// same list. Each method still goes through the per-request proxy gate.
macro_rules! proxy_methods {
    ($($feature:literal => [$($method:literal),+],)+) => {
        pub(crate) fn mcp_proxy_feature(method: &str) -> Option<&'static str> {
            match method {
                $($($method)|+ => Some($feature),)+
                _ => None,
            }
        }

        const PROXY_METHODS: &[&str] = &[$($($method,)+)+];
    };
}

proxy_methods! {
    "resources" => ["resources/list", "resources/templates/list", "resources/read"],
    "skills" => ["resources/directory/read", "skills/list", "skills/get"],
    "prompts" => ["prompts/list", "prompts/get"],
    "completions" => ["completion/complete"],
    "direct_tools" => ["tools/list", "tools/call"],
    "tasks" => ["tasks/get", "tasks/update", "tasks/cancel"],
    "events" => ["events/list", "events/poll"],
    "event_streams" => ["events/stream"],
    "event_webhooks" => ["events/subscribe", "events/unsubscribe", "notifications/events/webhook"],
    "subscriptions" => ["subscriptions/listen", "resources/subscribe", "resources/unsubscribe"],
    "progress" => ["notifications/progress"],
    "logging" => ["logging/setLevel", "notifications/message"],
    "roots" => ["roots/list", "notifications/roots/list_changed"],
    "sampling" => ["sampling/createMessage"],
    "elicitation" => ["elicitation/create"],
}

// Only omission selects the server's default. An explicit null, like an
// empty or invalid policy, must not silently disable operator restrictions.
fn service_policy<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<OperationPolicies>, D::Error> {
    <OperationPolicies as serde::Deserialize>::deserialize(deserializer).map(Some)
}

// Fixed operations share OpState storage and dispatch. Specialized handlers
// keep their own execution semantics (streaming, normalization, virtual I/O).
macro_rules! register_io {
    (
        fixed { $( $key:ident { $( $ty:ident: $op:ident => $action:literal, )+ } )+ }
        specialized { $( $name:ident: $caps:ident [$($handler:ident),*] => $steps:expr, )+ }
        classified { $( $kind:ident: [$($other:ident),+ $(,)?], )+ }
    ) => {
        #[derive(Default, serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        pub struct PolicyBootstrapConfig {
            // These have dedicated lifecycle or local-only validation.
            #[serde(default, deserialize_with = "service_policy")]
            pub service: Option<OperationPolicies>,
            pub wasm: Option<OperationPolicies>,
            pub filesystem: Option<OperationPolicies>,
            pub hook_filesystem: Option<OperationPolicies>,
            pub hook_fetch: Option<OperationPolicies>,
            pub evaluator: Option<PolicySource>,
            pub runtime: Option<OperationPolicies>,
            $(pub $key: Option<OperationPolicies>,)+
            $(pub $name: Option<OperationPolicies>,)+
        }

        #[derive(Clone, Debug, Default)]
        pub struct IoHooks {
            pub runtime: Chain,
            $(pub $key: Chain,)+
        }

        pub(crate) struct Compiled {
            pub io: IoHooks,
            $(pub $name: Chain,)+
        }

        impl PolicyBootstrapConfig {
            pub(crate) fn compile_io(&mut self, permissions: &HookPermissions) -> Result<Compiled, RuntimeError> {
                Ok(Compiled {
                    io: IoHooks {
                        runtime: compile(permissions, self.runtime.take(), "runtime", FIXED)?,
                        $($key: compile(permissions, self.$key.take(), stringify!($key), FIXED)?,)+
                    },
                    $($name: compile(permissions, self.$name.take(), stringify!($name), $caps)?,)+
                })
            }
        }

        $($(
            pub(crate) struct $ty;
            impl sealed::Registered for $ty {}
            impl IoOperation for $ty {
                const KEY: &'static str = stringify!($key);
                const ACTION: &'static str = $action;
                fn chain(self, hooks: &IoHooks) -> Chain { hooks.$key.clone() }
            }
        )+)+

        // One enum across all groups makes duplicate handler names a compiler error.
        #[allow(non_camel_case_types)]
        pub(crate) enum Handler {
            $($($op,)+)+
            $($($handler,)*)+
            $($($other,)+)+
        }

        impl Handler {
            pub(crate) const fn name(self) -> &'static str {
                match self {
                    $($(Self::$op => stringify!($op),)+)+
                    $($(Self::$handler => stringify!($handler),)*)+
                    $($(Self::$other => stringify!($other),)+)+
                }
            }
        }

        fn category(op: &str) -> Option<&'static str> {
            match op {
                $($(stringify!($op) => Some(stringify!($key)),)+)+
                $($(stringify!($handler) => Some(stringify!($name)),)*)+
                $($(stringify!($other) => Some(stringify!($kind)),)+)+
                _ => None,
            }
        }

        pub(crate) const FIXED_ACTIONS: &[(&str, &[&str])] = &[
            $((stringify!($key), &[$($action),+]),)+
            $((stringify!($name), $steps),)+
            ("runtime", &["loadHeap", "saveHeap", "readSession", "appendSession",
                "setTags", "pushMount", "getTags", "deleteTags", "queryTags", "listSessions"]),
            ("wasm", &["load"]),
            ("filesystem", &["writeChunk", "closeWriteStream"]),
        ];

        #[cfg(test)]
        pub(crate) const RUNTIME_KEYS: &[&str] = &[
            $(stringify!($key),)+ $(stringify!($name),)+
            "runtime", "filesystem", "hook_filesystem", "hook_fetch",
        ];

        #[cfg(test)]
        #[test]
        fn each_fixed_marker_dispatches_its_registered_policy_and_action() {
            $($(check_dispatch($ty, stringify!($op));)+)+
        }

        #[cfg(test)]
        const HANDLERS: &[&str] = &[
            $($(stringify!($op),)+)+
            $($(stringify!($handler),)*)+
            $($(stringify!($other),)+)+
        ];
    };
}

register_io! {
    fixed {
        artifacts {
            ArtifactList: op_artifact_list => "list",
            ArtifactMeta: op_artifact_meta => "meta",
            ArtifactRead: op_artifact_read => "read",
            ArtifactWrite: op_artifact_write => "write",
        }
        console {
            ConsoleWrite: op_console_write => "write",
        }
        entropy {
            CryptoGetRandomValues: op_crypto_get_random_values => "get_random_values",
            CryptoRandomUuid: op_crypto_random_uuid => "random_uuid",
        }
        timers {
            TimerSleep: op_timer_sleep => "sleep",
        }
        tcp {
            TcpAccept: op_tcp_accept => "accept",
            TcpCloseListener: op_tcp_close_listener => "close_listener",
            TcpCloseStream: op_tcp_close_stream => "close_stream",
            TcpConnect: op_tcp_connect => "connect",
            TcpListen: op_tcp_listen => "listen",
            TcpRead: op_tcp_read => "read",
            TcpReset: op_tcp_reset => "reset",
            TcpShutdown: op_tcp_shutdown => "shutdown",
            TcpWrite: op_tcp_write => "write",
        }
        udp {
            UdpBind: op_udp_bind => "bind",
            UdpClose: op_udp_close => "close",
            UdpRecv: op_udp_recv => "receive",
            UdpSend: op_udp_send => "send",
        }
    }
    specialized {
        fetch: FULL [op_fetch] => &[],
        websocket: FIXED [
            op_ws_close, op_ws_connect, op_ws_drop, op_ws_recv, op_ws_send
        ] => &["connect", "send", "receive", "close", "drop"],
        http2: FIXED [
            op_h2_cancel_stream, op_h2_close_session, op_h2_connect, op_h2_drop_stream,
            op_h2_ping, op_h2_read, op_h2_request, op_h2_response, op_h2_send_data
        ] => &[
            "send_data", "response", "read", "cancel_stream", "drop_stream", "ping", "close_session"
        ],
        modules: FIXED [] => &["readFile"],
        fs_snapshot: GATE_ONLY [] => &[],
        skills: GATE_ONLY [] => &[],
        mcp_proxy: GATE_ONLY [op_mcp_proxy, op_mcp_proxy_cancel, op_mcp_proxy_event] => PROXY_METHODS,
        mcp_tools: FULL [op_mcp_call_tool, op_mcp_list_servers, op_mcp_list_tools] => &["list_servers", "list_tools"],
        subprocess: FULL [op_subprocess_exec, op_subprocess_output, op_subprocess_output_sync] => &[],
        run_js_file: FULL [] => &[],
        oauth: FIXED [] => &["client_credentials", "refresh_token"],
    }
    // These use dedicated validation or have no external effects.
    classified {
        pure: [
            op_compression_finish,
            op_compression_has_junk,
            op_compression_new,
            op_compression_write,
            op_crypto_digest,
            op_crypto_hmac_sign,
            op_encoding_close_decoder,
            op_encoding_decode_oneshot,
            op_encoding_decode_stream,
            op_encoding_new_decoder,
            op_encoding_normalize,
            op_node_zlib_new,
            op_process_exec_path,
            op_process_exit,
            op_process_set_exit_code,
            op_url_parse,
            op_url_reparse,
            op_urlpattern_parse,
            op_urlpattern_process_match_input,
        ],
        next: [op_hook_next],
        filesystem: [
            op_fs_append_file,
            op_fs_copy_file,
            op_fs_copy_file_sync,
            op_fs_exists,
            op_fs_lstat,
            op_fs_mkdir,
            op_fs_mkdir_sync,
            op_fs_read_file_buffer,
            op_fs_read_file_sync,
            op_fs_read_file_text,
            op_fs_readdir,
            op_fs_readdir_sync,
            op_fs_readlink,
            op_fs_readlink_sync,
            op_fs_rename,
            op_fs_rename_sync,
            op_fs_rm,
            op_fs_rm_sync,
            op_fs_stat,
            op_fs_stat_sync,
            op_fs_symlink,
            op_fs_symlink_sync,
            op_fs_write_file_buffer,
            op_fs_write_file_buffer_sync,
            op_fs_write_file_text,
            op_fs_write_file_text_sync,
            op_fs_write_stream_chunk_buffer,
            op_fs_write_stream_chunk_text,
            op_fs_write_stream_close,
            op_fs_write_stream_open,
        ],
    }
}

// op2 emits const functions returning OpDecl. Check the exported name too,
// so an alias cannot accidentally bind one marker to a different handler.
pub(crate) const fn check_name(handler: Handler, actual: &str) {
    let expected = handler.name().as_bytes();
    let actual = actual.as_bytes();
    assert!(expected.len() == actual.len(), "Deno operation name mismatch");
    let mut i = 0;
    while i < expected.len() {
        assert!(expected[i] == actual[i], "Deno operation name mismatch");
        i += 1;
    }
}

/// Require a registry entry for each statically declared Deno operation.
/// Keep the original order and optional state initializer for snapshots.
macro_rules! registered_extension {
    ($name:ident, ops = [$($op:ident),+ $(,)?] $(, state = $state:expr)? $(,)?) => {
        const _: () = {
            use $crate::engine::hooks::inventory;
            $(inventory::check_name(inventory::Handler::$op, $op().name);)+
        };
        deno_core::extension!($name, ops = [$($op),+] $(, state = $state)?);
    };
}
pub(crate) use registered_extension;

pub(crate) fn validate(extensions: &[deno_core::Extension]) -> Result<(), String> {
    for extension in extensions {
        for op in extension.ops.iter() {
            if category(op.name).is_none() {
                return Err(format!(
                    "Unclassified operation {} in {}",
                    op.name, extension.name
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn inventory_matches_registered_ops() {
    use crate::engine::*;
    let extensions = [
        artifacts::create_extension(),
        compression::create_extension(),
        console::create_extension(),
        crypto::create_extension(),
        encoding::create_extension(),
        fetch::create_extension(),
        fs::create_extension(),
        http2::create_extension(),
        mcp_client::create_extension(),
        net_tcp::create_extension(),
        subprocess::create_extension(),
        timers::create_extension(),
        url_support::create_extension(),
        urlpattern_support::create_extension(),
        websocket::create_extension(),
        super::hook_layer_ext::init(),
    ];
    validate(&extensions).unwrap();
    let mut registered = std::collections::BTreeSet::new();
    for op in extensions.iter().flat_map(|ext| ext.ops.iter()) {
        assert!(
            registered.insert(op.name),
            "duplicate Deno handler {}",
            op.name
        );
    }
    assert_eq!(registered, HANDLERS.iter().copied().collect());
    assert_eq!(category("op_new_unknown_io"), None);
}

#[cfg(test)]
fn check_dispatch<O: IoOperation>(op: O, handler: &str) {
    use super::io::Request;
    use serde_json::json;

    assert_eq!(category(handler), Some(O::KEY));
    let source = format!(
        "inline:rego:package mcp.{}\npre := {{\"allow\": input.operation == \"{}\"}}",
        O::KEY,
        O::ACTION
    );
    let mut config: PolicyBootstrapConfig = serde_json::from_value(json!({
        (O::KEY): { "pre": [{"url": source}] }
    }))
    .unwrap();
    let mut state = deno_core::OpState::new(None);
    state.put(config.compile_io(&HookPermissions::default()).unwrap().io);
    // Metadata cannot replace the operation chosen by the handler.
    let request = Request::new(&state, op, json!({"operation":"untrusted"}));
    assert_eq!(
        request
            .run_sync(|grant| {
                let input: serde_json::Value = grant.into_input()?;
                assert_eq!(input["operation"], O::ACTION);
                Ok(42)
            })
            .unwrap(),
        42
    );
}

#[cfg(test)]
#[test]
fn registered_categories_are_documented() {
    let reference = include_str!("../../../../site-docs/concepts/policies.md");
    let inventory = reference.split_once("## Operation inventory").unwrap().1;
    let table = inventory.split_once("### Coverage limits").unwrap().0;
    for &(key, _) in FIXED_ACTIONS {
        assert!(
            table
                .lines()
                .filter(|line| line.starts_with("| "))
                .any(|row| row.split('|').nth(1).unwrap().contains(&format!("`{key}`"))),
            "missing policy inventory row for {key}"
        );
    }
}
