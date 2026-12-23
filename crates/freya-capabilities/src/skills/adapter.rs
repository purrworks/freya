//! Configurable local skill catalog adapter over host-configured roots.
//!
//! [`SkillAdapter`] owns host-issued authority records and an immutable
//! validated snapshot discovered from the ordered host roots in a
//! [`SkillPolicy`]. Discovery fails closed on malformed, oversized, escaped or
//! symbolic-link entries. Search and listing rank only bounded owned metadata
//! entries; body and resource reads revalidate confined paths and authority.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

use freya_kernel::Cancellation;
use purr_kit::search::{Bm25, Document};

use super::access::{validate_identity, SkillAccess};
use super::backend::SkillBackend;
use super::entry::{SkillEntry, SkillQuery};
use super::error::{SkillError, SkillErrorCode};
use super::frontmatter::parse_skill_file;
use super::path::{
    inspect_path, read_confined_file, validate_directory_name, validate_resource_path,
    validate_skill_name, PathState,
};
use super::root::SkillPolicy;

const MAX_ROOT_ENTRY_SCAN: usize = 4096;

static NEXT_BACKEND_ID: AtomicU64 = AtomicU64::new(1);

/// Local skill catalog adapter with host-issued authority and confined roots.
///
/// Host composition creates it with a complete [`SkillPolicy`], issues access
/// only through [`SkillBackend::issue_access`] after host policy or grants
/// approve the root scope for the resolved app package and app instance, and
/// calls [`SkillBackend::stop_instance`] when an instance stops. The adapter
/// defines no Lua binding, runs no script and exposes no host root or skill
/// directory path through its entries, access token or errors.
///
/// Discovery reads every configured root once at construction and fails closed
/// for any malformed, oversized, non-UTF-8, missing-entry or symbolic-link
/// skill directory. A skill name offered by more than one approved root
/// resolves to the first root in policy order. Search ranks name and
/// description with purr-kit's BM25 index; body and resource reads re-check
/// confinement on every call and revalidate authority after reading.
pub struct SkillAdapter {
    policy: SkillPolicy,
    backend_id: u64,
    catalog: Vec<RootCatalog>,
    inner: Mutex<Inner>,
}

#[derive(Debug)]
struct Inner {
    next_access: u64,
    accesses: BTreeMap<u64, AccessState>,
    stopped_instances: BTreeSet<(String, String)>,
}

impl Inner {
    fn new() -> Self {
        Self {
            next_access: 0,
            accesses: BTreeMap::new(),
            stopped_instances: BTreeSet::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct AccessRecord {
    app_id: String,
    instance_id: String,
    approved_roots: Vec<String>,
}

#[derive(Clone, Debug)]
enum AccessState {
    Active(AccessRecord),
    Revoked(AccessRecord),
}

struct RootCatalog {
    id: String,
    entries: BTreeMap<String, SkillRecord>,
}

struct SkillRecord {
    entry: SkillEntry,
    directory_name: String,
    root_path: PathBuf,
}

impl SkillAdapter {
    /// Creates a skill adapter with a complete policy and discovers its
    /// bounded catalog.
    ///
    /// Every configured root is scanned deterministically and validated
    /// fail-closed. The first root in policy order wins when the same skill
    /// name appears in multiple roots, while every root is still validated.
    ///
    /// # Errors
    ///
    /// Returns [`SkillErrorCode::InvalidConfig`] for unusable limits or an
    /// empty root policy, [`SkillErrorCode::InvalidRoot`] for unusable roots,
    /// and discovery failures with stable [`SkillErrorCode`] values for
    /// malformed, missing, oversized, non-UTF-8 or escaped entries.
    pub fn new(policy: SkillPolicy) -> Result<Self, SkillError> {
        policy.limits().validate()?;
        policy.validate_complete()?;
        let catalog = discover_catalog(&policy)?;
        Ok(Self {
            policy,
            backend_id: NEXT_BACKEND_ID.fetch_add(1, Ordering::Relaxed),
            catalog,
            inner: Mutex::new(Inner::new()),
        })
    }

    /// Returns the configured host skill policy.
    pub fn policy(&self) -> &SkillPolicy {
        &self.policy
    }

    fn authorize(&self, inner: &Inner, access: &SkillAccess) -> Result<AccessRecord, SkillError> {
        if access.backend_id() != self.backend_id {
            return Err(access_denied(
                "the skill access was not issued by this skill adapter",
            ));
        }
        let state = inner.accesses.get(&access.access_id()).ok_or_else(|| {
            access_denied("the skill access is unknown or was not issued by this adapter")
        })?;
        let record = match state {
            AccessState::Active(record) => record,
            AccessState::Revoked(_) => {
                return Err(revoked(
                    "the skill access has been revoked or its instance stopped",
                ));
            }
        };
        if record.app_id != access.app_id()
            || record.instance_id != access.instance_id()
            || record.approved_roots.as_slice() != access.approved_roots()
        {
            return Err(access_denied(
                "the skill access does not match the authority issued by this adapter",
            ));
        }
        Ok(record.clone())
    }

    fn authorized_records(&self, record: &AccessRecord) -> Vec<&SkillRecord> {
        let mut merged: BTreeMap<&str, &SkillRecord> = BTreeMap::new();
        for root in &self.catalog {
            if !record
                .approved_roots
                .iter()
                .any(|approved| approved == &root.id)
            {
                continue;
            }
            for (name, skill) in &root.entries {
                let _entry = merged.entry(name.as_str()).or_insert(skill);
            }
        }
        merged.into_values().collect()
    }

    fn find_record<'a>(&'a self, record: &AccessRecord, name: &str) -> Option<&'a SkillRecord> {
        for root in &self.catalog {
            if !record
                .approved_roots
                .iter()
                .any(|approved| approved == &root.id)
            {
                continue;
            }
            if let Some(skill) = root.entries.get(name) {
                return Some(skill);
            }
        }
        None
    }
}

impl fmt::Debug for SkillAdapter {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SkillAdapter")
            .field("policy", &self.policy)
            .field("roots", &self.catalog.len())
            .finish_non_exhaustive()
    }
}

