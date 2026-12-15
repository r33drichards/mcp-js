//! Registration inventory shared by ordinary, snapshot and hook isolates.
//! Pure includes simulated process state, in-memory codecs and hashing.
//! Each I/O handler performs its decision at dispatch, including handle reuse.
fn category(name: &str) -> Option<&'static str> {
    Some(match name {
        "op_artifact_list" | "op_artifact_meta" | "op_artifact_read" | "op_artifact_write" => {
            "artifacts"
        }
        "op_compression_finish"
        | "op_compression_has_junk"
        | "op_compression_new"
        | "op_compression_write"
        | "op_crypto_digest"
        | "op_crypto_hmac_sign"
        | "op_encoding_close_decoder"
        | "op_encoding_decode_oneshot"
        | "op_encoding_decode_stream"
        | "op_encoding_new_decoder"
        | "op_encoding_normalize"
        | "op_node_zlib_new"
        | "op_process_exec_path"
        | "op_process_exit"
        | "op_process_set_exit_code"
        | "op_url_parse"
        | "op_url_reparse"
        | "op_urlpattern_parse"
        | "op_urlpattern_process_match_input" => "pure",
        "op_console_write" => "console",
        "op_crypto_get_random_values" | "op_crypto_random_uuid" => "entropy",
        "op_fetch" => "fetch",
        "op_fs_append_file"
        | "op_fs_copy_file"
        | "op_fs_copy_file_sync"
        | "op_fs_exists"
        | "op_fs_lstat"
        | "op_fs_mkdir"
        | "op_fs_mkdir_sync"
        | "op_fs_read_file_buffer"
        | "op_fs_read_file_sync"
        | "op_fs_read_file_text"
        | "op_fs_readdir"
        | "op_fs_readdir_sync"
        | "op_fs_readlink"
        | "op_fs_readlink_sync"
        | "op_fs_rename"
        | "op_fs_rename_sync"
        | "op_fs_rm"
        | "op_fs_rm_sync"
        | "op_fs_stat"
        | "op_fs_stat_sync"
        | "op_fs_symlink"
        | "op_fs_symlink_sync"
        | "op_fs_write_file_buffer"
        | "op_fs_write_file_buffer_sync"
        | "op_fs_write_file_text"
        | "op_fs_write_file_text_sync"
        | "op_fs_write_stream_chunk_buffer"
        | "op_fs_write_stream_chunk_text"
        | "op_fs_write_stream_close"
        | "op_fs_write_stream_open" => "filesystem",
        "op_hook_next" => "next",
        "op_h2_cancel_stream"
        | "op_h2_close_session"
        | "op_h2_connect"
        | "op_h2_drop_stream"
        | "op_h2_ping"
        | "op_h2_read"
        | "op_h2_request"
        | "op_h2_response"
        | "op_h2_send_data" => "http2",
        "op_mcp_proxy" | "op_mcp_proxy_cancel" | "op_mcp_proxy_event" => "mcp_proxy",
        "op_mcp_call_tool" | "op_mcp_list_servers" | "op_mcp_list_tools" => "mcp_tools",
        "op_tcp_accept"
        | "op_tcp_close_listener"
        | "op_tcp_close_stream"
        | "op_tcp_connect"
        | "op_tcp_listen"
        | "op_tcp_read"
        | "op_tcp_reset"
        | "op_tcp_shutdown"
        | "op_tcp_write" => "tcp",
        "op_udp_bind" | "op_udp_close" | "op_udp_recv" | "op_udp_send" => "udp",
        "op_subprocess_exec" | "op_subprocess_output" | "op_subprocess_output_sync" => "subprocess",
        "op_timer_sleep" => "timers",
        "op_ws_close" | "op_ws_connect" | "op_ws_drop" | "op_ws_recv" | "op_ws_send" => "websocket",
        _ => return None,
    })
}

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
    assert_eq!(category("op_new_unknown_io"), None);
}
