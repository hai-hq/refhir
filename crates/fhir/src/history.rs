use refhir_database::{Revision, Transaction};
use refhir_persistence::{DocumentLogEntry, LogFilter};
use refhir_types::{Interval, TabletId, Timestamp};
use serde_json::{json, Value};

use crate::catalog::{Catalog, ResourceModel};
use crate::error::FhirError;
use crate::ops::decorate;
use crate::run::MAX_PAGE;

pub fn vread(
    tx: &Transaction,
    model: &ResourceModel,
    id: &str,
    version_id: &str,
) -> Result<Value, FhirError> {
    let ts = Timestamp::from_version_id(version_id)
        .map_err(|_| FhirError::Invalid(format!("invalid versionId {version_id}")))?;
    match tx.exact_revision(&model.tablet(), id, ts)? {
        None => Err(FhirError::NotFound(format!(
            "{}/{} version {version_id} not found",
            model.name, id
        ))),
        Some(rev) if rev.deleted => Err(FhirError::Gone(format!(
            "{}/{id} version {version_id} was deleted",
            model.name
        ))),
        Some(rev) => {
            let json = rev.json.unwrap_or(Value::Null);
            Ok(decorate(json, id, Some(rev.ts)))
        }
    }
}

/// The versions of one resource, newest first: a page of `count` (the largest page when not given)
/// after the first `offset`.
pub fn history(
    tx: &mut Transaction,
    model: &ResourceModel,
    id: &str,
    count: Option<usize>,
    offset: usize,
) -> Result<Value, FhirError> {
    let count = page_size(count);
    let mut revisions = tx.history_page(
        &model.tablet(),
        id,
        &model.by_id(),
        offset,
        count.saturating_add(1),
    )?;
    let exists = !revisions.is_empty()
        || (offset > 0
            && !tx
                .history_page(&model.tablet(), id, &model.by_id(), 0, 1)?
                .is_empty());
    if !exists {
        return Err(FhirError::NotFound(format!(
            "{}/{} not found",
            model.name, id
        )));
    }
    let more = revisions.len() > count;
    revisions.truncate(count);
    let entries: Vec<Value> = revisions
        .into_iter()
        .map(|rev| history_entry(model, id, rev))
        .collect();
    let path = format!("{}/{id}/_history", model.name);
    Ok(page_bundle(entries, &path, None, count, offset, more))
}

/// What a history's `_since` names: a version of the server's log, or a moment in time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Since {
    Version(Timestamp),
    /// Milliseconds since 1970.
    Instant(i64),
}

pub fn type_history(
    tx: &mut Transaction,
    model: &ResourceModel,
    since: Option<Since>,
    count: Option<usize>,
    offset: usize,
) -> Result<Value, FhirError> {
    tx.record_span(model.by_id(), Interval::all());
    let tablet = model.tablet();
    let filter = LogFilter {
        only: Some(&tablet),
        except: None,
    };
    let path = format!("{}/_history", model.name);
    log_bundle(tx, Some(model), filter, &path, since, count, offset)
}

pub fn system_history(
    tx: &mut Transaction,
    catalog: &Catalog,
    since: Option<Since>,
    count: Option<usize>,
    offset: usize,
) -> Result<Value, FhirError> {
    for model in catalog.resource_models() {
        tx.record_span(model.by_id(), Interval::all());
    }
    let hidden = catalog
        .sdc_archiver()
        .then(|| TabletId::new("QuestionnaireResponse"));
    let filter = LogFilter {
        only: None,
        except: hidden.as_ref(),
    };
    log_bundle(tx, None, filter, "_history", since, count, offset)
}

/// The largest page when a request names no `_count`, and never more than that.
fn page_size(count: Option<usize>) -> usize {
    count.unwrap_or(MAX_PAGE).min(MAX_PAGE)
}

/// Fewest and most rows read from the log at a time while looking for where a `_since` moment
/// starts.
const LOG_BATCH: (usize, usize) = (32, 4 * MAX_PAGE);

