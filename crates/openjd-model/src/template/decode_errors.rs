// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Pass 3 (typed deserialization) error reporting: the model path of a
//! serde failure, and a hint for a property the `SERVICE` extension renamed
//! or removed while RFC 0009 was drafted.
//!
//! `serde` reports an `unknown field`, `missing field` or `invalid type`
//! with no record of *where* in the document it was. The decode functions
//! deserialize through [`serde_path_to_error`], which tracks the path, and
//! this module writes the path before the message as model validation
//! errors write paths — `steps[0] -> stepServices`, `services[0] ->
//! healthCheck`. The serde message is kept verbatim; a hint, when one
//! applies, follows it on the same line. A `<ServiceHealthCheck>` reports
//! an error in a field's value at the health check, with the field before
//! the message, and the field is moved into the path here.
//!
//! The hints cover the property names that earlier drafts of RFC 0009 used
//! and that a template written against them still carries:
//!
//! | written | use instead |
//! |---|---|
//! | `jobServices` (root) | `services`, with `service: <name>` on each Step |
//! | `stepServices` (a Step) | the top-level `services`, with `service: <name>` on the Step |
//! | `serviceEnvironments` (root) | removed; `onEnter`, or a Job Environment the Service requests with an `environment:` entry |
//! | `runScope` (an `<Environment>`) | removed; RFC 0010's `activation`, `enableIf`, and `environment:` entries decide which Sessions enter it |
//! | `externalServices` (Environment Template root) | a Job Template property; an Environment Template provides Services in `services` |
//! | `readinessCheck` (a Service) | `healthCheck` |
//! | `onReadinessCheck` (`<ServiceActions>`) | `onHealthCheck` |
//! | `onWrapServiceReadinessCheck` (`<EnvironmentActions>`) | `onWrapServiceHealthCheck` |
//! | `timeoutSeconds`, `readyTimeoutSeconds` (a health check) | `readinessTimeoutSeconds` |
//! | `intervalSeconds` (a health check) | `readinessIntervalSeconds` before READY, `healthIntervalSeconds` after |
//! | `readinessIntervalSeconds` on a `STDOUT` check | does not apply: the ready line arrives when it arrives |
//! | `ports` missing from a Service | a Service declares at least one port |

use crate::error::{path_to_string, PathElement};

/// The text of a typed-deserialization failure at `path` (as
/// [`serde_path_to_error`] tracked it, and for a health check's field value
/// with the field added): `<path>: <message>`, or the message alone at the
/// top level of the document, with any applicable hint appended.
pub(crate) fn located_message(path: &serde_path_to_error::Path, message: &str) -> String {
    let mut path = model_path(path);
    let message = health_check_field(&mut path, message);
    let message = match hint(&path, message) {
        Some(hint) => format!("{message}. {hint}"),
        None => message.to_string(),
    };
    if path.is_empty() {
        message
    } else {
        format!("{}: {message}", path_to_string(&path))
    }
}

/// A `<ServiceHealthCheck>` reads every field's value before it reports an
/// error in one, so the error is raised at `healthCheck` with the field
/// before the message
/// ([`health_check_field_error`](crate::template::service::health_check_field_error)).
/// Move that field into `path`, so the error is located as any other
/// field's is (`healthCheck -> readinessTimeoutSeconds`), and return the
/// rest of the message; `ports[i]: ` adds the entry's index too. Any other
/// message is returned unchanged.
fn health_check_field<'m>(path: &mut Vec<PathElement>, message: &'m str) -> &'m str {
    if !within_health_check_owner(path, 1, Some("healthCheck")) {
        return message;
    }
    for field in crate::template::service::HEALTH_CHECK_FIELDS {
        let Some(rest) = message.strip_prefix(field) else {
            continue;
        };
        // `ports[i]: ` names an entry of `ports`.
        let (index, rest) = match rest.strip_prefix('[').and_then(|r| r.split_once(']')) {
            Some((digits, rest)) if field == "ports" => match digits.parse::<usize>() {
                Ok(i) => (Some(i), rest),
                Err(_) => continue,
            },
            _ => (None, rest),
        };
        if let Some(rest) = rest.strip_prefix(": ") {
            path.push(PathElement::Field(field.to_string()));
            path.extend(index.map(PathElement::Index));
            return rest;
        }
    }
    message
}

