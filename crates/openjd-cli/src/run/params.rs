// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! CLI argument parsing and parameter coercion for the run command.

use crate::common::{read_input_file_with, MAX_FILE_INPUT_SIZE};
use indexmap::IndexMap;
use openjd_sessions::path_mapping::PathMappingRule;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

/// One task's parameter values as given on the command line (`--task-param` or
/// `--tasks`): name to value text, in the order given.
pub type TaskParamArgs = IndexMap<String, String>;

/// Parse job parameters from CLI `--job-param` / `-p` arguments.
///
/// Supports `Key=Value`, `file://path` (JSON/YAML), and inline JSON `{...}`.
/// `float_params` names the FLOAT parameters the templates define, so that a
/// number given to one is a float value (see `json_val_to_expr`).
pub fn parse_cli_parameters(
    args: &[String],
    float_params: &HashSet<String>,
) -> Result<HashMap<String, openjd_expr::ExprValue>, Box<dyn std::error::Error>> {
    let mut params = HashMap::new();
    for arg in args {
        let arg = arg.trim();
        if arg.starts_with("file://") {
            let path = PathBuf::from(arg.trim_start_matches("file://"));
            let content = read_input_file_with(
                &path,
                Some(MAX_FILE_INPUT_SIZE),
                || {
                    format!(
                        "Provided parameter file '{}' does not exist.",
                        path.display()
                    )
                },
                || format!("Cannot read parameter file '{}'", path.display()),
            )?;
            let doc_type = crate::common::document_type(&path);
            let value = openjd_model::template::parse::document_string_to_object(
                &content,
                doc_type,
                &crate::common::caller_limits(),
            )
            .map_err(|_| format!("Job parameter file '{}' should contain a dictionary.", arg))?;
            // A YAML document's numbers are read by the YAML parser, which keeps no text.
            let texts = match doc_type {
                openjd_model::template::parse::DocumentType::Json => {
                    Some(json_value_texts(&content)?)
                }
                openjd_model::template::parse::DocumentType::Yaml => None,
            };
            for (k, v) in value.as_object().unwrap() {
                let text = texts.as_ref().and_then(|t| t.get(k)).map(|r| r.get());
                params.insert(
                    k.clone(),
                    json_val_to_expr(v, text, float_params.contains(k)),
                );
            }
        } else if arg.starts_with('{') && arg.ends_with('}') {
            let value: serde_json::Value = serde_json::from_str(arg)
                .map_err(|_| format!("Job parameter string ('{arg}') not formatted correctly. It must be key=value pairs, inline JSON, or a path to a JSON or YAML document prefixed with 'file://'."))?;
            if let Some(obj) = value.as_object() {
                let texts = json_value_texts(arg)?;
                for (k, v) in obj {
                    let text = texts.get(k).map(|r| r.get());
                    params.insert(
                        k.clone(),
                        json_val_to_expr(v, text, float_params.contains(k)),
                    );
                }
            } else {
                return Err(format!("Job parameter ('{arg}') must contain a dictionary mapping job parameters to their value.").into());
            }
        } else if let Some((key, value)) = arg.split_once('=') {
            params.insert(
                key.to_string(),
                openjd_expr::ExprValue::String(value.to_string()),
            );
        } else {
            return Err(format!("Job parameter string ('{arg}') not formatted correctly. It must be key=value pairs, inline JSON, or a path to a JSON or YAML document prefixed with 'file://'.").into());
        }
    }
    Ok(params)
}

/// The names of the FLOAT job parameters `job_template` and
/// `environment_templates` define, for [`parse_cli_parameters`].
pub fn float_parameter_names(
    job_template: &openjd_model::template::JobTemplate,
    environment_templates: &[openjd_model::template::EnvironmentTemplate],
) -> HashSet<String> {
    let env_params = environment_templates
        .iter()
        .filter_map(|et| et.parameter_definitions.as_deref())
        .flatten();
    job_template
        .parameter_definitions_list()
        .iter()
        .chain(env_params)
        .filter(|p| p.job_param_type() == openjd_model::types::JobParameterType::Float)
        .map(|p| p.name().to_string())
        .collect()
}

