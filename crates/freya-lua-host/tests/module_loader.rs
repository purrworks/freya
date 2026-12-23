//! Host-controlled package-local module loader and cache tests.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use freya_lua_host::{
    CallContext, HostValue, LuaHost, LuaHostError, LuaHostErrorCode, LuaRegistrations,
    PackageSource, RealmHandle, RealmLimits,
};

use common::{block_on, expect_err, expect_ok, test_dispatcher};

static NEXT_TEMP_PACKAGE: AtomicU64 = AtomicU64::new(1);

struct TempPackage {
    root: PathBuf,
}

impl TempPackage {
    fn new(label: &str) -> Self {
        let counter = NEXT_TEMP_PACKAGE.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "freya-lua-module-{label}-{}-{counter}",
            std::process::id()
        ));
        if let Err(error) = fs::create_dir_all(&root) {
            panic!("cannot create temp package `{}`: {error}", root.display());
        }
        Self { root }
    }

    fn root(&self) -> &Path {
        &self.root
    }

    fn write(&self, relative: &str, content: &str) {
        self.write_bytes(relative, content.as_bytes());
    }

    fn write_bytes(&self, relative: &str, content: &[u8]) {
        let path = self.root.join(relative);
        if let Some(parent) = path.parent() {
            if let Err(error) = fs::create_dir_all(parent) {
                panic!("cannot create `{}`: {error}", parent.display());
            }
        }
        if let Err(error) = fs::write(&path, content) {
            panic!("cannot write `{}`: {error}", path.display());
        }
    }

    fn entry(&self) -> PackageSource {
        PackageSource::file(self.root.join("init.lua"))
    }

    fn outside_message_fragment(&self) -> String {
        self.root.to_string_lossy().into_owned()
    }
}

