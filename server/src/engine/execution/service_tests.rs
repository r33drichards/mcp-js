//! Exercise the service gates at real storage boundaries. A grant for the
//! logical operation must not authorize backing metadata or retention writes.
use super::*;
use crate::{
    engine::{
        fs_gc::{self, ReflogRetention},
        fs_labels::LabelStore,
        fs_mount::SessionMount,
        fs_store::FsStore,
        heap_tags::HeapTagStore,
        hooks::{Hook, HookBuilder, HookCaps},
        session_log::{SessionLog, SessionLogEntry},
    },
    owner_storage::OwnerStorage,
    service_io::ServiceIo,
};
use serde_json::json;

fn permit(operations: &'static [&'static str]) -> ServiceIo {
    let chain = HookBuilder::new(
        "service",
        HookCaps {
            input_mutation: false,
            post: false,
        },
    )
    .pre(Hook::native(move |input| {
        let op = input["operation"].as_str().unwrap();
        Ok(Some(json!({"allow":operations.contains(&op)})))
    }))
    .build()
    .unwrap();
    ServiceIo::from_chain(Arc::new(chain)).unwrap()
}

#[test]
fn ephemeral_execution_and_payload_indexes_need_no_host_storage() {
    let registry = ExecutionRegistry::in_memory().unwrap();
    registry.register("pure").unwrap();
    registry.complete("pure", "42".into(), None);
    assert_eq!(
        registry.get("pure").unwrap().unwrap().result.as_deref(),
        Some("42")
    );
    let artifacts = registry.artifacts_tree().unwrap();
    artifacts.insert("fixture", b"payload").unwrap();
    assert_eq!(artifacts.get("fixture").unwrap().unwrap(), b"payload");
}

#[test]
fn opening_local_storage_is_not_permission_to_read_or_mutate_it() {
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("registry");
    let path = db.to_str().unwrap();
    assert!(ExecutionRegistry::new_with_service_io(path, ServiceIo::default()).is_err());
    assert!(!db.exists());
    let registry =
        ExecutionRegistry::new_with_service_io(path, permit(&["storageOpen", "artifact.grants"]))
            .unwrap();
    assert!(registry.list().is_err());
    assert!(registry.register("x").is_err());
    let grants = registry.artifact_uploads_tree().unwrap();
    assert!(grants.insert("id", b"value").is_err());
    assert!(grants.get("id").is_err());
    assert!(grants.remove("id").is_err());
    assert!(
        registry
            .db
            .as_ref()
            .unwrap()
            .open_tree("artifact_uploads")
            .unwrap()
            .is_empty()
    );
}

#[test]
fn persistence_denied_after_registration_does_not_slot_a_running_execution() {
    let registry = ExecutionRegistry::in_memory()
        .unwrap()
        .with_service_io(permit(&[
            "execution.register",
            "execution.retention",
            "execution.read",
        ]));
    let err = registry.register("denied").err().unwrap();
    assert!(err.contains("execution.persist"));
    assert!(registry.get("denied").unwrap().is_none());
}

#[test]
fn console_pages_need_a_new_decision_on_an_open_handle() {
    let registry = ExecutionRegistry::in_memory()
        .unwrap()
        .with_service_io(permit(&[
            "execution.register",
            "execution.retention",
            "execution.persist",
            "console.read",
        ]));
    let tree = registry.register("fixture").unwrap();
    let error = tree.insert(0u64.to_be_bytes(), b"first page").unwrap_err();
    assert!(error.contains("console.persist"));
    assert!(
        registry
            .write_console_page("fixture", 1, b"second page")
            .is_err()
    );
    let page = registry
        .get_console_output("fixture", None, None, None, None)
        .unwrap();
    assert_eq!(page.total_bytes, 0);
}

#[test]
fn checking_an_owner_does_not_permit_claiming_it() {
    let tmp = tempfile::tempdir().unwrap();
    let owner =
        OwnerStorage::for_principal("example.org", "alice").with_service_io(permit(&["ownerRead"]));
    assert!(!owner.check_local_root(tmp.path()).unwrap());
    assert!(owner.bind_local_root(tmp.path()).is_err());
    assert!(!tmp.path().join(".mcp-js-deployment").exists());
}

#[tokio::test]
async fn retention_and_tags_require_independent_permissions() {
    let db = Arc::new(mcp_metadata_store::SqliteStore::in_memory("test").unwrap());
    let log = SessionLog::from_store(db.clone()).with_service_io(permit(&["session.append"]));
    let entry = SessionLogEntry {
        input_heap: None,
        output_heap: "heap".into(),
        output_fs: None,
        code: String::new(),
        timestamp: String::new(),
    };
    assert!(
        log.append("session", entry)
            .await
            .unwrap_err()
            .contains("session.retention")
    );
    assert!(log.list_sessions().await.is_err());
    assert!(log.get_latest("session").await.is_err());
    assert!(log.fork("session", "other").await.is_err());
    let tags = HeapTagStore::from_store(db.clone()).with_service_io(permit(&["tags.read"]));
    assert!(tags.get_tags("heap").await.unwrap().is_empty());
    assert!(tags.set_tags("heap", Default::default()).await.is_err());
    assert!(tags.delete_tags("heap", None).await.is_err());
    assert!(tags.merge_tags("heap", Default::default()).await.is_err());
    assert!(db.tree_names().await.unwrap().is_empty());
}

#[tokio::test]
async fn snapshot_followups_cannot_reuse_a_create_or_pull_decision() {
    let db = Arc::new(mcp_metadata_store::SqliteStore::in_memory("labels").unwrap());
    let grant = permit(&["snapshot.create", "snapshot.pull"]);
    let labels = LabelStore::from_store(db.clone()).with_service_io(grant.clone());
    labels.create("head", [1; 32], None).await.unwrap();
    assert!(labels.resolve("head").await.is_err());
    assert!(
        labels
            .cas("head", Some([1; 32]), [2; 32], None)
            .await
            .is_err()
    );
    assert!(labels.force("head", [3; 32], None).await.is_err());
    assert!(labels.log("head").await.is_err());
    let host = LabelStore::from_store(db);
    assert_eq!(host.resolve("head").await.unwrap(), Some([1; 32]));
    let store = FsStore::in_memory().with_service_io(grant);
    let mount = SessionMount::pull(store.clone(), blake3::hash(b"root"))
        .await
        .unwrap();
    assert!(
        mount
            .warm()
            .await
            .unwrap_err()
            .to_string()
            .contains("snapshot.warm")
    );
    assert!(
        mount
            .push()
            .await
            .unwrap_err()
            .to_string()
            .contains("snapshot.commit")
    );
    assert!(
        fs_gc::collect(&store, &host, ReflogRetention::KeepAll)
            .await
            .unwrap_err()
            .contains("snapshot.collect")
    );
}
