//! Host-controlled package-local Lua module loading and per-realm caching.
//!
//! App Managed realms receive a host-provided `require` that resolves relative
//! module names under one canonical package module root. It accepts only
//! UTF-8 Lua text files (`.lua`), rejects path traversal and symlink escapes,
//! bounds module source size, enforces `require` cycles and runs module chunks
//! under the realm's owner thread, instruction hook and memory limit.
//!
//! The module cache is realm-local and stores only successfully loaded module
//! values. A failed module load rolls back its cache entries, callbacks, tasks
//! and streams; an entry load failure and realm close clear the cache. Module
//! failures name the requested module and bound their diagnostics, and never
//! embed the absolute host module root or resolved target path. Module chunk
//! names use the safe `@module/<module-name>` form.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, MutexGuard};

use mlua::chunk::ChunkMode;
use mlua::{Function, Lua, RegistryKey, Table, Value};

use crate::error::{LuaHostError, LuaHostErrorCode};
use crate::realm::{instruction_limit_error, InstructionMeter, SdkState};
use crate::registration::CallbackId;

const MAX_MODULE_NAME_BYTES: usize = 128;
const MAX_MODULE_SEGMENTS: usize = 16;
const MAX_MODULE_LOADING_DEPTH: usize = 64;
const MAX_MODULE_DIAGNOSTIC_BYTES: usize = 512;

pub(crate) struct ModuleLoader {
    max_module_bytes: usize,
    state: Mutex<ModuleLoaderState>,
}

struct ModuleLoaderState {
    root: Option<PathBuf>,
    cache: BTreeMap<PathBuf, RegistryKey>,
    insertion_order: Vec<PathBuf>,
    loading: Vec<LoadingFrame>,
}

struct LoadingFrame {
    key: PathBuf,
    name: String,
    cache_order_len: usize,
    first_callback: CallbackId,
    task_mark: u64,
    stream_mark: u64,
}

struct ResolvedModule {
    absolute: PathBuf,
    relative_key: PathBuf,
}

impl ModuleLoader {
    pub(crate) fn new(max_module_bytes: usize) -> Self {
        Self {
            max_module_bytes,
            state: Mutex::new(ModuleLoaderState {
                root: None,
                cache: BTreeMap::new(),
                insertion_order: Vec::new(),
                loading: Vec::new(),
            }),
        }
    }

    pub(crate) fn max_module_bytes(&self) -> usize {
        self.max_module_bytes
    }

    /// Binds the loader to the next entry's canonical module root.
    ///
    /// Configuring a new entry clears every cached module from the previous
    /// entry, so module state is always tied to the current package load.
    pub(crate) fn configure(&self, lua: &Lua, root: Option<PathBuf>) {
        let removed = {
            let mut guard = lock(&self.state);
            guard.root = root;
            clear_entries(&mut guard)
        };
        release_registry_values(lua, removed);
    }

    /// Clears every package module cache entry and the active module root.
    pub(crate) fn clear(&self, lua: &Lua) {
        let removed = {
            let mut guard = lock(&self.state);
            guard.root = None;
            clear_entries(&mut guard)
        };
        release_registry_values(lua, removed);
    }
}

/// Installs the immutable App Managed `require` global.
///
/// `require` stays reachable through global lookup while direct assignment to
/// the global is rejected with `VALUE_INVALID`. Other global assignments keep
/// their normal Lua behaviour.
pub(crate) fn install(
    lua: &Lua,
    state: &Arc<SdkState>,
    meter: &Arc<InstructionMeter>,
) -> Result<(), LuaHostError> {
    let require_state = Arc::clone(state);
    let require_meter = Arc::clone(meter);
    let require = lua
        .create_function(move |lua, name: Value| -> mlua::Result<Value> {
            require_module(lua, &require_state, &require_meter, name).map_err(mlua::Error::external)
        })
        .map_err(install_error)?;
    install_immutable_require(lua, require)
}

