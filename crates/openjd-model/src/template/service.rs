// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Service types per spec §9 (`SERVICE` extension, RFC 0009).
//!
//! A Service is a long-lived process with named ports that a scheduler
//! starts before any Task of a Step in its *scope* is scheduled and keeps
//! running until no such Task remains. A Job Template declares its Services
//! in one `services` list; each Service's scope — the set of Steps whose
//! Tasks depend on it — is computed from the template's `Service.*`
//! references (§9.1, [`crate::template::service_scope`]). A Job Template
//! that reads an external Service's endpoint declares a
//! [`ServiceRequirement`] in `externalServices` (§9.8). The types here are
//! the unresolved template shapes; the `Service.*` format-string scope and
//! job creation of Services are implemented separately.

use super::actions::Action;
use super::constrained_strings::Description;
use super::environment::EmbeddedFile;
use super::host_requirements::HostRequirements;
use super::step::StepDependency;
use crate::format_string::FormatString;
use serde::Deserialize;
use std::collections::HashMap;

/// §9 `<Service>` — a long-lived process with named ports, available with
/// the `SERVICE` extension.
///
/// `name` is a `<ServiceName>` (§9.2): an identifier that is not `File`.
/// It is held as a plain `String` so that the identifier constraints are
/// reported with a field path by template validation rather than as a
/// serde error.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Service {
    /// §9.2 `<ServiceName>`: the first component of `Service.<name>.*`
    /// references. Unique within its list and, in a Job Template, distinct
    /// from every `externalServices` name.
    pub name: String,
    /// A description with no functional purpose, for UIs.
    pub description: Option<Description>,
    /// Expression bindings evaluated once at job creation (EXPR). Not in
    /// scope: `Session.*`, `Service.*`.
    #[serde(rename = "let")]
    pub let_bindings: Option<Vec<String>>,
    /// §9 item 4 — the Steps that must complete and the Services that must
    /// be READY before the Service is started, with the shape of a Step's
    /// `dependencies`. At least one element when given; a `dependsOn` names
    /// a Step of the same Job Template that is not in the Service's own
    /// scope. It may also hold `environment:` entries (`ENV_PARAMS`,
    /// Template Schemas §9 item 4), which request `ON_REQUEST` Job
    /// Environments for the Service's Sessions, decline `BY_DEFAULT` ones,
    /// and supply their parameters; their `parameters` and `enableIf` may
    /// not reference `Step.Name`. In an Environment Template's `services`
    /// they name the document's own `environment` or one of an
    /// Environment Template attached before it, and an enabled one of the
    /// latter gives `required: false` (§1.2 item 6 constraint 5).
    pub dependencies: Option<Vec<StepDependency>>,
    /// Requirements the service host must satisfy, as written. Independent
    /// of the `hostRequirements` of any Step whose Tasks use the Service; at
    /// job creation they are combined with those of every Environment the
    /// Service's Sessions enter (Template Schemas §9 item 5).
    pub host_requirements: Option<HostRequirements>,
    /// §9.3 The named ports the Service exposes: 1–10 entries with unique
    /// names, each TCP (the default) or UDP. No two ports of the same
    /// protocol may have the same `port` number (§9 item 6.4).
    pub ports: Vec<ServicePort>,
    /// §9.4 How readiness and, after READY, health are determined. `None`
    /// means `{ type: TCP_CONNECT }` on every declared TCP port; a Service
    /// none of whose ports is TCP must declare a `STDOUT` or `COMMAND`
    /// check (§9 item 7). See [`health_check`](Self::health_check).
    pub health_check: Option<ServiceHealthCheck>,
    /// §9.5 What happens when `onRun` exits before the scope ends. `None`
    /// means `{ maxRestarts: 0 }`: never relaunched, and the exit fails the
    /// scope; see [`restart_policy`](Self::restart_policy).
    pub restart_policy: Option<ServiceRestartPolicy>,
    /// Environment variables set for every action of the Service's script
    /// (same schema as `<Environment>.variables`). Not propagated to the
    /// entities in the Service's scope.
    pub variables: Option<HashMap<String, FormatString>>,
    /// §9.6 The actions the Service runs on its host.
    pub script: ServiceScript,
    /// §9 item 11, §9.10 (`COLOCATED_SERVICE`, RFC 0014): where the
    /// scheduler runs the Service, as written. `None` means `ANY_HOST`; see
    /// [`placement`](Self::placement). Template validation rejects it in a
    /// document that does not list `COLOCATED_SERVICE`.
    pub placement: Option<ServicePlacement>,
}

impl Service {
    /// The effective placement: the declared one, or the §9.10 default
    /// [`ServicePlacement::AnyHost`].
    #[must_use]
    pub fn placement(&self) -> ServicePlacement {
        self.placement.unwrap_or_default()
    }

    /// The effective health check: the declared one, or the §9 default
    /// `{ type: TCP_CONNECT }` applied to every declared TCP port.
    pub fn health_check(&self) -> ServiceHealthCheck {
        self.health_check.clone().unwrap_or_default()
    }

    /// The effective restart policy: the declared one, or the §9 default
    /// `{ maxRestarts: 0 }` (no `completedTasks`, which a Service never
    /// relaunched does not need).
    pub fn restart_policy(&self) -> ServiceRestartPolicy {
        self.restart_policy.clone().unwrap_or_default()
    }

    /// The names of the declared ports, in declaration order.
    pub fn port_names(&self) -> impl Iterator<Item = &str> {
        self.ports.iter().map(|p| p.name.as_str())
    }

    /// The names of the declared ports whose `protocol` is `TCP`, in
    /// declaration order — the ports a `TCP_CONNECT` health check
    /// probes when it names none (§9 item 7, §9.4 item 2).
    pub fn tcp_port_names(&self) -> impl Iterator<Item = &str> {
        self.ports
            .iter()
            .filter(|p| p.protocol == ServicePortProtocol::Tcp)
            .map(|p| p.name.as_str())
    }
}

/// §9.10 `<ServicePlacement>` (`COLOCATED_SERVICE`, RFC 0014) — where the
/// scheduler runs a Service. The values are case-sensitive, and any other
/// is rejected when the template is decoded.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Deserialize, serde::Serialize,
)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ServicePlacement {
    /// One instance at a time, in one Service Session, on a host the
    /// scheduler chooses: RFC 0009's behavior. The default, and the
    /// placement of every Service of a document that does not list
    /// `COLOCATED_SERVICE`.
    #[default]
    AnyHost,
    /// A separate instance, the Service's *host instance*, on each Worker
    /// Host that runs a Task of a Step in the Service's scope, beside the
    /// Sessions that run those Tasks (§9.10). It may not fix a port number
    /// (§9.10 constraint 3), and an `ANY_HOST` Service may not depend on it
    /// (§9.10 constraints 1 and 2).
    WithConsumers,
}

impl ServicePlacement {
    /// The schema spelling of this value (`"ANY_HOST"` /
    /// `"WITH_CONSUMERS"`).
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::AnyHost => "ANY_HOST",
            Self::WithConsumers => "WITH_CONSUMERS",
        }
    }

    /// Whether this is the default placement, for
    /// `#[serde(skip_serializing_if)]` on a serialized Job.
    #[must_use]
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

impl std::fmt::Display for ServicePlacement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// §9.3 `<ServicePort>` — one named port of a Service.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ServicePort {
    /// The second component of `Service.<service>.<port>.*` references. An
    /// identifier other than `File`, unique within the Service.
    pub name: String,
    /// `<posinteger> | <posintstring>` (`@fmtstring`): a specific port
    /// number (1–65535), in the space of the port's `protocol`, that the
    /// Service requires on its host. When absent the runtime allocates a
    /// port of that protocol. Modeled like `<Action>.timeout`: an integer
    /// is accepted and held as its decimal text; a format string is
    /// resolved at job creation.
    #[serde(
        default,
        deserialize_with = "super::numeric_format_string::deserialize_option"
    )]
    pub port: Option<FormatString>,
    /// §9.3 item 3: the transport protocol the service process binds the
    /// port with and the scheduler publishes or forwards it as. Not a
    /// format string. Default `TCP`.
    #[serde(default)]
    pub protocol: ServicePortProtocol,
}

