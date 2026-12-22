//! Contract tests for runtime storage broker wiring and the `freya.storage`
//! SDK over the file-backed storage adapter.
//!
//! These tests drive only public runtime APIs plus a recording wrapper over
//! [`FileStorageBackend`]. They assert the rules the wiring exists to
//! preserve: app-persistent storage survives instances and backend reopen
//! while staying app-isolated; instance-ephemeral storage is isolated per
//! instance and cleared on stop; every operation requires an exact
//! host-approved `Storage(scope)` grant checked on every call; unload, reload,
//! host revocation and runtime drop revoke issued accesses; stop cleanup
//! failures are reported fail-closed without leaking paths; invalid keys and
//! quotas map to structured codes; and no path, root or access token crosses
//! into Lua.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, sync_channel, Receiver, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use freya_capabilities::{
    FileStorageBackend, StorageAccess, StorageBackend, StorageEntry, StorageError,
    StorageErrorCode, StorageLimits, StorageScope as BackendStorageScope,
};
use freya_runtime::{
    AppInstanceId, CapabilityDeclaration, CapabilityGrant, CapabilityRequest, HostValue,
    LuaPackage, PackageManifest, PackageSource, Runtime, RuntimeErrorCode, RuntimeHandle,
    StorageScope,
};

use common::{block_on, expect_ok};

static NEXT_TEMP_ROOT: AtomicU64 = AtomicU64::new(1);

const APP_ID: &str = "storage.app.one";
const OTHER_APP_ID: &str = "storage.app.two";
const PLUGIN_ID: &str = "storage.plugin.service";

const APP_SOURCE: &str = r#"
local function wrap(fn)
    local ok, result = pcall(fn)
    if ok then
        return { ok = true, value = result }
    end
    return { ok = false, error = tostring(result) }
end

freya.app.command("app_set", function(input)
    return wrap(function() return freya.storage.app.set(input.key, input.value) end)
end)
freya.app.command("app_get", function(input)
    return wrap(function() return freya.storage.app.get(input.key) end)
end)
freya.app.command("app_delete", function(input)
    return wrap(function() return freya.storage.app.delete(input.key) end)
end)
freya.app.command("app_exists", function(input)
    return wrap(function() return freya.storage.app.exists(input.key) end)
end)
freya.app.command("app_list", function(input)
    return wrap(function() return freya.storage.app.list(input) end)
end)
freya.app.command("app_list_all", function()
    return wrap(function() return freya.storage.app.list() end)
end)

freya.app.command("instance_set", function(input)
    return wrap(function() return freya.storage.instance.set(input.key, input.value) end)
end)
freya.app.command("instance_get", function(input)
    return wrap(function() return freya.storage.instance.get(input.key) end)
end)
freya.app.command("instance_delete", function(input)
    return wrap(function() return freya.storage.instance.delete(input.key) end)
end)
freya.app.command("instance_exists", function(input)
    return wrap(function() return freya.storage.instance.exists(input.key) end)
end)
freya.app.command("instance_list", function(input)
    return wrap(function() return freya.storage.instance.list(input) end)
end)
freya.app.command("instance_list_all", function()
    return wrap(function() return freya.storage.instance.list() end)
end)

freya.app.command("binary_roundtrip", function(input)
    local payload = string.char(0, 255, 128)
    local ok, result = pcall(function()
        freya.storage.app.set(input.key, payload)
        local fetched = freya.storage.app.get(input.key)
        return fetched == payload
    end)
    if ok then
        return { ok = true, value = result }
    end
    return { ok = false, error = tostring(result) }
end)

freya.app.command("oversized_value", function()
    local ok, result = pcall(function()
        return freya.storage.app.set("big", string.rep("a", 1048577))
    end)
    if ok then
        return { ok = true, value = result }
    end
    return { ok = false, error = tostring(result) }
end)

freya.app.command("visibility_probe", function()
    return {
        ok = true,
        value = {
            app_scope_nil = freya.storage.app.scope == nil and freya.storage.app.path == nil and freya.storage.app.token == nil,
            instance_scope_nil = freya.storage.instance.scope == nil and freya.storage.instance.root == nil and freya.storage.instance.token == nil,
            storage_other_nil = freya.storage.other == nil,
        },
    }
end)
"#;

const SERVICE_APP_SOURCE: &str = r#"
freya.app.command("plugin_op", function(input)
    return freya.services.call("storage.plugin.service", input)
end)
"#;

const PLUGIN_SOURCE: &str = r#"
freya.context.register_service("storage.plugin.service", function(input)
    local ok, result = pcall(function()
        if input.op == "set" then
            return freya.storage.app.set(input.key, input.value)
        end
        if input.op == "get" then
            return freya.storage.app.get(input.key)
        end
        return freya.storage.app.exists(input.key)
    end)
    if ok then
        return { ok = true, value = result }
    end
    return { ok = false, error = tostring(result) }
end)
"#;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

struct TempRoot {
    path: PathBuf,
}

impl TempRoot {
    fn new(label: &str) -> Self {
        let counter = NEXT_TEMP_ROOT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "freya-runtime-storage-{label}-{}-{counter}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap_or_else(|error| {
            panic!("cannot create temp root `{}`: {error}", path.display())
        });
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct BlockingRead {
    entered: SyncSender<()>,
    release: Receiver<()>,
}

