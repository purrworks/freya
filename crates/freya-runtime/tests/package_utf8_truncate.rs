//! UTF-8 truncation helpers shipped by the built-in Lua packages.
//!
//! These tests load the real package-local modules from each bundle root
//! through the host-controlled module loader and assert that every copy cuts
//! only at valid UTF-8 boundaries, keeps the ellipsis inside the byte budget
//! and handles small byte limits without returning invalid UTF-8.

mod common;

use std::path::{Path, PathBuf};

use freya_runtime::{HostValue, LuaPackage, PackageSource, Runtime};

use common::{block_on, expect_ok};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..")
}

fn truncate_case(
    runtime: &Runtime,
    instance: &freya_runtime::AppInstanceId,
    text: &str,
    max_bytes: i64,
) -> (String, i64, bool) {
    let input = HostValue::map([
        ("text".to_owned(), HostValue::String(text.to_owned())),
        ("max_bytes".to_owned(), HostValue::Integer(max_bytes)),
    ]);
    let outcome = expect_ok(block_on(runtime.run(instance, "truncate", input)));
    let value = outcome.value();
    let output = match value.get("value") {
        Some(HostValue::String(value)) => value.clone(),
        other => panic!("expected truncate output string, got {other:?}"),
    };
    let bytes = match value.get("bytes") {
        Some(HostValue::Integer(bytes)) => *bytes,
        other => panic!("expected byte length, got {other:?}"),
    };
    let valid = matches!(value.get("valid"), Some(HostValue::Bool(true)));
    (output, bytes, valid)
}

#[test]
fn every_builtin_package_truncate_utf8_respects_character_boundaries() {
    let runtime = Runtime::without_provider();
    let bundles = workspace_root().join("bundles");
    let cases: &[(&str, &str, &str, i64, &str)] = &[
        ("chat", "host.lib.transcript", "中", 2, ".."),
        ("chat", "host.lib.transcript", "中", 3, "中"),
        ("default-loop", "host.lib.loop", "中", 0, ""),
        ("default-loop", "host.lib.loop", "中", 1, "."),
        ("subagent", "host.lib.spec", "中abcdef", 6, "中..."),
        ("subagent", "host.lib.spec", "中abcdef", 5, "..."),
        ("automation", "host.lib.operations", "😀abcdef", 7, "😀..."),
        ("automation", "host.lib.operations", "😀abcdef", 6, "..."),
        ("chat", "host.lib.transcript", "a😀bc", 5, "a..."),
        ("default-loop", "host.lib.loop", "a😀bcde", 8, "a😀..."),
        ("subagent", "host.lib.spec", "abcdef", 4, "a..."),
        ("automation", "host.lib.operations", "abc", 3, "abc"),
    ];
    let mut packages = Vec::new();
    for (bundle, module, ..) in cases {
        if packages.iter().any(|(existing, _)| existing == bundle) {
            continue;
        }
        let entry = format!(
            r#"
local module = require("{module}")
freya.app.command("truncate", function(input)
    local value = module.truncate_utf8(input.text, input.max_bytes)
    return {{ value = value, bytes = #value, valid = utf8.len(value) ~= nil }}
end)
"#
        );
        let package = LuaPackage::new(format!("utf8.truncate.{bundle}"), "1.0.0").with_source(
            PackageSource::inline(entry, format!("@utf8.truncate.{bundle}/init.lua"))
                .with_module_root(bundles.join(bundle)),
        );
        packages.push((bundle.to_string(), package));
    }
    let mut instances = Vec::new();
    for (bundle, package) in packages {
        let instance = expect_ok(block_on(runtime.start_app(package, Vec::new())));
        instances.push((bundle, instance));
    }

    for (bundle, module, text, max_bytes, expected) in cases {
        let instance = instances
            .iter()
            .find(|(name, _)| name == bundle)
            .map(|(_, instance)| instance)
            .unwrap_or_else(|| panic!("missing package for {bundle}"));
        let (output, bytes, valid) = truncate_case(&runtime, instance, text, *max_bytes);
        assert_eq!(
            output, *expected,
            "{bundle} {module} truncate_utf8({text:?}, {max_bytes})"
        );
        assert!(
            valid,
            "{bundle} {module} returned invalid UTF-8: {output:?}"
        );
        assert_eq!(bytes, i64::try_from(output.len()).unwrap_or(i64::MAX));
        assert!(
            bytes <= *max_bytes,
            "{bundle} {module} exceeded the byte budget: {bytes} > {max_bytes}"
        );
    }
    for (_, instance) in instances {
        expect_ok(block_on(runtime.stop_app(&instance)));
    }
}
