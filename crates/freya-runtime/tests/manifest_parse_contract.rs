//! Contract tests for strict `manifest/v1` parsing, validation and entry path
//! confinement.
//!
//! These tests drive the public crate-root API. They assert that the complete
//! documented manifest parses, that every closed-schema violation fails with
//! stable error codes and line/column diagnostics, that capability
//! declarations remain requests only, that parsing performs no package code
//! execution or path resolution, and that entry resolution stays confined to
//! the package root.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use freya_runtime::{
    CapabilityRequest, EntryPath, HostApiVersion, InstancePolicy, ManifestVersion, NetworkHost,
    PackageEngine, PackageKind, PackageManifest, ResolvedEntryPath, RuntimeError, RuntimeErrorCode,
    SettingKind, StorageScope, UiSlot,
};

const MINIMAL_MANIFEST: &str = r#"schema = "manifest/v1"
id = "purrworks.sample"
kind = "app"
version = "0.1.0"
api_version = 1
engine = "lua5.4"
entry = "host/init.lua"
"#;

const FULL_MANIFEST: &str = r#"# Research workspace package
schema = "manifest/v1"
id = "purrworks.research"
kind = "app"
version = "1.2.0-rc.1"
api_version = 1
engine = "lua5.4"
entry = "host/init.lua"
ui = "ui/v1"
ui_slots = ["main", "sidebar", "panel", "status"]
inject = ["llm", "search", "storage"]
optional_inject = ["telemetry"]
provide = ["storage"]

[capabilities]
storage = "app"
network = ["api.example.com", "cdn.example.com"]
process = true
local_asset = false
model = true
tool_call = true

[execution]
instances = "multiple"
background = true

[metadata]
title = "Research"
description = "Local research workspace"

[declarations]
commands = [
  { name = "research.run", description = "Run a query" },
  { name = "research.cancel" },
]
events = [{ name = "research.done", description = "Query finished" }]
services = [{ name = "storage", description = "App storage" }]

[config]
settings = [
  { key = "result.limit", kind = "integer", required = true, description = "Maximum results" },
  { key = "network.endpoint", kind = "string", required = false },
  { key = "flags", kind = "array" },
  { key = "extras", kind = "map" },
  { key = "enabled", kind = "bool" },
  { key = "threshold", kind = "float" },
]
"#;

fn expect_ok<T, E: fmt::Display>(result: Result<T, E>, context: &str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("{context}: {error}"),
    }
}

fn expect_manifest_error<T>(
    result: Result<T, RuntimeError>,
    code: RuntimeErrorCode,
    context: &str,
) -> RuntimeError {
    let error = match result {
        Ok(_) => panic!("{context}: expected an error"),
        Err(error) => error,
    };
    assert_eq!(
        error.code(),
        code,
        "{context}: unexpected error code: {error}"
    );
    assert!(
        !error.message().is_empty(),
        "{context}: empty error message"
    );
    error
}

fn parse_ok(source: &str, context: &str) -> PackageManifest {
    expect_ok(PackageManifest::parse_str(source), context)
}

fn manifest_with(key: &str, value: &str) -> String {
    let prefix = format!("{key} = ");
    let mut found = false;
    let mut lines: Vec<String> = MINIMAL_MANIFEST
        .lines()
        .map(|line| {
            if line.starts_with(&prefix) {
                found = true;
                if value.is_empty() {
                    String::new()
                } else {
                    format!("{key} = {value}")
                }
            } else {
                line.to_owned()
            }
        })
        .collect();
    assert!(found, "base manifest must contain `{key}`");
    lines.push(String::new());
    lines.join("\n")
}

fn manifest_plus(extra: &str) -> String {
    format!("{MINIMAL_MANIFEST}{extra}")
}

fn assert_invalid_contains(source: &str, context: &str, fragments: &[&str]) -> RuntimeError {
    let error = expect_manifest_error(
        PackageManifest::parse_str(source),
        RuntimeErrorCode::ManifestInvalid,
        context,
    );
    for fragment in fragments {
        assert!(
            error.message().contains(fragment),
            "{context}: message `{}` must contain `{fragment}`",
            error.message()
        );
    }
    assert!(
        error.message().contains("line "),
        "{context}: diagnostic must carry a line: {}",
        error.message()
    );
    error
}

fn assert_unsupported_contains(source: &str, context: &str, fragments: &[&str]) -> RuntimeError {
    let error = expect_manifest_error(
        PackageManifest::parse_str(source),
        RuntimeErrorCode::ManifestUnsupported,
        context,
    );
    for fragment in fragments {
        assert!(
            error.message().contains(fragment),
            "{context}: message `{}` must contain `{fragment}`",
            error.message()
        );
    }
    error
}

