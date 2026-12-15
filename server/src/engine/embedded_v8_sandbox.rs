//! Linked native smoke test. Initialize V8 before spawning isolate threads.
use super::{
    DenoRuntimeOptions, JsRuntime, JsRuntimeForSnapshot, create_params_with_heap_limit, v8,
};
use deno_core::JsBuffer;
use std::sync::Barrier;

#[test]
fn embedded_engine_survives_daybreak_structural_allocation() {
    use super::ffi_config::{EngineConfigBuilder, ExecutionLimitsBuilder};
    use super::{Engine, execution_worker::ExecutionProcess};
    let policies = serde_json::json!({
        "console": {"pre": [{"url": "inline:js:function pre(i) { return {allow:true} }"}]}
    });
    let config = EngineConfigBuilder::new()
        .limits(
            ExecutionLimitsBuilder::new()
                .heap_memory_max_mb(16)
                .execution_timeout_secs(10)
                .build()
                .unwrap(),
        )
        .policies_json(policies.to_string())
        .build()
        .unwrap();
    let engine = Engine::create(config).unwrap();
    assert!(super::v8_sandbox_enabled());
    assert!(matches!(
        engine.execution_process,
        ExecutionProcess::Embedded
    ));
    let run = |code: &str| -> serde_json::Value {
        serde_json::from_str(
            &engine
                .call_tool(
                    "run_js".into(),
                    serde_json::json!({"code": code}).to_string(),
                    None,
                    None,
                )
                .unwrap(),
        )
        .unwrap()
    };

    // The exact expression identified in the Daybreak report must be
    // rejected before V8's fatal allocation path, inside the same process.
    let refusal = run("const arr = new Array(1e9).fill(0); arr.length");
    assert!(
        refusal["error"]
            .as_str()
            .is_some_and(|e| e.contains("RangeError")),
        "{refusal}"
    );
    for (code, expected) in [
        ("console.log(6 * 7)", "42"),
        ("console.log(new Uint16Array([7])[0])", "7"),
        ("console.log(new Array(1e9).fill(9, 3, 5)[4])", "9"),
    ] {
        let result = run(code);
        assert!(result["error"].is_null(), "{result}");
        assert_eq!(result["output"].as_str().unwrap().trim(), expected);
    }
    assert!(!engine.close().unwrap().already_shutdown);
}

#[test]
fn linked_sandbox_enforces_buffer_budgets() {
    super::initialize_v8();
    assert!(
        v8::sandbox_enabled(),
        "linked V8 has no sandbox reservation"
    );
    assert!(
        v8::sandbox_configured_securely(),
        "V8 used a fallback reservation"
    );

    let barrier = Barrier::new(2);
    std::thread::scope(|threads| {
        threads.spawn(|| check_allocator(4096, &barrier));
        threads.spawn(|| check_allocator(8192, &barrier));
    });
    check_js_recovery();
    check_snapshot_round_trip();
    check_persisted_heap();
}

fn check_allocator(limit: usize, barrier: &Barrier) {
    let budget = v8::BoundedAllocator::new(limit);
    let params = v8::CreateParams::default().array_buffer_allocator(budget.allocator());
    let retained = {
        let mut isolate = v8::Isolate::new(params);
        v8::scope!(let scope, &mut isolate);
        let first = v8::ArrayBuffer::try_new_backing_store(scope, limit - 1);
        // Both isolates hold a distinct live allocation before checking either.
        barrier.wait();
        let first = first.unwrap();
        assert_eq!(budget.used(), limit - 1);
        assert!(v8::ArrayBuffer::try_new_backing_store(scope, 2).is_none());
        assert!(v8::ArrayBuffer::try_new_backing_store(scope, usize::MAX).is_none());
        assert_eq!(budget.used(), limit - 1);
        let last = v8::ArrayBuffer::try_new_backing_store(scope, 1).unwrap();
        assert_eq!(budget.used(), limit);
        assert!(v8::ArrayBuffer::try_new_backing_store(scope, 1).is_none());
        let empty = v8::ArrayBuffer::try_new_backing_store(scope, 0).unwrap();
        assert_eq!(empty.byte_length(), 0);
        assert_eq!(budget.used(), limit);
        drop(first);
        assert_eq!(budget.used(), 1);
        last
    };
    // V8 backing stores can outlive their creating isolate.
    assert_eq!(budget.used(), 1);
    drop(retained);
    assert_eq!(budget.used(), 0);
}

