//! Lightweight contract validation for `plugin-metadata.json`.
//! Deterministic fallback: requested locale -> `en` -> `canonical_name`.

#![forbid(unsafe_code)]

use serde_json::Value;
use std::path::PathBuf;

fn metadata() -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("plugin-metadata.json");
    let text = std::fs::read_to_string(&path).expect("plugin-metadata.json present");
    serde_json::from_str(&text).expect("plugin-metadata.json parses")
}

#[test]
fn metadata_contract_en_and_id_present() {
    let m = metadata();
    assert_eq!(m["schema"], 2);
    assert_eq!(m["id"], "telegram");
    assert_eq!(m["assistant_scope"], "per_assistant");
    let svg = m["icon_svg"].as_str().expect("icon_svg string");
    monoharness_body_kit::validate_icon_svg(svg).expect("valid icon_svg");
    let visual: monoharness_body_kit::PluginVisualMetadata =
        serde_json::from_value(m.clone()).expect("PluginVisualMetadata parses");
    assert!(!visual.config_schema.is_empty(), "config_schema non-empty");
    assert_eq!(
        m["fallback"],
        serde_json::json!(["requested", "en", "canonical_name"])
    );
    for locale in ["en", "id"] {
        let loc = &m["locales"][locale];
        for field in [
            "display_name",
            "summary",
            "description",
            "setup_guidance",
            "permissions",
        ] {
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

#[test]
fn mono_plugin_manifest_matches_advertised_capabilities() {
    use monoharness_body_sdk::{BodyDiscoverParams, BodyHandler, BodyId, Waist2Headers};
    use std::collections::{BTreeMap, BTreeSet};

    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let manifest_text =
        std::fs::read_to_string(root.join("mono.plugin.toml")).expect("mono.plugin.toml present");

    // Parse `[contributes.capabilities."<id>"]` sections without adding a `toml` dependency.
    let mut manifest_caps: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut current_cap: Option<String> = None;
    for (idx, raw_line) in manifest_text.lines().enumerate() {
        let line_no = idx + 1;
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(header) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            let cap_id = header
                .strip_prefix("contributes.capabilities.\"")
                .and_then(|s| s.strip_suffix('"'))
                .unwrap_or_else(|| panic!("unexpected table header on line {line_no}: {line}"));
            assert!(
                !manifest_caps.contains_key(cap_id),
                "duplicate capability section '{cap_id}' on line {line_no}"
            );
            manifest_caps.insert(cap_id.to_owned(), BTreeMap::new());
            current_cap = Some(cap_id.to_owned());
            continue;
        }
        let Some(cap_id) = current_cap.as_deref() else {
            // What the plugin is, before the first section.
            assert_eq!(line, "kind = \"adapter\"", "line {line_no}");
            continue;
        };
        let (k, v) = line
            .split_once('=')
            .unwrap_or_else(|| panic!("invalid assignment on line {line_no}: {line}"));
        let key = k.trim();
        assert!(
            matches!(
                key,
                "kind" | "spill" | "label" | "subject" | "activity.en" | "activity.id"
            ),
            "unknown key '{key}' in capability metadata for {cap_id} (line {line_no})"
        );
        let prev = manifest_caps
            .get_mut(cap_id)
            .expect("section inserted")
            .insert(key.to_owned(), v.trim().to_owned());
        assert!(
            prev.is_none(),
            "duplicate key '{key}' for {cap_id} (line {line_no})"
        );
    }

    let mut body = body_telegram::TelegramBody::new(
        BodyId::new(body_telegram::DEFAULT_BODY_ID),
        body_telegram::RecordingTelegramTransport::default(),
    );
    let discovered = body
        .discover(BodyDiscoverParams {
            headers: Waist2Headers::new("manifest-check"),
            body_id: None,
        })
        .expect("discover succeeds");

    let advertised_ids: BTreeSet<String> = discovered
        .capabilities
        .into_iter()
        .map(|c| c.id.as_str().to_owned())
        .collect();
    let manifest_ids: BTreeSet<String> = manifest_caps.keys().cloned().collect();
    assert_eq!(
        manifest_ids, advertised_ids,
        "mono.plugin.toml capability ids must match advertised descriptors"
    );

    for (cap_id, entry) in &manifest_caps {
        let kind = entry
            .get("kind")
            .and_then(|v| v.strip_prefix('"').and_then(|s| s.strip_suffix('"')))
            .unwrap_or_else(|| panic!("missing quoted string kind for {cap_id}"));
        assert!(
            matches!(kind, "read" | "write" | "exec" | "network"),
            "invalid kind '{kind}' for {cap_id}"
        );
        let spill = entry
            .get("spill")
            .map(String::as_str)
            .unwrap_or_else(|| panic!("missing boolean spill for {cap_id}"));
        assert!(
            matches!(spill, "true" | "false"),
            "invalid boolean spill '{spill}' for {cap_id}"
        );
        let label = entry
            .get("label")
            .and_then(|v| v.strip_prefix('"').and_then(|s| s.strip_suffix('"')))
            .unwrap_or("");
        assert!(!label.trim().is_empty(), "empty label for {cap_id}");
        for locale in ["activity.en", "activity.id"] {
            let text = entry.get(locale).map_or("", String::as_str);
            assert!(
                text.contains("running = \"") && text.contains("done = \""),
                "missing {locale} texts for {cap_id}"
            );
            assert!(
                !text.contains("{subject}") || entry.contains_key("subject"),
                "{cap_id} uses {{subject}} without naming it"
            );
        }
    }
}