/// §9.3 item 3 `<ServicePort>.protocol` — the transport protocol of one
/// port. TCP and UDP port numbers are separate spaces: a number is
/// requested or allocated in the space of this protocol, and two ports may
/// share a number when their protocols differ.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Deserialize, serde::Serialize,
)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ServicePortProtocol {
    /// A TCP port; the only kind a `TCP_CONNECT` health check can
    /// probe. The default.
    #[default]
    Tcp,
    /// A UDP port. It cannot be probed by `TCP_CONNECT`.
    Udp,
}

impl ServicePortProtocol {
    /// The schema spelling of this value (`"TCP"` / `"UDP"`), also the
    /// value reported in `WrappedService.Protocols`.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Tcp => "TCP",
            Self::Udp => "UDP",
        }
    }

    /// Whether this is the default protocol, for
    /// `#[serde(skip_serializing_if)]` on a serialized Job.
    #[must_use]
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

impl std::fmt::Display for ServicePortProtocol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// §9.8 `<ServiceRequirement>` — one entry of a Job Template's
/// `externalServices`: the Job Template reads the endpoint of an external
/// Service named `name`, declared by an attached Environment Template, on
/// the ports listed.
///
/// A requirement puts `Service.<name>.<port>.port` and
/// `Service.<name>.<port>.connectAddress` in scope throughout the Job
/// Template for each declared port (never `bindAddress`), and at submission
/// the scheduler matches it to exactly one attached Service with that
/// `name` declaring every listed port with the same `protocol`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ServiceRequirement {
    /// §9.8 item 1: the `name` of the external Service required — a
    /// `<ServiceName>` that no inline Service of the same Job Template
    /// bears.
    pub name: String,
    /// §9.8 item 2: the ports of the Service the Job Template uses. 1–10
    /// entries with unique names.
    pub ports: Vec<ServiceRequirementPort>,
}

impl ServiceRequirement {
    /// The names of the declared ports, in declaration order.
    pub fn port_names(&self) -> impl Iterator<Item = &str> {
        self.ports.iter().map(|p| p.name.as_str())
    }
}

/// §9.8.1 `<ServiceRequirementPort>` — one port a requirement declares.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ServiceRequirementPort {
    /// The `name` of a port the external Service declares; the second
    /// component of `Service.<service>.<port>.*` references. An identifier
    /// other than `File`.
    pub name: String,
    /// The protocol the Job Template expects the port to carry; the matched
    /// Service's port must declare the same. Default `TCP`.
    #[serde(default)]
    pub protocol: ServicePortProtocol,
}

/// §9.4 `<ServiceHealthCheck>` — discriminated union on `type`.
///
/// One probe mechanism applied in two phases. Before the instance is READY
/// the probe decides readiness: the first probe runs as soon as `onRun` is
/// launched, one every `readinessIntervalSeconds` after it, and the first
/// success makes the instance READY; `readinessTimeoutSeconds`, measured from
/// the launch of `onRun`, bounds the phase. After READY the probe decides
/// health: one every `healthIntervalSeconds`, and `failureThreshold`
/// consecutive failures make the instance UNHEALTHY — an instance failure.
///
/// The numeric fields are `<posinteger> | <posintstring>` (`@fmtstring`),
/// modeled like `<Action>.timeout`; a format string is resolved at job
/// creation. The field set differs by `type`: `STDOUT` has no
/// `readinessIntervalSeconds` (the ready line arrives when it arrives) and
/// no default `healthIntervalSeconds` (the heartbeat is opt-in), so a
/// `STDOUT` check that gives `readinessIntervalSeconds` is rejected as an
/// unknown field, like `ports` on anything but `TCP_CONNECT`.
///
/// It is deserialized by hand (`HealthCheckVisitor`) rather than as an
/// internally tagged enum, which serde buffers before it reads a field, so
/// that a field whose value is not valid is reported at the field's own
/// path, such as `healthCheck -> readinessTimeoutSeconds`, and an unknown
/// `type` at `healthCheck -> type`.
///
/// Serialize, written by derive, uses the same shape: the `type` tag and
/// camelCase field names, each optional field omitted when unset.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize)]
#[serde(tag = "type", rename_all_fields = "camelCase")]
pub enum ServiceHealthCheck {
    /// A probe succeeds when a TCP connection to each listed port succeeds.
    /// `ports` may name only TCP ports and defaults to every declared TCP
    /// port.
    #[serde(rename = "TCP_CONNECT")]
    TcpConnect {
        /// The TCP ports to probe; every declared TCP port when omitted.
        #[serde(skip_serializing_if = "Option::is_none")]
        ports: Option<Vec<String>>,
        /// Default [`Self::DEFAULT_TCP_CONNECT_READINESS_INTERVAL_SECONDS`].
        #[serde(skip_serializing_if = "Option::is_none")]
        readiness_interval_seconds: Option<FormatString>,
        /// Default [`DEFAULT_READY_TIMEOUT_SECONDS`](Self::DEFAULT_READY_TIMEOUT_SECONDS).
        #[serde(skip_serializing_if = "Option::is_none")]
        readiness_timeout_seconds: Option<FormatString>,
        /// Default [`DEFAULT_HEALTH_INTERVAL_SECONDS`](Self::DEFAULT_HEALTH_INTERVAL_SECONDS).
        #[serde(skip_serializing_if = "Option::is_none")]
        health_interval_seconds: Option<FormatString>,
        /// Default [`DEFAULT_FAILURE_THRESHOLD`](Self::DEFAULT_FAILURE_THRESHOLD).
        #[serde(skip_serializing_if = "Option::is_none")]
        failure_threshold: Option<FormatString>,
    },
    /// A probe is one invocation of `<ServiceActions>.onHealthCheck`, and
    /// succeeds when it exits 0 while `onRun` is running. Each interval
    /// separates the end of one invocation from the start of the next.
    #[serde(rename = "COMMAND")]
    Command {
        /// Default [`Self::DEFAULT_COMMAND_READINESS_INTERVAL_SECONDS`].
        #[serde(skip_serializing_if = "Option::is_none")]
        readiness_interval_seconds: Option<FormatString>,
        /// Default [`DEFAULT_READY_TIMEOUT_SECONDS`](Self::DEFAULT_READY_TIMEOUT_SECONDS).
        #[serde(skip_serializing_if = "Option::is_none")]
        readiness_timeout_seconds: Option<FormatString>,
        /// Default [`DEFAULT_HEALTH_INTERVAL_SECONDS`](Self::DEFAULT_HEALTH_INTERVAL_SECONDS).
        #[serde(skip_serializing_if = "Option::is_none")]
        health_interval_seconds: Option<FormatString>,
        /// Default [`DEFAULT_FAILURE_THRESHOLD`](Self::DEFAULT_FAILURE_THRESHOLD).
        #[serde(skip_serializing_if = "Option::is_none")]
        failure_threshold: Option<FormatString>,
    },
    /// A probe is an `openjd_service_ready: <message>` line on `onRun`'s
    /// stdout. The first makes the instance READY; after READY the line is
    /// a heartbeat only when `healthIntervalSeconds` is given (no default),
    /// each interval without one being a failed probe. `failureThreshold`
    /// is permitted only together with `healthIntervalSeconds` (§9.4 item 6).
    #[serde(rename = "STDOUT")]
    Stdout {
        /// Default [`DEFAULT_READY_TIMEOUT_SECONDS`](Self::DEFAULT_READY_TIMEOUT_SECONDS).
        #[serde(skip_serializing_if = "Option::is_none")]
        readiness_timeout_seconds: Option<FormatString>,
        /// No default: `None` means no heartbeat is expected.
        #[serde(skip_serializing_if = "Option::is_none")]
        health_interval_seconds: Option<FormatString>,
        /// Default [`DEFAULT_FAILURE_THRESHOLD`](Self::DEFAULT_FAILURE_THRESHOLD);
        /// meaningful only with `health_interval_seconds`.
        #[serde(skip_serializing_if = "Option::is_none")]
        failure_threshold: Option<FormatString>,
    },
}

