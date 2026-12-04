//! Common utilities for integration tests.

/// Create a temporary directory for heap storage
pub fn create_temp_heap_dir() -> String {
    let temp_dir = std::env::temp_dir();
    let heap_dir = temp_dir.join(format!("mcp-test-heap-{}", std::process::id()));
    std::fs::create_dir_all(&heap_dir).ok();
    heap_dir.to_string_lossy().to_string()
}

/// Clean up temporary heap directory
pub fn cleanup_heap_dir(dir: &str) {
    let _ = std::fs::remove_dir_all(dir);
}

/// Extract the content-addressed heap hash from a JSON-RPC tool call response.
/// The response format is: result.content[0].text = '{"output":"...","heap":"<hash>"}'
pub fn extract_heap_hash(response: &serde_json::Value) -> Option<String> {
    extract_execution_info(response)?["heap"].as_str().map(str::to_owned)
}

/// Extract the execution_id from a run_js response.
/// The response format is: result.content[0].text = '{"execution_id":"<id>"}'
pub fn extract_execution_id(response: &serde_json::Value) -> Option<String> {
    extract_execution_info(response)?["execution_id"].as_str().map(str::to_owned)
}

/// Extract fields from a get_execution response.
/// The response format is: result.content[0].text = '{"execution_id":"...","status":"...","result":"...","heap":"...",...}'
pub fn extract_execution_info(response: &serde_json::Value) -> Option<serde_json::Value> {
    let text = response["result"]["content"]
        .as_array()?
        .first()?
        .get("text")?
        .as_str()?;
    serde_json::from_str(text).ok()
}
