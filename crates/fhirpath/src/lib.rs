//! FHIRPath 2.0.0 (normative N1).
//!
//! The crate evaluates expressions against FHIR JSON. Search indexing and
//! reference lookup stay in the host: this crate does not open a database.

mod ast;
mod error;
mod host;
mod model;
mod parse;
mod ucum;
mod value;
mod xhtml;

pub use ast::Expr;
pub use error::{Error, ErrorKind};
pub use eval::{days_in_month, member_values};
pub use host::{civil_from_days, days_from_civil, EmptyHost, Host};
pub use model::{Model, ModelBuilder};
pub use parse::parse;
pub use value::{Temporal, Value};
pub use xhtml::html_checks;

use serde_json::Value as Json;

use crate::eval::evaluate_expr;

mod eval;

pub fn evaluate<'a>(
    expr: &Expr,
    root: &'a Json,
    model: &Model,
    host: &dyn Host,
) -> Result<Vec<Value<'a>>, Error> {
    evaluate_expr(expr, root, model, host)
}

pub fn evaluate_at<'a>(
    expr: &Expr,
    focus: &'a Json,
    focus_path: &str,
    resource: &'a Json,
    root_resource: &'a Json,
    model: &Model,
    host: &dyn Host,
) -> Result<Vec<Value<'a>>, Error> {
    crate::eval::evaluate_at(
        expr,
        focus,
        focus_path,
        resource,
        root_resource,
        model,
        host,
    )
}

pub fn evaluate_invariant<'a>(
    expr: &Expr,
    focus: &'a Json,
    focus_path: &str,
    resource: &'a Json,
    root_resource: &'a Json,
    model: &Model,
    host: &dyn Host,
) -> Result<Vec<Value<'a>>, Error> {
    crate::eval::evaluate_invariant(
        expr,
        focus,
        focus_path,
        resource,
        root_resource,
        model,
        host,
    )
}

pub fn evaluate_owned<'a>(expression: &str, root: &'a Json) -> Result<Vec<Value<'a>>, Error> {
    let expr = parse(expression)?;
    evaluate(&expr, root, &Model::new(), &EmptyHost)
}

