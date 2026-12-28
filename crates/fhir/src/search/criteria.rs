//! A search query asked of one resource at a time: whether a search with it, at the snapshot of a
//! transaction, would find that resource.
//!
//! Subscription delivery asks this of what each commit wrote. It already holds the resource, so a
//! plain parameter costs no read at all, and a chain or `_has` reads only what the resource refers
//! to, or what refers to it.

use super::*;

/// The query of a Subscription's `criteria`, read once and then asked of any number of resources.
/// It is read against a catalog, and is only good for that one: a package that is installed can
/// change what a parameter means.
pub struct Criteria(Query);

/// A search, with the clauses told apart by what it takes to answer them.
struct Query {
    /// Answered from the resource alone.
    own: Vec<Clause>,
    chains: Vec<Chain>,
    has: Vec<Clause>,
    /// For the compartment the search may name. The other controls (`_sort`, `_count`, `_include`)
    /// say how a result is shown, not what matches.
    controls: Controls,
}

/// `param.target_param=value`: something `param` refers to has to match a search of its own.
struct Chain {
    param: String,
    targets: Vec<(String, Query)>,
}

/// The type a Subscription's `criteria` name, and the parameters of its query. R4 gives criteria
/// "the same interpretation as if they were appended to the base URL and submitted using the REST
/// API", so they are read as that URL is: a `%` escape is decoded, and a `+` is a space.
///
/// The write of a Subscription and its delivery both read them here, so that what the scopes of a
/// token are checked for is what is matched.
pub fn read_criteria(criteria: &str) -> (&str, BTreeMap<String, String>) {
    let (type_name, query) = criteria.split_once('?').unwrap_or((criteria, ""));
    (
        type_name.trim_start_matches('/'),
        crate::patch::parse_query(query),
    )
}

impl Criteria {
    /// What a Subscription's `criteria` match on this server. The error is `Invalid`, and says why
    /// it cannot search by them, in the words the search itself is refused with.
    pub fn of_subscription(catalog: &Catalog, criteria: &str) -> Result<Self, FhirError> {
        let (type_name, params) = read_criteria(criteria);
        if catalog.deny_response_read(type_name).is_err() {
            return Err(FhirError::Invalid(
                "this server archives QuestionnaireResponse and never returns one, so a \
                 Subscription to them is never sent anything"
                    .into(),
            ));
        }
        Self::parse(catalog, type_name, &params).map_err(|error| {
            FhirError::Invalid(format!("the server cannot search by the criteria: {error}"))
        })
    }

    /// Reads `params` as the search of `type_name` they are. What that search refuses is refused
    /// here: an unknown parameter, or a value its parameter cannot read.
    pub fn parse(
        catalog: &Catalog,
        type_name: &str,
        params: &BTreeMap<String, String>,
    ) -> Result<Self, FhirError> {
        Query::parse(catalog, catalog.get(type_name)?, params).map(Self)
    }

    /// Whether the search would find `resource`, a resource of the criteria's type as it is stored
    /// at the snapshot of `tx`.
    pub fn matches(
        &self,
        tx: &mut Transaction,
        catalog: &Catalog,
        type_name: &str,
        resource: &Value,
    ) -> Result<bool, FhirError> {
        self.0
            .matches(tx, catalog, catalog.get(type_name)?, resource)
    }
}

impl Query {
    fn parse(
        catalog: &Catalog,
        model: &ResourceModel,
        params: &BTreeMap<String, String>,
    ) -> Result<Self, FhirError> {
        catalog.deny_response_read(&model.name)?;
        if let Some(query) = params.get("_query") {
            return Err(FhirError::Invalid(format!("unknown query {query}")));
        }
        let (clauses, _) = clauses_from(catalog, model, params, Handling::Strict)?;
        let near = near_of(model, &clauses);
        control_issues(catalog, model, params, near.is_some(), Handling::Strict)?;
        let mut query = Self {
            own: Vec::new(),
            chains: Vec::new(),
            has: Vec::new(),
            controls: controls_from(params)?,
        };
        for clause in clauses {
            match clause {
                Clause::Chain {
                    param,
                    target_type,
                    target_param,
                    modifier,
                    value,
                } => {
                    let key = named(&target_param, modifier.as_deref());
                    let asked = BTreeMap::from([(key, value)]);
                    let mut targets = Vec::new();
                    for target in target_types(catalog, model, &param, target_type.as_deref()) {
                        let Ok(found) = catalog.get(&target) else {
                            continue;
                        };
                        targets.push((target, Self::parse(catalog, found, &asked)?));
                    }
                    query.chains.push(Chain { param, targets });
                }
                Clause::Has {
                    ref type_name,
                    ref search_param,
                    ref modifier,
                    ref value,
                    ..
                } => {
                    // Read here only for what a search of the type would refuse.
                    if let Ok(other) = catalog.get(type_name) {
                        let key = named(search_param, modifier.as_deref());
                        Self::parse(catalog, other, &BTreeMap::from([(key, value.clone())]))?;
                    }
                    query.has.push(clause);
                }
                own => query.own.push(own),
            }
        }
        Ok(query)
    }

