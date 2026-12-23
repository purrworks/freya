//! In-memory bounded host-local search adapter over host-issued authority.
//!
//! [`SearchAdapter`] owns host-issued authority records, the host-configured
//! closed [`SearchPolicy`] and bounded in-memory collections of
//! [`SearchDocument`] values. It carries no Lua, provider, frontend, kernel or
//! runtime type and opens no network connection or host filesystem scan. A
//! future network-backed search driver would be a separate replaceable
//! [`SearchBackend`] implementation.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

use async_trait::async_trait;
use freya_kernel::Cancellation;
use purr_kit::search::{Bm25, Document};

use super::access::{validate_identity, SearchAccess};
use super::backend::SearchBackend;
use super::document::{
    SearchCollection, SearchDocument, SearchDocumentId, SearchHit, SearchRequest,
};
use super::error::{SearchError, SearchErrorCode};
use super::limits::SearchLimits;
use super::policy::SearchPolicy;

static NEXT_BACKEND_ID: AtomicU64 = AtomicU64::new(1);

/// In-memory bounded search adapter with host-issued collection authority.
///
/// Host composition creates it with a complete [`SearchPolicy`], issues
/// access only through [`SearchBackend::issue_access`] after host policy or
/// grants approve the collection scope for the resolved app package and app
/// instance, and calls [`SearchBackend::stop_instance`] when an instance
/// stops. Collections are isolated index namespaces: an access approves exact
/// collection ids and every index, remove and search operation rejects an
/// unapproved collection before touching documents. Indexed documents live in
/// memory for the adapter lifetime; stopping an instance revokes authority but
/// does not delete host-owned collection documents.
///
/// Ranking is deterministic: documents are indexed in sorted document id
/// order using purr-kit BM25 with the title as the weighted name field and the
/// body as the description field, equal scores keep id order, and pagination
/// is applied after ranking or listing. All operations observe cancellation
/// and revalidate authority before returning.
pub struct SearchAdapter {
    policy: SearchPolicy,
    backend_id: u64,
    inner: Mutex<Inner>,
}

#[derive(Debug)]
struct Inner {
    next_access: u64,
    accesses: BTreeMap<u64, AccessState>,
    stopped_instances: BTreeSet<(String, String)>,
    collections: BTreeMap<SearchCollection, CollectionState>,
}

impl Inner {
    fn new(collection_ids: &[SearchCollection]) -> Self {
        let collections = collection_ids
            .iter()
            .map(|collection| (collection.clone(), CollectionState::default()))
            .collect();
        Self {
            next_access: 0,
            accesses: BTreeMap::new(),
            stopped_instances: BTreeSet::new(),
            collections,
        }
    }
}

#[derive(Debug, Default)]
struct CollectionState {
    documents: BTreeMap<SearchDocumentId, SearchDocument>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct AccessRecord {
    app_id: String,
    instance_id: String,
    approved_collections: Vec<SearchCollection>,
}

#[derive(Clone, Debug)]
enum AccessState {
    Active(AccessRecord),
    Revoked(AccessRecord),
}

impl SearchAdapter {
    /// Creates an in-memory search adapter with a complete host policy.
    ///
    /// # Errors
    ///
    /// Returns [`SearchErrorCode::InvalidConfig`] when the limits are unusable
    /// or the policy allows no collections.
    pub fn new(policy: SearchPolicy) -> Result<Self, SearchError> {
        policy.limits().validate()?;
        policy.validate_complete()?;
        let inner = Inner::new(policy.collections());
        Ok(Self {
            policy,
            backend_id: NEXT_BACKEND_ID.fetch_add(1, Ordering::Relaxed),
            inner: Mutex::new(inner),
        })
    }

    /// Returns the configured host search policy.
    pub fn policy(&self) -> &SearchPolicy {
        &self.policy
    }