impl Drop for TempPackage {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn lua_quote(text: &str) -> String {
    let mut quoted = String::from("\"");
    for character in text.chars() {
        match character {
            '\\' => quoted.push_str("\\\\"),
            '"' => quoted.push_str("\\\""),
            '\n' => quoted.push_str("\\n"),
            '\r' => quoted.push_str("\\r"),
            '\t' => quoted.push_str("\\t"),
            character if character.is_control() => {
                let mut buffer = [0u8; 4];
                for byte in character.encode_utf8(&mut buffer).as_bytes() {
                    quoted.push_str(&format!("\\x{byte:02x}"));
                }
            }
            character => quoted.push(character),
        }
    }
    quoted.push('"');
    quoted
}

fn require_expression(name: &str) -> String {
    format!("return require({})", lua_quote(name))
}

fn eval_require_error(realm: &RealmHandle, name: &str) -> LuaHostError {
    expect_err(block_on(realm.eval(
        require_expression(name),
        "@test/module/require",
        CallContext::new(),
    )))
}

fn eval_require_value(realm: &RealmHandle, expression: &str) -> HostValue {
    expect_ok(block_on(realm.eval(
        expression,
        "@test/module/value",
        CallContext::new(),
    )))
}

fn load_realm(package: &TempPackage) -> (RealmHandle, LuaRegistrations) {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    let registrations = expect_ok(block_on(realm.load(&package.entry(), CallContext::new())));
    (realm, registrations)
}

fn command_callback(registrations: &LuaRegistrations, name: &str) -> u64 {
    registrations
        .commands
        .iter()
        .find(|registration| registration.name == name)
        .map(|registration| registration.callback)
        .unwrap_or_else(|| panic!("the package did not register command `{name}`"))
}

fn call_command(realm: &RealmHandle, registrations: &LuaRegistrations, name: &str) -> HostValue {
    let callback = command_callback(registrations, name);
    expect_ok(block_on(realm.call_callback(
        callback,
        HostValue::Null,
        CallContext::new(),
    )))
}

fn assert_no_root_leak(error: &LuaHostError, package: &TempPackage) {
    assert!(
        !error
            .message()
            .contains(&package.outside_message_fragment()),
        "the module failure leaked the package root: {}",
        error.message()
    );
}

#[test]
fn package_local_require_resolves_nested_dotted_and_path_names_and_caches_once() {
    let package = TempPackage::new("require-valid");
    package.write("lib/shared.lua", r#"return { value = "shared-value" }"#);
    package.write(
        "lib/util.lua",
        r#"
        _G.util_loads = (_G.util_loads or 0) + 1
        local shared = require("lib.shared")
        return { name = "util", shared = shared.value }
        "#,
    );
    package.write("nested/child.lua", r#"return { label = "child" }"#);
    package.write(
        "value_mod.lua",
        r#"
        local module_name = ...
        return function()
            return module_name .. ":ok"
        end
        "#,
    );
    package.write("scalar.lua", r#"return "scalar-value""#);
    package.write(
        "nil_mod.lua",
        r#"
        _G.nil_loads = (_G.nil_loads or 0) + 1
        "#,
    );
    package.write(
        "sdk_user.lua",
        r#"
        return {
            encoded = freya.json.encode({ answer = 42 }),
            log_fn = type(freya.log.info) == "function",
            io_available = io ~= nil,
            os_available = os ~= nil,
            debug_available = debug ~= nil,
            package_available = package ~= nil,
            load_available = load ~= nil,
            loadfile_available = loadfile ~= nil,
            dofile_available = dofile ~= nil,
            coroutine_available = coroutine ~= nil
        }
        "#,
    );
    package.write("grouped/init.lua", r#"return { kind = "package-init" }"#);
    package.write(
        "init.lua",
        r#"
        local util = require("lib.util")
        local util_path = require("lib/util.lua")
        local nested = require("nested.child")
        local value_module = require("value_mod")
        local scalar = require("scalar")
        local nil_first = require("nil_mod")
        local nil_second = require("nil_mod")
        local sdk_user = require("sdk_user")
        local grouped = require("grouped")
        freya.app.command("inspect", function()
            return {
                same = util == util_path,
                loads = _G.util_loads,
                shared = util.shared,
                nested = nested.label,
                grouped = grouped.kind,
                value_call = value_module(),
                scalar = scalar,
                nil_cached = nil_first == true and nil_second == true and _G.nil_loads == 1,
                sdk_json = sdk_user.encoded,
                sdk_log = sdk_user.log_fn,
                module_doors_clean = not sdk_user.io_available
                    and not sdk_user.os_available
                    and not sdk_user.debug_available
                    and not sdk_user.package_available
                    and not sdk_user.load_available
                    and not sdk_user.loadfile_available
                    and not sdk_user.dofile_available
                    and not sdk_user.coroutine_available,
                require_type = type(require),
                package_available = package ~= nil,
                load_available = load ~= nil
            }
        end)
        "#,
    );

    let (realm, registrations) = load_realm(&package);
    let value = call_command(&realm, &registrations, "inspect");
    assert_eq!(value.get("same"), Some(&HostValue::Bool(true)));
    assert_eq!(value.get("loads"), Some(&HostValue::Integer(1)));
    assert_eq!(
        value.get("shared"),
        Some(&HostValue::String("shared-value".to_owned()))
    );
    assert_eq!(
        value.get("nested"),
        Some(&HostValue::String("child".to_owned()))
    );
    assert_eq!(
        value.get("grouped"),
        Some(&HostValue::String("package-init".to_owned()))
    );
    assert_eq!(
        value.get("value_call"),
        Some(&HostValue::String("value_mod:ok".to_owned()))
    );
    assert_eq!(
        value.get("scalar"),
        Some(&HostValue::String("scalar-value".to_owned()))
    );
    assert_eq!(value.get("nil_cached"), Some(&HostValue::Bool(true)));
    assert_eq!(
        value.get("sdk_json"),
        Some(&HostValue::String("{\"answer\":42}".to_owned()))
    );
    assert_eq!(value.get("sdk_log"), Some(&HostValue::Bool(true)));
    assert_eq!(
        value.get("module_doors_clean"),
        Some(&HostValue::Bool(true))
    );
    assert_eq!(
        value.get("require_type"),
        Some(&HostValue::String("function".to_owned()))
    );
    assert_eq!(
        value.get("package_available"),
        Some(&HostValue::Bool(false))
    );
    assert_eq!(value.get("load_available"), Some(&HostValue::Bool(false)));
    realm.shutdown();
}

#[test]
fn module_names_are_validated_and_invalid_module_sources_fail_closed() {
    let package = TempPackage::new("require-invalid");
    package.write(
        "init.lua",
        r#"freya.app.command("ready", function() return { ok = true } end)"#,
    );
    package.write_bytes("bad.lua", b"\x1bLua\x54\x00\x19\x93\r\n\x1a\n");
    package.write_bytes("binary.lua", &[0xff, 0xfe, 0xfd]);
    package.write_bytes("nul.lua", b"return 1\0");
    package.write_bytes("lib/native.so", b"native module bytes");
    if let Err(error) = fs::create_dir_all(package.root().join("lib/dir.lua")) {
        panic!("cannot create a directory module candidate: {error}");
    }

    let (realm, _registrations) = load_realm(&package);

    for (name, expected, contains, detail) in [
        (
            "does.not.exist",
            LuaHostErrorCode::ModuleNotFound,
            "does.not.exist",
            "missing dotted module",
        ),
        (
            "missing",
            LuaHostErrorCode::ModuleNotFound,
            "missing",
            "missing simple module",
        ),
        (
            "",
            LuaHostErrorCode::ModuleInvalid,
            "empty",
            "empty module name",
        ),
        (
            "lib//util",
            LuaHostErrorCode::ModuleInvalid,
            "empty",
            "empty path segment",
        ),
        (
            "lib/native.txt",
            LuaHostErrorCode::ModuleInvalid,
            "lib/native.txt",
            "non-Lua extension",
        ),
        (
            "lib/native.so",
            LuaHostErrorCode::ModuleInvalid,
            ".lua",
            "native file extension",
        ),
        (
            "lib/dir.lua",
            LuaHostErrorCode::ModuleInvalid,
            "lib/dir.lua",
            "directory module target",
        ),
        (
            "lib\\util",
            LuaHostErrorCode::ModuleInvalid,
            "backslashes",
            "backslash separator",
        ),
        (
            "bad\u{1}name",
            LuaHostErrorCode::ModuleInvalid,
            "bad",
            "control character",
        ),
        (
            "../escape",
            LuaHostErrorCode::ModulePathEscape,
            "../escape",
            "parent traversal",
        ),
        (
            "lib/../escape",
            LuaHostErrorCode::ModulePathEscape,
            "lib/../escape",
            "nested traversal",
        ),
        (
            "/etc/passwd",
            LuaHostErrorCode::ModulePathEscape,
            "/etc/passwd",
            "absolute path",
        ),
        (
            "C:/Windows/system",
            LuaHostErrorCode::ModulePathEscape,
            "C:/Windows/system",
            "drive prefix",
        ),
        (
            "bad",
            LuaHostErrorCode::ModuleInvalid,
            "bad",
            "bytecode module",
        ),
        (
            "binary",
            LuaHostErrorCode::ModuleInvalid,
            "binary",
            "invalid UTF-8 module",
        ),
        (
            "nul",
            LuaHostErrorCode::ModuleInvalid,
            "nul",
            "NUL byte module",
        ),
    ] {
        let error = eval_require_error(&realm, name);
        assert_eq!(error.code(), expected, "{detail}: {error}");
        assert!(
            error.message().contains(contains),
            "{detail}: `{contains}` missing from `{}`",
            error.message()
        );
        assert_no_root_leak(&error, &package);
    }

    let long_name = "a".repeat(129);
    let error = eval_require_error(&realm, &long_name);
    assert_eq!(error.code(), LuaHostErrorCode::ModuleInvalid);
    assert!(error.message().contains("128"));
    assert_no_root_leak(&error, &package);

    realm.shutdown();
}

#[cfg(unix)]
#[test]
fn symlinks_escaping_the_package_root_are_rejected() {
    use std::os::unix::fs::symlink;

    let package = TempPackage::new("require-symlink");
    let outside = TempPackage::new("require-symlink-outside");
    package.write(
        "init.lua",
        r#"freya.app.command("ready", function() return { ok = true } end)"#,
    );
    outside.write("secret.lua", r#"return { secret = true }"#);
    package.write("real.lua", r#"return { real = true }"#);
    if let Err(error) = symlink(
        package.root().join("real.lua"),
        package.root().join("alias.lua"),
    ) {
        panic!("cannot create internal module symlink: {error}");
    }
    if let Err(error) = symlink(
        outside.root().join("secret.lua"),
        package.root().join("link.lua"),
    ) {
        panic!("cannot create escaping module symlink: {error}");
    }
    if let Err(error) = symlink(outside.root(), package.root().join("linked")) {
        panic!("cannot create escaping directory symlink: {error}");
    }

    let (realm, _registrations) = load_realm(&package);
    for name in ["link", "linked/secret", "linked.secret"] {
        let error = eval_require_error(&realm, name);
        assert_eq!(
            error.code(),
            LuaHostErrorCode::ModulePathEscape,
            "symlink escape for `{name}`: {error}"
        );
        assert!(error.message().contains(name));
        assert_no_root_leak(&error, &package);
        assert!(
            !error
                .message()
                .contains(&outside.root().to_string_lossy().into_owned()),
            "the module failure leaked the outside target path: {}",
            error.message()
        );
    }

    let value = eval_require_value(
        &realm,
        "local a = require('alias'); local b = require('real'); return { same = a == b, real = b.real }",
    );
    assert_eq!(value.get("same"), Some(&HostValue::Bool(true)));
    assert_eq!(value.get("real"), Some(&HostValue::Bool(true)));
    realm.shutdown();
}

#[test]
fn module_cycles_return_a_structured_cycle_error_without_failing_the_realm() {
    let package = TempPackage::new("require-cycle");
    package.write(
        "init.lua",
        r#"freya.app.command("ready", function() return { ok = true } end)"#,
    );
    package.write("a.lua", r#"return require("b")"#);
    package.write("b.lua", r#"return require("a")"#);
    package.write("self.lua", r#"return require("self")"#);

    let (realm, _registrations) = load_realm(&package);
    for (name, contains) in [("a", "a -> b -> a"), ("self", "self -> self")] {
        let error = eval_require_error(&realm, name);
        assert_eq!(error.code(), LuaHostErrorCode::ModuleCycle, "{error}");
        assert!(
            error.message().contains(contains),
            "got {}",
            error.message()
        );
        assert_no_root_leak(&error, &package);
    }
    assert!(
        !realm.is_failed(),
        "a require cycle must not fail the realm"
    );
    let value = eval_require_value(&realm, "return 7");
    assert_eq!(value, HostValue::Integer(7));
    realm.shutdown();
}

#[test]
fn failed_module_and_entry_loads_are_not_cached_and_retry_after_repair() {
    let package = TempPackage::new("require-retry");
    package.write(
        "init.lua",
        r#"freya.app.command("ready", function() return { ok = true } end)"#,
    );
    package.write(
        "broken.lua",
        r#"
        _G.broken_attempts = (_G.broken_attempts or 0) + 1
        error("broken boom")
        "#,
    );
    package.write("syntax_bad.lua", "local = 1");

    let (realm, _registrations) = load_realm(&package);
    let error = eval_require_error(&realm, "broken");
    assert_eq!(error.code(), LuaHostErrorCode::ModuleFailed, "{error}");
    assert!(error.message().contains("broken"));
    assert!(error.message().contains("broken boom"));
    assert_no_root_leak(&error, &package);

    let error = eval_require_error(&realm, "broken");
    assert_eq!(error.code(), LuaHostErrorCode::ModuleFailed);
    let attempts = eval_require_value(&realm, "return _G.broken_attempts");
    assert_eq!(attempts, HostValue::Integer(2));

    package.write(
        "broken.lua",
        r#"
        _G.broken_attempts = (_G.broken_attempts or 0) + 1
        return { fixed = true, attempts = _G.broken_attempts }
        "#,
    );
    let value = eval_require_value(
        &realm,
        r#"
        local first = require("broken")
        local second = require("broken")
        return { fixed = first.fixed, attempts = first.attempts, same = first == second }
        "#,
    );
    assert_eq!(value.get("fixed"), Some(&HostValue::Bool(true)));
    assert_eq!(value.get("attempts"), Some(&HostValue::Integer(3)));
    assert_eq!(value.get("same"), Some(&HostValue::Bool(true)));

    let error = eval_require_error(&realm, "syntax_bad");
    assert_eq!(error.code(), LuaHostErrorCode::ModuleFailed);
    assert!(error.message().contains("syntax_bad"));
    assert_no_root_leak(&error, &package);
    package.write("syntax_bad.lua", r#"return { repaired = true }"#);
    let value = eval_require_value(&realm, "return require('syntax_bad').repaired");
    assert_eq!(value, HostValue::Bool(true));

    realm.shutdown();
}

#[test]
fn a_failed_entry_load_clears_the_module_cache() {
    let package = TempPackage::new("require-entry-failure");
    package.write(
        "cached.lua",
        r#"
        _G.cached_loads = (_G.cached_loads or 0) + 1
        return { loads = _G.cached_loads }
        "#,
    );
    package.write(
        "init.lua",
        r#"
        require("cached")
        error("entry boom")
        "#,
    );

    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    let error = expect_err(block_on(realm.load(&package.entry(), CallContext::new())));
    assert_eq!(error.code(), LuaHostErrorCode::PackageInvalid);
    assert!(!realm.is_failed());

    package.write(
        "init.lua",
        r#"
        local cached = require("cached")
        freya.app.command("probe", function()
            return { loads = cached.loads }
        end)
        "#,
    );
    let registrations = expect_ok(block_on(realm.load(&package.entry(), CallContext::new())));
    let value = call_command(&realm, &registrations, "probe");
    assert_eq!(value.get("loads"), Some(&HostValue::Integer(2)));
    realm.shutdown();
}

#[test]
fn a_failed_module_load_rolls_back_partial_registrations_and_is_retryable() {
    let package = TempPackage::new("require-rollback");
    package.write(
        "ghost.lua",
        r#"
        freya.app.command("ghost", function()
            return { ghost = true }
        end)
        error("ghost failed")
        "#,
    );
    package.write(
        "init.lua",
        r#"
        local ok = pcall(require, "ghost")
        freya.app.command("probe", function()
            return { require_ok = ok }
        end)
        "#,
    );

    let (realm, registrations) = load_realm(&package);
    let names = registrations
        .commands
        .iter()
        .map(|registration| registration.name.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        names,
        vec!["probe"],
        "a failed module must not expose its partial registration"
    );
    let value = call_command(&realm, &registrations, "probe");
    assert_eq!(value.get("require_ok"), Some(&HostValue::Bool(false)));

    package.write("ghost.lua", r#"return { ready = true }"#);
    let value = eval_require_value(&realm, "return require('ghost').ready");
    assert_eq!(value, HostValue::Bool(true));
    realm.shutdown();
}

#[test]
fn realms_keep_module_caches_isolated_and_clear_them_on_close_and_reload() {
    let package = TempPackage::new("require-isolation");
    package.write(
        "counter.lua",
        r#"
        _G.counter_loads = (_G.counter_loads or 0) + 1
        return { loads = _G.counter_loads }
        "#,
    );
    package.write(
        "init.lua",
        r#"
        local counter = require("counter")
        freya.app.command("read", function()
            return { loads = counter.loads, bumped = counter.bumped or false }
        end)
        freya.app.command("bump", function()
            counter.bumped = true
            return { bumped = true }
        end)
        "#,
    );

    let host = LuaHost::new(test_dispatcher());
    let first = expect_ok(host.start_realm());
    let second = expect_ok(host.start_realm());
    let first_registrations = expect_ok(block_on(first.load(&package.entry(), CallContext::new())));
    let second_registrations =
        expect_ok(block_on(second.load(&package.entry(), CallContext::new())));

    let first_read = call_command(&first, &first_registrations, "read");
    let second_read = call_command(&second, &second_registrations, "read");
    assert_eq!(first_read.get("loads"), Some(&HostValue::Integer(1)));
    assert_eq!(second_read.get("loads"), Some(&HostValue::Integer(1)));
    assert_eq!(first_read.get("bumped"), Some(&HostValue::Bool(false)));
    assert_eq!(second_read.get("bumped"), Some(&HostValue::Bool(false)));

    let _bumped = call_command(&first, &first_registrations, "bump");
    let first_after = call_command(&first, &first_registrations, "read");
    let second_after = call_command(&second, &second_registrations, "read");
    assert_eq!(first_after.get("bumped"), Some(&HostValue::Bool(true)));
    assert_eq!(second_after.get("bumped"), Some(&HostValue::Bool(false)));

    first.shutdown();
    assert!(first.is_closed());
    let late = expect_err(block_on(first.eval(
        "return 1",
        "@test/module/late",
        CallContext::new(),
    )));
    assert_eq!(late.code(), LuaHostErrorCode::RealmClosed);

    let reloaded_registrations =
        expect_ok(block_on(second.load(&package.entry(), CallContext::new())));
    let reloaded = call_command(&second, &reloaded_registrations, "read");
    assert_eq!(reloaded.get("loads"), Some(&HostValue::Integer(2)));
    assert_eq!(reloaded.get("bumped"), Some(&HostValue::Bool(false)));

    let third = expect_ok(host.start_realm());
    let third_registrations = expect_ok(block_on(third.load(&package.entry(), CallContext::new())));
    let third_read = call_command(&third, &third_registrations, "read");
    assert_eq!(third_read.get("loads"), Some(&HostValue::Integer(1)));

    second.shutdown();
    third.shutdown();
}

#[test]
fn inline_sources_require_an_explicit_module_root() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    let inline = PackageSource::inline(r#"return require("lib.util")"#, "@test/module/inline.lua");
    assert_eq!(inline.module_root(), None);
    let error = expect_err(block_on(realm.load(&inline, CallContext::new())));
    assert_eq!(error.code(), LuaHostErrorCode::ModuleInvalid);
    assert!(error.message().contains("lib.util"));
    assert!(error.message().contains("module root"));
    realm.shutdown();

    let package = TempPackage::new("require-inline-root");
    package.write("lib/util.lua", r#"return { value = "from-root" }"#);
    let rooted = PackageSource::inline(
        r#"
        local util = require("lib.util")
        freya.app.command("probe", function()
            return { value = util.value }
        end)
        "#,
        "@test/module/inline-rooted.lua",
    )
    .with_module_root(package.root());
    assert_eq!(rooted.module_root(), Some(package.root()));
    let realm = expect_ok(host.start_realm());
    let registrations = expect_ok(block_on(realm.load(&rooted, CallContext::new())));
    let value = call_command(&realm, &registrations, "probe");
    assert_eq!(
        value.get("value"),
        Some(&HostValue::String("from-root".to_owned()))
    );
    realm.shutdown();

    let nested = TempPackage::new("require-file-explicit-root");
    nested.write("lib/util.lua", r#"return { value = "explicit" }"#);
    nested.write(
        "host/init.lua",
        r#"
        local util = require("lib.util")
        freya.app.command("probe", function()
            return { value = util.value }
        end)
        "#,
    );
    let source =
        PackageSource::file(nested.root().join("host/init.lua")).with_module_root(nested.root());
    let realm = expect_ok(host.start_realm());
    let registrations = expect_ok(block_on(realm.load(&source, CallContext::new())));
    let value = call_command(&realm, &registrations, "probe");
    assert_eq!(
        value.get("value"),
        Some(&HostValue::String("explicit".to_owned()))
    );
    realm.shutdown();
}

#[test]
fn module_source_size_limit_is_enforced_before_execution() {
    let package = TempPackage::new("require-size-limit");
    package.write(
        "init.lua",
        r#"freya.app.command("ready", function() return { ok = true } end)"#,
    );
    package.write(
        "big.lua",
        &format!("return {{ text = \"{}\" }}", "x".repeat(256)),
    );
    let limits = RealmLimits {
        max_module_bytes: 64,
        ..RealmLimits::default()
    };
    let host = expect_ok(LuaHost::with_limits(test_dispatcher(), limits));
    let realm = expect_ok(host.start_realm());
    let _registrations = expect_ok(block_on(realm.load(&package.entry(), CallContext::new())));
    let error = eval_require_error(&realm, "big");
    assert_eq!(error.code(), LuaHostErrorCode::ModuleLimitExceeded);
    assert!(error.message().contains("big"));
    assert!(error.message().contains("64"));
    assert_no_root_leak(&error, &package);
    realm.shutdown();
}

#[test]
fn file_entry_source_size_limit_is_enforced_before_loading() {
    let package = TempPackage::new("entry-size-limit");
    package.write(
        "init.lua",
        &format!("-- {}\nreturn {{}}\n", "x".repeat(1024 * 1024 + 1)),
    );
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    let error = expect_err(block_on(realm.load(&package.entry(), CallContext::new())));
    assert_eq!(error.code(), LuaHostErrorCode::PackageInvalid);
    assert!(
        error.message().contains("byte limit"),
        "an oversized entry file must be rejected by the bounded read: {}",
        error.message()
    );
    realm.shutdown();
}

#[test]
fn module_execution_obeys_the_instruction_budget() {
    let package = TempPackage::new("require-instruction-limit");
    package.write("init.lua", r#"return require("spin")"#);
    package.write("spin.lua", "while true do end");
    let limits = RealmLimits {
        max_instructions: 20_000,
        instruction_check_interval: 200,
        ..RealmLimits::default()
    };
    let host = expect_ok(LuaHost::with_limits(test_dispatcher(), limits));
    let realm = expect_ok(host.start_realm());
    let error = expect_err(block_on(realm.load(&package.entry(), CallContext::new())));
    assert_eq!(error.code(), LuaHostErrorCode::InstructionLimit);
    assert!(realm.is_failed());
    realm.shutdown();
}

#[test]
fn module_execution_obeys_the_memory_limit() {
    let package = TempPackage::new("require-memory-limit");
    package.write("init.lua", r#"return require("greedy")"#);
    package.write(
        "greedy.lua",
        "local t = {}; for i = 1, 1000000 do t[i] = { i } end; return t",
    );
    let limits = RealmLimits {
        max_memory_bytes: 2 * 1024 * 1024,
        max_instructions: 100_000_000,
        ..RealmLimits::default()
    };
    let host = expect_ok(LuaHost::with_limits(test_dispatcher(), limits));
    let realm = expect_ok(host.start_realm());
    let error = expect_err(block_on(realm.load(&package.entry(), CallContext::new())));
    assert_eq!(error.code(), LuaHostErrorCode::MemoryLimit);
    assert!(realm.is_failed());
    realm.shutdown();
}