/// The text each value of the JSON object `document` was written with, by key, for
/// [`json_val_to_expr`]. A key given twice has its last value, as in the
/// `serde_json::Value` the caller parsed `document` into; that parse succeeded, so this
/// one fails only on a parser defect, which is reported rather than ignored.
fn json_value_texts(
    document: &str,
) -> Result<HashMap<String, &serde_json::value::RawValue>, Box<dyn std::error::Error>> {
    serde_json::from_str(document)
        .map_err(|e| format!("Cannot read the text of the job parameter values: {e}").into())
}

/// A parameter value from a JSON or YAML document. `text` is the JSON text the
/// value was written with, for a JSON document; a YAML document has none.
/// `float_param` says the parameter is a FLOAT.
///
/// A FLOAT given as a number has no spelling, so it is written the way a
/// computed float is, as CPython's `repr` writes it (Expression Language
/// §1.3.4): the number `2` is `2.0`. Here:
///
/// - Any number given to a FLOAT is a float value with no spelling, whatever
///   its size.
/// - Otherwise, an integer written in a JSON document is its digits as Python's
///   `str(int)` writes them, so a STRING keeps them and an INT reads them, or
///   quotes them in an error: `-0` is `0`, and an integer below `i64::MIN` or
///   above `u64::MAX` keeps its digits although serde_json reads it as a float.
///   (A number too large for an `f64` never gets here: serde_json refuses the
///   document that holds it.)
/// - Otherwise, a number serde_json reads as a float is its text as Python
///   writes it (`repr(float)`, which is also `str(float)`): `format_float`'s
///   text, but `-0.0` for negative zero. An INT or BOOL reads that text, so
///   `3.0` is refused, as `-p I=3.0` is. In a YAML
///   document that includes an integer below `i64::MIN` or above `u64::MAX`,
///   which the YAML parser reads as a float and keeps no text for.
/// - Otherwise, an integer is its digits.
///
/// A list is its JSON text: as written, for a JSON document, so the model
/// reads each number item from the text it was written with; as serde_json
/// writes the parsed list, for a YAML document. Anything else is passed as its
/// JSON text as serde_json writes it.
fn json_val_to_expr(
    v: &serde_json::Value,
    text: Option<&str>,
    float_param: bool,
) -> openjd_expr::ExprValue {
    use openjd_expr::ExprValue;
    match v {
        serde_json::Value::String(s) => ExprValue::String(s.clone()),
        serde_json::Value::Number(n) => {
            let float = n
                .as_f64()
                .and_then(|f| openjd_expr::value::Float64::new(f).ok());
            match (float, text.and_then(python_int_text)) {
                (Some(f), _) if float_param => ExprValue::Float(f),
                (_, Some(digits)) => ExprValue::String(digits),
                (Some(f), None) if n.is_f64() => ExprValue::String(python_float_text(f.value(), n)),
                _ => ExprValue::String(n.to_string()),
            }
        }
        serde_json::Value::Array(_) => {
            ExprValue::String(text.map_or_else(|| v.to_string(), str::to_string))
        }
        other => ExprValue::String(other.to_string()),
    }
}

/// The JSON number `text` as Python's `str(int)` writes it, or `None` when `text`
/// has a fraction or an exponent. JSON writes an integer with no leading zeros
/// and no `+`, so its digits are Python's, except that `-0` is `0`. The fuzz
/// target `cli_args` (`json_numbers` in `fuzz/src/targets/cli.rs`) checks the
/// same rule on what [`parse_cli_parameters`] returns.
fn python_int_text(text: &str) -> Option<String> {
    let digits = text.strip_prefix('-').unwrap_or(text);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(if digits == "0" { "0" } else { text }.to_string())
}

/// `f`, read from the JSON number `n`, as Python's `repr(float)` writes it.
/// `f` has passed `Float64::new`, which drops the sign of zero, so the sign
/// is read from `n`.
fn python_float_text(f: f64, n: &serde_json::Number) -> String {
    if f == 0.0 && n.as_f64().is_some_and(f64::is_sign_negative) {
        "-0.0".to_string()
    } else {
        openjd_expr::value::format_float(f)
    }
}

