use refhir_persistence::{
    compare_versions, not_in_packages, plan_search_parameter, superseded_package_ids,
    ConformanceStore, ExpansionChange, InstallError, InstallOutcome, InstalledParam, NewExpansion,
    NewPackage, NewSearchParameter, NewStructureDefinition, NewTerminology, PackageRows, ParamPlan,
    ParamStatus, PendingParam, PersistError, PersistenceGlobalKey, RetiredParam, StoredBackfill,
    StoredExpansion, StoredPackage, StoredSearchParameter, StoredStructureDefinition,
    StoredTerminology, CONFORMANCE_PAGE_ROWS,
};
use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};

use crate::{definite, SqlitePersistence};

fn structure_definition_from(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<StoredStructureDefinition> {
    let abstract_flag: i64 = row.get(4)?;
    Ok(StoredStructureDefinition {
        package_id: row.get(0)?,
        url: row.get(1)?,
        type_name: row.get(2)?,
        kind: row.get(3)?,
        is_abstract: abstract_flag != 0,
        json: row.get(5)?,
    })
}

fn terminology_from(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredTerminology> {
    Ok(StoredTerminology {
        package_id: row.get(0)?,
        resource_type: row.get(1)?,
        url: row.get(2)?,
        json: row.get(3)?,
    })
}

fn expansion_from(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredExpansion> {
    Ok(StoredExpansion {
        package_id: row.get(0)?,
        url: row.get(1)?,
        json: row.get(2)?,
    })
}

/// `" AND package_id NOT IN (…)"` for the ids, or nothing when there are none.
fn and_not_in(ids: &[i64]) -> String {
    not_in_packages("package_id", ids)
        .map_or_else(String::new, |condition| format!(" AND {condition}"))
}

impl SqlitePersistence {
    /// Every package stored, the ones a newer version of the same name has replaced included.
    fn all_packages(&self) -> Result<Vec<StoredPackage>, PersistError> {
        let guard = self.read()?;
        let mut stmt = guard
            .connection
            .prepare("SELECT id, name, version, fhir_version FROM packages ORDER BY id")
            .map_err(definite)?;
        let rows = stmt
            .query_map([], |row| {
                Ok(StoredPackage {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    version: row.get(2)?,
                    fhir_version: row.get(3)?,
                })
            })
            .map_err(definite)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(definite)?;
        Ok(rows)
    }

    /// The ids of the packages a newer version has replaced. Their rows stay stored until
    /// [`ConformanceStore::collect_superseded`] removes them, so a process that still serves from
    /// the catalog it loaded before can read them by key, and every list leaves them out.
    fn superseded_ids(&self) -> Result<Vec<i64>, PersistError> {
        Ok(superseded_package_ids(&self.all_packages()?))
    }

    /// What to add to a statement over a table with a `package_id` so that it leaves out the rows
    /// of the replaced packages: the text for `WHERE`, and the text for after another condition.
    fn only_in_force(&self) -> Result<(String, String), PersistError> {
        let and = and_not_in(&self.superseded_ids()?);
        let wher = and.replacen(" AND", " WHERE", 1);
        Ok((wher, and))
    }

    /// Read `select` (a `SELECT` of a table keyed by `(package_id, url)`) a page at a time, in key
    /// order, and hand each page to `visit`. The connection is locked for the query of each page
    /// only, so nothing waits on what `visit` does with the rows, which for a catalog load is
    /// seconds of work.
    fn visit_pages<T>(
        &self,
        select: &str,
        read: impl Fn(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
        key: impl Fn(&T) -> (i64, String),
        visit: &mut dyn FnMut(Vec<T>) -> Result<(), PersistError>,
    ) -> Result<(), PersistError> {
        let (wher, and) = self.only_in_force()?;
        let first =
            format!("{select}{wher} ORDER BY package_id, url LIMIT {CONFORMANCE_PAGE_ROWS}");
        let next = format!(
            "{select} WHERE (package_id, url) > (?1, ?2){and} \
             ORDER BY package_id, url LIMIT {CONFORMANCE_PAGE_ROWS}"
        );
        let mut after: Option<(i64, String)> = None;
        loop {
            let page = {
                let guard = self.read()?;
                let rows = match &after {
                    None => {
                        let mut stmt = guard.connection.prepare(&first).map_err(definite)?;
                        let rows = stmt
                            .query_map([], |row| read(row))
                            .map_err(definite)?
                            .collect::<Result<Vec<_>, _>>()
                            .map_err(definite)?;
                        rows
                    }
                    Some((package_id, url)) => {
                        let mut stmt = guard.connection.prepare(&next).map_err(definite)?;
                        let rows = stmt
                            .query_map(params![package_id, url], |row| read(row))
                            .map_err(definite)?
                            .collect::<Result<Vec<_>, _>>()
                            .map_err(definite)?;
                        rows
                    }
                };
                rows
            };
            let Some(last) = page.last() else {
                return Ok(());
            };
            after = Some(key(last));
            let done = page.len() < CONFORMANCE_PAGE_ROWS;
            visit(page)?;
            if done {
                return Ok(());
            }
        }
    }

    /// The `json` of the row of `table` (a conformance table keyed by `(package_id, url)`) with
    /// this key. It runs on a reader, so a request that reads a definition does not queue behind
    /// a write.
    fn row_json(
        &self,
        table: &str,
        package_id: i64,
        url: &str,
    ) -> Result<Option<String>, PersistError> {
        let guard = self.read()?;
        // The same three statements run again and again, so each is prepared once per connection.
        let mut statement = guard
            .connection
            .prepare_cached(&format!(
                "SELECT json FROM {table} WHERE package_id = ?1 AND url = ?2"
            ))
            .map_err(definite)?;
        statement
            .query_row(params![package_id, url], |row| row.get(0))
            .optional()
            .map_err(definite)
    }

    fn read_counter(&self, key: PersistenceGlobalKey) -> Result<u64, PersistError> {
        let guard = self.read()?;
        let text: Option<String> = guard
            .connection
            .query_row(
                "SELECT json_value FROM persistence_globals WHERE key = ?1",
                params![key.as_str()],
                |row| row.get(0),
            )
            .optional()
            .map_err(definite)?;
        Ok(text.and_then(|text| text.trim().parse().ok()).unwrap_or(0))
    }

    /// Adds one, fenced like every other conformance write.
    fn bump_counter(&self, key: PersistenceGlobalKey) -> Result<u64, PersistError> {
        self.fenced(|tx| {
            let value: i64 = tx
                .query_row(
                    "INSERT INTO persistence_globals (key, json_value) VALUES (?1, '1')
                     ON CONFLICT (key) DO UPDATE
                     SET json_value = CAST(CAST(json_value AS INTEGER) + 1 AS TEXT)
                     RETURNING CAST(json_value AS INTEGER)",
                    params![key.as_str()],
                    |row| row.get(0),
                )
                .map_err(definite)?;
            Ok(value as u64)
        })
    }

    /// The writer epoch check, inside the transaction of a conformance write. Document commits
    /// are fenced in `write`; these tables are written outside it, so without this a primary
    /// that was paused and replaced could wake up and mark a backfill done or a parameter ready
    /// behind its successor's back.
    fn check_fence(&self, tx: &Transaction<'_>) -> Result<(), PersistError> {
        match self.lease.epoch() {
            Some(epoch) => crate::lease::check_epoch(tx, epoch),
            None => Ok(()),
        }
    }

    /// Runs `work` in a transaction that takes the write lock, then checks the epoch.
    fn fenced<T>(
        &self,
        work: impl FnOnce(&Transaction<'_>) -> Result<T, PersistError>,
    ) -> Result<T, PersistError> {
        let mut guard = self.inner.lock()?;
        let tx = guard
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(definite)?;
        self.check_fence(&tx)?;
        let out = work(&tx)?;
        tx.commit().map_err(definite)?;
        Ok(out)
    }
}

impl ConformanceStore for SqlitePersistence {
    fn catalog_version(&self) -> Result<u64, PersistError> {
        self.read_counter(PersistenceGlobalKey::CatalogVersion)
    }

    fn bump_catalog_version(&self) -> Result<u64, PersistError> {
        self.bump_counter(PersistenceGlobalKey::CatalogVersion)
    }

    fn catalog_revision(&self) -> Result<u64, PersistError> {
        self.read_counter(PersistenceGlobalKey::CatalogRevision)
    }

    fn bump_catalog_revision(&self) -> Result<u64, PersistError> {
        self.bump_counter(PersistenceGlobalKey::CatalogRevision)
    }

    fn terminology_version(&self) -> Result<u64, PersistError> {
        self.read_counter(PersistenceGlobalKey::TerminologyVersion)
    }

    fn bump_terminology_version(&self) -> Result<u64, PersistError> {
        self.bump_counter(PersistenceGlobalKey::TerminologyVersion)
    }

    fn load_packages(&self) -> Result<Vec<StoredPackage>, PersistError> {
        let all = self.all_packages()?;
        let replaced = superseded_package_ids(&all);
        Ok(all
            .into_iter()
            .filter(|package| !replaced.contains(&package.id))
            .collect())
    }

    fn load_structure_definitions(&self) -> Result<Vec<StoredStructureDefinition>, PersistError> {
        let (wher, _) = self.only_in_force()?;
        let guard = self.read()?;
        let mut stmt = guard
            .connection
            .prepare(&format!(
                "SELECT package_id, url, type_name, kind, is_abstract, json \
                 FROM structure_definitions{wher} ORDER BY package_id, url"
            ))
            .map_err(definite)?;
        let rows = stmt
            .query_map([], structure_definition_from)
            .map_err(definite)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(definite)?;
        Ok(rows)
    }

    fn visit_structure_definitions(
        &self,
        visit: &mut dyn FnMut(Vec<StoredStructureDefinition>) -> Result<(), PersistError>,
    ) -> Result<(), PersistError> {
        self.visit_pages(
            "SELECT package_id, url, type_name, kind, is_abstract, json FROM structure_definitions",
            structure_definition_from,
            |row| (row.package_id, row.url.clone()),
            visit,
        )
    }

    fn load_structure_definition_json(
        &self,
        package_id: i64,
        url: &str,
    ) -> Result<Option<String>, PersistError> {
        self.row_json("structure_definitions", package_id, url)
    }

    fn load_terminology_json(
        &self,
        package_id: i64,
        url: &str,
    ) -> Result<Option<String>, PersistError> {
        self.row_json("terminology", package_id, url)
    }

    fn load_expansion_json(
        &self,
        package_id: i64,
        url: &str,
    ) -> Result<Option<String>, PersistError> {
        self.row_json("value_set_expansion", package_id, url)
    }

    fn shared(&self) -> Option<std::sync::Arc<dyn ConformanceStore>> {
        Some(std::sync::Arc::new(self.clone()))
    }

    fn load_search_parameters(&self) -> Result<Vec<StoredSearchParameter>, PersistError> {
        let (wher, _) = self.only_in_force()?;
        let guard = self.read()?;
        let mut stmt = guard
            .connection
            .prepare(&format!(
                "SELECT package_id, url, base, code, param_type, expression, status, json \
                 FROM search_parameters{wher} ORDER BY package_id, base, code"
            ))
            .map_err(definite)?;
        let rows = stmt
            .query_map([], |row| {
                let status: String = row.get(6)?;
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    status,
                    row.get(7)?,
                ))
            })
            .map_err(definite)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(definite)?;
        rows.into_iter()
            .map(
                |(package_id, url, base, code, param_type, expression, status, json)| {
                    Ok(StoredSearchParameter {
                        package_id,
                        url,
                        base,
                        code,
                        param_type,
                        expression,
                        status: ParamStatus::parse(&status)?,
                        json,
                    })
                },
            )
            .collect()
    }

    fn load_terminology(&self) -> Result<Vec<StoredTerminology>, PersistError> {
        let (wher, _) = self.only_in_force()?;
        let guard = self.read()?;
        let mut stmt = guard
            .connection
            .prepare(&format!(
                "SELECT package_id, resource_type, url, json FROM terminology{wher} \
                 ORDER BY package_id, url"
            ))
            .map_err(definite)?;
        let rows = stmt
            .query_map([], terminology_from)
            .map_err(definite)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(definite)?;
        Ok(rows)
    }

    fn visit_terminology(
        &self,
        visit: &mut dyn FnMut(Vec<StoredTerminology>) -> Result<(), PersistError>,
    ) -> Result<(), PersistError> {
        self.visit_pages(
            "SELECT package_id, resource_type, url, json FROM terminology",
            terminology_from,
            |row| (row.package_id, row.url.clone()),
            visit,
        )
    }

    fn load_terminology_for(
        &self,
        urls: &[String],
    ) -> Result<Vec<StoredTerminology>, PersistError> {
        let (_, and) = self.only_in_force()?;
        let guard = self.read()?;
        let mut rows = Vec::new();
        // SQLite caps the number of bound parameters, so a long list goes in pieces.
        for chunk in urls.chunks(500) {
            let marks = vec!["?"; chunk.len()].join(", ");
            // A row matches the URL as it is stored, or the URL without its `|version`.
            let mut stmt = guard
                .connection
                .prepare(&format!(
                    "SELECT package_id, resource_type, url, json FROM terminology \
                     WHERE (url IN ({marks}) \
                        OR (CASE WHEN instr(url, '|') > 0 \
                                 THEN substr(url, 1, instr(url, '|') - 1) ELSE url END) IN ({marks})){and} \
                     ORDER BY package_id, url"
                ))
                .map_err(definite)?;
            let found = stmt
                .query_map(
                    rusqlite::params_from_iter(chunk.iter().chain(chunk.iter())),
                    |row| {
                        Ok(StoredTerminology {
                            package_id: row.get(0)?,
                            resource_type: row.get(1)?,
                            url: row.get(2)?,
                            json: row.get(3)?,
                        })
                    },
                )
                .map_err(definite)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(definite)?;
            rows.extend(found);
        }
        Ok(rows)
    }

    fn apply_expansions(&self, changes: &[ExpansionChange]) -> Result<(), PersistError> {
        if changes.is_empty() {
            return Ok(());
        }
        let guard = self.inner.lock()?;
        let tx = guard.connection.unchecked_transaction().map_err(definite)?;
        self.check_fence(&tx)?;
        for change in changes {
            match &change.json {
                Some(json) => tx.execute(
                    "INSERT INTO value_set_expansion (package_id, url, json) VALUES (?1, ?2, ?3) \
                     ON CONFLICT (package_id, url) DO UPDATE SET json = excluded.json",
                    params![change.package_id, change.url, json],
                ),
                None => tx.execute(
                    "DELETE FROM value_set_expansion WHERE package_id = ?1 AND url = ?2",
                    params![change.package_id, change.url],
                ),
            }
            .map_err(definite)?;
        }
        tx.commit().map_err(definite)?;
        Ok(())
    }

    fn load_terminology_of(&self, package_id: i64) -> Result<Vec<StoredTerminology>, PersistError> {
        let guard = self.read()?;
        let mut stmt = guard
            .connection
            .prepare(
                "SELECT package_id, resource_type, url, json FROM terminology \
                 WHERE package_id = ?1 ORDER BY url",
            )
            .map_err(definite)?;
        let rows = stmt
            .query_map(params![package_id], |row| {
                Ok(StoredTerminology {
                    package_id: row.get(0)?,
                    resource_type: row.get(1)?,
                    url: row.get(2)?,
                    json: row.get(3)?,
                })
            })
            .map_err(definite)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(definite)?;
        Ok(rows)
    }

    fn load_search_parameters_of(
        &self,
        package_id: i64,
    ) -> Result<Vec<StoredSearchParameter>, PersistError> {
        let guard = self.read()?;
        let mut stmt = guard
            .connection
            .prepare(
                "SELECT package_id, url, base, code, param_type, expression, status, json \
                 FROM search_parameters WHERE package_id = ?1 ORDER BY base, code",
            )
            .map_err(definite)?;
        let rows = stmt
            .query_map(params![package_id], |row| {
                let status: String = row.get(6)?;
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    status,
                    row.get(7)?,
                ))
            })
            .map_err(definite)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(definite)?;
        rows.into_iter()
            .map(
                |(package_id, url, base, code, param_type, expression, status, json)| {
                    Ok(StoredSearchParameter {
                        package_id,
                        url,
                        base,
                        code,
                        param_type,
                        expression,
                        status: ParamStatus::parse(&status)?,
                        json,
                    })
                },
            )
            .collect()
    }

    fn load_expansions(&self) -> Result<Vec<StoredExpansion>, PersistError> {
        let (wher, _) = self.only_in_force()?;
        let guard = self.read()?;
        let mut stmt = guard
            .connection
            .prepare(&format!(
                "SELECT package_id, url, json FROM value_set_expansion{wher} \
                 ORDER BY package_id, url"
            ))
            .map_err(definite)?;
        let rows = stmt
            .query_map([], expansion_from)
            .map_err(definite)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(definite)?;
        Ok(rows)
    }

    fn visit_expansions(
        &self,
        visit: &mut dyn FnMut(Vec<StoredExpansion>) -> Result<(), PersistError>,
    ) -> Result<(), PersistError> {
        self.visit_pages(
            "SELECT package_id, url, json FROM value_set_expansion",
            expansion_from,
            |row| (row.package_id, row.url.clone()),
            visit,
        )
    }

    fn retired_parameters(&self) -> Result<Vec<RetiredParam>, PersistError> {
        let replaced = self.superseded_ids()?;
        if replaced.is_empty() {
            return Ok(Vec::new());
        }
        let list: Vec<String> = replaced.iter().map(i64::to_string).collect();
        let list = list.join(", ");
        let guard = self.read()?;
        let mut stmt = guard
            .connection
            .prepare(&format!(
                "SELECT DISTINCT s.base, s.code FROM search_parameters s \
                 WHERE s.package_id IN ({list}) AND NOT EXISTS (SELECT 1 FROM search_parameters t \
                       WHERE t.base = s.base AND t.code = s.code AND t.package_id NOT IN ({list})) \
                 ORDER BY s.base, s.code"
            ))
            .map_err(definite)?;
        let rows = stmt
            .query_map([], |row| {
                Ok(RetiredParam {
                    base: row.get(0)?,
                    code: row.get(1)?,
                })
            })
            .map_err(definite)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(definite)?;
        Ok(rows)
    }

    fn collect_superseded(&self) -> Result<(), PersistError> {
        let replaced = self.superseded_ids()?;
        if replaced.is_empty() {
            return Ok(());
        }
        self.fenced(|tx| {
            for package_id in &replaced {
                for statement in [
                    "DELETE FROM backfill_parameter WHERE backfill_id IN \
                     (SELECT id FROM index_backfills WHERE package_id = ?1)",
                    "DELETE FROM index_backfills WHERE package_id = ?1",
                    "DELETE FROM search_parameters WHERE package_id = ?1",
                    "DELETE FROM structure_definitions WHERE package_id = ?1",
                    "DELETE FROM terminology WHERE package_id = ?1",
                    "DELETE FROM value_set_expansion WHERE package_id = ?1",
                    "DELETE FROM packages WHERE id = ?1",
                ] {
                    tx.execute(statement, params![package_id])
                        .map_err(definite)?;
                }
            }
            Ok(())
        })
    }

    fn install_package(&self, package: &NewPackage) -> Result<InstallOutcome, InstallError> {
        let guard = self.inner.lock()?;
        let tx = guard.connection.unchecked_transaction().map_err(definite)?;
        self.check_fence(&tx)?;
        let outcome = install_in_tx(&tx, package)?;
        tx.commit().map_err(definite)?;
        Ok(outcome)
    }

    fn install_package_in_pieces(
        &self,
        name: &str,
        version: &str,
        fhir_version: &str,
        feed: &mut (dyn FnMut(&mut dyn PackageRows) -> Result<(), InstallError> + Send),
    ) -> Result<InstallOutcome, InstallError> {
        let guard = self.inner.lock()?;
        let tx = guard.connection.unchecked_transaction().map_err(definite)?;
        self.check_fence(&tx)?;
        let mut installer = Installer::begin(&tx, name, version, fhir_version)?;
        feed(&mut installer)?;
        let outcome = installer.finish()?;
        tx.commit().map_err(definite)?;
        Ok(outcome)
    }

    fn set_search_parameter_status(
        &self,
        package_id: i64,
        url: &str,
        base: &str,
        status: ParamStatus,
    ) -> Result<(), PersistError> {
        self.fenced(|tx| {
            tx.execute(
                "UPDATE search_parameters SET status = ?1 \
                 WHERE package_id = ?2 AND url = ?3 AND base = ?4 AND status = 'unsupported'",
                params![status.as_str(), package_id, url, base],
            )
            .map_err(definite)?;
            Ok(())
        })
    }

    fn ensure_local_package(&self, fhir_version: &str) -> Result<i64, PersistError> {
        self.fenced(|tx| {
            let existing: Option<i64> = tx
                .query_row(
                    "SELECT id FROM packages WHERE name = 'refhir.local' AND version = '0'",
                    [],
                    |row| row.get(0),
                )
                .optional()
                .map_err(definite)?;
            if let Some(id) = existing {
                return Ok(id);
            }
            let current: Option<String> = tx
                .query_row("SELECT fhir_version FROM packages LIMIT 1", [], |row| {
                    row.get(0)
                })
                .optional()
                .map_err(definite)?;
            let version = current.unwrap_or_else(|| fhir_version.to_string());
            tx.execute(
                "INSERT INTO packages (name, version, fhir_version) VALUES ('refhir.local', '0', ?1)",
                params![version],
            )
            .map_err(definite)?;
            Ok(tx.last_insert_rowid())
        })
    }

    fn upsert_search_parameter(
        &self,
        package_id: i64,
        param: &NewSearchParameter,
    ) -> Result<bool, PersistError> {
        self.fenced(|tx| {
            let prior: Option<(String, String, String, String)> = tx
                .query_row(
                    "SELECT code, param_type, COALESCE(expression, ''), status FROM search_parameters \
                     WHERE package_id = ?1 AND url = ?2 AND base = ?3",
                    params![package_id, param.url, param.base],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional()
                .map_err(definite)?;
            let incoming = param.expression.clone().unwrap_or_default();
            if let Some((code, param_type, expression, _status)) = &prior {
                if code == &param.code
                    && param_type == &param.param_type
                    && expression == &incoming
                {
                    tx.execute(
                        "UPDATE search_parameters SET json = ?1 \
                         WHERE package_id = ?2 AND url = ?3 AND base = ?4",
                        params![param.json, package_id, param.url, param.base],
                    )
                    .map_err(definite)?;
                    return Ok(false);
                }
            }
            tx.execute(
                "INSERT INTO search_parameters \
                 (package_id, url, base, code, param_type, expression, status, json) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) \
                 ON CONFLICT (package_id, url, base) DO UPDATE SET \
                 code = excluded.code, param_type = excluded.param_type, \
                 expression = excluded.expression, status = excluded.status, json = excluded.json",
                params![
                    package_id,
                    param.url,
                    param.base,
                    param.code,
                    param.param_type,
                    param.expression,
                    param.status.as_str(),
                    param.json
                ],
            )
            .map_err(definite)?;
            Ok(true)
        })
    }

    fn delete_search_parameter(&self, package_id: i64, url: &str) -> Result<(), PersistError> {
        self.fenced(|tx| {
            tx.execute(
                "DELETE FROM search_parameters WHERE package_id = ?1 AND url = ?2",
                params![package_id, url],
            )
            .map_err(definite)?;
            Ok(())
        })
    }

    fn upsert_terminology(
        &self,
        package_id: i64,
        row: &NewTerminology,
    ) -> Result<(), PersistError> {
        self.fenced(|tx| {
            tx.execute(
                "INSERT INTO terminology (package_id, resource_type, url, json) \
                 VALUES (?1, ?2, ?3, ?4) \
                 ON CONFLICT (package_id, url) DO UPDATE SET \
                 resource_type = excluded.resource_type, json = excluded.json",
                params![package_id, row.resource_type, row.url, row.json],
            )
            .map_err(definite)?;
            Ok(())
        })
    }

    fn delete_terminology(&self, package_id: i64, url: &str) -> Result<(), PersistError> {
        self.fenced(|tx| {
            tx.execute(
                "DELETE FROM terminology WHERE package_id = ?1 AND url = ?2",
                params![package_id, url],
            )
            .map_err(definite)?;
            Ok(())
        })
    }

    fn replace_expansions(
        &self,
        package_id: i64,
        expansions: &[NewExpansion],
    ) -> Result<(), PersistError> {
        let guard = self.inner.lock()?;
        let tx = guard.connection.unchecked_transaction().map_err(definite)?;
        self.check_fence(&tx)?;
        tx.execute(
            "DELETE FROM value_set_expansion WHERE package_id = ?1",
            params![package_id],
        )
        .map_err(definite)?;
        for expansion in expansions {
            tx.execute(
                "INSERT INTO value_set_expansion (package_id, url, json) VALUES (?1, ?2, ?3)",
                params![package_id, expansion.url, expansion.json],
            )
            .map_err(definite)?;
        }
        tx.commit().map_err(definite)?;
        Ok(())
    }

    fn complete_backfill(
        &self,
        backfill_id: i64,
        package_id: i64,
        base: &str,
    ) -> Result<(), PersistError> {
        // Marking parameters ready changes what search may use, so a stale primary must not be
        // able to do it after a successor took over.
        self.fenced(|tx| {
            let urls = {
                let mut stmt = tx
                    .prepare("SELECT url FROM backfill_parameter WHERE backfill_id = ?1")
                    .map_err(definite)?;
                let mapped = stmt
                    .query_map(params![backfill_id], |row| row.get::<_, String>(0))
                    .map_err(definite)?;
                mapped.collect::<Result<Vec<_>, _>>().map_err(definite)?
            };
            if urls.is_empty() {
                tx.execute(
                    "UPDATE search_parameters SET status = 'ready' \
                     WHERE package_id = ?1 AND base = ?2 AND status = 'pending'",
                    params![package_id, base],
                )
                .map_err(definite)?;
            }
            for url in urls {
                tx.execute(
                    "UPDATE search_parameters SET status = 'ready' \
                     WHERE package_id = ?1 AND base = ?2 AND url = ?3 AND status = 'pending'",
                    params![package_id, base, url],
                )
                .map_err(definite)?;
            }
            Ok(())
        })
    }

    fn mark_base_ready(&self, package_id: i64, base: &str) -> Result<(), PersistError> {
        self.fenced(|tx| {
            tx.execute(
                "UPDATE search_parameters SET status = 'ready' \
                 WHERE package_id = ?1 AND base = ?2 AND status = 'pending'",
                params![package_id, base],
            )
            .map_err(definite)?;
            Ok(())
        })
    }

    fn insert_backfill(
        &self,
        package_id: i64,
        watermark_ts: i64,
        tablet: &str,
        urls: &[String],
    ) -> Result<i64, PersistError> {
        self.fenced(|tx| {
            tx.execute(
                "INSERT INTO index_backfills (package_id, watermark_ts, tablet, cursor_id, done) \
                 VALUES (?1, ?2, ?3, NULL, 0)",
                params![package_id, watermark_ts, tablet],
            )
            .map_err(definite)?;
            let backfill_id = tx.last_insert_rowid();
            if urls.is_empty() {
                tx.execute(
                    "INSERT INTO backfill_parameter (backfill_id, url) \
                     SELECT ?1, url FROM search_parameters \
                     WHERE package_id = ?2 AND base = ?3 AND status = 'pending'",
                    params![backfill_id, package_id, tablet],
                )
                .map_err(definite)?;
            } else {
                for url in urls {
                    tx.execute(
                        "INSERT OR IGNORE INTO backfill_parameter (backfill_id, url) VALUES (?1, ?2)",
                        params![backfill_id, url],
                    )
                    .map_err(definite)?;
                }
            }
            Ok(backfill_id)
        })
    }

    fn update_backfill(
        &self,
        id: i64,
        cursor_id: Option<&str>,
        done: bool,
    ) -> Result<(), PersistError> {
        // The cursor is what a takeover resumes from, so only the lease holder may move it.
        self.fenced(|tx| {
            let done_flag: i64 = if done { 1 } else { 0 };
            tx.execute(
                "UPDATE index_backfills SET cursor_id = ?1, done = ?2 WHERE id = ?3",
                params![cursor_id, done_flag, id],
            )
            .map_err(definite)?;
            Ok(())
        })
    }

    fn load_backfills(&self) -> Result<Vec<StoredBackfill>, PersistError> {
        let guard = self.read()?;
        let mut stmt = guard
            .connection
            .prepare(
                "SELECT id, package_id, watermark_ts, tablet, cursor_id, done, claimed_epoch \
                 FROM index_backfills ORDER BY id",
            )
            .map_err(definite)?;
        let rows = stmt
            .query_map([], |row| {
                let done: i64 = row.get(5)?;
                Ok(StoredBackfill {
                    id: row.get(0)?,
                    package_id: row.get(1)?,
                    watermark_ts: row.get(2)?,
                    tablet: row.get(3)?,
                    cursor_id: row.get(4)?,
                    done: done != 0,
                    claimed_epoch: row.get(6)?,
                })
            })
            .map_err(definite)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(definite)?;
        Ok(rows)
    }

    fn claim_backfill(&self, id: i64) -> Result<bool, PersistError> {
        let ours = self.lease.epoch().unwrap_or(0) as i64;
        self.fenced(|tx| {
            let row: Option<(i64, Option<i64>)> = tx
                .query_row(
                    "SELECT done, claimed_epoch FROM index_backfills WHERE id = ?1",
                    params![id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(definite)?;
            let Some((done, held)) = row else {
                return Ok(false);
            };
            if done != 0 {
                return Ok(false);
            }
            if let Some(held) = held.filter(|held| *held > ours) {
                return Err(PersistError::Fenced(format!(
                    "backfill {id} is claimed by writer epoch {held}, this process holds {ours}"
                )));
            }
            tx.execute(
                "UPDATE index_backfills SET claimed_epoch = ?1 WHERE id = ?2",
                params![ours, id],
            )
            .map_err(definite)?;
            Ok(true)
        })
    }
}

fn install_in_tx(
    tx: &Transaction<'_>,
    package: &NewPackage,
) -> Result<InstallOutcome, InstallError> {
    let mut installer =
        Installer::begin(tx, &package.name, &package.version, &package.fhir_version)?;
    installer.structure_definitions(&package.structure_definitions)?;
    installer.search_parameters(&package.search_parameters)?;
    installer.terminology(&package.terminology)?;
    installer.expansions(&package.expansions)?;
    installer.finish()
}

/// A package being stored inside a transaction, a few rows at a time.
///
/// A package the store already has (same name and version) takes only terminology, which is
/// added to what it has, and expansions, which replace what it has. A package it does not have
/// gets its definitions and search parameters too, and the search parameters are checked against
/// the ones installed, except those of older versions of the same package: it replaces those
/// versions, which are removed when it is stored whole.
struct Installer<'a, 'c> {
    tx: &'a Transaction<'c>,
    package_id: i64,
    /// Whether the package was there before this install.
    existing: bool,
    newly_pending: Vec<PendingParam>,
    /// Whether the package's earlier expansions have been cleared for this install's.
    expansions_cleared: bool,
    /// The versions of this package that are in force, which this install replaces: their search
    /// parameters take no part in a clash with the package's, and lend it their status when
    /// they index the same. Empty for a package that was there before.
    predecessors: Vec<i64>,
    /// The packages that an earlier install replaced, whose rows are still stored: they are not
    /// looked at when the package's search parameters are checked against what is installed.
    superseded: Vec<i64>,
}

impl<'a, 'c> Installer<'a, 'c> {
    fn begin(
        tx: &'a Transaction<'c>,
        name: &str,
        version: &str,
        fhir_version: &str,
    ) -> Result<Self, InstallError> {
        let existing_id: Option<i64> = tx
            .query_row(
                "SELECT id FROM packages WHERE name = ?1 AND version = ?2",
                params![name, version],
                |row| row.get(0),
            )
            .optional()
            .map_err(definite)?;
        if let Some(package_id) = existing_id {
            return Ok(Self {
                tx,
                package_id,
                existing: true,
                newly_pending: Vec::new(),
                expansions_cleared: false,
                predecessors: Vec::new(),
                superseded: Vec::new(),
            });
        }
        let current: Option<String> = tx
            .query_row("SELECT fhir_version FROM packages LIMIT 1", [], |row| {
                row.get(0)
            })
            .optional()
            .map_err(definite)?;
        if let Some(existing) = current {
            if existing != fhir_version {
                return Err(InstallError::FhirVersion {
                    existing,
                    incoming: fhir_version.to_string(),
                });
            }
        }
        let (superseded, predecessors) = replaced_by(tx, name, version)?;
        tx.execute(
            "INSERT INTO packages (name, version, fhir_version) VALUES (?1, ?2, ?3)",
            params![name, version, fhir_version],
        )
        .map_err(definite)?;
        Ok(Self {
            tx,
            package_id: tx.last_insert_rowid(),
            existing: false,
            newly_pending: Vec::new(),
            expansions_cleared: false,
            predecessors,
            superseded,
        })
    }

    fn clear_expansions(&mut self) -> Result<(), InstallError> {
        if !self.expansions_cleared {
            self.tx
                .execute(
                    "DELETE FROM value_set_expansion WHERE package_id = ?1",
                    params![self.package_id],
                )
                .map_err(definite)?;
            self.expansions_cleared = true;
        }
        Ok(())
    }

    fn finish(mut self) -> Result<InstallOutcome, InstallError> {
        // A package that is installed again and brings no expansions has none afterwards.
        self.clear_expansions()?;
        Ok(InstallOutcome {
            package_id: self.package_id,
            inserted: !self.existing,
            newly_pending: self.newly_pending,
            shared: false,
        })
    }
}

/// What a package of this `name` and `version`, about to be stored, finds: the packages an earlier
/// install replaced and that are still stored (superseded), and the versions of the package that
/// are in force and older than `version` or ordering the same (a package of that exact version is
/// not among them: it was found before), which this one replaces (its predecessors).
fn replaced_by(
    tx: &Transaction<'_>,
    name: &str,
    version: &str,
) -> Result<(Vec<i64>, Vec<i64>), InstallError> {
    let mut stmt = tx
        .prepare("SELECT id, name, version, fhir_version FROM packages")
        .map_err(definite)?;
    let packages = stmt
        .query_map([], |row| {
            Ok(StoredPackage {
                id: row.get(0)?,
                name: row.get(1)?,
                version: row.get(2)?,
                fhir_version: row.get(3)?,
            })
        })
        .map_err(definite)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(definite)?;
    let superseded = superseded_package_ids(&packages);
    let predecessors = packages
        .iter()
        .filter(|package| {
            package.name == name
                && !superseded.contains(&package.id)
                && compare_versions(&package.version, version).is_le()
        })
        .map(|package| package.id)
        .collect();
    Ok((superseded, predecessors))
}

impl PackageRows for Installer<'_, '_> {
    fn structure_definitions(
        &mut self,
        rows: &[NewStructureDefinition],
    ) -> Result<(), InstallError> {
        if self.existing {
            return Ok(());
        }
        let mut insert = self
            .tx
            .prepare_cached(
                "INSERT INTO structure_definitions \
                 (package_id, url, type_name, kind, is_abstract, json) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )
            .map_err(definite)?;
        for definition in rows {
            let abstract_flag: i64 = if definition.is_abstract { 1 } else { 0 };
            insert
                .execute(params![
                    self.package_id,
                    definition.url,
                    definition.type_name,
                    definition.kind,
                    abstract_flag,
                    definition.json
                ])
                .map_err(definite)?;
        }
        Ok(())
    }

    fn search_parameters(&mut self, rows: &[NewSearchParameter]) -> Result<(), InstallError> {
        if self.existing {
            return Ok(());
        }
        let tx = self.tx;
        let and_in_force = and_not_in(&self.superseded);
        let mut find = tx
            .prepare_cached(&format!(
                "SELECT package_id, url, COALESCE(expression, ''), param_type, status, json \
                 FROM search_parameters WHERE base = ?1 AND code = ?2{and_in_force}"
            ))
            .map_err(definite)?;
        let mut remove_one = tx
            .prepare_cached(
                "DELETE FROM search_parameters \
                 WHERE package_id = ?1 AND url = ?2 AND base = ?3 AND code = ?4",
            )
            .map_err(definite)?;
        let mut insert = tx
            .prepare_cached(
                "INSERT INTO search_parameters \
                 (package_id, url, base, code, param_type, expression, status, json) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )
            .map_err(definite)?;
        for param in rows {
            let installed = find
                .query_map(params![param.base, param.code], |row| {
                    let package_id: i64 = row.get(0)?;
                    Ok(InstalledParam {
                        package_id,
                        url: row.get(1)?,
                        expression: row.get(2)?,
                        param_type: row.get(3)?,
                        status: row.get(4)?,
                        json: row.get(5)?,
                        predecessor: self.predecessors.contains(&package_id),
                    })
                })
                .map_err(definite)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(definite)?;
            let (existing, remove) = match plan_search_parameter(param, &installed)? {
                ParamPlan::Conflict => {
                    return Err(InstallError::Expression {
                        base: param.base.clone(),
                        code: param.code.clone(),
                    });
                }
                ParamPlan::Skip => continue,
                ParamPlan::Insert { status, remove } => (status, remove),
            };
            for (owner, url) in remove {
                remove_one
                    .execute(params![owner, url, param.base, param.code])
                    .map_err(definite)?;
            }
            let is_new = existing.is_none();
            let status = existing.unwrap_or(param.status);
            if is_new && status == ParamStatus::Pending {
                self.newly_pending.push(PendingParam {
                    base: param.base.clone(),
                    code: param.code.clone(),
                });
            }
            insert
                .execute(params![
                    self.package_id,
                    param.url,
                    param.base,
                    param.code,
                    param.param_type,
                    param.expression,
                    status.as_str(),
                    param.json
                ])
                .map_err(definite)?;
        }
        Ok(())
    }

    fn terminology(&mut self, rows: &[NewTerminology]) -> Result<(), InstallError> {
        let mut insert = self
            .tx
            .prepare_cached(
                "INSERT OR IGNORE INTO terminology (package_id, resource_type, url, json) \
                 VALUES (?1, ?2, ?3, ?4)",
            )
            .map_err(definite)?;
        for resource in rows {
            insert
                .execute(params![
                    self.package_id,
                    resource.resource_type,
                    resource.url,
                    resource.json
                ])
                .map_err(definite)?;
        }
        Ok(())
    }

    fn expansions(&mut self, rows: &[NewExpansion]) -> Result<(), InstallError> {
        self.clear_expansions()?;
        let mut insert = self
            .tx
            .prepare_cached(
                "INSERT INTO value_set_expansion (package_id, url, json) VALUES (?1, ?2, ?3)",
            )
            .map_err(definite)?;
        for expansion in rows {
            insert
                .execute(params![self.package_id, expansion.url, expansion.json])
                .map_err(definite)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminology_is_read_by_url_and_expansions_change_one_at_a_time() {
        let store = SqlitePersistence::open_in_memory().unwrap();
        refhir_persistence::conformance::exercise_terminology_changes(&store, "sqlite");
    }

    #[test]
    fn a_package_installed_in_pieces_is_stored_as_one_installed_whole() {
        let store = SqlitePersistence::open_in_memory().unwrap();
        refhir_persistence::conformance::exercise_install_in_pieces(&store, "sqlite");
    }

    #[test]
    fn conformance_rows_are_read_a_page_at_a_time() {
        let store = SqlitePersistence::open_in_memory().unwrap();
        refhir_persistence::conformance::exercise_paged_reads(&store, "sqlite");
    }

    #[test]
    fn a_package_goes_in_with_the_rows_a_one_by_one_install_would_leave() {
        let store = SqlitePersistence::open_in_memory().unwrap();
        refhir_persistence::conformance::exercise_package_install(&store, "sqlite");
    }

    #[test]
    fn backfill_jobs_are_queued_and_finished_in_bulk() {
        let store = SqlitePersistence::open_in_memory().unwrap();
        refhir_persistence::conformance::exercise_backfill_batches(&store, "sqlite");
    }

    #[test]
    fn parameters_from_different_packages_resolve_clashes() {
        let store = SqlitePersistence::open_in_memory().unwrap();
        refhir_persistence::conformance::exercise_parameter_clashes(&store, "sqlite");
    }

    #[test]
    fn a_newer_version_of_a_package_replaces_the_older_ones() {
        let store = SqlitePersistence::open_in_memory().unwrap();
        refhir_persistence::conformance::exercise_package_versions(&store, "sqlite", false);
    }
}