#[test]
fn full_manifest_parses_all_manifest_v1_fields() {
    let manifest = parse_ok(FULL_MANIFEST, "full manifest");
    expect_ok(manifest.validate(), "parsed manifest must validate");

    assert_eq!(manifest.version(), ManifestVersion::V1);
    assert_eq!(manifest.api_version(), HostApiVersion::V1);
    assert_eq!(manifest.engine(), PackageEngine::Lua54);
    assert_eq!(manifest.id().as_str(), "purrworks.research");
    assert_eq!(manifest.kind(), PackageKind::App);
    assert_eq!(manifest.package_version().as_str(), "1.2.0-rc.1");
    assert_eq!(manifest.entry().as_str(), "host/init.lua");

    let ui = match manifest.ui() {
        Some(ui) => ui,
        None => panic!("full manifest must carry a ui declaration"),
    };
    assert_eq!(ui.protocol_version().as_str(), "ui/v1");
    assert_eq!(
        ui.slots(),
        [UiSlot::Main, UiSlot::Sidebar, UiSlot::Panel, UiSlot::Status]
    );

    assert_eq!(
        manifest
            .requires()
            .iter()
            .map(|name| name.as_str())
            .collect::<Vec<_>>(),
        ["llm", "search", "storage"]
    );
    assert_eq!(
        manifest
            .optional_requires()
            .iter()
            .map(|name| name.as_str())
            .collect::<Vec<_>>(),
        ["telemetry"]
    );
    assert_eq!(
        manifest
            .provides()
            .iter()
            .map(|name| name.as_str())
            .collect::<Vec<_>>(),
        ["storage"]
    );

    let expected_requests = [
        CapabilityRequest::Storage(StorageScope::App),
        CapabilityRequest::Network(expect_ok(NetworkHost::new("api.example.com"), "valid host")),
        CapabilityRequest::Network(expect_ok(NetworkHost::new("cdn.example.com"), "valid host")),
        CapabilityRequest::Process,
        CapabilityRequest::Model,
        CapabilityRequest::ToolCall,
    ];
    assert_eq!(manifest.capabilities().requests(), expected_requests);
    assert_eq!(manifest.capabilities().version().as_str(), "capability/v1");

    assert_eq!(manifest.execution().instances(), InstancePolicy::Multiple);
    assert!(manifest.execution().background_allowed());
    assert_eq!(manifest.metadata().title(), Some("Research"));
    assert_eq!(
        manifest.metadata().description(),
        Some("Local research workspace")
    );

    let declarations = manifest.declarations();
    assert_eq!(
        declarations
            .commands()
            .iter()
            .map(|symbol| symbol.name())
            .collect::<Vec<_>>(),
        ["research.cancel", "research.run"]
    );
    assert_eq!(
        declarations.commands()[1].description(),
        Some("Run a query")
    );
    assert_eq!(declarations.events()[0].name(), "research.done");
    assert_eq!(
        declarations.events()[0].description(),
        Some("Query finished")
    );
    assert_eq!(declarations.services()[0].name(), "storage");
    assert_eq!(
        declarations.services()[0].description(),
        Some("App storage")
    );

    assert_eq!(
        manifest
            .config()
            .settings()
            .iter()
            .map(|setting| (
                setting.key().as_str(),
                setting.kind(),
                setting.is_required()
            ))
            .collect::<Vec<_>>(),
        [
            ("enabled", SettingKind::Bool, false),
            ("extras", SettingKind::Map, false),
            ("flags", SettingKind::Array, false),
            ("network.endpoint", SettingKind::String, false),
            ("result.limit", SettingKind::Integer, true),
            ("threshold", SettingKind::Float, false),
        ]
    );
    let limit = expect_ok(
        freya_runtime::SettingKey::new("result.limit"),
        "valid setting key",
    );
    let limit = match manifest.config().get(&limit) {
        Some(setting) => setting,
        None => panic!("parsed config schema must expose `result.limit`"),
    };
    assert_eq!(limit.description(), Some("Maximum results"));
}

#[test]
fn minimal_manifest_uses_documented_defaults_and_accepts_crlf_and_comments() {
    let manifest = parse_ok(MINIMAL_MANIFEST, "minimal manifest");
    expect_ok(manifest.validate(), "minimal manifest must validate");
    assert!(manifest.ui().is_none());
    assert!(manifest.provides().is_empty());
    assert!(manifest.requires().is_empty());
    assert!(manifest.optional_requires().is_empty());
    assert!(manifest.capabilities().is_empty());
    assert_eq!(manifest.execution().instances(), InstancePolicy::Single);
    assert!(!manifest.execution().background_allowed());
    assert!(manifest.metadata().is_empty());
    assert!(manifest.declarations().is_empty());
    assert!(manifest.config().is_empty());

    let crlf_source = format!(
        "# leading comment\r\n{}",
        MINIMAL_MANIFEST.replace('\n', "\r\n")
    );
    let crlf = parse_ok(&crlf_source, "minimal manifest with CRLF");
    assert_eq!(crlf, manifest);

    let commented = MINIMAL_MANIFEST.replace(
        "id = \"purrworks.sample\"",
        "id = \"purrworks.sample\" # trailing comment",
    );
    assert_eq!(parse_ok(&commented, "commented manifest"), manifest);

    let empty_arrays = manifest_plus("inject = []\noptional_inject = []\nprovide = []\n");
    let manifest = parse_ok(&empty_arrays, "empty service arrays");
    assert!(manifest.requires().is_empty());
    assert!(manifest.optional_requires().is_empty());
    assert!(manifest.provides().is_empty());
}

#[test]
fn parse_diagnostics_carry_line_column_and_field_context() {
    let error = assert_invalid_contains(
        "schema = \"manifest/v1\"\nunknown = 1\n",
        "unknown root field",
        &["line 2", "column 1", "unknown"],
    );
    assert_eq!(error.code(), RuntimeErrorCode::ManifestInvalid);

    let error = assert_invalid_contains(
        &manifest_with("id", "\"Bad\""),
        "invalid package id",
        &["line 2", "column 6", "field `id`"],
    );
    assert_eq!(error.code(), RuntimeErrorCode::ManifestInvalid);

    let schema_v2 = manifest_with("schema", "\"manifest/v2\"");
    let error = assert_unsupported_contains(
        &schema_v2,
        "unsupported schema version",
        &["line 1", "column 10", "field `schema`", "manifest/v1"],
    );
    assert_eq!(error.code(), RuntimeErrorCode::ManifestUnsupported);

    let missing_id = manifest_with("id", "");
    let error = expect_manifest_error(
        PackageManifest::parse_str(&missing_id),
        RuntimeErrorCode::ManifestInvalid,
        "missing id",
    );
    assert!(
        error.message().contains("missing required field `id`"),
        "missing-field diagnostic lost the field name: {}",
        error.message()
    );

    let syntax = assert_invalid_contains(
        "schema = \"manifest/v1\nid = \"purrworks.sample\"\n",
        "unterminated string",
        &["line 1", "column 10", "unterminated string"],
    );
    assert!(syntax.message().contains("manifest line 1"));
}

#[test]
fn unsupported_schema_api_engine_and_ui_versions_fail_closed() {
    let cases = [
        (
            manifest_with("schema", "\"manifest/v2\""),
            "unsupported schema",
            "schema",
        ),
        (
            manifest_with("api_version", "2"),
            "unsupported api version 2",
            "api_version",
        ),
        (
            manifest_with("api_version", "0"),
            "unsupported api version 0",
            "api_version",
        ),
        (
            manifest_with("api_version", "-1"),
            "unsupported negative api version",
            "api_version",
        ),
        (
            manifest_with("engine", "\"lua5.3\""),
            "unsupported engine",
            "engine",
        ),
        (
            manifest_with("engine", "\"python\""),
            "unknown engine",
            "engine",
        ),
        (
            manifest_plus("ui = \"ui/v2\"\n"),
            "unsupported ui protocol",
            "ui",
        ),
    ];
    for (source, context, field) in cases {
        let error = expect_manifest_error(
            PackageManifest::parse_str(&source),
            RuntimeErrorCode::ManifestUnsupported,
            context,
        );
        assert!(
            error.message().contains(field),
            "{context}: message `{}` must name field `{field}`",
            error.message()
        );
    }

    for (key, value) in [
        ("schema", "1"),
        ("api_version", "\"1\""),
        ("api_version", "true"),
        ("engine", "1"),
        ("ui", "true"),
    ] {
        let source = if key == "ui" {
            manifest_plus(&format!("ui = {value}\n"))
        } else {
            manifest_with(key, value)
        };
        let error = expect_manifest_error(
            PackageManifest::parse_str(&source),
            RuntimeErrorCode::ManifestInvalid,
            "wrong version field type",
        );
        assert!(
            error.message().contains(key),
            "wrong-type diagnostic must name `{key}`: {}",
            error.message()
        );
    }
}

