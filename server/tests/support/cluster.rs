pub fn test_cluster_io() -> server::service_io::ServiceIo {
    server::service_io::ServiceIo::native(|i| {
        Ok(Some(serde_json::json!({"allow": i["operation"].as_str().is_some_and(|op| op.starts_with("cluster_"))})))
    }).unwrap()
}
