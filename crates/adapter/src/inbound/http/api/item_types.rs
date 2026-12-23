//! The base types, uniques and gems the trade site knows, kept in memory by the items job.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::Response;
use serde::Deserialize;
use utoipa::IntoParams;

use poe_trade_tracker_application::usecase::items::FetchedItems;
use poe_trade_tracker_domain::Realm;
use poe_trade_tracker_domain::items::ItemList;

use super::ApiState;
use super::cache::{self, Cache};
use super::dto::{self, RealmName};
use super::error::{ApiError, Kind, Problem};
use super::extract::{Params, Q};

/// Seconds a client is told to wait before the first fetch is in.
const RETRY_AFTER_S: u64 = 60;

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ItemTypesParams {
    /// poe1 or poe2.
    realm: RealmName,
    /// Only this category, e.g. `gem`. Without it every category comes back, which is
    /// large (tens of thousands of entries). An id the realm doesn't list is a 400.
    category: Option<String>,
}

impl Params for ItemTypesParams {
    const NAMES: &'static str = "realm, category";
}

/// The item types and gems the trade site lists for a realm.
///
/// The service fetches them from the trade site once at start and then daily; `Last-Modified`
/// is when it last did. Does not count as a view.
#[utoipa::path(
    get,
    path = "/api/v1/item-types",
    operation_id = "list_item_types",
    tag = "item-types",
    params(ItemTypesParams),
    responses(
        (status = 200, description = "The entries by category, in the trade site's order.", body = dto::ItemTypeList, headers(("ETag" = String, description = "A hash of the body; send it back as If-None-Match."), ("Last-Modified" = String, description = "When the service fetched the list; If-Modified-Since is honoured when no If-None-Match is sent."), ("Cache-Control" = String, description = "An hour, then stale for ten minutes more."))),
        (status = 304, description = "Not modified: If-None-Match matched the ETag, or If-Modified-Since is not older than Last-Modified. No body.", headers(("ETag" = String, description = "The current ETag."), ("Last-Modified" = String, description = "When the service fetched the list."), ("Cache-Control" = String, description = "An hour, then stale for ten minutes more."))),
        (status = 400, description = "Missing or bad realm, or a category the realm doesn't list.", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "The first fetch from the trade site hasn't succeeded yet (with Retry-After), or the sync is switched off in this deployment (without it).", body = Problem, content_type = "application/problem+json", headers(("Retry-After" = u64, description = "Seconds until it is worth asking again; absent when the sync is switched off."))),
    )
)]
pub async fn get(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Q(params): Q<ItemTypesParams>,
) -> Result<Response, ApiError> {
    let realm = Realm::from(params.realm);
    let Some(fetched) = state.items.get(realm) else {
        return Err(if state.items.is_switched_off() {
            ApiError::item_types_off()
        } else {
            ApiError::item_types_not_ready(RETRY_AFTER_S)
        });
    };
    let wanted = params.category.as_deref();
    if let Some(id) = wanted
        && !fetched.list.categories.iter().any(|c| c.id == id)
    {
        return Err(ApiError::param(
            "this realm lists no such category; its ids come from the unfiltered response",
        ));
    }
    let page = state.item_types.page(realm, &fetched, wanted)?;
    Ok(cache::prepared(
        &headers,
        &page.body,
        &page.etag,
        Cache::Hourly,
        fetched.fetched_at,
    ))
}

/// A serialised answer and its `ETag`.
pub struct Page {
    body: Bytes,
    etag: String,
}

/// The answers built so far, per realm and category, for the list they were built from:
/// a newer fetch replaces the lot, and nothing is serialised twice for one fetch (bar two
/// requests racing for the same page). At most a page per category and one for all of them.
#[derive(Default)]
pub struct Rendered {
    realms: Mutex<HashMap<Realm, Built>>,
}

struct Built {
    fetched_at: i64,
    list: Arc<ItemList>,
    pages: HashMap<Option<String>, Arc<Page>>,
}

impl Rendered {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<Realm, Built>> {
        self.realms.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn page(
        &self,
        realm: Realm,
        fetched: &FetchedItems,
        category: Option<&str>,
    ) -> Result<Arc<Page>, ApiError> {
        let key = category.map(String::from);
        let cached = self
            .lock()
            .get(&realm)
            .filter(|b| Arc::ptr_eq(&b.list, &fetched.list))
            .and_then(|b| b.pages.get(&key).cloned());
        if let Some(page) = cached {
            return Ok(page);
        }
        // Serialised outside the lock: a few MiB of JSON must not hold up other requests.
        let body = serde_json::to_vec(&dto::ItemTypeList::new(realm, &fetched.list, category))
            .map_err(|e| {
                tracing::error!(error = %e, "response serialisation failed");
                ApiError::new(Kind::Internal, "the response could not be written")
            })?;
        let page = Arc::new(Page {
            etag: cache::etag(&body),
            body: Bytes::from(body),
        });
        let mut realms = self.lock();
        let built = realms.entry(realm).or_insert_with(|| Built {
            fetched_at: fetched.fetched_at,
            list: fetched.list.clone(),
            pages: HashMap::new(),
        });
        if Arc::ptr_eq(&built.list, &fetched.list) {
            built.pages.insert(key, page.clone());
        } else if built.fetched_at <= fetched.fetched_at {
            *built = Built {
                fetched_at: fetched.fetched_at,
                list: fetched.list.clone(),
                pages: HashMap::from([(key, page.clone())]),
            };
        }
        // Otherwise the request held a list older than the cache's: it gets its own page and
        // leaves the newer pages alone. A refetch within the same second still replaces it.
        Ok(page)
    }
}
