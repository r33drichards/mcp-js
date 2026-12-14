pub mod artifacts;
pub mod compression;
pub mod console;
pub mod crypto;
pub mod encoding;
pub mod execution;
pub mod execution_worker;
pub mod fetch;
pub mod fetch_auth;
pub mod ffi;
pub mod ffi_config;
pub mod fs;
pub mod fs_chunker;
pub mod fs_content_merge;
pub mod fs_gc;
pub mod fs_labels;
pub mod fs_merge;
pub mod fs_mount;
pub mod fs_store;
pub mod fs_tree;
pub mod heap_storage;
pub mod heap_tags;
pub(crate) mod host_fs;
pub mod hooks;
pub mod http2;
pub mod mcp_client;
pub mod host_tools;
pub mod mcp_oauth;
pub mod module_loader;
mod native_io;
pub mod node_compat;
pub mod opa;
pub mod run_js_file;
pub mod session_log;
pub mod subprocess;
pub mod timers;
pub mod url_support;
pub mod urlpattern_support;
pub mod wasm_stub;
pub mod web_compat;
pub mod net_tcp;
pub mod websocket;

pub use console::HardeningConfig;

use deno_core::v8;
use deno_core::{
    JsRuntime, JsRuntimeForSnapshot, ModuleSpecifier, RuntimeOptions as DenoRuntimeOptions,
};
use sha2::{Digest, Sha256};
use std::alloc::{Layout, alloc, alloc_zeroed, dealloc};
use std::collections::HashMap;
use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use swc_core::common::{
    GLOBALS, Globals, Mark, SourceMap, comments::SingleThreadedComments, sync::Lrc,
};
use swc_core::ecma::codegen::{Emitter, text_writer::JsWriter};
use swc_core::ecma::parser::{Parser, StringInput, Syntax, TsSyntax, lexer::Lexer};
use swc_core::ecma::transforms::base::{fixer::fixer, hygiene::hygiene, resolver};
use swc_core::ecma::transforms::typescript::strip;
use swc_core::ecma::visit::swc_ecma_ast::Pass;

use tokio::sync::Semaphore;

use self::artifacts::{
    Artifact, ArtifactMeta, ArtifactState, ArtifactStore, DEFAULT_ARTIFACT_MAX_TOTAL_BYTES,
    UploadGrant, UploadGrants, UploadReservation,
};
use self::console::{ConsoleLogState, HostConsoleBridge, HostConsoleWriter};
use self::execution::{
    ConsoleOutputPage, ExecutionId, ExecutionInfo, ExecutionRegistry, ExecutionSummary,
};

use crate::engine::heap_storage::{AnyHeapStorage, HeapStorage};
use crate::engine::heap_tags::{HeapTagEntry, HeapTagStore};
use crate::engine::session_log::{SessionLog, SessionLogEntry};
use wasmparser::Validator;

use std::sync::atomic::AtomicU8;

use serde::Serialize;
use serde_json::{Value, json};

use crate::cluster::ClusterNode;
use crate::engine::fs_merge::Prefer;
use crate::mcp::{ToolCatalog, built_in_tool_catalog};

pub const DEFAULT_EXECUTION_TIMEOUT_SECS: u64 = 30;
/// Default maximum native memory (bytes) a WASM module may declare when no
/// per-module limit is set. 16 MiB.
pub const DEFAULT_WASM_MAX_BYTES: usize = 16 * 1024 * 1024;
/// Minimum heap memory in MB. deno_core runs bootstrap JavaScript during
/// JsRuntime creation (before our near-heap-limit callback is installed),
/// and the web-compat layer (streams polyfill, fetch classes, URL,
/// encoding, node: modules) adds to that baseline. The heap must be large
/// enough for this bootstrap to complete — smaller values cause
/// `FatalProcessOutOfMemory` → `abort()` or spurious OOM errors before
/// user code runs.
pub const MIN_HEAP_MEMORY_MB: usize = 16;
const MAX_EXECUTION_TIMEOUT_SECS: u64 = 300;
const BYTES_PER_MEGABYTE: usize = 1024 * 1024;

fn normalize_execution_limits(
    heap_memory_max_bytes: usize,
    execution_timeout_secs: u64,
    requested_heap_memory_max_mb: Option<usize>,
    requested_execution_timeout_secs: Option<u64>,
) -> Result<(usize, u64), String> {
    let heap_ceiling_bytes =
        heap_memory_max_bytes.max(MIN_HEAP_MEMORY_MB * BYTES_PER_MEGABYTE);
    let max_bytes = match requested_heap_memory_max_mb {
        Some(mb) => mb
            .max(MIN_HEAP_MEMORY_MB)
            .checked_mul(BYTES_PER_MEGABYTE)
            .ok_or_else(|| "heap_memory_max_mb is too large for this platform".to_string())?
            .min(heap_ceiling_bytes),
        None => heap_ceiling_bytes,
    };
    let timeout = match requested_execution_timeout_secs {
        Some(secs) if !(1..=MAX_EXECUTION_TIMEOUT_SECS).contains(&secs) => {
            return Err(format!(
                "execution_timeout_secs must be between 1 and {MAX_EXECUTION_TIMEOUT_SECS}"
            ));
        }
        Some(secs) => secs.min(execution_timeout_secs),
        None => execution_timeout_secs,
    };
    Ok((max_bytes, timeout))
}

// ── V8 initialization ───────────────────────────────────────────────────

fn validate_node_import_attributes(scope: &mut v8::PinScope, attributes: &HashMap<String, String>) {
    let Some((attribute, value)) = attributes.iter().find(|(key, _)| key.as_str() != "type") else {
        return;
    };
    let message = v8::String::new(
        scope,
        &format!(
            "Import attribute \"{}\" with value \"{}\" is not supported",
            attribute, value
        ),
    )
    .unwrap();
    let exception = v8::Exception::type_error(scope, message);
    let object = exception.to_object(scope).unwrap();
    let code_key = v8::String::new(scope, "code").unwrap();
    let code_value = v8::String::new(scope, "ERR_IMPORT_ATTRIBUTE_UNSUPPORTED").unwrap();
    object.set(scope, code_key.into(), code_value.into());
    scope.throw_exception(exception);
}

pub fn initialize_v8() {
    // Snapshot creators and live isolates share V8's read-only heap. Keep
    // it sealed when producing a custom snapshot alongside live executions.
    v8::V8::set_flags_from_string("--js-defer-import-eval --no-extensible-ro-snapshot");

    // deno_core initializes V8 automatically on first JsRuntime creation.
    // Kept as the common process-init hook for callers (main.rs, tests, fuzz).
    //
    // Note: V8 145 (bundled with deno_core 0.381) does not support
    // --no-harmony-sharedarraybuffer or --regexp-backtrace-limit flags.
    // SharedArrayBuffer is removed via JS in the hardening step instead.
    // ReDoS is mitigated by the per-execution timeout.

    // Install the process-level rustls CryptoProvider. The dependency graph
    // compiles rustls with both backends (aws-lc-rs via tokio-rustls's
    // defaults, ring via reqwest's rustls-tls), and with both present every
    // rustls config built without an explicit provider — node:http2 TLS
    // connects, wss:// WebSockets — panics with "Could not automatically
    // determine the process-level CryptoProvider". Ring matches what reqwest
    // already uses, so the process speaks with one TLS backend. The `ring`
    // module is reachable through tokio-rustls's re-export because reqwest's
    // rustls-tls feature enables it crate-wide; if reqwest ever drops ring,
    // this line fails to compile rather than silently changing behavior.
    // Err means a provider is already installed — exactly the state we want.
    let _ = tokio_rustls::rustls::crypto::ring::default_provider().install_default();
}

// ── Snapshot envelope ───────────────────────────────────────────────────

/// Snapshot envelope: magic header + SHA-256 checksum + minimum size.
///
/// V8's Snapshot::Initialize calls abort() on invalid snapshot data, which
/// cannot be caught by Rust's panic machinery. To prevent this, we wrap
/// snapshots in an envelope that is validated before the data reaches V8.
///
/// The envelope is stored atomically with the snapshot data (rather than as
/// a separate storage key) so that the checksum and payload cannot go out of
/// sync — e.g., if the snapshot updates but a separately-stored checksum
/// doesn't, or vice versa.
///
/// Format: [MCPV8SNAP\0 (10 bytes)] [SHA-256 checksum (32 bytes)] [V8 snapshot payload]
///
/// Defense in depth against invalid data reaching V8:
///   1. Magic header — rejects obviously wrong data
///   2. SHA-256 checksum — rejects corrupted data
///   3. Minimum payload size — V8 snapshots are always 100KB+, so reject
///      anything smaller. This also prevents libfuzzer from synthesizing
///      valid envelopes.
const SNAPSHOT_MAGIC: &[u8] = b"MCPV8SNAP\x00";
const SNAPSHOT_HEADER_LEN: usize = 10 + 32; // magic (10) + SHA-256 checksum (32)
const MIN_SNAPSHOT_PAYLOAD: usize = 100 * 1024; // 100KB — smallest valid V8 snapshot

fn sha256_hash(data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize().into()
}

struct WrappedSnapshot {
    data: Vec<u8>,
    content_hash: String,
}

fn wrap_snapshot(data: &[u8]) -> WrappedSnapshot {
    let hash = sha256_hash(data);
    let mut wrapped = Vec::with_capacity(SNAPSHOT_HEADER_LEN + data.len());
    wrapped.extend_from_slice(SNAPSHOT_MAGIC);
    wrapped.extend_from_slice(&hash);
    wrapped.extend_from_slice(data);
    let content_hash = hash
        .iter()
        .map(|b| format!("{:02x}", b))
        .collect::<String>();
    WrappedSnapshot {
        data: wrapped,
        content_hash,
    }
}

pub fn unwrap_snapshot(data: &[u8]) -> Result<Vec<u8>, String> {
    if data.len() < SNAPSHOT_HEADER_LEN {
        return Err("Snapshot data too small".to_string());
    }
    if &data[..SNAPSHOT_MAGIC.len()] != SNAPSHOT_MAGIC {
        return Err("Invalid snapshot: missing magic header".to_string());
    }
    let stored_checksum: [u8; 32] = data[SNAPSHOT_MAGIC.len()..SNAPSHOT_HEADER_LEN]
        .try_into()
        .unwrap();
    let payload = &data[SNAPSHOT_HEADER_LEN..];
    if payload.len() < MIN_SNAPSHOT_PAYLOAD {
        return Err("Invalid snapshot: payload too small".to_string());
    }
    if sha256_hash(payload) != stored_checksum {
        return Err("Invalid snapshot: checksum mismatch".to_string());
    }
    Ok(payload.to_vec())
}

fn parse_heap_snapshot_key(key: &str) -> Result<[u8; 32], String> {
    if key.len() != 64
        || !key
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(
            "Invalid heap snapshot key: expected 64 lowercase hexadecimal characters".into(),
        );
    }
    let mut digest = [0u8; 32];
    hex::decode_to_slice(key, &mut digest).map_err(|_| "Invalid heap snapshot key".to_string())?;
    Ok(digest)
}

fn unwrap_snapshot_for_id(data: &[u8], requested_id: &str) -> Result<Vec<u8>, String> {
    let expected = parse_heap_snapshot_key(requested_id)?;
    let payload = unwrap_snapshot(data)?;
    if sha256_hash(&payload) != expected {
        return Err("Invalid snapshot: content ID mismatch".to_string());
    }
    Ok(payload)
}

fn snapshot_read_limit(heap_memory_max_bytes: usize) -> Result<usize, String> {
    heap_memory_max_bytes
        .checked_add(SNAPSHOT_HEADER_LEN)
        .ok_or_else(|| "heap snapshot read limit is too large for this platform".to_string())
}

// ── Bounded ArrayBuffer allocator ────────────────────────────────────────
//
// Typed arrays (Uint8Array, etc.) allocate backing stores through V8's
// ArrayBuffer::Allocator, which lives outside the managed JS heap. The
// default allocator uses malloc/calloc and has no size limit — when the
// system runs out of memory V8 calls FatalProcessOutOfMemory → abort().
//
// This custom allocator tracks total allocated bytes and returns null when
// the limit is exceeded. V8 treats a null return as an allocation failure
// and throws a JS-level RangeError instead of aborting the process.

struct BoundedAllocatorState {
    allocated: AtomicUsize,
    limit: usize,
}

const ARRAY_BUF_ALIGN: usize = 16; // match platform malloc alignment

unsafe extern "C" fn bounded_allocate(state: &BoundedAllocatorState, len: usize) -> *mut c_void {
    if len == 0 {
        return std::ptr::null_mut();
    }
    // Atomically reserve space; undo if over limit.
    let prev = state.allocated.fetch_add(len, Ordering::SeqCst);
    if prev.saturating_add(len) > state.limit {
        state.allocated.fetch_sub(len, Ordering::SeqCst);
        return std::ptr::null_mut();
    }
    let Ok(layout) = Layout::from_size_align(len, ARRAY_BUF_ALIGN) else {
        state.allocated.fetch_sub(len, Ordering::SeqCst);
        return std::ptr::null_mut();
    };
    let ptr = unsafe { alloc_zeroed(layout) };
    if ptr.is_null() {
        state.allocated.fetch_sub(len, Ordering::SeqCst);
        return std::ptr::null_mut();
    }
    ptr as *mut c_void
}

unsafe extern "C" fn bounded_allocate_uninitialized(
    state: &BoundedAllocatorState,
    len: usize,
) -> *mut c_void {
    if len == 0 {
        return std::ptr::null_mut();
    }
    let prev = state.allocated.fetch_add(len, Ordering::SeqCst);
    if prev.saturating_add(len) > state.limit {
        state.allocated.fetch_sub(len, Ordering::SeqCst);
        return std::ptr::null_mut();
    }
    let Ok(layout) = Layout::from_size_align(len, ARRAY_BUF_ALIGN) else {
        state.allocated.fetch_sub(len, Ordering::SeqCst);
        return std::ptr::null_mut();
    };
    let ptr = unsafe { alloc(layout) };
    if ptr.is_null() {
        state.allocated.fetch_sub(len, Ordering::SeqCst);
        return std::ptr::null_mut();
    }
    ptr as *mut c_void
}

unsafe extern "C" fn bounded_free(state: &BoundedAllocatorState, data: *mut c_void, len: usize) {
    if data.is_null() || len == 0 {
        return;
    }
    let Ok(layout) = Layout::from_size_align(len, ARRAY_BUF_ALIGN) else {
        return;
    };
    unsafe { dealloc(data as *mut u8, layout) };
    state.allocated.fetch_sub(len, Ordering::SeqCst);
}

unsafe extern "C" fn bounded_drop(state: *const BoundedAllocatorState) {
    drop(unsafe { Box::from_raw(state as *mut BoundedAllocatorState) });
}

static BOUNDED_VTABLE: v8::RustAllocatorVtable<BoundedAllocatorState> = v8::RustAllocatorVtable {
    allocate: bounded_allocate,
    allocate_uninitialized: bounded_allocate_uninitialized,
    free: bounded_free,
    drop: bounded_drop,
};

fn create_bounded_allocator(limit: usize) -> v8::UniqueRef<v8::Allocator> {
    let state = Box::new(BoundedAllocatorState {
        allocated: AtomicUsize::new(0),
        limit,
    });
    unsafe { v8::new_rust_allocator(Box::into_raw(state), &BOUNDED_VTABLE) }
}

// ── V8 fatal OOM handler ─────────────────────────────────────────────────
//
// When V8 encounters an allocation that exceeds its internal limits (e.g.
// `new Array(1e9)` exceeds FixedArray::kMaxLength), it calls
// `FatalProcessOutOfMemory` which invokes this handler. This is NOT a
// recoverable condition — V8 may hold internal locks and have global state
// in an inconsistent state. Approaches like setjmp/longjmp or panic
// corrupt V8's global state and cause SIGSEGV in subsequent V8 operations.
//
// We log a descriptive message and abort. In production, the process
// manager should restart the server. The MIN_HEAP_MEMORY_MB floor and
// near_heap_limit_callback handle the vast majority of OOM scenarios
// gracefully — this handler only fires for pathological allocations that
// exceed V8's internal structural limits.

unsafe extern "C" fn oom_error_handler(
    location: *const std::ffi::c_char,
    details: &v8::OomDetails,
) {
    let loc = if location.is_null() {
        "unknown"
    } else {
        unsafe { std::ffi::CStr::from_ptr(location) }
            .to_str()
            .unwrap_or("unknown")
    };
    eprintln!(
        "V8 fatal OOM at {}: is_heap_oom={} — aborting process. \
         Consider increasing heap_memory_max_mb or simplifying the script.",
        loc, details.is_heap_oom,
    );
    std::process::abort();
}

// ── V8 heap / timeout helpers ───────────────────────────────────────────

fn create_params_with_heap_limit(heap_memory_max_bytes: usize) -> v8::CreateParams {
    let min_bytes = MIN_HEAP_MEMORY_MB * 1024 * 1024;
    let clamped = heap_memory_max_bytes.max(min_bytes);
    v8::CreateParams::default()
        .heap_limits(0, clamped)
        .array_buffer_allocator(create_bounded_allocator(clamped))
}

struct HeapLimitCallbackData {
    isolate_ptr: *mut v8::Isolate,
    oom_flag: Arc<AtomicBool>,
}

/// RAII guard that frees the HeapLimitCallbackData on drop, ensuring no
/// leak even when catch_unwind catches a panic from deno_core/V8.
struct HeapLimitGuard {
    ptr: *mut HeapLimitCallbackData,
}

impl Drop for HeapLimitGuard {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                let _ = Box::from_raw(self.ptr);
            }
        }
    }
}

unsafe impl Send for HeapLimitCallbackData {}
unsafe impl Sync for HeapLimitCallbackData {}

unsafe extern "C" fn near_heap_limit_callback(
    data: *mut std::ffi::c_void,
    current_heap_limit: usize,
    _initial_heap_limit: usize,
) -> usize {
    let cb_data = unsafe { &*(data as *const HeapLimitCallbackData) };
    cb_data.oom_flag.store(true, Ordering::SeqCst);
    let isolate = unsafe { &mut *cb_data.isolate_ptr };
    isolate.terminate_execution();
    current_heap_limit * 2
}

fn install_heap_limit_callback(
    isolate: &mut v8::Isolate,
    oom_flag: Arc<AtomicBool>,
) -> *mut HeapLimitCallbackData {
    // Install the OOM error handler to convert fatal V8 OOM (which
    // normally calls abort()) into a Rust panic that catch_unwind catches.
    isolate.set_oom_error_handler(oom_error_handler);

    let data = Box::new(HeapLimitCallbackData {
        isolate_ptr: isolate as *mut v8::Isolate,
        oom_flag,
    });
    let data_ptr = Box::into_raw(data);
    isolate
        .add_near_heap_limit_callback(near_heap_limit_callback, data_ptr as *mut std::ffi::c_void);
    data_ptr
}

