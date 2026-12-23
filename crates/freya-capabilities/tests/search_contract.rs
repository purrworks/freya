//! Contract tests for the host-issued local search adapter.
//!
//! These tests drive the public `freya-capabilities` search API from outside
//! the crate. They assert deterministic BM25 ranking, prefix and CJK
//! behaviour, collection isolation, bounded identifiers/documents/queries,
//! duplicate and quota rejection, host-issued authority revocation and
//! instance stop, cancellation, post-operation revocation and concurrent
//! safety.

use std::fmt;
use std::future::Future;
use std::sync::{Arc, Barrier};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, JoinHandle};

use freya_capabilities::{
    SearchAccess, SearchAdapter, SearchBackend, SearchCollection, SearchDocument, SearchDocumentId,
    SearchError, SearchErrorCode, SearchHit, SearchLimits, SearchPolicy, SearchRequest,
};
use freya_kernel::Cancellation;

fn expect_ok<T, E: fmt::Display>(result: Result<T, E>, context: &str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("{context}: {error}"),
    }
}

fn expect_err<T, E: fmt::Display>(result: Result<T, E>, context: &str) -> E {
    match result {
        Ok(_) => panic!("{context}: expected an error"),
        Err(error) => error,
    }
}

fn expect_code<T>(
    result: Result<T, SearchError>,
    code: SearchErrorCode,
    context: &str,
) -> SearchError {
    let error = expect_err(result, context);
    assert_eq!(error.code(), code, "{context}: unexpected error code");
    assert!(
        !error.message().is_empty(),
        "{context}: empty error message"
    );
    error
}

fn join<T>(handle: JoinHandle<T>) -> T {
    match handle.join() {
        Ok(value) => value,
        Err(_) => panic!("search worker thread panicked"),
    }
}

fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = Box::pin(future);
    loop {
        let waker = Waker::from(Arc::new(ThreadWaker(thread::current())));
        let mut context = Context::from_waker(&waker);
        match future.as_mut().poll(&mut context) {
            Poll::Ready(output) => return output,
            Poll::Pending => thread::park(),
        }
    }
}

struct ThreadWaker(thread::Thread);

impl Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

fn collection(name: &str) -> SearchCollection {
    expect_ok(SearchCollection::new(name), "create search collection")
}

fn document_id(name: &str) -> SearchDocumentId {
    expect_ok(SearchDocumentId::new(name), "create document id")
}

fn document(collection: &SearchCollection, id: &str, title: &str, body: &str) -> SearchDocument {
    expect_ok(
        SearchDocument::new(
            collection.clone(),
            document_id(id),
            title.to_owned(),
            body.to_owned(),
        ),
        "create search document",
    )
}

fn policy(collections: &[&str], limits: SearchLimits) -> SearchPolicy {
    let mut policy = expect_ok(SearchPolicy::new(limits), "create search policy");
    for name in collections {
        policy = expect_ok(
            policy.with_collection(collection(name)),
            "add search collection",
        );
    }
    policy
}

fn make_adapter(collections: &[&str], limits: SearchLimits) -> SearchAdapter {
    expect_ok(
        SearchAdapter::new(policy(collections, limits)),
        "create search adapter",
    )
}

fn issue(
    adapter: &SearchAdapter,
    app_id: &str,
    instance_id: &str,
    collections: &[&SearchCollection],
) -> SearchAccess {
    let approved: Vec<SearchCollection> = collections
        .iter()
        .map(|collection| (*collection).clone())
        .collect();
    expect_ok(
        adapter.issue_access(app_id, instance_id, &approved),
        "issue search access",
    )
}

fn index(adapter: &SearchAdapter, access: &SearchAccess, doc: SearchDocument) {
    expect_ok(
        block_on(adapter.index_document(access, doc, None)),
        "index search document",
    );
}

fn remove(
    adapter: &SearchAdapter,
    access: &SearchAccess,
    collection: &SearchCollection,
    id: &SearchDocumentId,
) {
    expect_ok(
        block_on(adapter.remove_document(access, collection, id, None)),
        "remove search document",
    );
}

fn search(
    adapter: &SearchAdapter,
    access: &SearchAccess,
    request: SearchRequest,
) -> Vec<SearchHit> {
    expect_ok(
        block_on(adapter.search(access, request, None)),
        "search documents",
    )
}

