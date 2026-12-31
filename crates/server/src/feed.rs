//! `GET /$changes`: every committed change after a checkpoint, in commit order, as NDJSON.
//!
//! One line for each changed resource. The consumer keeps its checkpoint and sends it as `since`,
//! so the server keeps no state for it. The log is read up to the published snapshot only, where
//! it has no gaps (see `refhir_database::feed`).

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use refhir_database::feed::{self, ReadLimits};
use refhir_database::Database;
use refhir_fhir::Catalog;
use refhir_persistence::DocumentLogEntry;
use refhir_types::Timestamp;
use serde_json::{json, Value};
use tokio::sync::watch;

use crate::http::{AppState, Stop};

/// The response header that holds the next `since`.
pub const CHECKPOINT_HEADER: &str = "x-refhir-checkpoint";

const DEFAULT_COUNT: usize = 1000;
const MAX_COUNT: usize = 10_000;
const MAX_WAIT: Duration = Duration::from_secs(60);
/// Documents read for one response, as a multiple of `_count`, before it ends with what it found.
/// A `_type` filter or the token's scopes can skip most of what is read.
const SCAN_FACTOR: usize = 10;

/// `[events]`: what other systems can follow.
#[derive(Clone, Default)]
pub struct EventsConfig {
    /// Serve `GET /$changes`.
    pub feed_endpoint: bool,
    pub view: EventView,
    /// The key of the de-identified view's pseudonyms. With none, each start makes one, and a
    /// pseudonym changes when the server restarts.
    pub pseudonym_key: Option<String>,
}

impl std::fmt::Debug for EventsConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The key is a secret: it is never printed.
        f.debug_struct("EventsConfig")
            .field("feed_endpoint", &self.feed_endpoint)
            .field("view", &self.view)
            .field("pseudonym_key", &self.pseudonym_key.as_ref().map(|_| "set"))
            .finish()
    }
}

/// How the change feed shows resources.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EventView {
    #[default]
    Full,
    Deidentified,
}

impl EventView {
    pub fn parse(text: &str) -> Result<Self, String> {
        match text {
            "full" => Ok(Self::Full),
            "deidentified" => Ok(Self::Deidentified),
            other => Err(format!(
                "view is \"full\" or \"deidentified\", not \"{other}\""
            )),
        }
    }
}

/// What a served change feed keeps.
pub(crate) struct FeedState {
    /// The newest commit, for a request that waits. `None` outside a runtime.
    newest: Option<watch::Receiver<Timestamp>>,
    key: String,
}

/// The feed's state, when it is served. One commit listener feeds every waiting request, so a
/// request that waits holds no thread and no lock the writer takes.
pub(crate) fn start(
    db: &Arc<Database>,
    config: &EventsConfig,
    stop: &Stop,
) -> Option<Arc<FeedState>> {
    if !config.feed_endpoint {
        return None;
    }
    let key = config
        .pseudonym_key
        .clone()
        .unwrap_or_else(refhir_fhir::new_pseudonym_key);
    let newest = tokio::runtime::Handle::try_current().ok().map(|runtime| {
        let (tx, mut commits) = tokio::sync::mpsc::unbounded_channel();
        db.on_commit(tx);
        let (sender, receiver) = watch::channel(db.latest_ts());
        let stop = stop.clone();
        runtime.spawn(async move {
            loop {
                tokio::select! {
                    commit = commits.recv() => match commit {
                        Some(ts) => {
                            sender.send_if_modified(|newest| {
                                let newer = ts > *newest;
                                if newer {
                                    *newest = ts;
                                }
                                newer
                            });
                        }
                        None => return,
                    },
                    () = stop.stopped() => return,
                }
            }
        });
        receiver
    });
    Some(Arc::new(FeedState { newest, key }))
}

struct Params {
    since: Timestamp,
    count: usize,
    types: Option<BTreeSet<String>>,
    wait: Duration,
}