fn classify_termination_error(
    oom_flag: &AtomicBool,
    timed_out: bool,
    original_error: String,
) -> String {
    if oom_flag.load(Ordering::SeqCst) {
        "Out of memory: V8 heap limit exceeded. Try increasing heap_memory_max_mb.".to_string()
    } else if timed_out {
        "Execution timed out: script exceeded the time limit. Try increasing execution_timeout_secs.".to_string()
    } else {
        original_error
    }
}

// ── TypeScript type stripping ────────────────────────────────────────────
//
// Uses SWC to strip TypeScript type annotations from the input code,
// producing plain JavaScript that V8 can execute. This is type *removal*
// only — no type checking is performed. Plain JavaScript passes through
// unchanged.

/// Parse a 64-char lowercase/uppercase hex string into a 32-byte CA id.
/// Returns `None` for anything that is not exactly a 32-byte hex blob (e.g. a
/// human-readable label name).
pub fn parse_ca_hex(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

fn refop_str(op: fs_labels::RefOp) -> &'static str {
    match op {
        fs_labels::RefOp::Create => "create",
        fs_labels::RefOp::Push => "push",
        fs_labels::RefOp::Reset => "reset",
        fs_labels::RefOp::Force => "force",
    }
}

/// A label and its current head CA id (hex), for API/CLI responses.
#[derive(Debug, Clone, serde::Serialize, uniffi::Record)]
pub struct FsLabelView {
    pub name: String,
    pub ca_id: String,
}

/// One reflog entry, hex-rendered, for API/CLI responses.
#[derive(Debug, Clone, serde::Serialize, uniffi::Record)]
pub struct FsRefLogView {
    pub at: i64,
    pub from: Option<String>,
    pub to: String,
    pub op: String,
    /// Optional human note recorded with the move (omitted when absent).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// Outcome of an [`Engine::fs_push`].
#[derive(Debug, Clone, serde::Serialize, uniffi::Enum)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum FsPushOutcome {
    /// The label now points at `ca_id`.
    Advanced { label: String, ca_id: String },
    /// The label moved since the caller pulled — re-pull and retry (or force).
    Rejected {
        label: String,
        current: Option<String>,
    },
}

/// Result of an [`Engine::fs_merge`].
#[derive(Debug, Clone, serde::Serialize, uniffi::Enum)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum FsMergeResult {
    /// A clean merge; the new snapshot has this CA id.
    Merged { ca_id: String },
    /// Unresolved conflicts; no snapshot was produced.
    Conflict { conflicts: Vec<FsMergeConflictView> },
}

/// One conflicting path. Each side is a content id (hex of the entry) when the
/// file is present on that side, or `null` when it is absent (delete). For text
/// files the response also carries diff3 conflict markers and unified diffs so
/// the caller can review and resolve at line level.
#[derive(Debug, Clone, serde::Serialize, uniffi::Record)]
pub struct FsMergeConflictView {
    pub path: String,
    pub base: Option<String>,
    pub ours: Option<String>,
    pub theirs: Option<String>,
    /// Detected content type: `text`, `binary`, `sqlite`, or `modify/delete`.
    pub kind: String,
    /// diff3-marked text to edit and write back (text conflicts only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub markers: Option<String>,
    /// Unified diff base -> ours (text conflicts only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff_ours: Option<String>,
    /// Unified diff base -> theirs (text conflicts only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff_theirs: Option<String>,
}

/// Request identity available to fs-snapshot policies. MCP transports provide
/// both fields; native callers may omit them while still being subject to the
/// object-level policy checks.
#[derive(Clone, Copy, Default)]
pub(crate) struct FsSnapshotPolicyContext<'a> {
    session_id: Option<&'a str>,
    mcp_headers: Option<&'a Value>,
}

impl<'a> FsSnapshotPolicyContext<'a> {
    pub(crate) fn new(session_id: Option<&'a str>, mcp_headers: Option<&'a Value>) -> Self {
        Self {
            session_id,
            mcp_headers,
        }
    }
}

#[derive(Serialize)]
struct FsSnapshotMergePolicyInput<'a> {
    ours: &'a str,
    theirs: &'a str,
    base: Option<&'a str>,
    prefer: &'static str,
}

#[derive(Serialize)]
struct FsSnapshotReflogPolicyInput<'a> {
    from: Option<&'a str>,
    to: &'a str,
}

#[derive(Serialize)]
struct FsSnapshotPolicyInput<'a> {
    op: &'a str,
    label: Option<&'a str>,
    ca_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    session_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mcp_headers: Option<&'a Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    current_ca_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expected_ca_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    force: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    allow_unlogged: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    merge: Option<FsSnapshotMergePolicyInput<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reflog: Option<FsSnapshotReflogPolicyInput<'a>>,
}

impl<'a> FsSnapshotPolicyInput<'a> {
    fn new(
        op: &'a str,
        label: Option<&'a str>,
        ca_id: Option<&'a str>,
        context: FsSnapshotPolicyContext<'a>,
    ) -> Self {
        Self {
            op,
            label,
            ca_id,
            session_id: context.session_id,
            mcp_headers: context.mcp_headers,
            current_ca_id: None,
            expected_ca_id: None,
            force: None,
            allow_unlogged: None,
            merge: None,
            reflog: None,
        }
    }

    fn merge(
        op: &'a str,
        ca_id: Option<&'a str>,
        ours: &'a str,
        theirs: &'a str,
        base: Option<&'a str>,
        prefer: Prefer,
        context: FsSnapshotPolicyContext<'a>,
    ) -> Self {
        let mut input = Self::new(op, None, ca_id, context);
        input.merge = Some(FsSnapshotMergePolicyInput {
            ours,
            theirs,
            base,
            prefer: match prefer {
                Prefer::None => "none",
                Prefer::Ours => "ours",
                Prefer::Theirs => "theirs",
            },
        });
        input
    }
}

/// A stable content id for a manifest entry: blake3 of its canonical encoding.
/// Lets a caller tell whether two sides' versions of a path differ.
fn entry_content_id(e: &fs_store::Entry) -> String {
    let bytes = bincode::serialize(e).unwrap_or_default();
    ca_to_hex(blake3::hash(&bytes).as_bytes())
}

/// Render a 32-byte CA id as lowercase hex.
pub fn ca_to_hex(id: &[u8; 32]) -> String {
    let mut s = String::with_capacity(64);
    for b in id {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

pub fn strip_typescript_types(code: &str) -> Result<String, String> {
    let cm: Lrc<SourceMap> = Default::default();

    let fm = cm.new_source_file(swc_core::common::FileName::Anon.into(), code.to_string());

    let comments = SingleThreadedComments::default();

    let lexer = Lexer::new(
        // JSX/TSX is intentionally disabled: the pipeline only strips TypeScript
        // types and does not transform JSX, so accepting JSX would emit code that
        // V8 rejects at runtime. Disabling tsx also re-enables `<T>value` type
        // assertions, which are ambiguous with JSX when tsx is on.
        Syntax::Typescript(TsSyntax {
            tsx: false,
            ..Default::default()
        }),
        Default::default(),
        StringInput::from(&*fm),
        Some(&comments),
    );

    let mut parser = Parser::new_from(lexer);

    let mut program = parser
        .parse_program()
        .map_err(|e| format!("TypeScript parse error: {:?}", e))?;

    // Report non-fatal parse errors but don't fail on them
    for e in parser.take_errors() {
        tracing::warn!("TypeScript parse warning: {:?}", e);
    }

    let globals = Globals::default();
    GLOBALS.set(&globals, || {
        let unresolved_mark = Mark::new();
        let top_level_mark = Mark::new();

        // Conduct identifier scope analysis
        resolver(unresolved_mark, top_level_mark, true).process(&mut program);

        // Remove typescript types
        strip(unresolved_mark, top_level_mark).process(&mut program);

        // Fix up any identifiers with the same name, but different contexts
        hygiene().process(&mut program);

        // Ensure that we have enough parenthesis
        fixer(Some(&comments)).process(&mut program);

        let mut buf = vec![];
        {
            let mut emitter = Emitter {
                cfg: swc_core::ecma::codegen::Config::default(),
                cm: cm.clone(),
                comments: Some(&comments),
                wr: JsWriter::new(cm.clone(), "\n", &mut buf, None),
            };

            emitter
                .emit_program(&program)
                .map_err(|e| format!("Failed to emit JavaScript: {:?}", e))?;
        }

        String::from_utf8(buf).map_err(|e| format!("Non-UTF8 output: {}", e))
    })
}

/// Size of a single WASM memory page in bytes (64 KiB per the spec).
const WASM_PAGE_BYTES: u64 = 65_536;

/// Estimated bytes per WASM table element (funcref/externref pointer + V8 overhead).
const WASM_TABLE_ELEMENT_BYTES: u64 = 8;

/// Validate that a WASM module's resource declarations fit within the
/// allocated heap budget. Checks both direct declarations (memory/table
/// sections) and imported memories/tables, since both cause V8 to allocate
/// native memory outside the JS heap during compilation.
fn validate_wasm_resources(
    name: &str,
    bytes: &[u8],
    max_memory_bytes: usize,
) -> Result<(), String> {
    use wasmparser::{Parser, Payload, TypeRef};

    let budget = max_memory_bytes as u64;
    let max_pages = budget / WASM_PAGE_BYTES;
    let max_table_elements = budget / WASM_TABLE_ELEMENT_BYTES;

    for payload in Parser::new(0).parse_all(bytes) {
        match payload {
            Ok(Payload::MemorySection(reader)) => {
                for mem in reader {
                    let mem = mem.map_err(|e| format!("Invalid WASM module '{}': {}", name, e))?;
                    if mem.initial > max_pages {
                        return Err(format!(
                            "WASM module '{}': memory too large ({} pages = {} MiB, budget allows {} pages = {} MiB)",
                            name,
                            mem.initial,
                            mem.initial * 64 / 1024,
                            max_pages,
                            max_pages * 64 / 1024,
                        ));
                    }
                }
            }
            Ok(Payload::TableSection(reader)) => {
                for table in reader {
                    let table =
                        table.map_err(|e| format!("Invalid WASM module '{}': {}", name, e))?;
                    if table.ty.initial > max_table_elements {
                        return Err(format!(
                            "WASM module '{}': table too large ({} elements, budget allows {})",
                            name, table.ty.initial, max_table_elements,
                        ));
                    }
                }
            }
            Ok(Payload::ImportSection(reader)) => {
                for import in reader {
                    let import =
                        import.map_err(|e| format!("Invalid WASM module '{}': {}", name, e))?;
                    match import.ty {
                        TypeRef::Memory(mem) => {
                            if mem.initial > max_pages {
                                return Err(format!(
                                    "WASM module '{}': imported memory too large ({} pages = {} MiB, budget allows {} pages = {} MiB)",
                                    name,
                                    mem.initial,
                                    mem.initial * 64 / 1024,
                                    max_pages,
                                    max_pages * 64 / 1024,
                                ));
                            }
                        }
                        TypeRef::Table(table_ty) => {
                            if table_ty.initial > max_table_elements {
                                return Err(format!(
                                    "WASM module '{}': imported table too large ({} elements, budget allows {})",
                                    name, table_ty.initial, max_table_elements,
                                ));
                            }
                        }
                        _ => {}
                    }
                }
            }
            Err(_) => break, // Structural errors caught by Validator
            _ => {}
        }
    }
    Ok(())
}

/// Check if a WASM module has any imports (used to decide whether
/// auto-instantiation without an imports object is possible).
fn wasm_has_imports(bytes: &[u8]) -> bool {
    use wasmparser::{Parser, Payload};
    for payload in Parser::new(0).parse_all(bytes) {
        if let Ok(Payload::ImportSection(reader)) = payload {
            return reader.count() > 0;
        }
    }
    false
}

/// Compile and inject WASM modules using V8's native API.
///
/// For every module, the compiled `WebAssembly.Module` is exposed as a global
/// named `__wasm_<name>`. This allows JavaScript code to instantiate modules
/// that require an imports object (e.g. WASI modules like SQLite).
///
/// Modules with **no imports** are also auto-instantiated and their exports
/// bound as a global named `<name>` (backwards-compatible behaviour).
///
/// Uses `v8::WasmModuleObject::compile` to compile raw `.wasm` bytes directly
/// (no JS string serialization).
pub fn inject_wasm_modules(
    runtime: &mut JsRuntime,
    modules: &[WasmModule],
    wasm_default_max_bytes: usize,
) -> Result<(), String> {
    if modules.is_empty() {
        return Ok(());
    }

    deno_core::scope!(scope, runtime);
    let global = scope.get_current_context().global(scope);

    // Look up WebAssembly.Instance constructor once.
    let wa_key =
        v8::String::new(scope, "WebAssembly").ok_or("Failed to create 'WebAssembly' string")?;
    let wa_obj = global
        .get(scope, wa_key.into())
        .ok_or("WebAssembly not found on global")?;
    let wa_obj: v8::Local<v8::Object> = wa_obj
        .try_into()
        .map_err(|_| "WebAssembly is not an object")?;

    let instance_key =
        v8::String::new(scope, "Instance").ok_or("Failed to create 'Instance' string")?;
    let instance_ctor = wa_obj
        .get(scope, instance_key.into())
        .ok_or("WebAssembly.Instance not found")?;
    let instance_ctor: v8::Local<v8::Function> = instance_ctor
        .try_into()
        .map_err(|_| "WebAssembly.Instance is not a function")?;

    let exports_key =
        v8::String::new(scope, "exports").ok_or("Failed to create 'exports' string")?;

    for m in modules {
        // Pre-validate WASM bytes with wasmparser before handing them to V8.
        // V8's WASM compiler allocates native (non-heap) memory that isn't bounded
        // by our JS heap limits, so malformed modules can OOM the process.
        // wasmparser is a lightweight, safe validator that rejects invalid modules
        // before V8 gets a chance to allocate unbounded memory.
        Validator::new()
            .validate_all(&m.bytes)
            .map_err(|e| format!("Invalid WASM module '{}': {}", m.name, e))?;

        // Reject modules declaring resources that exceed the per-module budget.
        let limit = m.max_memory_bytes.unwrap_or(wasm_default_max_bytes);
        validate_wasm_resources(&m.name, &m.bytes, limit)?;

        // Compile WASM bytes directly via V8's native API — no JS string generation.
        let module_obj = v8::WasmModuleObject::compile(scope, &m.bytes)
            .ok_or_else(|| format!("Failed to compile WASM module '{}'", m.name))?;

        let has_imports = wasm_has_imports(&m.bytes);
        let module_val: v8::Local<v8::Value> = module_obj.into();

        // Always expose the compiled WebAssembly.Module as __wasm_<name>.
        // This lets JS code instantiate modules that need an imports object:
        //   var instance = new WebAssembly.Instance(__wasm_sqlite, { ... });
        let module_global_name = format!("__wasm_{}", m.name);
        let module_key = v8::String::new(scope, &module_global_name)
            .ok_or_else(|| format!("Failed to create module global name for '{}'", m.name))?;
        global.set(scope, module_key.into(), module_val);

        if has_imports {
            // Module requires imports — skip auto-instantiation.
            // The compiled WebAssembly.Module is available as __wasm_<name>
            // for manual instantiation in JavaScript.
            tracing::debug!(
                "WASM module '{}' has imports — available as '{}' for manual instantiation in JS",
                m.name, module_global_name
            );
        } else {
            // No imports needed — auto-instantiate and expose exports as <name>.
            let instance = instance_ctor
                .new_instance(scope, &[module_val])
                .ok_or_else(|| format!("Failed to instantiate WASM module '{}'", m.name))?;

            let exports = instance
                .get(scope, exports_key.into())
                .ok_or_else(|| format!("Failed to get exports from WASM module '{}'", m.name))?;

            let name_key = v8::String::new(scope, &m.name).ok_or_else(|| {
                format!("Failed to create global name for WASM module '{}'", m.name)
            })?;
            global.set(scope, name_key.into(), exports);
        }
    }

    Ok(())
}

// ── Stateless / stateful execution via deno_core ─────────────────────────
//
// deno_core's JsRuntime wraps V8 Isolate + Context + event loop.
// An IsolateHandle is published for external cancellation (used by
// `run_js` for async timeout via `tokio::select!`).
// Tests and fuzz targets pass a no-op handle.

#[derive(Clone, Copy, Debug)]
pub enum CompileMode {
    CommonJs,
    EsModule,
    Ambiguous,
}

fn compile_commonjs(runtime: &mut JsRuntime, specifier: &str, source: &str) -> Result<(), String> {
    let wrapped =
        format!("(function (exports, require, module, __filename, __dirname) {{\n{source}\n}});");
    deno_core::scope!(scope, runtime);
    let scope = std::pin::pin!(v8::TryCatch::new(scope));
    let scope = scope.init();
    let source = v8::String::new(&scope, &wrapped).ok_or("failed to allocate check source")?;
    let resource_name =
        v8::String::new(&scope, specifier).ok_or("failed to allocate check specifier")?;
    let origin = v8::ScriptOrigin::new(
        &scope,
        resource_name.into(),
        0,
        0,
        false,
        -1,
        None,
        false,
        false,
        false,
        None,
    );
    if v8::Script::compile(&scope, source, Some(&origin)).is_some() {
        return Ok(());
    }
    Err(scope
        .exception()
        .and_then(|error| error.to_string(&scope))
        .map(|error| error.to_rust_string_lossy(&scope))
        .unwrap_or_else(|| "CommonJS syntax error".to_owned()))
}

fn compile_es_module(runtime: &mut JsRuntime, specifier: &str, source: &str) -> Result<(), String> {
    deno_core::scope!(scope, runtime);
    let scope = std::pin::pin!(v8::TryCatch::new(scope));
    let scope = scope.init();
    let source = v8::String::new(&scope, source).ok_or("failed to allocate check source")?;
    let resource_name =
        v8::String::new(&scope, specifier).ok_or("failed to allocate check specifier")?;
    let origin = v8::ScriptOrigin::new(
        &scope,
        resource_name.into(),
        0,
        0,
        false,
        -1,
        None,
        false,
        false,
        true,
        None,
    );
    let mut source = v8::script_compiler::Source::new(source, Some(&origin));
    if v8::script_compiler::compile_module(&scope, &mut source).is_some() {
        return Ok(());
    }
    Err(scope
        .exception()
        .and_then(|error| error.to_string(&scope))
        .map(|error| error.to_rust_string_lossy(&scope))
        .unwrap_or_else(|| "ES module syntax error".to_owned()))
}

fn compile_source(
    runtime: &mut JsRuntime,
    specifier: &str,
    source: &str,
    mode: CompileMode,
) -> Result<(), String> {
    match mode {
        CompileMode::CommonJs => compile_commonjs(runtime, specifier, source),
        CompileMode::EsModule => compile_es_module(runtime, specifier, source),
        CompileMode::Ambiguous => compile_commonjs(runtime, specifier, source)
            .or_else(|_| compile_es_module(runtime, specifier, source)),
    }
}

/// Execute code as an ES module. All code is always executed as a module,
/// which supports `import` declarations, `export`, and top-level `await`.
// Build the dedicated current-thread runtime each isolate runs on.
//
// V8/deno_core is single-threaded and deno_core's async op driver dispatches ops
// through `deno_unsync`, which requires a `RuntimeFlavor::CurrentThread` runtime
// (on a multi-thread runtime it panics in debug and deadlocks fs ops in
// release). We are called from `spawn_blocking` (a blocking task), so building
// and driving a fresh current-thread runtime here is allowed — no dedicated OS
// thread needed.
//
// Ops that need the server's multi-thread runtime don't run their I/O here: the
// S3 client (heap + fs blobs) captures that runtime's Handle at construction and
// bridges via `handle.spawn(...).await`, and cross-worker fs blobs are pre-staged
// into the local cache by `build_fs_mount` before the isolate runs.
fn isolate_runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("Failed to create current-thread runtime: {}", e))
}