/// The schema names of the four numeric `<ServiceHealthCheck>` fields, as
/// [`ServiceHealthCheck::numeric_fields`] orders them.
pub const SERVICE_HEALTH_CHECK_NUMERIC_FIELDS: [&str; 4] = [
    "readinessIntervalSeconds",
    "readinessTimeoutSeconds",
    "healthIntervalSeconds",
    "failureThreshold",
];

impl ServiceHealthCheck {
    /// §9.4 item 3 default for `readinessIntervalSeconds` on a `TCP_CONNECT`
    /// check, in seconds.
    pub const DEFAULT_TCP_CONNECT_READINESS_INTERVAL_SECONDS: u64 = 1;
    /// §9.4 item 3 default for `readinessIntervalSeconds` on a `COMMAND`
    /// check, in seconds.
    pub const DEFAULT_COMMAND_READINESS_INTERVAL_SECONDS: u64 = 5;
    /// §9.4 item 4 default for `readinessTimeoutSeconds`, in seconds.
    pub const DEFAULT_READY_TIMEOUT_SECONDS: u64 = 300;
    /// §9.4 item 5 default for `healthIntervalSeconds` on a `TCP_CONNECT` or
    /// `COMMAND` check, in seconds. `STDOUT` has no default.
    pub const DEFAULT_HEALTH_INTERVAL_SECONDS: u64 = 30;
    /// §9.4 item 6 default for `failureThreshold`.
    pub const DEFAULT_FAILURE_THRESHOLD: u64 = 3;

    /// The schema value of the `type` discriminator.
    pub fn type_name(&self) -> &'static str {
        match self {
            Self::TcpConnect { .. } => "TCP_CONNECT",
            Self::Command { .. } => "COMMAND",
            Self::Stdout { .. } => "STDOUT",
        }
    }

    /// The `readinessIntervalSeconds` field; always `None` for `STDOUT`,
    /// which has no such field.
    pub fn readiness_interval_seconds(&self) -> Option<&FormatString> {
        match self {
            Self::TcpConnect {
                readiness_interval_seconds,
                ..
            }
            | Self::Command {
                readiness_interval_seconds,
                ..
            } => readiness_interval_seconds.as_ref(),
            Self::Stdout { .. } => None,
        }
    }

    /// The `readinessTimeoutSeconds` field, whichever variant this is.
    pub fn readiness_timeout_seconds(&self) -> Option<&FormatString> {
        match self {
            Self::TcpConnect {
                readiness_timeout_seconds,
                ..
            }
            | Self::Command {
                readiness_timeout_seconds,
                ..
            }
            | Self::Stdout {
                readiness_timeout_seconds,
                ..
            } => readiness_timeout_seconds.as_ref(),
        }
    }

    /// The `healthIntervalSeconds` field, whichever variant this is.
    pub fn health_interval_seconds(&self) -> Option<&FormatString> {
        match self {
            Self::TcpConnect {
                health_interval_seconds,
                ..
            }
            | Self::Command {
                health_interval_seconds,
                ..
            }
            | Self::Stdout {
                health_interval_seconds,
                ..
            } => health_interval_seconds.as_ref(),
        }
    }

    /// The `failureThreshold` field, whichever variant this is.
    pub fn failure_threshold(&self) -> Option<&FormatString> {
        match self {
            Self::TcpConnect {
                failure_threshold, ..
            }
            | Self::Command {
                failure_threshold, ..
            }
            | Self::Stdout {
                failure_threshold, ..
            } => failure_threshold.as_ref(),
        }
    }

    /// The four numeric `@fmtstring` fields paired with their schema names
    /// ([`SERVICE_HEALTH_CHECK_NUMERIC_FIELDS`] order), each `None` when
    /// not given — or, for `readinessIntervalSeconds` on `STDOUT`, not a
    /// field at all. Every numeric field is a `<posinteger>`, so validators
    /// and job creation treat the four alike.
    pub fn numeric_fields(&self) -> [(&'static str, Option<&FormatString>); 4] {
        [
            (
                SERVICE_HEALTH_CHECK_NUMERIC_FIELDS[0],
                self.readiness_interval_seconds(),
            ),
            (
                SERVICE_HEALTH_CHECK_NUMERIC_FIELDS[1],
                self.readiness_timeout_seconds(),
            ),
            (
                SERVICE_HEALTH_CHECK_NUMERIC_FIELDS[2],
                self.health_interval_seconds(),
            ),
            (
                SERVICE_HEALTH_CHECK_NUMERIC_FIELDS[3],
                self.failure_threshold(),
            ),
        ]
    }
}

impl<'de> Deserialize<'de> for ServiceHealthCheck {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_map(HealthCheckVisitor)
    }
}

/// Every `<ServiceHealthCheck>` field other than `type`: `ports`, then the
/// numeric fields.
pub(crate) const HEALTH_CHECK_FIELDS: [&str; 5] = [
    "ports",
    SERVICE_HEALTH_CHECK_NUMERIC_FIELDS[0],
    SERVICE_HEALTH_CHECK_NUMERIC_FIELDS[1],
    SERVICE_HEALTH_CHECK_NUMERIC_FIELDS[2],
    SERVICE_HEALTH_CHECK_NUMERIC_FIELDS[3],
];

/// The fields other than `type` that each `type` has, in schema order;
/// any other field is unknown for it.
const TCP_CONNECT_FIELDS: [&str; 5] = HEALTH_CHECK_FIELDS;
const COMMAND_FIELDS: [&str; 4] = SERVICE_HEALTH_CHECK_NUMERIC_FIELDS;
const STDOUT_FIELDS: [&str; 3] = [
    SERVICE_HEALTH_CHECK_NUMERIC_FIELDS[1],
    SERVICE_HEALTH_CHECK_NUMERIC_FIELDS[2],
    SERVICE_HEALTH_CHECK_NUMERIC_FIELDS[3],
];

/// One numeric `<ServiceHealthCheck>` field's value: a number or a format
/// string, `None` for `null`.
struct NumericField(Option<FormatString>);

impl<'de> Deserialize<'de> for NumericField {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        super::numeric_format_string::deserialize_option(deserializer).map(NumericField)
    }
}

/// A `<ServiceHealthCheck>` `type`, decoded where it stands so that an
/// unknown one is reported at `healthCheck -> type`.
#[derive(Deserialize, Clone, Copy, PartialEq)]
enum HealthCheckType {
    #[serde(rename = "TCP_CONNECT")]
    TcpConnect,
    #[serde(rename = "COMMAND")]
    Command,
    #[serde(rename = "STDOUT")]
    Stdout,
}

impl HealthCheckType {
    /// The fields other than `type` that this `type` has.
    fn fields(self) -> &'static [&'static str] {
        match self {
            Self::TcpConnect => &TCP_CONNECT_FIELDS,
            Self::Command => &COMMAND_FIELDS,
            Self::Stdout => &STDOUT_FIELDS,
        }
    }
}

/// The message of an error in the value of the `<ServiceHealthCheck>` field
/// `field` (`ports[i]` for an entry of `ports`): `<field>: <message>`. [`HealthCheckVisitor`] reads every value
/// before it reports one, so the error is raised for the health check as a
/// whole, and the template decoder moves the field into the error's path
/// (`healthCheck -> <field>`, or `healthCheck -> ports[i]`, see
/// `decode_errors::located_message`).
pub(crate) fn health_check_field_error(field: &str, message: impl std::fmt::Display) -> String {
    format!("{field}: {message}")
}

