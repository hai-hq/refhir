//! FHIRPath 2.0.0 (normative N1).
//!
//! The crate evaluates expressions against FHIR JSON. Search indexing and
//! reference lookup stay in the host: this crate does not open a database.

mod ast;
mod error;
mod host;
mod model;
mod number;
mod parse;
mod ucum;
mod value;
mod xhtml;

pub use ast::{Expr, Func};
pub use error::{Error, ErrorKind};
pub use eval::{choice_type_name, days_in_month, evaluate_from, is_kind_of, member_values};
pub use host::{civil_from_days, days_from_civil, EmptyHost, Host};
pub use model::{Model, ModelBuilder};
pub use number::{decimal_of, number_of_decimal, same_json, same_number};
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

/// The canonical UCUM unit of `code` and the factor to it: `kg` is `("g", 1000.0)`. `None` for a
/// code without a fixed size in a unit this crate knows.
pub fn ucum_canonical(code: &str) -> Option<(String, f64)> {
    use rust_decimal::prelude::ToPrimitive;
    let (unit, factor) = ucum::canonical(code)?;
    Some((unit, factor.to_f64()?))
}

/// Like `evaluate`, but `as` keeps every item that casts, where FHIRPath rejects a collection.
/// For the expression of an R4 search parameter.
pub fn evaluate_search<'a>(
    expr: &Expr,
    root: &'a Json,
    model: &Model,
    host: &dyn Host,
) -> Result<Vec<Value<'a>>, Error> {
    crate::eval::evaluate_search(expr, root, model, host)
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

    fn render(expression: &str, root: &Json) -> Vec<String> {
        evaluate_owned(expression, root)
            .unwrap_or_else(|err| panic!("{expression}: {err}"))
            .iter()
            .map(Value::render)
            .collect()
    }

    #[test]
    fn deep_nesting_is_refused_not_a_stack_overflow() {
        let root = json!({});
        for deep in [
            format!("{}1{}", "(".repeat(5_000), ")".repeat(5_000)),
            format!("{}1", "-".repeat(5_000)),
            format!("{}1{}", "f(".repeat(5_000), ")".repeat(5_000)),
            format!("1{}", " implies 1".repeat(5_000)),
        ] {
            let error = evaluate_owned(&deep, &root).unwrap_err().to_string();
            assert!(error.contains("nests deeper"), "{error}");
        }
        assert_eq!(
            render(&format!("{}1{}", "(".repeat(30), ")".repeat(30)), &root),
            ["1"]
        );
    }

    /// Runs `check` on a thread with the stack an operation gets in the server.
    fn on_a_small_stack(check: impl FnOnce() + Send + 'static) {
        std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(check)
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn long_chains_are_refused_not_a_stack_overflow() {
        on_a_small_stack(|| {
            let root = json!({});
            for long in [
                format!("a{}", ".b".repeat(100_000)),
                format!("1{}", " + 1".repeat(100_000)),
                format!("1{}", " | 1".repeat(100_000)),
                format!("1{}", " and true".repeat(100_000)),
                format!("a{}", "[0]".repeat(100_000)),
                format!("a{}", " is B".repeat(100_000)),
                format!("a{}", ".f()".repeat(100_000)),
            ] {
                let error = evaluate_owned(&long[..long.len().min(60_000)], &root)
                    .unwrap_err()
                    .to_string();
                assert!(error.contains("chains more than"), "{error}");
            }
            let error = evaluate_owned(&format!("1{}", " + 1".repeat(20_000)), &root)
                .unwrap_err()
                .to_string();
            assert!(error.contains("longer than"), "{error}");
            // The longest chain allowed, inside the deepest nesting allowed, still evaluates.
            // The longest chains allowed, inside the deepest nesting allowed, still evaluate.
            let chain = format!("1{}", " + 1".repeat(127));
            assert_eq!(render(&chain, &root), ["128"]);
            let nested = format!(
                "{}1{}{}",
                "(1 + ".repeat(60),
                " + 1".repeat(67),
                ")".repeat(60)
            );
            assert_eq!(render(&nested, &root), ["128"]);
            let selects = format!("1{}{}", ".select($this + 1".repeat(60), ")".repeat(60));
            assert_eq!(render(&selects, &root), ["61"]);
        });
    }

    #[test]
    fn an_expression_that_does_too_much_work_is_refused() {
        let root = json!({});
        for expression in [
            format!("(1|2){}", ".select(1|2|3)".repeat(40)),
            format!("(1|2){}", ".select($this.combine($this))".repeat(30)),
            format!("(1|2){}.distinct()", ".select(1|2|3)".repeat(9)),
        ] {
            let error = evaluate_owned(&expression, &root).unwrap_err().to_string();
            assert!(error.contains("units of work"), "{error}");
        }
        assert_eq!(
            render("(1|2).select(1|2).select(1|2).count()", &root),
            ["8"]
        );
    }

    #[test]
    fn arithmetic_that_does_not_fit_is_empty_not_a_panic() {
        let root = json!({});
        let big = "79228162514264337593543950335.0";
        for expression in [
            format!("{big} + {big}"),
            format!("{big} * 10"),
            format!("-{big} - {big}"),
            format!("{big} / 0.0000000000000000000000000001"),
            format!("{big} div 0.0000000000000000000000000001"),
            format!("{big} mod 0"),
            format!("{big} 'g' * 10 'g'"),
            format!("{big} 'kg' + {big} 'kg'"),
            format!("{big} 'kg' > 1 'g'"),
        ] {
            let found = evaluate_owned(&expression, &root);
            assert!(
                found.as_ref().map_or(true, Vec::is_empty),
                "{expression}: {found:?}"
            );
        }
        for expression in [
            "1 'g2147483647' = 1 'g2147483647'",
            "1 'kg10' > 1 'g'",
            "1 'mg-10' ~ 1 'g'",
        ] {
            let _ = evaluate_owned(expression, &root);
        }
    }

    #[test]
    fn strings_cannot_grow_past_the_limit() {
        let root = json!({"text": "a".repeat(4_000)});
        let sub = "b".repeat(4_000);
        for expression in [
            format!("text.replace('', '{sub}')"),
            format!("text.replace('a', '{sub}')"),
            format!("text.replaceMatches('a', '{sub}')"),
            format!("text.replaceMatches('(a+)', '{}')", "$1".repeat(400)),
            "((((((((text & text) & (text & text)) & ((text & text) & (text & text))) & (((text & text) & (text & text)) & ((text & text) & (text & text)))) & 'x') & text) & text) & text) & ((((text & text) & (text & text)) & ((text & text) & (text & text))) & (((text & text) & (text & text)) & ((text & text) & (text & text))))".replace("text", "(text & text & text & text & text & text & text & text)"),
        ] {
            let error = evaluate_owned(&expression, &root).unwrap_err().to_string();
            assert!(error.contains("longer than"), "{expression}: {error}");
        }
        assert_eq!(render("'abc'.replace('', '-')", &root), ["-a-b-c-"]);
        assert_eq!(
            render("'abc'.replaceMatches('(b)', '$1$1')", &root),
            ["abbc"]
        );
        assert_eq!(render("'a' & 'b' + 'c'", &root), ["abc"]);
    }

    #[test]
    fn sum_min_max_and_avg_follow_the_fhirpath_aggregates() {
        let root = json!({});
        assert_eq!(render("(2 | 3 | 4).sum()", &root), ["9"]);
        assert_eq!(render("(1.5 | 2).sum()", &root), ["3.5"]);
        assert_eq!(
            render("{}.sum()", &root),
            ["0"],
            "aggregate($total + $this, 0)"
        );
        assert_eq!(render("(4 | 2 | 9).min()", &root), ["2"]);
        assert_eq!(render("(4 | 2 | 9).max()", &root), ["9"]);
        assert_eq!(render("('b' | 'a').min()", &root), ["a"]);
        assert!(render("{}.max()", &root).is_empty());
        assert_eq!(render("(1 | 2).avg()", &root), ["1.5"]);
        assert!(render("{}.avg()", &root).is_empty());
    }

    /// `testJoin` and `testJoinEmpty` of the HL7 suite, which has them for a later draft.
    #[test]
    fn join_makes_one_string() {
        let root = json!({"name": [
            {"given": ["Peter", "James"]}, {"given": ["Jim"]}, {"given": ["Peter", "James"]}
        ]});
        assert_eq!(
            render("name.given.join(',')", &root),
            ["Peter,James,Jim,Peter,James"]
        );
        assert_eq!(
            render("name.given.take(2).join()", &root),
            ["PeterJames"],
            "no separator"
        );
        assert!(render("name.prefix.join(',')", &root).is_empty());
        assert_eq!(render("(1 | 2.5).join(' to ')", &root), ["1 to 2.5"]);
        assert!(evaluate_owned("name.join(',')", &root).is_err());
        let long = json!({"text": "a".repeat(4_000)});
        let pieces = ["text"; 40].join(".combine(") + &")".repeat(39);
        let error = evaluate_owned(&format!("{pieces}.join('{}')", "-".repeat(30_000)), &long)
            .unwrap_err()
            .to_string();
        assert!(error.contains("longer than"), "{error}");
    }

    #[test]
    fn union_and_distinct_keep_items_that_are_not_equal() {
        let root = json!({});
        // Equivalent but not equal: `~` rounds to the less precise decimal and ignores case.
        assert_eq!(render("(1.5 | 2)", &root), ["1.5", "2"]);
        assert_eq!(render("('a' | 'A').count()", &root), ["2"]);
        assert_eq!(render("(1.5).union(2).count()", &root), ["2"]);
        assert_eq!(render("(1.5).combine(2).distinct().count()", &root), ["2"]);
        assert_eq!(render("(1.5).combine(2).isDistinct()", &root), ["true"]);
        // Equal items are still kept once.
        assert_eq!(render("(1 | 1.0 | 2)", &root), ["1", "2"]);
        assert_eq!(render("('a' | 'a').count()", &root), ["1"]);
        assert_eq!(render("(1).combine(1).isDistinct()", &root), ["false"]);
    }

    #[test]
    fn subset_of_and_superset_of_compare_members_with_equals() {
        let root = json!({});
        assert_eq!(render("(1.5).subsetOf(2)", &root), ["false"]);
        assert_eq!(render("(2).supersetOf(1.5)", &root), ["false"]);
        assert_eq!(render("('a').subsetOf('A' | 'b')", &root), ["false"]);
        assert_eq!(render("(1 | 2).subsetOf(1.0 | 2 | 3)", &root), ["true"]);
        assert_eq!(render("(1 | 2 | 3).supersetOf(2 | 3)", &root), ["true"]);
        assert_eq!(render("{}.subsetOf(1)", &root), ["true"]);
    }

    #[test]
    fn a_choice_element_is_found_by_its_json_name_where_the_model_knows_nothing() {
        let response = json!({
            "resourceType": "QuestionnaireResponse",
            "item": [
                {"linkId": "q1", "answer": [{"valueCoding": {"code": "2"}}]},
                {"linkId": "q2", "answer": [{"valueInteger": 3}]},
                {"linkId": "q3", "answer": [{"valueDecimal": 1.5}]},
                {"linkId": "q4", "answer": [{"valueBoolean": true}]}
            ]
        });
        assert_eq!(render("item.answer.value.count()", &response), ["4"]);
        assert_eq!(render("item.answer.value.code", &response), ["2"]);
        assert_eq!(
            render("item.where(linkId = 'q2').answer.value + 1", &response),
            ["4"]
        );
        assert_eq!(
            render("item.where(linkId = 'q3').answer.value * 2", &response),
            ["3.0"]
        );
        assert_eq!(
            render("item.where(linkId = 'q4').answer.value", &response),
            ["true"]
        );
        // Only names FHIR gives a choice element: `codeFilter` is not a `code[x]`.
        let requirement = json!({"resourceType": "Library", "codeFilter": [{"path": "code"}]});
        assert!(render("code", &requirement).is_empty());
    }

    #[test]
    fn weight_reads_a_codings_own_ordinal_value() {
        let coding = json!({
            "resourceType": "Parameters",
            "parameter": [{"valueCoding": {"code": "a", "extension": [{
                "url": "http://hl7.org/fhir/StructureDefinition/ordinalValue",
                "valueDecimal": 2.5
            }]}}, {"valueCoding": {"code": "b", "extension": [{
                "url": "http://hl7.org/fhir/StructureDefinition/itemWeight",
                "valueDecimal": 1
            }]}}, {"valueCoding": {"code": "c"}}]
        });
        assert_eq!(render("parameter.value.weight()", &coding), ["2.5", "1"]);
        assert_eq!(render("parameter.value.ordinal().sum()", &coding), ["3.5"]);
    }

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

    #[test]
    fn an_unknown_function_parses_and_fails_when_evaluated_after_its_arguments() {
        let root = json!({"resourceType": "Patient"});
        let run = |text: &str| {
            let expr = parse(text).unwrap();
            evaluate(&expr, &root, &Model::new(), &EmptyHost).map_err(|error| error.message)
        };
        assert_eq!(
            run("Patient.split(',')").unwrap_err(),
            "unsupported function split"
        );
        assert_eq!(run("bogus()").unwrap_err(), "unsupported function bogus");
        assert_eq!(
            run("bogus((1 | 2).single())").unwrap_err(),
            "single() expected one item"
        );
        assert!(run("{}.where(bogus())").unwrap().is_empty());
    }
}