struct OperatorScripts<'a> {
    module_namespace: String,
    init_script: Option<&'a str>,
    pre_run_script: Option<&'a str>,
}

async fn evaluate_module(
    runtime: &mut JsRuntime,
    code: &str,
    name: &str,
    module_namespace: &str,
    main_module_specifier: Option<&str>,
) -> Result<deno_core::ModuleId, String> {
    let main_url = if let Some(specifier) = main_module_specifier {
        ModuleSpecifier::parse(specifier)
            .map_err(|e| format!("invalid main module specifier: {}", e))?
    } else {
        // A fresh isolate has no previous module URLs. Restored isolates use
        // the input snapshot's digest so concurrent branches and restarts
        // never reuse an entry in the saved module map or request OS entropy.
        ModuleSpecifier::parse(&format!("file:///{name}_{module_namespace}.js"))
            .map_err(|e| format!("internal specifier error: {}", e))?
    };

    // Restored sessions may already contain a main module. Only native
    // harnesses with an explicit entry URL designate a new main module.
    let mod_id = if main_module_specifier.is_some() {
        runtime
            .load_main_es_module_from_code(&main_url, code.to_string())
            .await
    } else {
        runtime
            .load_side_es_module_from_code(&main_url, code.to_string())
            .await
    }
    .map_err(|e| format!("{}", e))?;

    let eval_future = runtime.mod_evaluate(mod_id);

    runtime
        .run_event_loop(Default::default())
        .await
        .map_err(|e| format!("{}", e))?;

    eval_future.await.map_err(|e| format!("{}", e))?;

    Ok(mod_id)
}

fn execute_module(
    rt: &tokio::runtime::Runtime,
    runtime: &mut JsRuntime,
    code: &str,
    bootstrap_script: Option<&str>,
    operator_scripts: &OperatorScripts<'_>,
    main_module_specifier: Option<&str>,
    compile_module: Option<(&str, &str, CompileMode)>,
) -> Result<String, String> {
    if let Some(script) = bootstrap_script {
        runtime
            .execute_script("<mcp-v8-bootstrap>", script.to_owned())
            .map_err(|error| format!("{}", error))?;
    }

    // CRITICAL: run the load, module evaluation, AND event loop inside ONE
    // `block_on`. `mod_evaluate` runs the module's top-level synchronous code
    // immediately (up to the first await), which submits async ops — so it must
    // execute under this current-thread runtime's context too, not between
    // `block_on` calls (where the ambient multi-thread runtime is current and
    // deno_unsync's op spawn would panic/deadlock).
    rt.block_on(async move {
        if let Some(script) = operator_scripts.init_script
            && !init_marker_present(runtime)?
        {
            evaluate_module(runtime, script, "init_script", &operator_scripts.module_namespace, None)
                .await
                .map_err(|e| format!("init script failed: {e}"))?;
            set_init_marker(runtime)?;
        }
        if let Some(script) = operator_scripts.pre_run_script {
            evaluate_module(runtime, script, "pre_run_script", &operator_scripts.module_namespace, None)
                .await
                .map_err(|e| format!("pre-run script failed: {e}"))?;
        }

        let mod_id = evaluate_module(runtime, code, "main", &operator_scripts.module_namespace, main_module_specifier).await?;
        if let Some((specifier, source, mode)) = compile_module {
            compile_source(runtime, specifier, source, mode)?;
        }

        // A reserved module export carries structured results independently of logs.
        // Ordinary modules without this export retain their empty result.
        let namespace = runtime
            .get_module_namespace(mod_id)
            .map_err(|e| e.to_string())?;
        deno_core::scope!(scope, runtime);
        let namespace = v8::Local::new(scope, namespace);
        let key = v8::String::new(scope, "__mcp_http_result").ok_or("result key allocation")?;
        let value = namespace
            .get(scope, key.into())
            .ok_or("result lookup failed")?;
        if value.is_undefined() {
            return Ok(String::new());
        }
        let value =
            v8::Local::<v8::String>::try_from(value).map_err(|_| "invalid structured result")?;
        if value.length() > 2 * 1024 * 1024 {
            return Err("structured result exceeds limit".into());
        }
        Ok(value.to_rust_string_lossy(scope))
    })
}

/// Global set after the init script (`--init-script`) runs successfully.
/// Persisted through heap snapshots, so each stateful heap lineage runs the
/// script once. Presence-only: it does not track the script's content, and
/// user code can `delete` it to force a re-init on the next execution.
pub const INIT_MARKER_GLOBAL: &str = "__mcpV8InitDone";

/// True when a previous successful init-script run set the marker (persisted
/// via the heap snapshot for stateful lineages).
fn init_marker_present(runtime: &mut JsRuntime) -> Result<bool, String> {
    deno_core::scope!(scope, runtime);
    let global = scope.get_current_context().global(scope);
    let key =
        v8::String::new(scope, INIT_MARKER_GLOBAL).ok_or("Failed to create init-marker key")?;
    Ok(global.get(scope, key.into()).is_some_and(|v| v.is_true()))
}

/// Set from Rust only after the init module evaluated to completion, so the
/// script cannot skip or fake its own success. DONT_ENUM keeps the marker out
/// of `Object.keys(globalThis)`; it stays configurable so an operator can
/// force a re-init with `delete globalThis.__mcpV8InitDone`.
fn set_init_marker(runtime: &mut JsRuntime) -> Result<(), String> {
    deno_core::scope!(scope, runtime);
    let global = scope.get_current_context().global(scope);
    let key =
        v8::String::new(scope, INIT_MARKER_GLOBAL).ok_or("Failed to create init-marker key")?;
    let val = v8::Boolean::new(scope, true);
    global
        .define_own_property(
            scope,
            key.into(),
            val.into(),
            v8::PropertyAttribute::DONT_ENUM,
        )
        .ok_or("Failed to set init marker")?;
    Ok(())
}

/// Configuration bundle for `execute_stateless` / `execute_stateful`.
///
/// Only `heap_memory_max_bytes` is required; everything else defaults to
/// sensible values (`None`, `&[]`, fresh `Arc<Mutex<None>>`).
pub struct ExecutionConfig<'a> {
    pub heap_memory_max_bytes: usize,
    pub isolate_handle: Arc<Mutex<Option<v8::IsolateHandle>>>,
    pub wasm_modules: &'a [WasmModule],
    pub wasm_default_max_bytes: usize,
    pub fetch_config: Option<&'a fetch::FetchConfig>,
    pub websocket_config: Option<&'a websocket::WebSocketConfig>,
    pub http2_config: Option<&'a http2::Http2Config>,
    pub io_hooks: hooks::io::IoHooks,
    /// Loopback-only TCP for `node:net` servers/clients (Node-compat
    /// harnesses). Off unless explicitly set.
    pub net_tcp_config: Option<net_tcp::NetTcpConfig>,
    pub fs_config: Option<&'a fs::FsConfig>,
    /// Optional overlay mount. When present, the fs ops operate on this virtual
    /// filesystem instead of the host. Independent of the heap snapshot handle.
    pub fs_mount: Option<fs::FsMountHandle>,
    pub mcp_headers: Option<serde_json::Value>,
    pub subprocess_config: Option<&'a subprocess::SubprocessConfig>,
    pub console_tree: Option<mcp_metadata_store::RuntimeTree>,
    pub console_error_tree: Option<mcp_metadata_store::RuntimeTree>,
    pub host_console_writer: Option<HostConsoleWriter>,
    pub process_exit_state: Option<&'a console::ProcessExitState>,
    pub module_loader_config: Option<&'a module_loader::ModuleLoaderConfig>,
    pub bootstrap_script: Option<&'a str>,
    pub main_module_specifier: Option<&'a str>,
    /// An additional module to compile after `code` evaluates, without evaluating it.
    pub compile_module: Option<(&'a str, &'a str, CompileMode)>,
    pub mcp_config: Option<&'a mcp_client::McpConfig>,
    /// Per-mitigation sandbox hardening. Default is all-off (unhardened).
    pub hardening: console::HardeningConfig,
    /// When present, the `artifact(key, mime, bytes)` global is available and
    /// writes into this store, recording emitted keys for the execution.
    pub artifact_state: Option<ArtifactState>,
    /// Operator init script: runs before the user code whenever the isolate
    /// lacks the `__mcpV8InitDone` marker (fresh isolates and restored heaps
    /// that never ran it). TypeScript already stripped.
    pub init_script: Option<&'a str>,
    /// Operator pre-run script: runs before the user code on every execution,
    /// after the init script when both fire. TypeScript already stripped.
    pub pre_run_script: Option<&'a str>,
}

impl<'a> ExecutionConfig<'a> {
    pub fn new(heap_memory_max_bytes: usize) -> Self {
        Self {
            heap_memory_max_bytes,
            isolate_handle: Arc::new(Mutex::new(None)),
            wasm_modules: &[],
            wasm_default_max_bytes: heap_memory_max_bytes,
            fetch_config: None,
            websocket_config: None,
            http2_config: None,
            io_hooks: Default::default(),
            net_tcp_config: None,
            fs_config: None,
            fs_mount: None,
            mcp_headers: None,
            subprocess_config: None,
            console_tree: None,
            host_console_writer: None,
            console_error_tree: None,
            process_exit_state: None,
            module_loader_config: None,
            bootstrap_script: None,
            main_module_specifier: None,
            compile_module: None,
            mcp_config: None,
            hardening: console::HardeningConfig::default(),
            artifact_state: None,
            init_script: None,
            pre_run_script: None,
        }
    }

    /// Set the per-mitigation sandbox hardening configuration.
    pub fn hardening(mut self, hardening: console::HardeningConfig) -> Self {
        self.hardening = hardening;
        self
    }

    pub fn mcp_headers(mut self, mcp_headers: Option<serde_json::Value>) -> Self {
        self.mcp_headers = mcp_headers;
        self
    }

    pub fn maybe_subprocess_config(
        mut self,
        config: Option<&'a subprocess::SubprocessConfig>,
    ) -> Self {
        self.subprocess_config = config;
        self
    }

    pub fn isolate_handle(mut self, handle: Arc<Mutex<Option<v8::IsolateHandle>>>) -> Self {
        self.isolate_handle = handle;
        self
    }

    pub fn wasm_modules(mut self, modules: &'a [WasmModule]) -> Self {
        self.wasm_modules = modules;
        self
    }

    pub fn wasm_default_max_bytes(mut self, bytes: usize) -> Self {
        self.wasm_default_max_bytes = bytes;
        self
    }

    #[allow(dead_code)]
    pub fn fetch_config(mut self, config: &'a fetch::FetchConfig) -> Self {
        self.fetch_config = Some(config);
        self
    }

    pub fn console_tree(mut self, tree: impl Into<mcp_metadata_store::RuntimeTree>) -> Self {
        self.console_tree = Some(tree.into());
        self
    }

    pub fn maybe_host_console_writer(mut self, writer: Option<HostConsoleWriter>) -> Self {
        self.host_console_writer = writer;
        self
    }

    pub fn console_error_tree(mut self, tree: impl Into<mcp_metadata_store::RuntimeTree>) -> Self {
        self.console_error_tree = Some(tree.into());
        self
    }

    pub fn process_exit_state(mut self, state: &'a console::ProcessExitState) -> Self {
        self.process_exit_state = Some(state);
        self
    }

    pub fn module_loader_config(mut self, config: &'a module_loader::ModuleLoaderConfig) -> Self {
        self.module_loader_config = Some(config);
        self
    }

    pub fn bootstrap_script(mut self, script: &'a str) -> Self {
        self.bootstrap_script = Some(script);
        self
    }

    pub fn main_module_specifier(mut self, specifier: &'a str) -> Self {
        self.main_module_specifier = Some(specifier);
        self
    }

    /// Compile a module after evaluating `code`, without evaluating the module itself.
    pub fn compile_module(
        mut self,
        specifier: &'a str,
        source: &'a str,
        mode: CompileMode,
    ) -> Self {
        self.compile_module = Some((specifier, source, mode));
        self
    }

    pub fn maybe_fetch_config(mut self, config: Option<&'a fetch::FetchConfig>) -> Self {
        self.fetch_config = config;
        self
    }

    pub fn maybe_websocket_config(
        mut self,
        config: Option<&'a websocket::WebSocketConfig>,
    ) -> Self {
        self.websocket_config = config;
        self
    }

    pub fn maybe_http2_config(mut self, config: Option<&'a http2::Http2Config>) -> Self {
        self.http2_config = config;
        self
    }

    pub fn io_hooks(mut self, hooks: hooks::io::IoHooks) -> Self {
        self.io_hooks = hooks;
        self
    }

    pub fn maybe_net_tcp_config(mut self, config: Option<net_tcp::NetTcpConfig>) -> Self {
        self.net_tcp_config = config;
        self
    }

    pub fn maybe_fs_config(mut self, config: Option<&'a fs::FsConfig>) -> Self {
        self.fs_config = config;
        self
    }

    pub fn maybe_fs_mount(mut self, mount: Option<fs::FsMountHandle>) -> Self {
        self.fs_mount = mount;
        self
    }

    pub fn maybe_mcp_config(mut self, config: Option<&'a mcp_client::McpConfig>) -> Self {
        self.mcp_config = config;
        self
    }

    pub fn maybe_artifact_state(mut self, state: Option<ArtifactState>) -> Self {
        self.artifact_state = state;
        self
    }

    pub fn maybe_init_script(mut self, script: Option<&'a str>) -> Self {
        self.init_script = script;
        self
    }

    pub fn maybe_pre_run_script(mut self, script: Option<&'a str>) -> Self {
        self.pre_run_script = script;
        self
    }
}

