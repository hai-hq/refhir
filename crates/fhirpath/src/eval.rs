use std::borrow::Cow;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::Arc;

use regex::Regex;
use rust_decimal::Decimal;
use serde_json::{Map, Value as Json};

use crate::ast::{BinOp, Expr, Func, UnaryOp};
use crate::error::Error;
use crate::host::{civil_from_days, days_from_civil, Host};
use crate::model::{simple_name, Model};
use crate::ucum::{self, Measured};
use crate::value::{
    collections_equal, collections_equivalent, equal_pair, format_decimal, magnitude_in,
    number_text, rounded, Temporal, Value,
};

/// `'a` is the life of the resources evaluated against, which every value read from them borrows;
/// `'c` is this evaluation's.
struct Ctx<'c, 'a> {
    resource: &'a Json,
    root_resource: &'a Json,
    context: &'c Value<'a>,
    model: &'c Model,
    host: &'c dyn Host,
    this_item: Option<Value<'a>>,
    index: Option<i64>,
    total: Option<Value<'a>>,
    /// Evaluate the way R4 `ElementDefinition.constraint` expressions were written and checked
    /// (by the HL7 reference validator), where that differs from normative FHIRPath:
    /// `as()` applies to each item, where normative FHIRPath rejects a collection; and `is`
    /// on an empty collection is `false` as an operand of a boolean operator, where normative
    /// FHIRPath answers empty.
    r4_invariant: bool,
    /// `as()` applies to each item, as in an R4 invariant, and nothing else changes. R4 search
    /// parameters need it: `Observation.component.value as Quantity` reads every component.
    cast_each: bool,
    /// The work this evaluation may still do, shared by every scope of it.
    budget: &'c Cell<u64>,
}

/// The work one evaluation may do: a unit for each step, each item a step yields, and each
/// 64 comparisons of a set operation. Real invariants and search parameters use a small part.
pub const MAX_WORK: u64 = 5_000_000;

pub fn evaluate_expr<'a>(
    expr: &Expr,
    root: &'a Json,
    model: &Model,
    host: &dyn Host,
) -> Result<Vec<Value<'a>>, Error> {
    evaluate_at(expr, root, "", root, root, model, host)
}

/// Evaluate `expr` with `focus` as the context node.
///
/// `%context` is the focus. `%resource` is the resource that contains it.
/// `%rootResource` is the outermost resource when the focus sits in a contained
/// resource. `evaluate_expr` passes the same JSON for all three.
pub fn evaluate_at<'a>(
    expr: &Expr,
    focus: &'a Json,
    focus_path: &str,
    resource: &'a Json,
    root_resource: &'a Json,
    model: &Model,
    host: &dyn Host,
) -> Result<Vec<Value<'a>>, Error> {
    evaluate_focused(
        expr,
        focus,
        focus_path,
        resource,
        root_resource,
        model,
        host,
        false,
        false,
    )
}

/// Like `evaluate_at`, with a value as the context node, such as one another expression gave.
pub fn evaluate_from<'a>(
    expr: &Expr,
    context: Value<'a>,
    resource: &'a Json,
    model: &Model,
    host: &dyn Host,
) -> Result<Vec<Value<'a>>, Error> {
    evaluate_node(expr, context, resource, resource, model, host, false, false)
}

/// Like `evaluate_expr`, but `as()` keeps every item that casts, for a search parameter's
/// expression.
pub fn evaluate_search<'a>(
    expr: &Expr,
    root: &'a Json,
    model: &Model,
    host: &dyn Host,
) -> Result<Vec<Value<'a>>, Error> {
    evaluate_focused(expr, root, "", root, root, model, host, false, true)
}

/// Like `evaluate_at`, but the way R4 `ElementDefinition.constraint` expressions were written
/// for: `as()` keeps every item that casts (`dom-3` calls `descendants().as(canonical)`), and
/// a type test of nothing is false as an operand of `and`, `or`, `xor` or `implies` (`ras-2` is
/// `probability is decimal implies ...`, which a prediction without a probability meets).
pub fn evaluate_invariant<'a>(
    expr: &Expr,
    focus: &'a Json,
    focus_path: &str,
    resource: &'a Json,
    root_resource: &'a Json,
    model: &Model,
    host: &dyn Host,
) -> Result<Vec<Value<'a>>, Error> {
    evaluate_focused(
        expr,
        focus,
        focus_path,
        resource,
        root_resource,
        model,
        host,
        true,
        true,
    )
}

// The evaluator is recursive and passes its traversal context positionally; bundling it would
// cost an allocation or a copy on every step.
#[allow(clippy::too_many_arguments)]
fn evaluate_focused<'a>(
    expr: &Expr,
    focus: &'a Json,
    focus_path: &str,
    resource: &'a Json,
    root_resource: &'a Json,
    model: &Model,
    host: &dyn Host,
    r4_invariant: bool,
    cast_each: bool,
) -> Result<Vec<Value<'a>>, Error> {
    let focus_node = node_from_json(
        Cow::Borrowed(focus),
        focus_type(focus, focus_path, model),
        focus_path,
        Vec::new(),
    );
    evaluate_node(
        expr,
        focus_node,
        resource,
        root_resource,
        model,
        host,
        r4_invariant,
        cast_each,
    )
}

#[allow(clippy::too_many_arguments)]
fn evaluate_node<'a>(
    expr: &Expr,
    focus_node: Value<'a>,
    resource: &'a Json,
    root_resource: &'a Json,
    model: &Model,
    host: &dyn Host,
    r4_invariant: bool,
    cast_each: bool,
) -> Result<Vec<Value<'a>>, Error> {
    let budget = Cell::new(MAX_WORK);
    let ctx = Ctx {
        resource,
        root_resource,
        context: &focus_node,
        model,
        host,
        this_item: None,
        index: None,
        total: None,
        r4_invariant,
        cast_each,
        budget: &budget,
    };
    let outcome = ctx.eval(expr, std::slice::from_ref(&focus_node), true)?;
    Ok(outcome.items)
}

fn focus_type(focus: &Json, focus_path: &str, model: &Model) -> Option<Arc<str>> {
    if focus_path.is_empty() {
        return resource_type(focus);
    }
    model
        .element_types(focus_path)
        .first()
        .map(|name| Arc::from(name.as_str()))
        .or_else(|| resource_type(focus))
}

struct Outcome<'a> {
    items: Vec<Value<'a>>,
    ordered: bool,
}

impl<'c, 'a> Ctx<'c, 'a> {
    /// Takes `units` from the budget, or fails when it is spent.
    fn spend(&self, units: usize) -> Result<(), Error> {
        let left = self.budget.get();
        match left.checked_sub(units as u64) {
            Some(rest) => {
                self.budget.set(rest);
                Ok(())
            }
            None => {
                self.budget.set(0);
                Err(Error::eval(format!(
                    "expression does more than {MAX_WORK} units of work"
                )))
            }
        }
    }

    /// Charges comparing each of `left` items with each of `right`.
    fn spend_pairs(&self, left: usize, right: usize) -> Result<(), Error> {
        self.spend(left.saturating_mul(right) / 64)
    }

