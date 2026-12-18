//! The public Rust adapter uses the same IDs, output pages and heap storage
//! as the native engine. Exercise it without a separate session protocol.
#![cfg(feature = "embedded-quickjs")]

#[path = "support/approval.rs"]
mod approval;

use mcp_js_runtime::{
    Config, Event, ExecutionRequest, ExecutionService, ExecutionStatus, OutputQuery, Runtime,
};
use server::engine::{
    Engine,
    ffi_config::{BlobStoreBuilder, EngineConfigBuilder, ExecutionLimitsBuilder, StoreBackend},
    heap_storage::{FileHeapStorage, HeapStorage, MemoryHeapStorage},
    initialize_v8,
};
use std::{sync::Arc, time::Duration};

const WAIT: Duration = Duration::from_secs(10);

fn config() -> Arc<EngineConfigBuilder> {
    initialize_v8();
    EngineConfigBuilder::new()
        .limits(
            ExecutionLimitsBuilder::new()
                .heap_memory_max_mb(64)
                .execution_timeout_secs(10)
                .build()
                .unwrap(),
        )
        .policies_json(approval::cli())
}

fn submit(runtime: &Runtime, code: &str, heap: Option<String>) -> String {
    runtime
        .submit_execution(ExecutionRequest {
            code: code.into(),
            heap,
            snapshot: true,
            ..Default::default()
        })
        .unwrap()
}

fn completed_heap(runtime: &Runtime, id: &str) -> String {
    let observed = runtime.wait_execution(id, WAIT).unwrap();
    assert_eq!(observed.status, ExecutionStatus::Completed, "{observed:?}");
    let info = runtime.execution_info(id).unwrap();
    assert_eq!(info.status, "completed");
    assert_eq!(info.execution_id, id);
    assert!(
        runtime
            .execution_summaries()
            .unwrap()
            .iter()
            .any(|row| row.id == id)
    );
    info.heap
        .expect("successful stateful execution published a heap")
}

#[test]
fn v8_and_rust_hosts_observe_the_same_execution_and_saved_heap() {
    let dir = tempfile::tempdir().unwrap();
    let config = config()
        .data_dir(dir.path().to_str().unwrap().into())
        .heap_store(
            BlobStoreBuilder::new()
                .backend(StoreBackend::Directory)
                .build()
                .unwrap(),
        )
        .build()
        .unwrap();
    let engine = Engine::create(config.clone()).unwrap();
    let runtime = engine.as_runtime();
    let first = submit(&runtime, "globalThis.counter = 41", None);
    let heap = completed_heap(&runtime, &first);
    assert_eq!(
        engine.get_execution(first).unwrap().heap.as_deref(),
        Some(heap.as_str())
    );
    drop(runtime);
    engine.close().unwrap();
    drop(engine);

    // Restoration must also work after the original scheduler has gone away.
    let reopened = Engine::create(config).unwrap();
    let runtime = reopened.as_runtime();
    let next = submit(
        &runtime,
        "console.log(++globalThis.counter)",
        Some(heap.clone()),
    );
    assert_ne!(completed_heap(&runtime, &next), heap);
    let page = runtime
        .execution_output(&next, OutputQuery::default())
        .unwrap();
    assert_eq!(page.page.data, "42");
    assert_eq!(page.execution_id, next);
    assert_eq!(
        runtime
            .wait_execution(&next, Duration::ZERO)
            .unwrap()
            .status,
        ExecutionStatus::Unknown
    );
    reopened.close().unwrap();
}

#[test]
fn quickjs_accepts_the_native_heap_storage_trait_across_runtime_restarts() {
    // A separately defined Rust trait with identical methods cannot satisfy
    // this assignment across the metadata-store and runtime crate boundary.
    let storage: Arc<dyn HeapStorage> = Arc::new(MemoryHeapStorage::new());
    let runtime = Runtime::quickjs_with_storage(Config::default(), storage.clone()).unwrap();
    let first = submit(&runtime, "globalThis.counter = 41", None);
    let heap = completed_heap(&runtime, &first);
    drop(runtime);
    assert!(
        !futures::executor::block_on(storage.list())
            .unwrap()
            .is_empty()
    );

    let runtime = Runtime::quickjs_with_storage(Config::default(), storage).unwrap();
    let next = submit(
        &runtime,
        "console.log(++globalThis.counter)",
        Some(heap.clone()),
    );
    assert_ne!(completed_heap(&runtime, &next), heap);
    let page = runtime
        .execution_output(&next, OutputQuery::default())
        .unwrap();
    assert_eq!(page.page.data, "42");
}