/// The [`PathElement`] form of a serde path. A map key and a struct field
/// are both fields; a sequence index is an index; the `Unknown` segment a
/// deserializer emits when it cannot say is dropped. The segments of a
/// serde path are `Map { key }`, `Seq { index }`, `Enum { variant }` and
/// `Unknown`; an enum variant does not appear in a document path.
fn model_path(path: &serde_path_to_error::Path) -> Vec<PathElement> {
    use serde_path_to_error::Segment;
    path.iter()
        .filter_map(|seg| match seg {
            Segment::Map { key } => Some(PathElement::Field(key.clone())),
            Segment::Seq { index } => Some(PathElement::Index(*index)),
            Segment::Enum { .. } | Segment::Unknown => None,
        })
        .collect()
}

/// The field a `unknown field \`X\`` or `missing field \`X\`` message names.
fn named_field(message: &str) -> Option<(&'static str, &str)> {
    for kind in ["unknown field", "missing field"] {
        if let Some(rest) = message.strip_prefix(kind) {
            let rest = rest.strip_prefix(" `")?;
            let end = rest.find('`')?;
            return Some((kind, &rest[..end]));
        }
    }
    None
}

/// True when `path` ends inside a `<Service>` — `services[k]` of either
/// template root — at `depth` levels below the Service (0: the Service's
/// own fields; 1: a field of one of its properties).
fn within_service(path: &[PathElement], depth: usize, property: Option<&str>) -> bool {
    let n = path.len();
    if n < 2 + depth {
        return false;
    }
    let base = &path[..n - depth];
    let [.., PathElement::Field(list), PathElement::Index(_)] = base else {
        return false;
    };
    if list != "services" {
        return false;
    }
    match property {
        Some(property) => matches!(&path[n - depth], PathElement::Field(f) if f == property),
        None => true,
    }
}

/// [`within_service`], or inside an Environment, whose `healthCheck` (a
/// daemon's, with `ENV_DAEMON`) is the same `<ServiceHealthCheck>` (RFC
/// 0014, Template Schemas §4 item 13): `jobEnvironments[k]`,
/// `steps[i] -> stepEnvironments[k]`, or an Environment Template's
/// `environment`. Only the path's shape is checked; the extension is
/// checked after decode, as it is for a Service. Used only for the health
/// check's error locations and rename hints, so that a daemon's read as a
/// Service's do.
fn within_health_check_owner(path: &[PathElement], depth: usize, property: Option<&str>) -> bool {
    if within_service(path, depth, property) {
        return true;
    }
    let n = path.len();
    if n < 1 + depth {
        return false;
    }
    let base = &path[..n - depth];
    let owner = match base {
        [PathElement::Field(env)] => env == "environment",
        [.., PathElement::Field(list), PathElement::Index(_)] => {
            list == "jobEnvironments" || list == "stepEnvironments"
        }
        _ => false,
    };
    owner
        && match property {
            Some(property) => matches!(&path[n - depth], PathElement::Field(f) if f == property),
            None => true,
        }
}