/// Stateless execution — creates a fresh JsRuntime (no snapshot).
/// Publishes an IsolateHandle for external cancellation.
/// Returns (result, oom_flag).
pub fn execute_stateless(
    code: &str,
    config: ExecutionConfig<'_>,
) -> (Result<String, String>, bool) {
    let ExecutionConfig {
        heap_memory_max_bytes,
        isolate_handle,
        wasm_modules,
        wasm_default_max_bytes,
        fetch_config,
        websocket_config,
        http2_config,
        io_hooks,
        net_tcp_config,
        fs_config,
        fs_mount,
        mcp_headers,
        subprocess_config,
        console_tree,
        host_console_writer,
        console_error_tree,
        process_exit_state,
        module_loader_config,
        bootstrap_script,
        main_module_specifier,
        compile_module,
        mcp_config,
        hardening,
        artifact_state,
        init_script,
        pre_run_script,
    } = config;
    let operator_scripts = OperatorScripts {
        module_namespace: "fresh".to_string(),
        init_script,
        pre_run_script,
    };
    let oom_flag = Arc::new(AtomicBool::new(false));

    let result = catch_unwind(AssertUnwindSafe(|| {
        let params = create_params_with_heap_limit(heap_memory_max_bytes);
        let native_io_budget = native_io::NativeIoBudget::default();
        let mut extensions = Vec::new();
        if console_tree.is_some() || host_console_writer.is_some() || process_exit_state.is_some() {
            extensions.push(console::create_extension());
        }
        if fetch_config.is_some() {
            extensions.push(fetch::create_extension());
        }
        if subprocess_config.is_some() {
            extensions.push(subprocess::create_extension());
        }
        if websocket_config.is_some() {
            extensions.push(websocket::create_extension());
        }
        if http2_config.is_some() {
            extensions.push(http2::create_extension());
        }
        if net_tcp_config.is_some() {
            extensions.push(net_tcp::create_extension());
        }
        if fs_config.is_some() {
            extensions.push(fs::create_extension());
        }
        if mcp_config.is_some() {
            extensions.push(mcp_client::create_extension());
        }
        if artifact_state.is_some() {
            extensions.push(artifacts::create_extension());
        }
        extensions.push(timers::create_extension());
        extensions.push(url_support::create_extension());
        extensions.push(encoding::create_extension());
        extensions.push(crypto::create_extension());
        extensions.push(compression::create_extension());
        extensions.push(urlpattern_support::create_extension());
        hooks::inventory::validate(&extensions)?;

        // Always create a module loader — all code runs as ES modules.
        let module_loader: Rc<dyn deno_core::ModuleLoader> = match module_loader_config {
            Some(config) => Rc::new(module_loader::NetworkModuleLoader::with_config_and_budget(
                config.clone(),
                native_io_budget.clone(),
            )),
            None => Rc::new(module_loader::NetworkModuleLoader::new_with_budget(
                native_io_budget.clone(),
            )),
        };

        let mut runtime = JsRuntime::new(DenoRuntimeOptions {
            create_params: Some(params),
            extensions,
            module_loader: Some(module_loader),
            validate_import_attributes_cb: Some(Box::new(validate_node_import_attributes)),
            ..Default::default()
        });
        runtime
            .op_state()
            .borrow_mut()
            .put(compression::DecompressionBudget::new(heap_memory_max_bytes));

        // Current-thread runtime that drives this isolate's async ops (see
        // `execute_module` / `isolate_runtime`).
        let rt = isolate_runtime()?;

        // Put console log state in OpState.
        if let Some(writer) = host_console_writer {
            runtime.op_state().borrow_mut().put(ConsoleLogState::new_with_host(writer));
        } else if let Some(tree) = console_tree {
            let console_state = match console_error_tree {
                Some(stderr_tree) => ConsoleLogState::new_with_stderr(tree, stderr_tree),
                None => ConsoleLogState::new(tree),
            };
            runtime.op_state().borrow_mut().put(console_state);
        }
        if let Some(state) = process_exit_state {
            runtime.op_state().borrow_mut().put(state.clone());
        }
        runtime
            .op_state()
            .borrow_mut()
            .put(native_io_budget.clone());

        // Put fetch config in OpState if OPA is configured.
        if let Some(fc) = fetch_config {
            runtime.op_state().borrow_mut().put(fc.clone());
        }

        // Put websocket config in OpState if websocket policies are configured.
        if let Some(wsc) = websocket_config {
            runtime.op_state().borrow_mut().put(wsc.clone());
        }

        // Put http2 config in OpState if http2 policies are configured.
        if let Some(h2c) = http2_config {
            runtime.op_state().borrow_mut().put(h2c.clone());
        }

        runtime.op_state().borrow_mut().put(io_hooks);

        // Put net config in OpState if loopback TCP is enabled.
        if let Some(ntc) = net_tcp_config.clone() {
            runtime.op_state().borrow_mut().put(ntc);
        }

        // Put fs config in OpState if filesystem policies are configured.
        if let Some(fsc) = fs_config {
            let fsc = fsc.clone().with_mcp_headers(mcp_headers.clone());
            runtime.op_state().borrow_mut().put(fsc);

            // Attach the session's overlay mount, if any, so fs ops operate on
            // the virtual filesystem (behind the same policy gate).
            if let Some(mount) = fs_mount.clone() {
                runtime.op_state().borrow_mut().put(mount);
            }
        }

        // Put subprocess config in OpState if subprocess policies are configured.
        if let Some(sc) = subprocess_config {
            runtime.op_state().borrow_mut().put(sc.clone());
        }

        // Put MCP config in OpState if MCP servers are configured.
        if let Some(mc) = mcp_config {
            runtime.op_state().borrow_mut().put(mc.clone());
        }

        // Put artifact state in OpState if an artifact store is attached.
        if let Some(ast) = &artifact_state {
            runtime.op_state().borrow_mut().put(ast.clone());
        }

        // Publish handle immediately so caller can terminate us.
        *isolate_handle.lock().unwrap() = Some(runtime.v8_isolate().thread_safe_handle());

        let cb_data_ptr = install_heap_limit_callback(runtime.v8_isolate(), oom_flag.clone());
        let _heap_guard = HeapLimitGuard { ptr: cb_data_ptr };

        // Inject WASM modules as globals via V8 native API.
        let eval_result =
            match inject_wasm_modules(&mut runtime, wasm_modules, wasm_default_max_bytes) {
                Err(e) => Err(e),
                Ok(()) => {
                    // Inject console JS wrapper.
                    if let Err(e) = console::inject_console(&mut runtime) {
                        return Err(e);
                    }
                    // Neutralize dangerous built-in ops (op_panic, print).
                    if let Err(e) = console::neutralize_dangerous_ops(&mut runtime) {
                        return Err(e);
                    }
                    // Inject atob/btoa (always available).
                    if let Err(e) = console::inject_base64(&mut runtime) {
                        return Err(e);
                    }
                    // Inject Blob/File/FormData (always available).
                    if let Err(e) = console::inject_web_apis(&mut runtime) {
                        return Err(e);
                    }
                    // Inject fetch() JS wrapper if OPA is configured.
                    if fetch_config.is_some() {
                        if let Err(e) = fetch::inject_fetch(&mut runtime) {
                            return Err(e);
                        }
                    }
                    // Inject subprocess JS wrapper if subprocess policies are configured.
                    if subprocess_config.is_some() {
                        if let Err(e) = subprocess::inject_subprocess(&mut runtime) {
                            return Err(e);
                        }
                    }
                    // Inject fs JS wrapper if filesystem policies are configured.
                    if fs_config.is_some() {
                        if let Err(e) = fs::inject_fs(&mut runtime) {
                            return Err(e);
                        }
                    }
                    // Inject mcp JS wrapper if MCP servers are configured.
                    if mcp_config.is_some() {
                        if let Err(e) = mcp_client::inject_mcp(&mut runtime) {
                            return Err(e);
                        }
                    }
                    // Inject artifact() JS wrapper if an artifact store is attached.
                    if artifact_state.is_some() {
                        if let Err(e) = artifacts::inject_artifact(&mut runtime) {
                            return Err(e);
                        }
                    }
                    // Inject setTimeout/clearTimeout (always available).
                    if let Err(e) = timers::inject_timers(&mut runtime) {
                        return Err(e);
                    }
                    // Inject the web-platform compat layer (events, abort,
                    // structuredClone, performance, ...). Needs timers.
                    if let Err(e) = web_compat::inject_web_compat(&mut runtime) {
                        return Err(e);
                    }
                    if let Err(e) = url_support::inject_url(&mut runtime) {
                        return Err(e);
                    }
                    if let Err(e) = encoding::inject_encoding(&mut runtime) {
                        return Err(e);
                    }
                    if let Err(e) = crypto::inject_crypto(&mut runtime) {
                        return Err(e);
                    }
                    if let Err(e) = web_compat::inject_web_compat_extras(&mut runtime) {
                        return Err(e);
                    }
                    // Inject the WebSocket class if websocket policies are
                    // configured. Needs the web-compat layer (EventTarget,
                    // MessageEvent, DOMException, Blob).
                    if websocket_config.is_some() {
                        if let Err(e) = websocket::inject_websocket(&mut runtime) {
                            return Err(e);
                        }
                    }
                    // Bind the http2 ops for the node:http2 shim if http2
                    // policies are configured.
                    if http2_config.is_some() {
                        if let Err(e) = http2::inject_http2(&mut runtime) {
                            return Err(e);
                        }
                    }
                    // Bind the loopback TCP ops for the node:net shim if
                    // enabled.
                    if net_tcp_config.is_some() {
                        if let Err(e) = net_tcp::inject_net_tcp(&mut runtime) {
                            return Err(e);
                        }
                    }
                    // Harden sandbox: freeze ops, neutralize introspection, remove __bootstrap.
                    // Must run after all inject_* calls and before user code.
                    if let Err(e) = console::harden_runtime(&mut runtime, hardening) {
                        return Err(e);
                    }
                    execute_module(
                        &rt,
                        &mut runtime,
                        code,
                        bootstrap_script,
                        &operator_scripts,
                        main_module_specifier,
                        compile_module,
                    )
                }
            };

        // Flush any remaining console output before runtime is dropped.
        console::flush_console(&mut runtime)?;

        *isolate_handle.lock().unwrap() = None;

        eval_result
    }));

    let oom = oom_flag.load(Ordering::SeqCst);
    match result {
        Ok(Ok(output)) => (Ok(output), oom),
        Ok(Err(e)) => (Err(classify_termination_error(&oom_flag, false, e)), oom),
        Err(_panic) => {
            *isolate_handle.lock().unwrap() = None;
            (
                Err(classify_termination_error(
                    &oom_flag,
                    false,
                    "V8 execution panicked unexpectedly".to_string(),
                )),
                oom,
            )
        }
    }
}

/// Stateful execution — creates a JsRuntimeForSnapshot, executes code,
/// then takes a snapshot. Publishes an IsolateHandle for external cancellation.
/// Takes raw (already unwrapped) snapshot data. Returns (result, oom_flag).
pub fn execute_stateful(
    code: &str,
    raw_snapshot: Option<Vec<u8>>,
    config: ExecutionConfig<'_>,
) -> (Result<(String, Vec<u8>, String), String>, bool) {
    let ExecutionConfig {
        heap_memory_max_bytes,
        isolate_handle,
        wasm_modules,
        wasm_default_max_bytes,
        fetch_config,
        websocket_config,
        http2_config,
        io_hooks,
        net_tcp_config,
        fs_config,
        fs_mount,
        mcp_headers,
        subprocess_config,
        console_tree,
        host_console_writer,
        console_error_tree,
        process_exit_state,
        module_loader_config,
        bootstrap_script,
        main_module_specifier,
        compile_module,
        mcp_config,
        hardening,
        artifact_state,
        init_script,
        pre_run_script,
    } = config;
    let operator_scripts = OperatorScripts {
        module_namespace: raw_snapshot.as_deref()
            .map(|snapshot| blake3::hash(snapshot).to_hex().to_string())
            .unwrap_or_else(|| "fresh".to_string()),
        init_script,
        pre_run_script,
    };
    let oom_flag = Arc::new(AtomicBool::new(false));
    let _ = compile_module;

    let result = catch_unwind(AssertUnwindSafe(|| {
        // Box::leak to get &'static [u8] required by RuntimeOptions::startup_snapshot.
        // We reclaim the memory after the runtime is consumed by snapshot().
        let leaked_snapshot: Option<(*mut [u8], &'static [u8])> =
            raw_snapshot.filter(|d| !d.is_empty()).map(|data| {
                tracing::debug!("creating isolate from snapshot");
                let ptr = Box::into_raw(data.into_boxed_slice());
                let static_ref: &'static [u8] = unsafe { &*ptr };
                (ptr, static_ref)
            });

        if leaked_snapshot.is_none() {
            tracing::debug!("creating new isolate");
        }

        if let Some((ptr, snapshot)) = leaked_snapshot {
            // V8 aborts on a version mismatch. IsValid checks the embedded
            // version without deserializing, but requires enough header bytes.
            let compatible = snapshot.len() >= MIN_SNAPSHOT_PAYLOAD
                && snapshot.len() <= i32::MAX as usize
                && v8::StartupData::from(snapshot).is_valid();
            if !compatible {
                // The compatibility check has finished and no isolate owns it.
                unsafe { drop(Box::from_raw(ptr)) };
                return Err(
                    "Heap snapshot is incompatible with this V8 runtime; start with a new heap"
                        .to_string(),
                );
            }
        }

        let startup_snapshot = leaked_snapshot.as_ref().map(|(_, s)| *s);
        let params = create_params_with_heap_limit(heap_memory_max_bytes);
        let native_io_budget = native_io::NativeIoBudget::default();

        let mut extensions = Vec::new();
        if console_tree.is_some() || host_console_writer.is_some() || process_exit_state.is_some() {
            extensions.push(console::create_extension());
        }
        if fetch_config.is_some() {
            extensions.push(fetch::create_extension());
        }
        if subprocess_config.is_some() {
            extensions.push(subprocess::create_extension());
        }
        if websocket_config.is_some() {
            extensions.push(websocket::create_extension());
        }
        if http2_config.is_some() {
            extensions.push(http2::create_extension());
        }
        if net_tcp_config.is_some() {
            extensions.push(net_tcp::create_extension());
        }
        if fs_config.is_some() {
            extensions.push(fs::create_extension());
        }
        if mcp_config.is_some() {
            extensions.push(mcp_client::create_extension());
        }
        if artifact_state.is_some() {
            extensions.push(artifacts::create_extension());
        }
        extensions.push(timers::create_extension());
        extensions.push(url_support::create_extension());
        extensions.push(encoding::create_extension());
        extensions.push(crypto::create_extension());
        extensions.push(compression::create_extension());
        extensions.push(urlpattern_support::create_extension());
        hooks::inventory::validate(&extensions)?;

        // Always create a module loader — all code runs as ES modules.
        let module_loader: Rc<dyn deno_core::ModuleLoader> = match module_loader_config {
            Some(config) => Rc::new(module_loader::NetworkModuleLoader::with_config_and_budget(
                config.clone(),
                native_io_budget.clone(),
            )),
            None => Rc::new(module_loader::NetworkModuleLoader::new_with_budget(
                native_io_budget.clone(),
            )),
        };

        let mut runtime = JsRuntimeForSnapshot::new(DenoRuntimeOptions {
            create_params: Some(params),
            startup_snapshot,
            extensions,
            module_loader: Some(module_loader),
            validate_import_attributes_cb: Some(Box::new(validate_node_import_attributes)),
            ..Default::default()
        });
        runtime
            .op_state()
            .borrow_mut()
            .put(compression::DecompressionBudget::new(heap_memory_max_bytes));

        // Current-thread runtime that drives this isolate's async ops (see
        // `execute_module` / `isolate_runtime`).
        let rt = isolate_runtime()?;

        // Put console log state in OpState.
        if let Some(writer) = host_console_writer {
            runtime.op_state().borrow_mut().put(ConsoleLogState::new_with_host(writer));
        } else if let Some(tree) = console_tree {
            let console_state = match console_error_tree {
                Some(stderr_tree) => ConsoleLogState::new_with_stderr(tree, stderr_tree),
                None => ConsoleLogState::new(tree),
            };
            runtime.op_state().borrow_mut().put(console_state);
        }
        if let Some(state) = process_exit_state {
            runtime.op_state().borrow_mut().put(state.clone());
        }
        runtime
            .op_state()
            .borrow_mut()
            .put(native_io_budget.clone());

        // Put fetch config in OpState if OPA is configured.
        if let Some(fc) = fetch_config {
            runtime.op_state().borrow_mut().put(fc.clone());
        }

        // Put websocket config in OpState if websocket policies are configured.
        if let Some(wsc) = websocket_config {
            runtime.op_state().borrow_mut().put(wsc.clone());
        }

        // Put http2 config in OpState if http2 policies are configured.
        if let Some(h2c) = http2_config {
            runtime.op_state().borrow_mut().put(h2c.clone());
        }

        runtime.op_state().borrow_mut().put(io_hooks);

        // Put net config in OpState if loopback TCP is enabled.
        if let Some(ntc) = net_tcp_config.clone() {
            runtime.op_state().borrow_mut().put(ntc);
        }

        // Put fs config in OpState if filesystem policies are configured.
        if let Some(fsc) = fs_config {
            let fsc = fsc.clone().with_mcp_headers(mcp_headers.clone());
            runtime.op_state().borrow_mut().put(fsc);

            // Attach the session's overlay mount, if any, so fs ops operate on
            // the virtual filesystem (behind the same policy gate).
            if let Some(mount) = fs_mount.clone() {
                runtime.op_state().borrow_mut().put(mount);
            }
        }

        // Put subprocess config in OpState if subprocess policies are configured.
        if let Some(sc) = subprocess_config {
            runtime.op_state().borrow_mut().put(sc.clone());
        }

        // Put MCP config in OpState if MCP servers are configured.
        if let Some(mc) = mcp_config {
            runtime.op_state().borrow_mut().put(mc.clone());
        }

        // Put artifact state in OpState if an artifact store is attached.
        if let Some(ast) = &artifact_state {
            runtime.op_state().borrow_mut().put(ast.clone());
        }

        // Publish handle immediately so caller can terminate us.
        *isolate_handle.lock().unwrap() = Some(runtime.v8_isolate().thread_safe_handle());

        let cb_data_ptr = install_heap_limit_callback(runtime.v8_isolate(), oom_flag.clone());
        let _heap_guard = HeapLimitGuard { ptr: cb_data_ptr };

        // When restoring from a snapshot, the JS-level setup (console wrappers,
        // sandbox hardening, WASM globals) is already baked in. Re-running these
        // scripts would fail because the sandbox is locked down (Deno.core is
        // non-configurable, Deno.core.ops is frozen). Only inject on fresh runtimes.
        let has_snapshot = leaked_snapshot.is_some();

        let output_result = if has_snapshot {
            execute_module(
                &rt,
                &mut runtime,
                code,
                bootstrap_script,
                &operator_scripts,
                main_module_specifier,
                None,
            )
        } else {
            // Inject WASM modules as globals via V8 native API.
            // Do NOT early-return here — snapshot() must be called below.
            match inject_wasm_modules(&mut runtime, wasm_modules, wasm_default_max_bytes) {
                Err(e) => Err(e),
                Ok(()) => {
                    // Inject console JS wrapper.
                    if let Err(e) = console::inject_console_snapshot(&mut runtime) {
                        return Err(e);
                    }
                    // Neutralize dangerous built-in ops (op_panic, print).
                    if let Err(e) = console::neutralize_dangerous_ops(&mut runtime) {
                        return Err(e);
                    }
                    // Inject atob/btoa (always available).
                    if let Err(e) = console::inject_base64_snapshot(&mut runtime) {
                        return Err(e);
                    }
                    // Inject Blob/File/FormData (always available).
                    if let Err(e) = console::inject_web_apis_snapshot(&mut runtime) {
                        return Err(e);
                    }
                    // Inject fetch() JS wrapper if OPA is configured.
                    if fetch_config.is_some() {
                        if let Err(e) = fetch::inject_fetch(&mut runtime) {
                            return Err(e);
                        }
                    }
                    // Inject subprocess JS wrapper if subprocess policies are configured.
                    if subprocess_config.is_some() {
                        if let Err(e) = subprocess::inject_subprocess(&mut runtime) {
                            return Err(e);
                        }
                    }
                    // Inject fs JS wrapper if filesystem policies are configured.
                    if fs_config.is_some() {
                        if let Err(e) = fs::inject_fs(&mut runtime) {
                            return Err(e);
                        }
                    }
                    // Inject mcp JS wrapper if MCP servers are configured.
                    if mcp_config.is_some() {
                        if let Err(e) = mcp_client::inject_mcp(&mut runtime) {
                            return Err(e);
                        }
                    }
                    // Inject artifact() JS wrapper if an artifact store is
                    // attached. Baked into the snapshot for restored runs.
                    if artifact_state.is_some() {
                        if let Err(e) = artifacts::inject_artifact_snapshot(&mut runtime) {
                            return Err(e);
                        }
                    }
                    // Inject setTimeout/clearTimeout (always available).
                    if let Err(e) = timers::inject_timers(&mut runtime) {
                        return Err(e);
                    }
                    // Inject the web-platform compat layer (events, abort,
                    // structuredClone, performance, ...). Needs timers.
                    if let Err(e) = web_compat::inject_web_compat_snapshot(&mut runtime) {
                        return Err(e);
                    }
                    if let Err(e) = url_support::inject_url_snapshot(&mut runtime) {
                        return Err(e);
                    }
                    if let Err(e) = encoding::inject_encoding_snapshot(&mut runtime) {
                        return Err(e);
                    }
                    if let Err(e) = crypto::inject_crypto_snapshot(&mut runtime) {
                        return Err(e);
                    }
                    if let Err(e) = web_compat::inject_web_compat_extras_snapshot(&mut runtime) {
                        return Err(e);
                    }
                    // Inject the WebSocket class if websocket policies are
                    // configured. Needs the web-compat layer (EventTarget,
                    // MessageEvent, DOMException, Blob).
                    if websocket_config.is_some() {
                        if let Err(e) = websocket::inject_websocket_snapshot(&mut runtime) {
                            return Err(e);
                        }
                    }
                    // Bind the http2 ops for the node:http2 shim if http2
                    // policies are configured.
                    if http2_config.is_some() {
                        if let Err(e) = http2::inject_http2_snapshot(&mut runtime) {
                            return Err(e);
                        }
                    }
                    // Harden sandbox: freeze ops, neutralize introspection, remove __bootstrap.
                    // Must run after all inject_* calls and before user code.
                    if let Err(e) = console::harden_runtime(&mut runtime, hardening) {
                        return Err(e);
                    }
                    execute_module(
                        &rt,
                        &mut runtime,
                        code,
                        bootstrap_script,
                        &operator_scripts,
                        main_module_specifier,
                        None,
                    )
                }
            }
        };

        // Flush any remaining console output before snapshot.
        console::flush_console_snapshot(&mut runtime)?;

        *isolate_handle.lock().unwrap() = None;

        // Consume runtime to create snapshot (replaces snapshot_creator.create_blob).
        let snapshot_data = runtime.snapshot();

        // Reclaim leaked snapshot input memory (safe: runtime is consumed).
        if let Some((ptr, _)) = leaked_snapshot {
            unsafe {
                let _ = Box::from_raw(ptr);
            }
        }

        match output_result {
            Ok(output) => {
                let wrapped = wrap_snapshot(&snapshot_data);
                Ok((output, wrapped.data, wrapped.content_hash))
            }
            Err(e) => Err(e),
        }
    }));

    let oom = oom_flag.load(Ordering::SeqCst);
    match result {
        Ok(Ok(triple)) => (Ok(triple), oom),
        Ok(Err(e)) => (Err(classify_termination_error(&oom_flag, false, e)), oom),
        Err(_panic) => {
            *isolate_handle.lock().unwrap() = None;
            (
                Err(classify_termination_error(
                    &oom_flag,
                    false,
                    "V8 execution panicked unexpectedly".to_string(),
                )),
                oom,
            )
        }
    }
}

// ── Engine ──────────────────────────────────────────────────────────────

#[derive(Debug)]
pub struct JsResult {
    pub output: String,
    pub heap: Option<String>,
}

/// A pre-loaded WASM module: human-readable name + raw `.wasm` bytes.
#[derive(Clone, Debug)]
pub struct WasmModule {
    pub name: String,
    pub bytes: Vec<u8>,
    /// Max native memory (bytes) this module may declare (linear memory + tables).
    /// Defaults to wasm_default_max_bytes when None.
    pub max_memory_bytes: Option<usize>,
    /// Optional operator-supplied description used for the module's MCP stub
    /// tool. When set, it is shown to downstream agents alongside the
    /// auto-generated usage hint. Defaults to None (auto-generated text only).
    pub description: Option<String>,
}

// The async driver and each blocking V8 task share this lifetime. Unwinding
// the driver cannot certify a detached blocking task stopped: its Arc keeps
// this guard alive until the isolate has actually been dropped.
struct ExecutionActivity {
    registry: Arc<ExecutionRegistry>,
    id: ExecutionId,
}
impl Drop for ExecutionActivity {
    fn drop(&mut self) {
        self.registry.fail(&self.id, "execution task ended without a terminal result".into());
        self.registry.mark_stopped(&self.id);
    }
}

#[derive(Clone, uniffi::Object)]
pub struct Engine {
    pub(crate) service_io: crate::service_io::ServiceIo,
    pub(crate) storage_owner: crate::owner_storage::OwnerStorage,
    pub(crate) http_functions: Arc<std::sync::OnceLock<crate::http_functions::Management>>,
    heap_storage: Option<AnyHeapStorage>,
    session_log: Option<SessionLog>,
    heap_tag_store: Option<HeapTagStore>,
    heap_memory_max_bytes: usize,
    execution_timeout_secs: u64,
    v8_semaphore: Arc<Semaphore>,
    /// V8's SnapshotCreator is not safe to run concurrently — multiple
    /// snapshot_creator instances on parallel threads cause SIGSEGV.
    /// This mutex serializes stateful V8 execution while stateless
    /// requests proceed in full parallelism.
    snapshot_mutex: Arc<tokio::sync::Mutex<()>>,
    /// Serializes native (UniFFI) file operations on a session's fs snapshot,
    /// so two concurrent native writes cannot both fold from the same base and
    /// lose one another's changes.
    native_fs_session_lock: Arc<tokio::sync::Mutex<()>>,
    /// Default max native memory (bytes) for WASM modules without a per-module limit.
    wasm_default_max_bytes: usize,
    /// WASM modules to inject as globals before every execution.
    wasm_modules: Arc<Vec<WasmModule>>,
    /// Controls whether loaded WASM modules are advertised as stub tools on
    /// the MCP surface, and under what name prefix.
    wasm_stub_config: wasm_stub::WasmStubConfig,
    /// OPA-gated fetch configuration. When Some, `fetch()` is injected into the JS runtime.
    fetch_config: Option<Arc<fetch::FetchConfig>>,
    websocket_config: Option<Arc<websocket::WebSocketConfig>>,
    io_hooks: hooks::io::IoHooks,
    net_tcp_config: Option<net_tcp::NetTcpConfig>,
    http2_config: Option<Arc<http2::Http2Config>>,
    /// Policy-gated filesystem configuration. When Some, `fs` is injected into the JS runtime.
    fs_config: Option<Arc<fs::FsConfig>>,
    /// Execution registry for async execution tracking and console output.
    execution_registry: Option<Arc<ExecutionRegistry>>,
    execution_process: execution_worker::ExecutionProcess,
    artifact_store_override: Option<ArtifactStore>,
    default_artifact_store: Arc<std::sync::OnceLock<Result<ArtifactStore, String>>>,
    host_console_bridge: Option<Arc<HostConsoleBridge>>,
    /// Module loader configuration controlling external module access and OPA auditing.
    module_loader_config: Arc<module_loader::ModuleLoaderConfig>,
    /// MCP client manager for programmatic tool calling from JS.
    mcp_client_manager: Option<Arc<mcp_client::McpClientManager>>,
    /// Hook chain for MCP tool calls (`mcp.callTool()`): pre hooks + policy,
    /// post hooks over the tool result.
    mcp_tools_hooks: Option<Arc<hooks::HookChain>>,
    /// Policy-gated subprocess configuration. When Some, subprocess execution is injected into the JS runtime.
    subprocess_config: Option<Arc<subprocess::SubprocessConfig>>,
    /// Optional override for the MCP server `instructions` field (the "system
    /// prompt" returned during `initialize`). When `None`, the built-in default
    /// is used.
    instructions_override: Option<Arc<str>>,
    /// Optional override for the `run_js` tool description advertised in
    /// `tools/list`. When `None`, the compiled-in description is used.
    run_js_description_override: Option<Arc<str>>,
    /// Externally reachable base URL of this server (`--public-url`), used to
    /// build absolute artifact upload URLs.
    public_url: Option<Arc<str>>,
    /// Controls whether `run_js` may read its code from a file on the server's
    /// own filesystem (the `file` parameter). `None` disables it entirely (the
    /// default); `Some` either allows all paths or gates them behind a policy.
    run_js_file_policy: Option<run_js_file::RunJsFilePolicy>,
    /// Content-addressed object store for fs snapshots. Shares the heap blob
    /// backend. When set, `run_js` may mount a snapshot via the `fs` parameter.
    fs_store: Option<Arc<fs_store::FsStore>>,
    /// Mutable label → manifest pointer store with reflog.
    label_store: Option<Arc<fs_labels::LabelStore>>,
    /// Hook chain gating fs snapshot reads, discovery, merges, and pointer
    /// moves. Gate-only: pre hooks may deny an operation but not mutate it.
    fs_snapshot_hooks: Option<Arc<hooks::HookChain>>,
    pub(crate) skills_hooks: Option<Arc<hooks::HookChain>>,
    /// Per-mitigation sandbox hardening. Default is all-off (unhardened); each
    /// mitigation is opt-in via the `--harden-*` CLI flags.
    hardening: console::HardeningConfig,
    /// Owned Tokio executor for FFI hosts (None when a Rust host provides one).
    tokio_runtime: Option<Arc<ffi::OwnedRuntime>>,
    /// Cluster membership handle, shut down with the engine.
    cluster_node: Option<Arc<ClusterNode>>,
    /// Running / ShuttingDown / Shutdown, shared across clones.
    lifecycle: Arc<AtomicU8>,
    shutdown_lock: Arc<tokio::sync::Mutex<()>>,
    /// Keeps an ephemeral data directory alive for the engine's lifetime.
    _ephemeral_data_dir: Option<Arc<tempfile::TempDir>>,
    /// Operator init script (`--init-script`): runs before an execution
    /// whenever the isolate lacks the `__mcpV8InitDone` marker. TypeScript is
    /// stripped at startup.
    init_script: Option<Arc<str>>,
    /// Operator pre-run script (`--pre-run-script`): runs before every
    /// execution, after the init script when both fire. TypeScript is
    /// stripped at startup.
    pre_run_script: Option<Arc<str>>,
}

/// Builder for `Engine::run_js()`. Only `code` is required; everything else
/// defaults to `None`.
pub struct RunJsRequest<'a> {
    engine: &'a Engine,
    code: String,
    /// Optional path to a file on the server's filesystem whose contents are
    /// executed instead of `code`. Policy-gated (see `run_js_file_policy`).
    file: Option<String>,
    heap: Option<String>,
    /// Optional fs snapshot handle (label name or 64-hex CA id). Independent of
    /// `heap` — the two are never coupled.
    fs: Option<String>,
    session: Option<String>,
    heap_memory_max_mb: Option<usize>,
    execution_timeout_secs: Option<u64>,
    tags: Option<HashMap<String, String>>,
    mcp_headers: Option<serde_json::Value>,
    host_tools: Option<Arc<host_tools::HostToolRun>>,
}

