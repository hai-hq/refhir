//! Where a search with `_text` or `:contains` reads when text rows are ready.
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
use refhir_types::{IndexId, Interval};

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
    scan.by_id_order = RowOrder::ById;
    let mut sized = scan.sized;
    let mut best: Option<(usize, &TextProbe)> = None;
    for text in &probes {
        let (size, counted) = estimate(tx, text)?;
        sized += counted;
        if best.is_none_or(|(smallest, _)| size < smallest) {
            best = Some((size, text));
        }
    }
    let Some((size, text)) = best else {
        return Ok(scan);
    };
    if !scan.reads_whole_type(model) {
        let regular = regular_size(tx, &scan, size)?;
        sized += regular;
        if regular <= size {
            scan.sized = sized;
            return Ok(scan);
        }
    }
    let ids = candidates(tx, text, &mut sized)?;
    let mut scan = Scan::by_id(model, ids.into_iter().collect(), RowOrder::ById, false);
    scan.sized = sized;
    Ok(scan)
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
/// resources past the term limit. Also the rows counted to tell.
fn estimate(tx: &Transaction, text: &TextProbe) -> Result<(usize, usize), FhirError> {
    let mut ranges = vec![(text.index.clone(), overflow_interval())];
    for terms in &text.alternatives {
        ranges.extend(terms.iter().map(|term| (text.index.clone(), term.clone())));
    }
    let sizes = tx.index_sizes(&ranges, COUNT_LIMIT)?;
    let counted = sizes.iter().sum();
    let mut sizes = sizes.into_iter();
    let mut total = sizes.next().unwrap_or(0);
    for terms in &text.alternatives {
        let narrowest = sizes.by_ref().take(terms.len()).min().unwrap_or(0);
        total = total.saturating_add(narrowest);
    }
    Ok((total, counted))
}

/// The ids that can match a text clause: for each alternative, the ids in every term range that
/// was read, and the ids past the term limit. Each range read is recorded, and the rows counted
/// are added to `sized`.
fn candidates(
    tx: &mut Transaction,
    text: &TextProbe,
    sized: &mut usize,
) -> Result<BTreeSet<String>, FhirError> {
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
        *sized += sizes.iter().sum::<usize>();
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