#[test]
fn missing_required_fields_are_rejected_with_field_names() {
    for field in [
        "schema",
        "id",
        "kind",
        "version",
        "api_version",
        "engine",
        "entry",
    ] {
        let source = manifest_with(field, "");
        let error = expect_manifest_error(
            PackageManifest::parse_str(&source),
            RuntimeErrorCode::ManifestInvalid,
            "missing required field",
        );
        let expected = format!("missing required field `{field}`");
        assert!(
            error.message().contains(&expected),
            "diagnostic must contain `{expected}`: {}",
            error.message()
        );
    }

    let empty = expect_manifest_error(
        PackageManifest::parse_str(""),
        RuntimeErrorCode::ManifestInvalid,
        "empty manifest",
    );
    assert!(empty.message().contains("missing required field `schema`"));
}

#[test]
fn unknown_fields_tables_and_syntax_features_fail_closed() {
    let cases: Vec<(&str, String, Vec<&str>)> = vec![
        (
            "unknown root field",
            manifest_plus("extra = \"x\"\n"),
            vec!["unknown field `extra`"],
        ),
        (
            "unknown empty table",
            manifest_plus("[unknown]\n"),
            vec!["unknown table `unknown`"],
        ),
        (
            "unknown capability field",
            manifest_plus("[capabilities]\nfilesystem = true\n"),
            vec!["unknown field `filesystem`", "capabilities"],
        ),
        (
            "unknown execution field",
            manifest_plus("[execution]\npriority = \"low\"\n"),
            vec!["unknown field `priority`", "execution"],
        ),
        (
            "unknown metadata field",
            manifest_plus("[metadata]\nowner = \"x\"\n"),
            vec!["unknown field `owner`", "metadata"],
        ),
        (
            "unknown declarations field",
            manifest_plus("[declarations]\nqueries = []\n"),
            vec!["unknown field `queries`", "declarations"],
        ),
        (
            "unknown config field",
            manifest_plus("[config]\nvalues = []\n"),
            vec!["unknown field `values`", "config"],
        ),
        (
            "unknown declaration entry field",
            manifest_plus(
                "[declarations]\ncommands = [{ name = \"research.run\", handler = \"run\" }]\n",
            ),
            vec!["unknown field `handler`", "declarations.commands"],
        ),
        (
            "unknown setting entry field",
            manifest_plus(
                "[config]\nsettings = [{ key = \"limit\", kind = \"integer\", default = 1 }]\n",
            ),
            vec!["unknown field `default`", "config.settings"],
        ),
        (
            "duplicate root key",
            manifest_plus("id = \"purrworks.other\"\n"),
            vec!["duplicate key `id`"],
        ),
        (
            "duplicate table header",
            manifest_plus("[capabilities]\n[capabilities]\n"),
            vec!["duplicate table `capabilities`"],
        ),
        (
            "duplicate table key",
            manifest_plus("[capabilities]\nmodel = true\nmodel = false\n"),
            vec!["duplicate key `model`"],
        ),
        (
            "duplicate inline key",
            manifest_plus("[config]\nsettings = [{ key = \"a\", key = \"b\", kind = \"bool\" }]\n"),
            vec!["duplicate key `key`", "inline table"],
        ),
        (
            "literal string",
            manifest_with("id", "'purrworks.sample'"),
            vec!["literal strings are not supported"],
        ),
        (
            "multiline string",
            manifest_with("id", "\"\"\"purrworks.sample\"\"\""),
            vec!["multiline strings are not supported"],
        ),
        (
            "unsupported escape",
            manifest_with("id", "\"bad\\q\""),
            vec!["unsupported string escape"],
        ),
        (
            "floating point value",
            manifest_with("api_version", "1.5"),
            vec!["floating point values are not supported"],
        ),
        (
            "leading zero integer",
            manifest_with("api_version", "01"),
            vec!["leading zeros are not allowed"],
        ),
        (
            "integer overflow",
            manifest_with("api_version", "999999999999999999999999999"),
            vec!["integer is out of range"],
        ),
        (
            "array-of-tables header",
            manifest_plus("[[capabilities]]\n"),
            vec!["array-of-tables headers are not supported"],
        ),
        (
            "nested table header",
            manifest_plus("[capabilities.extra]\n"),
            vec!["expected `]` to close the table header"],
        ),
        (
            "trailing comma inline table",
            manifest_plus("[config]\nsettings = [{ key = \"a\", kind = \"bool\", }]\n"),
            vec!["trailing comma is not allowed in an inline table"],
        ),
        (
            "multiline inline table",
            manifest_plus("[config]\nsettings = [{\nkey = \"a\", kind = \"bool\" }]\n"),
            vec!["inline tables must stay on one line"],
        ),
        (
            "uppercase key",
            manifest_plus("ID = \"x\"\n"),
            vec!["invalid key start"],
        ),
        (
            "unquoted value",
            manifest_with("kind", "app"),
            vec!["expected a string, integer, boolean, array or inline table"],
        ),
        (
            "bare carriage return",
            "schema = \"manifest/v1\"\rid = \"purrworks.sample\"\r".to_owned(),
            vec!["bare carriage return"],
        ),
        (
            "unterminated array",
            manifest_with("entry", "\"host/init.lua\"\ninject = [\"llm\""),
            vec!["unterminated array"],
        ),
        (
            "wrong array delimiter",
            manifest_plus("inject = [\"llm\" \"search\"]\n"),
            vec!["expected `,` or `]` in array"],
        ),
        (
            "unicode key",
            manifest_plus("研究 = \"x\"\n"),
            vec!["invalid key start"],
        ),
    ];
    for (context, source, fragments) in cases {
        assert_invalid_contains(&source, context, &fragments);
    }
}