/// One value of a `<ServiceHealthCheck>` field as [`ShallowSeed`] keeps it:
/// a `serde_json::Value` in which a list or a mapping is kept empty, or a
/// floating-point value that a `serde_json::Value` cannot hold (infinite
/// or NaN).
enum Kept {
    Json(serde_json::Value),
    NonFinite(f64),
}

impl Kept {
    /// The value as `T`, with the message `T`'s own deserialization gives
    /// for the value as written. An empty list or mapping gives the same
    /// `invalid type` message as the full one. A non-finite float is given
    /// to `T` as a float, so `T` must not be an `Option` (whose visitor
    /// rejects one).
    fn decode<T: serde::de::DeserializeOwned>(self) -> Result<T, serde_json::Error> {
        match self {
            Self::Json(v) => serde_json::from_value(v),
            Self::NonFinite(f) => T::deserialize(serde::de::value::F64Deserializer::new(f)),
        }
    }
}

/// Reads one value of a `<ServiceHealthCheck>` field as [`Kept`]: a list
/// or a mapping is read and dropped and kept empty. No valid value of a
/// numeric field or of an entry of `ports` is a list or a mapping, so
/// keeping the value costs no recursion that grows with its depth.
#[derive(Clone, Copy)]
struct ShallowSeed;

impl<'de> serde::de::DeserializeSeed<'de> for ShallowSeed {
    type Value = Kept;

    fn deserialize<D: serde::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> serde::de::Visitor<'de> for ShallowSeed {
    type Value = Kept;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "any value")
    }

    fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E> {
        Ok(Kept::Json(serde_json::Value::Bool(v)))
    }

    fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
        Ok(Kept::Json(v.into()))
    }

    fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
        Ok(Kept::Json(v.into()))
    }

    fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E> {
        Ok(serde_json::Number::from_f64(v).map_or(Kept::NonFinite(v), |n| Kept::Json(n.into())))
    }

    fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
        Ok(Kept::Json(serde_json::Value::String(v.to_string())))
    }

    fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
        Ok(Kept::Json(serde_json::Value::String(v)))
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(Kept::Json(serde_json::Value::Null))
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(Kept::Json(serde_json::Value::Null))
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
        Ok(Kept::Json(serde_json::Value::Array(Vec::new())))
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        while map
            .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
            .is_some()
        {}
        Ok(Kept::Json(
            serde_json::Value::Object(serde_json::Map::new()),
        ))
    }
}

/// A `<ServiceHealthCheck>` field's value as written: `ports` as a list
/// whose entries are kept by [`ShallowSeed`], or any other value as that
/// keeps it.
enum KeptField {
    List(Vec<Kept>),
    Other(Kept),
}

/// Reads a `<ServiceHealthCheck>` field's value as [`KeptField`], keeping
/// the entries of a list only for `ports` (`list`), the one field whose
/// valid value is a list.
#[derive(Clone, Copy)]
struct FieldSeed {
    list: bool,
}

impl<'de> serde::de::DeserializeSeed<'de> for FieldSeed {
    type Value = KeptField;

    fn deserialize<D: serde::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<Self::Value, D::Error> {
        if !self.list {
            return ShallowSeed.deserialize(deserializer).map(KeptField::Other);
        }
        deserializer.deserialize_any(self)
    }
}

impl<'de> serde::de::Visitor<'de> for FieldSeed {
    type Value = KeptField;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "any value")
    }

    fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<Self::Value, E> {
        ShallowSeed.visit_bool(v).map(KeptField::Other)
    }

    fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
        ShallowSeed.visit_i64(v).map(KeptField::Other)
    }

    fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
        ShallowSeed.visit_u64(v).map(KeptField::Other)
    }

    fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Self::Value, E> {
        ShallowSeed.visit_f64(v).map(KeptField::Other)
    }

    fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
        ShallowSeed.visit_str(v).map(KeptField::Other)
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
        ShallowSeed.visit_unit().map(KeptField::Other)
    }

    fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
        ShallowSeed.visit_none().map(KeptField::Other)
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut entries = Vec::new();
        while let Some(entry) = seq.next_element_seed(ShallowSeed)? {
            entries.push(entry);
        }
        Ok(KeptField::List(entries))
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
        ShallowSeed.visit_map(map).map(KeptField::Other)
    }
}

/// Reads a `<ServiceHealthCheck>` mapping. A field given twice is an error
/// as soon as it is read, and so is an unknown `type`, at
/// `healthCheck -> type`. Every other value is kept as it is written
/// ([`FieldSeed`]) until the whole mapping is read, so that the other
/// errors are reported in this order, whatever the order of the keys (a
/// template is decoded from a `serde_json::Value`, whose keys come sorted,
/// so `type` comes after every other field): a missing `type`; the first
/// field, in the order given, that the `type` does not have, with that
/// `type`'s fields as the expected list; and then the first field, in the
/// order given, whose value is not valid, and for `ports` the first entry
/// that is not a string ([`health_check_field_error`]). Each message is
/// serde's.
struct HealthCheckVisitor;

impl<'de> serde::de::Visitor<'de> for HealthCheckVisitor {
    type Value = ServiceHealthCheck;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "a health check object")
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        use serde::de::Error;
        let mut ty: Option<HealthCheckType> = None;
        // The known fields other than `type`, at most one each, with their
        // values as written, and the first unknown field, each with its
        // place among the fields given.
        let mut given: Vec<(&'static str, KeptField, usize)> = Vec::new();
        let mut unknown: Option<(String, usize)> = None;
        let mut place = 0usize;
        while let Some(key) = map.next_key::<String>()? {
            if key == "type" {
                if ty.is_some() {
                    return Err(A::Error::duplicate_field("type"));
                }
                ty = Some(map.next_value()?);
                continue;
            }
            match HEALTH_CHECK_FIELDS.iter().find(|f| **f == key) {
                Some(field) => {
                    if given.iter().any(|(f, _, _)| f == field) {
                        return Err(A::Error::duplicate_field(field));
                    }
                    let seed = FieldSeed {
                        list: *field == "ports",
                    };
                    given.push((field, map.next_value_seed(seed)?, place));
                }
                None => {
                    map.next_value::<serde::de::IgnoredAny>()?;
                    if unknown.is_none() {
                        unknown = Some((key, place));
                    }
                }
            }
            place += 1;
        }
        let ty = ty.ok_or_else(|| A::Error::missing_field("type"))?;
        let fields = ty.fields();
        let first_not_of_type = given
            .iter()
            .filter(|(f, _, _)| !fields.contains(f))
            .map(|(f, _, place)| (*f, *place))
            .chain(unknown.as_ref().map(|(f, place)| (f.as_str(), *place)))
            .min_by_key(|(_, place)| *place);
        if let Some((field, _)) = first_not_of_type {
            return Err(A::Error::unknown_field(field, fields));
        }
        let mut ports: Option<Vec<String>> = None;
        let mut numbers: [Option<FormatString>; 4] = Default::default();
        for (field, value, _) in given {
            let invalid =
                |e: serde_json::Error| A::Error::custom(health_check_field_error(field, e));
            match value {
                KeptField::List(entries) => {
                    let mut names = Vec::with_capacity(entries.len());
                    for (i, entry) in entries.into_iter().enumerate() {
                        names.push(entry.decode::<String>().map_err(|e| {
                            A::Error::custom(health_check_field_error(&format!("ports[{i}]"), e))
                        })?);
                    }
                    ports = Some(names);
                }
                KeptField::Other(Kept::Json(v)) if field == "ports" => {
                    ports = serde_json::from_value(v).map_err(invalid)?;
                }
                // A float is never `null`, so its message is the list's.
                KeptField::Other(kept @ Kept::NonFinite(_)) if field == "ports" => {
                    ports = Some(kept.decode::<Vec<String>>().map_err(invalid)?);
                }
                KeptField::Other(kept) => {
                    let k = SERVICE_HEALTH_CHECK_NUMERIC_FIELDS
                        .iter()
                        .position(|f| *f == field)
                        .expect("every field but ports is numeric");
                    numbers[k] = match kept {
                        Kept::Json(v) => serde_json::from_value::<NumericField>(v),
                        // Never `null`: a number, read as its text.
                        Kept::NonFinite(f) => super::numeric_format_string::deserialize(
                            serde::de::value::F64Deserializer::new(f),
                        )
                        .map(|fs| NumericField(Some(fs))),
                    }
                    .map_err(invalid)?
                    .0;
                }
            }
        }
        let [readiness_interval_seconds, readiness_timeout_seconds, health_interval_seconds, failure_threshold] =
            numbers;
        Ok(match ty {
            HealthCheckType::TcpConnect => ServiceHealthCheck::TcpConnect {
                ports,
                readiness_interval_seconds,
                readiness_timeout_seconds,
                health_interval_seconds,
                failure_threshold,
            },
            HealthCheckType::Command => ServiceHealthCheck::Command {
                readiness_interval_seconds,
                readiness_timeout_seconds,
                health_interval_seconds,
                failure_threshold,
            },
            HealthCheckType::Stdout => ServiceHealthCheck::Stdout {
                readiness_timeout_seconds,
                health_interval_seconds,
                failure_threshold,
            },
        })
    }
}