const LIMIT: usize = 16 * 1024 * 1024;

fn check_js_recovery() {
    let (params, budget) = create_params_with_heap_limit(LIMIT);
    let mut runtime = JsRuntime::new(DenoRuntimeOptions {
        create_params: Some(params),
        ..Default::default()
    });
    let remaining = LIMIT - budget.used();
    runtime
        .execute_script(
            "fill.js",
            format!("globalThis.held = new ArrayBuffer({remaining})"),
        )
        .unwrap();
    assert_eq!(budget.used(), LIMIT);
    {
        deno_core::scope!(scope, runtime);
        assert!(v8::ArrayBuffer::try_new(scope, 1).is_none());
    }
    for script in [
        "new ArrayBuffer(1)",
        "new ArrayBuffer(0, {maxByteLength: 1})",
    ] {
        let err = runtime.execute_script("refused.js", script).unwrap_err();
        assert!(err.to_string().contains("RangeError"), "{err}");
        assert_eq!(budget.used(), LIMIT);
    }
    runtime
        .execute_script(
            "next.js",
            "if (!held.byteLength) throw Error('lost buffer')",
        )
        .unwrap();
    drop(runtime);
    assert_eq!(budget.used(), 0);
}

fn check_snapshot_round_trip() {
    // Deno itself retains a small typed array. Measure that baseline without
    // tying this test to the size of its internal buffers.
    let (params, budget) = create_params_with_heap_limit(LIMIT);
    let mut runtime = JsRuntimeForSnapshot::new(DenoRuntimeOptions {
        create_params: Some(params),
        ..Default::default()
    });
    let baseline = budget.used();
    runtime
        .execute_script(
            "save.js",
            r#"
        globalThis.words = new Uint16Array(1024);
        words[0] = 0x1234;
        words[1023] = 0xabcd;
        globalThis.alias = new Uint8Array(words.buffer, 2, 8);
        globalThis.growing = new ArrayBuffer(16, {maxByteLength: 4096});
        growing.resize(32);
    "#,
        )
        .unwrap();
    // Aliases share one charge. The resizable store reserves its maximum.
    let expected = baseline + 2048 + 4096;
    assert_eq!(budget.used(), expected);
    runtime
        .execute_script("temporary.js", "void new ArrayBuffer(512)")
        .unwrap();
    let first = runtime.snapshot();
    assert_eq!(budget.snapshot_bytes(), expected);
    assert_eq!(budget.used(), 0);

    let (params, budget) = create_params_with_heap_limit(LIMIT);
    let mut runtime = JsRuntimeForSnapshot::new(DenoRuntimeOptions {
        create_params: Some(params),
        startup_snapshot: Some(Box::leak(first)),
        ..Default::default()
    });
    assert_eq!(budget.used(), expected);
    runtime
        .execute_script(
            "restore.js",
            r#"
        if (words[0] !== 0x1234 || words[1023] !== 0xabcd ||
            alias.buffer !== words.buffer || growing.byteLength !== 32 ||
            growing.maxByteLength !== 4096) throw Error("incorrect restore");
        words[0] = 42;
        growing.resize(64);
    "#,
        )
        .unwrap();
    let second = runtime.snapshot();
    assert_eq!(budget.snapshot_bytes(), expected);
    assert_eq!(budget.used(), 0);

    let (params, budget) = create_params_with_heap_limit(LIMIT);
    let mut runtime = JsRuntime::new(DenoRuntimeOptions {
        create_params: Some(params),
        startup_snapshot: Some(Box::leak(second)),
        ..Default::default()
    });
    assert_eq!(budget.used(), expected);
    runtime
        .execute_script(
            "resaved.js",
            r#"
        if (words[0] !== 42 || words[1023] !== 0xabcd ||
            growing.byteLength !== 64) throw Error("incorrect resave");
    "#,
        )
        .unwrap();
    drop(runtime);
    assert_eq!(budget.used(), 0);
}