#[cfg(test)]
mod context_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn evaluate_at_keeps_resource_distinct_from_focus() {
        let resource = json!({
            "resourceType": "Patient",
            "id": "p1",
            "contact": [{"name": {"family": "Ann"}}]
        });
        let focus = &resource["contact"][0];
        let expr = parse("name.exists() and %resource.id = 'p1' and %context.name.family = 'Ann'")
            .unwrap();
        let items = evaluate_at(
            &expr,
            focus,
            "Patient.contact",
            &resource,
            &resource,
            &Model::new(),
            &EmptyHost,
        )
        .unwrap();
        assert_eq!(items.len(), 1);
        assert!(items[0].as_singleton_bool().unwrap());
    }

    #[test]
    fn invariant_as_keeps_each_matching_item() {
        let expr = parse("('a' | 'b').as(System.String)").unwrap();
        let root = json!({});
        let strict = evaluate(&expr, &root, &Model::new(), &EmptyHost);
        assert!(strict.is_err());
        let items =
            evaluate_invariant(&expr, &root, "", &root, &root, &Model::new(), &EmptyHost).unwrap();
        let text: Vec<_> = items.iter().map(Value::render).collect();
        assert_eq!(text, vec!["a".to_string(), "b".to_string()]);
    }

    fn answer(expression: &str, invariant: bool) -> Option<bool> {
        let expr = parse(expression).unwrap();
        let root = json!({});
        let items = if invariant {
            evaluate_invariant(&expr, &root, "", &root, &root, &Model::new(), &EmptyHost)
        } else {
            evaluate(&expr, &root, &Model::new(), &EmptyHost)
        }
        .unwrap();
        assert!(items.len() <= 1, "{expression}");
        items.first().map(|item| item.as_singleton_bool().unwrap())
    }

    #[test]
    fn implies_follows_the_fhirpath_truth_table() {
        for invariant in [false, true] {
            for right in ["true", "false", "{}"] {
                assert_eq!(
                    answer(&format!("false implies {right}"), invariant),
                    Some(true)
                );
            }
            assert_eq!(answer("true implies true", invariant), Some(true));
            assert_eq!(answer("true implies false", invariant), Some(false));
            assert_eq!(answer("true implies {}", invariant), None);
            assert_eq!(answer("{} implies true", invariant), Some(true));
            assert_eq!(answer("{} implies false", invariant), None);
            assert_eq!(answer("{} implies {}", invariant), None);
        }
    }

    /// Normative FHIRPath answers empty for `{} is T`. As an operand of a boolean operator in an
    /// R4 invariant it is false, so a guard such as ras-2's
    /// `probability is decimal implies (probability as decimal) <= 100` holds when there is no
    /// probability, as the HL7 reference validator has it. Anywhere else it stays empty.
    #[test]
    fn an_empty_collection_is_no_type_in_an_invariant_guard() {
        for invariant in [false, true] {
            for expression in ["{} is System.Decimal", "{}.is(System.Decimal)"] {
                assert_eq!(answer(expression, invariant), None, "{expression}");
                let tested = format!("({expression}).empty()");
                assert_eq!(answer(&tested, invariant), Some(true), "{tested}");
            }
        }
        for guard in [
            "{} is System.Decimal implies ({} as System.Decimal) <= 100",
            "{}.is(System.Decimal) implies ({} as System.Decimal) <= 100",
            "({} is System.Decimal).not() or false",
        ] {
            let expected = if guard.contains("not()") {
                None
            } else {
                Some(true)
            };
            assert_eq!(answer(guard, false), None, "{guard}");
            assert_eq!(answer(guard, true), expected, "{guard}");
        }
        assert_eq!(answer("({} is System.Decimal) or true", true), Some(true));
        assert_eq!(answer("({} is System.Decimal) and true", true), Some(false));
        let present = "150.0 is System.Decimal implies (150.0 as System.Decimal) <= 100";
        assert_eq!(answer(present, true), Some(false));
        let within = "50.0 is System.Decimal implies (50.0 as System.Decimal) <= 100";
        assert_eq!(answer(within, true), Some(true));
    }

    /// Strict about unknown members, which an empty model has none of: so the same as
    /// `EmptyHost` but that `and`, `or` and `implies` never skip their right operand.
    struct NoShortcut;

    impl Host for NoShortcut {
        fn strict(&self) -> bool {
            true
        }
    }

    /// `and`, `or` and `implies` skip a right operand that cannot change the answer only where
    /// evaluating it could not fail either, so the answer, or the error, is the one evaluating
    /// both operands gives. ele-1, on every element, is the case this is for.
    #[test]
    fn a_decided_logic_operator_answers_as_if_both_operands_ran() {
        let resource = json!({
            "resourceType": "Patient", "id": "p1", "active": true,
            "name": [{"family": "A", "given": ["X"]}, {"family": "B"}],
            "birthDate": "1980-01-01"
        });
        let lefts = [
            "true",
            "false",
            "{}",
            "active",
            "birthDate.hasValue()",
            "gender.exists()",
            "name.family",
            "name.count() > 1",
            "(1 | 2) > 0",
        ];
        let rights = [
            "true",
            "false",
            "{}",
            "hasValue()",
            "children().count() > id.count()",
            "name.family = 'A'",
            "name.count() > 1",
            "name.exists() and birthDate.exists()",
            "active",
            "name.family",
            "name.family > 'A'",
            "(1 | 2) > 0",
            "birthDate is System.Date",
            "name.where(family = 'A').exists()",
            "%resource.id = 'p1'",
            "1 / 0 = 1",
            "'a'.length() > 0",
        ];
        let mut shortcuts = 0;
        for op in ["and", "or", "implies", "xor"] {
            for left in lefts {
                for right in rights {
                    let text = format!("({left}) {op} ({right})");
                    let expr = parse(&text).unwrap();
                    for invariant in [false, true] {
                        let run = |host: &dyn Host| {
                            let model = Model::new();
                            if invariant {
                                evaluate_invariant(
                                    &expr, &resource, "", &resource, &resource, &model, host,
                                )
                            } else {
                                evaluate(&expr, &resource, &model, host)
                            }
                            .map(|items| items.iter().map(Value::render).collect::<Vec<_>>())
                            .map_err(|error| error.message)
                        };
                        assert_eq!(run(&EmptyHost), run(&NoShortcut), "{text}");
                    }
                    if parse(right).unwrap().lenient_single() {
                        shortcuts += 1;
                    }
                }
            }
        }
        assert!(shortcuts > 100, "{shortcuts}");
        // What ele-1 needs, and what must not be skipped.
        assert!(parse("children().count() > id.count()")
            .unwrap()
            .lenient_single());
        for fallible in [
            "name.family > 'A'",
            "name.family",
            "1 / 0 = 1",
            "%resource.id = 'p1'",
            "name.where(family = 'A').exists()",
        ] {
            assert!(!parse(fallible).unwrap().lenient_single(), "{fallible}");
        }
    }

    #[test]
    fn membership_is_false_when_the_collection_is_empty() {
        let root = json!({});
        let missing = parse("'#1' in {}").unwrap();
        let items = evaluate(&missing, &root, &Model::new(), &EmptyHost).unwrap();
        assert_eq!(items[0].as_singleton_bool(), Some(false));
        let empty_left = parse("{} in ('#1')").unwrap();
        let items = evaluate(&empty_left, &root, &Model::new(), &EmptyHost).unwrap();
        assert!(items.is_empty());
    }
}