    #[inline]
    fn eval(&self, expr: &Expr, focus: &[Value<'a>], ordered: bool) -> Result<Outcome<'a>, Error> {
        self.spend(1)?;
        let outcome = self.eval_node(expr, focus, ordered)?;
        self.spend(outcome.items.len())?;
        Ok(outcome)
    }

    fn eval_node(
        &self,
        expr: &Expr,
        focus: &[Value<'a>],
        ordered: bool,
    ) -> Result<Outcome<'a>, Error> {
        match expr {
            Expr::Empty => Ok(Outcome {
                items: vec![],
                ordered: true,
            }),
            Expr::Bool(value) => Ok(one(Value::system_bool(*value))),
            Expr::Int(value) => Ok(one(Value::Integer(*value))),
            Expr::Decimal(value, scale) => Ok(one(Value::Decimal {
                value: *value,
                scale: *scale,
            })),
            Expr::Str(value) => Ok(one(Value::String(value.clone()))),
            Expr::Date(value) => Ok(one(Value::Date(value.clone()))),
            Expr::DateTime(value) => Ok(one(Value::DateTime(value.clone()))),
            Expr::Time(value) => Ok(one(Value::Time(value.clone()))),
            Expr::Quantity(value, scale, unit) => Ok(one(Value::Quantity {
                value: *value,
                scale: *scale,
                unit: unit.clone(),
            })),
            Expr::This => Ok(self.this_item.clone().map(one).unwrap_or_else(|| Outcome {
                items: focus.to_vec(),
                ordered,
            })),
            Expr::IndexVar => Ok(self
                .index
                .map(|index| one(Value::Integer(index)))
                .unwrap_or(Outcome {
                    items: vec![],
                    ordered: true,
                })),
            Expr::Total => Ok(self.total.clone().map(one).unwrap_or(Outcome {
                items: vec![],
                ordered: true,
            })),
            Expr::Variable(name) => {
                if let Some(mut items) = self.host.lookup_variable(name)? {
                    // A JSON null a host binds is no element.
                    items.retain(|item| !is_nothing(item));
                    return Ok(Outcome {
                        items,
                        ordered: true,
                    });
                }
                Ok(one(self.variable(name)?))
            }
            Expr::TypeName(name) => Ok(one(Value::String(simple_name(name).to_string()))),
            Expr::Ident(name) => self.eval_ident(name, focus, ordered),
            Expr::Member(target, name) => {
                let target = self.eval(target, focus, ordered)?;
                self.members(&target.items, name, target.ordered)
            }
            Expr::Index(target, index) => {
                let target = self.eval(target, focus, ordered)?;
                self.require_ordered(&target)?;
                let index = self.singleton_int(&self.eval(index, focus, ordered)?.items)?;
                Ok(match index {
                    Some(index) if index >= 0 => target
                        .items
                        .get(index as usize)
                        .cloned()
                        .map(one)
                        .unwrap_or(Outcome {
                            items: vec![],
                            ordered: true,
                        }),
                    _ => Outcome {
                        items: vec![],
                        ordered: true,
                    },
                })
            }
            Expr::Unary(op, inner) => self.eval_unary(*op, inner, focus, ordered),
            Expr::Binary(op, left, right) => self.eval_binary(*op, left, right, focus, ordered),
            Expr::Is(inner, name) => {
                let items = self.eval(inner, focus, ordered)?.items;
                Ok(bool_outcome(self.is_type(&items, name)?))
            }
            Expr::As(inner, name) => {
                let items = self.eval(inner, focus, ordered)?.items;
                Ok(Outcome {
                    items: self.cast(&items, name)?,
                    ordered: true,
                })
            }
            Expr::Call {
                focus: call_focus,
                name,
                func,
                args,
            } => {
                let input = if let Some(call_focus) = call_focus {
                    self.eval(call_focus, focus, ordered)?
                } else {
                    Outcome {
                        items: focus.to_vec(),
                        ordered,
                    }
                };
                self.call(*func, name, &input, args, focus)
            }
        }
    }

    fn eval_ident(
        &self,
        name: &str,
        focus: &[Value<'a>],
        ordered: bool,
    ) -> Result<Outcome<'a>, Error> {
        if focus.iter().any(|item| self.model_has_child(item, name)) {
            return self.members(focus, name, ordered);
        }
        let children = self.members(focus, name, ordered)?;
        if !children.items.is_empty() {
            return Ok(children);
        }
        if self.model.is_type(name) || name.chars().next().is_some_and(|ch| ch.is_uppercase()) {
            let items = focus
                .iter()
                .filter(|item| self.value_is(item, name))
                .cloned()
                .collect();
            return Ok(Outcome { items, ordered });
        }
        if self.host.strict() && self.model_loaded(focus) {
            return Err(Error::eval(format!("unknown element {name}")));
        }
        Ok(Outcome {
            items: vec![],
            ordered: true,
        })
    }

    fn members(
        &self,
        focus: &[Value<'a>],
        name: &str,
        ordered: bool,
    ) -> Result<Outcome<'a>, Error> {
        let mut items = Vec::new();
        for item in focus {
            if let Value::TypeInfo {
                namespace,
                name: type_name,
            } = item
            {
                let text = match name {
                    "namespace" => namespace.clone(),
                    "name" => type_name.clone(),
                    _ => continue,
                };
                items.push(Value::String(text));
                continue;
            }
            items.extend(self.child(item, name)?);
        }
        Ok(Outcome { items, ordered })
    }

    fn child(&self, item: &Value<'a>, name: &str) -> Result<Vec<Value<'a>>, Error> {
        let Value::Node { json, path, .. } = item else {
            return Ok(vec![]);
        };
        let json = Base::of(json);
        if name == "extension" && !json.json().is_object() {
            return Ok(primitive_extensions(item));
        }
        let step = self.model.step(path, name);
        if let Some(choice) = &step.choice {
            return Ok(choice_values(json, choice, path, name));
        }
        if step.loaded && !step.known && name != "id" && name != "resourceType" {
            if self.host.strict() {
                return Err(Error::eval(format!("unknown element {name}")));
            }
            return Ok(vec![]);
        }
        let value = json.get(name);
        let found = materialize_list(
            value,
            siblings_of(json, name, step.fhir_type.as_deref()),
            step.fhir_type.as_ref(),
            &step.child_path,
        );
        if value.is_none() && found.is_empty() && !step.loaded {
            // Where the model does not know the node, a choice element is found by how FHIR JSON
            // names it (`value[x]` is `valueCoding`, `valueInteger`, ...).
            let mut found = choice_values(json, "", path, name);
            found.retain(|value| {
                let type_name = value.type_name().1;
                suffix_is_primitive(type_name) || CHOICE_TYPES.contains(&type_name)
            });
            return Ok(found);
        }
        Ok(found)
    }

    fn model_has_child(&self, item: &Value<'a>, name: &str) -> bool {
        let Value::Node { path, .. } = item else {
            return false;
        };
        let step = self.model.step(path, name);
        step.known || step.choice.is_some()
    }

    fn model_loaded(&self, focus: &[Value<'a>]) -> bool {
        focus.iter().any(|item| match item {
            Value::Node { path, .. } => self.model_loaded_path(path),
            _ => false,
        })
    }

    fn model_loaded_path(&self, path: &str) -> bool {
        !self.model.element_types(path).is_empty() || self.model.is_type(path)
    }

    fn value_is(&self, item: &Value<'a>, target: &str) -> bool {
        let (want_namespace, want_name) = split_type(target);
        let (namespace, name) = item.type_name();
        if let Some(want_namespace) = want_namespace {
            if namespace != want_namespace {
                return false;
            }
        }
        if self.model.is_a(name, want_name)
            && (namespace == "FHIR" || want_namespace.is_some() || want_name == name)
        {
            return true;
        }
        let target = want_name;
        if namespace == "System" && system_name(target) == Some(name) {
            return true;
        }
        if let Value::Node {
            json, fhir_type, ..
        } = item
        {
            if json.get("resourceType").and_then(|value| value.as_str()) == Some(target) {
                return true;
            }
            if let Some(fhir_type) = fhir_type {
                return self.model.is_a(fhir_type, target);
            }
        }
        false
    }

    fn is_type(&self, items: &[Value<'a>], target: &str) -> Result<Option<bool>, Error> {
        let Some(item) = singleton(items)? else {
            return Ok(None);
        };
        Ok(Some(self.value_is(item, target)))
    }

    fn cast(&self, items: &[Value<'a>], target: &str) -> Result<Vec<Value<'a>>, Error> {
        if self.cast_each && items.len() > 1 {
            let mut kept = Vec::new();
            for item in items {
                kept.extend(self.cast_one(item, target));
            }
            return Ok(kept);
        }
        let Some(item) = singleton(items)? else {
            return Ok(vec![]);
        };
        Ok(self.cast_one(item, target))
    }

    fn cast_one(&self, item: &Value<'a>, target: &str) -> Vec<Value<'a>> {
        let cast = cast_one(item, target);
        if cast.is_empty() && self.abstract_resource(item, target) {
            return vec![item.clone()];
        }
        cast
    }

    fn eval_unary(
        &self,
        op: UnaryOp,
        inner: &Expr,
        focus: &[Value<'a>],
        ordered: bool,
    ) -> Result<Outcome<'a>, Error> {
        let items = self.eval(inner, focus, ordered)?.items;
        let items = operand(&items);
        if items.is_empty() {
            return Ok(Outcome {
                items: vec![],
                ordered: true,
            });
        }
        let item =
            singleton(items)?.ok_or_else(|| Error::eval("unary operator expected one item"))?;
        if let Value::Quantity { value, scale, unit } = item {
            let value = match op {
                UnaryOp::Plus => *value,
                UnaryOp::Minus => -*value,
            };
            return Ok(one(Value::Quantity {
                value,
                scale: *scale,
                unit: unit.clone(),
            }));
        }
        let number =
            number_of(item).ok_or_else(|| Error::eval("unary operator expected a number"))?;
        let value = match op {
            UnaryOp::Plus => number.0,
            UnaryOp::Minus => -number.0,
        };
        Ok(one(
            if matches!(item, Value::Integer(_)) && matches!(op, UnaryOp::Minus | UnaryOp::Plus) {
                Value::Integer(value.try_into().unwrap_or(0))
            } else {
                Value::Decimal {
                    value,
                    scale: number.1,
                }
            },
        ))
    }

    fn eval_binary(
        &self,
        op: BinOp,
        left: &Expr,
        right: &Expr,
        focus: &[Value<'a>],
        ordered: bool,
    ) -> Result<Outcome<'a>, Error> {
        if matches!(op, BinOp::And | BinOp::Or | BinOp::Xor | BinOp::Implies) {
            return self.eval_logic(op, left, right, focus, ordered);
        }
        let left_out = self.eval(left, focus, ordered)?;
        let right_out = self.eval(right, focus, ordered)?;
        if matches!(op, BinOp::Union) {
            let all = left_out.items.len() + right_out.items.len();
            self.spend_pairs(all, all)?;
            return Ok(Outcome {
                items: union(&left_out.items, &right_out.items),
                ordered: true,
            });
        }
        // Every other operator reads the values of its operands.
        let left_items = operand(&left_out.items);
        let right_items = operand(&right_out.items);
        if matches!(op, BinOp::Concat) {
            if left_items.len() > 1 || right_items.len() > 1 {
                return Ok(Outcome {
                    items: vec![],
                    ordered: true,
                });
            }
            let left = singleton_string(left_items)?.unwrap_or_default();
            let right = singleton_string(right_items)?.unwrap_or_default();
            check_string_growth(left.len() + right.len(), left.len().max(right.len()))?;
            return Ok(one(Value::String(format!("{left}{right}"))));
        }
        if matches!(op, BinOp::In | BinOp::Contains) {
            let (needle, haystack) = match op {
                BinOp::In => (left_items, right_items),
                _ => (right_items, left_items),
            };
            if needle.is_empty() {
                return Ok(Outcome {
                    items: vec![],
                    ordered: true,
                });
            }
            if haystack.is_empty() {
                return Ok(one(Value::system_bool(false)));
            }
            return Ok(one(Value::system_bool(membership(needle, haystack))));
        }
        if left_items.is_empty() || right_items.is_empty() {
            return match op {
                BinOp::Eq | BinOp::NotEq | BinOp::Lt | BinOp::Gt | BinOp::LtEq | BinOp::GtEq => {
                    Ok(Outcome {
                        items: vec![],
                        ordered: true,
                    })
                }
                BinOp::Equiv => Ok(one(Value::system_bool(
                    left_items.is_empty() && right_items.is_empty(),
                ))),
                BinOp::NotEquiv => Ok(one(Value::system_bool(
                    !(left_items.is_empty() && right_items.is_empty()),
                ))),
                _ => Ok(Outcome {
                    items: vec![],
                    ordered: true,
                }),
            };
        }
        match op {
            BinOp::Eq => Ok(bool_outcome(collections_equal(left_items, right_items))),
            BinOp::NotEq => Ok(bool_outcome(
                collections_equal(left_items, right_items).map(|value| !value),
            )),
            BinOp::Equiv => Ok(one(Value::system_bool(collections_equivalent(
                left_items,
                right_items,
            )))),
            BinOp::NotEquiv => Ok(one(Value::system_bool(!collections_equivalent(
                left_items,
                right_items,
            )))),
            BinOp::Lt | BinOp::Gt | BinOp::LtEq | BinOp::GtEq => {
                let left = singleton(left_items)?
                    .ok_or_else(|| Error::eval("comparison expected one item"))?;
                let right = singleton(right_items)?
                    .ok_or_else(|| Error::eval("comparison expected one item"))?;
                Ok(bool_outcome(compare(left, right, op)))
            }
            _ => {
                let left = singleton(left_items)?
                    .ok_or_else(|| Error::eval("operator expected one item"))?;
                let right = singleton(right_items)?
                    .ok_or_else(|| Error::eval("operator expected one item"))?;
                Ok(self
                    .arithmetic(op, left, right)?
                    .map(one)
                    .unwrap_or(Outcome {
                        items: vec![],
                        ordered: true,
                    }))
            }
        }
    }

    /// An operand of `and`, `or`, `xor` or `implies`. Normative FHIRPath answers empty for a type
    /// test of nothing, and an invariant that answers empty fails; R4 invariants use
    /// `x is T implies ...` as a guard that holds when there is no x. So in an invariant, and only
    /// as such an operand, a type test of nothing is false. `(x is T).empty()` keeps its meaning.
    fn logic_operand(
        &self,
        expr: &Expr,
        focus: &[Value<'a>],
        ordered: bool,
    ) -> Result<Option<bool>, Error> {
        let value = bool_operand(&self.eval(expr, focus, ordered)?.items)?;
        let type_test = match expr {
            Expr::Is(..) => true,
            Expr::Call { func, .. } => *func == Func::Is,
            _ => false,
        };
        if value.is_none() && type_test && self.r4_invariant {
            return Ok(Some(false));
        }
        Ok(value)
    }

    fn eval_logic(
        &self,
        op: BinOp,
        left: &Expr,
        right: &Expr,
        focus: &[Value<'a>],
        ordered: bool,
    ) -> Result<Outcome<'a>, Error> {
        let left = self.logic_operand(left, focus, ordered)?;
        // Where the left operand decides the answer, the right one is evaluated only if it could
        // fail: an error it raises is the answer, as it was before this shortcut.
        let decided = match (op, left) {
            (BinOp::Or, Some(true)) => Some(true),
            (BinOp::And, Some(false)) => Some(false),
            (BinOp::Implies, Some(false)) => Some(true),
            _ => None,
        };
        if let Some(value) = decided {
            if !self.host.strict() && right.lenient_single() {
                return Ok(one(Value::system_bool(value)));
            }
        }
        let right = self.logic_operand(right, focus, ordered)?;
        let value = match op {
            BinOp::And => match (left, right) {
                (Some(false), _) | (_, Some(false)) => Some(false),
                (Some(true), Some(true)) => Some(true),
                _ => None,
            },
            BinOp::Or => match (left, right) {
                (Some(true), _) | (_, Some(true)) => Some(true),
                (Some(false), Some(false)) => Some(false),
                _ => None,
            },
            BinOp::Xor => match (left, right) {
                (Some(a), Some(b)) => Some(a != b),
                _ => None,
            },
            BinOp::Implies => match (left, right) {
                (Some(false), _) => Some(true),
                (Some(true), Some(value)) => Some(value),
                (Some(true), None) => None,
                (None, Some(true)) => Some(true),
                (None, _) => None,
            },
            _ => None,
        };
        Ok(value
            .map(|value| one(Value::system_bool(value)))
            .unwrap_or(Outcome {
                items: vec![],
                ordered: true,
            }))
    }

    fn arithmetic(
        &self,
        op: BinOp,
        left: &Value<'a>,
        right: &Value<'a>,
    ) -> Result<Option<Value<'a>>, Error> {
        if let Some(result) = date_math(op, left, right)? {
            return Ok(Some(result));
        }
        if matches!(op, BinOp::Add) {
            if let (Some(left), Some(right)) = (concat_text(left), concat_text(right)) {
                check_string_growth(left.len() + right.len(), left.len().max(right.len()))?;
                return Ok(Some(Value::String(format!("{left}{right}"))));
            }
        }
        if let (Some(left_q), Some(right_q)) = (measured(left), measured(right)) {
            return Ok(quantity_math(
                op,
                &left_q,
                &right_q,
                quantity_scale(left),
                quantity_scale(right),
            ));
        }
        let Some((left_n, left_scale)) = number_of(left) else {
            return Ok(None);
        };
        let Some((right_n, right_scale)) = number_of(right) else {
            return Ok(None);
        };
        let both_int = matches!(left, Value::Integer(_)) && matches!(right, Value::Integer(_));
        // A result that does not fit is empty, as a division by zero is.
        match op {
            BinOp::Add => Ok(left_n
                .checked_add(right_n)
                .map(|value| number_value(value, left_scale.max(right_scale), both_int))),
            BinOp::Sub => Ok(left_n
                .checked_sub(right_n)
                .map(|value| number_value(value, left_scale.max(right_scale), both_int))),
            BinOp::Mul => Ok(left_n.checked_mul(right_n).map(|value| {
                number_value(value, left_scale.saturating_add(right_scale), both_int)
            })),
            BinOp::Div => {
                let Some(value) = left_n.checked_div(right_n) else {
                    return Ok(None);
                };
                Ok(Some(Value::Decimal {
                    value,
                    scale: quotient_scale(value, left_scale.max(right_scale)),
                }))
            }
            BinOp::TruncDiv => Ok(left_n
                .checked_div(right_n)
                .and_then(|value| value.trunc().try_into().ok())
                .map(Value::Integer)),
            BinOp::Mod => Ok(left_n
                .checked_rem(right_n)
                .map(|value| number_value(value, left_scale.max(right_scale), both_int))),
            _ => Ok(None),
        }
    }

    fn call(
        &self,
        func: Func,
        name: &str,
        input: &Outcome<'a>,
        args: &[Expr],
        outer: &[Value<'a>],
    ) -> Result<Outcome<'a>, Error> {
        match func {
            Func::Where
            | Func::Select
            | Func::Repeat
            | Func::All
            | Func::Exists
            | Func::Aggregate
            | Func::Iif
            | Func::Trace
            | Func::Sort
            | Func::Is
            | Func::As => self.call_expr(func, name, input, args, outer),
            _ => {
                let mut values = Vec::new();
                for arg in args {
                    values.push(self.eval(arg, outer, true)?.items);
                }
                self.call_values(func, name, input, &values)
            }
        }
    }

    fn call_expr(
        &self,
        func: Func,
        name: &str,
        input: &Outcome<'a>,
        args: &[Expr],
        outer: &[Value<'a>],
    ) -> Result<Outcome<'a>, Error> {
        match func {
            Func::Where => {
                let criteria = args
                    .first()
                    .ok_or_else(|| Error::eval("where() criteria required"))?;
                let mut kept = Vec::new();
                for (index, item) in input.items.iter().enumerate() {
                    if self.criteria(criteria, item, index as i64, outer)? {
                        kept.push(item.clone());
                    }
                }
                Ok(Outcome {
                    items: kept,
                    ordered: input.ordered,
                })
            }
            Func::Select => {
                let projection = args
                    .first()
                    .ok_or_else(|| Error::eval("select() projection required"))?;
                let mut items = Vec::new();
                for (index, item) in input.items.iter().enumerate() {
                    let child =
                        self.scoped(Some(item.clone()), Some(index as i64), self.total.clone());
                    items.extend(
                        child
                            .eval(projection, std::slice::from_ref(item), input.ordered)?
                            .items,
                    );
                }
                Ok(Outcome {
                    items,
                    ordered: input.ordered,
                })
            }
            Func::All => {
                let criteria = args
                    .first()
                    .ok_or_else(|| Error::eval("all() criteria required"))?;
                for (index, item) in input.items.iter().enumerate() {
                    if !self.criteria(criteria, item, index as i64, outer)? {
                        return Ok(one(Value::system_bool(false)));
                    }
                }
                Ok(one(Value::system_bool(true)))
            }
            Func::Exists => {
                if args.is_empty() {
                    return Ok(one(Value::system_bool(!input.items.is_empty())));
                }
                let criteria = &args[0];
                for (index, item) in input.items.iter().enumerate() {
                    if self.criteria(criteria, item, index as i64, outer)? {
                        return Ok(one(Value::system_bool(true)));
                    }
                }
                Ok(one(Value::system_bool(false)))
            }
            Func::Repeat => {
                let projection = args
                    .first()
                    .ok_or_else(|| Error::eval("repeat() projection required"))?;
                let mut pending = input.items.clone();
                let mut items = Vec::new();
                let mut seen = BTreeMap::new();
                let mut guard = 0;
                while !pending.is_empty() && guard < 64 {
                    guard += 1;
                    let mut next = Vec::new();
                    for item in &pending {
                        let child = self.scoped(Some(item.clone()), None, None);
                        for value in child
                            .eval(projection, std::slice::from_ref(item), true)?
                            .items
                        {
                            let key = value.render();
                            if seen.insert(key, ()).is_none() {
                                next.push(value.clone());
                                items.push(value);
                            }
                        }
                    }
                    pending = next;
                }
                Ok(Outcome {
                    items,
                    ordered: true,
                })
            }
            Func::Aggregate => {
                let projection = args
                    .first()
                    .ok_or_else(|| Error::eval("aggregate() expression required"))?;
                let mut total = if args.len() > 1 {
                    self.eval(&args[1], outer, true)?.items.into_iter().next()
                } else {
                    None
                };
                for (index, item) in input.items.iter().enumerate() {
                    let child = self.scoped(Some(item.clone()), Some(index as i64), total.clone());
                    total = child
                        .eval(projection, std::slice::from_ref(item), true)?
                        .items
                        .into_iter()
                        .next();
                }
                Ok(total.map(one).unwrap_or(Outcome {
                    items: vec![],
                    ordered: true,
                }))
            }
            Func::Iif => {
                if input.items.len() > 1 {
                    return Err(Error::eval("iif() expected at most one item"));
                }
                let focus = input.items.as_slice();
                let scoped = self.scoped(focus.first().cloned(), self.index, self.total.clone());
                let criterion = iif_criterion(
                    &scoped
                        .eval(
                            args.first()
                                .ok_or_else(|| Error::eval("iif() criterion required"))?,
                            focus,
                            true,
                        )?
                        .items,
                );
                match criterion {
                    Some(true) => scoped.eval(
                        args.get(1)
                            .ok_or_else(|| Error::eval("iif() true result required"))?,
                        focus,
                        true,
                    ),
                    Some(false) => args
                        .get(2)
                        .map(|expr| scoped.eval(expr, focus, true))
                        .unwrap_or(Ok(Outcome {
                            items: vec![],
                            ordered: true,
                        })),
                    None => Ok(Outcome {
                        items: vec![],
                        ordered: true,
                    }),
                }
            }
            Func::Trace => Ok(Outcome {
                items: input.items.clone(),
                ordered: input.ordered,
            }),
            Func::Sort => self.sort(input, args),
            Func::Is => {
                let target = type_arg(args.first());
                Ok(bool_outcome(self.is_type(&input.items, &target)?))
            }
            Func::As => {
                let target = type_arg(args.first());
                Ok(Outcome {
                    items: self.cast(&input.items, &target)?,
                    ordered: true,
                })
            }
            _ => Err(Error::eval(format!("unknown function {name}"))),
        }
    }

    fn sort(&self, input: &Outcome<'a>, args: &[Expr]) -> Result<Outcome<'a>, Error> {
        let criteria: Vec<(bool, &Expr)> = args
            .iter()
            .map(|expr| match expr {
                Expr::Unary(crate::ast::UnaryOp::Minus, inner) => (true, inner.as_ref()),
                other => (false, other),
            })
            .collect();
        let mut items = input.items.clone();
        let mut keys = Vec::new();
        for item in &items {
            if criteria.is_empty() {
                keys.push(vec![(false, vec![item.clone()])]);
                continue;
            }
            let mut item_keys = Vec::new();
            for (descending, expr) in &criteria {
                let child = self.scoped(Some(item.clone()), None, self.total.clone());
                let values = child.eval(expr, std::slice::from_ref(item), true)?.items;
                item_keys.push((*descending, values));
            }
            keys.push(item_keys);
        }
        let mut order: Vec<usize> = (0..items.len()).collect();
        order.sort_by(|left, right| {
            for (left_key, right_key) in keys[*left].iter().zip(&keys[*right]) {
                let mut ordering = cmp_sort_key(&left_key.1, &right_key.1);
                if left_key.0 {
                    ordering = ordering.reverse();
                }
                if ordering != std::cmp::Ordering::Equal {
                    return ordering;
                }
            }
            std::cmp::Ordering::Equal
        });
        let sorted = order
            .into_iter()
            .map(|index| items[index].clone())
            .collect();
        let _ = &mut items;
        Ok(Outcome {
            items: sorted,
            ordered: true,
        })
    }

    fn criteria(
        &self,
        expr: &Expr,
        item: &Value<'a>,
        index: i64,
        outer: &[Value<'a>],
    ) -> Result<bool, Error> {
        let child = self.scoped(Some(item.clone()), Some(index), self.total.clone());
        let _ = outer;
        Ok(
            bool_operand(&child.eval(expr, std::slice::from_ref(item), true)?.items)?
                .unwrap_or(false),
        )
    }

    fn scoped(
        &self,
        this_item: Option<Value<'a>>,
        index: Option<i64>,
        total: Option<Value<'a>>,
    ) -> Ctx<'_, 'a> {
        Ctx {
            resource: self.resource,
            root_resource: self.root_resource,
            context: self.context,
            model: self.model,
            host: self.host,
            this_item,
            index,
            total,
            r4_invariant: self.r4_invariant,
            cast_each: self.cast_each,
            budget: self.budget,
        }
    }

    fn call_values(
        &self,
        func: Func,
        name: &str,
        input: &Outcome<'a>,
        args: &[Vec<Value<'a>>],
    ) -> Result<Outcome<'a>, Error> {
        if matches!(
            func,
            Func::Skip | Func::Take | Func::First | Func::Last | Func::Tail | Func::Single
        ) {
            self.require_ordered(input)?;
        }
        match func {
            Func::Empty => Ok(one(Value::system_bool(input.items.is_empty()))),
            Func::Count => Ok(one(Value::Integer(input.items.len() as i64))),
            Func::Not => Ok(bool_outcome(not_of(&input.items))),
            Func::First => Ok(input.items.first().cloned().map(one).unwrap_or(Outcome {
                items: vec![],
                ordered: true,
            })),
            Func::Last => Ok(input.items.last().cloned().map(one).unwrap_or(Outcome {
                items: vec![],
                ordered: true,
            })),
            Func::Tail => Ok(Outcome {
                items: input.items.iter().skip(1).cloned().collect(),
                ordered: true,
            }),
            Func::Single => {
                if input.items.len() > 1 {
                    return Err(Error::eval("single() expected one item"));
                }
                Ok(Outcome {
                    items: input.items.clone(),
                    ordered: true,
                })
            }
            Func::Skip => {
                let count = self
                    .singleton_int(args.first().unwrap_or(&vec![]))?
                    .unwrap_or(0)
                    .max(0) as usize;
                Ok(Outcome {
                    items: input.items.iter().skip(count).cloned().collect(),
                    ordered: true,
                })
            }
            Func::Take => {
                let count = self
                    .singleton_int(args.first().unwrap_or(&vec![]))?
                    .unwrap_or(0)
                    .max(0) as usize;
                Ok(Outcome {
                    items: input.items.iter().take(count).cloned().collect(),
                    ordered: true,
                })
            }
            Func::Distinct => {
                self.spend_pairs(input.items.len(), input.items.len())?;
                Ok(Outcome {
                    items: union(&input.items, &[]),
                    ordered: true,
                })
            }
            Func::IsDistinct => {
                self.spend_pairs(input.items.len(), input.items.len())?;
                Ok(one(Value::system_bool(
                    union(&input.items, &[]).len() == input.items.len(),
                )))
            }
            Func::Combine => {
                let mut items = input.items.clone();
                if let Some(extra) = args.first() {
                    items.extend(extra.clone());
                }
                Ok(Outcome {
                    items,
                    ordered: true,
                })
            }
            Func::Intersect => {
                let right = args.first().map(Vec::as_slice).unwrap_or(&[]);
                self.spend_pairs(input.items.len(), right.len() + input.items.len())?;
                let mut items = Vec::new();
                for item in &input.items {
                    let kept = right
                        .iter()
                        .any(|other| equal_pair(item, other) == Some(true));
                    let fresh = !items
                        .iter()
                        .any(|existing| equal_pair(item, existing) == Some(true));
                    if kept && fresh {
                        items.push(item.clone());
                    }
                }
                Ok(Outcome {
                    items,
                    ordered: true,
                })
            }
            Func::Exclude => {
                let right = args.first().map(Vec::as_slice).unwrap_or(&[]);
                self.spend_pairs(input.items.len(), right.len())?;
                Ok(Outcome {
                    items: input
                        .items
                        .iter()
                        .filter(|item| {
                            !right
                                .iter()
                                .any(|other| equal_pair(item, other) == Some(true))
                        })
                        .cloned()
                        .collect(),
                    ordered: true,
                })
            }
            Func::SubsetOf | Func::SupersetOf => {
                let right = args.first().map(Vec::as_slice).unwrap_or(&[]);
                self.spend_pairs(input.items.len(), right.len())?;
                let (left, right) = if func == Func::SubsetOf {
                    (input.items.as_slice(), right)
                } else {
                    (right, input.items.as_slice())
                };
                // Membership is by `=` (FHIRPath 6.3.4), as for `in`: `1.5` is not in `(2)`.
                let value = left.iter().all(|item| {
                    right
                        .iter()
                        .any(|other| equal_pair(item, other) == Some(true))
                });
                Ok(one(Value::system_bool(value)))
            }
            Func::AllTrue => Ok(one(Value::system_bool(
                input
                    .items
                    .iter()
                    .all(|item| item.as_singleton_bool() == Some(true)),
            ))),
            Func::AnyTrue => Ok(one(Value::system_bool(
                input
                    .items
                    .iter()
                    .any(|item| item.as_singleton_bool() == Some(true)),
            ))),
            Func::AllFalse => Ok(one(Value::system_bool(
                input
                    .items
                    .iter()
                    .all(|item| item.as_singleton_bool() == Some(false)),
            ))),
            Func::AnyFalse => Ok(one(Value::system_bool(
                input
                    .items
                    .iter()
                    .any(|item| item.as_singleton_bool() == Some(false)),
            ))),
            Func::OfType => {
                let target = arg_type(args.first().unwrap_or(&vec![]));
                Ok(Outcome {
                    items: input
                        .items
                        .iter()
                        .filter(|item| self.exact_type(item, &target))
                        .cloned()
                        .collect(),
                    ordered: input.ordered,
                })
            }
            Func::Extension => {
                let url = arg_string(args.first().unwrap_or(&vec![])).unwrap_or_default();
                let mut items = Vec::new();
                for item in &input.items {
                    items.extend(extensions_of(item, &url));
                }
                Ok(Outcome {
                    items,
                    ordered: true,
                })
            }
            Func::HasValue => Ok(one(Value::system_bool(
                input.items.iter().any(|item| item.has_primitive_value()),
            ))),
            Func::HtmlChecks => {
                // Defined by FHIR for the xhtml of a narrative. Nothing in, nothing to say.
                let Some(item) = singleton(operand(&input.items))? else {
                    return Ok(Outcome {
                        items: vec![],
                        ordered: true,
                    });
                };
                let text = match item {
                    Value::String(text) => Some(text.as_str()),
                    Value::Node { json, .. } => json.as_str(),
                    _ => None,
                };
                Ok(one(Value::system_bool(
                    text.is_some_and(crate::xhtml::html_checks),
                )))
            }
            Func::Resolve => self.resolve(input),
            Func::MemberOf => self.member_of(input, args),
            Func::Weight | Func::Ordinal => self.weight(input),
            Func::Sum => self.sum(input),
            Func::Join => join(input, args),
            Func::Avg => {
                let count = values_of(&input.items).count();
                if count == 0 {
                    return Ok(Outcome {
                        items: vec![],
                        ordered: true,
                    });
                }
                let total = self.sum(input)?.items;
                match total.first() {
                    Some(total) => Ok(self
                        .arithmetic(BinOp::Div, total, &Value::Integer(count as i64))?
                        .map(one)
                        .unwrap_or(Outcome {
                            items: vec![],
                            ordered: true,
                        })),
                    None => Ok(Outcome {
                        items: vec![],
                        ordered: true,
                    }),
                }
            }
            Func::Min | Func::Max => {
                let wanted = if func == Func::Min {
                    BinOp::Lt
                } else {
                    BinOp::Gt
                };
                let mut best: Option<&Value<'a>> = None;
                for item in values_of(&input.items) {
                    best = match best {
                        None => Some(item),
                        Some(current) => match compare(item, current, wanted) {
                            Some(true) => Some(item),
                            Some(false) => Some(current),
                            None => {
                                return Err(Error::eval(format!(
                                    "{name}() found values that do not compare"
                                )))
                            }
                        },
                    };
                }
                Ok(best.cloned().map(one).unwrap_or(Outcome {
                    items: vec![],
                    ordered: true,
                }))
            }
            Func::Type => {
                let item = singleton(&input.items)?
                    .ok_or_else(|| Error::eval("type() expected one item"))?;
                let (namespace, name) = item.type_name();
                Ok(one(Value::TypeInfo {
                    namespace: namespace.into(),
                    name: name.into(),
                }))
            }
            Func::Children => Ok(Outcome {
                items: self.children_of(&input.items),
                ordered: false,
            }),
            Func::Descendants => Ok(Outcome {
                items: self.descendants_of(&input.items)?,
                ordered: false,
            }),
            Func::Today => {
                let mut now = self.host.now();
                now.hour = None;
                now.minute = None;
                now.second = None;
                now.millis = None;
                now.offset = None;
                Ok(one(Value::Date(now)))
            }
            Func::Now => Ok(one(Value::DateTime(self.host.now()))),
            Func::TimeOfDay => {
                let now = self.host.now();
                Ok(one(Value::Time(Temporal {
                    year: None,
                    month: None,
                    day: None,
                    ..now
                })))
            }
            Func::ToString
            | Func::ToInteger
            | Func::ToDecimal
            | Func::ToBoolean
            | Func::ToDate
            | Func::ToDateTime
            | Func::ToTime
            | Func::ToQuantity
            | Func::ConvertsToString
            | Func::ConvertsToInteger
            | Func::ConvertsToDecimal
            | Func::ConvertsToBoolean
            | Func::ConvertsToDate
            | Func::ConvertsToDateTime
            | Func::ConvertsToTime
            | Func::ConvertsToQuantity => self.convert(name, input),
            Func::Union => {
                let right = args.first().cloned().unwrap_or_default();
                let all = input.items.len() + right.len();
                self.spend_pairs(all, all)?;
                Ok(Outcome {
                    items: union(&input.items, &right),
                    ordered: true,
                })
            }
            Func::ConformsTo => {
                let url = arg_string(args.first().unwrap_or(&vec![])).unwrap_or_default();
                let json = input
                    .items
                    .first()
                    .and_then(Value::node_json)
                    .unwrap_or(self.resource);
                if let Some(answer) = self.host.conforms_to(json, &url)? {
                    return Ok(one(Value::system_bool(answer)));
                }
                if !url.contains("StructureDefinition") {
                    return Ok(Outcome {
                        items: vec![],
                        ordered: true,
                    });
                }
                let expected = url.rsplit('/').next().unwrap_or("");
                let actual = json.get("resourceType").and_then(|value| value.as_str());
                Ok(one(Value::system_bool(actual.unwrap_or("") == expected)))
            }
            Func::Length
            | Func::Upper
            | Func::Lower
            | Func::ToChars
            | Func::IndexOf
            | Func::Substring
            | Func::StartsWith
            | Func::EndsWith
            | Func::Contains
            | Func::Replace
            | Func::Matches
            | Func::MatchesFull
            | Func::ReplaceMatches => self.strings(func, name, input, args),
            Func::Abs
            | Func::Ceiling
            | Func::Floor
            | Func::Truncate
            | Func::Round
            | Func::Sqrt
            | Func::Exp
            | Func::Ln
            | Func::Log
            | Func::Power => self.math(func, input, args),
            Func::LowBoundary | Func::HighBoundary | Func::Precision | Func::Comparable => {
                self.boundaries(func, input, args)
            }
            _ => Err(Error::eval(format!("unsupported function {name}"))),
        }
    }

    fn require_ordered(&self, input: &Outcome<'a>) -> Result<(), Error> {
        if self.host.strict() && !input.ordered {
            Err(Error::eval("function requires an ordered collection"))
        } else {
            Ok(())
        }
    }

    fn exact_type(&self, item: &Value<'a>, target: &str) -> bool {
        let (want_namespace, target) = split_type(target);
        let (namespace, name) = item.type_name();
        if let Some(want_namespace) = want_namespace {
            if namespace != want_namespace {
                return false;
            }
        }
        name == target
            || (namespace == "System" && system_name(target) == Some(name))
            || self.abstract_resource(item, target)
    }

    /// Whether `item` is a resource and `target` an abstract type it is a kind of. A resource is
    /// typed by its own `resourceType`, so `ofType(Resource)` and `as(Resource)` ask for this, not
    /// for the name.
    fn abstract_resource(&self, item: &Value<'a>, target: &str) -> bool {
        let Value::Node { json, .. } = item else {
            return false;
        };
        let Some(name) = json.get("resourceType").and_then(|value| value.as_str()) else {
            return false;
        };
        is_kind_of(name, simple_name(target))
    }

    fn resolve(&self, input: &Outcome<'a>) -> Result<Outcome<'a>, Error> {
        let mut items = Vec::new();
        for item in &input.items {
            let reference = reference_text(item);
            let Some(reference) = reference else {
                continue;
            };
            if let Some(id) = reference.strip_prefix('#') {
                if let Some(resource) =
                    contained(self.root_resource, id).or_else(|| contained(self.resource, id))
                {
                    items.push(node_from_json(
                        Cow::Borrowed(resource),
                        resource_type(resource),
                        "",
                        Vec::new(),
                    ));
                }
                continue;
            }
            if reference.starts_with('#') {
                continue;
            }
            if let Some(resource) = self.host.resolve(&reference)? {
                let fhir_type = resource_type(&resource);
                items.push(node_from_json(
                    Cow::Owned(resource),
                    fhir_type,
                    "",
                    Vec::new(),
                ));
            }
        }
        Ok(Outcome {
            items,
            ordered: true,
        })
    }

    fn member_of(
        &self,
        input: &Outcome<'a>,
        args: &[Vec<Value<'a>>],
    ) -> Result<Outcome<'a>, Error> {
        let value_set = arg_string(args.first().unwrap_or(&vec![])).unwrap_or_default();
        let Some(item) = singleton(operand(&input.items))? else {
            return Ok(Outcome {
                items: vec![],
                ordered: true,
            });
        };
        // A concept is a member when any of its codings is. One that is settles it; when none is,
        // one that cannot be judged leaves it open.
        let mut member = Some(false);
        for (system, code) in codes_of(item) {
            match self.host.member_of(system.as_deref(), &code, &value_set)? {
                Some(true) => {
                    member = Some(true);
                    break;
                }
                Some(false) => {}
                None => member = None,
            }
        }
        match member {
            Some(value) => Ok(one(Value::system_bool(value))),
            None => Err(Error::unsupported(
                "memberOf() requires a terminology service",
            )),
        }
    }

    /// `sum()` (FHIRPath 3.0 aggregates): the input added up with `+`, as
    /// `aggregate($total + $this, 0)`; the sum of nothing is 0.
    fn sum(&self, input: &Outcome<'a>) -> Result<Outcome<'a>, Error> {
        let mut total: Option<Value<'a>> = None;
        for item in values_of(&input.items) {
            total = Some(match total {
                None => item.clone(),
                Some(total) => self
                    .arithmetic(BinOp::Add, &total, item)?
                    .ok_or_else(|| Error::eval(format!("sum() cannot add {}", item.render())))?,
            });
        }
        Ok(one(total.unwrap_or(Value::Integer(0))))
    }

    /// SDC `weight()` (`ordinal()` before SDC 3.0): the score of each Coding or answer option in
    /// the input. A Coding's own `itemWeight` (or R4 `ordinalValue`) extension gives it; otherwise
    /// the answer option of `%questionnaire` with the same code and system does. Items with no
    /// weight give nothing.
    fn weight(&self, input: &Outcome<'a>) -> Result<Outcome<'a>, Error> {
        let mut forms = None;
        let mut items = Vec::new();
        for item in &input.items {
            let Some(json) = item.node_json() else {
                continue;
            };
            if let Some(weight) = weight_extension(json) {
                items.push(weight);
                continue;
            }
            let Some(code) = json.get("code").and_then(|value| value.as_str()) else {
                continue;
            };
            let system = json.get("system").and_then(|value| value.as_str());
            let forms = match &forms {
                Some(forms) => forms,
                None => forms.insert(
                    self.host
                        .lookup_variable("questionnaire")?
                        .unwrap_or_default(),
                ),
            };
            if let Some(weight) = forms
                .iter()
                .filter_map(Value::node_json)
                .find_map(|form| option_weight(form, system, code))
            {
                items.push(weight);
            }
        }
        Ok(Outcome {
            items,
            ordered: input.ordered,
        })
    }

    fn convert(&self, name: &str, input: &Outcome<'a>) -> Result<Outcome<'a>, Error> {
        let Some(item) = singleton(&input.items)? else {
            return Ok(if name.starts_with("convertsTo") {
                one(Value::system_bool(false))
            } else {
                Outcome {
                    items: vec![],
                    ordered: true,
                }
            });
        };
        let converted = convert_one(
            name.trim_start_matches("convertsTo")
                .trim_start_matches("to"),
            item,
        );
        if name.starts_with("convertsTo") {
            return Ok(one(Value::system_bool(converted.is_some())));
        }
        Ok(converted.map(one).unwrap_or(Outcome {
            items: vec![],
            ordered: true,
        }))
    }

    fn strings(
        &self,
        func: Func,
        name: &str,
        input: &Outcome<'a>,
        args: &[Vec<Value<'a>>],
    ) -> Result<Outcome<'a>, Error> {
        let Some(item) = singleton(&input.items)? else {
            return Ok(Outcome {
                items: vec![],
                ordered: true,
            });
        };
        let Some(text) = as_text(item) else {
            return Ok(Outcome {
                items: vec![],
                ordered: true,
            });
        };
        match func {
            Func::Length => Ok(one(Value::Integer(text.chars().count() as i64))),
            Func::Upper => Ok(one(Value::String(text.to_uppercase()))),
            Func::Lower => Ok(one(Value::String(text.to_lowercase()))),
            Func::ToChars => Ok(Outcome {
                items: text
                    .chars()
                    .map(|ch| Value::String(ch.to_string()))
                    .collect(),
                ordered: true,
            }),
            Func::StartsWith => Ok(one(Value::system_bool(text.starts_with(
                &arg_string(args.first().unwrap_or(&vec![])).unwrap_or_default(),
            )))),
            Func::EndsWith => Ok(one(Value::system_bool(text.ends_with(
                &arg_string(args.first().unwrap_or(&vec![])).unwrap_or_default(),
            )))),
            Func::Contains => Ok(one(Value::system_bool(
                text.contains(&arg_string(args.first().unwrap_or(&vec![])).unwrap_or_default()),
            ))),
            Func::IndexOf => {
                let Some(needle) = arg_string(args.first().unwrap_or(&vec![])) else {
                    return Ok(Outcome {
                        items: vec![],
                        ordered: true,
                    });
                };
                let index = text
                    .find(&needle)
                    .map(|index| text[..index].chars().count() as i64)
                    .unwrap_or(-1);
                Ok(one(Value::Integer(index)))
            }
            Func::Substring => {
                let Some(start) = self.singleton_int(args.first().unwrap_or(&vec![]))? else {
                    return Ok(Outcome {
                        items: vec![],
                        ordered: true,
                    });
                };
                if start < 0 {
                    return Ok(Outcome {
                        items: vec![],
                        ordered: true,
                    });
                }
                let start = start as usize;
                let chars: Vec<char> = text.chars().collect();
                if start > chars.len() {
                    return Ok(Outcome {
                        items: vec![],
                        ordered: true,
                    });
                }
                let end = if let Some(len) = args.get(1) {
                    start + self.singleton_int(len)?.unwrap_or(0).max(0) as usize
                } else {
                    chars.len()
                };
                Ok(one(Value::String(
                    chars[start..end.min(chars.len())].iter().collect(),
                )))
            }
            Func::Replace => {
                let Some(pattern) = arg_string(args.first().unwrap_or(&vec![])) else {
                    return Ok(Outcome {
                        items: vec![],
                        ordered: true,
                    });
                };
                let Some(substitution) = arg_string(args.get(1).unwrap_or(&vec![])) else {
                    return Ok(Outcome {
                        items: vec![],
                        ordered: true,
                    });
                };
                if pattern.is_empty() {
                    let inserts = text.chars().count() + 1;
                    check_string_growth(
                        text.len()
                            .saturating_add(inserts.saturating_mul(substitution.len())),
                        text.len(),
                    )?;
                    let mut replaced = substitution.clone();
                    for ch in text.chars() {
                        replaced.push(ch);
                        replaced.push_str(&substitution);
                    }
                    return Ok(one(Value::String(replaced)));
                }
                if substitution.len() > pattern.len() {
                    let found = text.matches(pattern.as_str()).count();
                    check_string_growth(
                        text.len().saturating_add(
                            found.saturating_mul(substitution.len() - pattern.len()),
                        ),
                        text.len(),
                    )?;
                }
                Ok(one(Value::String(text.replace(&pattern, &substitution))))
            }
            Func::Matches | Func::MatchesFull => {
                let Some(pattern) = arg_string(args.first().unwrap_or(&vec![])) else {
                    return Ok(Outcome {
                        items: vec![],
                        ordered: true,
                    });
                };
                let pattern = if func == Func::MatchesFull {
                    format!("^(?:{pattern})$")
                } else {
                    pattern
                };
                let regex = compiled(&format!("(?s){pattern}"))?;
                Ok(one(Value::system_bool(regex.is_match(&text))))
            }
            Func::ReplaceMatches => {
                let Some(pattern) = arg_string(args.first().unwrap_or(&vec![])) else {
                    return Ok(Outcome {
                        items: vec![],
                        ordered: true,
                    });
                };
                let Some(substitution) = arg_string(args.get(1).unwrap_or(&vec![])) else {
                    return Ok(Outcome {
                        items: vec![],
                        ordered: true,
                    });
                };
                if pattern.is_empty() {
                    return Ok(one(Value::String(text)));
                }
                let regex = compiled(&format!("(?s){pattern}"))?;
                // Built a match at a time so that a substitution repeating groups (`$1$1…`) stops
                // at the limit instead of after it.
                // Each `$` group is part of its match, so one expansion is at most the
                // substitution plus the match once per `$`.
                let groups = substitution.matches('$').count();
                let mut replaced = String::with_capacity(text.len());
                let mut last = 0;
                for captures in regex.captures_iter(&text) {
                    let whole = captures.get(0).expect("group 0 is the match");
                    replaced.push_str(&text[last..whole.start()]);
                    check_string_growth(
                        replaced
                            .len()
                            .saturating_add(substitution.len())
                            .saturating_add(groups.saturating_mul(whole.len())),
                        text.len(),
                    )?;
                    captures.expand(&substitution, &mut replaced);
                    last = whole.end();
                    check_string_growth(replaced.len(), text.len())?;
                }
                replaced.push_str(&text[last..]);
                check_string_growth(replaced.len(), text.len())?;
                Ok(one(Value::String(replaced)))
            }
            _ => Err(Error::eval(name)),
        }
    }

    fn math(
        &self,
        func: Func,
        input: &Outcome<'a>,
        args: &[Vec<Value<'a>>],
    ) -> Result<Outcome<'a>, Error> {
        let Some(item) = singleton(&input.items)? else {
            return Ok(Outcome {
                items: vec![],
                ordered: true,
            });
        };
        if let Value::Quantity { value, scale, unit } = item {
            if func == Func::Abs {
                return Ok(one(Value::Quantity {
                    value: value.abs(),
                    scale: *scale,
                    unit: unit.clone(),
                }));
            }
        }
        let whole = matches!(item, Value::Integer(_));
        let Some((value, scale)) = number_of(item) else {
            return Ok(Outcome {
                items: vec![],
                ordered: true,
            });
        };
        let result = match func {
            Func::Abs => return Ok(one(number_value(value.abs(), scale, whole))),
            Func::Ceiling | Func::Floor | Func::Truncate => {
                let value = match func {
                    Func::Ceiling => value.ceil(),
                    Func::Floor => value.floor(),
                    _ => value.trunc(),
                };
                // One that does not fit an Integer stays the Decimal it is.
                return Ok(one(number_value(value, 0, true)));
            }
            Func::Round => {
                let places = args
                    .first()
                    .and_then(|arg| singleton_int_pure(arg))
                    .unwrap_or(0)
                    .max(0) as u32;
                return Ok(one(Value::Decimal {
                    value: rounded(value, places),
                    scale: places,
                }));
            }
            Func::Sqrt => {
                if value.is_sign_negative() {
                    return Ok(Outcome {
                        items: vec![],
                        ordered: true,
                    });
                }
                Decimal::from_f64_retain(f64_of(value).sqrt()).unwrap_or(Decimal::ZERO)
            }
            Func::Exp => Decimal::from_f64_retain(f64_of(value).exp()).unwrap_or(Decimal::ZERO),
            Func::Ln => Decimal::from_f64_retain(f64_of(value).ln()).unwrap_or(Decimal::ZERO),
            Func::Log => {
                let base = args
                    .first()
                    .and_then(|arg| arg.first())
                    .and_then(number_of)
                    .map(|number| f64_of(number.0))
                    .unwrap_or(10.0);
                Decimal::from_f64_retain(f64_of(value).log(base)).unwrap_or(Decimal::ZERO)
            }
            Func::Power => {
                let exponent = args.first().and_then(|arg| arg.first());
                let exp = exponent
                    .and_then(number_of)
                    .map(|number| f64_of(number.0))
                    .unwrap_or(1.0);
                if value.is_sign_negative() && exp.fract() != 0.0 {
                    return Ok(Outcome {
                        items: vec![],
                        ordered: true,
                    });
                }
                let power = Decimal::from_f64_retain(f64_of(value).powf(exp));
                let power = power.unwrap_or(Decimal::ZERO);
                // An Integer to the power of an Integer is an Integer, where there is one.
                if whole && matches!(exponent, Some(Value::Integer(_))) && power.fract().is_zero() {
                    return Ok(one(number_value(power, 0, true)));
                }
                power
            }
            _ => value,
        };
        Ok(one(Value::Decimal {
            value: result,
            scale: places_of_computed(result).max(1),
        }))
    }

    fn boundaries(
        &self,
        func: Func,
        input: &Outcome<'a>,
        args: &[Vec<Value<'a>>],
    ) -> Result<Outcome<'a>, Error> {
        let Some(item) = singleton(operand(&input.items))? else {
            return Ok(Outcome {
                items: vec![],
                ordered: true,
            });
        };
        // The number of a resource, as the Decimal it is.
        let number;
        let item = match (item, number_of(item)) {
            (Value::Node { .. }, Some((value, scale))) => {
                number = Value::Decimal { value, scale };
                &number
            }
            _ => item,
        };
        if func == Func::Precision {
            return Ok(precision_of(item)
                .map(|value| one(Value::Integer(value)))
                .unwrap_or(Outcome {
                    items: vec![],
                    ordered: true,
                }));
        }
        if func == Func::Comparable {
            let other = args.first().and_then(|arg| arg.first());
            let comparable = match (measured(item), other.and_then(measured)) {
                (Some(left), Some(right)) => left.unit.dim == right.unit.dim,
                _ => false,
            };
            return Ok(one(Value::system_bool(comparable)));
        }
        let precision = args.first().and_then(|arg| singleton_int_pure(arg));
        boundary(item, func == Func::LowBoundary, precision)
    }

    fn variable(&self, name: &str) -> Result<Value<'a>, Error> {
        let value = match name {
            "sct" => "http://snomed.info/sct",
            "loinc" => "http://loinc.org",
            "ucum" => "http://unitsofmeasure.org",
            "context" => return Ok(self.context.clone()),
            "resource" => {
                return Ok(node_from_json(
                    Cow::Borrowed(self.resource),
                    resource_type(self.resource),
                    "",
                    Vec::new(),
                ))
            }
            "rootResource" => {
                return Ok(node_from_json(
                    Cow::Borrowed(self.root_resource),
                    resource_type(self.root_resource),
                    "",
                    Vec::new(),
                ))
            }
            other => {
                if let Some(name) = other.strip_prefix("vs-") {
                    return Ok(Value::String(format!(
                        "http://hl7.org/fhir/ValueSet/{name}"
                    )));
                }
                if let Some(name) = other.strip_prefix("ext-") {
                    return Ok(Value::String(format!(
                        "http://hl7.org/fhir/StructureDefinition/{name}"
                    )));
                }
                return Err(Error::eval(format!("unknown variable %{other}")));
            }
        };
        Ok(Value::String(value.into()))
    }

    fn singleton_int(&self, items: &[Value<'a>]) -> Result<Option<i64>, Error> {
        Ok(singleton_int_pure(items))
    }
}

/// The longest string an expression may build, as FHIR limits a string to 1 MB. Without it a
/// short expression (`replace('', s)` chained, or `&` of a string with itself nested) asks for
/// gigabytes. A result no longer than the input it came from is always allowed.
const MAX_STRING_BYTES: usize = 1024 * 1024;

/// Most patterns `compiled` keeps for each thread.
const MAX_CACHED_PATTERNS: usize = 128;

thread_local! {
    static PATTERNS: std::cell::RefCell<std::collections::HashMap<String, Regex>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

/// The compiled `pattern`, from this thread's cache when it was compiled before.
fn compiled(pattern: &str) -> Result<Regex, Error> {
    if let Some(regex) = PATTERNS.with(|cache| cache.borrow().get(pattern).cloned()) {
        return Ok(regex);
    }
    let regex = Regex::new(pattern).map_err(|err| Error::eval(err.to_string()))?;
    PATTERNS.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.len() >= MAX_CACHED_PATTERNS {
            cache.clear();
        }
        cache.insert(pattern.to_string(), regex.clone());
    });
    Ok(regex)
}

fn check_string_growth(length: usize, longest_input: usize) -> Result<(), Error> {
    if length > MAX_STRING_BYTES && length > longest_input {
        return Err(Error::eval(format!(
            "the expression builds a string longer than {MAX_STRING_BYTES} bytes"
        )));
    }
    Ok(())
}

fn one(value: Value) -> Outcome {
    Outcome {
        items: vec![value],
        ordered: true,
    }
}

fn bool_outcome(value: Option<bool>) -> Outcome<'static> {
    value
        .map(|value| one(Value::system_bool(value)))
        .unwrap_or(Outcome {
            items: vec![],
            ordered: true,
        })
}

fn cast_one<'a>(item: &Value<'a>, target: &str) -> Vec<Value<'a>> {
    let (want_namespace, target) = split_type(target);
    let (namespace, name) = item.type_name();
    if let Some(want_namespace) = want_namespace {
        if namespace != want_namespace {
            return Vec::new();
        }
    }
    if name == target {
        return vec![item.clone()];
    }
    if let Value::Node {
        fhir_type: Some(fhir_type),
        ..
    } = item
    {
        if &**fhir_type == target {
            return vec![item.clone()];
        }
    }
    Vec::new()
}

fn singleton<'v, 'a>(items: &'v [Value<'a>]) -> Result<Option<&'v Value<'a>>, Error> {
    match items {
        [] => Ok(None),
        [item] => Ok(Some(item)),
        _ => Err(Error::eval("expected a singleton")),
    }
}

/// The items an operator or a function takes the value of. A FHIR primitive is converted to its
/// value there (R4 fhirpath.html 2.9.1.2), so one element without a value gives nothing, as an
/// element that is absent does. In a collection of several, each is still an item.
fn operand<'v, 'a>(items: &'v [Value<'a>]) -> &'v [Value<'a>] {
    match items {
        [item] if item.lacks_value() => &[],
        _ => items,
    }
}

/// `join([separator])`: the items as one string, and nothing for no items.
fn join<'a>(input: &Outcome<'a>, args: &[Vec<Value<'a>>]) -> Result<Outcome<'a>, Error> {
    let separator = args.first().and_then(|arg| arg_string(arg));
    let separator = separator.as_deref().unwrap_or("");
    let mut joined: Option<String> = None;
    let mut longest = 0;
    for item in values_of(&input.items) {
        let text = as_text(item)
            .ok_or_else(|| Error::eval(format!("join() cannot join {}", item.type_name().1)))?;
        longest = longest.max(text.len());
        joined = Some(match joined {
            None => text,
            Some(mut joined) => {
                let length = joined.len() + separator.len() + text.len();
                check_string_growth(length, longest)?;
                joined.push_str(separator);
                joined.push_str(&text);
                joined
            }
        });
    }
    Ok(joined.map(Value::String).map_or(
        Outcome {
            items: vec![],
            ordered: true,
        },
        one,
    ))
}

/// The items that have a value, for an aggregate of values.
fn values_of<'v, 'a>(items: &'v [Value<'a>]) -> impl Iterator<Item = &'v Value<'a>> {
    items.iter().filter(|item| !item.lacks_value())
}

fn bool_operand(items: &[Value]) -> Result<Option<bool>, Error> {
    match operand(items) {
        [] => Ok(None),
        [item] => Ok(Some(item.as_singleton_bool().unwrap_or(true))),
        _ => Err(Error::eval("expected a boolean")),
    }
}

fn iif_criterion(items: &[Value]) -> Option<bool> {
    match operand(items) {
        [] => Some(false),
        [item] => item.as_singleton_bool(),
        _ => None,
    }
}

fn not_of(items: &[Value]) -> Option<bool> {
    match operand(items) {
        [item] => Some(!item.as_singleton_bool().unwrap_or(true)),
        _ => None,
    }
}

fn singleton_int_pure(items: &[Value]) -> Option<i64> {
    match items {
        [Value::Integer(value)] => Some(*value),
        [Value::Decimal { value, .. }] => i64::try_from(*value).ok(),
        _ => None,
    }
}

fn singleton_string(items: &[Value]) -> Result<Option<String>, Error> {
    match singleton(items)? {
        None => Ok(None),
        Some(value) => Ok(as_text(value)),
    }
}

fn arg_string(items: &[Value]) -> Option<String> {
    items.first().and_then(as_text)
}

fn type_arg(expr: Option<&Expr>) -> String {
    match expr {
        Some(Expr::TypeName(name) | Expr::Ident(name)) => name.clone(),
        _ => String::new(),
    }
}

fn split_type(name: &str) -> (Option<&str>, &str) {
    match name.rsplit_once('.') {
        Some((namespace, rest)) if namespace == "System" || namespace.ends_with("System") => {
            (Some("System"), rest)
        }
        Some((namespace, rest)) if namespace == "FHIR" || namespace.ends_with("FHIR") => {
            (Some("FHIR"), rest)
        }
        _ => (None, simple_name(name)),
    }
}

fn arg_type(items: &[Value]) -> String {
    match items.first() {
        Some(Value::String(value)) => simple_name(value).to_string(),
        Some(Value::TypeInfo { name, .. }) => name.clone(),
        _ => String::new(),
    }
}

fn concat_text(value: &Value) -> Option<String> {
    match value {
        Value::String(value) => Some(value.clone()),
        Value::Node {
            json, fhir_type, ..
        } => match fhir_type.as_deref() {
            Some(
                "date" | "dateTime" | "instant" | "time" | "boolean" | "integer" | "decimal"
                | "unsignedInt" | "positiveInt",
            ) => None,
            _ => json.as_str().map(str::to_string),
        },
        _ => None,
    }
}

fn as_text(value: &Value) -> Option<String> {
    match value {
        Value::String(value) => Some(value.clone()),
        Value::Node { json, .. } => match json.as_ref() {
            Json::String(text) => Some(text.clone()),
            Json::Number(number) => Some(number_text(number)),
            _ => None,
        },
        Value::Date(value) => Some(
            crate::value::Value::Date(value.clone())
                .render()
                .trim_start_matches('@')
                .to_string(),
        ),
        Value::DateTime(value) => Some(
            crate::value::Value::DateTime(value.clone())
                .render()
                .trim_start_matches('@')
                .to_string(),
        ),
        Value::Time(value) => Some(
            crate::value::Value::Time(value.clone())
                .render()
                .trim_start_matches("@T")
                .to_string(),
        ),
        Value::Integer(value) => Some(value.to_string()),
        Value::Boolean { value, .. } => Some(value.to_string()),
        Value::Decimal { value, scale } => Some(format_decimal(*value, *scale)),
        Value::Quantity { value, scale, unit } => {
            let number = format_decimal(*value, *scale);
            if is_calendar_word(unit) {
                Some(format!("{number} {unit}"))
            } else {
                Some(format!("{number} '{unit}'"))
            }
        }
        _ => None,
    }
}

fn is_calendar_word(unit: &str) -> bool {
    matches!(
        unit,
        "year"
            | "years"
            | "month"
            | "months"
            | "week"
            | "weeks"
            | "day"
            | "days"
            | "hour"
            | "hours"
            | "minute"
            | "minutes"
            | "second"
            | "seconds"
            | "millisecond"
            | "milliseconds"
    )
}

fn cmp_sort_key(left: &[Value], right: &[Value]) -> std::cmp::Ordering {
    match (operand(left).first(), operand(right).first()) {
        (None, None) => std::cmp::Ordering::Equal,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (Some(_), None) => std::cmp::Ordering::Less,
        (Some(left), Some(right)) => compare(left, right, BinOp::Lt)
            .map(|less| {
                if less {
                    std::cmp::Ordering::Less
                } else if compare(left, right, BinOp::Gt) == Some(true) {
                    std::cmp::Ordering::Greater
                } else {
                    std::cmp::Ordering::Equal
                }
            })
            .unwrap_or(std::cmp::Ordering::Equal),
    }
}

fn number_of(value: &Value) -> Option<(Decimal, u32)> {
    crate::value::as_number(value)
}

fn number_value(value: Decimal, scale: u32, integer: bool) -> Value<'static> {
    if integer && scale == 0 {
        if let Ok(value) = i64::try_from(value) {
            return Value::Integer(value);
        }
    }
    Value::Decimal { value, scale }
}

/// The digits after the point of a value that was worked out and not written down, such as
/// `10 / 3`: what it has, up to the 8 that FHIRPath asks of a Decimal.
fn places_of_computed(value: Decimal) -> u32 {
    value.normalize().scale().min(8)
}

/// The scale of a quotient: `least`, that of its operands, or the digits it has where those are
/// more, so that `1 / 8` is `0.125` and not `0.1`. A whole one has none.
fn quotient_scale(value: Decimal, least: u32) -> u32 {
    if value.fract().is_zero() {
        return 0;
    }
    places_of_computed(value).max(least)
}

fn f64_of(value: Decimal) -> f64 {
    value.to_string().parse().unwrap_or(0.0)
}

/// `left | right`, `union()` and `distinct()`: each item once, where "once" is by `=` (FHIRPath
/// 6.5.1), not `~`. Equivalence would merge `1.5` with `2` (it rounds to the less precise) and
/// `'a'` with `'A'`.
fn union<'a>(left: &[Value<'a>], right: &[Value<'a>]) -> Vec<Value<'a>> {
    let mut items = Vec::new();
    for item in left.iter().chain(right) {
        if !items
            .iter()
            .any(|existing| equal_pair(existing, item) == Some(true))
        {
            items.push(item.clone());
        }
    }
    items
}

fn membership(needle: &[Value], haystack: &[Value]) -> bool {
    let Some(needle) = needle.first() else {
        return false;
    };
    if needle_is_collection(needle) {
        return false;
    }
    haystack
        .iter()
        .any(|item| equal_pair(needle, item) == Some(true))
}

fn needle_is_collection(_value: &Value) -> bool {
    false
}

fn compare(left: &Value, right: &Value, op: BinOp) -> Option<bool> {
    let ordering = if let (Some(left_q), Some(right_q)) = (measured(left), measured(right)) {
        if left_q.unit.dim != right_q.unit.dim || left_q.unit.factor.is_zero() {
            None
        } else {
            left_q
                .converted(&right_q)
                .map(|right| left_q.value.cmp(&right))
        }
    } else if let (Some(left), Some(right)) = (number_of(left), number_of(right)) {
        Some(left.0.cmp(&right.0))
    } else if number_of(left).is_some() || number_of(right).is_some() {
        // A number has no order with a text.
        None
    } else if temporal_of(left).is_some() && temporal_of(right).is_some() {
        temporal_values(left, right)
    } else if let (Some(left), Some(right)) = (as_text(left), as_text(right)) {
        Some(left.cmp(&right))
    } else {
        temporal_values(left, right)
    };
    let ordering = ordering?;
    Some(match op {
        BinOp::Lt => ordering.is_lt(),
        BinOp::Gt => ordering.is_gt(),
        BinOp::LtEq => ordering.is_le(),
        BinOp::GtEq => ordering.is_ge(),
        _ => false,
    })
}

fn temporal_values(left: &Value, right: &Value) -> Option<std::cmp::Ordering> {
    let left = temporal_of(left)?;
    let right = temporal_of(right)?;
    temporal_cmp_values(&left.0, &right.0, left.1, right.1)
}

fn temporal_of(value: &Value) -> Option<(Temporal, crate::value::TimeKind)> {
    match value {
        Value::Date(value) => Some((value.clone(), crate::value::TimeKind::Date)),
        Value::DateTime(value) => Some((value.clone(), crate::value::TimeKind::DateTime)),
        Value::Time(value) => Some((value.clone(), crate::value::TimeKind::Time)),
        Value::Node {
            json, fhir_type, ..
        } => parse_temporal_text(json.as_str()?, fhir_type.as_deref()),
        _ => None,
    }
}

fn parse_temporal_text(
    text: &str,
    fhir_type: Option<&str>,
) -> Option<(Temporal, crate::value::TimeKind)> {
    let kind = match fhir_type {
        Some("date") => crate::value::TimeKind::Date,
        Some("time") => crate::value::TimeKind::Time,
        Some("dateTime" | "instant") => crate::value::TimeKind::DateTime,
        _ => {
            if text.contains('T') {
                crate::value::TimeKind::DateTime
            } else if text.len() >= 8 && text.as_bytes().get(4) == Some(&b'-') {
                crate::value::TimeKind::Date
            } else {
                return None;
            }
        }
    };
    let parsed = crate::parse::parse(&format!("@{text}")).ok()?;
    let value = match parsed {
        Expr::Date(value) => value,
        Expr::DateTime(value) => value,
        Expr::Time(value) => value,
        _ => return None,
    };
    Some((value, kind))
}

fn temporal_cmp_values(
    left: &Temporal,
    right: &Temporal,
    left_kind: crate::value::TimeKind,
    right_kind: crate::value::TimeKind,
) -> Option<std::cmp::Ordering> {
    let mixed = matches!(
        (left_kind, right_kind),
        (
            crate::value::TimeKind::Date,
            crate::value::TimeKind::DateTime
        ) | (
            crate::value::TimeKind::DateTime,
            crate::value::TimeKind::Date
        )
    );
    if left_kind != right_kind && !mixed {
        return None;
    }
    if let (Some(left), Some(right)) = (instant_millis(left), instant_millis(right)) {
        return Some(left.cmp(&right));
    }
    let ordering = left
        .year
        .cmp(&right.year)
        .then(cmp_present(left.month, right.month))
        .then(cmp_present(left.day, right.day))
        .then(cmp_present(left.hour, right.hour))
        .then(cmp_present(left.minute, right.minute))
        .then(cmp_present(left.second, right.second))
        .then(cmp_present(left.millis, right.millis));
    if ordering != std::cmp::Ordering::Equal {
        return Some(ordering);
    }
    let left = clear_zero_millis(left);
    let right = clear_zero_millis(right);
    if crate::value::precision_rank(&left, left_kind)
        != crate::value::precision_rank(&right, right_kind)
    {
        return None;
    }
    Some(std::cmp::Ordering::Equal)
}

fn cmp_present<T: Ord>(left: Option<T>, right: Option<T>) -> std::cmp::Ordering {
    match (left, right) {
        (Some(left), Some(right)) => left.cmp(&right),
        _ => std::cmp::Ordering::Equal,
    }
}

fn instant_millis(value: &Temporal) -> Option<i64> {
    let offset = value.offset?;
    let year = value.year?;
    let month = value.month?;
    let day = value.day?;
    let hour = value.hour.unwrap_or(0) as i64;
    let minute = value.minute.unwrap_or(0) as i64;
    let second = value.second.unwrap_or(0) as i64;
    let millis = value.millis.unwrap_or(0) as i64;
    let local = days_from_civil(year, month, day) * 86_400_000
        + hour * 3_600_000
        + minute * 60_000
        + second * 1000
        + millis;
    Some(local - offset as i64 * 60_000)
}

fn clear_zero_millis(value: &Temporal) -> Temporal {
    let mut value = value.clone();
    if value.millis == Some(0) {
        value.millis = None;
    }
    value
}

fn date_math(op: BinOp, left: &Value, right: &Value) -> Result<Option<Value<'static>>, Error> {
    let (temporal, quantity, negate) = match op {
        BinOp::Add => match (temporal_of(left), measured(right)) {
            (Some(temporal), Some(quantity)) => (temporal, quantity, false),
            _ => return Ok(None),
        },
        BinOp::Sub => match (temporal_of(left), measured(right)) {
            (Some(temporal), Some(quantity)) => (temporal, quantity, true),
            _ => return Ok(None),
        },
        _ => return Ok(None),
    };
    if quantity.unit.indefinite {
        return Ok(None);
    }
    let mut amount = quantity.value;
    if negate {
        amount = -amount;
    }
    let whole = amount.trunc();
    if whole != amount && quantity.unit.label != "s" && quantity.unit.label != "ms" {
        // Fractional calendar units truncate toward zero.
    }
    let units = i64::try_from(whole).unwrap_or(0);
    let mut temporal = temporal.0;
    let kind = temporal_kind_of(left);
    if !add_units(&mut temporal, &quantity.unit.label, units) {
        return Ok(None);
    }
    Ok(Some(match kind {
        crate::value::TimeKind::Date => Value::Date(temporal),
        crate::value::TimeKind::Time => Value::Time(temporal),
        crate::value::TimeKind::DateTime => Value::DateTime(temporal),
    }))
}

/// Whether resources of type `name` are a kind of the abstract type `target`: every resource is a
/// `Resource`, and every one but `Bundle`, `Binary` and `Parameters` is a `DomainResource`. Any
/// other `target` is not an abstract type, and has no kinds.
pub fn is_kind_of(name: &str, target: &str) -> bool {
    match target {
        "Resource" => true,
        "DomainResource" => !matches!(name, "Bundle" | "Binary" | "Parameters"),
        _ => false,
    }
}

fn temporal_kind_of(value: &Value) -> crate::value::TimeKind {
    match value {
        Value::Time(_) => crate::value::TimeKind::Time,
        Value::DateTime(_) => crate::value::TimeKind::DateTime,
        Value::Node {
            fhir_type: Some(name),
            ..
        } if &**name == "dateTime" || &**name == "instant" => crate::value::TimeKind::DateTime,
        Value::Node { json, .. } if json.as_str().is_some_and(|text| text.contains('T')) => {
            crate::value::TimeKind::DateTime
        }
        _ => crate::value::TimeKind::Date,
    }
}

fn add_units(temporal: &mut Temporal, unit: &str, amount: i64) -> bool {
    match unit {
        "a" | "mo" => false,
        "year" | "years" => add_years(temporal, amount),
        "month" | "months" => add_months(temporal, amount),
        "wk" | "week" | "weeks" => add_days(temporal, amount * 7),
        "d" | "day" | "days" => add_days(temporal, amount),
        "h" | "hour" | "hours" => add_seconds(temporal, amount * 3600),
        "min" | "minute" | "minutes" => add_seconds(temporal, amount * 60),
        "s" | "second" | "seconds" => add_seconds(temporal, amount),
        "ms" | "millisecond" | "milliseconds" => add_millis(temporal, amount),
        _ => false,
    }
}

fn add_months(temporal: &mut Temporal, months: i64) -> bool {
    let (Some(year), Some(month)) = (temporal.year, temporal.month) else {
        return false;
    };
    let total = year as i64 * 12 + (month as i64 - 1) + months;
    let year = total.div_euclid(12) as i32;
    let month = (total.rem_euclid(12) + 1) as u8;
    temporal.year = Some(year);
    temporal.month = Some(month);
    if let Some(day) = temporal.day {
        temporal.day = Some(day.min(days_in_month(year, month)));
    }
    true
}

fn add_years(temporal: &mut Temporal, years: i64) -> bool {
    let Some(year) = temporal.year else {
        return false;
    };
    let year = year as i64 + years;
    if year < i32::MIN as i64 || year > i32::MAX as i64 {
        return false;
    }
    let year = year as i32;
    temporal.year = Some(year);
    if let (Some(month), Some(day)) = (temporal.month, temporal.day) {
        temporal.day = Some(day.min(days_in_month(year, month)));
    }
    true
}

/// Days in `month` (1 to 12) of `year`.
pub fn days_in_month(year: i32, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) {
                29
            } else {
                28
            }
        }
        _ => 30,
    }
}

fn add_days(temporal: &mut Temporal, days: i64) -> bool {
    let (Some(year), Some(month), Some(day)) = (temporal.year, temporal.month, temporal.day) else {
        return false;
    };
    let (year, month, day) = civil_from_days(days_from_civil(year, month, day) + days);
    temporal.year = Some(year);
    temporal.month = Some(month);
    temporal.day = Some(day);
    true
}

fn add_seconds(temporal: &mut Temporal, seconds: i64) -> bool {
    let Some(hour) = temporal.hour else {
        return false;
    };
    let current = hour as i64 * 3600
        + temporal.minute.unwrap_or(0) as i64 * 60
        + temporal.second.unwrap_or(0) as i64
        + seconds;
    let day_delta = current.div_euclid(86_400);
    let within = current.rem_euclid(86_400);
    if day_delta != 0 && !add_days(temporal, day_delta) && temporal.year.is_some() {
        return false;
    }
    temporal.hour = Some((within / 3600) as u8);
    if temporal.minute.is_some() || within % 3600 != 0 {
        temporal.minute = Some(((within % 3600) / 60) as u8);
    }
    if temporal.second.is_some() || within % 60 != 0 {
        temporal.second = Some((within % 60) as u8);
    }
    true
}

fn add_millis(temporal: &mut Temporal, millis: i64) -> bool {
    let current = temporal.millis.unwrap_or(0) as i64 + millis;
    let extra = current.div_euclid(1000);
    temporal.millis = Some(current.rem_euclid(1000) as u32);
    if temporal.second.is_none() {
        temporal.second = Some(0);
    }
    add_seconds(temporal, extra)
}

fn measured(value: &Value) -> Option<Measured> {
    match value {
        Value::Quantity { value, unit, .. } => ucum::parse(unit).map(|unit| Measured {
            value: *value,
            unit,
        }),
        Value::Node {
            json, fhir_type, ..
        } if matches!(fhir_type.as_deref(), Some("Quantity" | "Age" | "Duration")) => {
            let (value, _) = magnitude_in(json)?;
            let unit = json
                .get("code")
                .and_then(|item| item.as_str())
                .unwrap_or("1");
            ucum::parse(unit).map(|unit| Measured { value, unit })
        }
        _ => None,
    }
}

fn quantity_scale(value: &Value) -> u32 {
    match value {
        Value::Quantity { scale, .. } => *scale,
        Value::Node { json, .. } => magnitude_in(json).map_or(0, |(_, scale)| scale),
        _ => 0,
    }
}

fn quantity_math(
    op: BinOp,
    left: &Measured,
    right: &Measured,
    left_scale: u32,
    right_scale: u32,
) -> Option<Value<'static>> {
    match op {
        BinOp::Mul => {
            let mut dim = left.unit.dim.clone();
            for (name, exp) in &right.unit.dim {
                *dim.entry(name.clone()).or_insert(0) += *exp;
            }
            dim.retain(|_, exp| *exp != 0);
            let value = left
                .value
                .checked_mul(left.unit.factor)?
                .checked_mul(right.value)?
                .checked_mul(right.unit.factor)?;
            Some(Value::Quantity {
                value,
                scale: value.scale(),
                unit: ucum::format_dim(&dim),
            })
        }
        BinOp::Div => {
            if right.value.is_zero() {
                return None;
            }
            let mut dim = left.unit.dim.clone();
            for (name, exp) in &right.unit.dim {
                *dim.entry(name.clone()).or_insert(0) -= *exp;
            }
            dim.retain(|_, exp| *exp != 0);
            let value = left
                .value
                .checked_mul(left.unit.factor)?
                .checked_div(right.value.checked_mul(right.unit.factor)?)?;
            Some(Value::Quantity {
                value,
                scale: quotient_scale(value, 0),
                unit: ucum::format_dim(&dim),
            })
        }
        BinOp::Add | BinOp::Sub if left.unit.dim == right.unit.dim => {
            let right_value = left.converted(right)?;
            let value = if matches!(op, BinOp::Add) {
                left.value.checked_add(right_value)?
            } else {
                left.value.checked_sub(right_value)?
            };
            Some(Value::Quantity {
                value,
                scale: left_scale.max(right_scale),
                unit: left.unit.label.clone(),
            })
        }
        _ => None,
    }
}

fn convert_one<'a>(kind: &str, value: &Value<'a>) -> Option<Value<'a>> {
    let text = as_text(value)?;
    match kind {
        "String" | "string" => Some(Value::String(text)),
        "Integer" | "integer" => match value {
            Value::Boolean { value: true, .. } => Some(Value::Integer(1)),
            Value::Boolean { value: false, .. } => Some(Value::Integer(0)),
            _ => text.parse::<i64>().ok().map(Value::Integer),
        },
        "Decimal" | "decimal" => {
            if let Value::Boolean { value, .. } = value {
                return Some(Value::Decimal {
                    value: Decimal::from(if *value { 1 } else { 0 }),
                    scale: 1,
                });
            }
            let scale = text
                .split_once('.')
                .map(|(_, fraction)| fraction.len() as u32)
                .unwrap_or(0);
            Decimal::from_str_exact(&text)
                .ok()
                .map(|value| Value::Decimal { value, scale })
        }
        "Boolean" | "boolean" => match value {
            Value::Integer(1) => Some(Value::system_bool(true)),
            Value::Integer(0) => Some(Value::system_bool(false)),
            Value::Decimal { value, .. } if *value == Decimal::ONE || *value == Decimal::ZERO => {
                Some(Value::system_bool(*value == Decimal::ONE))
            }
            _ => match text.to_ascii_lowercase().as_str() {
                "true" | "t" | "yes" | "y" | "1" | "1.0" => Some(Value::system_bool(true)),
                "false" | "f" | "no" | "n" | "0" | "0.0" => Some(Value::system_bool(false)),
                _ => None,
            },
        },
        "Date" | "date" => {
            parse_temporal_text(&text, Some("date")).map(|(value, _)| Value::Date(value))
        }
        "DateTime" | "dateTime" => {
            parse_temporal_text(&text, Some("dateTime")).map(|(value, _)| Value::DateTime(value))
        }
        "Time" | "time" => {
            let literal = if text.starts_with("@T") {
                text
            } else if text.starts_with('T') {
                format!("@{text}")
            } else {
                format!("@T{text}")
            };
            parse_temporal_text(literal.trim_start_matches('@'), Some("time"))
                .map(|(value, _)| Value::Time(value))
        }
        "Quantity" | "quantity" => {
            match value {
                Value::Integer(number) => {
                    return Some(Value::Quantity {
                        value: Decimal::from(*number),
                        scale: 0,
                        unit: "1".into(),
                    });
                }
                Value::Decimal { value, scale } => {
                    return Some(Value::Quantity {
                        value: *value,
                        scale: *scale,
                        unit: "1".into(),
                    });
                }
                Value::Boolean { value, .. } => {
                    return Some(Value::Quantity {
                        value: Decimal::from(if *value { 1 } else { 0 }),
                        scale: 0,
                        unit: "1".into(),
                    });
                }
                Value::Quantity { .. } => return Some(value.clone()),
                _ => {}
            }
            if let Ok(number) = Decimal::from_str_exact(text.trim()) {
                let scale = text
                    .trim()
                    .split_once('.')
                    .map(|(_, fraction)| fraction.len() as u32)
                    .unwrap_or(0);
                return Some(Value::Quantity {
                    value: number,
                    scale,
                    unit: "1".into(),
                });
            }
            let (number, unit) = text.split_once(' ')?;
            if !unit.contains('\'') && !is_calendar_word(unit.trim_matches('\'')) {
                return None;
            }
            let scale = number
                .split_once('.')
                .map(|(_, fraction)| fraction.len() as u32)
                .unwrap_or(0);
            Some(Value::Quantity {
                value: Decimal::from_str_exact(number).ok()?,
                scale,
                unit: unit.trim_matches('\'').to_string(),
            })
        }
        _ => None,
    }
}