/// Parse `--task-param` arguments into a single task parameter set, in the order given.
pub fn parse_task_params(args: &[String]) -> Result<TaskParamArgs, Box<dyn std::error::Error>> {
    let mut params = TaskParamArgs::new();
    let mut errors = Vec::new();
    for arg in args {
        let arg = arg.trim();
        if let Some((name, value)) = arg.split_once('=') {
            if !name.is_empty() && !value.is_empty() {
                if params.contains_key(name) {
                    errors.push(format!(
                        "Task parameter '{name}' has been defined more than once."
                    ));
                } else {
                    params.insert(name.to_string(), value.to_string());
                }
            } else {
                errors.push(format!(
                    "Task parameter '{arg}' defined incorrectly. Expected '<NAME>=<VALUE>' format."
                ));
            }
        } else {
            errors.push(format!(
                "Task parameter '{arg}' defined incorrectly. Expected '<NAME>=<VALUE>' format."
            ));
        }
    }
    if !errors.is_empty() {
        let msg = errors
            .iter()
            .map(|e| format!("\n - {e}"))
            .collect::<String>();
        return Err(format!("Found the following errors collecting Task parameters:{msg}").into());
    }
    Ok(params)
}

/// The keys of each map in a list of maps, in document order.
///
/// `serde_json::Value` keeps an object's keys in sorted order, so `parse_tasks_arg` reads
/// the document a second time into this to recover the order given. A key given twice
/// keeps its first position.
struct TaskKeyOrder(Vec<Vec<String>>);

impl<'de> serde::Deserialize<'de> for TaskKeyOrder {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Keys(Vec<String>);
        impl<'de> serde::Deserialize<'de> for Keys {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                struct V;
                impl<'de> serde::de::Visitor<'de> for V {
                    type Value = Keys;
                    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                        f.write_str("a map")
                    }
                    fn visit_map<A: serde::de::MapAccess<'de>>(
                        self,
                        mut map: A,
                    ) -> Result<Keys, A::Error> {
                        // An IndexSet keeps the first position of a key given twice,
                        // in O(1) per key.
                        let mut keys = indexmap::IndexSet::new();
                        while let Some(k) = map.next_key::<String>()? {
                            map.next_value::<serde::de::IgnoredAny>()?;
                            keys.insert(k);
                        }
                        Ok(Keys(keys.into_iter().collect()))
                    }
                }
                d.deserialize_map(V)
            }
        }
        let lists = Vec::<Keys>::deserialize(deserializer)?;
        Ok(TaskKeyOrder(lists.into_iter().map(|k| k.0).collect()))
    }
}

/// Parse `--tasks` argument into a list of task parameter sets, each in the order its
/// map gives the names.
pub fn parse_tasks_arg(arg: &str) -> Result<Vec<TaskParamArgs>, Box<dyn std::error::Error>> {
    const NOT_A_LIST_OF_MAPS: &str =
        "--tasks argument must be a list of maps from string to string when decoded.";
    let arg = arg.trim();
    let (raw, key_order): (serde_json::Value, Result<TaskKeyOrder, String>) = if arg
        .starts_with("file://")
    {
        let path = std::path::Path::new(arg.trim_start_matches("file://"));
        let content = read_input_file_with(
            path,
            Some(MAX_FILE_INPUT_SIZE),
            || format!("Provided tasks file '{}' does not exist.", path.display()),
            || format!("Cannot read tasks file '{}'", path.display()),
        )?;
        if crate::common::document_type(path) == openjd_model::template::parse::DocumentType::Json {
            (
                serde_json::from_str(&content)?,
                serde_json::from_str(&content).map_err(|e| e.to_string()),
            )
        } else {
            // Preserve non-finite scalars for downstream task-parameter validation.
            let options = serde_saphyr::options! {
                strict_booleans: true,
                non_finite_float_policy: serde_saphyr::NonFiniteFloatPolicy::AsString,
            };
            let v: serde_json::Value =
                serde_saphyr::from_str_with_options(&content, options.clone())?;
            (
                v,
                serde_saphyr::from_str_with_options(&content, options).map_err(|e| e.to_string()),
            )
        }
    } else {
        (
                serde_json::from_str(arg)
                    .map_err(|_| "--tasks argument must be a JSON encoded list of maps or a string with the file:// prefix.")?,
                serde_json::from_str(arg).map_err(|e| e.to_string()),
            )
    };

    let arr = raw.as_array().ok_or(NOT_A_LIST_OF_MAPS)?;
    let mut sets = Vec::new();
    for item in arr {
        let obj = item.as_object().ok_or(NOT_A_LIST_OF_MAPS)?;
        let mut map = std::collections::BTreeMap::new();
        for (k, v) in obj {
            let s = match v {
                serde_json::Value::String(s) => s.clone(),
                serde_json::Value::Number(n) => n.to_string(),
                _ => return Err(NOT_A_LIST_OF_MAPS.into()),
            };
            map.insert(k.clone(), s);
        }
        sets.push(map);
    }
    // The document parsed as a list of maps above, so it parses as one here; a failure
    // would be a parser defect, and is reported rather than ignored.
    let key_order = key_order
        .map_err(|e| format!("Cannot read the order of the --tasks parameter names: {e}"))?;
    if key_order.0.len() != sets.len() {
        return Err("Cannot read the order of the --tasks parameter names.".into());
    }
    let mut result = Vec::with_capacity(sets.len());
    for (mut map, keys) in sets.into_iter().zip(key_order.0) {
        let mut ordered = TaskParamArgs::with_capacity(map.len());
        for k in keys {
            if let Some(v) = map.remove(&k) {
                ordered.insert(k, v);
            }
        }
        if !map.is_empty() {
            return Err("Cannot read the order of the --tasks parameter names.".into());
        }
        result.push(ordered);
    }
    Ok(result)
}