#[deno_core::op2]
#[buffer]
fn op_words() -> Vec<u16> {
    vec![0x1234, 0xabcd]
}

#[deno_core::op2]
#[arraybuffer]
fn op_raw() -> bytes::BytesMut {
    bytes::BytesMut::from(&[0, 255, 42][..])
}

#[deno_core::op2]
#[buffer]
fn op_echo(#[buffer] value: JsBuffer) -> JsBuffer {
    value
}

deno_core::extension!(buffer_test, ops = [op_words, op_raw, op_echo]);

#[test]
fn owned_buffers_copy_bytes_and_propagate_errors() {
    use deno_core::{ToJsBuffer, ToV8, convert::Uint32Array, serde_v8};
    super::initialize_v8();
    let (params, budget) = create_params_with_heap_limit(LIMIT);
    let mut runtime = JsRuntime::new(DenoRuntimeOptions {
        extensions: vec![buffer_test::init()],
        create_params: Some(params),
        ..Default::default()
    });
    runtime
        .execute_script(
            "ops.js",
            r#"
        globalThis.words = Deno.core.ops.op_words();
        globalThis.raw = Deno.core.ops.op_raw();
        globalThis.encoded = Deno.core.encode("é");
        const roundTrip = Deno.core.deserialize(Deno.core.serialize(words));
        if (!(words instanceof Uint16Array) || words.length !== 2 ||
            words.byteLength !== 4 || words[0] !== 0x1234 || words[1] !== 0xabcd ||
            !(roundTrip instanceof Uint16Array) || roundTrip.join() !== words.join() ||
            !(raw instanceof ArrayBuffer) || new Uint8Array(raw).join() !== "0,255,42" ||
            encoded.join() !== "195,169" || Deno.core.encode("").length !== 0)
            throw Error("incorrect binary conversion");
    "#,
        )
        .unwrap();
    {
        deno_core::scope!(scope, runtime);
        let values = Uint32Array::from(vec![1, 0x12345678]).to_v8(scope).unwrap();
        let words = v8::Local::<v8::Uint32Array>::try_from(values).unwrap();
        assert_eq!((words.length(), words.byte_length()), (2, 8));
        assert_eq!(
            words.get_index(scope, 1).unwrap().uint32_value(scope),
            Some(0x12345678)
        );
        let data = ToJsBuffer::from(vec![255, 0, 1]);
        let serialized = serde_v8::to_v8(scope, data).unwrap();
        let bytes = v8::Local::<v8::Uint8Array>::try_from(serialized).unwrap();
        let mut copy = [0; 3];
        assert_eq!(bytes.copy_contents(&mut copy), 3);
        assert_eq!(copy, [255, 0, 1]);
    }
    // A refused allocation may trigger GC retries. Only retain live objects.
    runtime.v8_isolate().low_memory_notification();
    let held = {
        deno_core::scope!(scope, runtime);
        v8::ArrayBuffer::try_new_backing_store(scope, LIMIT - budget.used()).unwrap()
    };
    assert_eq!(budget.used(), LIMIT);
    // A subview of V8-owned memory needs no additional backing store.
    runtime
        .execute_script(
            "reuse.js",
            r#"
        const alias = Deno.core.ops.op_echo(encoded.subarray(1));
        alias[0] = 42;
        if (alias.length !== 1 || encoded[1] !== 42) throw Error("lost alias");
    "#,
        )
        .unwrap();
    assert_eq!(budget.used(), LIMIT);
    {
        deno_core::scope!(scope, runtime);
        assert!(Uint32Array::from(vec![]).to_v8(scope).is_ok());
        assert!(serde_v8::to_v8(scope, ToJsBuffer::empty()).is_ok());
        assert!(Uint32Array::from(vec![1]).to_v8(scope).is_err());
        assert!(serde_v8::to_v8(scope, ToJsBuffer::from(vec![1])).is_err());
    }
    for source in [
        "Deno.core.ops.op_words()",
        "Deno.core.ops.op_raw()",
        "Deno.core.encode('x')",
        "Deno.core.serialize(words)",
    ] {
        let error = runtime.execute_script("refused.js", source).unwrap_err();
        assert!(
            error.to_string().contains("ArrayBuffer allocation failed"),
            "{error}"
        );
        assert_eq!(budget.used(), LIMIT);
    }
    drop(held);
    runtime
        .execute_script("again.js", "Deno.core.ops.op_words()")
        .unwrap();
    drop(runtime);
    assert_eq!(budget.used(), 0);
}

