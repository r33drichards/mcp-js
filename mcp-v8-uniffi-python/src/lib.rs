//! Python-loadable shared-library packaging for the canonical UniFFI API defined by `server`.

#[cfg(not(any(feature = "v8-sandbox", feature = "legacy-v8")))]
compile_error!("Use scripts/build-embedded.sh or explicitly select --legacy-v8 for recovery");

pub use server::engine::execution::{ConsoleOutputPage, ExecutionInfo, ExecutionSummary};
pub use server::engine::ffi_config::{
    ArtifactStoreBackend, BlobStore, BlobStoreBuilder, EngineConfig, EngineConfigBuilder,
    ExecutionLimits, ExecutionLimitsBuilder, FilesystemAccess, FilesystemAccessBuilder,
    StoreBackend, WasmModuleFile, WasmModuleFileBuilder,
};
pub use server::engine::fs_merge::Prefer;
pub use server::engine::heap_tags::HeapTagEntry;
pub use server::engine::session_log::SessionSnapshotView;
pub use server::engine::{
    DEFAULT_EXECUTION_TIMEOUT_SECS, DEFAULT_MCP_STUB_PREFIX, DEFAULT_WASM_STUB_PREFIX,
    EmbeddedArtifact, Engine, ExecutionRequest, FsEntryKind, FsErrorKind, FsMetadata, FsView,
    McpRequestHeaders, RuntimeCapabilities, RuntimeError, RuntimeLifecycleState, RuntimeMode,
    RuntimeShutdownResult, ToolCallRequest, ToolCallRequestBuilder, ToolDefinition,
};
pub use server::engine::{
    FsLabelView, FsMergeConflictView, FsMergeResult, FsPushOutcome, FsRefLogView,
};

pub use server::engine::host_tools::{
    HostToolCall, HostToolRun, host_tool_stub_instructions, host_tool_stubs,
};

pub use server::engine::mcp_js_v8_sandbox_enabled;

pub use server::engine::{EmbeddedError, EmbeddedRuntime, QuickJsConfig};