struct SpyBackend {
    inner: FileStorageBackend,
    issue_calls: AtomicUsize,
    read_calls: AtomicUsize,
    write_calls: AtomicUsize,
    delete_calls: AtomicUsize,
    exists_calls: AtomicUsize,
    list_calls: AtomicUsize,
    revoke_access_calls: AtomicUsize,
    stop_instance_calls: AtomicUsize,
    fail_stop: AtomicBool,
    block_read: Mutex<Option<BlockingRead>>,
}

impl SpyBackend {
    fn open(root: &Path, limits: StorageLimits) -> Result<Self, StorageError> {
        Ok(Self {
            inner: FileStorageBackend::open(root, limits)?,
            issue_calls: AtomicUsize::new(0),
            read_calls: AtomicUsize::new(0),
            write_calls: AtomicUsize::new(0),
            delete_calls: AtomicUsize::new(0),
            exists_calls: AtomicUsize::new(0),
            list_calls: AtomicUsize::new(0),
            revoke_access_calls: AtomicUsize::new(0),
            stop_instance_calls: AtomicUsize::new(0),
            fail_stop: AtomicBool::new(false),
            block_read: Mutex::new(None),
        })
    }

    fn count(&self, counter: &AtomicUsize) -> usize {
        counter.load(Ordering::SeqCst)
    }
}

impl StorageBackend for SpyBackend {
    fn issue_access(
        &self,
        app_id: &str,
        instance_id: &str,
        scope: BackendStorageScope,
    ) -> Result<StorageAccess, StorageError> {
        let _ = self.issue_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.issue_access(app_id, instance_id, scope)
    }

    fn revoke_access(&self, access: &StorageAccess) -> bool {
        let _ = self.revoke_access_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.revoke_access(access)
    }

    fn stop_instance(&self, app_id: &str, instance_id: &str) -> Result<usize, StorageError> {
        let _ = self.stop_instance_calls.fetch_add(1, Ordering::SeqCst);
        if self.fail_stop.load(Ordering::SeqCst) {
            return Err(StorageError::new(
                StorageErrorCode::Unavailable,
                "cannot clear ephemeral namespace at /secret/freya-storage-root",
            ));
        }
        self.inner.stop_instance(app_id, instance_id)
    }

    fn read(&self, access: &StorageAccess, key: &str) -> Result<Option<Vec<u8>>, StorageError> {
        let _ = self.read_calls.fetch_add(1, Ordering::SeqCst);
        let blocking = lock(&self.block_read);
        if let Some(blocking) = blocking.as_ref() {
            let _ = blocking.entered.try_send(());
            let _ = blocking.release.recv_timeout(Duration::from_secs(5));
        }
        drop(blocking);
        self.inner.read(access, key)
    }

    fn write(&self, access: &StorageAccess, key: &str, value: &[u8]) -> Result<(), StorageError> {
        let _ = self.write_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.write(access, key, value)
    }

    fn delete(&self, access: &StorageAccess, key: &str) -> Result<bool, StorageError> {
        let _ = self.delete_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.delete(access, key)
    }

    fn exists(&self, access: &StorageAccess, key: &str) -> Result<bool, StorageError> {
        let _ = self.exists_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.exists(access, key)
    }

    fn list(
        &self,
        access: &StorageAccess,
        prefix: Option<&str>,
        limit: usize,
    ) -> Result<Vec<StorageEntry>, StorageError> {
        let _ = self.list_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.list(access, prefix, limit)
    }
}

struct LuaOutcome {
    ok: bool,
    value: Option<HostValue>,
    error: String,
}

fn lua_call(
    runtime: &RuntimeHandle,
    instance: &AppInstanceId,
    command: &str,
    input: HostValue,
) -> LuaOutcome {
    let outcome = expect_ok(block_on(runtime.run(instance, command, input)));
    let map = outcome.value();
    let ok = matches!(map.get("ok"), Some(HostValue::Bool(true)));
    let error = map
        .get("error")
        .and_then(HostValue::as_str)
        .unwrap_or("")
        .to_owned();
    LuaOutcome {
        ok,
        value: map.get("value").cloned(),
        error,
    }
}

fn string_input(fields: &[(&str, &str)]) -> HostValue {
    let mut map = BTreeMap::new();
    for (key, value) in fields {
        let _previous = map.insert((*key).to_owned(), HostValue::String((*value).to_owned()));
    }
    HostValue::Map(map)
}

fn storage_key_input(key: &str) -> HostValue {
    string_input(&[("key", key)])
}

fn set_command(
    runtime: &Runtime,
    instance: &AppInstanceId,
    scope: &str,
    key: &str,
    value: &str,
) -> LuaOutcome {
    lua_call(
        &runtime.handle(),
        instance,
        &format!("{scope}_set"),
        string_input(&[("key", key), ("value", value)]),
    )
}

fn get_command(runtime: &Runtime, instance: &AppInstanceId, scope: &str, key: &str) -> LuaOutcome {
    lua_call(
        &runtime.handle(),
        instance,
        &format!("{scope}_get"),
        storage_key_input(key),
    )
}