fn install_immutable_require(lua: &Lua, require: Function) -> Result<(), LuaHostError> {
    let globals = lua.globals();
    globals
        .raw_set("require", Value::Nil)
        .map_err(install_error)?;
    let index_require = require.clone();
    let index = lua
        .create_function(
            move |_lua, (_table, key): (Table, Value)| -> mlua::Result<Value> {
                match key {
                    Value::String(name) if name.to_str().ok().as_deref() == Some("require") => {
                        Ok(Value::Function(index_require.clone()))
                    }
                    _ => Ok(Value::Nil),
                }
            },
        )
        .map_err(install_error)?;
    let newindex = lua
        .create_function(
            move |_lua, (table, key, value): (Table, Value, Value)| -> mlua::Result<()> {
                if let Value::String(name) = &key {
                    if name.to_str().ok().as_deref() == Some("require") {
                        return Err(mlua::Error::external(LuaHostError::new(
                            LuaHostErrorCode::ValueInvalid,
                            "require is read-only",
                        )));
                    }
                }
                table.raw_set(key, value)
            },
        )
        .map_err(install_error)?;
    let metatable = lua.create_table().map_err(install_error)?;
    metatable.set("__index", index).map_err(install_error)?;
    metatable
        .set("__newindex", newindex)
        .map_err(install_error)?;
    metatable
        .set("__metatable", "freya app-managed globals")
        .map_err(install_error)?;
    globals
        .set_metatable(Some(metatable))
        .map_err(install_error)?;
    Ok(())
}

fn require_module(
    lua: &Lua,
    state: &Arc<SdkState>,
    meter: &Arc<InstructionMeter>,
    name_value: Value,
) -> Result<Value, LuaHostError> {
    let name = match name_value {
        Value::String(string) => match string.to_str() {
            Ok(text) => text.to_string(),
            Err(_) => {
                return Err(LuaHostError::new(
                    LuaHostErrorCode::ModuleInvalid,
                    "module name must be valid UTF-8",
                ))
            }
        },
        other => {
            return Err(LuaHostError::new(
                LuaHostErrorCode::ModuleInvalid,
                format!(
                    "module name must be a string, got a Lua {}",
                    other.type_name()
                ),
            ))
        }
    };
    let candidates = parse_module_candidates(&name)?;
    let root = {
        let guard = lock(&state.modules.state);
        guard.root.clone()
    };
    let Some(root) = root else {
        return Err(module_error(
            LuaHostErrorCode::ModuleInvalid,
            &name,
            "cannot be loaded because the package has no module root",
        ));
    };
    let resolved = resolve_module_target(&root, &candidates, &name)?;
    {
        let guard = lock(&state.modules.state);
        if let Some(registry) = guard.cache.get(&resolved.relative_key) {
            return lua
                .registry_value::<Value>(registry)
                .map_err(|error| module_internal_error(&name, &error));
        }
        if let Some(index) = guard
            .loading
            .iter()
            .position(|frame| frame.key == resolved.relative_key)
        {
            let chain = cycle_chain(&guard.loading[index..], &name);
            return Err(module_error(
                LuaHostErrorCode::ModuleCycle,
                &name,
                &format!("forms a require cycle: {chain}"),
            ));
        }
        if guard.loading.len() >= MAX_MODULE_LOADING_DEPTH {
            return Err(module_error(
                LuaHostErrorCode::ModuleLimitExceeded,
                &name,
                &format!("exceeds the maximum require depth of {MAX_MODULE_LOADING_DEPTH}"),
            ));
        }
    }
    let source = read_module_source(&resolved.absolute, &name, state.modules.max_module_bytes())?;
    let frame = LoadingFrame {
        key: resolved.relative_key.clone(),
        name: name.clone(),
        cache_order_len: {
            let guard = lock(&state.modules.state);
            guard.insertion_order.len()
        },
        first_callback: state.next_callback.load(Ordering::Relaxed),
        task_mark: state.tasks.next_mark(),
        stream_mark: state.streams.next_mark(),
    };
    {
        let mut guard = lock(&state.modules.state);
        guard.loading.push(frame);
    }
    let outcome = execute_module(lua, meter, &name, &source).and_then(|value| {
        cache_module_value(lua, state, meter, &resolved.relative_key, &name, value)
    });
    match outcome {
        Ok(value) => {
            let mut guard = lock(&state.modules.state);
            let _popped = guard.loading.pop();
            Ok(value)
        }
        Err(error) => {
            rollback_module_frame(lua, state);
            Err(error)
        }
    }
}

