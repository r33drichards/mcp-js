//! Run scripts/benchmark-v8-sandbox.py on Linux. Each process runs one
//! workload so its peak RSS includes V8 startup and only that workload.
use deno_core::{JsRuntime, RuntimeOptions, ToV8, convert::Uint8Array, v8};
use serde_json::json;
use server::engine::{self, ExecutionConfig, MIN_HEAP_MEMORY_MB, initialize_v8};
use std::time::{Duration, Instant};

// Use the engine's per-isolate budget for both builds.
#[path = "../src/engine/allocator.rs"]
mod allocator;

const HEAP_BYTES: usize = 128 * 1024 * 1024;

fn memory_kib(field: &str) -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").expect("requires Linux procfs");
    status
        .lines()
        .find_map(|line| line.strip_prefix(field))
        .expect("missing memory counter")
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap()
}

fn measure(iterations: usize, mut cycle: impl FnMut() -> Duration) {
    for _ in 0..3 {
        cycle();
    }
    let mut rss = vec![memory_kib("VmRSS:")];
    let mut latency = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        latency.push(cycle().as_nanos());
        rss.push(memory_kib("VmRSS:"));
    }
    println!(
        "{}",
        json!({
            "v8_version": v8::V8::get_version(),
            "sandbox": engine::v8_sandbox_enabled(),
            "debug_assertions": cfg!(debug_assertions),
            "libc": if cfg!(target_env = "musl") { "musl" } else { "gnu" },
            "peak_rss_kib": memory_kib("VmHWM:"),
            "rss_kib": rss,
            "latency_ns": latency,
        })
    );
}

fn transfer(bytes: usize, iterations: usize) {
    let mut runtime = JsRuntime::new(RuntimeOptions {
        create_params: Some(allocator::create_params_with_heap_limit(HEAP_BYTES).0),
        ..Default::default()
    });
    measure(iterations, || {
        deno_core::scope!(scope, runtime);
        // Exclude Rust input generation and validation. This times the
        // transfer of ownership (legacy) or allocation and copy (sandbox).
        let owned = Uint8Array::from(vec![0x5a; bytes]);
        let start = Instant::now();
        let value = owned.to_v8(scope).expect("binary transfer");
        let elapsed = start.elapsed();
        let view = v8::Local::<v8::Uint8Array>::try_from(value).unwrap();
        assert_eq!(view.byte_length(), bytes);
        assert_eq!(
            view.get_index(scope, (bytes - 1) as u32)
                .unwrap()
                .uint32_value(scope),
            Some(0x5a)
        );
        elapsed
    });
}

fn snapshot(bytes: usize, iterations: usize) {
    let run = |source: &str, previous| {
        let (result, oom) =
            engine::execute_stateful(source, previous, ExecutionConfig::new(HEAP_BYTES));
        assert!(!oom);
        result.expect("snapshot cycle").1
    };
    let mut wrapped = run(
        &format!("globalThis.payload = new Uint8Array({bytes}).fill(90);"),
        None,
    );
    let mut expected = 90u8;
    measure(iterations, || {
        let source = format!(
            "if (payload.length !== {bytes} || payload[0] !== {expected} ||
                 payload[payload.length - 1] !== 90) throw Error('bad restore');
             payload[0]++;"
        );
        let start = Instant::now();
        let raw = engine::unwrap_snapshot(&wrapped).expect("validate envelope");
        wrapped = run(&source, Some(raw));
        expected = expected.wrapping_add(1);
        start.elapsed()
    });
}

fn main() {
    let mut args = std::env::args().skip(1);
    let workload = args.next().expect("transfer or snapshot");
    let bytes = args.next().unwrap().parse().unwrap();
    let iterations = args.next().unwrap().parse().unwrap();
    assert!((2..=HEAP_BYTES / 4).contains(&bytes) && iterations > 0);
    initialize_v8();
    // Use identical initialization flags even when the first isolate
    // created in the process will be a snapshot creator.
    JsRuntime::init_platform(None);
    #[cfg(feature = "v8-sandbox")]
    assert!(
        engine::v8_sandbox_enabled(),
        "expected a sandboxed V8 build"
    );
    match workload.as_str() {
        "transfer" => transfer(bytes, iterations),
        "snapshot" => snapshot(bytes, iterations),
        _ => panic!("expected transfer or snapshot"),
    }
}
