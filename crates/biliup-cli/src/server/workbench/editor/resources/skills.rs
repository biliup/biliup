//! Editing recipes bundled with the application, independent of plugin installation.
use serde_json::Value;
use std::sync::LazyLock;

static BUILTIN: LazyLock<Vec<Value>> = LazyLock::new(|| {
    let raw = super::super::decompress_brotli_str(include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../build/editor-assets/skills.json.br"
    )));
    serde_json::from_str(&raw).expect("bundled editing skills")
});

pub fn all() -> &'static [Value] {
    &BUILTIN
}

pub fn contains(id: &str) -> bool {
    all().iter().any(|skill| skill["id"] == id)
}
