//! Per-execution limits shared by the native and WASI engines.

// Server operator default/ceiling; embedded callers pass u64::MAX.
// Unused in the runtime crate itself, hence the allow.
#[allow(dead_code)]
pub const DEFAULT_EXECUTION_TIMEOUT_SECS: u64 = 30;
#[allow(dead_code)]
pub(crate) const MAX_EXECUTION_TIMEOUT_SECS: u64 = 300;

/// Minimum heap memory in MB. deno_core runs bootstrap JavaScript during
/// JsRuntime creation (before our near-heap-limit callback is installed),
/// and the web-compat layer (streams polyfill, fetch classes, URL,
/// encoding, node: modules) adds to that baseline. The heap must be large
/// enough for this bootstrap to complete — smaller values cause
/// `FatalProcessOutOfMemory` → `abort()` or spurious OOM errors before
/// user code runs.
pub const MIN_HEAP_MEMORY_MB: usize = 16;
pub(crate) const BYTES_PER_MEGABYTE: usize = 1024 * 1024;

pub(crate) fn normalize_execution_limits(
    heap_memory_max_bytes: usize,
    execution_timeout_secs: u64,
    requested_heap_memory_max_mb: Option<usize>,
    requested_execution_timeout_secs: Option<u64>,
) -> Result<(usize, u64), String> {
    let heap_ceiling_bytes = heap_memory_max_bytes.max(MIN_HEAP_MEMORY_MB * BYTES_PER_MEGABYTE);
    let max_bytes = match requested_heap_memory_max_mb {
        Some(mb) => mb
            .max(MIN_HEAP_MEMORY_MB)
            .checked_mul(BYTES_PER_MEGABYTE)
            .ok_or_else(|| "heap_memory_max_mb is too large for this platform".to_string())?
            .min(heap_ceiling_bytes),
        None => heap_ceiling_bytes,
    };
    // The ceiling argument is the operator-configured bound. Embedded
    // callers pass u64::MAX for no deadline; an explicit request is honored
    // up to that bound, with no separate validation maximum.
    let timeout = match requested_execution_timeout_secs {
        Some(0) => {
            return Err("execution_timeout_secs must be at least 1".to_string());
        }
        Some(secs) => secs.min(execution_timeout_secs),
        None => execution_timeout_secs,
    };
    Ok((max_bytes, timeout))
}
