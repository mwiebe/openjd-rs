// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Host requirements at job creation (Template Schemas §3.3).
//!
//! [`resolve_host_requirements`] resolves one `hostRequirements` object and
//! re-checks, on the resolved values, the §3.3.1 / §3.3.2 constraints that
//! template validation could not apply to format strings. It serves a
//! Step's own requirements and, with `ENV_PARAMS`, an Environment's (§4
//! item 5), which differ only in where their errors are reported
//! ([`Site`]).
//!
//! [`combine_step_host_requirements`] is the last stage of §7.4.1 Job
//! creation with `ENV_PARAMS`: it resolves each Environment's requirements
//! once for each Step whose Sessions enter it, with that Step's effective
//! values, and combines them with the Step's own into the Step's combined
//! host requirements (§3.3.3), which replace `job::Step::host_requirements`.

use openjd_expr::path_mapping::PathFormat;
use openjd_expr::symbol_table::SymbolTable;
use openjd_expr::ExprValue;

use crate::error::{
    path_field, path_index, path_to_string, ModelError, PathElement, ValidationErrors,
};
use crate::job;
use crate::template;
use crate::template::validate_v2023_09::helpers::{
    check_capability_name, is_single_valued_attribute as is_single_valued, name_list,
    single_value_element_count, single_valued_host_count, ByValues, CapabilityKind,
};
use crate::types::ValidationContext;

use super::ranges;

/// Where one `hostRequirements` object being resolved is, which decides
/// how its errors are reported.
pub(super) struct Site {
    /// The path of the `hostRequirements` object.
    path: Vec<PathElement>,
    /// What the requirements belong to, for messages that name it:
    /// `Step 'A'` or `Environment 'E'`.
    owner: String,
    /// `None` for a Step's own requirements, whose errors keep their base
    /// forms ([`Site::err`]). `Some` for an Environment's, resolved for some
    /// Steps: the note naming them, appended to each error.
    resolved_for: Option<String>,
}

impl Site {
    /// The own `hostRequirements` of Step `step_name`, at `step_index`.
    pub(super) fn step(step_index: usize, step_name: &str) -> Self {
        Self {
            path: vec![
                PathElement::Field("steps".to_string()),
                PathElement::Index(step_index),
                PathElement::Field("hostRequirements".to_string()),
            ],
            owner: format!("Step '{step_name}'"),
            resolved_for: None,
        }
    }

    /// The own `hostRequirements` of the object at `owner_path` (a Step,
    /// `steps[i]`, or a Service under RFC 0009, `services[k]`, relative to
    /// its document), named `owner` in messages (`Step 'A'`, `Service
    /// 'C'`), with the error forms of [`step`](Self::step).
    pub(super) fn owner(owner_path: &[PathElement], owner: &str) -> Self {
        Self {
            path: path_field(owner_path, "hostRequirements"),
            owner: owner.to_string(),
            resolved_for: None,
        }
    }

    /// The `hostRequirements` of Environment `env_name` at `path`
    /// (starting with its document), resolved for the entities named in
    /// `resolved_for`.
    fn environment(path: Vec<PathElement>, env_name: &str, resolved_for: String) -> Self {
        Self {
            path,
            owner: format!("Environment '{env_name}'"),
            resolved_for: Some(resolved_for),
        }
    }

    /// The path of `field[index]` in the object.
    fn item(&self, field: &str, index: usize) -> Vec<PathElement> {
        path_index(&path_field(&self.path, field), index)
    }

    /// `errors` as the result of one check.
    fn finish(&self, mut errors: ValidationErrors) -> Result<(), ModelError> {
        let Some(note) = &self.resolved_for else {
            return errors.into_result("JobTemplate");
        };
        for e in &mut errors.errors {
            e.message = with_note(&e.message, note);
        }
        errors.into_result("Submission")
    }

    /// The error for `failure` at `path`. A Step's own keeps its base form:
    /// a violation is a `DecodeValidation` error naming the path, and a
    /// resolution failure is returned as it is, with the path added to the
    /// message of an `anyOf` or `allOf` failure, which does not name its
    /// field. An Environment's is an error of the submission at `path`.
    fn err(&self, path: &[PathElement], failure: Failure) -> ModelError {
        if self.resolved_for.is_none() {
            return match failure {
                Failure::Violation(message) => {
                    ModelError::DecodeValidation(format!("{}: {message}", path_to_string(path)))
                }
                Failure::ValuesResolution(mut e) => {
                    if let ModelError::FormatStringError { message, .. } = &mut e {
                        *message = format!("{}: {message}", path_to_string(path));
                    }
                    e
                }
                Failure::Resolution(e) => e,
            };
        }
        let message = match failure {
            Failure::Violation(message) => format!("{message}."),
            Failure::Resolution(e) | Failure::ValuesResolution(e) => e.to_string(),
        };
        let mut errors = ValidationErrors::default();
        errors.add(path, message);
        self.finish(errors)
            .expect_err("one error was added, so the result is an error")
    }
}

/// What failed at a path, for [`Site::err`].
enum Failure {
    /// A rule violated after resolution, as a sentence without its period.
    Violation(String),
    /// A resolution failure whose message names the field.
    Resolution(ModelError),
    /// A resolution failure of an attribute's `anyOf` or `allOf`.
    ValuesResolution(ModelError),
}

/// `message` with the sentence `note` (such as "Resolved for Step 'A'.")
/// appended to its first line, so that an expression error's source and
/// caret lines stay last.
pub(super) fn with_note(message: &str, note: &str) -> String {
    let (first, rest) = match message.split_once('\n') {
        Some((first, rest)) => (first, Some(rest)),
        None => (message, None),
    };
    let sep = if first.ends_with('.') { " " } else { ". " };
    match rest {
        Some(rest) => format!("{first}{sep}{note}\n{rest}"),
        None => format!("{first}{sep}{note}"),
    }
}

/// One requirement that resolved to nothing and was discarded
/// (`ENV_PARAMS`, §3.3): its kind and resolved name.
pub(super) type Discarded = (CapabilityKind, String);

/// The requirements of an Environment discarded for a Step.
type Discards = Vec<crate::job::DiscardedHostRequirement>;

/// One `hostRequirements` object, resolved.
pub(super) struct Resolved {
    /// The requirements left. `None` when the document lists `ENV_PARAMS`
    /// and none are left, which means no requirements (§3.3 item 4).
    pub(super) requirements: Option<job::HostRequirements>,
    /// The requirements discarded, in written order, amounts first.
    pub(super) discarded: Vec<Discarded>,
}

/// Template Schemas §3.3.2: an attribute's `anyOf` or `allOf` holds at
/// most 50 values.
const MAX_ATTRIBUTE_VALUES: usize = 50;