fn system_name(target: &str) -> Option<&'static str> {
    Some(match target {
        "Boolean" | "boolean" => "Boolean",
        "Integer" | "integer" => "Integer",
        "Decimal" | "decimal" => "Decimal",
        "String" | "string" => "String",
        "Date" | "date" => "Date",
        "DateTime" | "dateTime" => "DateTime",
        "Time" | "time" => "Time",
        "Quantity" => "Quantity",
        _ => return None,
    })
}

/// A JSON null, and no element: nothing says there is one.
fn is_nothing(value: &Value) -> bool {
    matches!(value, Value::Node { extensions, .. } if extensions.is_empty()) && value.lacks_value()
}

fn resource_type(json: &Json) -> Option<Arc<str>> {
    json.get("resourceType")
        .and_then(|value| value.as_str())
        .map(Arc::from)
}

/// The values a plain path of members (`Slot.start`, `Appointment.participant.actor`) reads out of
/// a resource, as the JSON the evaluator would have given for each, without evaluating anything.
///
/// Evaluating is for the general case: it copies the whole resource into a node, and every member
/// it reads into another, and a search does that for each row it checks and each sort key it needs.
/// A path that is only members is a walk down the JSON. This gives what `evaluate` gives for it, or
/// `None` where it cannot be sure of that, and the caller evaluates:
///
/// - the expression is not a bare path, or its first name is not the resource's own type (a
///   supertype such as `Resource` is the evaluator's to read);
/// - a member is a choice element (`value[x]`), is not an element the model holds at that point
///   (the evaluator answers an unknown element with nothing or, for a strict host, an error), or is
///   `id` or `resourceType`;
/// - a member the model types as a boolean or a number is written as a string, which the evaluator
///   turns into a boolean or a number.
///
/// An element that is absent is not in doubt: it reads as nothing, as evaluating gives. One with an
/// extension and no value reads as `null`, as it does there.
pub fn member_values<'a>(expr: &Expr, root: &'a Json, model: &Model) -> Option<Vec<&'a Json>> {
    let (root_name, members) = expr.member_path()?;
    if root.get("resourceType")?.as_str()? != root_name {
        return None;
    }
    // Where the values read so far sit in the model: the root, then each step's child path.
    let mut step: Option<std::sync::Arc<crate::model::Step>> = None;
    let mut current = vec![root];
    for name in members {
        if name == "id" || name == "resourceType" {
            return None;
        }
        // The same steps `child` takes, in the same order.
        let path = step.as_ref().map_or(root_name, |step| &*step.child_path);
        let next_step = model.step(path, name);
        if next_step.choice.is_some() || !next_step.known {
            return None;
        }
        let coerced = matches!(
            next_step.fhir_type.as_deref(),
            Some("boolean" | "integer" | "unsignedInt" | "positiveInt" | "decimal")
        );
        let mut next = Vec::new();
        for node in current {
            match node.get(name) {
                Some(Json::Array(items)) if !items.iter().any(Json::is_null) => {
                    next.extend(items.iter())
                }
                Some(value) if !value.is_null() && !value.is_array() => next.push(value),
                value => {
                    let siblings =
                        siblings_of(Base::Shared(node), name, next_step.fhir_type.as_deref());
                    next.extend(
                        elements(value.map(Base::Shared), siblings).map(|(value, _)| value.json()),
                    );
                }
            }
        }
        if coerced && next.iter().any(|value| value.is_string()) {
            return None;
        }
        step = Some(next_step);
        current = next;
    }
    Some(current)
}

