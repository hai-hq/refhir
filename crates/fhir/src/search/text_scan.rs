//! Where a search with `_text`, `_content`, or `:contains` reads when text rows are ready.
//!
//! Each such clause gives the ranges of its terms (`crate::text::probe`). The search reads the text
//! ranges when they hold fewer rows than the narrowest range of the other parameters. It then
//! intersects the ids of the term ranges, adds the resources past the term limit, and reads those
//! resources by id. Every row is still checked, so the answer is exact.
//!
//! The matches are in id order on both paths, so a page does not repeat or skip a match when the
//! choice of path changes between two pages.

use std::collections::BTreeSet;

use refhir_database::Transaction;
use refhir_types::{exact_key, IndexId, Interval};

use super::{choose_index, Clause, RowOrder, Scan};
use crate::catalog::ResourceModel;
use crate::error::FhirError;
use crate::text::{overflow_interval, probe, TextProbe};

/// A text range is counted no further than this many rows.
const COUNT_LIMIT: usize = 20_000;

/// A term range is read for the intersection only when it holds fewer rows than this. A wider one
/// is left to the check.
const MAX_ROWS_INTERSECTED: usize = 20_000;

/// [`choose_index`], with the text rows of the clauses that have them as another choice.
pub(super) fn choose_with_text(
    tx: &mut Transaction,
    model: &ResourceModel,
    clauses: &[Clause],
) -> Result<Scan, FhirError> {
    let probes: Vec<TextProbe> = clauses
        .iter()
        .filter_map(|clause| {
            let Clause::Param {
                name,
                modifier,
                values,
            } = clause
            else {
                return None;
            };
            probe(model, model.ready_param(name)?, modifier.as_deref(), values)
        })
        .collect();
    let mut scan = choose_index(tx, model, clauses, true)?;
    if probes.is_empty() || clauses.iter().any(|clause| matches!(clause, Clause::Id(_))) {
        return Ok(scan);
    }
    scan.order = RowOrder::ById;
    let mut best: Option<(usize, &TextProbe)> = None;
    for text in &probes {
        let size = estimate(tx, text)?;
        if best.is_none_or(|(smallest, _)| size < smallest) {
            best = Some((size, text));
        }
    }
    let Some((size, text)) = best else {
        return Ok(scan);
    };
    if !reads_whole_type(model, &scan) && regular_size(tx, &scan, size)? <= size {
        return Ok(scan);
    }
    let ids = candidates(tx, text)?;
    Ok(Scan {
        index: model.by_id(),
        intervals: ids
            .iter()
            .map(|id| Interval::point(exact_key(id)))
            .collect(),
        proven: None,
        order: RowOrder::ById,
    })
}

fn reads_whole_type(model: &ResourceModel, scan: &Scan) -> bool {
    scan.index == model.by_id() && scan.intervals == [Interval::all()]
}

/// How many rows the other parameters' range holds, counted no further than `limit + 1`.
fn regular_size(tx: &Transaction, scan: &Scan, limit: usize) -> Result<usize, FhirError> {
    let ranges: Vec<(IndexId, Interval)> = scan
        .intervals
        .iter()
        .map(|interval| (scan.index.clone(), interval.clone()))
        .collect();
    Ok(tx
        .index_sizes(&ranges, limit.saturating_add(1))?
        .iter()
        .sum())
}

/// How many rows a text clause reads at most: for each alternative its narrowest term, and the
/// resources past the term limit.
fn estimate(tx: &Transaction, text: &TextProbe) -> Result<usize, FhirError> {
    let mut ranges = vec![(text.index.clone(), overflow_interval())];
    for terms in &text.alternatives {
        ranges.extend(terms.iter().map(|term| (text.index.clone(), term.clone())));
    }
    let sizes = tx.index_sizes(&ranges, COUNT_LIMIT)?;
    let mut sizes = sizes.into_iter();
    let mut total = sizes.next().unwrap_or(0);
    for terms in &text.alternatives {
        let narrowest = sizes.by_ref().take(terms.len()).min().unwrap_or(0);
        total = total.saturating_add(narrowest);
    }
    Ok(total)
}

/// The ids that can match a text clause: for each alternative, the ids in every term range that
/// was read, and the ids past the term limit. Each range read is recorded.
fn candidates(tx: &mut Transaction, text: &TextProbe) -> Result<BTreeSet<String>, FhirError> {
    let mut found = ids_in(tx, &text.index, overflow_interval())?;
    for terms in &text.alternatives {
        if terms.is_empty() {
            continue;
        }
        let ranges: Vec<(IndexId, Interval)> = terms
            .iter()
            .map(|term| (text.index.clone(), term.clone()))
            .collect();
        let sizes = tx.index_sizes(&ranges, MAX_ROWS_INTERSECTED)?;
        let mut order: Vec<usize> = (0..terms.len()).collect();
        order.sort_by_key(|at| sizes[*at]);
        let mut ids = ids_in(tx, &text.index, terms[order[0]].clone())?;
        for at in order.into_iter().skip(1) {
            if ids.is_empty() || sizes[at] >= MAX_ROWS_INTERSECTED {
                break;
            }
            let other = ids_in(tx, &text.index, terms[at].clone())?;
            ids.retain(|id| other.contains(id));
        }
        found.extend(ids);
    }
    Ok(found)
}

fn ids_in(
    tx: &mut Transaction,
    index: &IndexId,
    interval: Interval,
) -> Result<BTreeSet<String>, FhirError> {
    Ok(tx
        .index_range_entries(index, interval)?
        .into_iter()
        .filter_map(|row| row.id.id_str().map(str::to_string))
        .collect())
}