/// Resolve one `hostRequirements` object with `symtab` and check the
/// resolved values (§3.3, §3.3.1, §3.3.2), reporting at `site`.
///
/// `env_params` says the document lists `ENV_PARAMS`. Then an amount whose
/// `min` and `max` both resolve to `null`, and an attribute whose `anyOf`
/// and `allOf` written as one expression both resolve to `null`, are
/// discarded rather than errors, the uniqueness of names applies to the
/// requirements left, and empty lists become `None` (§3.3). Without it
/// the result keeps the base form: an amount with no bound left is an
/// error, and nothing is discarded.
pub(super) fn resolve_host_requirements(
    hr: &template::HostRequirements,
    symtab: &SymbolTable,
    ctx: &ValidationContext,
    site: &Site,
    budgets: super::EvalBudgets,
    env_params: bool,
) -> Result<Resolved, ModelError> {
    let mut discarded = Vec::new();
    let amounts = hr
        .amounts
        .as_ref()
        .map(|amts| {
            let standard = crate::capabilities::standard_amount_capability_names(
                ctx.profile.revision(),
                ctx.profile.extensions(),
            )
            .map_err(|e| site.err(&site.path, Failure::Resolution(e)))?;
            let names = amts
                .iter()
                .enumerate()
                .map(|(amount_index, a)| {
                    resolve_capability_name(
                        &a.name,
                        CapabilityKind::Amount,
                        standard,
                        symtab,
                        budgets,
                        site,
                        amount_index,
                    )
                })
                .collect::<Result<Vec<_>, ModelError>>()?;
            let mut kept = Vec::with_capacity(amts.len());
            for (amount_index, (a, name)) in amts.iter().zip(names).enumerate() {
                let amount_path = site.item("amounts", amount_index);
                let bound = |field: &str, fs: &Option<openjd_expr::FormatString>| {
                    fs.as_ref()
                        .map(|fs| {
                            ranges::resolve_to_f64(
                                fs,
                                symtab,
                                &format!("hostRequirements amount {field}"),
                                budgets,
                            )
                            .map_err(|e| {
                                site.err(&path_field(&amount_path, field), Failure::Resolution(e))
                            })
                        })
                        .transpose()
                        .map(Option::flatten)
                };
                let min = bound("min", &a.min)?;
                let max = bound("max", &a.max)?;
                if env_params && min.is_none() && max.is_none() {
                    discarded.push((CapabilityKind::Amount, name));
                    continue;
                }
                check_resolved_amount_bounds(min, max, site, amount_index)?;
                kept.push((amount_index, job::AmountRequirement { name, min, max }));
            }
            check_resolved_names_unique(
                kept.iter().map(|(i, a)| (*i, a.name.as_str())),
                CapabilityKind::Amount,
                site,
            )?;
            Ok::<_, ModelError>(kept.into_iter().map(|(_, a)| a).collect::<Vec<_>>())
        })
        .transpose()?;

    let attributes = hr
        .attributes
        .as_ref()
        .map(|attrs| {
            let standard = crate::capabilities::standard_attribute_capabilities(
                ctx.profile.revision(),
                ctx.profile.extensions(),
            )
            .map_err(|e| site.err(&site.path, Failure::Resolution(e)))?;
            let standard_names: Vec<&str> = standard.iter().map(|(name, _)| *name).collect();
            let names = attrs
                .iter()
                .enumerate()
                .map(|(attr_index, a)| {
                    resolve_capability_name(
                        &a.name,
                        CapabilityKind::Attribute,
                        &standard_names,
                        symtab,
                        budgets,
                        site,
                        attr_index,
                    )
                })
                .collect::<Result<Vec<_>, ModelError>>()?;
            let mut kept = Vec::with_capacity(attrs.len());
            for (attr_index, (a, name)) in attrs.iter().zip(names).enumerate() {
                let attr_path = site.item("attributes", attr_index);
                let resolve = |field: &str, vals: &Option<template::AttributeValues>| {
                    let field_path = path_field(&attr_path, field);
                    let Some(vals) = vals else { return Ok(None) };
                    match resolve_attribute_values(vals, symtab, budgets)
                        .map_err(|e| site.err(&field_path, Failure::ValuesResolution(e)))?
                    {
                        AttributeValuesResolved::Omitted => Ok(None),
                        AttributeValuesResolved::Values(values) => Ok(Some(values)),
                        AttributeValuesResolved::TooMany => Err(site.err(
                            &field_path,
                            Failure::Violation(
                                attribute_count_violation(
                                    &name,
                                    &site.owner,
                                    field,
                                    ValueCount::AtLeast(MAX_ATTRIBUTE_VALUES + 1),
                                    vals,
                                    env_params,
                                    false,
                                )
                                .expect("more than the maximum violates the maximum"),
                            ),
                        )),
                    }
                };
                let any_of = resolve("anyOf", &a.any_of)?;
                let all_of = resolve("allOf", &a.all_of)?;
                // Only the expression form resolves to `null`, which needs
                // ENV_PARAMS; an attribute left with neither is discarded.
                if any_of.is_none() && all_of.is_none() {
                    discarded.push((CapabilityKind::Attribute, name));
                    continue;
                }
                let is_single_valued = is_single_valued(&name);
                for (field, values, written) in
                    [("anyOf", &any_of, &a.any_of), ("allOf", &all_of, &a.all_of)]
                {
                    if let (Some(values), Some(written)) = (values, written) {
                        let field_path = path_field(&attr_path, field);
                        // Decode checks these counts on the template's
                        // element list, but a whole-field expression
                        // flattens a list inline (Expression Language
                        // §1.3.2), and the expression form is a list of
                        // any length, so the resolved count is unrelated
                        // to the count decode saw. Re-apply the rules on
                        // the resolved list.
                        if let Some(message) = attribute_count_violation(
                            &name,
                            &site.owner,
                            field,
                            ValueCount::Exactly(values.len()),
                            written,
                            env_params,
                            is_single_valued,
                        ) {
                            return Err(site.err(&field_path, Failure::Violation(message)));
                        }
                        let expression =
                            matches!(written, template::AttributeValues::Expression(_));
                        check_resolved_attribute_values(
                            &name, field, values, expression, standard, site, attr_index,
                        )?;
                    }
                }
                kept.push((
                    attr_index,
                    job::AttributeRequirement {
                        name,
                        any_of,
                        all_of,
                    },
                ));
            }
            check_resolved_names_unique(
                kept.iter().map(|(i, a)| (*i, a.name.as_str())),
                CapabilityKind::Attribute,
                site,
            )?;
            Ok::<_, ModelError>(kept.into_iter().map(|(_, a)| a).collect::<Vec<_>>())
        })
        .transpose()?;

    // §3.3 item 4: with ENV_PARAMS, what is left of an empty list, or of an
    // object with no requirements, is no requirements.
    let amounts = amounts.filter(|a| !env_params || !a.is_empty());
    let attributes = attributes.filter(|a| !env_params || !a.is_empty());
    let requirements = (!env_params || amounts.is_some() || attributes.is_some()).then_some(
        job::HostRequirements {
            amounts,
            attributes,
        },
    );
    Ok(Resolved {
        requirements,
        discarded,
    })
}

/// Resolve a `hostRequirements` capability name and check the §3.3.1.1 /
/// §3.3.2.1 constraints on the resolved value.
///
/// `name` is `@fmtstring`, and template validation can only check a name
/// whose value it knows: a literal, or one that is fully static. Job
/// creation resolves every name, so the checks run here on the resolved
/// value, through the same [`check_capability_name`] template validation
/// uses, so a violation reads the same way whichever stage caught it.
fn resolve_capability_name(
    name: &openjd_expr::FormatString,
    kind: CapabilityKind,
    standard: &[&str],
    symtab: &SymbolTable,
    budgets: super::EvalBudgets,
    site: &Site,
    index: usize,
) -> Result<String, ModelError> {
    let path = site.item(kind.field(), index);
    // Required string field: a single whole-field expression resolves with
    // target type `string` (Expression Language §1.3.2).
    let resolved = name
        .resolve_with(
            symtab,
            &budgets
                .fs_options()
                .with_target_type(&openjd_expr::ExprType::STRING),
        )
        .map(|v| match v {
            ExprValue::String(s) => s,
            other => other.to_display_string(),
        })
        .map_err(|e| ModelError::FormatStringError {
            message: format!("hostRequirements {} name: {e}", kind.noun()),
            input: Some(name.raw().to_string()),
            start: None,
            end: None,
            source: Some(e),
        })
        .map_err(|e| site.err(&path_field(&path, "name"), Failure::Resolution(e)))?;
    let mut errors = ValidationErrors::default();
    check_capability_name(&resolved, kind, standard, &path, &mut errors);
    site.finish(errors)?;
    Ok(resolved)
}

/// Check the §3.3 constraint that no two amounts, and no two attributes,
/// have the same name after the name format strings have been resolved,
/// among `names`, each with its index in the template's list: with
/// `ENV_PARAMS`, those left after discarding (§3.3).
///
/// Decode compares literal names only, since a name containing expressions
/// is unknown there. Two different templates names can resolve to the same
/// capability, so the resolved names are compared here, case-insensitively
/// as §3.3.1.1 / §3.3.2.1 require. The rule applies to one source's
/// requirements, not to a Step's combined set (§3.3.3).
fn check_resolved_names_unique<'n>(
    names: impl IntoIterator<Item = (usize, &'n str)>,
    kind: CapabilityKind,
    site: &Site,
) -> Result<(), ModelError> {
    let mut seen = std::collections::HashSet::new();
    let mut errors = ValidationErrors::default();
    for (index, name) in names {
        if !seen.insert(name.to_lowercase()) {
            errors.add(
                &site.item(kind.field(), index),
                format!("duplicate {} name '{name}'.", kind.noun()),
            );
        }
    }
    site.finish(errors)
}