fn node_from_json<'a>(
    json: Cow<'a, Json>,
    fhir_type: Option<Arc<str>>,
    path: &str,
    extensions: Vec<Cow<'a, Json>>,
) -> Value<'a> {
    let path = if path.is_empty() {
        fhir_type.clone().unwrap_or_else(|| Arc::from(""))
    } else {
        Arc::from(path)
    };
    let fhir_type = fhir_type.or_else(|| resource_type(&json));
    Value::Node {
        json,
        fhir_type,
        path,
        extensions,
    }
}

/// Where the JSON of a node lives: in a resource being evaluated, which every value read from it
/// may point into for `'a`, or in a value of its own (a resource the host resolved), which what is
/// read from it must copy, as it lives only as long as the value that holds it (`'p`).
#[derive(Clone, Copy)]
enum Base<'a, 'p> {
    Shared(&'a Json),
    Local(&'p Json),
}

impl<'a: 'p, 'p> Base<'a, 'p> {
    fn of(json: &'p Cow<'a, Json>) -> Self {
        match json {
            Cow::Borrowed(json) => Self::Shared(json),
            Cow::Owned(json) => Self::Local(json),
        }
    }

    fn json(self) -> &'p Json {
        match self {
            Self::Shared(json) => json,
            Self::Local(json) => json,
        }
    }

