//! Host Trusted trust-mode policy, host-selected opt-in, fail-closed
//! configuration and per-realm isolation tests.

mod common;

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use freya_lua_host::{
    CallContext, HostValue, LuaHost, LuaHostErrorCode, PackageSource, RealmLimits, RealmTrustMode,
};

use common::{block_on, expect_err, expect_ok, test_dispatcher};

const TRUST_PROBE_ENTRY: &str = r#"
local assignment_ok = pcall(function()
    freya.trust_mode = "host_trusted"
end)
freya.app.command("probe", function()
    return {
        io_available = io ~= nil,
        os_available = os ~= nil,
        package_available = package ~= nil,
        load_available = load ~= nil,
        dofile_available = dofile ~= nil,
        coroutine_available = coroutine ~= nil,
        debug_available = debug ~= nil,
        freya_trusted_selector = freya.trust_mode ~= nil,
        assignment_ok = assignment_ok,
    }
end)
"#;

fn probe_doors(host: &LuaHost) -> HostValue {
    let realm = expect_ok(host.start_realm());
    let registrations = expect_ok(block_on(realm.load(
        &PackageSource::inline(TRUST_PROBE_ENTRY, "@test/trust/probe.lua"),
        CallContext::new(),
    )));
    let callback = match registrations.commands.first() {
        Some(registration) => registration.callback,
        None => panic!("the trust probe package did not register its command"),
    };
    let value = expect_ok(block_on(realm.call_callback(
        callback,
        HostValue::Null,
        CallContext::new(),
    )));
    realm.shutdown();
    value
}

fn assert_boolean(value: &HostValue, key: &str, expected: bool, context: &str) {
    assert_eq!(
        value.get(key),
        Some(&HostValue::Bool(expected)),
        "{context}: unexpected `{key}` in {value:?}"
    );
}

struct TempLuaFile {
    path: PathBuf,
}

impl TempLuaFile {
    fn new() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "freya-host-trusted-{}-{nanos}.lua",
            std::process::id()
        ));
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempLuaFile {
    fn drop(&mut self) {
        let _removed = std::fs::remove_file(&self.path);
    }
}

#[test]
fn a_default_host_starts_app_managed_realms_with_ambient_doors_hidden() {
    let host = LuaHost::new(test_dispatcher());
    assert_eq!(host.trust_mode(), RealmTrustMode::AppManaged);
    let realm = expect_ok(host.start_realm());
    assert_eq!(realm.trust_mode(), RealmTrustMode::AppManaged);
    let value = expect_ok(block_on(realm.eval(
        r#"
        local names = {
            "io", "os", "debug", "package", "load", "loadfile", "dofile",
            "collectgarbage", "print", "coroutine"
        }
        local hidden = {}
        for _, name in ipairs(names) do
            hidden[name] = _G[name] == nil
        end
        hidden.require_type = type(require)
        hidden.require_readonly = not pcall(function()
            require = nil
        end)
        return hidden
        "#,
        "@test/trust/default-doors",
        CallContext::new(),
    )));
    for name in [
        "io",
        "os",
        "debug",
        "package",
        "load",
        "loadfile",
        "dofile",
        "collectgarbage",
        "print",
        "coroutine",
    ] {
        assert_boolean(&value, name, true, "default App Managed realm");
    }
    assert_eq!(
        value.get("require_type"),
        Some(&HostValue::String("function".to_owned())),
        "App Managed realms expose the host-provided require: {value:?}"
    );
    assert_boolean(
        &value,
        "require_readonly",
        true,
        "default App Managed realm",
    );
    realm.shutdown();
}