#[test]
fn manifests_cannot_request_a_host_trusted_lua_realm() {
    let error = assert_invalid_contains(
        &manifest_plus("trust = \"host_trusted\"\n"),
        "root trust field",
        &["unknown field `trust`"],
    );
    assert!(error.message().contains("trust"));

    let _trust_table = assert_invalid_contains(
        &manifest_plus("[trust]\nmode = \"host_trusted\"\n"),
        "trust table",
        &["unknown table `trust`"],
    );

    let _execution_trust = assert_invalid_contains(
        &manifest_plus("[execution]\ntrust = \"host_trusted\"\n"),
        "execution trust field",
        &["unknown field `trust`", "execution"],
    );
}

#[test]
fn invalid_identities_kinds_and_services_are_rejected() {
    for value in [
        "\"Upper\"",
        "\"a/b\"",
        "\"a..b\"",
        "\"-edge\"",
        "\"研究\"",
        "\"\"",
    ] {
        let error = assert_invalid_contains(
            &manifest_with("id", value),
            "invalid package id",
            &["field `id`"],
        );
        assert!(error.message().contains("id"));
    }
    let overlong_id = format!(
        "\"{}\"",
        "a".repeat(freya_runtime::PackageId::MAX_BYTES + 1)
    );
    assert_invalid_contains(
        &manifest_with("id", &overlong_id),
        "overlong package id",
        &["field `id`"],
    );

    for value in ["\"1 0\"", "\"\"", "\"版本\""] {
        assert_invalid_contains(
            &manifest_with("version", value),
            "invalid package version",
            &["field `version`"],
        );
    }

    for value in ["\"bundle\"", "\"APP\"", "\"\"", "1"] {
        assert_invalid_contains(
            &manifest_with("kind", value),
            "invalid package kind",
            &["field `kind`"],
        );
    }

    for (field, value) in [
        ("inject", "[\"LLM\"]"),
        ("provide", "[\"svc/name\"]"),
        ("optional_inject", "[\"svc..name\"]"),
    ] {
        assert_invalid_contains(
            &manifest_plus(&format!("{field} = {value}\n")),
            "invalid service name",
            &[field],
        );
    }

    for field in ["inject", "optional_inject", "provide"] {
        let source = manifest_plus(&format!("{field} = [\"service\", \"service\"]\n"));
        let error = assert_invalid_contains(
            &source,
            "duplicate service name",
            &[field, "duplicate service name `service`"],
        );
        assert!(error.message().contains("line "));
    }

    assert_invalid_contains(
        &manifest_plus("inject = [\"search\"]\noptional_inject = [\"search\"]\n"),
        "optional_inject overlaps inject",
        &["service `search` must not also be declared in `inject`"],
    );

    let provided_and_injected = parse_ok(
        &manifest_plus("inject = [\"storage\"]\nprovide = [\"storage\"]\n"),
        "a provided service name may also be injected",
    );
    assert_eq!(
        provided_and_injected
            .provides()
            .iter()
            .map(|name| name.as_str())
            .collect::<Vec<_>>(),
        ["storage"]
    );
    assert_eq!(
        provided_and_injected
            .requires()
            .iter()
            .map(|name| name.as_str())
            .collect::<Vec<_>>(),
        ["storage"]
    );
}

#[test]
fn ui_declarations_validate_protocol_slots_and_kind_policy() {
    let app_all_slots = parse_ok(FULL_MANIFEST, "app with all slots");
    let ui = match app_all_slots.ui() {
        Some(ui) => ui,
        None => panic!("app manifest must expose ui declaration"),
    };
    assert!(ui.declares_slot(UiSlot::Main));
    assert!(ui.declares_slot(UiSlot::Sidebar));
    assert_eq!(ui.protocol_version().as_str(), "ui/v1");

    let ui_without_slots = manifest_plus("ui = \"ui/v1\"\n");
    let manifest = parse_ok(&ui_without_slots, "ui declaration without slots");
    let ui = match manifest.ui() {
        Some(ui) => ui,
        None => panic!("ui declaration must be preserved"),
    };
    assert!(ui.slots().is_empty());

    let slots_without_ui = manifest_plus("ui_slots = [\"main\"]\n");
    assert_invalid_contains(
        &slots_without_ui,
        "slots without ui",
        &["field `ui_slots` requires field `ui`"],
    );

    for (source, context, fragment) in [
        (
            manifest_plus("ui = \"ui/v1\"\nui_slots = [\"popup\"]\n"),
            "unknown slot",
            "unknown ui slot `popup`",
        ),
        (
            manifest_plus("ui = \"ui/v1\"\nui_slots = [\"main\", \"main\"]\n"),
            "duplicate slot",
            "duplicate ui slot `main`",
        ),
        (
            manifest_plus("ui = \"ui/v1\"\nui_slots = \"main\"\n"),
            "wrong ui_slots type",
            "field `ui_slots` must be an array",
        ),
        (
            manifest_plus("ui = \"ui/v1\"\nui_slots = [\"main\", 1]\n"),
            "wrong slot entry type",
            "field `ui_slots[1]` must be a string",
        ),
    ] {
        assert_invalid_contains(&source, context, &[fragment]);
    }

    for kind in ["plugin", "skill"] {
        let allowed_source = format!(
            "{}ui = \"ui/v1\"\nui_slots = [\"sidebar\", \"panel\", \"status\"]\n",
            manifest_with("kind", &format!("\"{kind}\""))
        );
        let manifest = parse_ok(&allowed_source, "non-app allowed slots");
        assert_eq!(manifest.kind().as_str(), kind);
        let slots = match manifest.ui() {
            Some(ui) => ui.slots().to_vec(),
            None => panic!("non-app ui declaration must be preserved"),
        };
        assert_eq!(slots, [UiSlot::Sidebar, UiSlot::Panel, UiSlot::Status]);

        let main_source = format!(
            "{}ui = \"ui/v1\"\nui_slots = [\"main\"]\n",
            manifest_with("kind", &format!("\"{kind}\""))
        );
        let error = assert_invalid_contains(
            &main_source,
            "non-app main slot",
            &["field `ui_slots`", "may not declare ui slot `main`", kind],
        );
        assert_eq!(error.code(), RuntimeErrorCode::ManifestInvalid);
    }
}