    fn get(self, key: &str) -> Option<Self> {
        match self {
            Self::Shared(json) => json.get(key).map(Self::Shared),
            Self::Local(json) => json.get(key).map(Self::Local),
        }
    }

    /// The node as a value's JSON: a pointer into the resource, or a copy of a local node.
    fn cow(self) -> Cow<'a, Json> {
        match self {
            Self::Shared(json) => Cow::Borrowed(json),
            Self::Local(json) => Cow::Owned(json.clone()),
        }
    }

    /// How many items an array has; anything else is one.
    fn len(self) -> usize {
        self.json().as_array().map_or(1, Vec::len)
    }

    /// The item of an array at `index`; anything else is its own first.
    fn at(self, index: usize) -> Option<Self> {
        match self {
            Self::Shared(Json::Array(items)) => items.get(index).map(Self::Shared),
            Self::Local(Json::Array(items)) => items.get(index).map(Self::Local),
            single => (index == 0).then_some(single),
        }
    }

    /// The items of an array, or the node itself when it is not one.
    fn items(self) -> impl Iterator<Item = Self> {
        let (shared, local, single) = match self {
            Self::Shared(Json::Array(items)) => (Some(items), None, None),
            Self::Local(Json::Array(items)) => (None, Some(items), None),
            other => (None, None, Some(other)),
        };
        shared
            .into_iter()
            .flatten()
            .map(Self::Shared)
            .chain(local.into_iter().flatten().map(Self::Local))
            .chain(single)
    }

    /// The members of an object, none when it is not one.
    fn entries(self) -> impl Iterator<Item = (&'p str, Self)> {
        let (shared, local) = match self {
            Self::Shared(json) => (json.as_object(), None),
            Self::Local(json) => (None, json.as_object()),
        };
        shared
            .into_iter()
            .flatten()
            .map(|(key, value)| (key.as_str(), Self::Shared(value)))
            .chain(
                local
                    .into_iter()
                    .flatten()
                    .map(|(key, value)| (key.as_str(), Self::Local(value))),
            )
    }
}