impl<'a> RunJsRequest<'a> {
    /// Read the code from a file on the server's filesystem instead of an
    /// inline `code` string. Subject to the engine's `run_js_file` policy.
    pub fn file(mut self, file: impl Into<String>) -> Self {
        self.file = Some(file.into());
        self
    }

    /// Set the file path from an `Option`, leaving it unset when `None`.
    pub fn maybe_file(mut self, file: Option<String>) -> Self {
        self.file = file;
        self
    }

    pub fn heap(mut self, heap: impl Into<String>) -> Self {
        self.heap = Some(heap.into());
        self
    }

    /// Mount an fs snapshot (label name or 64-hex CA id) for this execution.
    pub fn fs(mut self, fs: impl Into<String>) -> Self {
        self.fs = Some(fs.into());
        self
    }

    /// Set the fs handle from an `Option`, leaving it unset when `None`.
    pub fn maybe_fs(mut self, fs: Option<String>) -> Self {
        self.fs = fs;
        self
    }

    pub fn session(mut self, session: impl Into<String>) -> Self {
        self.session = Some(session.into());
        self
    }

    pub fn maybe_session(mut self, session: Option<String>) -> Self {
        self.session = session;
        self
    }

    pub fn heap_memory_max_mb(mut self, mb: usize) -> Self {
        self.heap_memory_max_mb = Some(mb);
        self
    }

    pub fn execution_timeout_secs(mut self, secs: u64) -> Self {
        self.execution_timeout_secs = Some(secs);
        self
    }

    pub fn tags(mut self, tags: HashMap<String, String>) -> Self {
        self.tags = Some(tags);
        self
    }

    pub fn mcp_headers(mut self, headers: serde_json::Value) -> Self {
        self.mcp_headers = Some(headers);
        self
    }

    pub fn maybe_mcp_headers(mut self, headers: Option<serde_json::Value>) -> Self {
        self.mcp_headers = headers;
        self
    }

    pub(crate) fn maybe_host_tools(mut self, tools: Option<Arc<host_tools::HostToolRun>>) -> Self {
        self.host_tools = tools;
        self
    }

    pub async fn execute(self) -> Result<ExecutionId, String> {
        self.engine
            .run_js_inner(
                self.code,
                self.file,
                self.heap,
                self.fs,
                self.session,
                self.heap_memory_max_mb,
                self.execution_timeout_secs,
                self.tags,
                self.mcp_headers,
                self.host_tools,
            )
            .await
    }
}

impl Engine {
    pub fn service_io(&self) -> &crate::service_io::ServiceIo {
        &self.service_io
    }


    /// Deployment ceilings for HTTP-function per-invocation limits.
    pub fn http_functions_limits(&self) -> (u64, u64) {
        ((self.heap_memory_max_bytes / (1024 * 1024)) as u64, self.execution_timeout_secs)
    }

    /// Shared consensus backend for dynamically registered HTTP functions.
    pub fn http_functions_cluster(&self) -> Option<Arc<ClusterNode>> {
        self.cluster_node.clone()
    }

    pub fn is_stateful(&self) -> bool {
        self.heap_storage.is_some()
    }

    /// Heap persistence (V8 heap snapshots) is configured. Alias of
    /// `is_stateful`, kept for readability now that heap and fs are independent.
    pub fn heap_enabled(&self) -> bool {
        self.heap_storage.is_some()
    }

    /// Filesystem persistence (content-addressed `/work` snapshots) is configured.
    pub fn fs_enabled(&self) -> bool {
        self.fs_store.is_some()
    }

    /// True when the engine carries any per-session state (heap and/or fs), and
    /// therefore needs the session-capable MCP surface and a session log.
    pub fn session_capable(&self) -> bool {
        self.heap_enabled() || self.fs_enabled()
    }

    /// Attach a session log to an existing engine. Required for per-session
    /// state resolution on either axis (heap or fs); the stateful constructor
    /// passes one inline, but a stateless (heap-off) engine with fs persistence
    /// needs one too.
    pub fn with_session_log(mut self, log: SessionLog) -> Self {
        self.session_log = Some(log);
        self
    }

    /// Attach a heap-tag store to an existing engine (heap persistence only).
    pub fn with_heap_tag_store(mut self, store: HeapTagStore) -> Self {
        self.heap_tag_store = Some(store);
        self
    }

    pub fn new_stateless(
        heap_memory_max_bytes: usize,
        execution_timeout_secs: u64,
        max_concurrent: usize,
    ) -> Self {
        Self {
            heap_storage: None,
            session_log: None,
            heap_tag_store: None,
            heap_memory_max_bytes,
            execution_timeout_secs,
            v8_semaphore: Arc::new(Semaphore::new(max_concurrent)),
            snapshot_mutex: Arc::new(tokio::sync::Mutex::new(())),
            native_fs_session_lock: Arc::new(tokio::sync::Mutex::new(())),
            wasm_default_max_bytes: DEFAULT_WASM_MAX_BYTES,
            wasm_modules: Arc::new(Vec::new()),
            wasm_stub_config: wasm_stub::WasmStubConfig::default(),
            fetch_config: None,
            websocket_config: None,
            http2_config: None,
            io_hooks: Default::default(),
            net_tcp_config: None,
            fs_config: None,
            execution_registry: None,
            execution_process: execution_worker::ExecutionProcess::Embedded,
            artifact_store_override: None,
            default_artifact_store: Arc::new(std::sync::OnceLock::new()),
            host_console_bridge: None,
            module_loader_config: Arc::new(module_loader::ModuleLoaderConfig {
                allow_external: false,
                hooks: None,
                virtual_modules: None,
                virtual_commonjs_modules: None,
                virtual_files: None,
            }),
            mcp_client_manager: None,
            mcp_tools_hooks: None,
            service_io: Default::default(),
            storage_owner: Default::default(),
            http_functions: Arc::new(std::sync::OnceLock::new()),
            subprocess_config: None,
            instructions_override: None,
            run_js_description_override: None,
            public_url: None,
            run_js_file_policy: None,
            fs_store: None,
            label_store: None,
            fs_snapshot_hooks: None,
            skills_hooks: None,
            hardening: console::HardeningConfig::default(),
            tokio_runtime: None,
            cluster_node: None,
            lifecycle: Arc::new(AtomicU8::new(RuntimeLifecycleState::Running as u8)),
            shutdown_lock: Arc::new(tokio::sync::Mutex::new(())),
            _ephemeral_data_dir: None,
            init_script: None,
            pre_run_script: None,
        }
    }

    pub fn new_stateful(
        heap_storage: AnyHeapStorage,
        session_log: Option<SessionLog>,
        heap_tag_store: Option<HeapTagStore>,
        heap_memory_max_bytes: usize,
        execution_timeout_secs: u64,
        max_concurrent: usize,
    ) -> Self {
        Self {
            heap_storage: Some(heap_storage),
            session_log,
            heap_tag_store,
            heap_memory_max_bytes,
            execution_timeout_secs,
            v8_semaphore: Arc::new(Semaphore::new(max_concurrent)),
            snapshot_mutex: Arc::new(tokio::sync::Mutex::new(())),
            native_fs_session_lock: Arc::new(tokio::sync::Mutex::new(())),
            wasm_default_max_bytes: DEFAULT_WASM_MAX_BYTES,
            wasm_modules: Arc::new(Vec::new()),
            wasm_stub_config: wasm_stub::WasmStubConfig::default(),
            fetch_config: None,
            websocket_config: None,
            http2_config: None,
            io_hooks: Default::default(),
            net_tcp_config: None,
            fs_config: None,
            execution_registry: None,
            execution_process: execution_worker::ExecutionProcess::Embedded,
            artifact_store_override: None,
            default_artifact_store: Arc::new(std::sync::OnceLock::new()),
            host_console_bridge: None,
            module_loader_config: Arc::new(module_loader::ModuleLoaderConfig {
                allow_external: false,
                hooks: None,
                virtual_modules: None,
                virtual_commonjs_modules: None,
                virtual_files: None,
            }),
            mcp_client_manager: None,
            mcp_tools_hooks: None,
            service_io: Default::default(),
            storage_owner: Default::default(),
            http_functions: Arc::new(std::sync::OnceLock::new()),
            subprocess_config: None,
            instructions_override: None,
            run_js_description_override: None,
            public_url: None,
            run_js_file_policy: None,
            fs_store: None,
            label_store: None,
            fs_snapshot_hooks: None,
            skills_hooks: None,
            hardening: console::HardeningConfig::default(),
            tokio_runtime: None,
            cluster_node: None,
            lifecycle: Arc::new(AtomicU8::new(RuntimeLifecycleState::Running as u8)),
            shutdown_lock: Arc::new(tokio::sync::Mutex::new(())),
            _ephemeral_data_dir: None,
            init_script: None,
            pre_run_script: None,
        }
    }

    /// Set the default max native memory for WASM modules without a per-module limit.
    pub fn with_wasm_default_max_bytes(mut self, bytes: usize) -> Self {
        self.wasm_default_max_bytes = bytes;
        self
    }

    /// Set the per-mitigation sandbox hardening configuration. Defaults to
    /// all-off; mitigations are opt-in via the `--harden-*` CLI flags.
    pub fn with_hardening(mut self, hardening: console::HardeningConfig) -> Self {
        self.hardening = hardening;
        self
    }

    /// Set WASM modules to inject as globals before every execution.
    pub fn with_wasm_modules(mut self, modules: Vec<WasmModule>) -> Self {
        self.wasm_modules = Arc::new(modules);
        self
    }

    /// Configure how loaded WASM modules are advertised as stub tools on the
    /// MCP surface.
    pub fn with_wasm_stub_config(mut self, config: wasm_stub::WasmStubConfig) -> Self {
        self.wasm_stub_config = config;
        self
    }

    /// Generate stub `Tool` definitions for every loaded WASM module. Used by
    /// the MCP server side to expose modules for discovery. Returns an empty
    /// vec when WASM stubbing is disabled or no modules are loaded.
    pub fn wasm_stub_tools(&self) -> Vec<rmcp::model::Tool> {
        wasm_stub::stub_tools(&self.wasm_modules, &self.wasm_stub_config)
    }

    /// If `name` is a stub for a loaded WASM module, build the instructional
    /// `CallToolResult` telling the caller to use the module via `run_js`.
    /// Returns `None` if stubs are disabled or `name` matches no module.
    pub fn wasm_stub_call_response(
        &self,
        name: &str,
        arguments: Option<&serde_json::Map<String, serde_json::Value>>,
    ) -> Option<rmcp::model::CallToolResult> {
        wasm_stub::stub_call_response(&self.wasm_modules, &self.wasm_stub_config, name, arguments)
    }

    /// Enable OPA-gated fetch() in the JS runtime.
    pub fn with_fetch_config(mut self, config: fetch::FetchConfig) -> Self {
        self.fetch_config = Some(Arc::new(config));
        self
    }

    /// Enable the policy-gated WebSocket client in the JS runtime.
    pub fn with_websocket_config(mut self, config: websocket::WebSocketConfig) -> Self {
        self.websocket_config = Some(Arc::new(config));
        self
    }