fn grant_storage(
    runtime: &RuntimeHandle,
    instance: &AppInstanceId,
    plugin: &str,
    scopes: &[StorageScope],
) {
    let requests: Vec<CapabilityRequest> = scopes
        .iter()
        .map(|scope| CapabilityRequest::Storage(*scope))
        .collect();
    let grants: Vec<CapabilityGrant> = scopes
        .iter()
        .map(|scope| CapabilityGrant::Storage(*scope))
        .collect();
    let _subject = expect_ok(runtime.declare_plugin_capabilities(
        instance,
        plugin,
        CapabilityDeclaration::new(requests),
    ));
    let _effective = expect_ok(runtime.approve_plugin_capabilities(instance, plugin, grants));
}

fn app_package(id: &str) -> LuaPackage {
    LuaPackage::new(id, "1.0.0")
        .with_source(PackageSource::inline(APP_SOURCE, format!("@{id}/init.lua")))
}

fn start(runtime: &Runtime, app_id: &str) -> AppInstanceId {
    expect_ok(block_on(runtime.start_app(app_package(app_id), Vec::new())))
}

fn open_runtime(spy: &Arc<SpyBackend>) -> Runtime {
    Runtime::without_provider_with_storage_backend(spy.clone())
}

fn start_spy_runtime(
    root: &TempRoot,
    label: &str,
    limits: StorageLimits,
) -> (Runtime, Arc<SpyBackend>, PathBuf) {
    let storage_root = root.path().join(label);
    let backend = match SpyBackend::open(&storage_root, limits) {
        Ok(backend) => Arc::new(backend),
        Err(error) => panic!("opening the test storage backend failed: {error}"),
    };
    let runtime = open_runtime(&backend);
    (runtime, backend, storage_root)
}

#[test]
fn a_runtime_without_a_storage_backend_fails_closed_with_storage_unavailable() {
    let runtime = Runtime::without_provider();
    let instance = start(&runtime, APP_ID);
    grant_storage(
        &runtime.handle(),
        &instance,
        APP_ID,
        &[StorageScope::App, StorageScope::Instance],
    );
    for (command, input) in [
        ("app_get", storage_key_input("key")),
        (
            "app_set",
            string_input(&[("key", "key"), ("value", "value")]),
        ),
        ("instance_get", storage_key_input("key")),
        ("instance_list_all", HostValue::Null),
    ] {
        let outcome = lua_call(&runtime.handle(), &instance, command, input);
        assert!(
            !outcome.ok,
            "`{command}` must fail closed without a backend"
        );
        assert!(
            outcome.error.contains("STORAGE_UNAVAILABLE"),
            "`{command}` must report STORAGE_UNAVAILABLE: {}",
            outcome.error
        );
    }
    expect_ok(block_on(runtime.stop_app(&instance)));
}

#[test]
fn app_storage_persists_across_instances_and_restart_while_apps_stay_isolated() {
    let root = TempRoot::new("app-persist");
    let (runtime, spy, _storage_root) =
        start_spy_runtime(&root, "storage", StorageLimits::default());
    let first = start(&runtime, APP_ID);
    grant_storage(&runtime.handle(), &first, APP_ID, &[StorageScope::App]);
    let outcome = set_command(&runtime, &first, "app", "profile", "alpha");
    assert!(outcome.ok, "app write failed: {}", outcome.error);
    let binary = lua_call(
        &runtime.handle(),
        &first,
        "binary_roundtrip",
        storage_key_input("binary"),
    );
    assert_eq!(binary.value, Some(HostValue::Bool(true)));
    let outcome = set_command(&runtime, &first, "app", "counter", "1");
    assert!(outcome.ok, "app write failed: {}", outcome.error);
    assert_eq!(
        spy.count(&spy.issue_calls),
        1,
        "one access is reused per activation"
    );

    let other = start(&runtime, OTHER_APP_ID);
    grant_storage(
        &runtime.handle(),
        &other,
        OTHER_APP_ID,
        &[StorageScope::App],
    );
    let missing = get_command(&runtime, &other, "app", "profile");
    assert!(missing.ok);
    assert_eq!(
        missing.value, None,
        "another app must not see the first app's data"
    );
    let outcome = set_command(&runtime, &other, "app", "profile", "beta");
    assert!(outcome.ok, "other app write failed: {}", outcome.error);
    let first_value = get_command(&runtime, &first, "app", "profile");
    assert_eq!(
        first_value.value,
        Some(HostValue::String("alpha".to_owned()))
    );

    let listed = lua_call(
        &runtime.handle(),
        &first,
        "app_list",
        HostValue::map([("prefix".to_owned(), HostValue::String("prof".to_owned()))]),
    );
    assert!(listed.ok, "list failed: {}", listed.error);
    match listed.value {
        Some(HostValue::Array(entries)) => {
            assert_eq!(entries.len(), 1);
            assert_eq!(
                entries[0].get("key"),
                Some(&HostValue::String("profile".to_owned()))
            );
            assert_eq!(entries[0].get("bytes"), Some(&HostValue::Integer(5)));
            assert!(
                entries[0].get("value").is_none(),
                "a list entry must never include stored value bytes"
            );
        }
        other => panic!("expected list entries, got {other:?}"),
    }

    let exists = lua_call(
        &runtime.handle(),
        &first,
        "app_exists",
        storage_key_input("profile"),
    );
    assert_eq!(exists.value, Some(HostValue::Bool(true)));
    let removed = lua_call(
        &runtime.handle(),
        &first,
        "app_delete",
        storage_key_input("counter"),
    );
    assert_eq!(removed.value, Some(HostValue::Bool(true)));
    let exists = lua_call(
        &runtime.handle(),
        &first,
        "app_exists",
        storage_key_input("counter"),
    );
    assert_eq!(exists.value, Some(HostValue::Bool(false)));

    expect_ok(block_on(runtime.stop_app(&first)));
    let fresh = start(&runtime, APP_ID);
    grant_storage(&runtime.handle(), &fresh, APP_ID, &[StorageScope::App]);
    let persisted = get_command(&runtime, &fresh, "app", "profile");
    assert_eq!(
        persisted.value,
        Some(HostValue::String("alpha".to_owned())),
        "a fresh instance must read app-persistent storage"
    );
    let before = spy.count(&spy.issue_calls);
    let _ = get_command(&runtime, &fresh, "app", "profile");
    assert_eq!(
        spy.count(&spy.issue_calls),
        before,
        "access is reused per activation"
    );
    drop(runtime);
    drop(spy);

    let reopened =
        match FileStorageBackend::open(root.path().join("storage"), StorageLimits::default()) {
            Ok(backend) => Arc::new(backend),
            Err(error) => panic!("reopening storage failed: {error}"),
        };
    let restarted = Runtime::without_provider_with_storage_backend(reopened);
    let after_restart = start(&restarted, APP_ID);
    grant_storage(
        &restarted.handle(),
        &after_restart,
        APP_ID,
        &[StorageScope::App],
    );
    let recovered = get_command(&restarted, &after_restart, "app", "profile");
    assert_eq!(
        recovered.value,
        Some(HostValue::String("alpha".to_owned())),
        "app-persistent storage must survive runtime/backend reopen"
    );
    let outcome = set_command(&restarted, &after_restart, "app", "profile", "gamma");
    assert!(outcome.ok, "write after reopen failed: {}", outcome.error);
    expect_ok(block_on(restarted.stop_app(&after_restart)));
}