impl Default for ServiceHealthCheck {
    /// `{ type: TCP_CONNECT }` on every declared TCP port, with every
    /// default.
    fn default() -> Self {
        Self::TcpConnect {
            ports: None,
            readiness_interval_seconds: None,
            readiness_timeout_seconds: None,
            health_interval_seconds: None,
            failure_threshold: None,
        }
    }
}

/// §9.5 `<ServiceRestartPolicy>`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ServiceRestartPolicy {
    /// `<integer> | <intstring>` (`@fmtstring`), `>= 0`: how many times the
    /// scheduler relaunches the Service after a failure. The initial launch
    /// is not counted. Default
    /// [`DEFAULT_MAX_RESTARTS`](Self::DEFAULT_MAX_RESTARTS). Modeled like
    /// `<Action>.timeout`; a format string is resolved at job creation.
    #[serde(
        default,
        deserialize_with = "super::numeric_format_string::deserialize_option"
    )]
    pub max_restarts: Option<FormatString>,
    /// What happens to completed and running Tasks when a new instance is
    /// launched. No default: required when `maxRestarts` is greater than 0
    /// (§9.5 item 2 — checked at template validation for a
    /// literal `maxRestarts`, at job creation for a format string). It may
    /// be omitted when `maxRestarts` is 0, and then matters in three cases
    /// (§9.5 item 2): when a Service this one depends on begins a new
    /// Service Session, and when a `RERUN` returns a Step that this Service,
    /// or a Service it depends on, lists, where in both an omitted value is
    /// read as `RERUN`; and for suspension, which only `KEEP` allows (see
    /// `job::ServiceRestartPolicy`).
    pub completed_tasks: Option<CompletedTasksPolicy>,
}

impl ServiceRestartPolicy {
    /// §9.5 default for `maxRestarts`: launched exactly once, never
    /// relaunched.
    pub const DEFAULT_MAX_RESTARTS: i64 = 0;
}

/// §9.5 `completedTasks` — what a Service restart does to the Tasks in its
/// scope that completed against, or were running against, the previous
/// instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, serde::Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum CompletedTasksPolicy {
    /// Completed Tasks remain complete and running Tasks continue. Also
    /// declares the Service resumable (it may be suspended while idle).
    Keep,
    /// Completed Tasks are requeued and running Tasks are canceled and
    /// requeued without counting as a Task failure.
    Rerun,
}

impl CompletedTasksPolicy {
    /// The schema spelling of this value.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Keep => "KEEP",
            Self::Rerun => "RERUN",
        }
    }
}

/// §9.6 `<ServiceScript>`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ServiceScript {
    /// Expression bindings evaluated on the service host when the Service
    /// is started (EXPR); the host-context counterpart of `<Service>.let`.
    #[serde(rename = "let")]
    pub let_bindings: Option<Vec<String>>,
    /// The actions run at each stage of the Service's lifecycle (§9.7).
    pub actions: ServiceActions,
    /// Materialized to the Service Session's working directory before each
    /// action runs; reachable as `Service.File.<name>`.
    pub embedded_files: Option<Vec<EmbeddedFile>>,
}

/// §9.7 `<ServiceActions>`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ServiceActions {
    /// One-time setup, run once per Service Session before the first
    /// `onRun`. No default timeout.
    pub on_enter: Option<Action>,
    /// The long-lived action whose process *is* the service. Any exit
    /// before the scheduler cancels it is an instance failure. No default
    /// timeout.
    pub on_run: Action,
    /// Run repeatedly while `onRun` runs when `healthCheck.type` is
    /// `COMMAND`: before READY to decide whether the instance is ready,
    /// afterwards to decide whether it still is; exit 0 is a successful
    /// probe. Must be defined if and only if the health check type is
    /// `COMMAND`. Default timeout
    /// [`ON_HEALTH_CHECK_DEFAULT_TIMEOUT_SECONDS`](Self::ON_HEALTH_CHECK_DEFAULT_TIMEOUT_SECONDS).
    pub on_health_check: Option<Action>,
    /// Cleanup run after the other actions have stopped for the last time
    /// in a Service Session. Default timeout
    /// [`ON_EXIT_DEFAULT_TIMEOUT_SECONDS`](Self::ON_EXIT_DEFAULT_TIMEOUT_SECONDS).
    pub on_exit: Option<Action>,
}

impl ServiceActions {
    /// RFC 0009 default `timeout` for `onHealthCheck`, in seconds; bounds
    /// one invocation.
    pub const ON_HEALTH_CHECK_DEFAULT_TIMEOUT_SECONDS: u64 = 30;
    /// RFC 0009 default `timeout` for `onExit`, in seconds (five minutes,
    /// as for an Environment's `onExit`).
    pub const ON_EXIT_DEFAULT_TIMEOUT_SECONDS: u64 = 300;

    /// The RFC 0009 default `timeout` of the named action when the template
    /// gives none: `onEnter` and `onRun` have no default (`None`),
    /// `onHealthCheck` 30 seconds, `onExit` 300 seconds. Returns `None`
    /// for a name that is not a `<ServiceActions>` slot.
    pub fn default_timeout_seconds(action_name: &str) -> Option<u64> {
        match action_name {
            "onHealthCheck" => Some(Self::ON_HEALTH_CHECK_DEFAULT_TIMEOUT_SECONDS),
            "onExit" => Some(Self::ON_EXIT_DEFAULT_TIMEOUT_SECONDS),
            _ => None,
        }
    }