#[test]
fn capability_declarations_parse_as_requests_only() {
    let source = manifest_plus(
        r#"[capabilities]
storage = "instance"
network = ["api.example.com", "cdn.example.com"]
process = true
local_asset = true
model = true
tool_call = true
"#,
    );
    let manifest = parse_ok(&source, "full capability declaration");
    let expected = [
        CapabilityRequest::Storage(StorageScope::Instance),
        CapabilityRequest::Network(expect_ok(
            NetworkHost::new("api.example.com"),
            "valid network host",
        )),
        CapabilityRequest::Network(expect_ok(
            NetworkHost::new("cdn.example.com"),
            "valid network host",
        )),
        CapabilityRequest::Process,
        CapabilityRequest::LocalAsset,
        CapabilityRequest::Model,
        CapabilityRequest::ToolCall,
    ];
    assert_eq!(manifest.capabilities().requests(), expected);
    assert_eq!(manifest.capabilities().version().as_str(), "capability/v1");

    let false_flags = parse_ok(
        &manifest_plus(
            "[capabilities]\nprocess = false\nlocal_asset = false\nmodel = false\ntool_call = false\n",
        ),
        "false capability flags",
    );
    assert!(false_flags.capabilities().is_empty());

    let empty_table = parse_ok(
        &manifest_plus("[capabilities]\n"),
        "empty capabilities table",
    );
    assert!(empty_table.capabilities().is_empty());

    let errors = [
        (
            "[capabilities]\nstorage = \"global\"\n",
            vec!["capabilities.storage", "unknown storage scope"],
        ),
        (
            "[capabilities]\nstorage = \"APP\"\n",
            vec!["capabilities.storage", "unknown storage scope"],
        ),
        (
            "[capabilities]\nstorage = true\n",
            vec!["capabilities.storage", "must be a string"],
        ),
        (
            "[capabilities]\nnetwork = \"api.example.com\"\n",
            vec!["capabilities.network", "must be an array"],
        ),
        (
            "[capabilities]\nnetwork = [\"https://api.example.com\"]\n",
            vec![
                "capabilities.network[0]",
                "not a valid lowercase exact network host",
            ],
        ),
        (
            "[capabilities]\nnetwork = [\"API.EXAMPLE.COM\"]\n",
            vec!["capabilities.network[0]"],
        ),
        (
            "[capabilities]\nnetwork = [\"api.example.com:443\"]\n",
            vec!["capabilities.network[0]"],
        ),
        (
            "[capabilities]\nnetwork = [\"*.example.com\"]\n",
            vec!["capabilities.network[0]"],
        ),
        (
            "[capabilities]\nnetwork = [\"api.example.com\", \"api.example.com\"]\n",
            vec!["capabilities.network[1]", "duplicate network host"],
        ),
        (
            "[capabilities]\nprocess = \"true\"\n",
            vec!["capabilities.process", "must be a boolean"],
        ),
        (
            "[capabilities]\ngrants = [\"model\"]\n",
            vec!["unknown field `grants`", "capabilities"],
        ),
    ];
    for (extra, fragments) in errors {
        assert_invalid_contains(
            &manifest_plus(extra),
            "invalid capability declaration",
            &fragments,
        );
    }
}

#[test]
fn execution_policy_respects_package_kind() {
    let app_source = manifest_plus("[execution]\ninstances = \"single\"\nbackground = false\n");
    let app = parse_ok(&app_source, "app execution policy");
    assert_eq!(app.execution().instances(), InstancePolicy::Single);
    assert!(!app.execution().background_allowed());
    expect_ok(app.validate(), "app execution policy must validate");

    let app_multiple = parse_ok(
        &manifest_plus("[execution]\ninstances = \"multiple\"\nbackground = true\n"),
        "app multiple instances",
    );
    assert_eq!(
        app_multiple.execution().instances(),
        InstancePolicy::Multiple
    );
    assert!(app_multiple.execution().background_allowed());

    let empty_section = parse_ok(&manifest_plus("[execution]\n"), "empty execution section");
    assert_eq!(
        empty_section.execution().instances(),
        InstancePolicy::Single
    );
    assert!(!empty_section.execution().background_allowed());

    for (value, context, fragment) in [
        (
            "\"triple\"",
            "invalid instance policy",
            "unknown instance policy `triple`",
        ),
        ("1", "wrong instance policy type", "must be a string"),
    ] {
        assert_invalid_contains(
            &manifest_plus(&format!("[execution]\ninstances = {value}\n")),
            context,
            &["execution.instances", fragment],
        );
    }
    assert_invalid_contains(
        &manifest_plus("[execution]\nbackground = \"yes\"\n"),
        "wrong background type",
        &["execution.background", "must be a boolean"],
    );

    for kind in ["plugin", "skill"] {
        let plugin_background = format!(
            "{}[execution]\nbackground = true\n",
            manifest_with("kind", &format!("\"{kind}\""))
        );
        let manifest = parse_ok(&plugin_background, "non-app background policy");
        assert_eq!(manifest.kind().as_str(), kind);
        assert_eq!(manifest.execution().instances(), InstancePolicy::Single);
        assert!(manifest.execution().background_allowed());
        expect_ok(
            manifest.validate(),
            "non-app background policy must validate",
        );
    }

    for kind in ["plugin", "skill"] {
        for value in ["\"single\"", "\"multiple\""] {
            let source = format!(
                "{}[execution]\ninstances = {value}\n",
                manifest_with("kind", &format!("\"{kind}\""))
            );
            let error = assert_invalid_contains(
                &source,
                "explicit instance policy on non-app",
                &[
                    "execution.instances",
                    "may not declare an instance policy",
                    kind,
                ],
            );
            assert_eq!(error.code(), RuntimeErrorCode::ManifestInvalid);
        }
    }
}