/// What an element without a value reads as.
static NO_VALUE: Json = Json::Null;

/// The `_name` member that holds the ids and extensions of the primitive `name`. Looked up for
/// every element an expression asks for, so the key is put together on the stack.
fn extension_siblings<'a: 'p, 'p>(json: Base<'a, 'p>, name: &str) -> Option<Base<'a, 'p>> {
    let mut buffer = [0u8; 64];
    let found = match buffer.get_mut(..name.len() + 1) {
        Some(key) => {
            key[0] = b'_';
            key[1..].copy_from_slice(name.as_bytes());
            // An underscore followed by valid UTF-8 is valid UTF-8.
            json.get(std::str::from_utf8(key).ok()?)
        }
        None => json.get(&format!("_{name}")),
    };
    found.filter(|sibling| sibling.json().is_array() || sibling.json().is_object())
}

/// `extension_siblings`, for an element of the type `fhir_type`: only a primitive has them. Where
/// the type is not known the JSON is believed.
fn siblings_of<'a: 'p, 'p>(
    json: Base<'a, 'p>,
    name: &str,
    fhir_type: Option<&str>,
) -> Option<Base<'a, 'p>> {
    let complex = fhir_type.is_some_and(|name| name.starts_with(|ch: char| ch.is_uppercase()));
    if complex {
        return None;
    }
    extension_siblings(json, name)
}