    /// All four action slots paired with their camelCase schema name, in
    /// lifecycle order.
    pub fn named_slots(&self) -> [(&'static str, Option<&Action>); 4] {
        [
            ("onEnter", self.on_enter.as_ref()),
            ("onRun", Some(&self.on_run)),
            ("onHealthCheck", self.on_health_check.as_ref()),
            ("onExit", self.on_exit.as_ref()),
        ]
    }

    /// The defined actions, each paired with its schema name, in lifecycle
    /// order.
    pub fn iter_named(&self) -> impl Iterator<Item = (&'static str, &Action)> {
        self.named_slots()
            .into_iter()
            .filter_map(|(name, slot)| slot.map(|a| (name, a)))
    }

    /// The defined actions, in lifecycle order, without names.
    pub fn iter_actions(&self) -> impl Iterator<Item = &Action> {
        self.iter_named().map(|(_, action)| action)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(yaml: &str) -> Service {
        serde_saphyr::from_str(yaml).unwrap()
    }

    const MINIMAL: &str = r#"
name: Cache
ports:
  - name: main
script:
  actions:
    onRun:
      command: valkey-server
"#;

    #[test]
    fn minimal_service_defaults() {
        let svc = parse(MINIMAL);
        assert_eq!(svc.name, "Cache");
        assert!(svc.health_check.is_none());
        assert!(matches!(
            svc.health_check(),
            ServiceHealthCheck::TcpConnect {
                ports: None,
                readiness_interval_seconds: None,
                readiness_timeout_seconds: None,
                health_interval_seconds: None,
                failure_threshold: None,
            }
        ));
        let policy = svc.restart_policy();
        assert!(policy.max_restarts.is_none());
        assert!(policy.completed_tasks.is_none());
        assert_eq!(svc.port_names().collect::<Vec<_>>(), vec!["main"]);
        assert_eq!(svc.ports[0].port, None);
        assert_eq!(svc.ports[0].protocol, ServicePortProtocol::Tcp);
    }

    #[test]
    fn port_protocol_parses_and_defaults_to_tcp() {
        let svc = parse(
            r#"
name: Metrics
ports:
  - name: ingest
    protocol: UDP
  - name: api
  - name: admin
    protocol: TCP
healthCheck:
  type: STDOUT
script:
  actions:
    onRun:
      command: sink
"#,
        );
        let protocols: Vec<ServicePortProtocol> = svc.ports.iter().map(|p| p.protocol).collect();
        assert_eq!(
            protocols,
            vec![
                ServicePortProtocol::Udp,
                ServicePortProtocol::Tcp,
                ServicePortProtocol::Tcp
            ]
        );
        assert_eq!(
            svc.tcp_port_names().collect::<Vec<_>>(),
            vec!["api", "admin"]
        );
        assert_eq!(ServicePortProtocol::default(), ServicePortProtocol::Tcp);
        assert_eq!(ServicePortProtocol::Tcp.as_str(), "TCP");
        assert_eq!(ServicePortProtocol::Udp.as_str(), "UDP");
        assert_eq!(ServicePortProtocol::Udp.to_string(), "UDP");
        assert!(ServicePortProtocol::Tcp.is_default());
        assert!(!ServicePortProtocol::Udp.is_default());
    }

    #[test]
    fn port_protocol_is_a_case_sensitive_literal() {
        for bad in ["udp", "SCTP", "{{ Param.Proto }}"] {
            let err = serde_saphyr::from_str::<ServicePort>(&format!(
                "name: ingest\nprotocol: \"{bad}\""
            ))
            .unwrap_err();
            assert!(
                err.to_string()
                    .contains(&format!("unknown variant `{bad}`")),
                "got: {err}"
            );
        }
    }

    #[test]
    fn numeric_fields_accept_integer_or_format_string() {
        let svc = parse(
            r#"
name: Cache
ports:
  - name: main
    port: 6379
  - name: other
    port: "{{ Param.Port }}"
healthCheck:
  type: COMMAND
  readinessIntervalSeconds: "{{ Param.Interval }}"
  readinessTimeoutSeconds: 60
  healthIntervalSeconds: 10
  failureThreshold: "{{ Param.Strikes }}"
restartPolicy:
  maxRestarts: "{{ Param.Attempts }}"
  completedTasks: KEEP
script:
  actions:
    onRun:
      command: valkey-server
    onHealthCheck:
      command: valkey-cli
"#,
        );
        assert_eq!(svc.ports[0].port.as_ref().unwrap().raw(), "6379");
        assert_eq!(
            svc.ports[1].port.as_ref().unwrap().raw(),
            "{{ Param.Port }}"
        );
        let check = svc.health_check.as_ref().unwrap();
        match check {
            ServiceHealthCheck::Command {
                readiness_interval_seconds,
                readiness_timeout_seconds,
                health_interval_seconds,
                failure_threshold,
            } => {
                assert_eq!(
                    readiness_interval_seconds.as_ref().unwrap().raw(),
                    "{{ Param.Interval }}"
                );
                assert_eq!(readiness_timeout_seconds.as_ref().unwrap().raw(), "60");
                assert_eq!(health_interval_seconds.as_ref().unwrap().raw(), "10");
                assert_eq!(
                    failure_threshold.as_ref().unwrap().raw(),
                    "{{ Param.Strikes }}"
                );
            }
            other => panic!("unexpected health check {other:?}"),
        }
        let raws: Vec<(&str, Option<&str>)> = check
            .numeric_fields()
            .iter()
            .map(|(name, fs)| (*name, fs.map(|f| f.raw())))
            .collect();
        assert_eq!(
            raws,
            vec![
                ("readinessIntervalSeconds", Some("{{ Param.Interval }}")),
                ("readinessTimeoutSeconds", Some("60")),
                ("healthIntervalSeconds", Some("10")),
                ("failureThreshold", Some("{{ Param.Strikes }}")),
            ]
        );
        let policy = svc.restart_policy.as_ref().unwrap();
        assert_eq!(
            policy.max_restarts.as_ref().unwrap().raw(),
            "{{ Param.Attempts }}"
        );
        assert_eq!(policy.completed_tasks, Some(CompletedTasksPolicy::Keep));
    }

    #[test]
    fn health_check_type_names_and_field_accessors() {
        let tcp: ServiceHealthCheck = serde_saphyr::from_str(
            "type: TCP_CONNECT\nports: [main]\nreadinessIntervalSeconds: 2\nreadinessTimeoutSeconds: 10",
        )
        .unwrap();
        assert_eq!(tcp.type_name(), "TCP_CONNECT");
        assert_eq!(tcp.readiness_interval_seconds().unwrap().raw(), "2");
        assert_eq!(tcp.readiness_timeout_seconds().unwrap().raw(), "10");
        assert!(tcp.health_interval_seconds().is_none());
        assert!(tcp.failure_threshold().is_none());
        let stdout: ServiceHealthCheck =
            serde_saphyr::from_str("type: STDOUT\nhealthIntervalSeconds: 15\nfailureThreshold: 2")
                .unwrap();
        assert_eq!(stdout.type_name(), "STDOUT");
        assert!(stdout.readiness_interval_seconds().is_none());
        assert!(stdout.readiness_timeout_seconds().is_none());
        assert_eq!(stdout.health_interval_seconds().unwrap().raw(), "15");
        assert_eq!(stdout.failure_threshold().unwrap().raw(), "2");
        assert_eq!(
            stdout
                .numeric_fields()
                .iter()
                .map(|(n, v)| (*n, v.is_some()))
                .collect::<Vec<_>>(),
            vec![
                ("readinessIntervalSeconds", false),
                ("readinessTimeoutSeconds", false),
                ("healthIntervalSeconds", true),
                ("failureThreshold", true),
            ]
        );
        let cmd: ServiceHealthCheck = serde_saphyr::from_str("type: COMMAND").unwrap();
        assert_eq!(cmd.type_name(), "COMMAND");
        assert!(cmd.numeric_fields().iter().all(|(_, v)| v.is_none()));
    }

    #[test]
    fn health_check_rejects_unknown_type_and_foreign_fields() {
        let err = serde_saphyr::from_str::<ServiceHealthCheck>("type: HTTP").unwrap_err();
        assert!(
            err.to_string().contains("unknown variant `HTTP`"),
            "got: {err}"
        );
        // `ports` belongs to TCP_CONNECT only.
        let err = serde_saphyr::from_str::<ServiceHealthCheck>("type: STDOUT\nports: [main]")
            .unwrap_err();
        assert!(
            err.to_string().contains("unknown field `ports`"),
            "got: {err}"
        );
        // §9.4 item 3: `readinessIntervalSeconds` does not apply to STDOUT.
        let err = serde_saphyr::from_str::<ServiceHealthCheck>(
            "type: STDOUT\nreadinessIntervalSeconds: 1",
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("unknown field `readinessIntervalSeconds`"),
            "got: {err}"
        );
        // The pre-RFC field names are not properties of any form.
        for (ty, old) in [
            ("TCP_CONNECT", "timeoutSeconds"),
            ("COMMAND", "intervalSeconds"),
        ] {
            let err =
                serde_saphyr::from_str::<ServiceHealthCheck>(&format!("type: {ty}\n{old}: 5"))
                    .unwrap_err();
            assert!(
                err.to_string().contains(&format!("unknown field `{old}`")),
                "got: {err}"
            );
        }
    }

    /// The hand-written decoding gives serde's messages: a missing or
    /// unknown `type`, a field given twice, a value that is not a mapping,
    /// and, for the fields a `type` does not have, the first in the order
    /// written, with that `type`'s fields as the expected list. `null`
    /// reads as not given.
    #[test]
    fn health_check_decode_messages() {
        use serde_json::json;
        // Decoded as a template is: through a `serde_json::Value`, whose
        // map gives its keys in sorted order.
        let err = |yaml: &str| {
            serde_json::from_value::<ServiceHealthCheck>(serde_saphyr::from_str(yaml).unwrap())
                .unwrap_err()
                .to_string()
        };
        // A map deserializer that gives its pairs as listed.
        let err_pairs = |pairs: &[(&str, serde_json::Value)]| {
            let pairs: Vec<(String, serde_json::Value)> = pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect();
            ServiceHealthCheck::deserialize(
                serde::de::value::MapDeserializer::<_, serde_json::Error>::new(pairs.into_iter()),
            )
            .unwrap_err()
            .to_string()
        };
        assert_eq!(err("ports: [main]"), "missing field `type`");
        assert_eq!(
            err("type: HTTP"),
            "unknown variant `HTTP`, expected one of `TCP_CONNECT`, `COMMAND`, `STDOUT`"
        );
        // The first field the type does not have, in the order given.
        let command_fields = "expected one of `readinessIntervalSeconds`, \
                              `readinessTimeoutSeconds`, `healthIntervalSeconds`, \
                              `failureThreshold`";

        assert_eq!(
            err_pairs(&[
                ("type", json!("COMMAND")),
                ("bogus", json!(1)),
                ("ports", json!(["a"]))
            ]),
            format!("unknown field `bogus`, {command_fields}")
        );
        assert_eq!(
            err_pairs(&[
                ("type", json!("COMMAND")),
                ("ports", json!(["a"])),
                ("bogus", json!(1))
            ]),
            format!("unknown field `ports`, {command_fields}")
        );
        assert_eq!(
            err_pairs(&[
                ("ports", json!(["a"])),
                ("bogus", json!(1)),
                ("type", json!("COMMAND"))
            ]),
            format!("unknown field `ports`, {command_fields}")
        );
        assert_eq!(
            err("type: STDOUT\nfailureThreshold: 1\nreadinessIntervalSeconds: 1"),
            "unknown field `readinessIntervalSeconds`, expected one of \
             `readinessTimeoutSeconds`, `healthIntervalSeconds`, `failureThreshold`"
        );
        assert_eq!(
            err("type: TCP_CONNECT\nzzz: 1"),
            "unknown field `zzz`, expected one of `ports`, `readinessIntervalSeconds`, \
             `readinessTimeoutSeconds`, `healthIntervalSeconds`, `failureThreshold`"
        );
        // An unknown type is reported before an unknown field.
        assert_eq!(
            err_pairs(&[("zzz", json!(1)), ("type", json!("HTTP"))]),
            "unknown variant `HTTP`, expected one of `TCP_CONNECT`, `COMMAND`, `STDOUT`"
        );
        assert_eq!(
            err_pairs(&[("type", json!("STDOUT")), ("type", json!("STDOUT"))]),
            "duplicate field `type`"
        );
        assert_eq!(
            err("[1]"),
            "invalid type: sequence, expected a health check object"
        );
        // A kind of value no health-check field can hold.
        let bytes = serde::de::DeserializeSeed::deserialize(
            ShallowSeed,
            serde::de::value::BytesDeserializer::<serde_json::Error>::new(b"x"),
        )
        .err()
        .unwrap();
        assert_eq!(
            bytes.to_string(),
            "invalid type: byte array, expected any value"
        );
        let bytes = serde::de::DeserializeSeed::deserialize(
            FieldSeed { list: true },
            serde::de::value::BytesDeserializer::<serde_json::Error>::new(b"x"),
        )
        .err()
        .unwrap();
        assert_eq!(
            bytes.to_string(),
            "invalid type: byte array, expected any value"
        );
        // A float a `serde_json::Value` cannot hold is read as a number
        // where a number is valid, and rejected as a float elsewhere,
        // through a map deserializer that gives one.
        let float_check = |field: &str,
                           value: serde_json::Value|
         -> Result<ServiceHealthCheck, String> {
            use serde::de::value::{F64Deserializer, MapAccessDeserializer};
            struct OneFloat<'f> {
                field: &'f str,
                value: serde_json::Value,
                step: usize,
            }
            impl<'de> serde::de::MapAccess<'de> for OneFloat<'_> {
                type Error = serde_json::Error;
                fn next_key_seed<K: serde::de::DeserializeSeed<'de>>(
                    &mut self,
                    seed: K,
                ) -> Result<Option<K::Value>, Self::Error> {
                    let key = match self.step {
                        0 => "type",
                        1 => self.field,
                        _ => return Ok(None),
                    };
                    seed.deserialize(serde::de::value::StrDeserializer::new(key))
                        .map(Some)
                }
                fn next_value_seed<V: serde::de::DeserializeSeed<'de>>(
                    &mut self,
                    seed: V,
                ) -> Result<V::Value, Self::Error> {
                    self.step += 1;
                    if self.step == 1 {
                        return seed
                            .deserialize(serde::de::value::StrDeserializer::new("TCP_CONNECT"));
                    }
                    match &self.value {
                        serde_json::Value::Array(items) => {
                            let floats: Vec<f64> = items
                                .iter()
                                .map(|v| v.as_f64().unwrap_or(f64::NAN))
                                .collect();
                            seed.deserialize(serde::de::value::SeqDeserializer::new(
                                floats.into_iter(),
                            ))
                        }
                        v => seed
                            .deserialize(F64Deserializer::new(v.as_f64().unwrap_or(f64::INFINITY))),
                    }
                }
            }
            ServiceHealthCheck::deserialize(MapAccessDeserializer::new(OneFloat {
                field,
                value,
                step: 0,
            }))
            .map_err(|e| e.to_string())
        };
        // A deserializer may give `null` as `visit_none` (serde_json and
        // serde_saphyr give `visit_unit`); it is not given.
        struct NoneDeserializer;
        impl<'de> serde::Deserializer<'de> for NoneDeserializer {
            type Error = serde_json::Error;
            fn deserialize_any<V: serde::de::Visitor<'de>>(
                self,
                visitor: V,
            ) -> Result<V::Value, Self::Error> {
                visitor.visit_none()
            }
            serde::forward_to_deserialize_any! {
                bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
                bytes byte_buf option unit unit_struct newtype_struct seq tuple
                tuple_struct map struct enum identifier ignored_any
            }
        }
        assert!(matches!(
            serde::de::DeserializeSeed::deserialize(ShallowSeed, NoneDeserializer),
            Ok(Kept::Json(serde_json::Value::Null))
        ));
        assert!(matches!(
            serde::de::DeserializeSeed::deserialize(FieldSeed { list: true }, NoneDeserializer),
            Ok(KeptField::Other(Kept::Json(serde_json::Value::Null)))
        ));
        // `null` in the JSON below stands for an infinite or NaN float.
        let hc = float_check("failureThreshold", json!(null)).unwrap();
        assert_eq!(hc.failure_threshold().unwrap().raw(), "inf");
        assert_eq!(
            float_check("ports", json!(null)).unwrap_err(),
            "ports: invalid type: floating point `inf`, expected a sequence"
        );
        assert_eq!(
            float_check("ports", json!([null])).unwrap_err(),
            "ports[0]: invalid type: floating point `NaN`, expected a string"
        );
        assert_eq!(
            float_check("ports", json!([2.5])).unwrap_err(),
            "ports[0]: invalid type: floating point `2.5`, expected a string"
        );
        let hc = float_check("readinessTimeoutSeconds", json!(2.5)).unwrap();
        assert_eq!(hc.readiness_timeout_seconds().unwrap().raw(), "2.5");
        // A value that is not valid is raised for the whole health check,
        // with the field first; the template decoder moves it to the path.
        assert_eq!(
            err("type: TCP_CONNECT\nreadinessTimeoutSeconds: [1]"),
            "readinessTimeoutSeconds: invalid type: sequence, expected a string or number"
        );
        assert_eq!(
            err("type: TCP_CONNECT\nports: 5"),
            "ports: invalid type: integer `5`, expected a sequence"
        );
        // A field the type does not have comes before a value error, and
        // an unknown type before both.
        assert_eq!(
            err_pairs(&[
                ("failureThreshold", json!([1])),
                ("ports", json!(["a"])),
                ("type", json!("COMMAND")),
            ]),
            format!("unknown field `ports`, {command_fields}")
        );
        assert_eq!(
            err_pairs(&[("failureThreshold", json!([1])), ("type", json!("HTTP"))]),
            "unknown variant `HTTP`, expected one of `TCP_CONNECT`, `COMMAND`, `STDOUT`"
        );
        assert_eq!(
            err_pairs(&[("failureThreshold", json!([1]))]),
            "missing field `type`"
        );
        // A `serde_json::Value` map keeps one of each key, so a repeated
        // field is shown through pairs.
        assert_eq!(
            err_pairs(&[
                ("type", json!("COMMAND")),
                ("failureThreshold", json!(1)),
                ("failureThreshold", json!(2)),
            ]),
            "duplicate field `failureThreshold`"
        );
        assert_eq!(
            err_pairs(&[
                ("type", json!("TCP_CONNECT")),
                ("ports", json!(["a"])),
                ("ports", json!(["b"])),
            ]),
            "duplicate field `ports`"
        );
        // An unknown field given twice is reported once, as unknown.
        assert_eq!(
            err_pairs(&[
                ("type", json!("STDOUT")),
                ("zzz", json!(1)),
                ("zzz", json!(2))
            ]),
            "unknown field `zzz`, expected one of `readinessTimeoutSeconds`, \
             `healthIntervalSeconds`, `failureThreshold`"
        );
        // `null` is not given.
        let hc: ServiceHealthCheck = serde_saphyr::from_str(
            "type: TCP_CONNECT\nports: null\nreadinessIntervalSeconds: null\nfailureThreshold: 4",
        )
        .unwrap();
        let ServiceHealthCheck::TcpConnect {
            ports,
            readiness_interval_seconds,
            readiness_timeout_seconds,
            health_interval_seconds,
            failure_threshold,
        } = hc
        else {
            panic!("TCP_CONNECT")
        };
        assert!(ports.is_none());
        assert!(readiness_interval_seconds.is_none());
        assert!(readiness_timeout_seconds.is_none());
        assert!(health_interval_seconds.is_none());
        assert_eq!(failure_threshold.unwrap().raw(), "4");
        // Each field lands in its own slot, for every type.
        let hc: ServiceHealthCheck = serde_saphyr::from_str(
            "failureThreshold: 4\nhealthIntervalSeconds: 3\ntype: COMMAND\n\
             readinessTimeoutSeconds: 2\nreadinessIntervalSeconds: 1",
        )
        .unwrap();
        let raw = |v: Option<&FormatString>| v.map(|f| f.raw().to_string());
        assert_eq!(
            hc.numeric_fields().map(|(_, v)| raw(v)),
            ["1", "2", "3", "4"].map(|v| Some(v.to_string()))
        );
        let hc: ServiceHealthCheck = serde_saphyr::from_str(
            "type: STDOUT\nreadinessTimeoutSeconds: 2\nhealthIntervalSeconds: 3\nfailureThreshold: 4",
        )
        .unwrap();
        assert_eq!(hc.type_name(), "STDOUT");
        assert_eq!(
            hc.numeric_fields().map(|(_, v)| raw(v)),
            [
                None,
                Some("2".to_string()),
                Some("3".to_string()),
                Some("4".to_string())
            ]
        );
        let hc: ServiceHealthCheck =
            serde_saphyr::from_str("type: TCP_CONNECT\nports: [a, b]").unwrap();
        let ServiceHealthCheck::TcpConnect { ports, .. } = hc else {
            panic!("TCP_CONNECT")
        };
        assert_eq!(ports, Some(vec!["a".to_string(), "b".to_string()]));
    }

    /// The pre-revision spelling of the property is unknown, like any other
    /// (fixture `9.3--health-old-readiness-check-key.invalid`).
    #[test]
    fn readiness_check_is_not_a_service_property() {
        let old_key = ["readiness", "Check"].concat();
        let err = serde_saphyr::from_str::<Service>(&format!(
            "{MINIMAL}{old_key}:\n  type: TCP_CONNECT\n"
        ))
        .unwrap_err();
        assert!(
            err.to_string()
                .contains(&format!("unknown field `{old_key}`")),
            "got: {err}"
        );
    }

    #[test]
    fn completed_tasks_policy_spelling() {
        assert_eq!(CompletedTasksPolicy::Keep.as_str(), "KEEP");
        assert_eq!(CompletedTasksPolicy::Rerun.as_str(), "RERUN");
        let err =
            serde_saphyr::from_str::<ServiceRestartPolicy>("completedTasks: keep").unwrap_err();
        assert!(
            err.to_string().contains("unknown variant `keep`"),
            "got: {err}"
        );
    }

    #[test]
    fn service_actions_slots_and_default_timeouts() {
        let svc = parse(
            r#"
name: Coordinator
ports:
  - name: api
script:
  actions:
    onEnter: { command: init }
    onRun: { command: serve }
    onExit: { command: report }
"#,
        );
        let names: Vec<&str> = svc
            .script
            .actions
            .iter_named()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(names, vec!["onEnter", "onRun", "onExit"]);
        assert_eq!(svc.script.actions.iter_actions().count(), 3);
        assert_eq!(svc.script.actions.named_slots().len(), 4);
        assert_eq!(ServiceActions::default_timeout_seconds("onEnter"), None);
        assert_eq!(ServiceActions::default_timeout_seconds("onRun"), None);
        assert_eq!(
            ServiceActions::default_timeout_seconds("onHealthCheck"),
            Some(30)
        );
        assert_eq!(ServiceActions::default_timeout_seconds("onExit"), Some(300));
        assert_eq!(
            ServiceActions::default_timeout_seconds("onWrapTaskRun"),
            None
        );
        assert_eq!(ServiceHealthCheck::DEFAULT_READY_TIMEOUT_SECONDS, 300);
        assert_eq!(
            ServiceHealthCheck::DEFAULT_TCP_CONNECT_READINESS_INTERVAL_SECONDS,
            1
        );
        assert_eq!(
            ServiceHealthCheck::DEFAULT_COMMAND_READINESS_INTERVAL_SECONDS,
            5
        );
        assert_eq!(ServiceHealthCheck::DEFAULT_HEALTH_INTERVAL_SECONDS, 30);
        assert_eq!(ServiceHealthCheck::DEFAULT_FAILURE_THRESHOLD, 3);
        assert_eq!(ServiceRestartPolicy::DEFAULT_MAX_RESTARTS, 0);
    }

    #[test]
    fn unknown_service_field_rejected() {
        let err =
            serde_saphyr::from_str::<Service>(&format!("{MINIMAL}replicas: 2\n")).unwrap_err();
        assert!(
            err.to_string().contains("unknown field `replicas`"),
            "got: {err}"
        );
    }

    /// `serviceEnvironments` is not a property (RFC 0009 Rejected Ideas: "a
    /// Service-scoped Environment list"); it is an unknown property like any
    /// other.
    #[test]
    fn service_environments_is_not_a_property() {
        let err = serde_saphyr::from_str::<Service>(&format!(
            "{MINIMAL}serviceEnvironments:\n  - name: Conda\n    variables: {{ A: b }}\n"
        ))
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("unknown field `serviceEnvironments`"),
            "got: {err}"
        );
    }
}