#[test]
fn metadata_declarations_and_config_schema_validate_bounds_and_uniqueness() {
    let metadata = parse_ok(
        &manifest_plus("[metadata]\ntitle = \"Research\"\ndescription = \"Workspace\"\n"),
        "valid metadata",
    );
    assert_eq!(metadata.metadata().title(), Some("Research"));
    assert_eq!(metadata.metadata().description(), Some("Workspace"));
    let empty_metadata = parse_ok(&manifest_plus("[metadata]\n"), "empty metadata section");
    assert!(empty_metadata.metadata().is_empty());

    let overlong_title = "t".repeat(freya_runtime::PackageMetadata::MAX_TITLE_BYTES + 1);
    let overlong_description =
        "d".repeat(freya_runtime::PackageMetadata::MAX_DESCRIPTION_BYTES + 1);
    let metadata_errors = [
        (
            "[metadata]\ntitle = \"\"\n".to_owned(),
            "empty title",
            "metadata.title",
        ),
        (
            "[metadata]\ntitle = \"   \"\n".to_owned(),
            "whitespace title",
            "metadata.title",
        ),
        (
            "[metadata]\ntitle = \"bad\\nline\"\n".to_owned(),
            "control character title",
            "metadata.title",
        ),
        (
            format!("[metadata]\ntitle = \"{overlong_title}\"\n"),
            "overlong title",
            "metadata.title",
        ),
        (
            format!("[metadata]\ndescription = \"{overlong_description}\"\n"),
            "overlong description",
            "metadata.description",
        ),
        (
            "[metadata]\ntitle = 1\n".to_owned(),
            "wrong title type",
            "metadata.title",
        ),
    ];
    for (extra, context, fragment) in metadata_errors {
        assert_invalid_contains(&manifest_plus(&extra), context, &[fragment]);
    }

    let declarations_source = manifest_plus(
        r#"[declarations]
commands = [{ name = "research.run", description = "Run" }]
events = [{ name = "research.done" }]
services = [{ name = "storage", description = "Storage" }]
"#,
    );
    let declarations = parse_ok(&declarations_source, "valid declarations");
    assert_eq!(
        declarations.declarations().commands()[0].name(),
        "research.run"
    );
    assert_eq!(
        declarations.declarations().events()[0].name(),
        "research.done"
    );
    assert_eq!(declarations.declarations().services()[0].name(), "storage");

    let same_name_across_lists = manifest_plus(
        "[declarations]\ncommands = [{ name = \"shared\" }]\nevents = [{ name = \"shared\" }]\n",
    );
    let manifest = parse_ok(&same_name_across_lists, "same name in distinct lists");
    assert_eq!(manifest.declarations().commands()[0].name(), "shared");
    assert_eq!(manifest.declarations().events()[0].name(), "shared");

    for list in ["commands", "events", "services"] {
        let duplicate = manifest_plus(&format!(
            "[declarations]\n{list} = [{{ name = \"dup\" }}, {{ name = \"dup\" }}]\n"
        ));
        assert_invalid_contains(
            &duplicate,
            "duplicate declared name",
            &[&format!("declarations.{list}"), "duplicate name `dup`"],
        );
    }
    for (extra, context, fragment) in [
        (
            "[declarations]\ncommands = [{}]\n",
            "missing declared name",
            "missing required field `name`",
        ),
        (
            "[declarations]\ncommands = [{ name = 1 }]\n",
            "wrong declared name type",
            "declarations.commands[0].name",
        ),
        (
            "[declarations]\ncommands = [{ name = \"Bad.Name\" }]\n",
            "invalid declared name",
            "declarations.commands[0]",
        ),
        (
            "[declarations]\ncommands = [{ name = \"research.run\", description = \"\" }]\n",
            "empty declaration description",
            "declarations.commands[0]",
        ),
        (
            "[declarations]\ncommands = \"research.run\"\n",
            "declarations not array",
            "declarations.commands",
        ),
    ] {
        assert_invalid_contains(&manifest_plus(extra), context, &[fragment]);
    }

    let config_source = manifest_plus(
        r#"[config]
settings = [
  { key = "limit", kind = "integer", required = true, description = "Maximum" },
  { key = "flags", kind = "array" },
  { key = "extras", kind = "map" },
  { key = "enabled", kind = "bool" },
  { key = "threshold", kind = "float" },
  { key = "endpoint", kind = "string" },
]
"#,
    );
    let config = parse_ok(&config_source, "valid config schema");
    assert_eq!(config.config().settings().len(), 6);
    let limit_key = expect_ok(freya_runtime::SettingKey::new("limit"), "valid setting key");
    let limit = match config.config().get(&limit_key) {
        Some(setting) => setting,
        None => panic!("config schema must contain `limit`"),
    };
    assert_eq!(limit.kind(), SettingKind::Integer);
    assert!(limit.is_required());
    assert_eq!(limit.description(), Some("Maximum"));

    let empty_config = parse_ok(&manifest_plus("[config]\n"), "empty config section");
    assert!(empty_config.config().is_empty());
    let empty_settings = parse_ok(
        &manifest_plus("[config]\nsettings = []\n"),
        "empty config settings",
    );
    assert!(empty_settings.config().is_empty());

    for (extra, context, fragment) in [
        (
            "[config]\nsettings = [{ key = \"dup\", kind = \"bool\" }, { key = \"dup\", kind = \"string\" }]\n",
            "duplicate setting key",
            "duplicate setting key `dup`",
        ),
        (
            "[config]\nsettings = [{ kind = \"bool\" }]\n",
            "missing setting key",
            "missing required field `key`",
        ),
        (
            "[config]\nsettings = [{ key = \"limit\" }]\n",
            "missing setting kind",
            "missing required field `kind`",
        ),
        (
            "[config]\nsettings = [{ key = \"limit\", kind = \"object\" }]\n",
            "unknown setting kind",
            "unknown setting kind `object`",
        ),
        (
            "[config]\nsettings = [{ key = \"Bad.Key\", kind = \"bool\" }]\n",
            "invalid setting key",
            "config.settings[0].key",
        ),
        (
            "[config]\nsettings = [{ key = \"limit\", kind = \"bool\", required = \"yes\" }]\n",
            "wrong required type",
            "config.settings[0].required",
        ),
        (
            "[config]\nsettings = [{ key = \"limit\", kind = \"bool\", description = \"\" }]\n",
            "empty setting description",
            "config.settings[0]",
        ),
        (
            "[config]\nsettings = [\"limit\"]\n",
            "setting entry not inline table",
            "config.settings[0]",
        ),
    ] {
        assert_invalid_contains(&manifest_plus(extra), context, &[fragment]);
    }
}