fn execute_module(
    lua: &Lua,
    meter: &Arc<InstructionMeter>,
    name: &str,
    source: &str,
) -> Result<Value, LuaHostError> {
    let chunk_name = format!("@module/{name}");
    let result = lua
        .load(source)
        .set_name(chunk_name)
        .set_mode(ChunkMode::Text)
        .call::<Value>(name);
    match result {
        Ok(value) => {
            if meter.exceeded() {
                return Err(instruction_limit_error());
            }
            Ok(value)
        }
        Err(error) => Err(classify_module_error(meter, error, name)),
    }
}

fn cache_module_value(
    lua: &Lua,
    state: &Arc<SdkState>,
    meter: &Arc<InstructionMeter>,
    key: &Path,
    name: &str,
    value: Value,
) -> Result<Value, LuaHostError> {
    let cached = match value {
        Value::Nil => Value::Boolean(true),
        other => other,
    };
    let registry = lua
        .create_registry_value(cached.clone())
        .map_err(|error| classify_module_error(meter, error, name))?;
    let mut guard = lock(&state.modules.state);
    let _previous = guard.cache.insert(key.to_path_buf(), registry);
    guard.insertion_order.push(key.to_path_buf());
    Ok(cached)
}

fn rollback_module_frame(lua: &Lua, state: &Arc<SdkState>) {
    let frame = {
        let mut guard = lock(&state.modules.state);
        guard.loading.pop()
    };
    let Some(frame) = frame else {
        return;
    };
    let removed_keys = {
        let mut guard = lock(&state.modules.state);
        let mut removed = Vec::new();
        while guard.insertion_order.len() > frame.cache_order_len {
            if let Some(added) = guard.insertion_order.pop() {
                if let Some(registry) = guard.cache.remove(&added) {
                    removed.push(registry);
                }
            } else {
                break;
            }
        }
        removed
    };
    release_registry_values(lua, removed_keys);
    {
        let mut callbacks = lock(&state.callbacks);
        callbacks.retain(|id, _| *id < frame.first_callback);
    }
    {
        let mut collecting = lock(&state.collecting);
        if let Some(batch) = collecting.as_mut() {
            let first = frame.first_callback;
            batch.services.retain(|item| item.callback < first);
            batch.events.retain(|item| item.callback < first);
            batch.prompt_sections.retain(|item| item.callback < first);
            batch.hooks.retain(|item| item.callback < first);
            batch.tools.retain(|item| item.callback < first);
            batch.commands.retain(|item| item.callback < first);
            batch.views.retain(|item| item.callback < first);
            batch.actions.retain(|item| item.callback < first);
        }
    }
    state.tasks.rollback_from(frame.task_mark);
    state.streams.rollback_from(frame.stream_mark);
}