fn hit_ids(hits: &[SearchHit]) -> Vec<&str> {
    hits.iter()
        .map(|hit| hit.document().id().as_str())
        .collect()
}

#[test]
fn ranked_search_lists_bounded_collections_and_breaks_ties_deterministically() {
    let docs = collection("docs");
    let adapter = make_adapter(&["docs"], SearchLimits::default());
    let access = issue(&adapter, "lua.search.app", "freya.instance.1", &[&docs]);

    index(
        &adapter,
        &access,
        document(&docs, "a", "review", "check the diff"),
    );
    index(
        &adapter,
        &access,
        document(&docs, "b", "archive", "keep old review notes"),
    );
    index(
        &adapter,
        &access,
        document(&docs, "c", "webfetch", "download a page"),
    );
    index(
        &adapter,
        &access,
        document(&docs, "d", "tables", "从 PDF 提取表格"),
    );
    index(
        &adapter,
        &access,
        document(&docs, "tie-b", "same", "identical body"),
    );
    index(
        &adapter,
        &access,
        document(&docs, "tie-a", "same", "identical body"),
    );

    let review = search(
        &adapter,
        &access,
        SearchRequest::new(docs.clone(), "review"),
    );
    assert_eq!(hit_ids(&review), ["a", "b"]);
    assert!(review[0].score().is_some_and(|score| score > 0.0));
    let repeated = search(
        &adapter,
        &access,
        SearchRequest::new(docs.clone(), "review"),
    );
    assert_eq!(hit_ids(&review), hit_ids(&repeated));

    let ties = search(&adapter, &access, SearchRequest::new(docs.clone(), "same"));
    assert_eq!(hit_ids(&ties), ["tie-a", "tie-b"], "ties keep id order");
    assert_eq!(
        ties[0].score(),
        ties[1].score(),
        "tied documents carry equal scores"
    );

    let prefix = search(&adapter, &access, SearchRequest::new(docs.clone(), "web"));
    assert_eq!(hit_ids(&prefix), ["c"]);
    let cjk = search(&adapter, &access, SearchRequest::new(docs.clone(), "表格"));
    assert_eq!(hit_ids(&cjk), ["d"]);

    let listed = search(&adapter, &access, SearchRequest::all(docs.clone()));
    assert_eq!(hit_ids(&listed), ["a", "b", "c", "d", "tie-a", "tie-b"]);
    assert!(listed.iter().all(|hit| hit.score().is_none()));

    let page = search(
        &adapter,
        &access,
        SearchRequest::all(docs.clone()).limit(2).offset(1),
    );
    assert_eq!(hit_ids(&page), ["b", "c"]);
    let ranked_page = search(
        &adapter,
        &access,
        SearchRequest::new(docs.clone(), "review")
            .limit(1)
            .offset(1),
    );
    assert_eq!(hit_ids(&ranked_page), ["b"]);
    assert!(search(&adapter, &access, SearchRequest::all(docs.clone()).limit(0)).is_empty());
    assert!(search(
        &adapter,
        &access,
        SearchRequest::all(docs.clone()).offset(99)
    )
    .is_empty());
    assert!(search(
        &adapter,
        &access,
        SearchRequest::new(docs.clone(), "kubernetes")
    )
    .is_empty());
    assert!(search(&adapter, &access, SearchRequest::new(docs.clone(), "!!!")).is_empty());
    assert_eq!(
        hit_ids(&search(&adapter, &access, SearchRequest::new(docs, "   "))),
        ["a", "b", "c", "d", "tie-a", "tie-b"]
    );
}