    pub(crate) fn clear_policy_config(&mut self) {
        self.io_hooks = Default::default();
        self.fetch_config = None;
        self.websocket_config = None;
        self.http2_config = None;
        self.fs_config = None;
        self.fs_snapshot_hooks = None;
        self.skills_hooks = None;
        self.run_js_file_policy = None;
        self.subprocess_config = None;
        self.mcp_tools_hooks = None;
    }

    pub fn with_io_hooks(mut self, hooks: hooks::io::IoHooks) -> Self {
        self.io_hooks = hooks;
        self
    }

    /// Enable loopback-only TCP for `node:net` servers/clients. Intended for
    /// Node-compatibility harnesses; every bind and connect is pinned to the
    /// loopback interface.
    pub fn with_net_tcp_config(mut self, config: net_tcp::NetTcpConfig) -> Self {
        self.net_tcp_config = Some(config);
        self
    }

    /// Enable the policy-gated HTTP/2 ops (node:http2 shim) in the JS runtime.
    pub fn with_http2_config(mut self, config: http2::Http2Config) -> Self {
        self.http2_config = Some(Arc::new(config));
        self
    }

    /// Enable policy-gated filesystem access in the JS runtime.
    pub fn with_fs_config(mut self, config: fs::FsConfig) -> Self {
        self.fs_config = Some(Arc::new(config));
        self
    }

    /// Set the execution registry for async execution tracking.
    pub fn with_execution_registry(mut self, registry: Arc<ExecutionRegistry>) -> Self {
        self.execution_registry = Some(registry);
        self.default_artifact_store = Arc::new(std::sync::OnceLock::new());
        self
    }

    /// Route guest V8 execution through a fresh child process. The server
    /// enables this at startup; the child deliberately leaves it disabled so
    /// exactly one process boundary is crossed per execution.
    pub fn with_execution_worker(
        mut self,
        worker: execution_worker::ExecutionWorkerConfig,
    ) -> Self {
        self.execution_process = execution_worker::ExecutionProcess::Supervisor(worker);
        self
    }

    pub(crate) fn with_worker_stdio(mut self) -> Self {
        self.execution_process = execution_worker::ExecutionProcess::Worker;
        self
    }

    pub(crate) fn is_execution_worker(&self) -> bool {
        matches!(self.execution_process, execution_worker::ExecutionProcess::Worker)
    }

    /// Seed one host-resolved label into a disposable worker's private label
    /// database. This preserves label-based policy inputs without sharing the
    /// host's mutable metadata store with the child.
    #[doc(hidden)]
    pub async fn seed_execution_worker_fs_label(
        &self,
        label: &str,
        ca_id: &str,
    ) -> Result<(), String> {
        if fs_labels::reserved(label) {
            return Err("Reserved skill label".into());
        }
        let id = parse_ca_hex(ca_id)
            .ok_or_else(|| "Execution worker fs label has an invalid CA id".to_string())?;
        self.label_store
            .as_ref()
            .ok_or_else(|| "Execution worker fs labels are not configured".to_string())?
            .create(label, id, None)
            .await
    }

    /// Route console pages through the owning simulated host, not V8 workers.
    pub fn with_host_console_bridge(mut self, bridge: Arc<HostConsoleBridge>) -> Self {
        self.host_console_bridge = Some(bridge);
        self
    }

    /// Configure module loader settings (external module access and OPA auditing).
    pub fn with_module_loader_config(mut self, config: module_loader::ModuleLoaderConfig) -> Self {
        self.module_loader_config = Arc::new(config);
        self
    }

    /// Enable MCP client tool calling from the JS runtime.
    pub fn with_mcp_client_manager(mut self, manager: mcp_client::McpClientManager) -> Self {
        self.mcp_client_manager = Some(Arc::new(manager));
        self
    }

    /// Get the MCP client manager (if any). Used by the MCP server side to
    /// expose upstream tools as stubs.
    pub fn mcp_client_manager(&self) -> Option<Arc<mcp_client::McpClientManager>> {
        self.mcp_client_manager.clone()
    }

    /// Set the hook chain (pre hooks + policy + post hooks) for MCP tool
    /// calls (`mcp.callTool()`).
    pub fn with_mcp_tools_hooks(mut self, hooks: Arc<hooks::HookChain>) -> Self {
        self.mcp_tools_hooks = Some(hooks);
        self
    }

    /// Set an OPA policy chain for MCP tool calls, wrapped as the sole pre hook.
    pub fn with_mcp_tools_policy_chain(self, chain: Arc<opa::PolicyChain>) -> Self {
        self.with_mcp_tools_hooks(Arc::new(hooks::HookChain::from_policy("mcp_tools", chain)))
    }

    /// Submit code for async execution. Returns an execution ID immediately.
    /// Enable policy-gated subprocess execution in the JS runtime.
    pub fn with_subprocess_config(mut self, config: subprocess::SubprocessConfig) -> Self {
        self.subprocess_config = Some(Arc::new(config));
        self
    }

    /// Override the MCP server `instructions` (the "system prompt" returned
    /// during `initialize`).
    pub fn with_instructions_override(mut self, text: String) -> Self {
        self.instructions_override = Some(Arc::from(text));
        self
    }

    /// Get the MCP server `instructions` override, if one was configured.
    pub fn instructions_override(&self) -> Option<Arc<str>> {
        self.instructions_override.clone()
    }

    /// Set the externally reachable base URL of this server.
    pub fn with_public_url(mut self, url: String) -> Self {
        self.public_url = Some(Arc::from(url.trim_end_matches('/')));
        self
    }

    /// The configured public base URL (no trailing slash), if any.
    pub fn public_url(&self) -> Option<Arc<str>> {
        self.public_url.clone()
    }

    /// Override the `run_js` tool description advertised in `tools/list`.
    pub fn with_run_js_description_override(mut self, text: String) -> Self {
        self.run_js_description_override = Some(Arc::from(text));
        self
    }

    /// Set the init script (`--init-script`): runs before an execution
    /// whenever the isolate lacks the `__mcpV8InitDone` marker. Expects
    /// JavaScript (TypeScript already stripped).
    pub fn with_init_script(mut self, js: String) -> Self {
        self.init_script = Some(Arc::from(js));
        self
    }

    /// Set the pre-run script (`--pre-run-script`): runs before every
    /// execution, right before the submitted code. Expects JavaScript
    /// (TypeScript already stripped).
    pub fn with_pre_run_script(mut self, js: String) -> Self {
        self.pre_run_script = Some(Arc::from(js));
        self
    }

    /// Get the `run_js` tool description override, if one was configured.
    pub fn run_js_description_override(&self) -> Option<Arc<str>> {
        self.run_js_description_override.clone()
    }

    /// Enable `run_js` file-path reads, either allowing all paths or gating
    /// them behind a policy. When this is never called, the `file` parameter
    /// is rejected.
    pub fn with_run_js_file_policy(mut self, policy: run_js_file::RunJsFilePolicy) -> Self {
        self.run_js_file_policy = Some(policy);
        self
    }

    /// Configure the content-addressed fs snapshot store (the object store) and
    /// the label/reflog pointer store. Both are required for the `fs` mount
    /// parameter and the `fs_*` tools to function.
    pub fn with_fs_snapshots(
        mut self,
        store: Arc<fs_store::FsStore>,
        labels: Arc<fs_labels::LabelStore>,
    ) -> Self {
        self.fs_store = Some(store);
        self.label_store = Some(labels);
        self
    }

    /// Gate fs snapshot reads, discovery, merges, and pointer moves behind a
    /// hook chain (pre hooks + policy; gate-only).
    pub fn with_fs_snapshot_hooks(mut self, hooks: Arc<hooks::HookChain>) -> Self {
        self.fs_snapshot_hooks = Some(hooks);
        self
    }

    /// Gate fs snapshot operations behind a bare policy chain, wrapped as the
    /// sole pre hook.
    pub fn with_fs_snapshot_policy(self, chain: Arc<opa::PolicyChain>) -> Self {
        self.with_fs_snapshot_hooks(Arc::new(hooks::HookChain::from_policy(
            "fs_snapshot",
            chain,
        )))
    }

    /// Evaluate the fs-snapshot hook chain for an operation, if one is set.
    /// A false decision is distinct from an evaluator failure so discovery
    /// operations can omit denied records without exposing their identifiers.
    async fn fs_snapshot_policy_allows(
        &self,
        input: &FsSnapshotPolicyInput<'_>,
    ) -> Result<bool, String> {
        // Every generic access path (MCP, REST, native and worker mounts)
        // shares this gate. Only the catalog may publish its private labels.
        if input.label.is_some_and(fs_labels::reserved) {
            return Ok(false);
        }
        self.snapshot_gate(input).await
    }

    pub(crate) async fn skill_snapshot_allowed(
        &self,
        context: FsSnapshotPolicyContext<'_>,
        label: Option<&str>,
        head: Option<&str>,
        proposed: Option<&str>,
    ) -> Result<bool, String> {
        let mut input = FsSnapshotPolicyInput::new("pull", label, head, context);
        if let Some(new) = proposed {
            input.op = "push";
            input.ca_id = Some(new);
            input.current_ca_id = head;
            input.expected_ca_id = head;
            input.force = Some(false);
        }
        self.snapshot_gate(&input).await
    }

    pub(crate) fn has_snapshot_policy(&self) -> bool {
        self.fs_snapshot_hooks
            .as_ref()
            .is_some_and(|chain| chain.has_pre_authorizer())
    }

    pub(crate) fn skill_fs_config(&self) -> Option<&fs::FsConfig> {
        self.fs_config.as_deref()
    }

    async fn snapshot_gate(&self, input: &FsSnapshotPolicyInput<'_>) -> Result<bool, String> {
        let Some(chain) = &self.fs_snapshot_hooks else {
            return Ok(false);
        };
        let input = serde_json::to_value(input)
            .map_err(|error| format!("fs_snapshot policy input error: {error}"))?;
        if chain.has_stack() {
            return chain
                .run_stack_gate(input, |_| Ok(()))
                .await
                .map(|_| true)
                .map_err(|error| format!("fs_snapshot: {error}"));
        }
        match chain
            .run_pre(input)
            .await
            .map_err(|error| format!("fs_snapshot hook chain error: {error}"))?
        {
            hooks::PreOutcome::Allow(_) => Ok(true),
            hooks::PreOutcome::Deny(_) => Ok(false),
        }
    }

    async fn check_fs_snapshot_policy(
        &self,
        input: &FsSnapshotPolicyInput<'_>,
    ) -> Result<(), String> {
        if self.fs_snapshot_policy_allows(input).await? {
            Ok(())
        } else {
            Err(format!("fs_snapshot {} denied by policy", input.op))
        }
    }

    /// The fs object store, if configured.
    pub fn fs_store(&self) -> Option<&Arc<fs_store::FsStore>> {
        self.fs_store.as_ref()
    }

    /// The fs label/reflog store, if configured.
    pub fn label_store(&self) -> Option<&Arc<fs_labels::LabelStore>> {
        self.label_store.as_ref()
    }

    /// Resolve a `run_js` `fs` handle to an attached overlay mount. The handle
    /// is a label name (mounted at its current head) or a 64-hex CA id (mounted
    /// detached/pinned). When snapshot storage is configured, a missing or
    /// empty handle receives a fresh empty overlay; `None` is reserved for
    /// ordinary host-filesystem mode without a snapshot store.
    async fn build_fs_mount(
        &self,
        fs: &Option<String>,
        context: FsSnapshotPolicyContext<'_>,
    ) -> Result<Option<fs::FsMountHandle>, String> {
        let Some(handle) = fs.as_ref().filter(|s| !s.is_empty()) else {
            return Ok(self.fs_store.as_ref().map(|store| {
                fs::FsMountHandle::new(fs_mount::SessionMount::empty((**store).clone()))
            }));
        };
        let store = self
            .fs_store
            .as_ref()
            .ok_or_else(|| "fs snapshots are not configured on this server".to_string())?;

        // A 64-char hex string is treated as a detached CA id; anything else is
        // a label resolved to its current head.
        let mount = if let Some(id) = parse_ca_hex(handle) {
            self.check_fs_snapshot_policy(&FsSnapshotPolicyInput::new(
                "pull",
                None,
                Some(handle),
                context,
            ))
            .await?;
            let hash = blake3::Hash::from_bytes(id);
            fs_mount::SessionMount::pull((**store).clone(), hash)
                .await
                .map_err(|e| format!("fs mount: pull {handle}: {e}"))?
        } else {
            let labels = self
                .label_store
                .as_ref()
                .ok_or_else(|| "fs labels are not configured on this server".to_string())?;
            match labels.resolve(handle).await? {
                Some(id) => {
                    let ca_id = ca_to_hex(&id);
                    self.check_fs_snapshot_policy(&FsSnapshotPolicyInput::new(
                        "pull",
                        Some(handle),
                        Some(&ca_id),
                        context,
                    ))
                    .await?;
                    let hash = blake3::Hash::from_bytes(id);
                    fs_mount::SessionMount::pull((**store).clone(), hash)
                        .await
                        .map_err(|e| format!("fs mount: pull label {handle}: {e}"))?
                }
                // Unknown label → start from an empty overlay so the first push
                // can create it.
                None => {
                    self.check_fs_snapshot_policy(&FsSnapshotPolicyInput::new(
                        "pull",
                        Some(handle),
                        None,
                        context,
                    ))
                    .await?;
                    fs_mount::SessionMount::empty((**store).clone())
                }
            }
        };

        // Pre-stage the mounted tree's blobs into the node-local cache now, on
        // this (main) runtime. The isolate runs on its own current-thread
        // runtime and its fs ops cannot await the blob backend's remote I/O, so
        // a lazy in-op fetch from S3 would deadlock; warming here makes those
        // reads pure local-cache hits.
        mount
            .warm()
            .await
            .map_err(|e| format!("fs mount: warm {handle}: {e}"))?;

        Ok(Some(fs::FsMountHandle::new(mount)))
    }

    /// Resolve a `run_js` `file` parameter to source code, applying the
    /// configured policy. Errors if file-path execution is disabled or denied.
    async fn resolve_run_js_file(
        &self,
        path: &str,
        mcp_headers: Option<&serde_json::Value>,
    ) -> Result<String, String> {
        match &self.run_js_file_policy {
            None => Err("run_js file-path execution is disabled. Please \
                 configure a `run_js_file` policy in \
                 --policies-json."
                .to_string()),
            Some(policy) => policy.read(path, mcp_headers).await,
        }
    }