    fn authorize(&self, inner: &Inner, access: &SearchAccess) -> Result<AccessRecord, SearchError> {
        if access.backend_id() != self.backend_id {
            return Err(access_denied(
                "the search access was not issued by this search adapter",
            ));
        }
        let state = inner.accesses.get(&access.access_id()).ok_or_else(|| {
            access_denied("the search access is unknown or was not issued by this adapter")
        })?;
        let record = match state {
            AccessState::Active(record) => record,
            AccessState::Revoked(_) => {
                return Err(revoked(
                    "the search access has been revoked or its instance stopped",
                ));
            }
        };
        if record.app_id != access.app_id()
            || record.instance_id != access.instance_id()
            || record.approved_collections.as_slice() != access.approved_collections()
        {
            return Err(access_denied(
                "the search access does not match the authority issued by this adapter",
            ));
        }
        Ok(record.clone())
    }
}

impl fmt::Debug for SearchAdapter {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SearchAdapter")
            .field("policy", &self.policy)
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl SearchBackend for SearchAdapter {
    fn issue_access(
        &self,
        app_id: &str,
        instance_id: &str,
        approved_collections: &[SearchCollection],
    ) -> Result<SearchAccess, SearchError> {
        validate_identity(app_id, instance_id)?;
        if approved_collections.is_empty() {
            return Err(SearchError::new(
                SearchErrorCode::InvalidRequest,
                "a search access requires at least one approved collection",
            ));
        }
        let mut collections: Vec<SearchCollection> = Vec::new();
        for collection in approved_collections {
            if !self.policy.allows_collection(collection) {
                return Err(collection_denied(format!(
                    "search collection `{collection}` is not in the host-configured allowlist"
                )));
            }
            if collections.contains(collection) {
                return Err(SearchError::new(
                    SearchErrorCode::InvalidRequest,
                    format!("search collection `{collection}` is duplicated in the access request"),
                ));
            }
            collections.push(collection.clone());
        }
        collections.sort();
        let mut inner = lock(&self.inner);
        if inner
            .stopped_instances
            .contains(&(app_id.to_owned(), instance_id.to_owned()))
        {
            return Err(revoked(
                "the app instance has stopped and cannot receive a new search access",
            ));
        }
        let record = AccessRecord {
            app_id: app_id.to_owned(),
            instance_id: instance_id.to_owned(),
            approved_collections: collections.clone(),
        };
        let access_id = inner
            .next_access
            .checked_add(1)
            .ok_or_else(|| unavailable("the search access identity space is exhausted"))?;
        inner.next_access = access_id;
        let _previous = inner
            .accesses
            .insert(access_id, AccessState::Active(record));
        Ok(SearchAccess::new(
            self.backend_id,
            access_id,
            app_id.to_owned(),
            instance_id.to_owned(),
            collections,
        ))
    }

    fn revoke_access(&self, access: &SearchAccess) -> bool {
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
                    && record.approved_collections.as_slice() == access.approved_collections() =>
            {
                record.clone()
            }
            AccessState::Active(_) | AccessState::Revoked(_) => return false,
        };
        *state = AccessState::Revoked(record);
        true
    }