#[test]
fn collections_are_exactly_isolated_and_allowlisted() {
    let alpha = collection("alpha");
    let beta = collection("beta");
    let adapter = make_adapter(&["beta", "alpha"], SearchLimits::default());
    assert_eq!(
        adapter
            .policy()
            .collections()
            .iter()
            .map(SearchCollection::as_str)
            .collect::<Vec<_>>(),
        ["alpha", "beta"]
    );

    let alpha_access = issue(&adapter, "lua.search.app", "freya.instance.1", &[&alpha]);
    let beta_access = issue(&adapter, "lua.search.app", "freya.instance.2", &[&beta]);

    index(
        &adapter,
        &alpha_access,
        document(&alpha, "shared", "Alpha doc", "alpha content"),
    );
    index(
        &adapter,
        &beta_access,
        document(&beta, "shared", "Beta doc", "beta content"),
    );

    let alpha_hits = search(&adapter, &alpha_access, SearchRequest::all(alpha.clone()));
    assert_eq!(hit_ids(&alpha_hits), ["shared"]);
    assert_eq!(alpha_hits[0].document().title(), "Alpha doc");
    let beta_hits = search(&adapter, &beta_access, SearchRequest::all(beta.clone()));
    assert_eq!(hit_ids(&beta_hits), ["shared"]);
    assert_eq!(beta_hits[0].document().title(), "Beta doc");

    expect_code(
        block_on(adapter.search(&alpha_access, SearchRequest::all(beta.clone()), None)),
        SearchErrorCode::CollectionDenied,
        "alpha access cannot search beta",
    );
    expect_code(
        block_on(adapter.index_document(
            &alpha_access,
            document(&beta, "other", "Other", "other content"),
            None,
        )),
        SearchErrorCode::CollectionDenied,
        "alpha access cannot index beta",
    );
    expect_code(
        block_on(adapter.remove_document(&alpha_access, &beta, &document_id("shared"), None)),
        SearchErrorCode::CollectionDenied,
        "alpha access cannot remove beta",
    );
    expect_code(
        block_on(adapter.search(&beta_access, SearchRequest::all(alpha.clone()), None)),
        SearchErrorCode::CollectionDenied,
        "beta access cannot search alpha",
    );

    remove(&adapter, &alpha_access, &alpha, &document_id("shared"));
    assert!(search(&adapter, &alpha_access, SearchRequest::all(alpha.clone())).is_empty());
    expect_code(
        block_on(adapter.remove_document(&alpha_access, &alpha, &document_id("shared"), None)),
        SearchErrorCode::DocumentNotFound,
        "removing an absent document fails closed",
    );
    remove(&adapter, &beta_access, &beta, &document_id("shared"));
    assert!(search(&adapter, &beta_access, SearchRequest::all(beta)).is_empty());

    let gamma = collection("gamma");
    expect_code(
        adapter.issue_access("lua.search.app", "freya.instance.3", &[gamma]),
        SearchErrorCode::CollectionDenied,
        "collection outside host policy",
    );
    expect_code(
        adapter.issue_access("lua.search.app", "freya.instance.3", &[]),
        SearchErrorCode::InvalidRequest,
        "empty approved collections",
    );
    expect_code(
        adapter.issue_access(
            "lua.search.app",
            "freya.instance.3",
            &[alpha.clone(), alpha],
        ),
        SearchErrorCode::InvalidRequest,
        "duplicate approved collections",
    );
}