    fn matches(
        &self,
        tx: &mut Transaction,
        catalog: &Catalog,
        model: &ResourceModel,
        resource: &Value,
    ) -> Result<bool, FhirError> {
        // What needs no read comes first: most of what is written matches none of it.
        let own = Checks {
            clauses: &self.own,
            proven: None,
            chain_ids: &[],
            has_ids: &[],
            without_has: false,
        };
        let host = TxHost::new(tx, catalog);
        if !row_matches(catalog, model, resource, &own, &self.controls, &host) {
            return Ok(false);
        }
        for chain in &self.chains {
            if !chain.matches(tx, catalog, model, resource)? {
                return Ok(false);
            }
        }
        for clause in &self.has {
            if !has_matches(tx, catalog, model, clause, resource)? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// A parameter with its modifier, as a query names it.
fn named(param: &str, modifier: Option<&str>) -> String {
    match modifier {
        Some(modifier) => format!("{param}:{modifier}"),
        None => param.to_string(),
    }
}

impl Chain {
    /// The search over a type finds the ids of all that match, and then what refers to one of
    /// them, by the last part of the reference. This starts from the references instead.
    fn matches(
        &self,
        tx: &mut Transaction,
        catalog: &Catalog,
        model: &ResourceModel,
        resource: &Value,
    ) -> Result<bool, FhirError> {
        let Some(param) = model.ready_param(&self.param) else {
            return Ok(false);
        };
        let host = TxHost::new(tx, catalog);
        let references = param
            .extractor
            .indexed(resource, catalog.path_model(), &host);
        for reference in &references {
            let id = reference
                .rsplit_once('/')
                .map_or(reference.as_str(), |(_, id)| id);
            for (type_name, query) in &self.targets {
                let target = catalog.get(type_name)?;
                let Some(stored) = tx.get(&target.tablet(), id, &target.by_id())? else {
                    continue;
                };
                if query.matches(tx, catalog, target, &stored.json)? {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

/// Whether something refers to `resource` as the `_has` clause says.
fn has_matches(
    tx: &mut Transaction,
    catalog: &Catalog,
    model: &ResourceModel,
    clause: &Clause,
    resource: &Value,
) -> Result<bool, FhirError> {
    let Clause::Has {
        type_name,
        ref_param,
        search_param,
        modifier,
        value,
    } = clause
    else {
        return Ok(false);
    };
    let (Ok(other), Some(id)) = (
        catalog.get(type_name),
        resource.get("id").and_then(Value::as_str),
    ) else {
        return Ok(false);
    };
    let modifier = modifier.as_deref();
    if let Some(probe) = HasProbe::new(other, ref_param, search_param, modifier, value) {
        catalog.deny_response_read(&other.name)?;
        let places = [id.to_string()];
        let mut work = Work::default();
        if probe
            .run(tx, catalog, model, other, &places, &mut work)?
            .contains(id)
        {
            return Ok(true);
        }
        // As in `has_sets`: only a server that takes references as URLs can hold one that looking
        // the resource up does not find.
        if catalog.reference_policy() == ReferencePolicy::Strict {
            return Ok(false);
        }
    }
    let asked = (
        ref_param.as_str(),
        search_param.as_str(),
        modifier,
        value.as_str(),
    );
    Ok(has_set_by_search(tx, catalog, model, other, asked, None)?.contains(id))
}