/// The rename hint for the serde failure `message` at `path`, if any.
fn hint(path: &[PathElement], message: &str) -> Option<String> {
    let last_field = path.iter().rev().find_map(|e| match e {
        PathElement::Field(f) => Some(f.as_str()),
        PathElement::Index(_) => None,
    });
    let (kind, field) = named_field(message)?;
    if kind == "missing field" {
        // `missing field` is reported on the struct, so the path ends at
        // the Service itself.
        if field == "ports" && within_service(path, 0, None) {
            return Some(
                "A Service declares at least one port in 'ports'; a port-less background \
                 process is not a Service."
                    .to_string(),
            );
        }
        return None;
    }
    // An unknown field of a struct is reported at `…-> <field>`; of an
    // internally tagged enum (`healthCheck`) at the enum's own path.
    let in_health_check = within_health_check_owner(path, 1, Some("healthCheck"))
        || (last_field == Some("healthCheck") && within_health_check_owner(path, 0, None))
        || (last_field == Some(field) && within_health_check_owner(path, 2, Some("healthCheck")));
    let at_root = path.len() == 1;
    let on_step = matches!(path, [PathElement::Field(f), PathElement::Index(_), PathElement::Field(g)] if f == "steps" && g == field);
    let on_service = within_service(path, 1, Some(field));
    // `jobEnvironments[i] -> F`, `steps[i] -> stepEnvironments[j] -> F`,
    // or an Environment Template's `environment -> F`.
    let on_environment = match path {
        [.., PathElement::Field(list), PathElement::Index(_), PathElement::Field(f)] => {
            f == field && (list == "jobEnvironments" || list == "stepEnvironments")
        }
        [PathElement::Field(env), PathElement::Field(f)] => env == "environment" && f == field,
        _ => false,
    };
    let in_actions = last_field == Some(field)
        && path
            .iter()
            .any(|e| matches!(e, PathElement::Field(f) if f == "actions"));
    let text = match field {
        "jobServices" if at_root => {
            "'jobServices' is not a property; declare Services in 'services' and put each Step \
             in a Service's scope with 'service: <name>' in the Step's dependencies."
        }
        "stepServices" if on_step => {
            "'stepServices' is not a property; move the Service to the top-level 'services' list \
             and add 'service: <name>' to this Step's dependencies."
        }
        // Only the Environment Template root rejects it; a Job Template's
        // is a known field.
        "externalServices" if at_root => {
            "'externalServices' is a Job Template property; an Environment Template declares the \
             Services it provides in 'services'."
        }
        "serviceEnvironments" if at_root => {
            "'serviceEnvironments' is not a property; a Service sets up its own host in \
             'onEnter', or requests a Job Environment with an 'environment:' entry in its \
             dependencies, as a Step does."
        }
        "runScope" if on_environment => {
            "'runScope' is not a property; an Environment's 'activation' (ALWAYS, \
             BY_DEFAULT, or ON_REQUEST) and 'enableIf' (ENV_PARAMS), and the 'environment:' \
             entries of the Steps and Services that request it, decide which Sessions enter it \
             (RFC 0009)."
        }
        "readinessCheck" if on_service => {
            "'readinessCheck' is not a property; the health check is 'healthCheck'."
        }
        "onReadinessCheck" if in_actions => {
            "'onReadinessCheck' is not a property; the health check action is 'onHealthCheck'."
        }
        "onWrapServiceReadinessCheck" if in_actions => {
            "'onWrapServiceReadinessCheck' is not a property; the hook is \
             'onWrapServiceHealthCheck'."
        }
        "timeoutSeconds" | "readyTimeoutSeconds" if in_health_check => {
            return Some(format!(
                "'{field}' is not a property of a health check; the time allowed to become READY \
                 is 'readinessTimeoutSeconds'."
            ));
        }
        "intervalSeconds" if in_health_check => {
            "'intervalSeconds' is not a property of a health check; use \
             'readinessIntervalSeconds' for probes before READY and 'healthIntervalSeconds' for \
             probes after."
        }
        "readinessIntervalSeconds" if in_health_check => {
            "'readinessIntervalSeconds' does not apply to a STDOUT health check: the ready line \
             arrives when it arrives."
        }
        _ => return None,
    };
    Some(text.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(fields: &[&str]) -> Vec<PathElement> {
        fields
            .iter()
            .map(|f| match f.parse::<usize>() {
                Ok(i) => PathElement::Index(i),
                Err(_) => PathElement::Field(f.to_string()),
            })
            .collect()
    }

    /// Only a message at a Service's or an Environment's `healthCheck` that
    /// starts with one of its fields has the field moved into the path.
    #[test]
    fn health_check_field_moves_only_at_a_health_check() {
        let mut path = p(&["services", "0", "healthCheck"]);
        assert_eq!(
            health_check_field(
                &mut path,
                "ports: invalid type: integer `5`, expected a sequence"
            ),
            "invalid type: integer `5`, expected a sequence"
        );
        assert_eq!(path, p(&["services", "0", "healthCheck", "ports"]));
        for field in crate::template::service::HEALTH_CHECK_FIELDS {
            let mut path = p(&["services", "1", "healthCheck"]);
            assert_eq!(health_check_field(&mut path, &format!("{field}: x")), "x");
            assert_eq!(path, p(&["services", "1", "healthCheck", field]));
        }
        let mut path = p(&["services", "0", "healthCheck"]);
        assert_eq!(health_check_field(&mut path, "ports[12]: x"), "x");
        assert_eq!(path, p(&["services", "0", "healthCheck", "ports", "12"]));
        // An Environment's daemon (ENV_DAEMON) has the same health check.
        for owner in [
            &["jobEnvironments", "2"][..],
            &["steps", "0", "stepEnvironments", "1"][..],
            &["environment"][..],
        ] {
            let mut path = p(owner);
            path.push(PathElement::Field("healthCheck".to_string()));
            let mut moved = path.clone();
            assert_eq!(health_check_field(&mut moved, "failureThreshold: x"), "x");
            path.push(PathElement::Field("failureThreshold".to_string()));
            assert_eq!(moved, path);
        }
        for (path, message) in [
            // An index only on `ports`, and only a number.
            (
                p(&["services", "0", "healthCheck"]),
                "failureThreshold[1]: x",
            ),
            (p(&["services", "0", "healthCheck"]), "ports[a]: x"),
            (p(&["services", "0", "healthCheck"]), "ports[1] x"),
            (p(&["services", "0", "healthCheck"]), "ports[1: x"),
            // Not a field of a health check, or no separator.
            (p(&["services", "0", "healthCheck"]), "type: x"),
            (p(&["services", "0", "healthCheck"]), "ports x"),
            (
                p(&["services", "0", "healthCheck"]),
                "unknown field `ports`",
            ),
            // Not at a Service's or an Environment's health check.
            (p(&["steps", "0", "healthCheck"]), "ports: x"),
            (p(&["parameterDefinitions", "0", "healthCheck"]), "ports: x"),
            (
                p(&[
                    "steps",
                    "0",
                    "dependencies",
                    "0",
                    "environment",
                    "healthCheck",
                ]),
                "ports: x",
            ),
            (
                p(&["jobEnvironments", "0", "variables", "healthCheck"]),
                "ports: x",
            ),
            (p(&["services", "0", "ports"]), "ports: x"),
            (p(&["services", "0", "healthCheck", "ports"]), "ports: x"),
        ] {
            let mut moved = path.clone();
            assert_eq!(health_check_field(&mut moved, message), message);
            assert_eq!(moved, path);
        }
    }

    #[test]
    fn named_field_parses_both_kinds() {
        assert_eq!(
            named_field("unknown field `x`, expected one of `a`"),
            Some(("unknown field", "x"))
        );
        assert_eq!(
            named_field("missing field `ports`"),
            Some(("missing field", "ports"))
        );
        assert_eq!(named_field("invalid type: map, expected a string"), None);
    }

    #[test]
    fn hints_apply_only_at_their_sites() {
        let unknown = |f: &str| format!("unknown field `{f}`, expected one of `a`");
        assert!(hint(&p(&["jobServices"]), &unknown("jobServices")).is_some());
        assert!(hint(&p(&["steps", "0", "jobServices"]), &unknown("jobServices")).is_none());
        assert!(hint(
            &p(&["steps", "0", "stepServices"]),
            &unknown("stepServices")
        )
        .is_some());
        assert!(hint(
            &p(&["services", "0", "readinessCheck"]),
            &unknown("readinessCheck")
        )
        .is_some());
        assert!(hint(
            &p(&["steps", "0", "readinessCheck"]),
            &unknown("readinessCheck")
        )
        .is_none());
        // The tagged enum reports at the enum's path…
        assert!(hint(
            &p(&["services", "0", "healthCheck"]),
            &unknown("timeoutSeconds")
        )
        .is_some());
        assert!(hint(
            &p(&["services", "0", "healthCheck"]),
            &unknown("intervalSeconds")
        )
        .is_some());
        // …and a plain struct at the field's.
        assert!(hint(
            &p(&["services", "0", "healthCheck", "readyTimeoutSeconds"]),
            &unknown("readyTimeoutSeconds")
        )
        .is_some());
        assert!(hint(
            &p(&["steps", "0", "script", "actions", "onRun", "timeoutSeconds"]),
            &unknown("timeoutSeconds")
        )
        .is_none());
        assert!(hint(
            &p(&["services", "0", "script", "actions", "onReadinessCheck"]),
            &unknown("onReadinessCheck")
        )
        .is_some());
        assert!(hint(
            &p(&[
                "jobEnvironments",
                "0",
                "script",
                "actions",
                "onWrapServiceReadinessCheck"
            ]),
            &unknown("onWrapServiceReadinessCheck")
        )
        .is_some());
        assert!(hint(&p(&["services", "0"]), "missing field `ports`").is_some());
        assert!(hint(&p(&["externalServices", "0"]), "missing field `ports`").is_none());
        assert!(hint(&p(&["services", "0"]), "missing field `script`").is_none());
    }
}