#[test]
fn entry_paths_validate_relative_shape_and_confinement() {
    for value in ["host/init.lua", "main.lua", "a/b/c.lua", "dir/my file.lua"] {
        let path = expect_ok(EntryPath::new(value), "valid entry path shape");
        expect_ok(path.validate_relative(), "valid relative entry path");
    }

    for value in [
        "../escape.lua",
        "host/../escape.lua",
        "a/b/..",
        "/absolute.lua",
        "\\absolute.lua",
        "C:/drive.lua",
        "c:\\drive.lua",
    ] {
        let path = expect_ok(EntryPath::new(value), "entry path shape accepted");
        expect_manifest_error(
            path.validate_relative(),
            RuntimeErrorCode::ManifestPathEscape,
            "escaping entry path",
        );
    }

    for value in [
        "host//init.lua",
        "./init.lua",
        "host/./init.lua",
        "host/init.lua/",
        "host\\init.lua",
        "host/a:b.lua",
        " host/init.lua",
        "host/init.lua ",
        "host/ /init.lua",
    ] {
        let path = expect_ok(EntryPath::new(value), "entry path shape accepted");
        expect_manifest_error(
            path.validate_relative(),
            RuntimeErrorCode::ManifestInvalid,
            "invalid relative entry path",
        );
    }

    for (value, code, context) in [
        (
            r#""../escape.lua""#,
            RuntimeErrorCode::ManifestPathEscape,
            "manifest traversal entry",
        ),
        (
            r#""host/../escape.lua""#,
            RuntimeErrorCode::ManifestPathEscape,
            "manifest nested traversal entry",
        ),
        (
            r#""/absolute.lua""#,
            RuntimeErrorCode::ManifestPathEscape,
            "manifest absolute entry",
        ),
        (
            r#""C:/drive.lua""#,
            RuntimeErrorCode::ManifestPathEscape,
            "manifest drive entry",
        ),
        (
            r#""host\\init.lua""#,
            RuntimeErrorCode::ManifestInvalid,
            "manifest backslash entry",
        ),
        (
            r#""host//init.lua""#,
            RuntimeErrorCode::ManifestInvalid,
            "manifest empty component entry",
        ),
        (
            r#""./init.lua""#,
            RuntimeErrorCode::ManifestInvalid,
            "manifest dot component entry",
        ),
        (
            r#""host\ninit.lua""#,
            RuntimeErrorCode::ManifestInvalid,
            "manifest control entry",
        ),
        (
            "\"\"",
            RuntimeErrorCode::ManifestInvalid,
            "manifest empty entry",
        ),
    ] {
        let source = manifest_with("entry", value);
        let error = expect_manifest_error(PackageManifest::parse_str(&source), code, context);
        assert!(
            error.message().contains("field `entry`"),
            "{context}: diagnostic must name entry field: {}",
            error.message()
        );
        assert!(
            error.message().contains("line 7"),
            "{context}: diagnostic must carry line 7: {}",
            error.message()
        );
    }
}

static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

struct TestDirectory {
    path: PathBuf,
}

impl TestDirectory {
    fn new(label: &str) -> Self {
        let counter = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "freya-runtime-manifest-{label}-{}-{counter}",
            std::process::id()
        ));
        expect_ok(fs::create_dir_all(&path), "create test directory");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn write_file(path: &Path, contents: &[u8]) {
    expect_ok(fs::write(path, contents), "write test file");
}

#[test]
fn entry_path_resolution_confines_files_to_the_package_root() {
    let directory = TestDirectory::new("resolve");
    let root = directory.path();
    let host = root.join("host");
    expect_ok(fs::create_dir_all(&host), "create nested package directory");
    let init = host.join("init.lua");
    write_file(
        &init,
        b"-- entry code is never executed by parsing or resolution\n",
    );
    let canonical_root = expect_ok(fs::canonicalize(root), "canonical package root");
    let canonical_init = expect_ok(fs::canonicalize(&init), "canonical entry path");

    let entry = expect_ok(EntryPath::new("host/init.lua"), "valid entry path");
    let resolved = expect_ok(entry.resolve_under(root), "confined entry path");
    assert_eq!(resolved.as_path(), canonical_init);
    assert!(resolved.as_path().starts_with(&canonical_root));
    assert!(resolved.as_path().is_file());

    let manifest = parse_ok(MINIMAL_MANIFEST, "minimal manifest");
    let manifest_resolved = expect_ok(manifest.resolve_entry(root), "manifest entry resolution");
    assert_eq!(manifest_resolved, resolved);

    let unresolved_manifest = manifest_with("entry", "\"missing/init.lua\"");
    let parsed = parse_ok(
        &unresolved_manifest,
        "manifest parsing does not resolve or read the entry file",
    );
    let error = expect_manifest_error(
        parsed.resolve_entry(root),
        RuntimeErrorCode::ManifestInvalid,
        "missing entry file",
    );
    assert!(
        error.message().contains("missing/init.lua"),
        "missing entry diagnostic must name the entry: {}",
        error.message()
    );

    let missing_root = root.join("absent-root");
    expect_manifest_error(
        entry.resolve_under(&missing_root),
        RuntimeErrorCode::ManifestInvalid,
        "missing package root",
    );

    let file_root = root.join("host").join("init.lua");
    let error = expect_manifest_error(
        entry.resolve_under(&file_root),
        RuntimeErrorCode::ManifestInvalid,
        "package root is a file",
    );
    assert!(
        error.message().contains("not a directory"),
        "file-root diagnostic: {}",
        error.message()
    );

    let entry_directory = expect_ok(EntryPath::new("host"), "directory entry shape");
    let error = expect_manifest_error(
        entry_directory.resolve_under(root),
        RuntimeErrorCode::ManifestInvalid,
        "entry is a directory",
    );
    assert!(
        error.message().contains("regular file"),
        "directory-entry diagnostic: {}",
        error.message()
    );
}

#[cfg(unix)]
#[test]
fn entry_path_resolution_rejects_symlink_escapes() {
    use std::os::unix::fs::symlink;

    let directory = TestDirectory::new("symlink");
    let root = directory.path().join("package");
    let outside = directory.path().join("outside");
    expect_ok(fs::create_dir_all(&root), "create package root");
    expect_ok(fs::create_dir_all(&outside), "create outside directory");
    write_file(&outside.join("init.lua"), b"return {}\n");
    write_file(&outside.join("escape.lua"), b"return {}\n");
    write_file(&root.join("inside.lua"), b"return {}\n");

    let escape_file = root.join("escape.lua");
    expect_ok(
        symlink(outside.join("escape.lua"), &escape_file),
        "symlink escape file",
    );
    let entry = expect_ok(EntryPath::new("escape.lua"), "entry shape");
    let error = expect_manifest_error(
        entry.resolve_under(&root),
        RuntimeErrorCode::ManifestPathEscape,
        "symlink file escape",
    );
    assert!(
        error.message().contains("outside package root"),
        "symlink escape diagnostic: {}",
        error.message()
    );

    let linked_directory = root.join("linked");
    expect_ok(
        symlink(&outside, &linked_directory),
        "symlink to outside directory",
    );
    let nested = expect_ok(EntryPath::new("linked/init.lua"), "nested entry shape");
    expect_manifest_error(
        nested.resolve_under(&root),
        RuntimeErrorCode::ManifestPathEscape,
        "nested symlink directory escape",
    );

    let internal_link = root.join("alias.lua");
    expect_ok(
        symlink(root.join("inside.lua"), &internal_link),
        "internal symlink",
    );
    let internal = expect_ok(EntryPath::new("alias.lua"), "internal symlink entry shape");
    let resolved = expect_ok(
        internal.resolve_under(&root),
        "internal symlink confined to root",
    );
    let canonical_root = expect_ok(fs::canonicalize(&root), "canonical root");
    assert!(resolved.as_path().starts_with(&canonical_root));
}