#[test]
fn an_explicit_host_trusted_host_exposes_the_documented_standard_libraries() {
    let host = expect_ok(LuaHost::with_trust_mode(
        test_dispatcher(),
        RealmTrustMode::HostTrusted,
    ));
    assert_eq!(host.trust_mode(), RealmTrustMode::HostTrusted);
    let realm = expect_ok(host.start_realm());
    assert_eq!(realm.trust_mode(), RealmTrustMode::HostTrusted);

    let kinds = expect_ok(block_on(realm.eval(
        r#"
        return {
            io = type(io),
            os = type(os),
            package = type(package),
            coroutine = type(coroutine),
            table = type(table),
            string = type(string),
            math = type(math),
            utf8 = type(utf8),
            load = type(load),
            loadfile = type(loadfile),
            dofile = type(dofile),
            require = type(require),
            collectgarbage = type(collectgarbage),
            print = type(print),
            debug = type(debug),
        }
        "#,
        "@test/trust/host-libraries",
        CallContext::new(),
    )));
    for (name, kind) in [
        ("io", "table"),
        ("os", "table"),
        ("package", "table"),
        ("coroutine", "table"),
        ("table", "table"),
        ("string", "table"),
        ("math", "table"),
        ("utf8", "table"),
        ("load", "function"),
        ("loadfile", "function"),
        ("dofile", "function"),
        ("require", "function"),
        ("collectgarbage", "function"),
        ("print", "function"),
        ("debug", "nil"),
    ] {
        assert_eq!(
            kinds.get(name),
            Some(&HostValue::String(kind.to_owned())),
            "unexpected `{name}` kind in {kinds:?}"
        );
    }

    let operations = expect_ok(block_on(realm.eval(
        r#"
        local chunk = assert(load("return 6 * 7"))
        package.preload["freya.host_trusted.demo"] = function()
            return { answer = 21 * 2 }
        end
        local required = require("freya.host_trusted.demo")
        local co = coroutine.create(function()
            coroutine.yield(1)
            return 2
        end)
        local ok_first, first = coroutine.resume(co)
        local ok_second, second = coroutine.resume(co)
        return {
            chunk = chunk(),
            required = required.answer,
            io_type = io.type(io.stdout),
            os_time = type(os.time()),
            gc_count = type(collectgarbage("count")),
            coroutine_ok = ok_first and ok_second and first == 1 and second == 2,
            freya_async = type(freya.async.spawn),
        }
        "#,
        "@test/trust/host-operations",
        CallContext::new(),
    )));
    assert_eq!(operations.get("chunk"), Some(&HostValue::Integer(42)));
    assert_eq!(operations.get("required"), Some(&HostValue::Integer(42)));
    assert_eq!(
        operations.get("io_type"),
        Some(&HostValue::String("file".to_owned()))
    );
    assert_eq!(
        operations.get("os_time"),
        Some(&HostValue::String("number".to_owned()))
    );
    assert_eq!(
        operations.get("gc_count"),
        Some(&HostValue::String("number".to_owned()))
    );
    assert_eq!(operations.get("coroutine_ok"), Some(&HostValue::Bool(true)));
    assert_eq!(
        operations.get("freya_async"),
        Some(&HostValue::String("function".to_owned()))
    );
    realm.shutdown();
    assert!(realm.is_closed());
}

#[test]
fn host_trusted_io_and_loadfile_doors_read_and_execute_local_files() {
    let host = expect_ok(LuaHost::with_trust_mode(
        test_dispatcher(),
        RealmTrustMode::HostTrusted,
    ));
    let realm = expect_ok(host.start_realm());
    let file = TempLuaFile::new();
    let path = file.path().to_string_lossy().into_owned();
    let expression = format!(
        r#"
        local path = {path:?}
        local file = assert(io.open(path, "w"))
        file:write("return 21 * 2")
        file:close()
        local loaded = assert(loadfile(path))
        local read = assert(io.open(path, "r"))
        local content = read:read("a")
        read:close()
        return {{ value = loaded(), content = content }}
        "#
    );
    let value = expect_ok(block_on(realm.eval(
        expression,
        "@test/trust/file-doors",
        CallContext::new(),
    )));
    assert_eq!(value.get("value"), Some(&HostValue::Integer(42)));
    assert_eq!(
        value.get("content"),
        Some(&HostValue::String("return 21 * 2".to_owned()))
    );
    realm.shutdown();
}