#[test]
fn instance_storage_is_isolated_per_instance_and_cleared_on_stop_while_app_data_survives() {
    let root = TempRoot::new("instance-stop");
    let (runtime, spy, _storage_root) =
        start_spy_runtime(&root, "storage", StorageLimits::default());
    let first = start(&runtime, APP_ID);
    grant_storage(
        &runtime.handle(),
        &first,
        APP_ID,
        &[StorageScope::App, StorageScope::Instance],
    );
    let outcome = set_command(&runtime, &first, "app", "shared", "app-data");
    assert!(outcome.ok, "app write failed: {}", outcome.error);
    let outcome = set_command(&runtime, &first, "instance", "scratch", "first-only");
    assert!(outcome.ok, "instance write failed: {}", outcome.error);
    assert_eq!(
        get_command(&runtime, &first, "instance", "scratch").value,
        Some(HostValue::String("first-only".to_owned()))
    );

    let second = start(&runtime, APP_ID);
    grant_storage(
        &runtime.handle(),
        &second,
        APP_ID,
        &[StorageScope::App, StorageScope::Instance],
    );
    assert_eq!(
        get_command(&runtime, &second, "app", "shared").value,
        Some(HostValue::String("app-data".to_owned()))
    );
    assert_eq!(
        get_command(&runtime, &second, "instance", "scratch").value,
        None,
        "another instance must not see ephemeral storage"
    );
    let outcome = set_command(&runtime, &second, "instance", "scratch", "second-only");
    assert!(
        outcome.ok,
        "second instance write failed: {}",
        outcome.error
    );
    assert_eq!(
        get_command(&runtime, &first, "instance", "scratch").value,
        Some(HostValue::String("first-only".to_owned()))
    );

    expect_ok(block_on(runtime.stop_app(&first)));
    assert!(spy.count(&spy.stop_instance_calls) >= 1);
    assert!(
        spy.count(&spy.revoke_access_calls) >= 2,
        "stopping an instance must revoke both scope accesses"
    );
    let after_stop = start(&runtime, APP_ID);
    grant_storage(
        &runtime.handle(),
        &after_stop,
        APP_ID,
        &[StorageScope::App, StorageScope::Instance],
    );
    assert_eq!(
        get_command(&runtime, &after_stop, "app", "shared").value,
        Some(HostValue::String("app-data".to_owned())),
        "stopping an instance must preserve app-persistent data"
    );
    assert_eq!(
        get_command(&runtime, &after_stop, "instance", "scratch").value,
        None,
        "stopping the instance must clear its ephemeral namespace"
    );
    expect_ok(block_on(runtime.stop_app(&second)));
    expect_ok(block_on(runtime.stop_app(&after_stop)));
}

