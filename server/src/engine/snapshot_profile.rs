//! A sandbox snapshot's profile and restore charge are part of the hashed
//! payload. A legacy reader sees a non-V8 header and fails its version check.
//! The legacy build continues to read and produce the original format.
use super::MIN_SNAPSHOT_PAYLOAD;
#[cfg(feature = "v8-sandbox")]
use sha2::Digest;

const MAGIC: &[u8; 8] = b"MCPV8ABI";
const INCOMPATIBLE: &str = "Heap snapshot is incompatible with this V8 runtime";

/// Deno stores external references by index. Even with the same V8 version,
/// changing extension or op order can change the meaning of those indices.
#[cfg(feature = "v8-sandbox")]
pub(super) fn profile(extensions: &[deno_core::Extension]) -> Vec<u8> {
    let mut ops = sha2::Sha256::new();
    for extension in extensions {
        for op in extension.ops.iter() {
            ops.update(op.name);
            ops.update([0, op.arg_count, op.is_async as u8]);
        }
        ops.update([0]);
    }
    let mut bytes = serde_json::to_vec(&serde_json::json!({
        "format": 1,
        "v8": deno_core::v8::V8::get_version(),
        "sandbox": true,
        "pointer_compression": true,
        "extensions": extensions.iter().map(|ext| ext.name).collect::<Vec<_>>(),
        "ops_sha256": hex::encode(ops.finalize()),
    }))
    .expect("snapshot profile contains only strings, integers and booleans");
    // Keep the V8 startup blob aligned when borrowing a suffix of the payload.
    bytes.resize(bytes.len().next_multiple_of(8), 0);
    bytes
}

#[cfg(feature = "v8-sandbox")]
pub(super) fn header(profile: &[u8], required: usize) -> Vec<u8> {
    let mut prefix = Vec::with_capacity(16 + profile.len());
    prefix.extend_from_slice(MAGIC);
    prefix.extend_from_slice(&(required as u64).to_le_bytes());
    prefix.extend_from_slice(profile);
    prefix
}

/// Return the offset of Deno's unmodified blob. Compare against our own
/// canonical profile so no untrusted length or JSON needs to be parsed.
pub(super) fn validate(
    payload: &[u8],
    expected: Option<&[u8]>,
    limit: usize,
) -> Result<usize, String> {
    let offset = match (payload.strip_prefix(MAGIC), expected) {
        (None, None) => 0,
        (Some(data), Some(profile)) => {
            let Some((bytes, body)) = data.split_first_chunk::<8>() else {
                return Err(format!("{INCOMPATIBLE}: truncated restore budget"));
            };
            if !body.starts_with(profile) {
                return Err(format!(
                    "{INCOMPATIBLE}: snapshot format, build or extensions differ"
                ));
            }
            let required = u64::from_le_bytes(*bytes);
            if required > limit as u64 {
                return Err(format!(
                    "Heap snapshot requires {required} ArrayBuffer bytes, exceeding the {limit} byte budget"
                ));
            }
            MAGIC.len() + bytes.len() + profile.len()
        }
        (None, Some(_)) => {
            return Err(format!(
                "{INCOMPATIBLE}: reopen legacy heaps with the matching legacy-v8 build and export the application state"
            ));
        }
        (Some(_), None) => {
            return Err(format!("{INCOMPATIBLE}: this heap requires the V8 Sandbox"));
        }
    };
    if !(MIN_SNAPSHOT_PAYLOAD..=i32::MAX as usize).contains(&(payload.len() - offset)) {
        return Err(format!("{INCOMPATIBLE}: invalid snapshot length"));
    }
    Ok(offset)
}

/// Deno appends a serialized sidecar and the pointer-width length
/// of the V8 blob (little endian). Bound it before either library reads it.
pub(super) fn v8_blob(snapshot: &[u8]) -> Result<&[u8], String> {
    let Some((body, len)) = snapshot.split_last_chunk::<{ size_of::<usize>() }>() else {
        return Err(format!("{INCOMPATIBLE}: missing Deno snapshot length"));
    };
    let len = usize::from_le_bytes(*len);
    if len < MIN_SNAPSHOT_PAYLOAD || len >= body.len() {
        return Err(format!("{INCOMPATIBLE}: invalid Deno snapshot length"));
    }
    Ok(&body[..len])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_truncated_deno_snapshots_before_the_version_check() {
        let mut body = vec![0; MIN_SNAPSHOT_PAYLOAD + 1];
        for len in [0, MIN_SNAPSHOT_PAYLOAD - 1, body.len(), usize::MAX] {
            body.extend_from_slice(&len.to_le_bytes());
            assert!(v8_blob(&body).is_err());
            body.truncate(MIN_SNAPSHOT_PAYLOAD + 1);
        }
        body.extend_from_slice(&MIN_SNAPSHOT_PAYLOAD.to_le_bytes());
        assert_eq!(v8_blob(&body).unwrap().len(), MIN_SNAPSHOT_PAYLOAD);
    }

    #[test]
    fn legacy_and_sandbox_snapshots_are_distinct() {
        let legacy = vec![0; MIN_SNAPSHOT_PAYLOAD];
        assert_eq!(validate(&legacy, None, 0), Ok(0));
        assert!(
            validate(&legacy, Some(b"profile"), 0)
                .unwrap_err()
                .contains("legacy")
        );
        assert!(
            validate(MAGIC, Some(b"profile"), 0)
                .unwrap_err()
                .contains("truncated")
        );
        assert!(validate(MAGIC, None, 0).unwrap_err().contains("Sandbox"));
    }

    #[cfg(feature = "v8-sandbox")]
    #[test]
    fn embedded_v8_sandbox_checks_profile_and_charge_before_v8() {
        let extensions = [
            super::super::console::create_extension(),
            super::super::timers::create_extension(),
        ];
        let expected = profile(&extensions);
        let mut payload = header(&expected, 1024);
        let offset = payload.len();
        payload.resize(offset + MIN_SNAPSHOT_PAYLOAD, 0);
        assert_eq!(validate(&payload, Some(&expected), 1024), Ok(offset));
        assert!(
            validate(&payload, Some(&expected), 1023)
                .unwrap_err()
                .contains("budget")
        );
        let mut reversed = extensions;
        reversed.reverse();
        assert!(
            validate(&payload, Some(&profile(&reversed)), 1024)
                .unwrap_err()
                .contains("extensions")
        );
        for field in [
            "format",
            "v8",
            "sandbox",
            "pointer_compression",
            "ops_sha256",
        ] {
            let mut modified = payload.clone();
            let start = modified
                .windows(field.len())
                .position(|x| x == field.as_bytes())
                .unwrap();
            modified[start] ^= 1;
            assert!(validate(&modified, Some(&expected), 1024).is_err());
        }
    }
}