impl SkillBackend for SkillAdapter {
    fn issue_access(
        &self,
        app_id: &str,
        instance_id: &str,
        approved_roots: &[&str],
    ) -> Result<SkillAccess, SkillError> {
        validate_identity(app_id, instance_id)?;
        if approved_roots.is_empty() {
            return Err(SkillError::new(
                SkillErrorCode::InvalidRequest,
                "a skill access requires at least one approved root id",
            ));
        }
        let mut roots: Vec<String> = Vec::new();
        for root_id in approved_roots {
            if !self.policy.allows_root(root_id) {
                return Err(SkillError::new(
                    SkillErrorCode::RootDenied,
                    format!("skill root id `{root_id}` is not in the host-configured skill policy"),
                ));
            }
            if roots.iter().any(|existing| existing == root_id) {
                return Err(SkillError::new(
                    SkillErrorCode::InvalidRequest,
                    format!("skill root id `{root_id}` is duplicated in the access request"),
                ));
            }
            roots.push((*root_id).to_owned());
        }
        roots.sort();
        let mut inner = lock(&self.inner);
        if inner
            .stopped_instances
            .contains(&(app_id.to_owned(), instance_id.to_owned()))
        {
            return Err(revoked(
                "the app instance has stopped and cannot receive a new skill access",
            ));
        }
        let record = AccessRecord {
            app_id: app_id.to_owned(),
            instance_id: instance_id.to_owned(),
            approved_roots: roots.clone(),
        };
        let access_id = inner
            .next_access
            .checked_add(1)
            .ok_or_else(|| unavailable("the skill access identity space is exhausted"))?;
        inner.next_access = access_id;
        let _previous = inner
            .accesses
            .insert(access_id, AccessState::Active(record));
        Ok(SkillAccess::new(
            self.backend_id,
            access_id,
            app_id.to_owned(),
            instance_id.to_owned(),
            roots,
        ))
    }

    fn revoke_access(&self, access: &SkillAccess) -> bool {
        if access.backend_id() != self.backend_id {
            return false;
        }
        let mut inner = lock(&self.inner);
        let Some(state) = inner.accesses.get_mut(&access.access_id()) else {
            return false;
        };
        let record = match state {
            AccessState::Active(record)
                if record.app_id == access.app_id()
                    && record.instance_id == access.instance_id()
                    && record.approved_roots.as_slice() == access.approved_roots() =>
            {
                record.clone()
            }
            AccessState::Active(_) | AccessState::Revoked(_) => return false,
        };
        *state = AccessState::Revoked(record);
        true
    }

    fn stop_instance(&self, app_id: &str, instance_id: &str) -> Result<usize, SkillError> {
        validate_identity(app_id, instance_id)?;
        let mut inner = lock(&self.inner);
        let _inserted = inner
            .stopped_instances
            .insert((app_id.to_owned(), instance_id.to_owned()));
        let mut revoked_count = 0usize;
        for state in inner.accesses.values_mut() {
            let matches = match state {
                AccessState::Active(record) => {
                    record.app_id == app_id && record.instance_id == instance_id
                }
                AccessState::Revoked(_) => false,
            };
            if matches {
                let record = match state {
                    AccessState::Active(record) => record.clone(),
                    AccessState::Revoked(record) => record.clone(),
                };
                *state = AccessState::Revoked(record);
                revoked_count += 1;
            }
        }
        Ok(revoked_count)
    }