#[test]
fn the_same_package_source_is_app_managed_unless_the_host_selects_host_trusted() {
    let managed = probe_doors(&LuaHost::new(test_dispatcher()));
    for key in [
        "io_available",
        "os_available",
        "package_available",
        "load_available",
        "dofile_available",
        "coroutine_available",
        "debug_available",
        "freya_trusted_selector",
        "assignment_ok",
    ] {
        assert_boolean(&managed, key, false, "App Managed package source");
    }

    let trusted_host = expect_ok(LuaHost::with_trust_mode(
        test_dispatcher(),
        RealmTrustMode::HostTrusted,
    ));
    let trusted = probe_doors(&trusted_host);
    for key in [
        "io_available",
        "os_available",
        "package_available",
        "load_available",
        "dofile_available",
        "coroutine_available",
    ] {
        assert_boolean(&trusted, key, true, "Host Trusted package source");
    }
    for key in ["debug_available", "freya_trusted_selector", "assignment_ok"] {
        assert_boolean(&trusted, key, false, "Host Trusted package source");
    }
}

#[test]
fn worker_sandboxed_and_invalid_policies_fail_closed_with_invalid_config() {
    assert_eq!(LuaHostErrorCode::InvalidConfig.as_str(), "INVALID_CONFIG");
    assert!(!RealmTrustMode::WorkerSandboxed.is_enforceable());
    let error = expect_err(RealmTrustMode::WorkerSandboxed.ensure_enforceable());
    assert_eq!(error.code(), LuaHostErrorCode::InvalidConfig);
    assert!(error.message().contains("worker_sandboxed"));

    let host_error = expect_err(LuaHost::with_trust_mode(
        test_dispatcher(),
        RealmTrustMode::WorkerSandboxed,
    ));
    assert_eq!(host_error.code(), LuaHostErrorCode::InvalidConfig);

    let policy_error = expect_err(LuaHost::with_policy(
        test_dispatcher(),
        RealmLimits::default(),
        RealmTrustMode::WorkerSandboxed,
    ));
    assert_eq!(policy_error.code(), LuaHostErrorCode::InvalidConfig);

    let host = expect_ok(LuaHost::with_trust_mode(
        test_dispatcher(),
        RealmTrustMode::HostTrusted,
    ));
    let realm_error = expect_err(host.start_realm_with_trust(RealmTrustMode::WorkerSandboxed));
    assert_eq!(realm_error.code(), LuaHostErrorCode::InvalidConfig);

    let invalid_limits = RealmLimits {
        max_instructions: 0,
        ..RealmLimits::default()
    };
    let limit_error = expect_err(LuaHost::with_policy(
        test_dispatcher(),
        invalid_limits,
        RealmTrustMode::HostTrusted,
    ));
    assert_eq!(limit_error.code(), LuaHostErrorCode::InvalidConfig);
}