fn parse_module_candidates(name: &str) -> Result<Vec<PathBuf>, LuaHostError> {
    if name.is_empty() {
        return Err(module_error(
            LuaHostErrorCode::ModuleInvalid,
            name,
            "must not be empty",
        ));
    }
    if name.len() > MAX_MODULE_NAME_BYTES {
        return Err(module_error(
            LuaHostErrorCode::ModuleInvalid,
            name,
            &format!("must not exceed {MAX_MODULE_NAME_BYTES} bytes"),
        ));
    }
    if name.chars().any(char::is_control) {
        return Err(module_error(
            LuaHostErrorCode::ModuleInvalid,
            name,
            "must not contain control characters",
        ));
    }
    if name.starts_with('/') || name.starts_with('\\') {
        return Err(module_error(
            LuaHostErrorCode::ModulePathEscape,
            name,
            "must be relative to the package module root",
        ));
    }
    let bytes = name.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(module_error(
            LuaHostErrorCode::ModulePathEscape,
            name,
            "must not carry a drive prefix",
        ));
    }
    if name == ".." {
        return Err(module_error(
            LuaHostErrorCode::ModulePathEscape,
            name,
            "must not contain `..` traversal",
        ));
    }
    if name.contains('\\') {
        return Err(module_error(
            LuaHostErrorCode::ModuleInvalid,
            name,
            "must use `.` or `/` module separators, not backslashes",
        ));
    }
    let path_form = name.contains('/');
    let raw_segments = if path_form {
        name.split('/').collect::<Vec<_>>()
    } else {
        name.split('.').collect::<Vec<_>>()
    };
    if raw_segments.len() > MAX_MODULE_SEGMENTS {
        return Err(module_error(
            LuaHostErrorCode::ModuleInvalid,
            name,
            &format!("must not exceed {MAX_MODULE_SEGMENTS} path segments"),
        ));
    }
    for segment in &raw_segments {
        match *segment {
            "" => {
                return Err(module_error(
                    LuaHostErrorCode::ModuleInvalid,
                    name,
                    "must not contain empty segments",
                ))
            }
            "." => {
                return Err(module_error(
                    LuaHostErrorCode::ModuleInvalid,
                    name,
                    "must not contain `.` segments",
                ))
            }
            ".." => {
                return Err(module_error(
                    LuaHostErrorCode::ModulePathEscape,
                    name,
                    "must not contain `..` traversal",
                ))
            }
            _ => {}
        }
    }
    let last_index = raw_segments.len().saturating_sub(1);
    let last = match raw_segments.last() {
        Some(last) => *last,
        None => {
            return Err(module_error(
                LuaHostErrorCode::ModuleInvalid,
                name,
                "must not be empty",
            ))
        }
    };
    let mut candidates = Vec::new();
    if path_form {
        for segment in &raw_segments[..last_index] {
            if !is_valid_module_segment(segment) {
                return Err(module_error(
                    LuaHostErrorCode::ModuleInvalid,
                    name,
                    "contains an invalid path segment",
                ));
            }
        }
        let (filename, explicit_extension) = parse_path_filename(last, name)?;
        let mut primary = PathBuf::new();
        for segment in &raw_segments[..last_index] {
            primary.push(segment);
        }
        primary.push(filename);
        candidates.push(primary);
        if !explicit_extension {
            let mut directory = PathBuf::new();
            for segment in &raw_segments[..last_index] {
                directory.push(segment);
            }
            directory.push(last);
            directory.push("init.lua");
            candidates.push(directory);
        }
    } else {
        for segment in &raw_segments {
            if !is_valid_module_segment(segment) {
                return Err(module_error(
                    LuaHostErrorCode::ModuleInvalid,
                    name,
                    "contains an invalid module segment",
                ));
            }
        }
        let mut primary = PathBuf::new();
        for segment in &raw_segments[..last_index] {
            primary.push(segment);
        }
        primary.push(format!("{last}.lua"));
        candidates.push(primary);
        let mut directory = PathBuf::new();
        for segment in &raw_segments {
            directory.push(segment);
        }
        directory.push("init.lua");
        candidates.push(directory);
    }
    Ok(candidates)
}

fn parse_path_filename(last: &str, name: &str) -> Result<(String, bool), LuaHostError> {
    match last.find('.') {
        Some(dot_index) => {
            if !last.ends_with(".lua") || dot_index != last.len().saturating_sub(4) {
                return Err(module_error(
                    LuaHostErrorCode::ModuleInvalid,
                    name,
                    "must use a `.lua` extension for path-form modules",
                ));
            }
            let stem = &last[..dot_index];
            if !is_valid_module_segment(stem) {
                return Err(module_error(
                    LuaHostErrorCode::ModuleInvalid,
                    name,
                    "contains an invalid module filename",
                ));
            }
            Ok((last.to_string(), true))
        }
        None => {
            if !is_valid_module_segment(last) {
                return Err(module_error(
                    LuaHostErrorCode::ModuleInvalid,
                    name,
                    "contains an invalid module filename",
                ));
            }
            Ok((format!("{last}.lua"), false))
        }
    }
}

fn is_valid_module_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