#[tokio::test]
async fn binary_module_respects_the_remaining_budget() {
    use deno_core::{FsModuleLoader, ModuleSpecifier};
    super::initialize_v8();
    let dir = tempfile::tempdir().unwrap();
    let entry = ModuleSpecifier::from_file_path(dir.path().join("main.js")).unwrap();
    std::fs::write(dir.path().join("example.bin"), [0, 255, 42]).unwrap();
    let code = r#"import bytes from './example.bin' with { type: "bytes" };
        if (bytes.join() !== "0,255,42") throw Error("incorrect module bytes");"#;
    for refuse in [true, false] {
        let (params, budget) = create_params_with_heap_limit(LIMIT);
        let mut runtime = JsRuntime::new(DenoRuntimeOptions {
            create_params: Some(params),
            module_loader: Some(std::rc::Rc::new(FsModuleLoader)),
            ..Default::default()
        });
        let _held = refuse.then(|| {
            deno_core::scope!(scope, runtime);
            v8::ArrayBuffer::try_new_backing_store(scope, LIMIT - budget.used()).unwrap()
        });
        let result = runtime.load_main_es_module_from_code(&entry, code).await;
        if refuse {
            let err = result.unwrap_err();
            assert!(
                err.to_string().contains("ArrayBuffer allocation failed"),
                "{err}"
            );
            assert_eq!(budget.used(), LIMIT);
        } else {
            let evaluated = runtime.mod_evaluate(result.unwrap());
            runtime.run_event_loop(Default::default()).await.unwrap();
            evaluated.await.unwrap();
        }
    }
}

// A resizable store can have a small blob but a large restore cost.
fn check_persisted_heap() {
    use super::{ExecutionConfig, execute_stateful, unwrap_snapshot_for_id};
    let run = |code: &str, snapshot, limit| {
        let (result, oom) = execute_stateful(code, snapshot, ExecutionConfig::new(limit));
        assert!(!oom);
        result
    };
    let (_, original, id) = run(
        "globalThis.data = new Uint16Array([42, 65535]); globalThis.resizable = new ArrayBuffer(1, {maxByteLength: 16777216});",
        None, 2 * LIMIT,
    ).unwrap();
    let load = || unwrap_snapshot_for_id(&original, &id).unwrap();
    let error = run("data[0] = 99", Some(load()), LIMIT).unwrap_err();
    assert!(
        error.contains("ArrayBuffer") && error.contains("budget"),
        "{error}"
    );
    let (_, next, next_id) = run(
        "if (data[0] !== 42 || data[1] !== 65535) throw Error('damaged heap'); data[0]++;",
        Some(load()),
        2 * LIMIT,
    )
    .unwrap();
    let restored = unwrap_snapshot_for_id(&next, &next_id).unwrap();
    run(
        "if (data[0] !== 43) throw Error('lost update')",
        Some(restored),
        2 * LIMIT,
    )
    .unwrap();
}