/// Re-check the `amounts[].min` / `amounts[].max` bounds (§3.3.1) on resolved
/// values.
///
/// Under FEATURE_BUNDLE_1 both fields may be format strings, so the bounds
/// cannot be applied at decode — `validate_v2023_09::structure`'s
/// `parse_literal_amount` returns `None` for a non-literal for exactly that
/// reason, which skips all three checks. Job creation resolves the values, so
/// the deferred checks resume here.
///
/// `min` is `<nonnegativefloat>` and `max` is `<positivefloat>`, so `0` is
/// legal for one and not the other. Paths and wording match the decode-time
/// checks, so a violation reads the same way whichever path caught it.
fn check_resolved_amount_bounds(
    min: Option<f64>,
    max: Option<f64>,
    site: &Site,
    amount_index: usize,
) -> Result<(), ModelError> {
    let amount_path = site.item("amounts", amount_index);
    let mut errors = ValidationErrors::default();
    // Decode enforces "at least one of min or max" on field *presence*,
    // but a whole-field expression resolving to null under the `float?`
    // target means "bound unset" — so a present field can still resolve
    // away. With ENV_PARAMS such an amount is discarded before this check
    // (§3.3). Without it, the rule is re-applied on the resolved values;
    // otherwise the job would carry a boundless amount requirement that
    // matches every worker. The "after resolution" suffix distinguishes this from the
    // decode-time message: the author *did* provide the field.
    if min.is_none() && max.is_none() {
        errors.add(
            &amount_path,
            "must have at least one of min or max after resolution.",
        );
    }
    if let Some(min) = min {
        if min < 0.0 {
            errors.add(&path_field(&amount_path, "min"), "must be non-negative.");
        }
    }
    if let Some(max) = max {
        if max <= 0.0 {
            errors.add(&path_field(&amount_path, "max"), "must be positive.");
        }
    }
    if let (Some(min), Some(max)) = (min, max) {
        if min > max {
            errors.add(&amount_path, format!("min ({min}) > max ({max})."));
        }
    }
    site.finish(errors)
}

/// Re-check `<AttributeCapabilityValue>` constraints (§3.3.2.2) on resolved
/// `attributes[].anyOf` / `attributes[].allOf` values, which template
/// validation checks only when literal, with its wording, except that the
/// length message names the value. Unlike template validation's, the path
/// carries the failing element's index, also for a standard capability; for
/// a field written as one expression (`expression`, ENV_PARAMS) the error is
/// at the field with a `list element i:` prefix, as template validation
/// reports a static result. Only the first failing list is reported, since the caller stops
/// at the first error.
fn check_resolved_attribute_values(
    capability_name: &str,
    field: &str,
    values: &[String],
    expression: bool,
    standard: &[(&str, &[&str])],
    site: &Site,
    attr_index: usize,
) -> Result<(), ModelError> {
    let mut errors = ValidationErrors::default();
    let field_path = path_field(&site.item("attributes", attr_index), field);
    for (value_index, value) in values.iter().enumerate() {
        if let Err(message) = crate::capabilities::validate_attribute_capability_value(
            capability_name,
            value,
            standard,
        ) {
            if expression {
                errors.add(
                    &field_path,
                    format!("list element {value_index}: {message}"),
                );
            } else {
                errors.add(&path_index(&field_path, value_index), message);
            }
        }
    }
    site.finish(errors)
}

/// How many values an attribute's `anyOf` or `allOf` resolved to, for
/// [`attribute_count_violation`].
#[derive(Clone, Copy)]
enum ValueCount {
    /// Exactly this many. A list form past [`MAX_ATTRIBUTE_VALUES`] is
    /// [`AtLeast`](Self::AtLeast) instead, since it stops resolving there.
    Exactly(usize),
    /// At least this many: a list form that stopped past
    /// [`MAX_ATTRIBUTE_VALUES`] while resolving, or one with an element whose
    /// contribution depends on a value not known.
    AtLeast(usize),
}

/// The §3.3.2 count rules on what attribute `name`'s `field` (`anyOf` or
/// `allOf`, written as `written`) of `owner` resolved to, `count` values:
/// the resolved list may not be empty or hold more than
/// [`MAX_ATTRIBUTE_VALUES`] values, and the `allOf` of a single-valued
/// attribute (`single_valued`) may not hold more than one. A rule is
/// reported only when it holds for every list `count` allows. Returns the
/// rule violated, as a sentence without its period.
///
/// `env_params` says the document lists `ENV_PARAMS`, which decides the
/// hint on an empty list. [`resolve_host_requirements`] applies the rules
/// through this function, and so does [`check_partially_resolved`] for a
/// list form whose elements resolve with a value unresolved; an expression
/// form there is checked by template validation's pass 8, in its wording.
fn attribute_count_violation(
    name: &str,
    owner: &str,
    field: &str,
    count: ValueCount,
    written: &template::AttributeValues,
    env_params: bool,
    single_valued: bool,
) -> Option<String> {
    let (n, exact) = match count {
        ValueCount::Exactly(n) => (n, true),
        ValueCount::AtLeast(n) => (n, false),
    };
    if exact && n == 0 {
        let hint = match written {
            template::AttributeValues::Expression(_) => {
                "; an expression that resolves to null omits the field instead"
            }
            template::AttributeValues::List(_) if env_params => {
                "; to have no requirement, write the field as one expression that resolves to \
                 null"
            }
            template::AttributeValues::List(_) => "",
        };
        return Some(format!(
            "attribute '{name}' of {owner} has no {field} values after resolution. An empty \
             list is not allowed (Template Schemas §3.3.2){hint}"
        ));
    }
    if n > MAX_ATTRIBUTE_VALUES {
        // A list form stops resolving past the maximum, so only an exact
        // count, which only the expression form has there, is stated.
        let count = if exact {
            n.to_string()
        } else {
            format!("more than {MAX_ATTRIBUTE_VALUES}")
        };
        return Some(format!(
            "attribute '{name}' of {owner} has {count} {field} values after resolution, \
             exceeding the maximum of {MAX_ATTRIBUTE_VALUES} (Template Schemas §3.3.2)"
        ));
    }
    if single_valued && field == "allOf" && n > 1 {
        return Some(
            "single-valued attribute cannot have more than 1 element after resolution".to_string(),
        );
    }
    None
}

/// What an attribute's `anyOf` or `allOf` resolved to.
enum AttributeValuesResolved {
    /// The expression form resolved to `null`, which omits the field.
    Omitted,
    /// The resolved values.
    Values(Vec<String>),
    /// The list form resolved to more than [`MAX_ATTRIBUTE_VALUES`]
    /// values. Resolution stopped there, so the count is not known.
    TooMany,
}

/// Resolve an attribute's `anyOf` or `allOf` (§3.3.2) to its values:
/// the list form item by item ([`ranges::resolve_string_list`], so a
/// `null` item is skipped and a list flattens, stopping as soon as the
/// list would hold more than [`MAX_ATTRIBUTE_VALUES`] values), or the
/// expression form (`ENV_PARAMS`) with the target type `list[string]?`,
/// whose `null` result omits the field.
fn resolve_attribute_values(
    vals: &template::AttributeValues,
    symtab: &SymbolTable,
    budgets: super::EvalBudgets,
) -> Result<AttributeValuesResolved, ModelError> {
    let fs = match vals {
        template::AttributeValues::List(items) => {
            return Ok(
                match ranges::resolve_string_list(items, symtab, budgets, MAX_ATTRIBUTE_VALUES)? {
                    Some(values) => AttributeValuesResolved::Values(values),
                    None => AttributeValuesResolved::TooMany,
                },
            );
        }
        template::AttributeValues::Expression(fs) => fs,
    };
    let target = crate::types::fixed_type(openjd_expr::ExprType::union(vec![
        crate::types::fixed_type(openjd_expr::ExprType::list(openjd_expr::ExprType::STRING)),
        openjd_expr::ExprType::NULLTYPE,
    ]));
    let value = fs
        .resolve_with(symtab, &budgets.fs_options().with_target_type(&target))
        .map_err(|e| ModelError::FormatStringError {
            message: e.to_string(),
            input: Some(fs.raw().to_string()),
            start: None,
            end: None,
            source: Some(e),
        })?;
    match value {
        ExprValue::Null => Ok(AttributeValuesResolved::Omitted),
        // The target type makes any other value an error above.
        v => Ok(AttributeValuesResolved::Values(
            v.list_elements()
                .unwrap_or_default()
                .iter()
                .map(ExprValue::to_display_string)
                .collect(),
        )),
    }
}

/// One source of a Step's combined host requirements, for messages.
struct Source {
    /// `<path> -> hostRequirements`, with the Environment's name for an
    /// Environment.
    label: String,
    requirements: job::HostRequirements,
}