/// Coerce string task parameter values to the types declared in the parameter space.
///
/// Names that the space does not define are reported first, in byte-wise name order,
/// then names it defines that `params` lacks, in definition order. When every name
/// matches, the values are coerced in definition order and the first that fails is
/// reported. The returned set lists the values in `params`'s order, the order given.
pub fn coerce_task_params(
    params: &TaskParamArgs,
    space: &openjd_model::job::StepParameterSpace,
) -> Result<openjd_model::types::TaskParameterSet, Box<dyn std::error::Error>> {
    use openjd_model::job::TaskParameter;
    use openjd_model::types::{TaskParameterType, TaskParameterValue};

    let mut result = openjd_model::types::TaskParameterSet::new();
    let mut errors = Vec::new();

    let mut unknown: Vec<&String> = params
        .keys()
        .filter(|name| !space.task_parameter_definitions.contains_key(*name))
        .collect();
    unknown.sort_unstable();
    for name in unknown {
        errors.push(format!("Unknown task parameter '{name}'."));
    }
    for name in space.task_parameter_definitions.keys() {
        if !params.contains_key(name) {
            errors.push(format!("Missing task parameter '{name}'."));
        }
    }
    if !errors.is_empty() {
        return Err(errors.join("\n").into());
    }

    for (name, tp) in &space.task_parameter_definitions {
        // Present: every defined name was checked to be in `params` above.
        let value = &params[name];
        let (param_type, expr_value) = match tp {
            // INT and FLOAT values are numeric strings: white space around
            // the number is ignored, as in a template (Template Schemas §7.5).
            TaskParameter::Int { .. } => {
                let v: i64 = value
                    .trim()
                    .parse()
                    .map_err(|_| format!("Task parameter '{name}': expected INT, got '{value}'"))?;
                (TaskParameterType::Int, openjd_expr::ExprValue::Int(v))
            }
            TaskParameter::Float { .. } => {
                let v: f64 = value.trim().parse().map_err(|_| {
                    format!("Task parameter '{name}': expected FLOAT, got '{value}'")
                })?;
                if !v.is_finite() {
                    return Err(format!(
                        "Task parameter '{name}': value must be finite, got '{value}'"
                    )
                    .into());
                }
                let float = openjd_expr::value::Float64::new(v).map_err(|e| {
                    format!("Task parameter '{name}': invalid float '{value}': {e}")
                })?;
                (
                    TaskParameterType::Float,
                    openjd_expr::ExprValue::Float(float),
                )
            }
            TaskParameter::String { .. } => (
                TaskParameterType::String,
                openjd_expr::ExprValue::String(value.clone()),
            ),
            TaskParameter::Path { .. } => (
                TaskParameterType::Path,
                openjd_expr::ExprValue::new_path(value.clone(), openjd_expr::PathFormat::host()),
            ),
            TaskParameter::ChunkInt { chunks, .. } => {
                let r: openjd_expr::RangeExpr =
                    value.parse().map_err(|e: openjd_expr::ExpressionError| {
                        format!("Task parameter '{name}': invalid range expression '{value}': {e}")
                    })?;
                // A CONTIGUOUS chunk is always written <N>-<M>, even with one
                // or two values (Template Schemas §3.4.1.5), as the chunks the
                // model builds are.
                let contiguous =
                    chunks.range_constraint == openjd_model::template::RangeConstraint::Contiguous;
                let r = r.with_contiguous(contiguous);
                (
                    TaskParameterType::ChunkInt,
                    openjd_expr::ExprValue::RangeExpr(r),
                )
            }
        };
        result.insert(
            name.clone(),
            TaskParameterValue {
                param_type,
                value: expr_value,
            },
        );
    }
    // In the order given.
    Ok(params
        .keys()
        .filter_map(|name| result.swap_remove_entry(name))
        .collect())
}