#[test]
fn missing_or_mismatched_storage_grants_are_rejected_before_backend_access() {
    let root = TempRoot::new("grants");
    let (runtime, spy, _storage_root) =
        start_spy_runtime(&root, "storage", StorageLimits::default());
    let instance = start(&runtime, APP_ID);

    let undeclared = lua_call(
        &runtime.handle(),
        &instance,
        "app_get",
        storage_key_input("profile"),
    );
    assert!(!undeclared.ok);
    assert!(
        undeclared.error.contains("CAPABILITY_UNDECLARED")
            && undeclared.error.contains("STORAGE_REJECTED"),
        "unexpected undeclared error: {}",
        undeclared.error
    );
    assert_eq!(spy.count(&spy.read_calls), 0);
    assert_eq!(spy.count(&spy.issue_calls), 0);

    let _subject = expect_ok(runtime.declare_plugin_capabilities(
        &instance,
        APP_ID,
        CapabilityDeclaration::new([
            CapabilityRequest::Storage(StorageScope::App),
            CapabilityRequest::Storage(StorageScope::Instance),
        ]),
    ));
    let declared_only = lua_call(
        &runtime.handle(),
        &instance,
        "app_get",
        storage_key_input("profile"),
    );
    assert!(!declared_only.ok);
    assert!(
        declared_only.error.contains("CAPABILITY_DENIED"),
        "unexpected declared-only error: {}",
        declared_only.error
    );
    assert_eq!(spy.count(&spy.read_calls), 0);
    assert_eq!(spy.count(&spy.issue_calls), 0);

    let _grants = expect_ok(runtime.approve_plugin_capabilities(
        &instance,
        APP_ID,
        [CapabilityGrant::Storage(StorageScope::App)],
    ));
    let app_ok = lua_call(
        &runtime.handle(),
        &instance,
        "app_get",
        storage_key_input("profile"),
    );
    assert!(app_ok.ok, "approved app scope must work: {}", app_ok.error);
    assert_eq!(spy.count(&spy.issue_calls), 1);

    let read_calls = spy.count(&spy.read_calls);
    let mismatched = lua_call(
        &runtime.handle(),
        &instance,
        "instance_get",
        storage_key_input("profile"),
    );
    assert!(!mismatched.ok);
    assert!(
        mismatched.error.contains("CAPABILITY_DENIED"),
        "an app grant must never satisfy instance scope: {}",
        mismatched.error
    );
    assert_eq!(
        spy.count(&spy.read_calls),
        read_calls,
        "denied call must not reach backend"
    );

    let _grants = expect_ok(runtime.approve_plugin_capabilities(
        &instance,
        APP_ID,
        [CapabilityGrant::Storage(StorageScope::Instance)],
    ));
    let instance_ok = lua_call(
        &runtime.handle(),
        &instance,
        "instance_get",
        storage_key_input("profile"),
    );
    assert!(
        instance_ok.ok,
        "approved instance scope must work: {}",
        instance_ok.error
    );
    expect_ok(block_on(runtime.stop_app(&instance)));
}

#[test]
fn plugin_reload_and_host_capability_revocation_revoke_storage_access() {
    let root = TempRoot::new("plugin-reload");
    let (runtime, spy, _storage_root) =
        start_spy_runtime(&root, "storage", StorageLimits::default());
    let app_package = LuaPackage::new("storage.plugin.app", "1.0.0")
        .require(PLUGIN_ID)
        .with_source(PackageSource::inline(
            SERVICE_APP_SOURCE,
            "@storage.plugin.app/init.lua",
        ));
    let plugin_package = LuaPackage::new(PLUGIN_ID, "1.0.0")
        .provide(PLUGIN_ID)
        .with_source(PackageSource::inline(
            PLUGIN_SOURCE,
            "@storage.plugin.service/init.lua",
        ));
    let instance = expect_ok(block_on(
        runtime.start_app(app_package, vec![plugin_package.clone()]),
    ));
    // The caller app is the capability principal. A grant on the provider
    // plugin alone must not authorize the delegated service callback.
    grant_storage(
        &runtime.handle(),
        &instance,
        PLUGIN_ID,
        &[StorageScope::App],
    );
    let undeclared = lua_call(
        &runtime.handle(),
        &instance,
        "plugin_op",
        string_input(&[("op", "set"), ("key", "shared"), ("value", "one")]),
    );
    assert!(!undeclared.ok);
    assert!(
        undeclared.error.contains("CAPABILITY_UNDECLARED"),
        "the provider grant must not authorize the caller: {}",
        undeclared.error
    );
    assert_eq!(spy.count(&spy.issue_calls), 0);

    grant_storage(
        &runtime.handle(),
        &instance,
        "storage.plugin.app",
        &[StorageScope::App],
    );
    let wrote = lua_call(
        &runtime.handle(),
        &instance,
        "plugin_op",
        string_input(&[("op", "set"), ("key", "shared"), ("value", "one")]),
    );
    assert!(wrote.ok, "plugin write failed: {}", wrote.error);
    let read = lua_call(
        &runtime.handle(),
        &instance,
        "plugin_op",
        string_input(&[("op", "get"), ("key", "shared")]),
    );
    assert_eq!(read.value, Some(HostValue::String("one".to_owned())));
    assert_eq!(spy.count(&spy.issue_calls), 1);

    // Revoking the provider's own capability subject never revokes the callers
    // authority, and a provider reload keeps serving the caller's grant.
    let revoked = expect_ok(runtime.revoke_plugin_capabilities(&instance, PLUGIN_ID));
    assert!(revoked >= 1);
    let still_caller = lua_call(
        &runtime.handle(),
        &instance,
        "plugin_op",
        string_input(&[("op", "get"), ("key", "shared")]),
    );
    assert_eq!(
        still_caller.value,
        Some(HostValue::String("one".to_owned()))
    );
    let reloaded = expect_ok(block_on(
        runtime.reload_plugin(&instance, plugin_package.clone()),
    ));
    assert!(reloaded.previous_generation() != reloaded.generation());
    let persisted = lua_call(
        &runtime.handle(),
        &instance,
        "plugin_op",
        string_input(&[("op", "get"), ("key", "shared")]),
    );
    assert_eq!(persisted.value, Some(HostValue::String("one".to_owned())));
    assert_eq!(spy.count(&spy.issue_calls), 1);

    let revoke_before = spy.count(&spy.revoke_access_calls);
    let read_calls_before = spy.count(&spy.read_calls);
    let _revoked = expect_ok(runtime.revoke_instance_capabilities(&instance));
    assert!(spy.count(&spy.revoke_access_calls) > revoke_before);
    let denied = lua_call(
        &runtime.handle(),
        &instance,
        "plugin_op",
        string_input(&[("op", "get"), ("key", "shared")]),
    );
    assert!(!denied.ok);
    assert!(
        denied.error.contains("CAPABILITY_REVOKED"),
        "unexpected instance-revoked error: {}",
        denied.error
    );
    assert_eq!(spy.count(&spy.read_calls), read_calls_before);
    expect_ok(block_on(runtime.stop_app(&instance)));
}