/// Whom the notes on an evaluation for the Job say did not evaluate it:
/// the Steps, and in a Job with Services (`services`) the Services too,
/// since an evaluation for a Service counts as one for a Step (Template
/// Schemas §3.2, the paragraph before constraint 10).
fn no_entity(services: bool) -> &'static str {
    if services {
        "Step or Service"
    } else {
        "Step"
    }
}

/// The note on an error of an Environment's `enableIf` evaluated once for
/// the Job (Template Schemas §4 item 6), in a Job with Services
/// (`services`) or without ([`no_entity`]).
pub(super) fn enable_if_for_the_job_note(services: bool) -> String {
    format!(
        "Evaluated once for the Job, since no {} evaluated it, with every Env.Param.* and \
         Env.RawParam.* unresolved.",
        no_entity(services)
    )
}

/// The note on an error of a Step Environment's `enableIf` evaluated once
/// for the Job (Template Schemas §4 item 6).
pub(super) const STEP_ENABLE_IF_FOR_THE_JOB_NOTE: &str = "Evaluated once for the Job, since \
     the Step has an earlier error, with the Step's let bindings unresolved.";

/// The note on an error of an Environment's `hostRequirements` resolved
/// once for the Job (Template Schemas §4 item 5), in a Job with Services
/// (`services`) or without ([`no_entity`]).
fn requirements_for_the_job_note(services: bool) -> String {
    format!(
        "Resolved once for the Job, since no {} resolved them, with every Env.Param.* and \
         Env.RawParam.* unresolved.",
        no_entity(services)
    )
}