#[test]
fn quickjs_restores_from_the_native_file_backend_after_reopening_the_directory() {
    let dir = tempfile::tempdir().unwrap();
    let open = || {
        let blobs: Arc<dyn HeapStorage> = Arc::new(FileHeapStorage::new(dir.path()));
        Runtime::quickjs_with_storage(Config::default(), blobs).unwrap()
    };
    let heap = {
        let runtime = open();
        let id = submit(&runtime, "globalThis.counter = 41", None);
        completed_heap(&runtime, &id)
    };
    let runtime = open();
    assert!(runtime.list_executions().unwrap().is_empty());
    let next = submit(&runtime, "console.log(++counter)", Some(heap));
    completed_heap(&runtime, &next);
    let page = runtime
        .get_execution_output(&next, OutputQuery::default())
        .unwrap();
    assert_eq!(page.page.data, "42");
}

#[test]
fn long_native_console_lines_drain_across_utf8_page_boundaries() {
    let engine = Engine::create(config().build().unwrap()).unwrap();
    let runtime = engine.as_runtime();
    let count = 650_000;
    let id = runtime
        .submit_execution(ExecutionRequest {
            code: format!("console.log('x' + '😀'.repeat({count})); console.log('done')"),
            ..Default::default()
        })
        .unwrap();
    let mut text = String::new();
    let mut fragments = 0;
    for _ in 0..6 {
        let chunk = runtime.wait_execution(&id, WAIT).unwrap();
        for event in chunk.output {
            let Event::Text(line) = event else {
                panic!("unexpected notification")
            };
            assert!(!line.is_empty());
            assert!(
                line.len() <= server::engine::execution::MAX_CONSOLE_OUTPUT_PAGE_BYTES as usize
            );
            fragments += 1;
            text.push_str(&line);
        }
        if chunk.status == ExecutionStatus::Completed {
            break;
        }
        assert_eq!(chunk.status, ExecutionStatus::Yielded);
    }
    assert!(fragments >= 4);
    assert_eq!(text.len(), count * 4 + 5);
    assert!(text == format!("x{}done", "😀".repeat(count)));
    assert_eq!(
        runtime.wait_execution(&id, Duration::ZERO).unwrap().status,
        ExecutionStatus::Unknown
    );
    engine.close().unwrap();
}

#[test]
fn preempting_an_observer_leaves_native_execution_running_until_cancelled() {
    let engine = Engine::create(config().build().unwrap()).unwrap();
    let runtime = engine.as_runtime();
    assert!(
        runtime
            .submit_execution(ExecutionRequest {
                code: "console.log('should not execute')".into(),
                snapshot: true,
                ..Default::default()
            })
            .is_err()
    );
    assert!(engine.list_executions().unwrap().is_empty());

    // Native output is published in full pages during execution, then
    // flushed at completion. Include the separator in the first page.
    let width = server::engine::console::BLOB_PAGE_SIZE - 1;
    let id = runtime
        .submit_execution(ExecutionRequest {
            code: format!("console.log('start'.padEnd({width}, ' ')); await new Promise(resolve => setTimeout(resolve, 7000))"),
            ..Default::default()
        })
        .unwrap();
    let mut output = runtime.wait_execution(&id, Duration::ZERO).unwrap();
    assert_eq!(output.status, ExecutionStatus::Yielded);

    // An inline store can expose several partial pages before the first
    // newline. Wait for a complete line before asking the observer to yield.
    let deadline = std::time::Instant::now() + Duration::from_secs(4);
    while engine
        .get_execution_output(id.clone(), None, None, None, None)
        .unwrap()
        .total_lines
        == 0
    {
        assert!(std::time::Instant::now() < deadline, "no guest output");
        std::thread::sleep(Duration::from_millis(10));
    }
    let worker = runtime.clone();
    let target = id.clone();
    let observing = std::thread::spawn(move || worker.wait_execution(&target, WAIT).unwrap());
    runtime.preempt_execution(&id).unwrap();
    let yielded = observing.join().unwrap();
    assert_eq!(yielded.status, ExecutionStatus::Yielded);
    output.output.extend(yielded.output);
    assert!(
        matches!(&output.output[..], [Event::Text(line)] if line.trim_end() == "start" && line.len() == width),
        "unexpected event lengths: {:?}",
        output
            .output
            .iter()
            .map(|event| match event {
                Event::Text(text) | Event::Notify(text) => text.len(),
            })
            .collect::<Vec<_>>()
    );
    assert_eq!(engine.get_execution(id.clone()).unwrap().status, "running");
    runtime.cancel_execution(&id).unwrap();
    let done = runtime.wait_execution(&id, WAIT).unwrap();
    assert_eq!(done.status, ExecutionStatus::Terminated);
    assert!(done.output.is_empty());
    assert_eq!(engine.get_execution(id).unwrap().status, "cancelled");
    runtime.shutdown_executions().unwrap();
    assert!(
        runtime
            .submit_execution(ExecutionRequest {
                code: "1".into(),
                ..Default::default()
            })
            .is_err()
    );
    engine.close().unwrap();
}