#[test]
fn invalid_and_oversized_documents_and_quotas_fail_closed() {
    expect_code(
        SearchCollection::new(""),
        SearchErrorCode::InvalidIdentifier,
        "empty collection",
    );
    expect_code(
        SearchCollection::new("Bad-Name"),
        SearchErrorCode::InvalidIdentifier,
        "uppercase collection",
    );
    expect_code(
        SearchCollection::new("a..b"),
        SearchErrorCode::InvalidIdentifier,
        "empty collection segment",
    );
    expect_code(
        SearchDocumentId::new("x".repeat(129)),
        SearchErrorCode::InvalidIdentifier,
        "oversized document id",
    );
    assert_eq!(collection("docs.v1_a-b").as_str(), "docs.v1_a-b");

    let docs = collection("docs");
    expect_code(
        SearchDocument::new(docs.clone(), document_id("a"), "   ", "body"),
        SearchErrorCode::InvalidDocument,
        "empty document title",
    );
    expect_code(
        SearchDocument::new(docs.clone(), document_id("a"), "title", ""),
        SearchErrorCode::InvalidDocument,
        "empty document body",
    );
    expect_code(
        SearchDocument::new(docs.clone(), document_id("a"), "bad\u{7}title", "body"),
        SearchErrorCode::InvalidDocument,
        "control in title",
    );
    expect_code(
        SearchDocument::new(docs.clone(), document_id("a"), "title", "bad\u{7}body"),
        SearchErrorCode::InvalidDocument,
        "control in body",
    );
    assert!(
        SearchDocument::new(docs.clone(), document_id("a"), "title", "multi\nline\tbody").is_ok()
    );

    let limits = expect_ok(
        SearchLimits::new(2, 8, 12, 32, 3, 4, 4),
        "custom search limits",
    );
    let adapter = make_adapter(&["docs"], limits);
    let access = issue(&adapter, "lua.search.app", "freya.instance.1", &[&docs]);

    expect_code(
        block_on(adapter.index_document(
            &access,
            document(&docs, "long-title", "123456789", "ok"),
            None,
        )),
        SearchErrorCode::DocumentTooLarge,
        "oversized title",
    );
    expect_code(
        block_on(adapter.index_document(
            &access,
            document(&docs, "long-body", "ok", "1234567890123"),
            None,
        )),
        SearchErrorCode::DocumentTooLarge,
        "oversized body",
    );
    assert!(search(&adapter, &access, SearchRequest::all(docs.clone())).is_empty());

    index(
        &adapter,
        &access,
        document(&docs, "one", "one", "first body"),
    );
    index(
        &adapter,
        &access,
        document(&docs, "two", "two", "second body"),
    );
    expect_code(
        block_on(adapter.index_document(&access, document(&docs, "one", "dup", "dup body"), None)),
        SearchErrorCode::DuplicateDocument,
        "duplicate document id",
    );
    expect_code(
        block_on(adapter.index_document(
            &access,
            document(&docs, "three", "three", "third body"),
            None,
        )),
        SearchErrorCode::QuotaExceeded,
        "collection document quota",
    );
    remove(&adapter, &access, &docs, &document_id("one"));
    index(
        &adapter,
        &access,
        document(&docs, "three", "three", "third body"),
    );
    assert_eq!(
        hit_ids(&search(&adapter, &access, SearchRequest::all(docs))),
        ["three", "two"]
    );
}

#[test]
fn query_bounds_and_invalid_queries_fail_closed() {
    let docs = collection("docs");
    let limits = expect_ok(
        SearchLimits::new(10, 64, 64, 16, 3, 2, 2),
        "custom query limits",
    );
    let adapter = make_adapter(&["docs"], limits);
    let access = issue(&adapter, "lua.search.app", "freya.instance.1", &[&docs]);
    for id in ["01", "02", "03", "04"] {
        index(
            &adapter,
            &access,
            document(&docs, id, "common title", "common body"),
        );
    }

    expect_code(
        block_on(adapter.search(
            &access,
            SearchRequest::new(docs.clone(), "x".repeat(17)),
            None,
        )),
        SearchErrorCode::QueryTooLarge,
        "oversized query bytes",
    );
    expect_code(
        block_on(adapter.search(&access, SearchRequest::new(docs.clone(), "a b c d"), None)),
        SearchErrorCode::QueryTooLarge,
        "too many query terms",
    );
    expect_code(
        block_on(adapter.search(&access, SearchRequest::all(docs.clone()).limit(3), None)),
        SearchErrorCode::QueryTooLarge,
        "hit limit above maximum",
    );
    expect_code(
        block_on(adapter.search(&access, SearchRequest::all(docs.clone()).offset(3), None)),
        SearchErrorCode::QueryTooLarge,
        "offset above maximum",
    );
    expect_code(
        block_on(adapter.search(
            &access,
            SearchRequest::new(docs.clone(), "bad\u{7}query"),
            None,
        )),
        SearchErrorCode::InvalidQuery,
        "control character in query",
    );
    let boundary_query = "z".repeat(16);
    assert!(search(
        &adapter,
        &access,
        SearchRequest::new(docs.clone(), boundary_query)
    )
    .is_empty());
    assert_eq!(
        hit_ids(&search(&adapter, &access, SearchRequest::all(docs.clone()))),
        ["01", "02"],
        "default limit is the bounded maximum"
    );
    let explicit = search(
        &adapter,
        &access,
        SearchRequest::all(docs.clone()).limit(2).offset(2),
    );
    assert_eq!(hit_ids(&explicit), ["03", "04"]);
    assert!(search(&adapter, &access, SearchRequest::all(docs.clone()).limit(0)).is_empty());
}

