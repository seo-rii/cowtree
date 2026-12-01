#![no_main]

use libfuzzer_sys::fuzz_target;
use serde_json::{json, Value};
use simgit_cli::engine::WorkspaceHandle;
use std::os::unix::ffi::OsStrExt;

const LEGACY: &[u8] = include_bytes!("../seeds/workspace_manifest/legacy.json");

fn canonical_round_trip(handle: &WorkspaceHandle) {
    let first = serde_json::to_vec(handle).unwrap();
    let second: WorkspaceHandle = serde_json::from_slice(&first).unwrap();
    assert_eq!(serde_json::to_vec(&second).unwrap(), first);
    for (before, after) in [
        (&handle.path, &second.path),
        (&handle.git_admin_dir, &second.git_admin_dir),
        (&handle.hook_invocation_cwd, &second.hook_invocation_cwd),
    ] {
        let bytes = before.as_os_str().as_bytes();
        assert!(!bytes.contains(&0));
        assert_eq!(after.as_os_str().as_bytes(), bytes);
    }
}

fuzz_target!(|input: &[u8]| {
    // Raw tagged/untagged values, malformed JSON and serde compatibility.
    if let Ok(handle) = serde_json::from_slice::<WorkspaceHandle>(input) {
        canonical_round_trip(&handle);
        // Unknown fields may be skipped by the handle decoder even when a
        // general JSON Value cannot represent them (e.g. an extremely large number).
        if let Ok(Value::Object(fields)) = serde_json::from_slice::<Value>(input) {
            let canonical = serde_json::to_value(&handle).unwrap();
            for (name, value) in fields {
                if !matches!(
                    name.as_str(),
                    "path" | "git_admin_dir" | "hook_invocation_cwd"
                ) {
                    if let Some(stored) = canonical.get(&name) {
                        assert_eq!(&value, stored);
                    }
                }
            }
        }
    }

    // Reach the path codec on every iteration, even if raw JSON is malformed.
    // Prefix bytes independently choose the path field, representation and counter.
    let (&selector, payload) = input.split_first().unwrap_or((&0, &[]));
    let field = match (selector >> 4) % 3 {
        0 => "path",
        1 => "git_admin_dir",
        _ => "hook_invocation_cwd",
    };
    let split = payload.len().min(8);
    let (counter, path) = payload.split_at(split);
    let mut word = [0xff; 8];
    word[..split].copy_from_slice(counter);
    let generation = u64::from_le_bytes(word);
    let mut value: Value = serde_json::from_slice(LEGACY).unwrap();
    value["generation"] = json!(generation);
    let text = String::from_utf8_lossy(path);
    let (wire, expected): (Value, Option<&[u8]>) = match (selector >> 1) & 7 {
        0..=2 => (json!(path), Some(path)),
        3..=5 => (json!(text), Some(text.as_bytes())),
        6 => (json!([256]), None),
        _ => (Value::Null, None),
    };
    value[field] = wire;
    let parsed = serde_json::from_value::<WorkspaceHandle>(value);
    let Some(bytes) = expected.filter(|b| !b.contains(&0)) else {
        assert!(parsed.is_err());
        return;
    };
    let handle = parsed.unwrap();
    let decoded = match field {
        "path" => &handle.path,
        "git_admin_dir" => &handle.git_admin_dir,
        _ => &handle.hook_invocation_cwd,
    };
    assert_eq!(decoded.as_os_str().as_bytes(), bytes);
    assert_eq!(handle.generation, generation);
    assert!(!handle.ephemeral && !handle.replayable);
    let canonical = serde_json::to_value(&handle).unwrap();
    let expected_wire = match std::str::from_utf8(bytes) {
        Ok(name) => json!(name),
        Err(_) => json!(bytes),
    };
    if field == "hook_invocation_cwd" && bytes.is_empty() {
        assert!(canonical.get(field).is_none());
    } else {
        assert_eq!(canonical[field], expected_wire);
    }
    canonical_round_trip(&handle);
});