    /// Create a builder for submitting JavaScript code for execution.
    pub fn run_js(&self, code: impl Into<String>) -> RunJsRequest<'_> {
        RunJsRequest {
            engine: self,
            code: code.into(),
            file: None,
            heap: None,
            fs: None,
            session: None,
            heap_memory_max_mb: None,
            execution_timeout_secs: None,
            tags: None,
            mcp_headers: None,
            host_tools: None,
        }
    }

    /// Internal: actually submit the run_js request.
    #[allow(clippy::too_many_arguments)]
    async fn run_js_inner(
        &self,
        code: String,
        file: Option<String>,
        heap: Option<String>,
        fs: Option<String>,
        session: Option<String>,
        heap_memory_max_mb: Option<usize>,
        execution_timeout_secs: Option<u64>,
        tags: Option<HashMap<String, String>>,
        mcp_headers: Option<serde_json::Value>,
        host_tools: Option<Arc<host_tools::HostToolRun>>,
    ) -> Result<ExecutionId, String> {
        if let Some(key) = heap.as_deref().filter(|key| !key.is_empty()) {
            // Validate caller input before resolving source files or touching storage.
            parse_heap_snapshot_key(key)?;
        }
        let (heap_memory_max_bytes, execution_timeout_secs) = normalize_execution_limits(
            self.heap_memory_max_bytes,
            self.execution_timeout_secs,
            heap_memory_max_mb,
            execution_timeout_secs,
        )?;
        let registry = self
            .execution_registry
            .as_ref()
            .ok_or_else(|| "Execution registry not configured".to_string())?;

        // Resolve a file-path source (policy-gated) when provided; otherwise
        // use the inline code. Supplying both is an error to avoid ambiguity.
        let code = match file {
            Some(path) => {
                if !code.trim().is_empty() {
                    return Err("run_js: provide either `code` or `file`, not both".to_string());
                }
                self.resolve_run_js_file(&path, mcp_headers.as_ref())
                    .await?
            }
            None => code,
        };

        // Strip TypeScript types before V8 execution (no-op for plain JS)
        let code = strip_typescript_types(&code)?;

        // Resolve which heap snapshot to restore. An explicit `heap` always
        // wins. Otherwise, when a `session` is given, fall back to that
        // session's most-recent output heap so `session` acts as a stable,
        // unchanging label for accumulated state (callers can persist just the
        // session name and never have to track the content-addressed heap key).
        let heap = match &heap {
            Some(h) if !h.is_empty() => heap,
            _ => match (session.as_ref(), self.session_log.as_ref()) {
                (Some(session_name), Some(log)) => match self
                    .io_hooks
                    .runtime(
                        serde_json::json!({"operation":"readSession","session":session_name}),
                        log.get_latest(session_name),
                    )
                    .await
                {
                    Ok(Some(entry)) => Some(entry.output_heap),
                    Ok(None) => None,
                    Err(e) => {
                        tracing::warn!(
                            "Failed to resolve latest heap for session '{}': {}",
                            session_name,
                            e
                        );
                        None
                    }
                },
                _ => None,
            },
        };

        // Resolve which fs snapshot to mount, mirroring the heap logic above so
        // the content-addressed filesystem persists per `session` exactly like
        // the heap. An explicit `fs` (label or CA id) always wins. Otherwise,
        // when fs snapshots are configured and a `session` is given, mount that
        // session's most-recent output fs; on the first run there is none yet,
        // so fall back to the session name as the handle — `build_fs_mount`
        // treats an unknown label as an empty overlay, which is exactly the
        // desired starting state. The post-run output fs is recorded in the
        // session log, so the next run picks it up with no label management.
        let fs = match &fs {
            Some(f) if !f.is_empty() => fs,
            _ if self.fs_store.is_some() => match (session.as_ref(), self.session_log.as_ref()) {
                (Some(session_name), Some(log)) => match self
                    .io_hooks
                    .runtime(
                        serde_json::json!({"operation":"readSession","session":session_name}),
                        log.get_latest(session_name),
                    )
                    .await
                {
                    Ok(Some(entry)) if entry.output_fs.is_some() => entry.output_fs,
                    Ok(_) => Some(session_name.clone()),
                    Err(e) => {
                        tracing::warn!(
                            "Failed to resolve latest fs for session '{}': {}",
                            session_name,
                            e
                        );
                        Some(session_name.clone())
                    }
                },
                _ => None,
            },
            _ => None,
        };

        // For stateful mode, unwrap snapshot before spawning background task.
        let raw_snapshot = if matches!(self.execution_process, execution_worker::ExecutionProcess::Supervisor(_)) {
            // The disposable worker opens the same content-addressed backend
            // and restores this execution's explicit heap handle itself.
            None
        } else if let Some(storage) = &self.heap_storage {
            match &heap {
                Some(h) if !h.is_empty() => {
                    // Reject non-canonical external identifiers before any
                    // backend operation. In particular, absolute and parent
                    // paths never reach a filesystem-backed store.
                    parse_heap_snapshot_key(h)?;
                    let max_bytes = snapshot_read_limit(heap_memory_max_bytes)?;
                    let data = self
                        .io_hooks
                        .runtime(
                            serde_json::json!({"operation":"loadHeap","heap":h}),
                            storage.get_bounded(h, max_bytes),
                        )
                        .await
                        .map_err(|error| format!("Failed to restore heap snapshot: {error}"))?;
                    Some(unwrap_snapshot_for_id(&data, h)?)
                }
                _ => None,
            }
        } else {
            None
        };

        let id = if self.service_io.is_configured() {
            self.service_io.check("runtime.entropy", serde_json::json!({"purpose":"executionId"}))?;
            uuid::Uuid::new_v4().to_string()
        } else {
            // Local, process-scoped handles are not credentials. There is no
            // network listener or shared persistent namespace in this mode.
            static LOCAL_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
            uuid::Uuid::from_u128(LOCAL_ID.fetch_add(1, Ordering::Relaxed) as u128).to_string()
        };
        let console_tree = registry.register(&id)?;
        let host_console_writer = self
            .host_console_bridge
            .as_ref()
            .map(|bridge| bridge.for_execution(id.clone()));

        let engine = self.clone();
        let id_bg = id.clone();
        let hcw_bg = host_console_writer.clone();
        let activity = Arc::new(ExecutionActivity {
            registry: self.execution_registry.as_ref().expect("registered execution").clone(),
            id: id.clone(),
        });

        tokio::spawn(async move {
            engine
                .execute_in_background(
                    id_bg,
                    activity,
                    code,
                    heap,
                    fs,
                    session,
                    heap_memory_max_bytes,
                    execution_timeout_secs,
                    tags,
                    raw_snapshot,
                    console_tree,
                    hcw_bg,
                    mcp_headers,
                    host_tools,
                )
                .await;
        });

        Ok(id)
    }

    pub(crate) fn scheduled_execution_stopped(&self, id: &str) -> bool {
        self.execution_registry.as_ref().is_some_and(|registry| registry.is_stopped(id))
    }

    // ── fs snapshot label operations ─────────────────────────────────────
    // Thin orchestration over the LabelStore; the MCP tools, HTTP API, and CLI
    // all route through these so behavior stays identical across surfaces.

    fn labels_or_err(&self) -> Result<&Arc<fs_labels::LabelStore>, String> {
        self.label_store
            .as_ref()
            .ok_or_else(|| "fs labels are not configured on this server".to_string())
    }

    fn fs_store_or_err(&self) -> Result<&Arc<fs_store::FsStore>, String> {
        self.fs_store
            .as_ref()
            .ok_or_else(|| "fs snapshots are not configured on this server".to_string())
    }

    /// Flush a session's overlay mount into a new pure manifest and return its
    /// CA id (hex). This is the durable fs artifact recorded on completion; it
    /// does NOT advance any label (pushing a label is the explicit `fs_push`
    /// verb).
    ///
    /// `Ok(None)` means no mount was attached; `Ok(Some(ca))` is a flushed
    /// snapshot. A flush failure on an attached mount is returned as `Err` so
    /// the caller can fail the execution rather than silently reporting it
    /// complete with the filesystem changes lost.
    async fn push_mount(&self, fm: &Option<fs::FsMountHandle>) -> Result<Option<String>, String> {
        let Some(fm) = fm.as_ref() else {
            return Ok(None);
        };
        self.io_hooks
            .runtime(serde_json::json!({"operation":"pushMount"}), async {
                match fm.0.lock().await.push().await {
                    Ok(h) => Ok(Some(ca_to_hex(h.as_bytes()))),
                    Err(e) => Err(format!("fs snapshot flush failed: {e}")),
                }
            })
            .await
    }

    /// Background execution task — runs V8 on the blocking pool with timeout.
    #[allow(clippy::too_many_arguments)]
    async fn execute_in_background(
        &self,
        id: ExecutionId,
        activity: Arc<ExecutionActivity>,
        code: String,
        heap: Option<String>,
        fs: Option<String>,
        session: Option<String>,
        heap_memory_max_bytes: usize,
        execution_timeout_secs: u64,
        tags: Option<HashMap<String, String>>,
        raw_snapshot: Option<Vec<u8>>,
        console_tree: mcp_metadata_store::RuntimeTree,
        host_console_writer: Option<HostConsoleWriter>,
        mcp_headers: Option<serde_json::Value>,
        host_tools: Option<Arc<host_tools::HostToolRun>>,
    ) {
        let registry = match &self.execution_registry {
            Some(r) => r.clone(),
            None => return,
        };

        let max_bytes = heap_memory_max_bytes;
        let timeout = execution_timeout_secs;
        let timeout_dur = Duration::from_secs(timeout);

        // Bound concurrent V8 executions to avoid OS thread exhaustion.
        let permit = match self.v8_semaphore.acquire().await {
            Ok(p) => p,
            Err(_) => {
                registry.fail(&id, "V8 semaphore closed".to_string());
                return;
            }
        };

        if let execution_worker::ExecutionProcess::Supervisor(worker) = &self.execution_process {
            if host_tools.is_some() || host_console_writer.is_some() {
                registry.fail(
                    &id,
                    "Host-local execution bridges are unavailable in a process-isolated server worker"
                        .to_string(),
                );
                drop(permit);
                return;
            }

            let fs_policy_context =
                FsSnapshotPolicyContext::new(session.as_deref(), mcp_headers.as_ref());

            // Labels are mutable host metadata and worker metadata is
            // intentionally private. Carry an existing label's immutable CA id
            // so the child can seed its private label store while retaining the
            // original label in policy inputs. An unknown label keeps its
            // existing empty-overlay semantics.
            let (worker_fs, worker_fs_label) = match fs.as_deref() {
                Some(handle) if parse_ca_hex(handle).is_some() => {
                    if let Err(error) = self
                        .check_fs_snapshot_policy(&FsSnapshotPolicyInput::new(
                            "pull",
                            None,
                            Some(handle),
                            fs_policy_context,
                        ))
                        .await
                    {
                        registry.fail(&id, error);
                        drop(permit);
                        return;
                    }
                    (fs.clone(), None)
                }
                Some(handle) => {
                    match &self.label_store {
                        Some(labels) => match labels.resolve(handle).await {
                            Ok(Some(resolved)) => {
                                let ca_id = ca_to_hex(&resolved);
                                if let Err(error) = self
                                    .check_fs_snapshot_policy(&FsSnapshotPolicyInput::new(
                                        "pull",
                                        Some(handle),
                                        Some(&ca_id),
                                        fs_policy_context,
                                    ))
                                    .await
                                {
                                    registry.fail(&id, error);
                                    drop(permit);
                                    return;
                                }
                                (fs.clone(), Some((handle.to_string(), ca_id)))
                            }
                            Ok(None) => {
                                if let Err(error) = self
                                    .check_fs_snapshot_policy(&FsSnapshotPolicyInput::new(
                                        "pull",
                                        Some(handle),
                                        None,
                                        fs_policy_context,
                                    ))
                                    .await
                                {
                                    registry.fail(&id, error);
                                    drop(permit);
                                    return;
                                }
                                (fs.clone(), None)
                            }
                            Err(error) => {
                                registry.fail(&id, error);
                                drop(permit);
                                return;
                            }
                        },
                        None => {
                            if let Err(error) = self
                                .check_fs_snapshot_policy(&FsSnapshotPolicyInput::new(
                                    "pull",
                                    Some(handle),
                                    None,
                                    fs_policy_context,
                                ))
                                .await
                            {
                                registry.fail(&id, error);
                                drop(permit);
                                return;
                            }
                            (fs.clone(), None)
                        }
                    }
                }
                None => (None, None),
            };
            let artifact_store = self.artifact_store();
            // Preserve stateful execution ordering even though workers have
            // independent V8 globals; callers have historically observed one
            // snapshot-creator execution at a time.
            let _snapshot_guard = if self.heap_storage.is_some() {
                Some(self.snapshot_mutex.lock().await)
            } else {
                None
            };
            let worker_deadline = timeout_dur.saturating_add(Duration::from_secs(30));
            let worker_result = tokio::time::timeout(
                worker_deadline,
                worker.execute(
                    &registry,
                    &id,
                    artifact_store.as_ref().map_err(String::as_str),
                    code.clone(),
                    heap.clone(),
                    worker_fs,
                    worker_fs_label,
                    session.clone(),
                    max_bytes / (1024 * 1024),
                    timeout,
                    mcp_headers,
                ),
            )
            .await;

            match worker_result {
                Err(_) => registry.timed_out(&id),
                Ok(Err(error)) => registry.fail(&id, error),
                Ok(Ok(execution_worker::WorkerRun::Cancelled)) => {
                    // The registry already carries the caller's cancellation.
                }
                Ok(Ok(execution_worker::WorkerRun::Finished(outcome))) => {
                    registry.set_fs(&id, outcome.fs.clone());
                    match outcome.status.as_str() {
                        "completed" => {
                            if let (Some(session_name), Some(log)) =
                                (&session, &self.session_log)
                            {
                                let entry = SessionLogEntry {
                                    input_heap: heap.clone(),
                                    output_heap: outcome.heap.clone().unwrap_or_default(),
                                    output_fs: outcome.fs.clone(),
                                    code,
                                    timestamp: chrono::Utc::now().to_rfc3339(),
                                };
                                if let Err(error) = self.io_hooks.runtime(serde_json::json!({"operation":"appendSession","session":session_name}), log.append(session_name, entry)).await {
                                    tracing::warn!("Failed to log session entry: {}", error);
                                }
                            }
                            if let (Some(tags), Some(output_heap), Some(tag_store)) =
                                (tags, outcome.heap.as_ref(), &self.heap_tag_store)
                            {
                                if let Err(error) = self.io_hooks.runtime(serde_json::json!({"operation":"setTags","heap":output_heap}), tag_store.set_tags(output_heap, tags)).await {
                                    tracing::warn!("Failed to store heap tags: {}", error);
                                }
                            }
                            registry.complete(
                                &id,
                                outcome.result.unwrap_or_default(),
                                outcome.heap,
                            );
                        }
                        "timed_out" => registry.timed_out(&id),
                        "cancelled" => {
                            let _ = registry.cancel(&id);
                        }
                        _ => registry.fail(
                            &id,
                            outcome
                                .error
                                .unwrap_or_else(|| "Execution worker failed".to_string()),
                        ),
                    }
                }
            }
            drop(permit);
            return;
        }

        // Resolve and attach the fs overlay mount (independent of the heap).
        let fs_mount = match self
            .build_fs_mount(
                &fs,
                FsSnapshotPolicyContext::new(session.as_deref(), mcp_headers.as_ref()),
            )
            .await
        {
            Ok(m) => m,
            Err(e) => {
                registry.fail(&id, e);
                drop(permit);
                return;
            }
        };

        let isolate_handle: Arc<Mutex<Option<v8::IsolateHandle>>> = Arc::new(Mutex::new(None));

        // Attach the shared keyed artifact store so `artifact(key, mime, bytes)`
        // is available to the script; whatever it emits is filed on the
        // execution record after the run (regardless of final status).
        // The blocking worker must not touch the host's artifact tree. Host-owned
        // execution leaves the artifact API uninstalled until it has an owner bridge.
        let artifact_state = if host_console_writer.is_some() {
            None
        } else {
            match self.artifact_store() {
                Ok(store) => Some(ArtifactState::new(store, Some(id.clone()))),
                Err(e) => {
                    tracing::warn!("artifact store unavailable for execution {}: {}", id, e);
                    None
                }
            }
        };

        match &self.heap_storage {
            None => {
                // Stateless mode
                let ih = isolate_handle.clone();
                let wasm = self.wasm_modules.clone();
                let wasm_default = self.wasm_default_max_bytes;
                let hardening = self.hardening;
                let fc = self.fetch_config.clone();
                let wsc = self.websocket_config.clone();
                let h2c = self.http2_config.clone();
                let io_hooks = self.io_hooks.clone();
                let ntc = self.net_tcp_config.clone();
                let fsc = self.fs_config.clone();
                let mh = mcp_headers.clone();
                let sc = self.subprocess_config.clone();
                let ct = console_tree;
                let hcw = host_console_writer;
                let mlc = self.module_loader_config.clone();
                let mc = host_tools
                    .clone()
                    .map(mcp_client::McpToolProvider::Host)
                    .or_else(|| {
                        self.mcp_client_manager
                            .as_deref()
                            .cloned()
                            .map(mcp_client::McpToolProvider::Upstream)
                    })
                    .and_then(|provider| {
                        mcp_client::McpConfig::for_provider(
                            provider,
                            self.mcp_tools_hooks.clone(),
                        )
                    });
                let fm = fs_mount.clone();
                let ast = artifact_state.clone();
                let init = self.init_script.clone();
                let pre_run = self.pre_run_script.clone();
                // Cloned for the post-run session-log entry, since `code` is
                // moved into the spawn_blocking closure below.
                let code_for_log = code.clone();
                let blocking_activity = activity.clone();
                let timeout_host_tools = host_tools.clone();
                let mut join_handle = tokio::task::spawn_blocking(move || {
                    let _activity = blocking_activity;
                    execute_stateless(
                        &code,
                        ExecutionConfig::new(max_bytes)
                            .isolate_handle(ih)
                            .maybe_fs_mount(fm)
                            .wasm_modules(&wasm)
                            .wasm_default_max_bytes(wasm_default)
                            .hardening(hardening)
                            .maybe_fetch_config(fc.as_deref())
                            .maybe_websocket_config(wsc.as_deref())
                            .maybe_http2_config(h2c.as_deref())
                            .io_hooks(io_hooks)
                            .maybe_net_tcp_config(ntc.clone())
                            .maybe_fs_config(fsc.as_deref())
                            .mcp_headers(mh)
                            .maybe_subprocess_config(sc.as_deref())
                            .console_tree(ct)
                            .maybe_host_console_writer(hcw)
                            .module_loader_config(&mlc)
                            .maybe_mcp_config(mc.as_ref())
                            .maybe_artifact_state(ast)
                            .maybe_init_script(init.as_deref())
                            .maybe_pre_run_script(pre_run.as_deref()),
                    )
                });

                // Publish isolate handle for cancellation once it's available.
                let ih_clone = isolate_handle.clone();
                let reg_clone = registry.clone();
                let id_clone = id.clone();
                tokio::spawn(async move {
                    // Bounded even if the async driver unwinds before publishing.
                    for _ in 0..timeout.saturating_add(1).min(300) * 200 {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                        if reg_clone.is_stopped(&id_clone) { break; }
                        if let Some(h) = ih_clone.lock().unwrap().as_ref() {
                            reg_clone.set_isolate_handle(&id_clone, h.clone());
                            break;
                        }
                    }
                });

                let result = tokio::select! {
                    biased;
                    res = &mut join_handle => {
                        match res {
                            Ok((Ok(output), _oom)) => Ok(JsResult { output, heap: None }),
                            Ok((Err(e), _oom)) => Err(e),
                            Err(e) => Err(format!("Task join error: {}", e)),
                        }
                    }
                    _ = tokio::time::sleep(timeout_dur) => {
                        // An isolate can be idle while awaiting the host. Wake
                        // its pending op before waiting for the blocking task.
                        if let Some(tools) = timeout_host_tools {
                            tools.stop_calls();
                        }
                        if let Some(h) = isolate_handle.lock().unwrap().as_ref() {
                            h.terminate_execution();
                        }
                        let _ = join_handle.await;
                        Err("Execution timed out: script exceeded the time limit.".to_string())
                    }
                };

                // File whatever artifacts the script emitted before marking a
                // terminal status, so a client that stops polling on the first
                // terminal status cannot miss them.
                if let Some(ast) = &artifact_state {
                    registry.set_artifacts(&id, ast.emitted.lock().unwrap().clone());
                }

                match result {
                    Ok(js_result) => {
                        // Flush and publish the fs snapshot id *before* marking
                        // the run complete, so a client that stops polling on the
                        // first terminal status cannot miss it. A flush failure
                        // fails the run rather than reporting lost fs changes.
                        match self.push_mount(&fs_mount).await {
                            Ok(output_fs) => {
                                registry.set_fs(&id, output_fs.clone());
                                // Record the resulting fs snapshot per session so a
                                // later run in the same session resumes it. This is
                                // what gives fs-only (heap-off) engines per-session
                                // filesystem persistence; no heap fields are set.
                                if let (Some(session_name), Some(log)) =
                                    (&session, &self.session_log)
                                {
                                    let entry = SessionLogEntry {
                                        input_heap: None,
                                        output_heap: String::new(),
                                        output_fs: output_fs.clone(),
                                        code: code_for_log,
                                        timestamp: chrono::Utc::now().to_rfc3339(),
                                    };
                                    if let Err(e) = self.io_hooks.runtime(serde_json::json!({"operation":"appendSession","session":session_name}), log.append(session_name, entry)).await {
                                        tracing::warn!("Failed to log session entry: {}", e);
                                    }
                                }
                                registry.complete(&id, js_result.output, None);
                            }
                            Err(e) => registry.fail(&id, e),
                        }
                    }
                    Err(e) if e.contains("timed out") => registry.timed_out(&id),
                    Err(e) => registry.fail(&id, e),
                }
            }
            Some(storage) => {
                // Stateful mode
                let code_for_log = code.clone();
                let ih = isolate_handle.clone();
                let wasm = self.wasm_modules.clone();
                let wasm_default = self.wasm_default_max_bytes;
                let hardening = self.hardening;
                let fc = self.fetch_config.clone();
                let wsc = self.websocket_config.clone();
                let h2c = self.http2_config.clone();
                let io_hooks = self.io_hooks.clone();
                let ntc = self.net_tcp_config.clone();
                let fsc = self.fs_config.clone();
                let mh = mcp_headers.clone();
                let sc = self.subprocess_config.clone();
                let ct = console_tree;
                let mlc = self.module_loader_config.clone();
                let mc = self
                    .mcp_client_manager
                    .as_ref()
                    .and_then(|m| {
                        mcp_client::McpConfig::for_provider(
                            mcp_client::McpToolProvider::Upstream((**m).clone()),
                            self.mcp_tools_hooks.clone(),
                        )
                    });

                let snap_mutex = self.snapshot_mutex.clone();
                let fm = fs_mount.clone();
                let ast = artifact_state.clone();
                let blocking_activity = activity.clone();
                let init = self.init_script.clone();
                let pre_run = self.pre_run_script.clone();
                let mut join_handle = tokio::task::spawn_blocking(move || {
                    let _activity = blocking_activity;
                    let _guard = snap_mutex.blocking_lock();
                    execute_stateful(
                        &code,
                        raw_snapshot,
                        ExecutionConfig::new(max_bytes)
                            .isolate_handle(ih)
                            .maybe_fs_mount(fm)
                            .wasm_modules(&wasm)
                            .wasm_default_max_bytes(wasm_default)
                            .hardening(hardening)
                            .maybe_fetch_config(fc.as_deref())
                            .maybe_websocket_config(wsc.as_deref())
                            .maybe_http2_config(h2c.as_deref())
                            .io_hooks(io_hooks)
                            .maybe_net_tcp_config(ntc.clone())
                            .maybe_fs_config(fsc.as_deref())
                            .mcp_headers(mh)
                            .maybe_subprocess_config(sc.as_deref())
                            .console_tree(ct)
                            .maybe_host_console_writer(host_console_writer)
                            .module_loader_config(&mlc)
                            .maybe_mcp_config(mc.as_ref())
                            .maybe_artifact_state(ast)
                            .maybe_init_script(init.as_deref())
                            .maybe_pre_run_script(pre_run.as_deref()),
                    )
                });

                // Publish isolate handle for cancellation.
                let ih_clone = isolate_handle.clone();
                let reg_clone = registry.clone();
                let id_clone = id.clone();
                tokio::spawn(async move {
                    for _ in 0..timeout.saturating_add(1).min(300) * 200 {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                        if reg_clone.is_stopped(&id_clone) { break; }
                        if let Some(h) = ih_clone.lock().unwrap().as_ref() {
                            reg_clone.set_isolate_handle(&id_clone, h.clone());
                            break;
                        }
                    }
                });

                let v8_result = tokio::select! {
                    biased;
                    res = &mut join_handle => {
                        match res {
                            Ok((result, _oom)) => result,
                            Err(e) => Err(format!("Task join error: {}", e)),
                        }
                    }
                    _ = tokio::time::sleep(timeout_dur) => {
                        if let Some(h) = isolate_handle.lock().unwrap().as_ref() {
                            h.terminate_execution();
                        }
                        let _ = join_handle.await;
                        Err("Execution timed out: script exceeded the time limit.".to_string())
                    }
                };

                // File whatever artifacts the script emitted before marking a
                // terminal status, so a client that stops polling on the first
                // terminal status cannot miss them.
                if let Some(ast) = &artifact_state {
                    registry.set_artifacts(&id, ast.emitted.lock().unwrap().clone());
                }

                match v8_result {
                    Ok((output, startup_data, content_hash)) => {
                        if let Err(e) = self.io_hooks.runtime(
                            serde_json::json!({"operation":"saveHeap","heap":content_hash,"length":startup_data.len()}),
                            storage.put_immutable(&content_hash, &startup_data))
                            .await
                        {
                            registry.fail(&id, format!("Error saving heap: {}", e));
                            return;
                        }

                        // Record the resulting fs snapshot CA id independently of
                        // the heap. Does not advance any label. A flush failure
                        // on an attached mount fails the run rather than reporting
                        // it complete with the filesystem changes lost.
                        let output_fs = match self.push_mount(&fs_mount).await {
                            Ok(v) => v,
                            Err(e) => {
                                registry.fail(&id, e);
                                return;
                            }
                        };
                        registry.set_fs(&id, output_fs.clone());

                        if let (Some(session_name), Some(log)) = (&session, &self.session_log) {
                            let entry = SessionLogEntry {
                                input_heap: heap.clone(),
                                output_heap: content_hash.clone(),
                                output_fs: output_fs.clone(),
                                code: code_for_log,
                                timestamp: chrono::Utc::now().to_rfc3339(),
                            };
                            if let Err(e) = self.io_hooks.runtime(serde_json::json!({"operation":"appendSession","session":session_name}), log.append(session_name, entry)).await {
                                tracing::warn!("Failed to log session entry: {}", e);
                            }
                        }

                        if let (Some(t), Some(tag_store)) = (tags, &self.heap_tag_store) {
                            if let Err(e) = self
                                .io_hooks
                                .runtime(
                                    serde_json::json!({"operation":"setTags","heap":&content_hash}),
                                    tag_store.set_tags(&content_hash, t),
                                )
                                .await
                            {
                                tracing::warn!("Failed to store heap tags: {}", e);
                            }
                        }

                        registry.complete(&id, output, Some(content_hash));
                    }
                    Err(e) if e.contains("timed out") => registry.timed_out(&id),
                    Err(e) => registry.fail(&id, e),
                }
            }
        }

        drop(permit);
    }

    /// Stop background work owned by the engine (executions + MCP clients).
    async fn shutdown_background_tasks(&self) -> (u64, u64) {
        let cancelled_executions = self
            .execution_registry
            .as_ref()
            .map(|registry| registry.cancel_all())
            .unwrap_or(0);
        let closed_mcp_connections = match &self.mcp_client_manager {
            Some(manager) => manager.shutdown().await,
            None => 0,
        };
        (cancelled_executions, closed_mcp_connections)
    }

    pub(crate) fn artifact_store(&self) -> Result<ArtifactStore, String> {
        if let Some(store) = &self.artifact_store_override {
            return Ok(store.clone());
        }
        let registry = self
            .execution_registry
            .as_ref()
            .ok_or_else(|| "Execution registry not configured".to_string())?;
        self.default_artifact_store
            .get_or_init(|| {
                ArtifactStore::new(registry.artifacts_tree()?)
                    .with_lru(DEFAULT_ARTIFACT_MAX_TOTAL_BYTES, None)
            })
            .clone()
    }

    /// Fetch an artifact stored via the `artifact(key, mime, bytes)` global.
    pub fn get_artifact(&self, key: &str) -> Result<Artifact, String> {
        self.artifact_operation(serde_json::json!({"operation":"read","key":key}), || {
            self.artifact_store()?
                .get(key)?
                .ok_or_else(|| format!("artifact '{}' not found", key))
        })
    }

    /// Store (or overwrite) an artifact from outside a script — the upload
    /// path behind `get_artifact_upload_url` and `PUT /api/artifacts/{key}`.
    /// JS reads it back with `artifact.get(key)`.
    pub fn put_artifact(
        &self,
        key: &str,
        mime_type: &str,
        bytes: &[u8],
    ) -> Result<ArtifactMeta, String> {
        self.artifact_operation(serde_json::json!({"operation":"write","key":key,"mime":mime_type,"data_length":bytes.len()}), || {
            self.artifact_store()?.put(key, mime_type, bytes, None)
        })
    }

    fn upload_grants(&self) -> Result<UploadGrants, String> {
        let registry = self
            .execution_registry
            .as_ref()
            .ok_or_else(|| "Execution registry not configured".to_string())?;
        Ok(UploadGrants::new(registry.artifact_uploads_tree()?))
    }

    /// Issue a one-time upload grant for `key`; the returned token is
    /// claimed with [`Engine::reserve_artifact_upload`].
    pub fn issue_artifact_upload(
        &self,
        key: &str,
        mime_type: Option<&str>,
        ttl_secs: u64,
    ) -> Result<(String, UploadGrant), String> {
        self.service_io.check("runtime.entropy", serde_json::json!({"purpose":"uploadToken"}))?;
        self.upload_grants()?.issue(key, mime_type, ttl_secs)
    }

    /// Claim `token` for one in-flight upload. `None` when it is unknown,
    /// expired, already used, or another upload currently holds it — checked
    /// before an upload body is read, so an unauthenticated caller can't
    /// make the server buffer bytes it will discard. Dropping the
    /// reservation without completing it leaves the URL usable.
    pub fn reserve_artifact_upload(&self, token: &str) -> Option<UploadReservation> {
        self.upload_grants().ok()?.reserve(token)
    }

    /// List metadata for all stored artifacts.
    pub fn list_artifacts(&self) -> Result<Vec<ArtifactMeta>, String> {
        self.artifact_operation(serde_json::json!({"operation":"list"}), || {
            self.artifact_store()?.list()
        })
    }

    fn artifact_operation<T: serde::Serialize + serde::de::DeserializeOwned + Send + Sync>(
        &self,
        mut input: serde_json::Value,
        execute: impl FnOnce() -> Result<T, String>,
    ) -> Result<T, String> {
        input["origin"] = serde_json::json!("host");
        hooks::io::run_sync(self.io_hooks.artifacts.clone(), "artifacts", input, || {
            execute().map_err(deno_error::JsErrorBox::generic)
        })
        .map_err(|e| e.to_string())
    }
}