#[test]
fn storage_quota_invalid_key_and_backend_failures_map_without_leaking_paths_or_values() {
    let root = TempRoot::new("quota");
    let limits = match StorageLimits::new(8, 4, 8, 2, 2) {
        Ok(limits) => limits,
        Err(error) => panic!("test limits must be valid: {error}"),
    };
    let (runtime, spy, storage_root) = start_spy_runtime(&root, "storage", limits);
    let instance = start(&runtime, APP_ID);
    grant_storage(&runtime.handle(), &instance, APP_ID, &[StorageScope::App]);
    let root_text = storage_root.to_string_lossy().to_string();

    let ok = set_command(&runtime, &instance, "app", "ok", "1234");
    assert!(ok.ok, "quota-fitting write failed: {}", ok.error);
    assert_eq!(
        get_command(&runtime, &instance, "app", "ok").value,
        Some(HostValue::String("1234".to_owned()))
    );

    let quota = set_command(&runtime, &instance, "app", "sk", "SECRETSECRET");
    assert!(!quota.ok);
    assert!(
        quota.error.contains("STORAGE_QUOTA_EXCEEDED") && quota.error.contains("STORAGE_REJECTED"),
        "unexpected quota error: {}",
        quota.error
    );
    assert!(!quota.error.contains("SECRET"));
    assert!(!quota.error.contains(&root_text));

    for (key, expected) in [
        ("../a", "STORAGE_PATH_ESCAPE"),
        ("bad key", "STORAGE_INVALID_KEY"),
    ] {
        let rejected = set_command(&runtime, &instance, "app", key, "x");
        assert!(!rejected.ok, "`{key}` must be rejected");
        assert!(
            rejected.error.contains(expected),
            "`{key}` expected {expected}, got {}",
            rejected.error
        );
        assert!(!rejected.error.contains(&root_text));
    }

    let conflict = set_command(&runtime, &instance, "app", "ok/child", "y");
    assert!(!conflict.ok);
    assert!(
        conflict.error.contains("STORAGE_KEY_CONFLICT"),
        "unexpected conflict error: {}",
        conflict.error
    );
    assert!(!conflict.error.contains(&root_text));

    let key_quota = set_command(&runtime, &instance, "app", "k2", "z");
    assert!(key_quota.ok, "second key failed: {}", key_quota.error);
    let key_quota = set_command(&runtime, &instance, "app", "k3", "w");
    assert!(!key_quota.ok);
    assert!(
        key_quota.error.contains("STORAGE_QUOTA_EXCEEDED"),
        "unexpected key quota error: {}",
        key_quota.error
    );

    let oversized_list = lua_call(
        &runtime.handle(),
        &instance,
        "app_list",
        HostValue::map([("limit".to_owned(), HostValue::Integer(3))]),
    );
    assert!(!oversized_list.ok);
    assert!(
        oversized_list.error.contains("STORAGE_INVALID_ARGUMENT"),
        "unexpected list limit error: {}",
        oversized_list.error
    );
    assert!(!oversized_list.error.contains(&root_text));
    let escaped_prefix = lua_call(
        &runtime.handle(),
        &instance,
        "app_list",
        HostValue::map([("prefix".to_owned(), HostValue::String("../".to_owned()))]),
    );
    assert!(!escaped_prefix.ok);
    assert!(
        escaped_prefix.error.contains("STORAGE_PATH_ESCAPE"),
        "unexpected prefix error: {}",
        escaped_prefix.error
    );

    let write_calls = spy.count(&spy.write_calls);
    let oversized = lua_call(
        &runtime.handle(),
        &instance,
        "oversized_value",
        HostValue::Null,
    );
    assert!(!oversized.ok);
    assert!(
        oversized.error.contains("VALUE_LIMIT_EXCEEDED")
            || oversized.error.contains("STORAGE_QUOTA_EXCEEDED"),
        "unexpected oversized value error: {}",
        oversized.error
    );
    assert_eq!(spy.count(&spy.write_calls), write_calls);

    let probe = lua_call(
        &runtime.handle(),
        &instance,
        "visibility_probe",
        HostValue::Null,
    );
    assert!(probe.ok);
    assert_eq!(
        probe
            .value
            .as_ref()
            .and_then(|value| value.get("app_scope_nil")),
        Some(&HostValue::Bool(true))
    );
    assert_eq!(
        probe
            .value
            .as_ref()
            .and_then(|value| value.get("instance_scope_nil")),
        Some(&HostValue::Bool(true))
    );
    assert_eq!(
        probe
            .value
            .as_ref()
            .and_then(|value| value.get("storage_other_nil")),
        Some(&HostValue::Bool(true))
    );
    assert!(
        !probe.error.contains(&root_text),
        "no path may cross to Lua"
    );
    expect_ok(block_on(runtime.stop_app(&instance)));
}