    fn search(
        &self,
        access: &SkillAccess,
        query: SkillQuery,
        cancellation: Option<&Cancellation>,
    ) -> Result<Vec<SkillEntry>, SkillError> {
        let record = {
            let inner = lock(&self.inner);
            self.authorize(&inner, access)?
        };
        check_cancelled(cancellation)?;
        let limits = self.policy.limits();
        validate_query(&query, limits)?;
        let entries = self.authorized_records(&record);
        let limit = query
            .limit_value()
            .unwrap_or_else(|| limits.max_search_entries());
        let offset = query.offset_value();
        let results: Vec<SkillEntry> = if query.text().trim().is_empty() {
            entries
                .into_iter()
                .skip(offset)
                .take(limit)
                .map(|record| record.entry.clone())
                .collect()
        } else {
            let documents: Vec<Document<'_>> = entries
                .iter()
                .map(|record| Document {
                    name: record.entry.name(),
                    description: record.entry.description(),
                })
                .collect();
            let index = Bm25::new(documents);
            let ranked = index.rank(query.text());
            ranked
                .into_iter()
                .skip(offset)
                .take(limit)
                .filter_map(|index| entries.get(index).map(|record| record.entry.clone()))
                .collect()
        };
        check_cancelled(cancellation)?;
        {
            let inner = lock(&self.inner);
            let _record = self.authorize(&inner, access)?;
        }
        Ok(results)
    }

    fn read_body(
        &self,
        access: &SkillAccess,
        name: &str,
        cancellation: Option<&Cancellation>,
    ) -> Result<String, SkillError> {
        let record = {
            let inner = lock(&self.inner);
            self.authorize(&inner, access)?
        };
        check_cancelled(cancellation)?;
        validate_skill_name(name)?;
        let skill = self.find_record(&record, name).ok_or_else(|| {
            SkillError::new(
                SkillErrorCode::NotFound,
                format!("no authorized skill named `{name}` exists"),
            )
        })?;
        let limits = self.policy.limits();
        let bytes = read_confined_file(
            &skill.root_path,
            &[skill.directory_name.as_str(), "SKILL.md"],
            limits.max_skill_file_bytes(),
        )?;
        let source = String::from_utf8(bytes)
            .map_err(|_| invalid_data("the skill file is not valid UTF-8"))?;
        let parsed = parse_skill_file(&source, limits)?;
        if parsed.entry.name() != name || parsed.entry.name() != skill.directory_name {
            return Err(SkillError::new(
                SkillErrorCode::InvalidName,
                "the skill file name no longer matches its catalog entry",
            ));
        }
        check_cancelled(cancellation)?;
        {
            let inner = lock(&self.inner);
            let _record = self.authorize(&inner, access)?;
        }
        Ok(parsed.body)
    }

    fn read_resource(
        &self,
        access: &SkillAccess,
        name: &str,
        relative: &str,
        cancellation: Option<&Cancellation>,
    ) -> Result<Vec<u8>, SkillError> {
        let record = {
            let inner = lock(&self.inner);
            self.authorize(&inner, access)?
        };
        check_cancelled(cancellation)?;
        validate_skill_name(name)?;
        let resource_segments = validate_resource_path(relative)?;
        let skill = self.find_record(&record, name).ok_or_else(|| {
            SkillError::new(
                SkillErrorCode::NotFound,
                format!("no authorized skill named `{name}` exists"),
            )
        })?;
        let mut segments: Vec<&str> = Vec::with_capacity(resource_segments.len() + 1);
        segments.push(skill.directory_name.as_str());
        segments.extend(resource_segments);
        let bytes = read_confined_file(
            &skill.root_path,
            &segments,
            self.policy.limits().max_resource_bytes(),
        )?;
        check_cancelled(cancellation)?;
        {
            let inner = lock(&self.inner);
            let _record = self.authorize(&inner, access)?;
        }
        Ok(bytes)
    }
}