#[test]
fn authority_revocation_and_instance_stop_are_terminal_and_idempotent() {
    let docs = collection("docs");
    let adapter = make_adapter(&["docs"], SearchLimits::default());
    let other = make_adapter(&["docs"], SearchLimits::default());
    let access = issue(&adapter, "lua.search.app", "freya.instance.1", &[&docs]);
    index(&adapter, &access, document(&docs, "one", "title", "body"));

    expect_code(
        block_on(other.search(&access, SearchRequest::all(docs.clone()), None)),
        SearchErrorCode::AccessDenied,
        "foreign adapter search",
    );
    expect_code(
        block_on(other.index_document(&access, document(&docs, "two", "title", "body"), None)),
        SearchErrorCode::AccessDenied,
        "foreign adapter index",
    );
    assert!(
        !other.revoke_access(&access),
        "foreign revoke returns false"
    );

    let clone = access.clone();
    assert!(adapter.revoke_access(&access));
    assert!(
        !adapter.revoke_access(&access),
        "second revoke returns false"
    );
    expect_code(
        block_on(adapter.search(&clone, SearchRequest::all(docs.clone()), None)),
        SearchErrorCode::Revoked,
        "revoked clone search",
    );
    expect_code(
        block_on(adapter.index_document(&clone, document(&docs, "two", "title", "body"), None)),
        SearchErrorCode::Revoked,
        "revoked clone index",
    );
    expect_code(
        block_on(adapter.remove_document(&clone, &docs, &document_id("one"), None)),
        SearchErrorCode::Revoked,
        "revoked clone remove",
    );

    let first = issue(&adapter, "lua.search.app", "freya.instance.2", &[&docs]);
    let second = issue(&adapter, "lua.search.app", "freya.instance.2", &[&docs]);
    let survivor = issue(&adapter, "lua.search.app", "freya.instance.3", &[&docs]);
    assert_eq!(
        expect_ok(
            adapter.stop_instance("lua.search.app", "freya.instance.2"),
            "stop instance",
        ),
        2
    );
    assert_eq!(
        expect_ok(
            adapter.stop_instance("lua.search.app", "freya.instance.2"),
            "repeat stop instance",
        ),
        0
    );
    for stopped in [&first, &second] {
        expect_code(
            block_on(adapter.search(stopped, SearchRequest::all(docs.clone()), None)),
            SearchErrorCode::Revoked,
            "stopped access",
        );
    }
    expect_code(
        adapter.issue_access(
            "lua.search.app",
            "freya.instance.2",
            std::slice::from_ref(&docs),
        ),
        SearchErrorCode::Revoked,
        "stopped instance issuance",
    );
    assert_eq!(
        search(&adapter, &survivor, SearchRequest::all(docs.clone())).len(),
        1,
        "unrelated instance keeps working"
    );
    expect_code(
        adapter.stop_instance("Bad App", "freya.instance.2"),
        SearchErrorCode::InvalidIdentity,
        "invalid stop identity",
    );
    expect_code(
        adapter.issue_access("Bad App", "freya.instance.9", &[docs]),
        SearchErrorCode::InvalidIdentity,
        "invalid issue identity",
    );
}

#[test]
fn cancellation_is_observed_before_index_remove_and_search() {
    let docs = collection("docs");
    let adapter = make_adapter(&["docs"], SearchLimits::default());
    let access = issue(&adapter, "lua.search.app", "freya.instance.1", &[&docs]);
    let cancellation = Cancellation::new();
    cancellation.cancel();

    expect_code(
        block_on(adapter.index_document(
            &access,
            document(&docs, "one", "title", "body"),
            Some(&cancellation),
        )),
        SearchErrorCode::Cancelled,
        "cancelled index",
    );
    expect_code(
        block_on(adapter.search(
            &access,
            SearchRequest::all(docs.clone()),
            Some(&cancellation),
        )),
        SearchErrorCode::Cancelled,
        "cancelled search",
    );
    expect_code(
        block_on(adapter.remove_document(&access, &docs, &document_id("one"), Some(&cancellation))),
        SearchErrorCode::Cancelled,
        "cancelled remove",
    );
    assert!(search(&adapter, &access, SearchRequest::all(docs.clone())).is_empty());
    index(&adapter, &access, document(&docs, "one", "title", "body"));
    let live = Cancellation::new();
    assert_eq!(
        expect_ok(
            block_on(adapter.search(&access, SearchRequest::all(docs), Some(&live))),
            "uncancelled search",
        )
        .len(),
        1
    );
}

