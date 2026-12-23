//! Host-issued local document search adapter.
//!
//! This module implements the self-contained host-local search capability
//! adapter. It defines:
//!
//! - [`SearchBackend`], the replaceable asynchronous capability port that
//!   issues host authority, revokes it, indexes and removes bounded documents
//!   and performs deterministic ranked search;
//! - [`SearchAdapter`], the default in-memory bounded adapter over a closed
//!   [`SearchPolicy`] and [`SearchLimits`];
//! - [`SearchAccess`], a host-issued, non-forgeable authority bound to one
//!   exact app package id, app instance id and approved collection ids;
//! - [`SearchCollection`], [`SearchDocumentId`], [`SearchDocument`],
//!   [`SearchRequest`] and [`SearchHit`], closed bounded data values;
//! - [`SearchError`] and [`SearchErrorCode`], stable structured failures.
//!
//! # Collection isolation, ranking and bounds
//!
//! The host policy allows an exact bounded set of collections. Issuance binds
//! the approved subset into the access token, and every index, remove and
//! search operation rejects a collection outside that exact scope before
//! touching document state. Each collection owns an isolated document store,
//! so the same document id may exist independently in different collections
//! and a search never observes another collection's documents. Documents are
//! validated closed when built (non-empty bounded identifiers, non-empty
//! title and body without disallowed control characters) and checked against
//! host document byte, duplicate and per-collection count limits on index.
//!
//! Search and listing use purr-kit's core `search::Query`/`Document`/`Bm25`
//! semantics without enabling any purr-kit feature: a blank query lists the
//! collection in document id order with no score, a non-empty query ranks the
//! title at three times the body weight, exact terms outrank prefixes, CJK
//! characters and adjacent pairs are indexed, equal scores keep document id
//! order, and offset/limit pagination applies to that deterministic order.
//! Query text bytes, whitespace-separated term count, hit limit and offset are
//! all bounded fail-closed. Every operation observes host cancellation before
//! and after work and revalidates authority before returning, so a revocation
//! or instance stop fails closed.
//!
//! # Capability authority and lifecycle
//!
//! Capability policy remains host-owned: the adapter defines no Lua binding,
//! no script-reachable token, collection list, host filesystem scan, network
//! transport or vendor dependency. A future runtime wiring approves the
//! applicable host policy or grants and only then calls
//! [`SearchBackend::issue_access`] with the exact resolved app package id, app
//! instance id and approved collections. Stopping an instance calls
//! [`SearchBackend::stop_instance`], permanently revoking every access for
//! that app and instance; plugin unload or reload can revoke one access
//! through [`SearchBackend::revoke_access`]. Runtime Host Capability Broker
//! wiring, a network-backed search driver, the `capability/v1` vocabulary for
//! search grants, a persistent search store and the Lua search SDK remain
//! later milestones.

mod access;
mod adapter;
mod backend;
mod document;
mod error;
mod limits;
mod policy;

pub use access::SearchAccess;
pub use adapter::SearchAdapter;
pub use backend::SearchBackend;
pub use document::{SearchCollection, SearchDocument, SearchDocumentId, SearchHit, SearchRequest};
pub use error::{SearchError, SearchErrorCode};
pub use limits::SearchLimits;
pub use policy::SearchPolicy;