    fn stop_instance(&self, app_id: &str, instance_id: &str) -> Result<usize, SearchError> {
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

    async fn index_document(
        &self,
        access: &SearchAccess,
        document: SearchDocument,
        cancellation: Option<&Cancellation>,
    ) -> Result<(), SearchError> {
        check_cancelled(cancellation)?;
        let record = {
            let inner = lock(&self.inner);
            self.authorize(&inner, access)?
        };
        check_cancelled(cancellation)?;
        if !record
            .approved_collections
            .iter()
            .any(|collection| collection == document.collection())
        {
            return Err(collection_denied(format!(
                "search collection `{}` is not approved by this access authority",
                document.collection()
            )));
        }
        let limits = self.policy.limits();
        if document.title().len() > limits.max_title_bytes() {
            return Err(SearchError::new(
                SearchErrorCode::DocumentTooLarge,
                format!(
                    "the search document title exceeds the {} byte limit",
                    limits.max_title_bytes()
                ),
            ));
        }
        if document.body().len() > limits.max_body_bytes() {
            return Err(SearchError::new(
                SearchErrorCode::DocumentTooLarge,
                format!(
                    "the search document body exceeds the {} byte limit",
                    limits.max_body_bytes()
                ),
            ));
        }
        {
            let mut inner = lock(&self.inner);
            let _record = self.authorize(&inner, access)?;
            check_cancelled(cancellation)?;
            let collection = inner
                .collections
                .get_mut(document.collection())
                .ok_or_else(|| {
                    collection_denied(format!(
                        "search collection `{}` is not configured in the host policy",
                        document.collection()
                    ))
                })?;
            if collection.documents.contains_key(document.id()) {
                return Err(SearchError::new(
                    SearchErrorCode::DuplicateDocument,
                    format!(
                        "search document `{}` already exists in collection `{}`",
                        document.id(),
                        document.collection()
                    ),
                ));
            }
            if collection.documents.len() >= limits.max_documents_per_collection() {
                return Err(SearchError::new(
                    SearchErrorCode::QuotaExceeded,
                    format!(
                        "search collection `{}` exceeds the configured maximum of {} documents",
                        document.collection(),
                        limits.max_documents_per_collection()
                    ),
                ));
            }
            let id = document.id().clone();
            let _previous = collection.documents.insert(id, document);
        }
        check_cancelled(cancellation)?;
        {
            let inner = lock(&self.inner);
            let _record = self.authorize(&inner, access)?;
        }
        Ok(())
    }

    async fn remove_document(
        &self,
        access: &SearchAccess,
        collection: &SearchCollection,
        id: &SearchDocumentId,
        cancellation: Option<&Cancellation>,
    ) -> Result<(), SearchError> {
        check_cancelled(cancellation)?;
        let record = {
            let inner = lock(&self.inner);
            self.authorize(&inner, access)?
        };
        check_cancelled(cancellation)?;
        if !record
            .approved_collections
            .iter()
            .any(|approved| approved == collection)
        {
            return Err(collection_denied(format!(
                "search collection `{collection}` is not approved by this access authority"
            )));
        }
        {
            let mut inner = lock(&self.inner);
            let _record = self.authorize(&inner, access)?;
            check_cancelled(cancellation)?;
            let state = inner.collections.get_mut(collection).ok_or_else(|| {
                collection_denied(format!(
                    "search collection `{collection}` is not configured in the host policy"
                ))
            })?;
            if state.documents.remove(id).is_none() {
                return Err(SearchError::new(
                    SearchErrorCode::DocumentNotFound,
                    format!("search document `{id}` does not exist in collection `{collection}`"),
                ));
            }
        }
        check_cancelled(cancellation)?;
        {
            let inner = lock(&self.inner);
            let _record = self.authorize(&inner, access)?;
        }
        Ok(())
    }

    async fn search(
        &self,
        access: &SearchAccess,
        request: SearchRequest,
        cancellation: Option<&Cancellation>,
    ) -> Result<Vec<SearchHit>, SearchError> {
        check_cancelled(cancellation)?;
        let record = {
            let inner = lock(&self.inner);
            self.authorize(&inner, access)?
        };
        check_cancelled(cancellation)?;
        if !record
            .approved_collections
            .iter()
            .any(|approved| approved == request.collection())
        {
            return Err(collection_denied(format!(
                "search collection `{}` is not approved by this access authority",
                request.collection()
            )));
        }
        let limits = self.policy.limits();
        validate_query(&request, limits)?;
        let documents: Vec<SearchDocument> = {
            let inner = lock(&self.inner);
            let _record = self.authorize(&inner, access)?;
            let state = inner.collections.get(request.collection()).ok_or_else(|| {
                collection_denied(format!(
                    "search collection `{}` is not configured in the host policy",
                    request.collection()
                ))
            })?;
            state.documents.values().cloned().collect()
        };
        let limit = request
            .limit_value()
            .unwrap_or_else(|| limits.max_hit_limit());
        let offset = request.offset_value();
        let hits: Vec<SearchHit> = if request.text().trim().is_empty() {
            documents
                .into_iter()
                .skip(offset)
                .take(limit)
                .map(|document| SearchHit::new(document, None))
                .collect()
        } else {
            let index_documents: Vec<Document<'_>> = documents
                .iter()
                .map(|document| Document {
                    name: document.title(),
                    description: document.body(),
                })
                .collect();
            let index = Bm25::new(index_documents);
            let ranked = index.rank_with_scores(request.text());
            ranked
                .into_iter()
                .skip(offset)
                .take(limit)
                .filter_map(|(index, score)| {
                    documents
                        .get(index)
                        .cloned()
                        .map(|document| SearchHit::new(document, Some(score)))
                })
                .collect()
        };
        check_cancelled(cancellation)?;
        {
            let inner = lock(&self.inner);
            let _record = self.authorize(&inner, access)?;
        }
        Ok(hits)
    }
}

fn validate_query(request: &SearchRequest, limits: &SearchLimits) -> Result<(), SearchError> {
    if request.text().len() > limits.max_query_bytes() {
        return Err(SearchError::new(
            SearchErrorCode::QueryTooLarge,
            format!(
                "the search query exceeds the {} byte limit",
                limits.max_query_bytes()
            ),
        ));
    }
    if request
        .text()
        .chars()
        .any(|character| character.is_control() && !matches!(character, '\t' | '\n' | '\r'))
    {
        return Err(SearchError::new(
            SearchErrorCode::InvalidQuery,
            "the search query must not contain disallowed control characters",
        ));
    }
    if request.text().split_whitespace().count() > limits.max_query_terms() {
        return Err(SearchError::new(
            SearchErrorCode::QueryTooLarge,
            format!(
                "the search query exceeds the configured maximum of {} terms",
                limits.max_query_terms()
            ),
        ));
    }
    if let Some(limit) = request.limit_value() {
        if limit > limits.max_hit_limit() {
            return Err(SearchError::new(
                SearchErrorCode::QueryTooLarge,
                format!(
                    "the search hit limit exceeds the configured maximum of {} hits",
                    limits.max_hit_limit()
                ),
            ));
        }
    }
    if request.offset_value() > limits.max_offset() {
        return Err(SearchError::new(
            SearchErrorCode::QueryTooLarge,
            format!(
                "the search offset exceeds the configured maximum of {}",
                limits.max_offset()
            ),
        ));
    }
    Ok(())
}

fn check_cancelled(cancellation: Option<&Cancellation>) -> Result<(), SearchError> {
    if cancellation.is_some_and(Cancellation::is_cancelled) {
        return Err(SearchError::new(
            SearchErrorCode::Cancelled,
            "the search operation was cancelled",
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

fn access_denied(message: impl Into<String>) -> SearchError {
    SearchError::new(SearchErrorCode::AccessDenied, message)
}

fn revoked(message: impl Into<String>) -> SearchError {
    SearchError::new(SearchErrorCode::Revoked, message)
}

fn collection_denied(message: impl Into<String>) -> SearchError {
    SearchError::new(SearchErrorCode::CollectionDenied, message)
}

fn unavailable(message: impl Into<String>) -> SearchError {
    SearchError::new(SearchErrorCode::Unavailable, message)
}
