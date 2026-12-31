//! FHIR resource catalog and operation handlers.
//!
//! Handlers are Rust functions on `Transaction`. Operation names look like `Patient/read`.

mod apply;
mod assume;
mod backfill;
mod basis;
mod builtin;
mod bundle;
mod cards;
mod catalog;
mod compartment;
mod conform;
mod deidentify;
mod document;
mod error;
mod extract;
#[cfg(any(test, feature = "fake-s3"))]
pub mod fake_s3;
mod history;
mod instant;
mod lazy;
mod memory;
mod meta;
mod npm;
mod objects;
mod ops;
mod package;
mod patch;
mod patient_match;
mod prepared;
mod resolve;
mod run;
mod s3;
mod scopes;
mod sdc;
mod search;
mod spatial;
mod submit;
mod summary;
mod terms;
mod text;

#[cfg(test)]
mod tests;

pub use apply::apply_reads;
pub use assume::{fingerprint, ASSUMPTIONS};
pub use backfill::{run_backfills, run_backfills_within, Limits as BackfillLimits};
pub use basis::{basis_arg, token as basis_token, tokens as basis_tokens, BASIS};
pub use builtin::{install_builtin_terminology, BUILTIN_PACKAGE};
pub use bundle::{drop_bodies, head_entries, transaction, version_url, MAX_BATCH_RESPONSE};
pub use catalog::{
    retain_shared_catalogs, shared_catalogs_compiled, Catalog, CatalogClock, CatalogStamp,
    ReferencePolicy,
};
pub use conform::{commit_operation, import_operation, is_conformance_type, repair_conformance};
pub use deidentify::{
    new_pseudonym_key, Action as DeidentifyAction, DeidentifyPolicy, PolicyOverride,
    ResourceDeidentifier, TypePolicy as DeidentifyTypePolicy, DEIDENTIFIED_SCOPE, DEIDENTIFY,
    OBSERVATION_VALUE, PSEUDONYM_KEY,
};
pub use error::{outcome_code, FhirError};
pub use memory::release_unused_memory;
pub use npm::{
    check_install, check_with, install_guard, install_package, install_packages, install_with,
    package_downloads_allowed, packages_installed, parse_package_spec, unexpandable_value_sets,
    NpmRegistry, PackageCheck, PackageFetcher, PackageSpec, DOWNLOAD_VARIABLE,
};
pub use objects::{
    binary_reference, with_content_budget, with_object_references, with_raw_binary, BlobError,
    BlobKey, BlobStore, Listed, LocalBlobStore, Objects, ObjectsOptions, OffloadBinaries,
    RawBinary, S3BlobStore, Swept, BINARY_URL_TTL, OBJECT_EXTENSION, UNAVAILABLE,
};
pub use package::{
    cards_dir, collect_superseded, cross_version_dir, default_r4_registry_specs,
    expression_clash_dir, extension_copies_dir, extra_dir, install_package_dir, ips_package,
    minir4_dir, newer_terminology_dir, patient_match_dir, r4_dir, r4_examples_dir, reload_catalog,
    sdc_dir, share_catalog, stage_package_dir, version_clash_dir, watch_catalog, CatalogWatcher,
    R4_CORE_PACKAGE, SDC_PACKAGE,
};
pub use prepared::{install_prepared, write_prepared, PreparedBundle, BUNDLE_FILE};
pub use refhir_persistence::ConformanceStore;
pub use run::{
    binary_readable, dispatch, import_resource, run, stage_import, stage_transaction,
    stamp_stored_json, RunError, RunResult, CONTROL_ARGS, DELIVERY_STATUS, MAX_OCC_FAILURES,
    PROVENANCE,
};
pub use scopes::{narrow_scopes, scope_allows, ResourceScope};
pub use sdc::criteria_within_scopes;
pub use search::{
    add_param, definitions_stamp, join_repeated, read_criteria, resource_in_compartment,
    take_search_work, Criteria, SortOrder, Work as SearchWork, AND, DEFAULT_COUNT, HANDLING,
    PATIENT_COMPARTMENT,
};
pub use submit::submission_writes;

/// The search index seam: plans, routing, and the terms an index holds.
pub mod search_index {
    pub use crate::search::{
        compartment_term, derived_terms, id_term_prefix, is_key_term, key_term, key_term_range,
        sort_term_prefix, with_route, AccessFilter, IdPage, KeyRanges, Route, RouteCounters,
        RouteKind, RoutePolicy, SearchIndex, SearchIndexError, SearchPath, SearchPlan,
    };
}
pub use terms::INSTANCE;
pub use text::{
    fold, start_text_rows, start_text_rows_within, TextRows, MAX_TERMS, TEXT_ROWS_VERSION,
};