#[test]
fn concurrent_indexing_search_and_revocation_are_safe() {
    let docs = collection("docs");
    let adapter = Arc::new(make_adapter(&["docs"], SearchLimits::default()));
    let access = issue(&adapter, "lua.search.app", "freya.instance.1", &[&docs]);
    let barrier = Arc::new(Barrier::new(5));
    let mut handles = Vec::new();
    for worker in 0..4usize {
        let adapter = Arc::clone(&adapter);
        let access = access.clone();
        let docs = docs.clone();
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            barrier.wait();
            for index in 0..8usize {
                let id = format!("t{worker}-{index}");
                let title = format!("title {worker} {index}");
                let body = format!("body words shared {}", worker * index);
                expect_ok(
                    block_on(adapter.index_document(
                        &access,
                        document(&docs, &id, &title, &body),
                        None,
                    )),
                    "concurrent index",
                );
            }
            worker
        }));
    }
    barrier.wait();
    for (expected, handle) in handles.into_iter().enumerate() {
        assert_eq!(join(handle), expected);
    }
    let all = search(&adapter, &access, SearchRequest::all(docs.clone()));
    assert_eq!(all.len(), 32);
    let ids = hit_ids(&all);
    let mut sorted = ids.clone();
    sorted.sort_unstable();
    assert_eq!(ids, sorted, "listing order is deterministic id order");

    let access_for_revoke = access.clone();
    let adapter_for_revoke = Arc::clone(&adapter);
    let observed = Arc::new(Barrier::new(2));
    let observed_for_worker = Arc::clone(&observed);
    let worker = {
        let adapter = Arc::clone(&adapter);
        let access = access.clone();
        let docs = docs.clone();
        thread::spawn(move || {
            observed_for_worker.wait();
            for iteration in 0..200_000u64 {
                if iteration % 64 == 0 {
                    thread::yield_now();
                }
                match block_on(adapter.search(&access, SearchRequest::all(docs.clone()), None)) {
                    Ok(_) => {}
                    Err(error) => return error.code(),
                }
            }
            panic!("worker never observed revocation");
        })
    };
    observed.wait();
    assert!(adapter_for_revoke.revoke_access(&access_for_revoke));
    assert_eq!(join(worker), SearchErrorCode::Revoked);
    expect_code(
        block_on(adapter.search(&access, SearchRequest::all(docs), None)),
        SearchErrorCode::Revoked,
        "post-revocation search",
    );
}

#[test]
fn policy_and_limit_configuration_is_validated() {
    expect_code(
        SearchLimits::new(0, 1, 1, 1, 1, 1, 1),
        SearchErrorCode::InvalidConfig,
        "zero document limit",
    );
    expect_code(
        SearchLimits::new(1, usize::MAX, 1, 1, 1, 1, 1),
        SearchErrorCode::InvalidConfig,
        "overflowing title and body bounds",
    );

    let empty_policy = expect_ok(SearchPolicy::new(SearchLimits::default()), "empty policy");
    expect_code(
        SearchAdapter::new(empty_policy),
        SearchErrorCode::InvalidConfig,
        "policy with no collections",
    );

    let base = policy(&["docs"], SearchLimits::default());
    expect_code(
        base.with_collection(collection("docs")),
        SearchErrorCode::InvalidConfig,
        "duplicate collection in policy",
    );
}

#[test]
fn canonical_policy_and_limits_shape() {
    let docs = collection("docs");
    let limits = SearchLimits::default();
    let adapter = make_adapter(&["docs"], limits);
    assert_eq!(adapter.policy().limits(), &limits);
    assert!(adapter.policy().allows_collection(&docs));
    assert!(!adapter.policy().allows_collection(&collection("other")));

    let mut policy = expect_ok(SearchPolicy::new(limits), "policy for collection cap");
    for index in 0..32usize {
        policy = expect_ok(
            policy.with_collection(collection(&format!("collection-{index}"))),
            "add collection under cap",
        );
    }
    assert_eq!(policy.collections().len(), 32);
    expect_code(
        policy.with_collection(collection("collection-overflow")),
        SearchErrorCode::InvalidConfig,
        "collection allowlist cap",
    );
}