/// §7.4.1 step 8: give every Step of `job`, and every Service whose scope
/// is not empty (`used`, index for index with `states`; Template Schemas §9
/// item 5), its combined host requirements (§3.3.3), in place of its own.
///
/// `states` holds the Steps, index for index with `job.steps`, then the
/// Services: the Job Template's, then the attached ones
/// ([`job_object`]). Each Environment of `sub.candidates` with
/// requirements is resolved once for each distinct set of values among the
/// entities that `states` says enter it, or for which it is superseded with
/// an `enableIf` that is not `false` ([`resolve_for_group`]), in the Job's
/// order (the Steps, then `job.services`), skipping an entity whose values
/// for an entered one were rejected (already reported). Requirements
/// resolved for a superseded one only report their errors (§4 item 7):
/// they are not combined, and their discards are not recorded. Where some
/// of a superseded one's values do not convert, they are `unresolved[T]`
/// and its requirements are checked as at template validation
/// ([`check_partially_resolved`]); where they are resolved for no entity
/// (a resolution for a Service counts as one for a Step: Template Schemas
/// §3.2, the paragraph before constraint 10), they are checked once for the
/// Job the same way, with every value unresolved (§4 item 5), and the note
/// names Services too in a Job with Services. A requirement that resolves to nothing is added
/// to each entering entity's `discarded_host_requirements`. An entity's own
/// requirements and its Environments', in Job order, are then
/// [`combine`]d; an entity none of whose Environments has requirements
/// keeps its own. Errors are filed in `staged` under step 8, each under the
/// first entity it names. See
/// `specs/model/job-creation.md`, "Step 8: combined host requirements".
pub(super) fn combine_step_host_requirements(
    job: &mut job::Job,
    sub: &super::Submission<'_>,
    states: &mut [super::env_params::EntityState<'_>],
    used: &[bool],
    staged: &mut super::staged::StagedErrors,
) {
    use super::staged::{Stage, NO_SINGLE_INDEX};
    let environments = &sub.candidates;
    let order = job_order(job.steps.len(), states);
    let for_the_job = requirements_for_the_job_note(job.services.is_some());
    // The effective values of the entity of each state.
    let values_of = |job: &job::Job, t: usize| -> Option<Vec<job::EnvironmentParameterValues>> {
        match job_object(job.steps.len(), states, t) {
            JobObject::Step(s) => job.steps[s].environment_parameters.clone(),
            JobObject::Service(k) => job.services.as_ref()?[k].environment_parameters.clone(),
        }
    };
    let all_values: Vec<Option<Vec<job::EnvironmentParameterValues>>> =
        (0..states.len()).map(|t| values_of(job, t)).collect();
    // resolved[t][e]: Environment e's requirements for entity t, when t
    // enters it, it has requirements, and they resolved.
    let mut resolved: Vec<Vec<Option<job::HostRequirements>>> =
        vec![vec![None; environments.len()]; states.len()];
    for (e, source) in environments.iter().enumerate() {
        let Some(hr) = &source.environment.host_requirements else {
            continue;
        };
        let declares = source
            .environment
            .env_parameter_definitions
            .as_ref()
            .is_some_and(|d| !d.is_empty());
        // The entities, grouped by their values for this Environment
        // (§3.2.2 equality), in the Job's order: those that enter it, and
        // those for which it is superseded and every value converts.
        let mut groups: ByValues<Option<job::EnvironmentParameterValues>, usize> =
            ByValues::default();
        // Those for which it is superseded and some value does not convert.
        let mut partial: ByValues<super::env_params::SupersededValues<'_>, usize> =
            ByValues::default();
        for &t in &order {
            if !used[t] {
                continue;
            }
            if !states[t].enters(e) {
                let Some(sv) = states[t].superseded_values(e, source) else {
                    continue;
                };
                let key = sv
                    .values
                    .as_ref()
                    .map_or_else(String::new, |v| v.equality_key());
                // The values hold every parameter that converts, so they
                // also say which are unresolved.
                if sv.unresolved.is_empty() {
                    groups.add(key, t, || sv.values);
                } else {
                    partial.add(key, t, || sv);
                }
                continue;
            }
            let values = all_values[t].iter().flatten().find(|v| {
                v.document == source.document && v.environment == source.environment.name
            });
            // An Environment that declares parameters but has no values for
            // this entity had them rejected (a failed or missing value, or
            // an ambiguous entry), which is already reported; resolving
            // without them would only add an "Undefined variable" error.
            if declares && values.is_none() {
                continue;
            }
            // `None` (no values) keys apart from every table, which is an
            // array.
            let key = values.map_or_else(String::new, |v| v.equality_key());
            groups.add(key, t, || values.cloned());
        }
        let hr_path = path_field(&source.path, "hostRequirements");
        for (values, members) in groups.groups() {
            let labels: Vec<&str> = members.iter().map(|t| states[*t].label.as_str()).collect();
            match resolve_for_group(sub, source, hr, values.as_ref(), &labels) {
                Ok((requirements, discarded)) => {
                    for &t in members {
                        // A superseded Environment's are not combined.
                        if !states[t].enters(e) {
                            continue;
                        }
                        resolved[t][e] = requirements.clone();
                        states[t]
                            .discarded_host_requirements
                            .extend(discarded.iter().cloned());
                    }
                }
                // §7.4.1 step 8, filed under the first entity it was
                // resolved for, at the Environment's place in the Job's
                // order.
                Err(ve) => staged
                    .at(Stage::Step8, states[members[0]].index, e)
                    .errors
                    .extend(ve.errors),
            }
        }
        for (sv, members) in partial.groups() {
            let labels: Vec<&str> = members.iter().map(|t| states[*t].label.as_str()).collect();
            check_partially_resolved(
                sub,
                source,
                hr,
                sv.values.as_ref(),
                &sv.unresolved,
                &hr_path,
                &resolved_for_entities_note(&labels),
                staged.at(Stage::Step8, states[members[0]].index, e),
            );
        }
        // §4 item 5: resolved for no entity, whatever the reason, so
        // checked once for the Job, after every entity's errors.
        if groups.groups().is_empty() && partial.groups().is_empty() {
            let every: Vec<_> =
                crate::template::validate_v2023_09::format_strings::env_param_names_and_types(
                    source.environment,
                )
                .collect();
            check_partially_resolved(
                sub,
                source,
                hr,
                None,
                &every,
                &hr_path,
                &for_the_job,
                staged.at(Stage::Step8, NO_SINGLE_INDEX, e),
            );
        }
    }

    for &t in &order {
        let mut sources = Vec::new();
        for (e, requirements) in resolved[t].iter_mut().enumerate() {
            if let Some(requirements) = requirements.take() {
                sources.push(environment_source(&environments[e], requirements));
            }
        }
        if sources.is_empty() {
            continue;
        }
        let state = &states[t];
        let own = match job_object(job.steps.len(), states, t) {
            JobObject::Step(s) => &mut job.steps[s].host_requirements,
            JobObject::Service(k) => match job.services.as_mut() {
                Some(services) => &mut services[k].host_requirements,
                None => continue,
            },
        };
        if let Some(own) = own.take() {
            sources.insert(0, step_source(&state.path, own));
        }
        *own = Some(combine(
            &state.label,
            &state.path,
            &sources,
            staged.at(Stage::Step8, state.index, NO_SINGLE_INDEX),
        ));
    }
}

/// The citation that ends a conflict [`check_with_consumers_attributes`]
/// reports.
const WITH_CONSUMERS_ATTRIBUTES_CITE: &str = "Template Schemas §9.10: the host instances of a \
     WITH_CONSUMERS Service run on the hosts of the Steps in its scope, so their attribute \
     requirements are checked together, as §3.3.3 combines one entity's.";

/// One Step's §9.10 attribute check: `step` (its label and its combined
/// host requirements) and each `WITH_CONSUMERS` Service whose scope
/// includes it (each label and combined requirements), checked together,
/// attributes only, as [`combine`] checks one entity's items 2.1 and 2.2.
/// Each conflict is added to `errors` at `step_path`, naming the Step and
/// every Service whose requirements name the attribute. Amounts are not
/// combined: the Step's Sessions and each host instance reserve their own.
/// Nothing is checked when no Service is given.
fn check_with_consumers_attribute_sources(
    step: (&str, Option<&job::HostRequirements>),
    step_path: &[PathElement],
    services: &[(&str, Option<&job::HostRequirements>)],
    errors: &mut ValidationErrors,
) {
    if services.is_empty() {
        return;
    }
    let source = |(label, hr): (&str, Option<&job::HostRequirements>)| Source {
        label: label.to_string(),
        requirements: job::HostRequirements {
            amounts: None,
            attributes: hr.and_then(|hr| hr.attributes.clone()),
        },
    };
    let sources: Vec<Source> = std::iter::once(step)
        .chain(services.iter().copied())
        .map(source)
        .collect();
    combine_citing(
        step.0,
        step_path,
        &sources,
        WITH_CONSUMERS_ATTRIBUTES_CITE,
        errors,
    );
}

/// Template Schemas §9.10 (`COLOCATED_SERVICE`), after step 8: for each
/// Step of `job`, its combined host requirements and those of every used
/// (`used`, index for index with `states`) `WITH_CONSUMERS` Service whose
/// scope includes it are checked together
/// ([`check_with_consumers_attribute_sources`]), each conflict filed under
/// step 8 at the Step's path. A conflict within one entity's own
/// combination was reported by [`combine_step_host_requirements`], which
/// leaves the attribute out of its combined set, so it is not reported
/// again. Runs only once the scopes over the combined Job are known.
pub(super) fn check_with_consumers_attributes(
    job: &job::Job,
    states: &[super::env_params::EntityState<'_>],
    used: &[bool],
    staged: &mut super::staged::StagedErrors,
) {
    use super::staged::{Stage, NO_SINGLE_INDEX};
    let n_steps = job.steps.len();
    // The used WITH_CONSUMERS Services, with their labels.
    let colocated: Vec<(&job::Service, &str)> = (0..states.len())
        .filter(|t| used[*t])
        .filter_map(|t| match job_object(n_steps, states, t) {
            JobObject::Service(k) => job
                .services
                .as_ref()
                .and_then(|svcs| svcs.get(k))
                .filter(|svc| svc.placement == job::ServicePlacement::WithConsumers)
                .map(|svc| (svc, states[t].label.as_str())),
            JobObject::Step(_) => None,
        })
        .collect();
    if colocated.is_empty() {
        return;
    }
    for t in 0..states.len() {
        let JobObject::Step(s) = job_object(n_steps, states, t) else {
            continue;
        };
        let step = &job.steps[s];
        let services: Vec<(&str, Option<&job::HostRequirements>)> = colocated
            .iter()
            .filter(|(svc, _)| svc.scope.contains(&step.name))
            .map(|(svc, label)| (*label, svc.host_requirements.as_ref()))
            .collect();
        check_with_consumers_attribute_sources(
            (&states[t].label, step.host_requirements.as_ref()),
            &states[t].path,
            &services,
            staged.at(Stage::Step8, states[t].index, NO_SINGLE_INDEX),
        );
    }
}

/// Environment `source`'s requirements `hr`, at `hr_path`, checked with
/// the concrete values `values` and the parameters `unresolved` (name and
/// type) as `unresolved[T]` (§4 items 5 and 7), in the scope §7.3.2 gives,
/// as template validation checks them
/// ([`check_partially_resolved_host_requirements`](crate::template::validate_v2023_09::format_strings::check_partially_resolved_host_requirements)),
/// less its whole-requirement checks of known values, and with those checks
/// as a full resolution makes them in their place: an amount's `min` and
/// `max` compared where both resolve, and the count rules
/// ([`attribute_count_violation`]) on a list-form `anyOf` or `allOf` whose
/// items all resolve. Each error has `note` added. The result is
/// discarded.
#[allow(clippy::too_many_arguments)]
fn check_partially_resolved(
    sub: &super::Submission<'_>,
    source: &super::Candidate<'_>,
    hr: &template::HostRequirements,
    values: Option<&job::EnvironmentParameterValues>,
    unresolved: &[(&str, crate::types::JobParameterType)],
    hr_path: &[PathElement],
    note: &str,
    errors: &mut ValidationErrors,
) {
    use crate::template::validate_v2023_09::format_strings as tvfs;
    let mut symtab = match environment_symtab(sub, source, values) {
        Ok(symtab) => symtab,
        Err(e) => {
            errors.add(hr_path, with_note(&e.to_string(), note));
            return;
        }
    };
    tvfs::add_params(&mut symtab, "Env.", unresolved.iter().copied(), false);
    let mut found = ValidationErrors::default();
    tvfs::check_partially_resolved_host_requirements(&source.ctx, hr, &symtab, hr_path, &mut found);
    // Pass 8 compares an amount's bounds and counts an attribute's values
    // only at template validation, not here; a full resolution compares the
    // bounds whenever both resolve, so do the same where both resolve here
    // whatever the unresolved values are. Its error follows pass 8's.
    for (i, a) in hr.amounts.iter().flatten().enumerate() {
        let bound = |fs: &Option<openjd_expr::FormatString>| {
            let fs = fs.as_ref()?;
            ranges::resolve_to_f64(fs, &symtab, "", sub.budgets)
                .ok()
                .flatten()
        };
        if let (Some(min), Some(max)) = (bound(&a.min), bound(&a.max)) {
            if min > max {
                found.add(
                    &path_index(&path_field(hr_path, "amounts"), i),
                    format!("min ({min}) > max ({max})."),
                );
            }
        }
    }
    // Here pass 8 checks a list-form `anyOf` or `allOf` element by element,
    // so it misses the count rules on the resolved list (§3.3.2), which a
    // full resolution applies. Apply them to what the elements resolve to with
    // the unresolved values, counting an element whose contribution depends
    // on them as unknown, so a rule is reported only when it holds whatever
    // they are. A name that resolves names the attribute, as in a full
    // resolution; the single-valued rule needs it, and pass 8 has already
    // reported that rule where the certain elements break it.
    let owner = format!("Environment '{}'", source.environment.name);
    let opts = sub.budgets.fs_options();
    let name_target = openjd_expr::ExprType::STRING;
    let item_target = crate::types::string_list_item_target();
    for (i, a) in hr.attributes.iter().flatten().enumerate() {
        let resolved_name = if a.name.is_literal() {
            Some(a.name.raw().to_string())
        } else {
            match a
                .name
                .validate_expressions(&symtab, &opts.clone().with_target_type(&name_target))
                .ok()
                .and_then(|sr| sr.resolved_value)
            {
                Some(ExprValue::Null) | None => None,
                Some(v) => Some(v.to_display_string()),
            }
        };
        let name = resolved_name.as_deref().unwrap_or(a.name.raw());
        for (field, vals) in [("anyOf", &a.any_of), ("allOf", &a.all_of)] {
            let Some(vals @ template::AttributeValues::List(items)) = vals else {
                continue;
            };
            let Some(count) = count_list_values(items, &symtab, &opts, &item_target) else {
                continue;
            };
            let single_valued = field == "allOf"
                && resolved_name.as_deref().is_some_and(is_single_valued)
                && single_value_element_count(items) <= 1;
            if let Some(message) =
                attribute_count_violation(name, &owner, field, count, vals, true, single_valued)
            {
                let path = path_field(&path_index(&path_field(hr_path, "attributes"), i), field);
                found.add(&path, format!("{message}."));
            }
        }
    }
    errors.errors.extend(found.errors.into_iter().map(|mut e| {
        let message = resolution_wording(&e.path[hr_path.len().min(e.path.len())..], &e.message);
        e.message = with_note(message.as_deref().unwrap_or(&e.message), note);
        e
    }));
}

/// Pass 8's message `message` for an evaluation error of the format string
/// at `tail` (its path below the `hostRequirements` object), in the
/// wording a full resolution reports it with
/// ([`resolve_host_requirements`]): `Format string error: ` and, for an
/// amount's bound or a capability name, the field (`hostRequirements
/// amount min: `), then the evaluation error. Job creation reports only a
/// template that decoded, so every such error pass 8 reports here is an
/// evaluation error, not a parse failure. `None` for another message.
fn resolution_wording(tail: &[PathElement], message: &str) -> Option<String> {
    let rest = message.strip_prefix("Failed to parse interpolation expression at [")?;
    let (_, reason) = rest.split_once("]. ")?;
    let field = |i: usize| match tail.get(i) {
        Some(PathElement::Field(f)) => Some(f.as_str()),
        _ => None,
    };
    let label = match (field(0)?, field(2)?) {
        ("amounts", bound @ ("min" | "max")) => format!("hostRequirements amount {bound}: "),
        ("amounts", "name") => "hostRequirements amount name: ".to_string(),
        ("attributes", "name") => "hostRequirements attribute name: ".to_string(),
        ("attributes", "anyOf" | "allOf") => String::new(),
        _ => return None,
    };
    Some(format!("Format string error: {label}{reason}"))
}

/// How many values the list-form `anyOf` or `allOf` elements `items`
/// resolve to with `symtab`, whose unresolved values are `unresolved[T]`,
/// each element statically evaluated as pass 8 evaluates it, with the
/// target `target` ([`string_list_item_target`](crate::types::string_list_item_target)):
/// a `null` contributes none, a list its length, and any other value one.
/// A multi-segment element is one string whatever it reads, and so is a
/// single expression whose value is not known but whose type after the
/// target's coercion is `string`. Any other single expression whose value
/// is not known (one that may be `null` or a list, including a list with a
/// member not known, whose length is not known either) makes the count
/// [`ValueCount::AtLeast`]. Counting stops past [`MAX_ATTRIBUTE_VALUES`].
/// `None` when an element fails to evaluate, which pass 8 reports.
fn count_list_values(
    items: &[openjd_expr::FormatString],
    symtab: &SymbolTable,
    opts: &openjd_expr::FormatStringOptions<'_>,
    target: &openjd_expr::ExprType,
) -> Option<ValueCount> {
    let mut n = 0usize;
    let mut exact = true;
    for item in items {
        if n > MAX_ATTRIBUTE_VALUES {
            break;
        }
        if item.is_literal() {
            n += 1;
            continue;
        }
        let sr = item
            .validate_expressions(symtab, &opts.clone().with_target_type(target))
            .ok()?;
        match sr.resolved_value {
            _ if item.segment_count() > 1 => n += 1,
            Some(ExprValue::Null) => {}
            Some(v) if v.is_list() => n = n.saturating_add(v.list_len().unwrap_or_default()),
            Some(_) => n += 1,
            None if sr.resolved_type == openjd_expr::ExprType::STRING => n += 1,
            None => exact = false,
        }
    }
    Some(if exact && n <= MAX_ATTRIBUTE_VALUES {
        ValueCount::Exactly(n)
    } else {
        ValueCount::AtLeast(n)
    })
}

/// What the entity of `states[t]` is in the Job: a Step, by index into
/// `job.steps`, or a Service, by index into `job.services`, where the
/// attached Services come before the Job Template's own. `states` holds
/// the `n_steps` Steps, then the Job Template's Services, then the attached
/// ones.
pub(super) enum JobObject {
    /// `job.steps[i]`.
    Step(usize),
    /// `job.services[k]`.
    Service(usize),
}

/// See [`JobObject`].
pub(super) fn job_object(
    n_steps: usize,
    states: &[super::env_params::EntityState<'_>],
    t: usize,
) -> JobObject {
    if t < n_steps {
        return JobObject::Step(t);
    }
    let own = states[n_steps..]
        .iter()
        .filter(|s| s.requester.attachment().is_none())
        .count();
    let k = t - n_steps;
    if k < own {
        JobObject::Service(states.len() - n_steps - own + k)
    } else {
        JobObject::Service(k - own)
    }
}

/// The indices of `states` in the Job's order: the Steps, then the
/// Services in `job.services` order (the attached ones first).
pub(super) fn job_order(
    n_steps: usize,
    states: &[super::env_params::EntityState<'_>],
) -> Vec<usize> {
    let mut order: Vec<usize> = (0..states.len()).collect();
    order.sort_by_key(|t| match job_object(n_steps, states, *t) {
        JobObject::Step(s) => s,
        JobObject::Service(k) => n_steps + k,
    });
    order
}

/// Environment `source`'s requirements `hr` resolved for the entities
/// labelled `entities`, which share the values `values`, in the scope
/// §7.3.2 gives, with the requirements discarded; or the errors, each
/// naming the entities.
fn resolve_for_group(
    sub: &super::Submission<'_>,
    source: &super::Candidate<'_>,
    hr: &template::HostRequirements,
    values: Option<&job::EnvironmentParameterValues>,
    entities: &[&str],
) -> Result<(Option<job::HostRequirements>, Discards), ValidationErrors> {
    let site = Site::environment(
        path_field(&source.path, "hostRequirements"),
        &source.environment.name,
        resolved_for_entities_note(entities),
    );
    let resolved = environment_symtab(sub, source, values)
        .map_err(|e| site.err(&site.path, Failure::Resolution(e)))
        .and_then(|symtab| {
            resolve_host_requirements(hr, &symtab, &source.ctx, &site, sub.budgets, true)
        })
        .map_err(|e| match e {
            ModelError::ModelValidation(ve) => ve,
            // Every error exit of `resolve_host_requirements` and its
            // callees goes through `Site::err` or `Site::finish` (as does
            // `environment_symtab`'s, above), and for an Environment's site
            // both give a `ModelValidation`. A new exit must too.
            other => unreachable!("an Environment's site gave {other:?}"),
        })?;
    let environment = Some(job::EnvironmentRef {
        document: source.document.clone(),
        environment: source.environment.name.clone(),
    });
    let discarded = resolved.discarded.into_iter().map(|(kind, name)| {
        let environment = environment.clone();
        let kind = kind.into();
        crate::job::DiscardedHostRequirement {
            environment,
            kind,
            name,
        }
    });
    Ok((resolved.requirements, discarded.collect()))
}

/// An Environment's resolved requirements as a source of a combination.
fn environment_source(env: &super::Candidate<'_>, requirements: job::HostRequirements) -> Source {
    Source {
        label: format!(
            "{} -> hostRequirements (Environment '{}')",
            path_to_string(&env.path),
            env.environment.name
        ),
        requirements,
    }
}

/// A Step's own resolved requirements as a source of a combination.
fn step_source(step_path: &[PathElement], requirements: job::HostRequirements) -> Source {
    Source {
        label: format!("{} -> hostRequirements", path_to_string(step_path)),
        requirements,
    }
}

/// The requirements of `hr` whose format strings are all literals, so they
/// resolve the same whatever the Job Parameter and Environment parameter
/// values are; `None` when there are none.
fn literal_part(hr: &template::HostRequirements) -> Option<template::HostRequirements> {
    let amounts: Vec<template::AmountRequirement> = hr
        .amounts
        .iter()
        .flatten()
        .filter(|a| {
            a.name.is_literal()
                && a.min.as_ref().is_none_or(|f| f.is_literal())
                && a.max.as_ref().is_none_or(|f| f.is_literal())
        })
        .cloned()
        .collect();
    let attributes: Vec<template::AttributeRequirement> = hr
        .attributes
        .iter()
        .flatten()
        .filter(|a| {
            a.name.is_literal()
                && a.any_of
                    .as_ref()
                    .is_none_or(template::AttributeValues::is_literal)
                && a.all_of
                    .as_ref()
                    .is_none_or(template::AttributeValues::is_literal)
        })
        .cloned()
        .collect();
    (!amounts.is_empty() || !attributes.is_empty()).then(|| template::HostRequirements {
        amounts: (!amounts.is_empty()).then_some(amounts),
        attributes: (!attributes.is_empty()).then_some(attributes),
    })
}

/// One entity whose literal combination [`check_literal_combined_host_requirements`]
/// checks: a Step, or a Service (Template Schemas §9 item 5).
pub(super) struct LiteralTarget<'t> {
    /// `Step 'X'` or `Service 'X'`, with its document for an Environment
    /// Template's Service.
    pub(super) who: &'t str,
    /// Its full path, starting with its document's when Environment
    /// Templates are attached.
    pub(super) path: &'t [PathElement],
    /// Its path relative to its document, for the site of its own
    /// requirements.
    pub(super) rel_path: Vec<PathElement>,
    /// Its own `hostRequirements`.
    pub(super) own: Option<&'t template::HostRequirements>,
    /// Its document's context, under which its own requirements resolve.
    pub(super) ctx: &'t ValidationContext,
    /// Whether its Sessions certainly enter each Environment of the Job,
    /// index for index with the `environments` of
    /// [`check_literal_combined_host_requirements`], and whether its values for it are
    /// certain.
    pub(super) entered: Vec<bool>,
}

/// §7.4.1 step 8 for `check_environment_templates`, before the Job
/// Parameter values are known: per target (each Step, then each Service
/// known to be used, in the Job's order), the literal requirements
/// ([`literal_part`]) of its own `hostRequirements` and of each Environment
/// its `entered` says it enters are [`combine`]d, and each conflict is
/// added to `errors`. More sources can only raise a `min`, lower a `max`
/// or narrow the common values, so each conflict found is one job creation
/// finds too, unless an entity's values for an Environment fail, which job
/// creation then skips. A conflict that needs a non-literal requirement is
/// found only at job creation. See `specs/model/job-creation.md`,
/// "check_environment_templates".
pub(super) fn check_literal_combined_host_requirements(
    targets: &[LiteralTarget<'_>],
    environments: &[super::Candidate<'_>],
    budgets: super::EvalBudgets,
    errors: &mut ValidationErrors,
) {
    let no_symbols = SymbolTable::new();
    // Each literal Environment's requirements, resolved once.
    let env_requirements: Vec<Option<job::HostRequirements>> = environments
        .iter()
        .map(|source| {
            let hr = literal_part(source.environment.host_requirements.as_ref()?)?;
            let site = Site::environment(
                path_field(&source.path, "hostRequirements"),
                &source.environment.name,
                String::new(),
            );
            resolve_host_requirements(&hr, &no_symbols, &source.ctx, &site, budgets, true)
                .ok()
                .and_then(|r| r.requirements)
        })
        .collect();
    for target in targets {
        let mut sources: Vec<Source> = environments
            .iter()
            .zip(&env_requirements)
            .enumerate()
            .filter(|(e, _)| target.entered.get(*e).copied() == Some(true))
            .filter_map(|(_, (env, hr))| hr.clone().map(|hr| environment_source(env, hr)))
            .collect();
        if sources.is_empty() {
            continue;
        }
        if let Some(own) = target.own.and_then(literal_part) {
            let lists_env_params = target
                .ctx
                .profile
                .has_extension(crate::types::ModelExtension::EnvParams);
            if let Some(own) = resolve_host_requirements(
                &own,
                &no_symbols,
                target.ctx,
                &Site::owner(&target.rel_path, target.who),
                budgets,
                lists_env_params,
            )
            .ok()
            .and_then(|r| r.requirements)
            {
                sources.insert(0, step_source(target.path, own));
            }
        }
        combine(target.who, target.path, &sources, errors);
    }
}

/// The scope of Environment `source`'s `hostRequirements` for a Step with
/// effective values `values` (§7.3.2): [`Submission::expr_symtab`](super::Submission::expr_symtab)
/// (without `Job.EnvNames` when the Environment cannot read it)
/// and the Environment's `Env.RawParam.*` of any type (a path as its
/// unmapped string) and `Env.Param.*` of types other than PATH and
/// LIST[PATH]. Template validation has rejected every other reference, so
/// binding more of the Job Parameters than the document's non-PATH ones
/// changes nothing.
fn environment_symtab(
    sub: &super::Submission<'_>,
    source: &super::Candidate<'_>,
    values: Option<&job::EnvironmentParameterValues>,
) -> Result<SymbolTable, ModelError> {
    // `Job.EnvNames` only for an Environment that may read it
    // (`Candidate::mentions_env_names`), as `Submission::env_names_scope`.
    let mut symtab = if source.mentions_env_names {
        sub.expr_symtab.clone()
    } else {
        sub.default_symtab.clone()
    };
    let Some(values) = values else {
        return Ok(symtab);
    };
    let table = values
        .values
        .to_symtab(PathFormat::Posix)
        .map_err(ModelError::DecodeValidation)?;
    for def in source
        .environment
        .env_parameter_definitions
        .iter()
        .flatten()
    {
        if let Some(value) = table.get_value(def.name()) {
            // Before a host is known: a path type has no `Env.Param.*`.
            job::bind_environment_parameter(
                &mut symtab,
                def.name(),
                value,
                None,
                ModelError::DecodeValidation,
            )?;
        }
    }
    Ok(symtab)
}

/// Entity labels (`Step 'A'`, `Service 'C'`) for a message, grouped by
/// kind in order of first appearance: `Step 'A'`, `Steps 'A' and 'B'`, or
/// `Steps 'A' and 'B' and Service 'C'`, each group's names listed by
/// [`name_list`]. For labels that all name Steps it is
/// [`steps_phrase`] of their names.
pub(crate) fn entity_list<S: AsRef<str>>(labels: &[S]) -> String {
    let mut groups: Vec<(&str, Vec<&str>)> = Vec::new();
    for label in labels {
        let label = label.as_ref();
        let (noun, name) = label.split_once(' ').unwrap_or(("", label));
        match groups.iter_mut().find(|(n, _)| *n == noun) {
            Some((_, names)) => names.push(name),
            None => groups.push((noun, vec![name])),
        }
    }
    groups
        .iter()
        .map(|(noun, names)| {
            let plural = if names.len() == 1 { "" } else { "s" };
            if noun.is_empty() {
                name_list(names)
            } else {
                format!("{noun}{plural} {}", name_list(names))
            }
        })
        .collect::<Vec<_>>()
        .join(" and ")
}

/// The note an error resolved for the entities labelled `labels` carries:
/// `Resolved for Step 'A'.`, `Resolved for Steps 'A' and 'B'.`, or
/// `Resolved for Step 'A' and Service 'C'.`.
pub(super) fn resolved_for_entities_note<S: AsRef<str>>(labels: &[S]) -> String {
    format!("Resolved for {}.", entity_list(labels))
}

/// The note an `enableIf` error evaluated for the entities labelled
/// `labels` carries: `Evaluated for Step 'A'.`, `Evaluated for Steps 'A'
/// and 'B'.`, or `Evaluated for Step 'A' and Service 'C'.`. An expression
/// field is evaluated where a format string is resolved
/// ([`resolved_for_entities_note`]).
pub(super) fn evaluated_for_entities_note<S: AsRef<str>>(labels: &[S]) -> String {
    format!("Evaluated for {}.", entity_list(labels))
}

/// Every source's requirements on one capability, each with its source's
/// index into the sources.
type Group<'s, T> = Vec<(usize, &'s T)>;

/// The requirements `of` each source, grouped by capability `name`
/// (compared ignoring case), in order of first appearance, each group with
/// the name as its first source spells it.
fn group_by_capability<'s, T>(
    sources: &'s [Source],
    of: impl Fn(&'s job::HostRequirements) -> Option<&'s Vec<T>>,
    name: impl Fn(&T) -> &str,
) -> Vec<(String, Group<'s, T>)> {
    let mut groups: ByValues<String, (usize, &'s T)> = ByValues::default();
    for (k, source) in sources.iter().enumerate() {
        for r in of(&source.requirements).into_iter().flatten() {
            groups.add(name(r).to_lowercase(), (k, r), || name(r).to_string());
        }
    }
    groups.groups().to_vec()
}

/// §3.3.3 item 2.1: the values in every `anyOf` and every `allOf` list of
/// `group`, compared ignoring case, in the order and spelling of their first
/// appearance (a source's `anyOf` before its `allOf`); `None` when there
/// are none.
fn common_values(group: &Group<'_, job::AttributeRequirement>) -> Option<Vec<String>> {
    use std::collections::HashSet;
    let lists: Vec<&[String]> = group
        .iter()
        .flat_map(|(_, a)| [a.any_of.as_deref(), a.all_of.as_deref()])
        .flatten()
        .collect();
    let sets: Vec<HashSet<String>> = lists
        .iter()
        .map(|l| l.iter().map(|v| v.to_lowercase()).collect())
        .collect();
    let mut seen = HashSet::new();
    let common: Vec<String> = lists
        .iter()
        .flat_map(|l| l.iter())
        .filter(|v| {
            let lower = v.to_lowercase();
            seen.insert(lower.clone()) && sets.iter().all(|s| s.contains(&lower))
        })
        .cloned()
        .collect();
    (!common.is_empty()).then_some(common)
}

/// §3.3.3 item 2.2: the requirements of `group` on attribute `name`, of
/// which a host may have any set of values. *B*, the values a host must
/// have, is the union of every `allOf` list and the value of every
/// one-value `anyOf` (values compared ignoring case), in the order and
/// spelling of first appearance (a source's `anyOf` before its `allOf`);
/// the result is the `allOf` of *B*, when *B* is not empty, followed by
/// each `anyOf` that has no value in *B*, as written and in source order.
fn multi_valued_conjunction(
    name: &str,
    group: &Group<'_, job::AttributeRequirement>,
) -> Vec<job::AttributeRequirement> {
    let mut must = Vec::new();
    let mut must_lower = std::collections::HashSet::new();
    for (_, a) in group {
        // The value of an `anyOf` of one value, so `[q, Q]` has one value.
        let one = a.any_of.as_deref().filter(|values| {
            values
                .iter()
                .all(|v| v.to_lowercase() == values[0].to_lowercase())
        });
        let one = one.and_then(<[String]>::first);
        for v in one.into_iter().chain(a.all_of.iter().flatten()) {
            if must_lower.insert(v.to_lowercase()) {
                must.push(v.clone());
            }
        }
    }
    let requirement = |any_of, all_of| job::AttributeRequirement {
        name: name.to_string(),
        any_of,
        all_of,
    };
    let mut combined = Vec::new();
    if !must.is_empty() {
        combined.push(requirement(None, Some(must)));
    }
    // An `anyOf` with a value in B is implied by the `allOf`, so it is
    // dropped, as a one-value `anyOf` always is.
    for (_, a) in group {
        if let Some(values) = &a.any_of {
            if !values
                .iter()
                .any(|v| must_lower.contains(&v.to_lowercase()))
            {
                combined.push(requirement(Some(values.clone()), None));
            }
        }
    }
    combined
}

/// The combined host requirements of `who` (`Step 'X'` or `Service 'X'`)
/// from `sources`
/// (§3.3.3): per capability, over all the sources at once, item 1 for
/// amounts and items 2.1 and 2.2 for attributes. A capability that one
/// source names keeps its requirement as written. Requirements keep the
/// order in which their capability first appears, with the name spelling
/// of its first source. Each conflict is added to `errors` at `step_path`,
/// naming the sources: for an amount, the first with the greatest `min`
/// and the first with the least `max`; for an attribute, every source that
/// names it.
fn combine(
    who: &str,
    step_path: &[PathElement],
    sources: &[Source],
    errors: &mut ValidationErrors,
) -> job::HostRequirements {
    combine_citing(who, step_path, sources, "Template Schemas §3.3.3.", errors)
}

/// [`combine`], with `cite` ending each conflict's message in place of
/// its citation of §3.3.3.
fn combine_citing(
    who: &str,
    step_path: &[PathElement],
    sources: &[Source],
    cite: &str,
    errors: &mut ValidationErrors,
) -> job::HostRequirements {
    let mut conflict = |what: String, detail: String| {
        errors.add(
            step_path,
            format!(
                "{who}: no host can satisfy the combined host requirements for {what}: \
                 {detail}. {cite}"
            ),
        );
    };
    // Item 1: the greatest `min` and the least `max`, each with the first
    // source that gives it.
    let amounts: Vec<job::AmountRequirement> =
        group_by_capability(sources, |hr| hr.amounts.as_ref(), |a| &a.name)
            .into_iter()
            .map(|(name, group)| {
                let bound = |of: fn(&job::AmountRequirement) -> Option<f64>,
                             better: fn(f64, f64) -> bool| {
                    group
                        .iter()
                        .filter_map(|(k, a)| of(a).map(|v| (v, *k)))
                        .reduce(|best, x| if better(x.0, best.0) { x } else { best })
                };
                let min = bound(|a| a.min, |x, best| x > best);
                let max = bound(|a| a.max, |x, best| x < best);
                if let (Some((min, min_k)), Some((max, max_k))) = (min, max) {
                    // Each source has `min` <= `max` (checked per source),
                    // so the two bounds come from different sources.
                    if min > max {
                        conflict(
                            format!("amount '{name}'"),
                            format!(
                                "{} requires min {min}, and {} requires max {max}",
                                sources[min_k].label, sources[max_k].label
                            ),
                        );
                    }
                }
                job::AmountRequirement {
                    name,
                    min: min.map(|(v, _)| v),
                    max: max.map(|(v, _)| v),
                }
            })
            .collect();
    let attributes: Vec<job::AttributeRequirement> =
        group_by_capability(sources, |hr| hr.attributes.as_ref(), |a| &a.name)
            .into_iter()
            .flat_map(
                |(name, group)| match (group.as_slice(), single_valued_host_count(&name)) {
                    ([(_, a)], _) => vec![(*a).clone()],
                    // Item 2.1.
                    (_, Some(count)) => match common_values(&group) {
                        Some(values) => vec![job::AttributeRequirement {
                            name,
                            any_of: Some(values),
                            all_of: None,
                        }],
                        None => {
                            let labels: Vec<&str> = group
                                .iter()
                                .map(|(k, _)| sources[*k].label.as_str())
                                .collect();
                            conflict(
                                format!("attribute '{name}', of which a host has {count} value"),
                                format!(
                                    "the anyOf and allOf values of {} have no value in common",
                                    name_list(&labels)
                                ),
                            );
                            Vec::new()
                        }
                    },
                    // Item 2.2.
                    (_, None) => multi_valued_conjunction(&name, &group),
                },
            )
            .collect();
    job::HostRequirements {
        amounts: (!amounts.is_empty()).then_some(amounts),
        attributes: (!attributes.is_empty()).then_some(attributes),
    }
}

#[cfg(test)]
mod tests {
    use super::{entity_list, evaluated_for_entities_note, resolved_for_entities_note};
    use crate::template::validate_v2023_09::helpers::steps_phrase;

    #[test]
    fn resolved_for_entities_note_names_one_two_or_many_steps() {
        assert_eq!(
            resolved_for_entities_note(&["Step 'A'"]),
            "Resolved for Step 'A'."
        );
        assert_eq!(
            resolved_for_entities_note(&["Step 'A'", "Step 'B'"]),
            "Resolved for Steps 'A' and 'B'."
        );
        assert_eq!(
            resolved_for_entities_note(&["Step 'A'", "Step 'B'", "Step 'C'"]),
            "Resolved for Steps 'A', 'B', 'C'."
        );
        assert_eq!(steps_phrase(&["A".to_string()]), "Step 'A'");
    }

    /// An `enableIf` is evaluated, so its note says so, with the same
    /// entity list as a resolved note.
    #[test]
    fn evaluated_for_entities_note_names_steps_and_services() {
        assert_eq!(
            evaluated_for_entities_note(&["Step 'A'"]),
            "Evaluated for Step 'A'."
        );
        assert_eq!(
            evaluated_for_entities_note(&["Step 'A'", "Service 'C'", "Step 'B'"]),
            "Evaluated for Steps 'A' and 'B' and Service 'C'."
        );
    }

    /// Labels that all name Steps read as `steps_phrase` of the names, and
    /// Services form a group of their own, in order of first appearance.
    #[test]
    fn entity_list_groups_steps_and_services() {
        let names = ["A", "B", "C"];
        let labels: Vec<String> = names.iter().map(|n| format!("Step '{n}'")).collect();
        for n in 1..=names.len() {
            assert_eq!(entity_list(&labels[..n]), steps_phrase(&names[..n]));
        }
        assert_eq!(
            entity_list(&["Step 'A'", "Service 'C'", "Step 'B'"]),
            "Steps 'A' and 'B' and Service 'C'"
        );
        assert_eq!(
            entity_list(&["Service 'C'", "Service 'D' (e.yaml)"]),
            "Services 'C' and 'D' (e.yaml)"
        );
    }
}