fn resolve_module_target(
    root: &Path,
    candidates: &[PathBuf],
    name: &str,
) -> Result<ResolvedModule, LuaHostError> {
    for relative in candidates {
        let candidate = root.join(relative);
        match std::fs::canonicalize(&candidate) {
            Ok(canonical) => {
                if !canonical.starts_with(root) {
                    return Err(module_error(
                        LuaHostErrorCode::ModulePathEscape,
                        name,
                        "resolves outside the package module root",
                    ));
                }
                let metadata = std::fs::metadata(&canonical).map_err(|error| {
                    module_error(
                        LuaHostErrorCode::ModuleFailed,
                        name,
                        &format!("could not be inspected: {error}"),
                    )
                })?;
                if !metadata.is_file() {
                    return Err(module_error(
                        LuaHostErrorCode::ModuleInvalid,
                        name,
                        "must resolve to a regular file",
                    ));
                }
                let relative_key = canonical
                    .strip_prefix(root)
                    .map_err(|_| {
                        module_error(
                            LuaHostErrorCode::ModulePathEscape,
                            name,
                            "resolves outside the package module root",
                        )
                    })?
                    .to_path_buf();
                if relative_key.as_os_str().is_empty() {
                    return Err(module_error(
                        LuaHostErrorCode::ModulePathEscape,
                        name,
                        "resolves outside the package module root",
                    ));
                }
                return Ok(ResolvedModule {
                    absolute: canonical,
                    relative_key,
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(module_error(
                    LuaHostErrorCode::ModuleFailed,
                    name,
                    &format!("could not be resolved: {error}"),
                ))
            }
        }
    }
    Err(module_error(
        LuaHostErrorCode::ModuleNotFound,
        name,
        "was not found under the package module root",
    ))
}

fn read_module_source(
    path: &Path,
    name: &str,
    max_module_bytes: usize,
) -> Result<String, LuaHostError> {
    let metadata = std::fs::metadata(path).map_err(|error| {
        module_error(
            LuaHostErrorCode::ModuleFailed,
            name,
            &format!("could not be read: {error}"),
        )
    })?;
    if !metadata.is_file() {
        return Err(module_error(
            LuaHostErrorCode::ModuleInvalid,
            name,
            "must resolve to a regular file",
        ));
    }
    let limit = u64::try_from(max_module_bytes).unwrap_or(u64::MAX);
    if metadata.len() > limit {
        return Err(module_limit_error(name, max_module_bytes));
    }
    let bytes = std::fs::read(path).map_err(|error| {
        module_error(
            LuaHostErrorCode::ModuleFailed,
            name,
            &format!("could not be read: {error}"),
        )
    })?;
    if bytes.len() > max_module_bytes {
        return Err(module_limit_error(name, max_module_bytes));
    }
    if bytes.first() == Some(&0x1b) {
        return Err(module_error(
            LuaHostErrorCode::ModuleInvalid,
            name,
            "is a bytecode chunk; bytecode modules are not supported",
        ));
    }
    if bytes.contains(&0) {
        return Err(module_error(
            LuaHostErrorCode::ModuleInvalid,
            name,
            "contains a NUL byte and is not Lua text",
        ));
    }
    String::from_utf8(bytes).map_err(|_| {
        module_error(
            LuaHostErrorCode::ModuleInvalid,
            name,
            "must contain valid UTF-8 Lua source",
        )
    })
}

fn classify_module_error(meter: &InstructionMeter, error: mlua::Error, name: &str) -> LuaHostError {
    if meter.exceeded() {
        return instruction_limit_error();
    }
    if let Some(external) = error.downcast_ref::<LuaHostError>() {
        let code = external.code();
        match code {
            LuaHostErrorCode::InstructionLimit
            | LuaHostErrorCode::MemoryLimit
            | LuaHostErrorCode::Cancelled
            | LuaHostErrorCode::ModuleNotFound
            | LuaHostErrorCode::ModuleInvalid
            | LuaHostErrorCode::ModulePathEscape
            | LuaHostErrorCode::ModuleCycle
            | LuaHostErrorCode::ModuleFailed
            | LuaHostErrorCode::ModuleLimitExceeded => return external.clone(),
            _ => {
                return module_error(
                    code,
                    name,
                    &format!("failed while loading: [{}] {}", code, external.message()),
                );
            }
        }
    }
    match error {
        mlua::Error::MemoryError(message) => {
            LuaHostError::new(LuaHostErrorCode::MemoryLimit, truncate_diagnostic(&message))
        }
        mlua::Error::SyntaxError { message, .. } => module_error(
            LuaHostErrorCode::ModuleFailed,
            name,
            &format!("failed to compile: {message}"),
        ),
        other => module_error(
            LuaHostErrorCode::ModuleFailed,
            name,
            &format!("failed while executing: {other}"),
        ),
    }
}

fn cycle_chain(loading: &[LoadingFrame], name: &str) -> String {
    let mut chain = String::new();
    for frame in loading {
        if !chain.is_empty() {
            chain.push_str(" -> ");
        }
        chain.push_str(&frame.name);
    }
    if !chain.is_empty() {
        chain.push_str(" -> ");
    }
    chain.push_str(name);
    chain
}

fn module_limit_error(name: &str, max_module_bytes: usize) -> LuaHostError {
    module_error(
        LuaHostErrorCode::ModuleLimitExceeded,
        name,
        &format!("exceeds the module source limit of {max_module_bytes} bytes"),
    )
}

fn module_internal_error(name: &str, error: &mlua::Error) -> LuaHostError {
    module_error(
        LuaHostErrorCode::Internal,
        name,
        &format!("cached value could not be restored: {error}"),
    )
}

fn module_error(code: LuaHostErrorCode, name: &str, detail: &str) -> LuaHostError {
    let message = format!("module {} {detail}", module_label(name));
    LuaHostError::new(code, truncate_diagnostic(&message))
}

fn module_label(name: &str) -> String {
    if name.is_empty() {
        return "name".to_owned();
    }
    let escaped = name
        .chars()
        .flat_map(char::escape_default)
        .collect::<String>();
    format!("`{escaped}`")
}

fn truncate_diagnostic(text: &str) -> String {
    if text.len() <= MAX_MODULE_DIAGNOSTIC_BYTES {
        return text.to_owned();
    }
    let mut end = MAX_MODULE_DIAGNOSTIC_BYTES.saturating_sub(3);
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &text[..end])
}

fn clear_entries(guard: &mut ModuleLoaderState) -> Vec<RegistryKey> {
    guard.loading.clear();
    guard.insertion_order.clear();
    std::mem::take(&mut guard.cache).into_values().collect()
}

fn release_registry_values(lua: &Lua, keys: Vec<RegistryKey>) {
    for key in keys {
        let _removed = lua.remove_registry_value(key);
    }
}

fn install_error(error: mlua::Error) -> LuaHostError {
    LuaHostError::new(
        LuaHostErrorCode::Internal,
        format!("installing the package module loader failed: {error}"),
    )
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dotted_and_path_names_resolve_to_expected_candidates() {
        let dotted = match parse_module_candidates("lib.util") {
            Ok(candidates) => candidates,
            Err(error) => panic!("dotted module name must be valid: {error}"),
        };
        assert_eq!(
            dotted,
            vec![
                PathBuf::from("lib").join("util.lua"),
                PathBuf::from("lib").join("util").join("init.lua"),
            ]
        );
        let path = match parse_module_candidates("lib/util.lua") {
            Ok(candidates) => candidates,
            Err(error) => panic!("path module name must be valid: {error}"),
        };
        assert_eq!(path, vec![PathBuf::from("lib").join("util.lua")]);
        let extensionless = match parse_module_candidates("lib/util") {
            Ok(candidates) => candidates,
            Err(error) => panic!("path form without extension must be valid: {error}"),
        };
        assert_eq!(
            extensionless,
            vec![
                PathBuf::from("lib").join("util.lua"),
                PathBuf::from("lib").join("util").join("init.lua"),
            ]
        );
    }

    #[test]
    fn invalid_names_fail_with_stable_codes() {
        for (name, expected) in [
            ("", LuaHostErrorCode::ModuleInvalid),
            ("lib//util", LuaHostErrorCode::ModuleInvalid),
            ("lib\\util", LuaHostErrorCode::ModuleInvalid),
            ("lib/util.txt", LuaHostErrorCode::ModuleInvalid),
            ("lib/../escape", LuaHostErrorCode::ModulePathEscape),
            ("../escape", LuaHostErrorCode::ModulePathEscape),
            ("/absolute", LuaHostErrorCode::ModulePathEscape),
            ("C:/drive", LuaHostErrorCode::ModulePathEscape),
            ("bad\u{1}name", LuaHostErrorCode::ModuleInvalid),
        ] {
            let error = match parse_module_candidates(name) {
                Ok(_) => panic!("module name `{name}` must be rejected"),
                Err(error) => error,
            };
            assert_eq!(error.code(), expected, "unexpected code for `{name}`");
        }
    }
}
