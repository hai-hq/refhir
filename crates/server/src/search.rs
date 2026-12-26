//! Which searches may use the search index (`[search]`), and the index of this server's tenant.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use axum::http::HeaderMap;
use refhir_database::Database;
use refhir_fhir::search_index::{Route, RouteKind, RoutePolicy, SearchIndex, SearchPath};
use refhir_fhir::Catalog;
use refhir_types::Timestamp;

/// Where searches are answered.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SearchBackend {
    /// The database's own index, for every search.
    #[default]
    Database,
    /// A Tantivy index for each tenant, held by each process.
    Tantivy,
}

impl SearchBackend {
    pub fn parse(name: &str) -> Result<SearchBackend, String> {
        match name {
            "database" => Ok(SearchBackend::Database),
            "tantivy" => Ok(SearchBackend::Tantivy),
            other => Err(format!(
                "search.backend is \"database\" or \"tantivy\", not \"{other}\""
            )),
        }
    }
}

/// `[search]` and `[search.tantivy]`.
#[derive(Clone, Debug)]
pub struct SearchConfig {
    pub backend: SearchBackend,
    /// The kinds of search that may use the index.
    pub route: BTreeSet<RouteKind>,
    /// How far behind the database the index may be before searches use the database.
    pub max_lag: Duration,
    /// The directory that holds a directory for each tenant's index.
    pub tantivy_dir: PathBuf,
}

impl Default for SearchConfig {
    fn default() -> Self {
        Self {
            backend: SearchBackend::Database,
            route: RouteKind::ALL.into_iter().collect(),
            max_lag: Duration::from_secs(2),
            tantivy_dir: PathBuf::from("search"),
        }
    }
}

/// The index of one tenant, and how searches use it.
#[derive(Clone)]
pub(crate) struct SearchSetup {
    pub index: Arc<dyn SearchIndex>,
    pub policy: Arc<RoutePolicy>,
}

impl SearchSetup {
    /// Opens the tenant's index when the backend is Tantivy.
    pub fn open(
        config: &SearchConfig,
        tenant: Option<&str>,
        db: &Arc<Database>,
        catalog: &Arc<RwLock<Catalog>>,
        min_ts_wait: Duration,
    ) -> Option<SearchSetup> {
        if config.backend != SearchBackend::Tantivy {
            return None;
        }
        let dir = config.tantivy_dir.join(tenant_dir(tenant));
        match refhir_search::TantivyIndex::start(&dir, db, catalog.clone()) {
            Ok(index) => Some(SearchSetup {
                index,
                policy: Arc::new(RoutePolicy::new(
                    config.max_lag,
                    min_ts_wait,
                    config.route.clone(),
                )),
            }),
            Err(err) => {
                tracing::error!(
                    dir = %dir.display(),
                    "could not open the search index, so searches use the database: {err}"
                );
                None
            }
        }
    }
}

/// The directory of a tenant's index under `[search.tantivy] dir`.
pub fn tenant_dir(tenant: Option<&str>) -> String {
    match tenant {
        Some(name) => format!("tenant-{name}"),
        None => "default".to_string(),
    }
}

/// A search request's route, and the path that answered it.
pub(crate) struct Routing {
    pub route: Route,
    pub path: Cell<Option<SearchPath>>,
}

tokio::task_local! {
    pub(crate) static ROUTING: Routing;
}

/// The route a plain search request lends to the engine, if the server has an index.
pub(crate) fn routing(
    setup: Option<&SearchSetup>,
    db: &Arc<Database>,
    headers: &HeaderMap,
) -> Option<Routing> {
    let setup = setup?;
    let min_ts = headers
        .get("x-refhir-min-ts")
        .and_then(|value| value.to_str().ok())
        .and_then(|text| text.trim().parse::<u64>().ok())
        .and_then(|min| Timestamp::from_u64(min).ok());
    Some(Routing {
        route: Route {
            index: setup.index.clone(),
            db: db.clone(),
            policy: setup.policy.clone(),
            min_ts,
        },
        path: Cell::new(None),
    })
}

/// The path that answered this request's search, for the request log.
#[derive(Clone, Copy, Debug)]
pub(crate) struct AnsweredBy(pub SearchPath);