/// Whether a `_name` object says there is an element, value or not: it has an id or an extension.
fn holds_element(sibling: Base) -> bool {
    let json = sibling.json();
    json.get("id").is_some_and(Json::is_string)
        || json
            .get("extension")
            .and_then(Json::as_array)
            .is_some_and(|items| !items.is_empty())
}

/// The elements a member of a FHIR JSON object holds, each with the `_name` object that goes with
/// it. An array of `_name` pairs with the array of values by position; an object goes with the
/// first value. An element with an id or an extension and no value is written only in `_name`,
/// with a `null` in its place where the values are an array, and is given as a `null`. A `null`
/// with nothing beside it is only a place holder.
fn elements<'a: 'p, 'p>(
    value: Option<Base<'a, 'p>>,
    siblings: Option<Base<'a, 'p>>,
) -> impl Iterator<Item = (Base<'a, 'p>, Option<Base<'a, 'p>>)> {
    let count = value.or(siblings).map_or(0, Base::len);
    (0..count).filter_map(move |index| {
        let sibling = siblings.and_then(|siblings| siblings.at(index));
        match value.and_then(|value| value.at(index)) {
            Some(value) if !value.json().is_null() => Some((value, sibling)),
            _ => sibling
                .filter(|sibling| holds_element(*sibling))
                .map(|sibling| (Base::Shared(&NO_VALUE), Some(sibling))),
        }
    })
}

/// A member as an element is read from it: its name, and its value where it has one. `_name` is
/// read with `name`, and alone where `name` is not there.
fn member_of_entry<'a: 'p, 'p>(
    json: Base<'a, 'p>,
    key: &'p str,
    value: Base<'a, 'p>,
) -> Option<(&'p str, Option<Base<'a, 'p>>)> {
    match key.strip_prefix('_') {
        None => Some((key, Some(value))),
        Some(name) if json.get(name).is_none() => Some((name, None)),
        Some(_) => None,
    }
}

fn materialize_list<'a: 'p, 'p>(
    value: Option<Base<'a, 'p>>,
    siblings: Option<Base<'a, 'p>>,
    fhir_type: Option<&Arc<str>>,
    path: &Arc<str>,
) -> Vec<Value<'a>> {
    elements(value, siblings)
        .map(|(item, sibling)| materialize_one(item, sibling, fhir_type, path))
        .collect()
}

fn materialize_one<'a: 'p, 'p>(
    value: Base<'a, 'p>,
    extension: Option<Base<'a, 'p>>,
    fhir_type: Option<&Arc<str>>,
    path: &Arc<str>,
) -> Value<'a> {
    let extensions = extension
        .and_then(|value| value.get("extension"))
        .filter(|value| value.json().is_array())
        .map(|value| value.items().map(Base::cow).collect())
        .unwrap_or_default();
    // An element that holds a resource (`contained`, `Bundle.entry.resource`) is typed by the
    // abstract `Resource`, which has none of the elements of the resource in it: the resource is of
    // the type it names, and is read as one, so `contained.contained` (dom-2) finds what is there.
    if matches!(
        fhir_type.map(|name| &**name),
        Some("Resource" | "DomainResource")
    ) {
        if let Some(name) = resource_type(value.json()) {
            return Value::Node {
                json: value.cow(),
                path: name.clone(),
                fhir_type: Some(name),
                extensions,
            };
        }
    }
    let json = match fhir_type {
        Some(fhir_type) => coerce_primitive(value, fhir_type),
        None => value.cow(),
    };
    Value::Node {
        json,
        fhir_type: fhir_type.cloned(),
        path: path.clone(),
        extensions,
    }
}

/// A boolean or a number written as a string is read as the boolean or the number.
fn coerce_primitive<'a: 'p, 'p>(value: Base<'a, 'p>, fhir_type: &str) -> Cow<'a, Json> {
    let Some(text) = value.json().as_str() else {
        return value.cow();
    };
    let coerced = match fhir_type {
        "boolean" => Some(Json::Bool(text == "true")),
        "integer" | "unsignedInt" | "positiveInt" => text
            .parse::<i64>()
            .ok()
            .map(|number| Json::Number(number.into())),
        "decimal" => text
            .parse()
            .ok()
            .or_else(|| serde_json::Number::from_f64(text.parse().unwrap_or(0.0)))
            .map(Json::Number),
        _ => None,
    };
    match coerced {
        Some(json) => Cow::Owned(json),
        None => value.cow(),
    }
}

/// The extensions a score is recorded in: `itemWeight` (SDC, R5), `ordinalValue` (R4) and
/// `iso21090-CO-value` (STU3).
const WEIGHT_EXTENSIONS: &[&str] = &[
    "http://hl7.org/fhir/StructureDefinition/itemWeight",
    "http://hl7.org/fhir/StructureDefinition/ordinalValue",
    "http://hl7.org/fhir/StructureDefinition/iso21090-CO-value",
];

fn weight_extension(json: &Json) -> Option<Value<'static>> {
    json.get("extension")?.as_array()?.iter().find_map(|ext| {
        let url = ext.get("url")?.as_str()?;
        if !WEIGHT_EXTENSIONS.contains(&url) {
            return None;
        }
        let (fhir_type, value) = [("decimal", "valueDecimal"), ("integer", "valueInteger")]
            .into_iter()
            .find_map(|(fhir_type, key)| Some((fhir_type, ext.get(key)?)))?;
        value.is_number().then(|| Value::Node {
            json: Cow::Owned(value.clone()),
            fhir_type: Some(Arc::from(fhir_type)),
            path: Arc::from(fhir_type),
            extensions: Vec::new(),
        })
    })
}

/// The weight of the first answer option of `form` (at any depth) whose Coding has `code`, and
/// `system` where both name one.
fn option_weight(form: &Json, system: Option<&str>, code: &str) -> Option<Value<'static>> {
    form.get("item")?.as_array()?.iter().find_map(|item| {
        let found = item
            .get("answerOption")
            .and_then(|value| value.as_array())
            .into_iter()
            .flatten()
            .find_map(|option| {
                let coding = option.get("valueCoding")?;
                if coding.get("code").and_then(|value| value.as_str()) != Some(code) {
                    return None;
                }
                let option_system = coding.get("system").and_then(|value| value.as_str());
                if system.is_some() && option_system.is_some() && system != option_system {
                    return None;
                }
                weight_extension(option).or_else(|| weight_extension(coding))
            });
        found.or_else(|| option_weight(item, system, code))
    })
}

fn choice_values<'a: 'p, 'p>(
    json: Base<'a, 'p>,
    _choice_path: &str,
    path: &str,
    name: &str,
) -> Vec<Value<'a>> {
    let mut items = Vec::new();
    for (key, value) in json.entries() {
        let Some((member, value)) = member_of_entry(json, key, value) else {
            continue;
        };
        let Some(suffix) = member.strip_prefix(name) else {
            continue;
        };
        if suffix.is_empty() || !suffix.chars().next().is_some_and(|ch| ch.is_uppercase()) {
            continue;
        }
        let fhir_type = choice_type_name(suffix);
        let child_path = if fhir_type.chars().next().is_some_and(|ch| ch.is_uppercase()) {
            fhir_type.clone()
        } else if path.is_empty() {
            name.to_string()
        } else {
            format!("{path}.{name}")
        };
        let fhir_type: Arc<str> = fhir_type.into();
        let child_path: Arc<str> = child_path.into();
        items.extend(materialize_list(
            value,
            siblings_of(json, member, Some(&fhir_type)),
            Some(&fhir_type),
            &child_path,
        ));
    }
    items
}

/// The type that a member of a choice element holds, from what follows the element's name:
/// `Quantity` of `valueQuantity`, and `dateTime` of `valueDateTime`.
pub fn choice_type_name(suffix: &str) -> String {
    let mut chars = suffix.chars();
    match chars.next() {
        Some(first) => {
            let rest: String = chars.collect();
            let lowered = format!("{}{rest}", first.to_lowercase());
            if lowered.chars().next().is_some_and(|ch| ch.is_lowercase())
                && suffix_is_primitive(&lowered)
            {
                lowered
            } else {
                suffix.to_string()
            }
        }
        None => suffix.to_string(),
    }
}

/// The complex data types an R4 choice element (`[x]`) may take, besides the primitives.
const CHOICE_TYPES: &[&str] = &[
    "Address",
    "Age",
    "Annotation",
    "Attachment",
    "CodeableConcept",
    "Coding",
    "ContactDetail",
    "ContactPoint",
    "Contributor",
    "Count",
    "DataRequirement",
    "Distance",
    "Dosage",
    "Duration",
    "Expression",
    "HumanName",
    "Identifier",
    "Meta",
    "Money",
    "ParameterDefinition",
    "Period",
    "Quantity",
    "Range",
    "Ratio",
    "Reference",
    "RelatedArtifact",
    "SampledData",
    "Signature",
    "Timing",
    "TriggerDefinition",
    "UsageContext",
];