#[test]
fn host_selected_trust_modes_are_per_realm_and_isolated() {
    let host = expect_ok(LuaHost::with_trust_mode(
        test_dispatcher(),
        RealmTrustMode::HostTrusted,
    ));
    let trusted = expect_ok(host.start_realm());
    assert_eq!(trusted.trust_mode(), RealmTrustMode::HostTrusted);
    let managed = expect_ok(host.start_realm_with_trust(RealmTrustMode::AppManaged));
    assert_eq!(managed.trust_mode(), RealmTrustMode::AppManaged);

    let value = expect_ok(block_on(trusted.eval(
        "global_probe = 41; return { io_visible = io ~= nil, os_visible = os ~= nil }",
        "@test/trust/trusted",
        CallContext::new(),
    )));
    assert_boolean(&value, "io_visible", true, "trusted realm");
    assert_boolean(&value, "os_visible", true, "trusted realm");

    let value = expect_ok(block_on(managed.eval(
        "return { io_visible = io ~= nil, os_visible = os ~= nil, shared = global_probe }",
        "@test/trust/managed",
        CallContext::new(),
    )));
    assert_boolean(&value, "io_visible", false, "managed realm in trusted host");
    assert_boolean(&value, "os_visible", false, "managed realm in trusted host");
    assert!(
        value.get("shared").is_none(),
        "a global from another realm must stay isolated: {value:?}"
    );

    let other = expect_ok(host.start_realm());
    assert_eq!(other.trust_mode(), RealmTrustMode::HostTrusted);
    let value = expect_ok(block_on(other.eval(
        "return global_probe",
        "@test/trust/other-trusted",
        CallContext::new(),
    )));
    assert_eq!(value, HostValue::Null);

    trusted.shutdown();
    managed.shutdown();
    other.shutdown();
    assert!(trusted.is_closed());
    assert!(managed.is_closed());
    assert!(other.is_closed());
    let late = expect_err(block_on(trusted.eval(
        "return 1",
        "@test/trust/late",
        CallContext::new(),
    )));
    assert_eq!(late.code(), LuaHostErrorCode::RealmClosed);
}

#[test]
fn host_trusted_realms_still_enforce_the_instruction_hook_and_budget() {
    let limits = RealmLimits {
        max_instructions: 20_000,
        instruction_check_interval: 200,
        queue_capacity: 8,
        ..RealmLimits::default()
    };
    let host = expect_ok(LuaHost::with_policy(
        test_dispatcher(),
        limits,
        RealmTrustMode::HostTrusted,
    ));

    let pcall_realm = expect_ok(host.start_realm());
    let error = expect_err(block_on(pcall_realm.eval(
        "pcall(function() while true do end end)",
        "@test/trust/pcall-limit",
        CallContext::new(),
    )));
    assert_eq!(error.code(), LuaHostErrorCode::InstructionLimit);
    assert!(pcall_realm.is_failed());
    pcall_realm.shutdown();

    let coroutine_realm = expect_ok(host.start_realm());
    let error = expect_err(block_on(coroutine_realm.eval(
        "local co = coroutine.create(function() while true do end end); coroutine.resume(co)",
        "@test/trust/coroutine-limit",
        CallContext::new(),
    )));
    assert_eq!(error.code(), LuaHostErrorCode::InstructionLimit);
    assert!(coroutine_realm.is_failed());
    coroutine_realm.shutdown();

    let survivor = expect_ok(host.start_realm());
    let value = expect_ok(block_on(survivor.eval(
        "return 11",
        "@test/trust/survivor",
        CallContext::new(),
    )));
    assert_eq!(value, HostValue::Integer(11));
    survivor.shutdown();
}

#[test]
fn a_host_trusted_memory_limit_terminates_only_that_realm() {
    let limits = RealmLimits {
        max_memory_bytes: 2 * 1024 * 1024,
        max_instructions: 100_000_000,
        ..RealmLimits::default()
    };
    let host = expect_ok(LuaHost::with_policy(
        test_dispatcher(),
        limits,
        RealmTrustMode::HostTrusted,
    ));
    let realm = expect_ok(host.start_realm());
    let error = expect_err(block_on(realm.eval(
        "local t = {}; for i = 1, 1000000 do t[i] = { i } end; return #t",
        "@test/trust/memory-limit",
        CallContext::new(),
    )));
    assert_eq!(error.code(), LuaHostErrorCode::MemoryLimit);
    assert!(realm.is_failed());
    realm.shutdown();

    let other = expect_ok(host.start_realm());
    let value = expect_ok(block_on(other.eval(
        "return 9",
        "@test/trust/after-memory",
        CallContext::new(),
    )));
    assert_eq!(value, HostValue::Integer(9));
    other.shutdown();
}