/// A page of the log, newest first, read a page at a time from storage. With a moment for
/// `_since`, the log is read from the end and stops at the newest version written before the
/// moment: everything after that version is listed, and a deletion after it is listed whether it
/// came before the moment or after, as a deletion says nothing of when. Listing a deletion early is
/// a harm no one is done by, where leaving one out would leave a client holding a resource that has
/// gone.
#[allow(clippy::too_many_arguments)]
fn log_bundle(
    tx: &Transaction,
    model: Option<&ResourceModel>,
    filter: LogFilter<'_>,
    path: &str,
    since: Option<Since>,
    count: Option<usize>,
    offset: usize,
) -> Result<Value, FhirError> {
    let count = page_size(count);
    let wanted = count.saturating_add(1);
    let mut page: Vec<(DocumentLogEntry, Option<Value>)> = Vec::new();
    match since {
        None | Some(Since::Version(_)) => {
            let start = match since {
                Some(Since::Version(ts)) => ts,
                _ => Timestamp::ZERO,
            };
            for row in tx.log_page(start, filter, offset, wanted)? {
                let json = parsed(&row);
                page.push((row, json));
            }
        }
        Some(Since::Instant(moment)) => {
            let mut kept = 0usize;
            let mut read = 0usize;
            'log: loop {
                let batch = offset
                    .saturating_add(wanted)
                    .saturating_sub(kept)
                    .clamp(LOG_BATCH.0, LOG_BATCH.1);
                let rows = tx.log_page(Timestamp::ZERO, filter, read, batch)?;
                let last = rows.len() < batch;
                read += rows.len();
                for row in rows {
                    let json = parsed(&row);
                    if json
                        .as_ref()
                        .and_then(written_at)
                        .is_some_and(|at| at < moment)
                    {
                        break 'log;
                    }
                    kept += 1;
                    if kept > offset {
                        page.push((row, json));
                        if page.len() == wanted {
                            break 'log;
                        }
                    }
                }
                if last {
                    break;
                }
            }
        }
    }
    let more = page.len() > count;
    page.truncate(count);
    let mut entries = Vec::with_capacity(page.len());
    for (row, json) in page {
        let type_name = row.id.tablet.as_str();
        let Some(id) = row.id.id_str() else {
            continue;
        };
        let rev = Revision {
            ts: row.ts,
            prev_ts: row.prev_ts,
            deleted: row.value.is_none(),
            json,
        };
        let placeholder;
        let model = match model {
            Some(model) => model,
            None => {
                placeholder = ResourceModel::new(type_name.to_string());
                &placeholder
            }
        };
        entries.push(history_entry(model, id, rev));
    }
    Ok(page_bundle(entries, path, since, count, offset, more))
}

/// A history bundle of one page, with a `next` link while more remain. `total` is given only when
/// this page shows where the history ends, as counting all of it would read all of it, and FHIR
/// does not ask a history for one.
fn page_bundle(
    entries: Vec<Value>,
    path: &str,
    since: Option<Since>,
    count: usize,
    offset: usize,
    more: bool,
) -> Value {
    let url = |at: usize| {
        let mut query = format!("{path}?_count={count}");
        match since {
            Some(Since::Version(ts)) => query.push_str(&format!("&_since={ts}")),
            Some(Since::Instant(ms)) => {
                query.push_str(&format!("&_since={}", crate::instant::format(ms)))
            }
            None => {}
        }
        if at > 0 {
            query.push_str(&format!("&_offset={at}"));
        }
        query
    };
    let mut links = vec![json!({"relation": "self", "url": url(offset)})];
    if more {
        links.push(json!({"relation": "next", "url": url(offset + count)}));
    }
    let mut bundle = json!({
        "resourceType": "Bundle",
        "type": "history",
        "link": links,
    });
    if !more && (offset == 0 || !entries.is_empty()) {
        bundle["total"] = json!(offset + entries.len());
    }
    bundle["entry"] = json!(entries);
    bundle
}

/// The JSON of a version of the log. A deletion has none.
fn parsed(row: &DocumentLogEntry) -> Option<Value> {
    row.value
        .as_deref()
        .and_then(|text| serde_json::from_str(text).ok())
}

/// When a version of the log was written, if it says: the `meta.lastUpdated` it carries. A version
/// from before the server kept times has none.
fn written_at(json: &Value) -> Option<i64> {
    crate::instant::parse(json.pointer("/meta/lastUpdated")?.as_str()?)
}

fn history_entry(model: &ResourceModel, id: &str, rev: Revision) -> Value {
    let (method, status) = if rev.deleted {
        ("DELETE", "204")
    } else if rev.prev_ts.is_none() {
        ("POST", "201")
    } else {
        ("PUT", "200")
    };
    let mut entry = json!({
        "request": {"method": method, "url": format!("{}/{id}", model.name)},
        "response": {
            "status": status,
            "etag": format!("W/\"{}\"", rev.ts),
            "location": format!("{}/{id}/_history/{}", model.name, rev.ts)
        }
    });
    if let Some(json) = rev.json {
        entry["resource"] = decorate(json, id, Some(rev.ts));
    }
    entry
}