fn suffix_is_primitive(name: &str) -> bool {
    matches!(
        name,
        "boolean"
            | "integer"
            | "string"
            | "decimal"
            | "uri"
            | "url"
            | "canonical"
            | "base64Binary"
            | "instant"
            | "date"
            | "dateTime"
            | "time"
            | "code"
            | "oid"
            | "id"
            | "markdown"
            | "unsignedInt"
            | "positiveInt"
            | "uuid"
            | "xhtml"
    )
}

fn extension_node<'a>(json: Cow<'a, Json>) -> Value<'a> {
    Value::Node {
        fhir_type: Some("Extension".into()),
        path: "Extension".into(),
        extensions: vec![],
        json,
    }
}

/// The extensions of a primitive, which its `_name` object holds.
fn primitive_extensions<'a>(value: &Value<'a>) -> Vec<Value<'a>> {
    let Value::Node { extensions, .. } = value else {
        return vec![];
    };
    extensions.iter().cloned().map(extension_node).collect()
}

fn extensions_of<'a>(value: &Value<'a>, url: &str) -> Vec<Value<'a>> {
    let Value::Node {
        extensions, json, ..
    } = value
    else {
        return vec![];
    };
    let own = Base::of(json)
        .get("extension")
        .filter(|value| value.json().is_array())
        .into_iter()
        .flat_map(Base::items)
        .map(Base::cow);
    extensions
        .iter()
        .cloned()
        .chain(own)
        .filter(|item| item.get("url").and_then(|value| value.as_str()) == Some(url))
        .map(extension_node)
        .collect()
}

impl<'c, 'a> Ctx<'c, 'a> {
    fn children_of(&self, items: &[Value<'a>]) -> Vec<Value<'a>> {
        let mut children = Vec::new();
        for item in items {
            let Value::Node { json, path, .. } = item else {
                continue;
            };
            let json = Base::of(json);
            if !json.json().is_object() {
                children.extend(primitive_extensions(item));
                continue;
            }
            for (key, value) in json.entries() {
                let Some((name, value)) = member_of_entry(json, key, value) else {
                    continue;
                };
                if name == "resourceType" {
                    continue;
                }
                let step = self.model.step(path, name);
                children.extend(materialize_list(
                    value,
                    siblings_of(json, name, step.fhir_type.as_deref()),
                    step.fhir_type.as_ref(),
                    &step.child_path,
                ));
            }
        }
        children
    }

    fn descendants_of(&self, items: &[Value<'a>]) -> Result<Vec<Value<'a>>, Error> {
        let mut all = Vec::new();
        let mut pending = self.children_of(items);
        let mut guard = 0;
        while !pending.is_empty() && guard < 64 {
            guard += 1;
            self.spend(pending.len())?;
            let next = self.children_of(&pending);
            all.extend(pending);
            pending = next;
        }
        Ok(all)
    }
}

fn reference_text(value: &Value) -> Option<String> {
    match value {
        Value::String(value) => Some(value.clone()),
        Value::Node { json, .. } => json
            .get("reference")
            .and_then(|item| item.as_str())
            .or_else(|| json.as_str())
            .map(|value| value.to_string()),
        _ => None,
    }
}

fn contained<'a>(root: &'a Json, id: &str) -> Option<&'a Json> {
    root.get("contained")?
        .as_array()?
        .iter()
        .find(|item| item.get("id").and_then(|value| value.as_str()) == Some(id))
}

/// The codes `memberOf()` asks about, each with its system: the codings of a CodeableConcept that
/// have a code (its `text` is none), or the one code of anything else.
fn codes_of(value: &Value) -> Vec<(Option<String>, String)> {
    let Value::Node {
        json, fhir_type, ..
    } = value
    else {
        return vec![(None, as_text(value).unwrap_or_default())];
    };
    let codings = json.get("coding").and_then(|codings| codings.as_array());
    if codings.is_some() || fhir_type.as_deref() == Some("CodeableConcept") {
        return codings.into_iter().flatten().filter_map(coded).collect();
    }
    let text = || (None, json.as_str().unwrap_or("").to_string());
    vec![coded(json).unwrap_or_else(text)]
}

/// The code of a Coding (or a Quantity) and its system, as `system|version` when it says which
/// version the code is from.
fn coded(json: &Json) -> Option<(Option<String>, String)> {
    let text = |name: &str| json.get(name).and_then(|item| item.as_str());
    let code = text("code")?.to_string();
    let version = text("version").filter(|version| !version.is_empty());
    let system = text("system").map(|system| match version {
        Some(version) if !system.contains('|') => format!("{system}|{version}"),
        _ => system.to_string(),
    });
    Some((system, code))
}

fn precision_of(value: &Value) -> Option<i64> {
    if matches!(value, Value::Node { .. }) {
        return precision_of(&temporal_value(value)?);
    }
    match value {
        Value::Decimal { scale, .. } => Some(*scale as i64),
        Value::Integer(_) => Some(0),
        Value::Date(value) => Some(value.precision_digits(crate::value::TimeKind::Date) as i64),
        Value::DateTime(value) => {
            Some(value.precision_digits(crate::value::TimeKind::DateTime) as i64)
        }
        Value::Time(value) => Some(value.precision_digits(crate::value::TimeKind::Time) as i64),
        _ => None,
    }
}

fn temporal_value<'a>(value: &Value<'a>) -> Option<Value<'a>> {
    match value {
        Value::Date(_) | Value::DateTime(_) | Value::Time(_) => Some(value.clone()),
        Value::Node {
            json, fhir_type, ..
        } => {
            let (temporal, kind) = parse_temporal_text(json.as_str()?, fhir_type.as_deref())?;
            Some(match kind {
                crate::value::TimeKind::Date => Value::Date(temporal),
                crate::value::TimeKind::DateTime => Value::DateTime(temporal),
                crate::value::TimeKind::Time => Value::Time(temporal),
            })
        }
        _ => None,
    }
}

fn boundary<'a>(
    value: &Value<'a>,
    low: bool,
    precision: Option<i64>,
) -> Result<Outcome<'a>, Error> {
    let owned;
    let value = if let Some(temporal) = temporal_value(value) {
        owned = temporal;
        &owned
    } else {
        value
    };
    let precision = precision.unwrap_or(match value {
        Value::Date(_) | Value::DateTime(_) => 17,
        Value::Time(_) => 9,
        _ => 8,
    });
    let empty = Outcome {
        items: vec![],
        ordered: true,
    };
    match value {
        Value::Integer(number) => {
            if !(0..=31).contains(&precision) {
                return Ok(empty);
            }
            Ok(one(decimal_from_boundary(&boundary_decimal(
                &number.to_string(),
                precision,
                low,
            ))))
        }
        Value::Decimal { value, scale } => {
            if !(0..=31).contains(&precision) {
                return Ok(empty);
            }
            Ok(one(decimal_from_boundary(&boundary_decimal(
                &format_decimal(*value, *scale),
                precision,
                low,
            ))))
        }
        Value::Quantity { value, scale, unit } => {
            if !(0..=31).contains(&precision) {
                return Ok(empty);
            }
            match decimal_from_boundary(&boundary_decimal(
                &format_decimal(*value, *scale),
                precision,
                low,
            )) {
                Value::Decimal { value, scale } => Ok(one(Value::Quantity {
                    value,
                    scale,
                    unit: unit.clone(),
                })),
                other => Ok(one(other)),
            }
        }
        Value::Date(temporal) | Value::DateTime(temporal) | Value::Time(temporal) => Ok(
            temporal_boundary(temporal, temporal_kind_of(value), low, precision as u32)
                .unwrap_or(empty),
        ),
        _ => Ok(empty),
    }
}

fn decimal_from_boundary(text: &str) -> Value<'static> {
    let scale = text
        .split_once('.')
        .map(|(_, fraction)| fraction.len() as u32)
        .unwrap_or(0);
    let numeric: String = text.chars().filter(|ch| *ch != '-').collect();
    let zero = numeric.chars().all(|ch| ch == '0' || ch == '.');
    if text.starts_with('-') && zero {
        return Value::String(text.to_string());
    }
    let value = Decimal::from_str_exact(text).unwrap_or(Decimal::ZERO);
    Value::Decimal { value, scale }
}

fn boundary_decimal(value: &str, precision: i64, low: bool) -> String {
    if low {
        low_boundary_decimal(value, precision)
    } else {
        high_boundary_decimal(value, precision)
    }
}

fn low_boundary_decimal(value: &str, precision: i64) -> String {
    let (number, exponent) = split_exponent(value);
    if decimal_is_zero(number) {
        return apply_precision("-0.5000000000000000000000000", precision, true);
    }
    if let Some(rest) = number.strip_prefix('-') {
        return format!(
            "-{}{}",
            high_boundary_decimal(rest, precision),
            exponent.unwrap_or("")
        );
    }
    let expanded = if number.contains('.') {
        format!("{}50000000000000000000000000000", minus_one(number))
    } else {
        format!("{}.50000000000000000000000000000", minus_one(number))
    };
    format!(
        "{}{}",
        apply_precision(&expanded, precision, true),
        exponent.unwrap_or("")
    )
}

fn high_boundary_decimal(value: &str, precision: i64) -> String {
    let (number, exponent) = split_exponent(value);
    if decimal_is_zero(number) {
        return apply_precision("0.50000000000000000000000000000", precision, false);
    }
    if let Some(rest) = number.strip_prefix('-') {
        return format!(
            "-{}{}",
            low_boundary_decimal(rest, precision),
            exponent.unwrap_or("")
        );
    }
    let expanded = if number.contains('.') {
        format!("{number}50000000000000000000000000000")
    } else {
        format!("{number}.50000000000000000000000000000")
    };
    format!(
        "{}{}",
        apply_precision(&expanded, precision, false),
        exponent.unwrap_or("")
    )
}

fn split_exponent(value: &str) -> (&str, Option<&str>) {
    match value.find(['e', 'E']) {
        Some(index) => (&value[..index], Some(&value[index..])),
        None => (value, None),
    }
}

fn decimal_is_zero(value: &str) -> bool {
    value.chars().all(|ch| matches!(ch, '0' | '.' | '-' | '+'))
}

fn apply_precision(value: &str, precision: i64, down: bool) -> String {
    let mut digits = value.to_string();
    let dot = digits.find('.');
    if let Some(dot) = dot {
        digits.remove(dot);
    }
    let current = decimal_places(value);
    let delta = precision - current as i64;
    let mut body = if delta == 0 {
        digits
    } else if delta > 0 {
        format!("{digits}{}", "0".repeat(delta as usize))
    } else {
        let mut cut = value.len() as i64 + delta;
        if dot.is_some() {
            cut -= 1;
        }
        let cut = cut.max(0) as usize;
        if !down && digits.as_bytes().get(cut).is_some_and(|ch| *ch >= b'5') && cut > 0 {
            let previous = digits.as_bytes()[cut - 1] + 1;
            format!("{}{}", &digits[..cut - 1], previous as char)
        } else {
            digits[..cut.min(digits.len())].to_string()
        }
    };
    if body.ends_with('.') {
        body.pop();
    }
    match dot {
        Some(dot) if dot < body.len() => format!("{}.{}", &body[..dot], &body[dot..]),
        _ => body,
    }
}

fn decimal_places(value: &str) -> usize {
    let value = value.split(['e', 'E']).next().unwrap_or(value);
    value
        .split_once('.')
        .map(|(_, fraction)| fraction.len())
        .unwrap_or(0)
}

fn minus_one(value: &str) -> String {
    let mut chars: Vec<char> = value.chars().collect();
    for ch in chars.iter_mut().rev() {
        if *ch == '0' {
            *ch = '9';
        } else if *ch != '.' {
            *ch = char::from_u32(*ch as u32 - 1).unwrap_or(*ch);
            break;
        }
    }
    chars.into_iter().collect()
}

fn temporal_boundary(
    temporal: &Temporal,
    kind: crate::value::TimeKind,
    low: bool,
    precision: u32,
) -> Option<Outcome<'static>> {
    let allowed: &[u32] = match kind {
        crate::value::TimeKind::Time => &[2, 4, 6, 9],
        crate::value::TimeKind::Date | crate::value::TimeKind::DateTime => {
            &[4, 6, 8, 10, 12, 14, 17]
        }
    };
    if !allowed.contains(&precision) {
        return None;
    }
    let mut temporal = temporal.clone();
    if kind == crate::value::TimeKind::Time {
        fill_time(&mut temporal, low, precision);
        return Some(one(Value::Time(temporal)));
    }
    fill_date(&mut temporal, low, precision);
    let value = if temporal.hour.is_some() {
        Value::DateTime(temporal)
    } else {
        Value::Date(temporal)
    };
    Some(one(value))
}

fn fill_time(temporal: &mut Temporal, low: bool, precision: u32) {
    if precision < 4 {
        temporal.minute = None;
        temporal.second = None;
        temporal.millis = None;
        return;
    }
    if temporal.minute.is_none() {
        temporal.minute = Some(if low { 0 } else { 59 });
    }
    if precision < 6 {
        temporal.second = None;
        temporal.millis = None;
        return;
    }
    if temporal.second.is_none() {
        temporal.second = Some(if low { 0 } else { 59 });
    }
    if precision < 9 {
        temporal.millis = None;
        return;
    }
    if temporal.millis.is_none() {
        temporal.millis = Some(if low { 0 } else { 999 });
    }
}

fn fill_date(temporal: &mut Temporal, low: bool, precision: u32) {
    if precision < 6 {
        temporal.month = None;
    } else if temporal.month.is_none() {
        temporal.month = Some(if low { 1 } else { 12 });
    }
    if precision < 8 {
        temporal.day = None;
    } else if temporal.day.is_none() {
        let year = temporal.year.unwrap_or(1970);
        let month = temporal.month.unwrap_or(1);
        temporal.day = Some(if low { 1 } else { days_in_month(year, month) });
    }
    if precision < 10 {
        temporal.hour = None;
        temporal.minute = None;
        temporal.second = None;
        temporal.millis = None;
        temporal.offset = None;
        return;
    }
    if temporal.hour.is_none() {
        temporal.hour = Some(if low { 0 } else { 23 });
    }
    if precision < 12 {
        temporal.minute = None;
        temporal.second = None;
        temporal.millis = None;
        return;
    }
    if temporal.minute.is_none() {
        temporal.minute = Some(if !low && precision < 17 { 59 } else { 0 });
    }
    if precision < 14 {
        temporal.second = None;
        temporal.millis = None;
        return;
    }
    if temporal.second.is_none() {
        temporal.second = Some(if low { 0 } else { 59 });
    }
    if precision < 17 {
        temporal.millis = None;
        return;
    }
    if temporal.millis.is_none() {
        temporal.millis = Some(if low { 0 } else { 999 });
    }
    if temporal.offset.is_none() {
        temporal.offset = Some(if low { 14 * 60 } else { -12 * 60 });
    }
}

#[allow(dead_code)]
fn _map() -> BTreeMap<String, Json> {
    Map::new().into_iter().collect()
}
