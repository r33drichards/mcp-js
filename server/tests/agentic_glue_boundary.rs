use std::sync::Once;

use server::engine::{ExecutionConfig, HardeningConfig};

static INIT: Once = Once::new();

fn ensure_v8() {
    INIT.call_once(|| {
        server::engine::initialize_v8();
    });
}

fn console_tree() -> (sled::Tree, std::path::PathBuf) {
    let tmp = tempfile::Builder::new()
        .prefix("mcp-glue-test-")
        .tempdir()
        .expect("create unique console directory")
        .keep();
    let db = sled::open(&tmp).expect("open sled db");
    let tree = db.open_tree("console").expect("open tree");
    (tree, tmp)
}

fn read_console(tree: &sled::Tree) -> String {
    let mut buf = Vec::new();
    for entry in tree.iter().flatten() {
        buf.extend_from_slice(&entry.1);
    }
    String::from_utf8_lossy(&buf).to_string()
}

mod snapshot_gate {
    use super::*;

    const MAGIC: &[u8] = b"MCPV8SNAP\x00";
    const HEADER_LEN: usize = 10 + 32;
    const MIN_PAYLOAD: usize = 100 * 1024;

    #[test]
    fn rejects_data_shorter_than_the_envelope_header() {
        for len in [0usize, 1, 9, 41] {
            let data = vec![0u8; len];
            let err = server::engine::unwrap_snapshot(&data)
                .expect_err("sub-header input must be rejected");
            assert!(err.contains("too small"), "unexpected error for len {len}: {err}");
        }
    }

    #[test]
    fn rejects_wrong_magic_header() {
        let mut data = vec![0u8; HEADER_LEN + MIN_PAYLOAD];
        data[..10].copy_from_slice(b"NOTASNAP!!");
        let err = server::engine::unwrap_snapshot(&data)
            .expect_err("wrong magic must be rejected");
        assert!(err.contains("magic"), "expected a magic-header error, got: {err}");
    }

    #[test]
    fn rejects_payload_smaller_than_a_real_snapshot() {
        let mut data = vec![0u8; HEADER_LEN + 64];
        data[..10].copy_from_slice(MAGIC);
        let err = server::engine::unwrap_snapshot(&data)
            .expect_err("undersized payload must be rejected");
        assert!(err.contains("too small"), "expected a size error, got: {err}");
    }

    #[test]
    fn rejects_checksum_mismatch() {
        let mut data = vec![0u8; HEADER_LEN + MIN_PAYLOAD + 1];
        data[..10].copy_from_slice(MAGIC);
        let err = server::engine::unwrap_snapshot(&data)
            .expect_err("checksum mismatch must be rejected");
        assert!(err.contains("checksum"), "expected a checksum error, got: {err}");
    }

    #[test]
    fn rejects_incompatible_snapshot_version_before_deserializing() {
        let (result, _) = server::engine::execute_stateful(
            "1",
            Some(vec![0; MIN_PAYLOAD]),
            ExecutionConfig::new(16 * 1024 * 1024),
        );
        let error = result.expect_err("an incompatible snapshot must not reach V8's deserializer");
        assert!(error.contains("incompatible with this V8 runtime"), "{error}");
    }

    #[test]
    fn accepts_a_real_snapshot_and_catches_tampering() {
        ensure_v8();
        let heap_bytes = 16 * 1024 * 1024;

        let (create_tree, create_tmp) = console_tree();
        let (result, _oom) = server::engine::execute_stateful(
            "globalThis.__glue_marker = 41;",
            None,
            ExecutionConfig::new(heap_bytes).console_tree(create_tree),
        );
        let (_out, wrapped, _hash) = result.expect("stateful execution should produce a snapshot");
        let _ = std::fs::remove_dir_all(&create_tmp);

        assert!(
            wrapped.len() > HEADER_LEN + MIN_PAYLOAD,
            "a real snapshot should clear the size floor"
        );
        assert_eq!(&wrapped[..10], MAGIC, "server output must carry the magic header");

        let payload = server::engine::unwrap_snapshot(&wrapped)
            .expect("a genuine snapshot must pass the gate");
        assert_eq!(payload.len(), wrapped.len() - HEADER_LEN);

        let (tree, tmp) = console_tree();
        let (restore, _oom) = server::engine::execute_stateful(
            "console.log('marker=' + globalThis.__glue_marker);",
            Some(payload),
            ExecutionConfig::new(heap_bytes).console_tree(tree.clone()),
        );
        assert!(restore.is_ok(), "restoring a valid snapshot should work: {restore:?}");
        assert!(
            read_console(&tree).contains("marker=41"),
            "restored heap should retain the pre-snapshot marker"
        );
        let _ = std::fs::remove_dir_all(&tmp);

        let mut tampered = wrapped.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0xff;
        let err = server::engine::unwrap_snapshot(&tampered)
            .expect_err("a tampered snapshot must be rejected before it reaches V8");
        assert!(err.contains("checksum"), "expected a checksum error, got: {err}");
    }
}

mod glue_boundary {
    use super::*;

    #[test]
    fn op_panic_is_a_js_error_not_a_process_abort_even_unhardened() {
        ensure_v8();
        let (result, _oom) = server::engine::execute_stateless(
            r#"Deno.core.ops.op_panic("melt the glue")"#,
            ExecutionConfig::new(8 * 1024 * 1024),
        );
        let err = result.expect_err("op_panic should raise a JS error");
        assert!(err.contains("panic"), "error should mention the panic, got: {err}");
    }

    #[test]
    fn deno_core_prototype_is_severed_even_unhardened() {
        ensure_v8();
        let (tree, tmp) = console_tree();
        let (result, _oom) = server::engine::execute_stateless(
            r#"console.log("proto=" + (Object.getPrototypeOf(Deno.core) === null ? "null" : "reachable"));"#,
            ExecutionConfig::new(8 * 1024 * 1024).console_tree(tree.clone()),
        );
        assert!(result.is_ok(), "execution should succeed: {result:?}");
        assert!(
            read_console(&tree).contains("proto=null"),
            "Deno.core prototype chain must be severed"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn opt_in_hardening_closes_the_introspection_glue() {
        ensure_v8();
        let (tree, tmp) = console_tree();
        let (result, _oom) = server::engine::execute_stateless(
            r#"
            console.log("ops_frozen=" + Object.isFrozen(Deno.core.ops));
            console.log("bootstrap=" + typeof globalThis.__bootstrap);
            "#,
            ExecutionConfig::new(8 * 1024 * 1024)
                .console_tree(tree.clone())
                .hardening(HardeningConfig::all()),
        );
        assert!(result.is_ok(), "execution should succeed: {result:?}");
        let out = read_console(&tree);
        assert!(out.contains("ops_frozen=true"), "op table should be frozen, got: {out}");
        assert!(out.contains("bootstrap=undefined"), "__bootstrap should be removed, got: {out}");
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