fn parse(query: Option<&str>) -> Result<Params, String> {
    let mut params = Params {
        since: Timestamp::ZERO,
        count: DEFAULT_COUNT,
        types: None,
        wait: Duration::ZERO,
    };
    for pair in query
        .unwrap_or("")
        .split('&')
        .filter(|pair| !pair.is_empty())
    {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        let value = crate::auth::percent_decode(value);
        match name {
            "since" => {
                params.since = value
                    .parse::<u64>()
                    .ok()
                    .and_then(|ts| Timestamp::from_u64(ts).ok())
                    .ok_or("since is a checkpoint: a whole number from a previous response")?;
            }
            "_count" => {
                params.count = value
                    .parse::<usize>()
                    .ok()
                    .filter(|count| (1..=MAX_COUNT).contains(count))
                    .ok_or(format!("_count is a whole number from 1 to {MAX_COUNT}"))?;
            }
            "_type" => {
                let types: BTreeSet<String> = value
                    .split(',')
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .map(str::to_string)
                    .collect();
                if types.is_empty() {
                    return Err("_type names at least one resource type".into());
                }
                params.types = Some(types);
            }
            "_wait" => {
                let seconds = value
                    .parse::<u64>()
                    .ok()
                    .filter(|seconds| *seconds <= MAX_WAIT.as_secs())
                    .ok_or(format!(
                        "_wait is a number of seconds from 0 to {}",
                        MAX_WAIT.as_secs()
                    ))?;
                params.wait = Duration::from_secs(seconds);
            }
            "access_token" => {}
            other => return Err(format!("$changes does not take the parameter {other}")),
        }
    }
    Ok(params)
}

/// Whether `scopes` let the change feed carry `type_name`: a system scope that reads every
/// resource of the type. A scope limited by a search does not.
fn system_reads(scopes: &[String], type_name: &str) -> bool {
    scopes.iter().any(|scope| {
        scope.starts_with("system/")
            && !scope.contains('?')
            && refhir_fhir::scope_allows(scope, type_name, "read")
    })
}

/// Whether `scopes` let the change feed carry some type. The guard lets a request in on this; the
/// handler checks each type.
pub(crate) fn reads_some_type(scopes: &[String]) -> bool {
    scopes.iter().any(|scope| {
        let head = scope.split('?').next().unwrap_or(scope);
        let type_name = head
            .split('/')
            .nth(1)
            .and_then(|rest| rest.split('.').next())
            .unwrap_or("");
        system_reads(
            scopes,
            if type_name == "*" {
                "Patient"
            } else {
                type_name
            },
        )
    })
}

/// Who may see what, settled before the log is read.
struct Access {
    /// `None` where authorization is off.
    scopes: Option<Vec<String>>,
    types: Option<BTreeSet<String>>,
    deidentified: bool,
    hide_questionnaire_responses: bool,
}

impl Access {
    fn shows(&self, type_name: &str) -> bool {
        if self.hide_questionnaire_responses && type_name == "QuestionnaireResponse" {
            return false;
        }
        if let Some(types) = &self.types {
            if !types.contains(type_name) {
                return false;
            }
        }
        match &self.scopes {
            Some(scopes) => system_reads(scopes, type_name),
            None => true,
        }
    }
}