#[test]
fn manifest_declared_storage_requests_need_host_approval_and_reject_unsupported_scopes() {
    let root = TempRoot::new("manifest");
    let package_root = root.path().join("manifest-app");
    expect_ok(fs::create_dir_all(&package_root));
    let manifest_source = r#"schema = "manifest/v1"
id = "storage.manifest.app"
kind = "app"
version = "1.0.0"
api_version = 1
engine = "lua5.4"
entry = "init.lua"

[capabilities]
storage = "app"
"#;
    expect_ok(fs::write(package_root.join("app.toml"), manifest_source));
    expect_ok(fs::write(package_root.join("init.lua"), APP_SOURCE));
    let manifest = expect_ok(PackageManifest::parse_file(package_root.join("app.toml")));
    let package = expect_ok(LuaPackage::from_manifest(manifest, &package_root));

    let storage_root = root.path().join("storage");
    let backend = match SpyBackend::open(&storage_root, StorageLimits::default()) {
        Ok(backend) => Arc::new(backend),
        Err(error) => panic!("opening storage failed: {error}"),
    };
    let runtime = open_runtime(&backend);
    let instance = expect_ok(block_on(runtime.start_app(package, Vec::new())));
    assert!(
        expect_ok(runtime.effective_plugin_capabilities(&instance, "storage.manifest.app"))
            .is_empty(),
        "a manifest declaration must never grant authority"
    );
    let denied = lua_call(
        &runtime.handle(),
        &instance,
        "app_get",
        storage_key_input("profile"),
    );
    assert!(!denied.ok);
    assert!(
        denied.error.contains("CAPABILITY_DENIED"),
        "manifest declaration without host approval must deny: {}",
        denied.error
    );
    assert_eq!(backend.count(&backend.read_calls), 0);
    assert_eq!(backend.count(&backend.issue_calls), 0);

    let wrong_scope = runtime.approve_plugin_capabilities(
        &instance,
        "storage.manifest.app",
        [CapabilityGrant::Storage(StorageScope::Instance)],
    );
    assert_eq!(
        match wrong_scope {
            Ok(_) => panic!("approving an undeclared scope must be rejected"),
            Err(error) => error.code(),
        },
        RuntimeErrorCode::CapabilityUndeclared
    );
    let _grants = expect_ok(runtime.approve_plugin_capabilities(
        &instance,
        "storage.manifest.app",
        [CapabilityGrant::Storage(StorageScope::App)],
    ));
    let wrote = set_command(&runtime, &instance, "app", "profile", "manifest");
    assert!(
        wrote.ok,
        "approved manifest request must work: {}",
        wrote.error
    );
    assert_eq!(
        get_command(&runtime, &instance, "app", "profile").value,
        Some(HostValue::String("manifest".to_owned()))
    );

    let unsupported = PackageManifest::parse_str(
        r#"schema = "manifest/v1"
id = "storage.manifest.bad"
kind = "app"
version = "1.0.0"
api_version = 1
engine = "lua5.4"
entry = "init.lua"

[capabilities]
storage = "global"
"#,
    );
    match unsupported {
        Ok(_) => panic!("an unsupported storage scope must be rejected"),
        Err(error) => {
            assert_eq!(error.code(), RuntimeErrorCode::ManifestInvalid);
            assert!(error.message().contains("unknown storage scope"));
        }
    }
    expect_ok(block_on(runtime.stop_app(&instance)));
}