#[test]
fn parse_file_reads_bounded_utf8_manifest_and_preserves_codes() {
    let directory = TestDirectory::new("file");
    let root = directory.path();
    let manifest_path = root.join("app.toml");
    write_file(&manifest_path, MINIMAL_MANIFEST.as_bytes());
    let parsed = expect_ok(
        PackageManifest::parse_file(&manifest_path),
        "parse manifest file",
    );
    assert_eq!(parsed, parse_ok(MINIMAL_MANIFEST, "minimal manifest"));

    let missing = root.join("missing.toml");
    let error = expect_manifest_error(
        PackageManifest::parse_file(&missing),
        RuntimeErrorCode::ManifestInvalid,
        "missing manifest file",
    );
    assert!(
        error.message().contains("cannot open manifest"),
        "missing-file diagnostic: {}",
        error.message()
    );

    let invalid_utf8 = root.join("invalid-utf8.toml");
    write_file(&invalid_utf8, &[0xFF, 0xFE, 0x00]);
    let error = expect_manifest_error(
        PackageManifest::parse_file(&invalid_utf8),
        RuntimeErrorCode::ManifestInvalid,
        "non-utf8 manifest file",
    );
    assert!(
        error.message().contains("UTF-8"),
        "non-utf8 diagnostic: {}",
        error.message()
    );

    let oversized = root.join("oversized.toml");
    let oversized_bytes = "c".repeat(PackageManifest::MAX_MANIFEST_BYTES + 1);
    write_file(&oversized, oversized_bytes.as_bytes());
    let error = expect_manifest_error(
        PackageManifest::parse_file(&oversized),
        RuntimeErrorCode::ManifestInvalid,
        "oversized manifest file",
    );
    assert!(
        error.message().contains("byte limit"),
        "oversized diagnostic: {}",
        error.message()
    );

    let unsupported_path = root.join("unsupported.toml");
    let unsupported_source = manifest_with("schema", "\"manifest/v2\"");
    write_file(&unsupported_path, unsupported_source.as_bytes());
    let error = expect_manifest_error(
        PackageManifest::parse_file(&unsupported_path),
        RuntimeErrorCode::ManifestUnsupported,
        "unsupported manifest file",
    );
    assert!(
        error.message().contains("manifest/v2"),
        "unsupported file diagnostic: {}",
        error.message()
    );
    assert!(
        error.message().contains("line 1"),
        "file diagnostic must retain line: {}",
        error.message()
    );
    assert!(
        error.message().contains("unsupported.toml"),
        "file diagnostic must include path: {}",
        error.message()
    );
}

#[test]
fn parsing_and_resolution_never_execute_package_code() {
    let directory = TestDirectory::new("no-exec");
    let root = directory.path();
    expect_ok(
        fs::create_dir_all(root.join("host")),
        "create host directory",
    );
    let sentinel = root.join("executed.sentinel");
    let lua_source = format!(
        "local file = io.open('{}', 'w')\nif file then file:write('ran') file:close() end\nerror('package code must not run')\n",
        sentinel.display()
    );
    write_file(&root.join("host").join("init.lua"), lua_source.as_bytes());
    let manifest_path = root.join("app.toml");
    write_file(&manifest_path, MINIMAL_MANIFEST.as_bytes());

    let manifest = expect_ok(
        PackageManifest::parse_file(&manifest_path),
        "parse manifest without executing code",
    );
    let resolved = expect_ok(
        manifest.resolve_entry(root),
        "resolve entry without executing code",
    );
    assert_eq!(
        resolved,
        expect_ok(
            manifest.entry().resolve_under(root),
            "entry resolution must match"
        )
    );
    assert!(
        !sentinel.exists(),
        "parser or resolver executed package code"
    );
}

#[test]
fn deeply_nested_manifest_values_fail_closed_without_stack_overflow() {
    for (label, value) in [
        (
            "nested array",
            format!("{}1{}", "[".repeat(17), "]".repeat(17)),
        ),
        (
            "nested inline table",
            format!("{}1{}", "{ key = ".repeat(17), "}".repeat(17)),
        ),
    ] {
        let source = format!("{MINIMAL_MANIFEST}value = {value}\n");
        let error = assert_invalid_contains(&source, label, &["nesting", "line 8", "column"]);
        assert!(
            error.message().contains("manifest line 8"),
            "{label}: diagnostic must carry the source position: {}",
            error.message()
        );
    }

    let huge = format!("{MINIMAL_MANIFEST}value = {}\n", "[".repeat(30_000));
    assert!(
        huge.len() <= PackageManifest::MAX_MANIFEST_BYTES,
        "the deep test manifest must fit the 64 KiB text bound"
    );
    let error = assert_invalid_contains(&huge, "very deep array", &["nesting", "line 8"]);
    assert!(
        error.message().contains("manifest line 8"),
        "the deep diagnostic must carry the source position: {}",
        error.message()
    );
}

#[test]
fn resolved_entry_path_exposes_only_confined_path() {
    let directory = TestDirectory::new("resolved-type");
    let root = directory.path();
    write_file(&root.join("init.lua"), b"return {}\n");
    let entry = expect_ok(EntryPath::new("init.lua"), "entry shape");
    let resolved: ResolvedEntryPath = expect_ok(entry.resolve_under(root), "resolve entry");
    let canonical_root = expect_ok(fs::canonicalize(root), "canonical root");
    assert!(resolved.as_path().is_absolute());
    assert!(resolved.as_path().starts_with(canonical_root));
}