fn discover_catalog(policy: &SkillPolicy) -> Result<Vec<RootCatalog>, SkillError> {
    let limits = policy.limits();
    let mut total_skills = 0usize;
    let mut roots = Vec::new();
    for root in policy.roots() {
        let reader = fs::read_dir(root.path()).map_err(|error| {
            unavailable(format!(
                "cannot read the configured skill root `{}`: {error}",
                root.id()
            ))
        })?;
        let mut scanned = 0usize;
        let mut directories: Vec<String> = Vec::new();
        for entry in reader {
            scanned += 1;
            if scanned > MAX_ROOT_ENTRY_SCAN {
                return Err(limit_error(format!(
                    "a skill root exceeds the {MAX_ROOT_ENTRY_SCAN} entry scan bound"
                )));
            }
            let entry = entry.map_err(|error| {
                unavailable(format!(
                    "cannot read an entry in skill root `{}`: {error}",
                    root.id()
                ))
            })?;
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str() else {
                return Err(invalid_data("a skill root entry name is not valid UTF-8"));
            };
            if name.chars().any(char::is_control) {
                return Err(invalid_data(
                    "a skill root entry name contains control characters",
                ));
            }
            let path = entry.path();
            match inspect_path(&path)? {
                PathState::Dir => {
                    validate_directory_name(name)?;
                    directories.push(name.to_owned());
                }
                PathState::File => {}
                PathState::Missing => {
                    return Err(unavailable(
                        "a skill root entry disappeared while it was being inspected",
                    ));
                }
                PathState::Other => {
                    return Err(invalid_data(
                        "a skill root contains an unsupported filesystem entry",
                    ));
                }
            }
        }
        directories.sort();
        let mut entries = BTreeMap::new();
        for directory in directories {
            total_skills = total_skills.checked_add(1).ok_or_else(|| {
                limit_error("the skill discovery count overflows the address space")
            })?;
            if total_skills > limits.max_skills() {
                return Err(limit_error(format!(
                    "skill discovery exceeds the configured maximum of {} skills",
                    limits.max_skills()
                )));
            }
            let bytes = read_confined_file(
                root.path(),
                &[directory.as_str(), "SKILL.md"],
                limits.max_skill_file_bytes(),
            )?;
            let source = String::from_utf8(bytes)
                .map_err(|_| invalid_data("a skill file is not valid UTF-8"))?;
            let parsed = parse_skill_file(&source, limits)?;
            if parsed.entry.name() != directory {
                return Err(SkillError::new(
                    SkillErrorCode::InvalidName,
                    format!(
                        "skill name `{}` does not match its directory name `{directory}`",
                        parsed.entry.name()
                    ),
                ));
            }
            let _previous = entries.insert(
                parsed.entry.name().to_owned(),
                SkillRecord {
                    entry: parsed.entry,
                    directory_name: directory,
                    root_path: root.path().to_path_buf(),
                },
            );
        }
        roots.push(RootCatalog {
            id: root.id().to_owned(),
            entries,
        });
    }
    Ok(roots)
}

fn validate_query(
    query: &SkillQuery,
    limits: &super::limits::SkillLimits,
) -> Result<(), SkillError> {
    if query.text().len() > limits.max_query_bytes() {
        return Err(SkillError::new(
            SkillErrorCode::QueryTooLarge,
            format!(
                "the skill query exceeds the {} byte limit",
                limits.max_query_bytes()
            ),
        ));
    }
    if query
        .text()
        .chars()
        .any(|character| character.is_control() && !matches!(character, '\t' | '\n' | '\r'))
    {
        return Err(SkillError::new(
            SkillErrorCode::InvalidQuery,
            "the skill query must not contain disallowed control characters",
        ));
    }
    if let Some(limit) = query.limit_value() {
        if limit > limits.max_search_entries() {
            return Err(SkillError::new(
                SkillErrorCode::QueryTooLarge,
                format!(
                    "the skill query limit exceeds the configured maximum of {} entries",
                    limits.max_search_entries()
                ),
            ));
        }
    }
    Ok(())
}

fn check_cancelled(cancellation: Option<&Cancellation>) -> Result<(), SkillError> {
    if cancellation.is_some_and(Cancellation::is_cancelled) {
        return Err(SkillError::new(
            SkillErrorCode::Cancelled,
            "the skill catalog operation was cancelled",
        ));
    }
    Ok(())
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn access_denied(message: impl Into<String>) -> SkillError {
    SkillError::new(SkillErrorCode::AccessDenied, message)
}

fn revoked(message: impl Into<String>) -> SkillError {
    SkillError::new(SkillErrorCode::Revoked, message)
}

fn invalid_data(message: impl Into<String>) -> SkillError {
    SkillError::new(SkillErrorCode::InvalidData, message)
}

fn limit_error(message: impl Into<String>) -> SkillError {
    SkillError::new(SkillErrorCode::LimitExceeded, message)
}

fn unavailable(message: impl Into<String>) -> SkillError {
    SkillError::new(SkillErrorCode::Unavailable, message)
}