pub(crate) async fn changes(State(app): State<AppState>, headers: HeaderMap, uri: Uri) -> Response {
    let Some(state) = app.feed.clone() else {
        return crate::http::outcome_response(
            StatusCode::NOT_FOUND,
            "not-supported",
            "the change feed is turned off",
        );
    };
    let query = uri.query();
    let params = match parse(query) {
        Ok(params) => params,
        Err(why) => return crate::http::outcome_response(StatusCode::BAD_REQUEST, "invalid", &why),
    };
    let scopes = crate::auth::enforced(&app, &headers, query)
        .then(|| crate::auth::token_scopes(&app, &headers, query).unwrap_or_default());
    let access = {
        let catalog = app.catalog.read().expect("catalog");
        if let Some(types) = &params.types {
            if let Some(unknown) = types.iter().find(|name| catalog.get(name).is_err()) {
                return crate::http::outcome_response(
                    StatusCode::BAD_REQUEST,
                    "invalid",
                    &format!("_type names {unknown}, which is not a resource type here"),
                );
            }
        }
        if let Some(scopes) = &scopes {
            let refused = match &params.types {
                Some(types) => types
                    .iter()
                    .find(|name| !system_reads(scopes, name))
                    .cloned(),
                None => (!reads_some_type(scopes)).then(|| "any type".to_string()),
            };
            if let Some(type_name) = refused {
                return crate::http::outcome_response(
                    StatusCode::FORBIDDEN,
                    "forbidden",
                    &format!("the change feed needs a system read scope for {type_name}"),
                );
            }
        }
        Access {
            deidentified: app.config.events.view == EventView::Deidentified
                || scopes.as_deref().is_some_and(crate::view::is_deidentified),
            scopes,
            types: params.types.clone(),
            hide_questionnaire_responses: catalog.sdc_archiver(),
        }
    };
    let access = Arc::new(access);
    let deadline = Instant::now() + params.wait;
    let mut newest = state.newest.clone();
    let mut since = params.since;
    let page = loop {
        let (db, catalog, access, key) = (
            app.db.clone(),
            app.catalog.clone(),
            access.clone(),
            state.key.clone(),
        );
        let count = params.count;
        let read = tokio::task::spawn_blocking(move || {
            let catalog = catalog.read().expect("catalog");
            read_page(&db, &catalog, &access, &key, since, count)
        })
        .await;
        let page = match read {
            Ok(Ok(page)) => page,
            Ok(Err(why)) => {
                tracing::error!(error = %why, "change feed read failed");
                return crate::http::outcome_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "exception",
                    "the change feed could not be read",
                );
            }
            Err(_) => {
                return crate::http::outcome_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "exception",
                    "the change feed read stopped",
                )
            }
        };
        let left = deadline.saturating_duration_since(Instant::now());
        let Some(newest) = newest
            .as_mut()
            .filter(|_| page.resources == 0 && page.caught_up && !left.is_zero())
        else {
            break page;
        };
        since = page.through;
        let through = page.through;
        // A long poll waits for a commit, not for the server, so it gives its place back.
        crate::overload::release();
        match tokio::time::timeout(left, newest.wait_for(|ts| *ts > through)).await {
            Ok(Ok(_)) => continue,
            _ => break page,
        }
    };
    audit(&params, &page, access.deidentified);
    respond(&app, &params, page)
}

/// One response's worth of the log.
struct Page {
    body: String,
    resources: usize,
    through: Timestamp,
    caught_up: bool,
}

fn read_page(
    db: &Database,
    catalog: &Catalog,
    access: &Access,
    key: &str,
    since: Timestamp,
    count: usize,
) -> Result<Page, String> {
    let deidentifier = access
        .deidentified
        .then(|| refhir_fhir::ResourceDeidentifier::new(catalog, key.to_string()));
    let mut lookup = None;
    let mut page = Page {
        body: String::new(),
        resources: 0,
        through: since,
        caught_up: false,
    };
    let scan_limit = count.saturating_mul(SCAN_FACTOR);
    let mut scanned = 0usize;
    loop {
        let batch = feed::read(
            db,
            page.through,
            ReadLimits {
                max_documents: count - page.resources,
                index_writes: false,
            },
        )
        .map_err(|err| err.to_string())?;
        for change in &batch.changes {
            scanned += change.documents.len();
            let mut shown = Vec::new();
            for document in &change.documents {
                let type_name = document.id.tablet.as_str();
                if catalog.get(type_name).is_err() || !access.shows(type_name) {
                    continue;
                }
                if !binary_readable(db, catalog, access, document, &mut lookup)? {
                    continue;
                }
                shown.push(document);
            }
            for (position, document) in shown.iter().enumerate() {
                write_line(
                    &mut page.body,
                    document,
                    shown.len(),
                    position,
                    deidentifier.as_ref(),
                )?;
            }
            page.resources += shown.len();
        }
        page.through = batch.through;
        if batch.caught_up() {
            page.caught_up = true;
            return Ok(page);
        }
        if page.resources >= count || scanned >= scan_limit {
            return Ok(page);
        }
    }
}

