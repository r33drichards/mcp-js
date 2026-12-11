use super::ffi::RuntimeError;
use uniffi_builder_derive::UniffiBuilder;

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum StoreBackend {
    Directory,
    S3,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record, UniffiBuilder)]
#[uniffi_builder(RuntimeError)]
pub struct BlobStore {
    pub backend: StoreBackend,
    pub path: Option<String>,
    pub bucket: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record, UniffiBuilder)]
#[uniffi_builder(RuntimeError)]
pub struct ExecutionLimits {
    pub heap_memory_max_mb: u64,
    pub execution_timeout_secs: u64,
    pub max_concurrent_executions: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record, UniffiBuilder)]
#[uniffi_builder(RuntimeError)]
pub struct FilesystemAccess {
    pub policies_json: String,
    pub passthrough: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record, UniffiBuilder)]
#[uniffi_builder(RuntimeError)]
pub struct WasmModuleFile {
    pub name: String,
    pub path: String,
    pub max_memory_bytes: Option<u64>,
    pub description: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum ArtifactStoreBackend {
    Memory,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record, UniffiBuilder)]
#[uniffi_builder(RuntimeError)]
pub struct EngineConfig {
    pub limits: ExecutionLimits,
    pub data_dir: Option<String>,
    pub filesystem: Option<FilesystemAccess>,
    pub mcp_tools_policies_json: Option<String>,
    pub heap_store: Option<BlobStore>,
    pub fs_snapshot_store: Option<BlobStore>,
    pub fs_labels_db: Option<String>,
    pub wasm_modules: Option<Vec<WasmModuleFile>>,
    pub artifact_store: Option<ArtifactStoreBackend>,
    pub artifact_max_total_bytes: Option<u64>,
    pub pre_run_script: Option<String>,
}