pub use ffi::*;

#[cfg(test)]
mod snapshot_content_id_tests {
    use super::*;

    #[tokio::test]
    async fn explicit_missing_or_empty_snapshot_does_not_start_a_fresh_execution() {
        let dir = tempfile::tempdir().unwrap();
        let heap = heap_storage::FileHeapStorage::new(dir.path().join("heaps"));
        let empty = "a".repeat(64);
        heap.put(&empty, b"").await.unwrap();
        let registry = Arc::new(
            ExecutionRegistry::new(dir.path().join("registry").to_str().unwrap()).unwrap(),
        );
        let engine = Engine::new_stateful(
            AnyHeapStorage::File(heap), None, None, 16 * 1024 * 1024, 10, 1,
        )
        .with_io_hooks(hooks::io::IoHooks {
            runtime: Some(Arc::new(hooks::HookChain::from_policy(
                "runtime",
                Arc::new(opa::PolicyChain::allow_all()),
            ))),
            ..Default::default()
        })
        .with_execution_registry(registry.clone());

        for (key, expected) in [
            (String::from("invalid"), "Invalid heap snapshot key"),
            ("b".repeat(64), "Failed to restore heap snapshot"),
            (empty, "Snapshot data too small"),
        ] {
            let error = engine.run_js("1").heap(key).execute().await.unwrap_err();
            assert!(error.contains(expected), "{error}");
        }
        assert!(registry.list().unwrap().is_empty());
    }

    #[test]
    fn snapshot_payload_must_match_requested_content_id() {
        let payload = vec![0x5a; MIN_SNAPSHOT_PAYLOAD + 1];
        let wrapped = wrap_snapshot(&payload);

        assert_eq!(
            unwrap_snapshot_for_id(&wrapped.data, &wrapped.content_hash).unwrap(),
            payload
        );

        let mut wrong_id = wrapped.content_hash.into_bytes();
        wrong_id[0] = if wrong_id[0] == b'0' { b'1' } else { b'0' };
        let error = unwrap_snapshot_for_id(
            &wrapped.data,
            std::str::from_utf8(&wrong_id).unwrap(),
        )
        .unwrap_err();
        assert!(error.contains("content ID mismatch"));
    }

    #[test]
    fn heap_keys_require_canonical_lowercase_sha256_text() {
        let canonical = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        assert!(parse_heap_snapshot_key(canonical).is_ok());
        for invalid in [
            "",
            "../snapshot",
            "/tmp/snapshot",
            "0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF",
            "g123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "00123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        ] {
            assert!(
                parse_heap_snapshot_key(invalid).is_err(),
                "non-canonical heap key must be rejected before storage: {invalid}"
            );
        }
    }

    #[test]
    fn snapshot_read_limit_includes_the_envelope_and_rejects_overflow() {
        assert_eq!(
            snapshot_read_limit(64 * 1024 * 1024).unwrap(),
            64 * 1024 * 1024 + SNAPSHOT_HEADER_LEN
        );
        assert!(snapshot_read_limit(usize::MAX).is_err());
    }
}

#[cfg(test)]
mod execution_limit_tests {
    use super::*;

    const HEAP_CEILING_BYTES: usize = 64 * BYTES_PER_MEGABYTE;
    const TIMEOUT_CEILING_SECS: u64 = 30;

    #[test]
    fn oversized_requests_are_bounded_by_operator_ceilings() {
        assert_eq!(
            normalize_execution_limits(8 * BYTES_PER_MEGABYTE, 30, Some(128), None),
            Ok((MIN_HEAP_MEMORY_MB * BYTES_PER_MEGABYTE, 30))
        );
        assert_eq!(
            normalize_execution_limits(
                HEAP_CEILING_BYTES,
                TIMEOUT_CEILING_SECS,
                Some(128),
                Some(MAX_EXECUTION_TIMEOUT_SECS),
            ),
            Ok((HEAP_CEILING_BYTES, TIMEOUT_CEILING_SECS))
        );
    }

    #[test]
    fn lower_and_default_limits_are_preserved() {
        assert_eq!(
            normalize_execution_limits(
                HEAP_CEILING_BYTES,
                TIMEOUT_CEILING_SECS,
                Some(32),
                Some(5),
            ),
            Ok((32 * BYTES_PER_MEGABYTE, 5))
        );
        assert_eq!(
            normalize_execution_limits(
                HEAP_CEILING_BYTES,
                TIMEOUT_CEILING_SECS,
                None,
                None,
            ),
            Ok((HEAP_CEILING_BYTES, TIMEOUT_CEILING_SECS))
        );
        assert_eq!(
            normalize_execution_limits(
                HEAP_CEILING_BYTES,
                TIMEOUT_CEILING_SECS,
                Some(1),
                Some(1),
            ),
            Ok((MIN_HEAP_MEMORY_MB * BYTES_PER_MEGABYTE, 1))
        );
    }

    #[test]
    fn invalid_requests_are_rejected_before_execution() {
        for timeout in [0, MAX_EXECUTION_TIMEOUT_SECS + 1] {
            assert!(
                normalize_execution_limits(
                    HEAP_CEILING_BYTES,
                    TIMEOUT_CEILING_SECS,
                    None,
                    Some(timeout),
                )
                .is_err()
            );
        }
        assert!(
            normalize_execution_limits(
                HEAP_CEILING_BYTES,
                TIMEOUT_CEILING_SECS,
                Some(usize::MAX),
                None,
            )
            .is_err()
        );
    }

    #[test]
    fn snapshot_reads_use_the_clamped_heap_ceiling() {
        let (heap_bytes, _) = normalize_execution_limits(
            HEAP_CEILING_BYTES,
            TIMEOUT_CEILING_SECS,
            Some(128),
            None,
        )
        .unwrap();
        assert_eq!(
            snapshot_read_limit(heap_bytes).unwrap(),
            HEAP_CEILING_BYTES + SNAPSHOT_HEADER_LEN
        );
    }
}

#[cfg(test)]
mod execution_activity_tests {
    use super::*;

    #[test]
    fn ordinary_artifact_store_has_default_retention_budget() {
        let dir = tempfile::tempdir().unwrap();
        let registry = Arc::new(ExecutionRegistry::new(dir.path().to_str().unwrap()).unwrap());
        let engine = Engine::new_stateless(64 * 1024 * 1024, 30, 1)
            .with_execution_registry(registry);

        assert_eq!(
            engine
                .artifact_store()
                .unwrap()
                .retention_limit_for_test()
                .unwrap(),
            Some(DEFAULT_ARTIFACT_MAX_TOTAL_BYTES)
        );
    }

    fn deny_all_filesystem_access(
        dir: &std::path::Path,
    ) -> ffi_config::FilesystemAccess {
        let policy = dir.join("filesystem.rego");
        std::fs::write(
            &policy,
            "package mcp.filesystem\ndefault allow = false\n",
        )
        .unwrap();
        ffi_config::FilesystemAccessBuilder::new()
            .policies_json(
                serde_json::json!({
                    "policies": [{"url": format!("file://{}", policy.display())}]
                })
                .to_string(),
            )
            .build()
            .unwrap()
    }

    #[tokio::test]
    async fn missing_and_empty_snapshot_handles_mount_an_isolated_overlay() {
        use ffi_config::{
            BlobStoreBuilder, EngineConfigBuilder, ExecutionLimitsBuilder, StoreBackend,
        };
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::create(
            EngineConfigBuilder::new()
            .policies_json(r#"{"service":{"policies":[{"url":"inline:rego:package mcp.service\ndefault allow = true"}]}}"#.into())
                .limits(
                    ExecutionLimitsBuilder::new()
                        .heap_memory_max_mb(64)
                        .execution_timeout_secs(2)
                        .build()
                        .unwrap(),
                )
                .data_dir(dir.path().to_string_lossy().to_string())
                .filesystem(deny_all_filesystem_access(dir.path()))
                .fs_snapshot_store(
                    BlobStoreBuilder::new()
                        .backend(StoreBackend::Directory)
                        .build()
                        .unwrap(),
                )
                .build()
                .unwrap(),
        )
        .unwrap();

        assert!(engine.fs_config.is_some());
        for handle in [None, Some(String::new())] {
            assert!(
                engine
                    .build_fs_mount(&handle, FsSnapshotPolicyContext::default())
                    .await
                    .unwrap()
                    .is_some()
            );
        }
        engine.shutdown().await;
    }

    #[tokio::test]
    async fn inline_wait_does_not_confuse_cancelled_with_stopped() {
        use ffi_config::{BlobStoreBuilder, EngineConfigBuilder, ExecutionLimitsBuilder, StoreBackend};
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::create(EngineConfigBuilder::new()
            .policies_json(r#"{"service":{"policies":[{"url":"inline:rego:package mcp.service\ndefault allow = true"}]}}"#.into())
            .limits(ExecutionLimitsBuilder::new().heap_memory_max_mb(64).execution_timeout_secs(2).build().unwrap())
            .data_dir(dir.path().to_string_lossy().to_string())
            .filesystem(deny_all_filesystem_access(dir.path()))
            .fs_snapshot_store(BlobStoreBuilder::new().backend(StoreBackend::Directory).build().unwrap())
            .build().unwrap()).unwrap();
        let registry = engine.execution_registry.as_ref().unwrap();
        registry.register("cancel-before-stop").unwrap();
        registry.cancel("cancel-before-stop").unwrap();
        let wait = crate::mcp_dispatch::wait_for_execution(&engine, "cancel-before-stop".into());
        tokio::pin!(wait);
        assert!(tokio::time::timeout(Duration::from_millis(75), &mut wait).await.is_err());
        registry.mark_stopped("cancel-before-stop");
        let result = tokio::time::timeout(Duration::from_secs(1), wait).await.unwrap();
        assert_eq!(result["status"], "cancelled");
        engine.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn panicking_or_aborted_driver_cannot_report_detached_execution_stopped() {
        for abort in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let registry = Arc::new(ExecutionRegistry::new(dir.path().to_str().unwrap()).unwrap());
            registry.register("detached").unwrap();
            let activity = Arc::new(ExecutionActivity { registry: registry.clone(), id: "detached".into() });
            let (started, started_rx) = tokio::sync::oneshot::channel();
            let (release, released) = std::sync::mpsc::channel();
            let driver = tokio::spawn(async move {
                let blocking_activity = activity.clone();
                let _blocking = tokio::task::spawn_blocking(move || {
                    let _activity = blocking_activity;
                    started.send(()).unwrap();
                    released.recv().unwrap();
                });
                if abort { std::future::pending::<()>().await; }
                panic!("injected driver failure while blocking execution remains active");
            });
            started_rx.await.unwrap();
            if abort { driver.abort(); }
            assert!(driver.await.is_err());
            assert!(!registry.is_stopped("detached"), "detached blocking task still owns execution");
            release.send(()).unwrap();
            tokio::time::timeout(Duration::from_secs(2), async {
                while !registry.is_stopped("detached") { tokio::time::sleep(Duration::from_millis(5)).await; }
            }).await.unwrap();
            assert_eq!(registry.get_status("detached").as_deref(), Some("failed"));
        }
    }
}