/// A Binary with a `securityContext` is read as the resource it names is.
fn binary_readable(
    db: &Database,
    catalog: &Catalog,
    access: &Access,
    document: &DocumentLogEntry,
    lookup: &mut Option<refhir_database::Transaction>,
) -> Result<bool, String> {
    let (Some(scopes), Some(text)) = (&access.scopes, document.value.as_deref()) else {
        return Ok(true);
    };
    if document.id.tablet.as_str() != "Binary" || !text.contains("\"securityContext\"") {
        return Ok(true);
    }
    let resource: Value = serde_json::from_str(text).map_err(|err| err.to_string())?;
    let tx = lookup.get_or_insert_with(|| db.begin());
    refhir_fhir::binary_readable(tx, catalog, scopes, &resource).map_err(|err| err.to_string())
}

fn write_line(
    body: &mut String,
    document: &DocumentLogEntry,
    commit_size: usize,
    position: usize,
    deidentifier: Option<&refhir_fhir::ResourceDeidentifier<'_>>,
) -> Result<(), String> {
    let type_name = document.id.tablet.as_str();
    let id = document.id.id_str().unwrap_or("");
    let envelope = json!({
        "key": format!("{type_name}/{id}"),
        "resourceType": type_name,
        "id": id,
        "version": document.ts.to_string(),
        "ts": document.ts.as_u64(),
        "deleted": document.deleted(),
        "commitSize": commit_size,
        "position": position,
    });
    let mut line = serde_json::to_string(&envelope).map_err(|err| err.to_string())?;
    line.pop();
    line.push_str(",\"resource\":");
    match (document.value.as_deref(), deidentifier) {
        (None, _) => line.push_str("null"),
        (Some(text), None) if !text.contains('\n') => line.push_str(text),
        (Some(text), deidentifier) => {
            let mut resource: Value = serde_json::from_str(text).map_err(|err| err.to_string())?;
            if let Some(deidentifier) = deidentifier {
                deidentifier.apply(&mut resource);
            }
            line.push_str(&serde_json::to_string(&resource).map_err(|err| err.to_string())?);
        }
    }
    line.push_str("}\n");
    body.push_str(&line);
    Ok(())
}

/// One audit row for each read, whatever `[audit] reads` says: the feed hands out every change of
/// the types it carries.
fn audit(params: &Params, page: &Page, deidentified: bool) {
    let mut query = format!("since={}&_count={}", params.since.as_u64(), params.count);
    if let Some(types) = &params.types {
        query.push_str("&_type=");
        query.push_str(&types.iter().cloned().collect::<Vec<_>>().join(","));
    }
    let detail = format!(
        "through={} resources={}{}",
        page.through.as_u64(),
        page.resources,
        if deidentified {
            " view=deidentified"
        } else {
            ""
        }
    );
    let single_type = params
        .types
        .as_ref()
        .filter(|types| types.len() == 1)
        .and_then(|types| types.iter().next().cloned());
    crate::governance::audit_feed_read(single_type, query, detail);
}

fn respond(app: &AppState, params: &Params, page: Page) -> Response {
    let mut next = format!("since={}&_count={}", page.through.as_u64(), params.count);
    if let Some(types) = &params.types {
        next.push_str("&_type=");
        next.push_str(&types.iter().cloned().collect::<Vec<_>>().join(","));
    }
    let base = app.public_url();
    let link = format!(
        "<{}/$changes?{next}>; rel=\"next\"",
        base.as_deref().unwrap_or("")
    );
    let mut response = (StatusCode::OK, page.body).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/x-ndjson"),
    );
    if let Ok(value) = HeaderValue::from_str(&page.through.as_u64().to_string()) {
        headers.insert(CHECKPOINT_HEADER, value);
    }
    if let Ok(value) = HeaderValue::from_str(&link) {
        headers.insert(header::LINK, value);
    }
    response
}