/// Load path mapping rules from a file or inline JSON string.
pub fn load_path_mapping_rules(
    path: &Option<String>,
) -> Result<Vec<PathMappingRule>, Box<dyn std::error::Error>> {
    let Some(path_str) = path else {
        return Ok(Vec::new());
    };
    let path_str = path_str.trim();

    let content = if path_str.starts_with("file://") {
        let file_path = std::path::Path::new(path_str.trim_start_matches("file://"));
        read_input_file_with(
            file_path,
            Some(MAX_FILE_INPUT_SIZE),
            || {
                format!(
                    "Path mapping rules file '{}' does not exist.",
                    file_path.display()
                )
            },
            || {
                format!(
                    "Cannot read path mapping rules file '{}'",
                    file_path.display()
                )
            },
        )?
    } else {
        path_str.to_string()
    };

    let doc: serde_json::Value = serde_json::from_str(&content)
        .map_err(|e| format!("Path mapping rules must be valid JSON: {e}"))?;

    if !doc.is_object() {
        return Err(
            "Path mapping rules must be an object with 'version' and 'path_mapping_rules' fields"
                .into(),
        );
    }
    match doc.get("version").and_then(|v| v.as_str()) {
        Some("pathmapping-1.0") => {}
        _ => {
            return Err(
                "Path mapping rules must have a 'version' value of 'pathmapping-1.0'".into(),
            )
        }
    }
    let rules = doc
        .get("path_mapping_rules")
        .and_then(|v| v.as_array())
        .ok_or("Path mapping rules must contain a list named 'path_mapping_rules'")?;
    let rules: Vec<PathMappingRule> = rules
        .iter()
        .map(|r| serde_json::from_value(r.clone()))
        .collect::<Result<_, _>>()?;
    // Reject an invalid rule here (a relative source path, a path over
    // MAX_PATH_LEN, or a trie over the default size limit), naming the
    // rule, rather than when the session starts.
    openjd_sessions::path_mapping::PathMapper::new(rules.clone())
        .map_err(|e| format!("Invalid path mapping rules: {e}"))?;
    Ok(rules)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn tasks_keep_each_map_in_the_order_given() {
        // A key given twice keeps its first position and its last value, as a Python
        // dict built from the same JSON does.
        let names = |tasks: &[TaskParamArgs]| -> Vec<Vec<(String, String)>> {
            tasks
                .iter()
                .map(|t| t.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
                .collect()
        };
        let pair = |k: &str, v: &str| (k.to_string(), v.to_string());
        let tasks =
            parse_tasks_arg(r#"[{"Z": "1", "A": 2, "M": "3", "A": "4"}, {"B": "5", "A": "6"}]"#)
                .unwrap();
        assert_eq!(
            names(&tasks),
            [
                vec![pair("Z", "1"), pair("A", "4"), pair("M", "3")],
                vec![pair("B", "5"), pair("A", "6")],
            ]
        );
        let mut file = tempfile::NamedTempFile::with_suffix(".yaml").unwrap();
        write!(file, "- Z: 1\n  A: a\n  M: m\n").unwrap();
        let arg = format!("file://{}", file.path().display());
        assert_eq!(
            names(&parse_tasks_arg(&arg).unwrap()),
            [vec![pair("Z", "1"), pair("A", "a"), pair("M", "m")]]
        );
        let mut file = tempfile::NamedTempFile::with_suffix(".json").unwrap();
        write!(file, r#"[{{"Z": "1", "A": "a"}}]"#).unwrap();
        let arg = format!("file://{}", file.path().display());
        assert_eq!(
            names(&parse_tasks_arg(&arg).unwrap()),
            [vec![pair("Z", "1"), pair("A", "a")]]
        );
    }

    #[test]
    fn task_params_keep_the_order_given() {
        let params = parse_task_params(&["Z=1".to_string(), "A=2".to_string()]).unwrap();
        assert_eq!(params.keys().collect::<Vec<_>>(), ["Z", "A"]);
    }

    #[test]
    fn yaml_tasks_preserve_boolean_shorthands_as_strings() {
        let mut file = tempfile::NamedTempFile::with_suffix(".yaml").unwrap();
        for value in ["yes", "no", "on", "off", "y", "n"] {
            writeln!(file, "- Value: {value}").unwrap();
        }
        let arg = format!("file://{}", file.path().display());

        let tasks = parse_tasks_arg(&arg).unwrap();

        assert_eq!(tasks.len(), 6);
        for (task, expected) in tasks.iter().zip(["yes", "no", "on", "off", "y", "n"]) {
            assert_eq!(task["Value"], expected);
        }
    }

    #[test]
    fn yaml_tasks_keep_wrong_case_core_scalars_as_strings() {
        // YAML 1.2 Core resolves only lowercase, capitalized and uppercase
        // spellings of true, false, null and the non-finite floats. Any
        // other casing is a string, as in the Python implementation.
        let values = ["tRUE", "FAlse", "NUlL", ".NAn", "-.iNF"];
        let mut file = tempfile::NamedTempFile::with_suffix(".yaml").unwrap();
        for value in values {
            writeln!(file, "- Value: {value}").unwrap();
        }
        let arg = format!("file://{}", file.path().display());

        let tasks = parse_tasks_arg(&arg).unwrap();

        assert_eq!(tasks.len(), values.len());
        for (task, expected) in tasks.iter().zip(values) {
            assert_eq!(task["Value"], expected);
        }
    }

    #[test]
    fn yaml_tasks_reject_core_tag_with_wrong_case_value() {
        // An explicit `!!bool` or `!!float` tag only accepts that type's
        // YAML 1.2 Core spellings, so the tasks file is not valid YAML.
        for (value, expected) in [
            (
                "!!bool tRUE",
                "error: line 1 column 17: invalid boolean (strict mode expects true/false)\n \
                 --> <input>:1:17\n  |\n1 | - Value: !!bool tRUE\n  |                 ^ \
                 invalid boolean (strict mode expects true/false)",
            ),
            (
                "!!float .NAn",
                "error: line 1 column 18: invalid floating point\n --> <input>:1:18\n  |\n1 \
                 | - Value: !!float .NAn\n  |                  ^ invalid floating point",
            ),
        ] {
            let mut file = tempfile::NamedTempFile::with_suffix(".yaml").unwrap();
            writeln!(file, "- Value: {value}").unwrap();
            let arg = format!("file://{}", file.path().display());

            let err = parse_tasks_arg(&arg).unwrap_err();

            assert_eq!(err.to_string(), expected, "{value}");
        }
    }

    #[test]
    fn yaml_tasks_keep_non_finite_floats_as_strings() {
        // Task parameter values are strings, so YAML's non-finite float
        // spellings must reach validation as text rather than be rejected
        // by the YAML parser or lost as JSON null.
        let mut file = tempfile::NamedTempFile::with_suffix(".yaml").unwrap();
        for value in [".nan", ".inf", "-.inf"] {
            writeln!(file, "- Value: {value}").unwrap();
        }
        let arg = format!("file://{}", file.path().display());

        let tasks = parse_tasks_arg(&arg).unwrap();

        assert_eq!(tasks.len(), 3);
        for (task, expected) in tasks.iter().zip([".nan", ".inf", "-.inf"]) {
            assert_eq!(task["Value"], expected);
        }
    }
}
