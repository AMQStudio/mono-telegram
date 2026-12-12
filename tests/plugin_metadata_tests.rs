//! Lightweight contract validation for `plugin-metadata.json`.
//! Deterministic fallback: requested locale -> `en` -> `canonical_name`.

#![forbid(unsafe_code)]

use serde_json::Value;
use std::path::PathBuf;

fn metadata() -> Value {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("plugin-metadata.json");
    let text = std::fs::read_to_string(&path).expect("plugin-metadata.json present");
    serde_json::from_str(&text).expect("plugin-metadata.json parses")
}

#[test]
fn metadata_contract_en_and_id_present() {
    let m = metadata();
    assert_eq!(m["schema"], 1);
    assert_eq!(m["id"], "telegram");
    assert_eq!(m["fallback"], serde_json::json!(["requested", "en", "canonical_name"]));
    for locale in ["en", "id"] {
        let loc = &m["locales"][locale];
        for field in ["display_name", "summary", "description", "setup_guidance", "permissions"] {
            let v = loc[field].as_str().unwrap_or_default();
            assert!(!v.trim().is_empty(), "{locale}.{field} must be non-empty");
        }
        assert!(
            !loc["display_name"].as_str().unwrap().starts_with("Mono"),
            "{locale}.display_name must not carry the repo Mono prefix"
        );
    }
    // Brand names are locale-invariant.
    assert_eq!(m["locales"]["en"]["display_name"], "Telegram");
    assert_eq!(m["locales"]["id"]["display_name"], "Telegram");
}
