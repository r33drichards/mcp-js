use std::time::Duration;
use tokio::process::Command;
use tokio::time::sleep;

pub async fn start_server(port: u16, heap_dir: &str) -> Result<tokio::process::Child, std::io::Error> {
    let child = Command::new(env!("CARGO"))
        .args(&["run", "--", "--heap-store", "dir", "--heap-dir", heap_dir, "--http-port", &port.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;

    sleep(Duration::from_millis(500)).await;

    Ok(child)
}

pub async fn stop_server(mut child: tokio::process::Child) {
    let _ = child.kill().await;
}

pub fn create_temp_heap_dir() -> String {
    let temp_dir = std::env::temp_dir();
    let heap_dir = temp_dir.join(format!("mcp-test-heap-{}", std::process::id()));
    std::fs::create_dir_all(&heap_dir).ok();
    heap_dir.to_string_lossy().to_string()
}

pub fn cleanup_heap_dir(dir: &str) {
    let _ = std::fs::remove_dir_all(dir);
}

pub fn extract_heap_hash(response: &serde_json::Value) -> Option<String> {
    let text = response["result"]["content"]
        .as_array()?
        .first()?
        .get("text")?
        .as_str()?;
    let parsed: serde_json::Value = serde_json::from_str(text).ok()?;
    parsed["heap"].as_str().map(|s| s.to_string())
}

pub fn extract_execution_id(response: &serde_json::Value) -> Option<String> {
    let text = response["result"]["content"]
        .as_array()?
        .first()?
        .get("text")?
        .as_str()?;
    let parsed: serde_json::Value = serde_json::from_str(text).ok()?;
    parsed["execution_id"].as_str().map(|s| s.to_string())
}

pub fn extract_execution_info(response: &serde_json::Value) -> Option<serde_json::Value> {
    let text = response["result"]["content"]
        .as_array()?
        .first()?
        .get("text")?
        .as_str()?;
    serde_json::from_str(text).ok()
}