#[test]
fn runtime_drop_and_stop_cleanup_failures_revoke_access_and_never_leak_paths() {
    let root = TempRoot::new("drop");
    let (runtime, spy, storage_root) =
        start_spy_runtime(&root, "storage", StorageLimits::default());
    let instance = start(&runtime, APP_ID);
    grant_storage(
        &runtime.handle(),
        &instance,
        APP_ID,
        &[StorageScope::App, StorageScope::Instance],
    );
    assert!(set_command(&runtime, &instance, "app", "profile", "persisted").ok);
    assert!(set_command(&runtime, &instance, "instance", "scratch", "ephemeral").ok);
    assert_eq!(spy.count(&spy.revoke_access_calls), 0);
    drop(runtime);
    assert!(
        spy.count(&spy.revoke_access_calls) >= 2,
        "dropping the runtime must revoke issued accesses"
    );
    assert!(spy.count(&spy.stop_instance_calls) >= 1);

    // The backend object is reused directly: a new runtime gets a fresh
    // instance identity, reads app-persistent data and never sees stale
    // ephemeral data from the dropped runtime.
    let restarted = open_runtime(&spy);
    let fresh = start(&restarted, APP_ID);
    grant_storage(
        &restarted.handle(),
        &fresh,
        APP_ID,
        &[StorageScope::App, StorageScope::Instance],
    );
    assert_eq!(
        get_command(&restarted, &fresh, "app", "profile").value,
        Some(HostValue::String("persisted".to_owned()))
    );
    assert_eq!(
        get_command(&restarted, &fresh, "instance", "scratch").value,
        None,
        "ephemeral storage from a dropped runtime must not be visible"
    );

    spy.fail_stop.store(true, Ordering::SeqCst);
    let stop_error = match block_on(restarted.stop_app(&fresh)) {
        Ok(_) => panic!("a failed stop cleanup must be reported fail-closed"),
        Err(error) => error,
    };
    assert_eq!(stop_error.code(), RuntimeErrorCode::StorageUnavailable);
    assert!(
        !stop_error.message().contains("/secret/freya-storage-root"),
        "stop diagnostics must not leak the storage path: {}",
        stop_error.message()
    );
    let storage_root_text = storage_root.to_string_lossy().to_string();
    assert!(!stop_error.message().contains(&storage_root_text));
    assert!(spy.count(&spy.revoke_access_calls) >= 4);
    assert!(spy.count(&spy.stop_instance_calls) >= 2);
}

#[test]
fn concurrent_storage_calls_reuse_one_access_and_preserve_each_value() {
    let root = TempRoot::new("concurrent");
    let (runtime, spy, _storage_root) =
        start_spy_runtime(&root, "storage", StorageLimits::default());
    let instance = start(&runtime, APP_ID);
    grant_storage(&runtime.handle(), &instance, APP_ID, &[StorageScope::App]);
    let mut workers = Vec::new();
    for worker in 0..3 {
        let handle = runtime.handle();
        let instance = instance.clone();
        workers.push(thread::spawn(move || {
            for index in 0..4 {
                let key = format!("worker-{worker}-{index}");
                let value = format!("value-{worker}-{index}");
                let set = lua_call(
                    &handle,
                    &instance,
                    "app_set",
                    string_input(&[("key", &key), ("value", &value)]),
                );
                assert!(set.ok, "concurrent write `{key}` failed: {}", set.error);
                let get = lua_call(&handle, &instance, "app_get", storage_key_input(&key));
                assert_eq!(get.value, Some(HostValue::String(value)));
            }
        }));
    }
    for worker in workers {
        if let Err(error) = worker.join() {
            panic!("concurrent storage worker panicked: {error:?}");
        }
    }
    assert_eq!(
        spy.count(&spy.issue_calls),
        1,
        "concurrent calls of one activation must share one issued access"
    );
    let listed = lua_call(
        &runtime.handle(),
        &instance,
        "app_list_all",
        HostValue::Null,
    );
    match listed.value {
        Some(HostValue::Array(entries)) => assert_eq!(entries.len(), 12),
        other => panic!("expected twelve list entries, got {other:?}"),
    }
    expect_ok(block_on(runtime.stop_app(&instance)));
}

#[test]
fn cancelling_a_run_during_a_storage_read_fails_the_run_without_hanging() {
    let root = TempRoot::new("cancel");
    let storage_root = root.path().join("storage");
    let (entered_tx, entered_rx) = sync_channel(1);
    let (release_tx, release_rx) = channel();
    let backend = match SpyBackend::open(&storage_root, StorageLimits::default()) {
        Ok(backend) => {
            *lock(&backend.block_read) = Some(BlockingRead {
                entered: entered_tx,
                release: release_rx,
            });
            Arc::new(backend)
        }
        Err(error) => panic!("opening blocking storage failed: {error}"),
    };
    let runtime = open_runtime(&backend);
    let instance = start(&runtime, APP_ID);
    grant_storage(&runtime.handle(), &instance, APP_ID, &[StorageScope::App]);
    let run = expect_ok(runtime.handle().start_run(
        &instance,
        "app_get",
        storage_key_input("note"),
    ));
    if let Err(error) = entered_rx.recv_timeout(Duration::from_secs(5)) {
        panic!("the storage read never reached the backend: {error}");
    }
    run.cancel();
    let _released = release_tx.send(());
    let outcome = block_on(run.wait());
    match outcome {
        Ok(_) => panic!("a cancelled storage run must not complete"),
        Err(error) => assert_eq!(error.code(), RuntimeErrorCode::RunCancelled),
    }
    expect_ok(block_on(runtime.stop_app(&instance)));
}
