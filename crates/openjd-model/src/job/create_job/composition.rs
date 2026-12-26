// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! The dependency graph and Service scopes of a combined Job (Template
//! Schemas §3.2 constraint 12 and §9.1), computed at job creation once
//! every Step's and every Service's Job Environments are known.
//!
//! Template validation applies the same rules with what it knows of one
//! Job Template ([`crate::template::compute_service_scopes`]); here the
//! attached Environments and Services are part of the Job, and every
//! `enableIf` of a Step or Job Template Service has been decided, so every
//! edge is known. An attached Service's Environments are decided only once a
//! Step reaches it ([`analyze`]), since one whose scope is empty has no
//! Sessions (Template Schemas §1.2.2). Nodes are the Job's Steps
//! and Services (external Services first, as in [`job::Job::services`]).
//! Edges run from each entity to each Step and Service its own
//! `dependencies` list, and from each Step and each Service whose Sessions
//! enter a Job Environment to each Service that Environment lists. A
//! `service: <name>` names a Service of the listing entity's document or,
//! in the Job Template, the attached Service a requirement was bound to
//! (§1.2.2 items 2–3).
//!
//! A Service's scope is the Steps that list it (rule 1), the Steps whose
//! Sessions enter a Job Environment that lists it (rule 3), and the scope
//! of every Service with an edge to it (rule 2). A Service listed by a Job
//! Environment that every Step enters, or one such a Service depends on,
//! has [`ServiceScope::AllSteps`].

use std::collections::{BTreeSet, HashMap};

use crate::job::{self, ServiceScope};
use crate::template::service_scope::DependencyGraph;
use crate::template::ServiceDependencyCycle;

use crate::job::RequirementBinding;

/// Resolves the `service: <name>` entries of a combined Job to indices of
/// [`job::Job::services`].
pub(crate) struct ServiceResolver<'a> {
    services: &'a [job::Service],
    bindings: &'a [RequirementBinding],
}

impl<'a> ServiceResolver<'a> {
    pub(crate) fn new(services: &'a [job::Service], bindings: &'a [RequirementBinding]) -> Self {
        Self { services, bindings }
    }

    /// The Service a `service: <name>` entry written in `document` names:
    /// the Service of that document with that name or, in the Job
    /// Template, the attached Service the requirement `name` was bound to.
    pub(crate) fn resolve(&self, document: &job::Document, name: &str) -> Option<usize> {
        if let Some(k) = self
            .services
            .iter()
            .position(|s| &s.document == document && s.name == name)
        {
            return Some(k);
        }
        if *document != job::Document::JobTemplate {
            return None;
        }
        let binding = self.bindings.iter().find(|b| b.requirement == name)?;
        self.services
            .iter()
            .position(|s| s.document == binding.document && s.name == binding.service)
    }

    /// The Services Job Environment `env`, declared by `document`, lists in
    /// its `dependencies`, by index, each once.
    pub(crate) fn listed_by(&self, env: &job::Environment, document: &job::Document) -> Vec<usize> {
        let mut out = Vec::new();
        for name in env.depends_on_services() {
            if let Some(k) = self.resolve(document, name) {
                if !out.contains(&k) {
                    out.push(k);
                }
            }
        }
        out
    }
}

/// `Service X` for the Job Template's own, `Service X (<document>)` for an
/// external one: how the graph's messages name a Service.
pub(crate) fn service_label(svc: &job::Service) -> String {
    // The name as SERVICE messages show it: the label is what a cycle
    // message shows ([`ServiceDependencyCycle`](crate::template::ServiceDependencyCycle)).
    let name = crate::template::validate_v2023_09::service::shortened_name(&svc.name);
    if svc.document == job::Document::JobTemplate {
        format!("Service {name}")
    } else {
        format!("Service {name} ({})", svc.document)
    }
}

/// `Job Environment 'E'`, with its document when attached.
pub(crate) fn environment_label(env: &job::Environment, document: &job::Document) -> String {
    if *document == job::Document::JobTemplate {
        format!("Job Environment '{}'", env.name)
    } else {
        format!("Job Environment '{}' ({document})", env.name)
    }
}

/// The result of [`analyze`].
pub(crate) struct Composition {
    /// The first cycle of the combined graph, if there is one.
    pub(crate) cycle: Option<ServiceDependencyCycle>,
    /// The attached Environment Template every node of `cycle` belongs
    /// to, when they all belong to one: the cycle is then that
    /// document's, and is reported there.
    pub(crate) cycle_document: Option<job::Document>,
    /// Each Service's scope, index for index with `job.services`; empty
    /// when there is a cycle.
    pub(crate) scopes: Vec<ServiceScope>,
    /// Per entity (`job.steps`, then `job.services`), whether a Step
    /// reaches it in the graph: every Step, and each Service whose scope
    /// is not empty.
    pub(crate) reached: Vec<bool>,
}

/// Build the combined graph of `job` and compute every Service's scope.
/// `documents` is the document of each entry of `job.job_environments`,
/// index for index. `entered[i][e]` is whether the Sessions of the `i`th
/// entity (`job.steps`, then `job.services`, index for index) enter
/// `job.job_environments[e]`, as job creation decided it.
///
/// An entity with `pending[i]` set is an attached Service whose Sessions'
/// Environments are not yet decided, since §7.4.1 steps 5 and 6 are taken
/// for it only once its scope is known not to be empty (Template Schemas
/// §1.2.2). Its row of `entered` is ignored until a Step reaches it in the
/// graph; then `decide(i)` takes those steps and returns the row, which is
/// stored in `entered`, and the edges of its Sessions join the graph. One
/// that no Step reaches has an empty scope and no Sessions, so no edge from
/// its Sessions is part of §3.2 constraint 12's graph, and its row is left
/// all `false`. Its own `dependencies` edges are part of the graph whatever
/// its scope, as every entity's are.
///
/// The reach is a worklist from the Steps, so it ends after each entity is
/// taken from it at most once, and `decide` is called at most once per
/// entity. Which entities are reached does not depend on the order: an
/// entity's row depends only on its own decisions, never on another's,
/// so the reached set is the set of entities with a path from a Step in the
/// graph of every edge of the entities on such paths, which is unique.
///
/// The same graph, with what is known before the Job is created, is built
/// by `services::certain_graph`, and for one Job Template at template
/// validation by
/// [`compute_service_scopes_with`](crate::template::service_scope::compute_service_scopes_with);
/// `tests/integration/test_service_scope_agreement.rs` pins the three
/// together.
pub(crate) fn analyze(
    job: &job::Job,
    documents: &[job::Document],
    entered: &mut [Vec<bool>],
    bindings: &[RequirementBinding],
    pending: &[bool],
    decide: &mut dyn FnMut(usize) -> Vec<bool>,
) -> Composition {
    let services = job.services.as_deref().unwrap_or(&[]);
    let envs = job.job_environments.as_deref().unwrap_or(&[]);
    let resolver = ServiceResolver::new(services, bindings);
    let n_steps = job.steps.len();
    debug_assert_eq!(entered.len(), n_steps + services.len());
    debug_assert_eq!(pending.len(), n_steps + services.len());
    debug_assert!(entered.iter().all(|row| row.len() == envs.len()));

    let mut graph = DependencyGraph::default();
    let mut step_index: HashMap<&str, usize> = HashMap::new();
    for step in &job.steps {
        let i = graph.node(format!("Step {}", step.name));
        step_index.entry(step.name.as_str()).or_insert(i);
    }
    for svc in services {
        graph.node(service_label(svc));
    }
    let env_lists: Vec<Vec<usize>> = envs
        .iter()
        .zip(documents)
        .map(|(env, doc)| resolver.listed_by(env, doc))
        .collect();
    let env_labels: Vec<String> = envs
        .iter()
        .zip(documents)
        .map(|(env, doc)| environment_label(env, doc))
        .collect();

    let jt = job::Document::JobTemplate;
    for (i, step) in job.steps.iter().enumerate() {
        for dep in step.dependencies.iter().flatten() {
            let to = match (dep.step(), dep.service()) {
                (Some(name), _) => step_index.get(name).copied(),
                (_, Some(name)) => resolver.resolve(&jt, name).map(|k| n_steps + k),
                _ => None,
            };
            if let Some(to) = to.filter(|to| *to != i) {
                graph.edge(i, to, None);
            }
        }
    }
    for (k, svc) in services.iter().enumerate() {
        let i = n_steps + k;
        for dep in svc.dependencies.iter().flatten() {
            let to = match (dep.step(), dep.service()) {
                (Some(name), _) if svc.document == job::Document::JobTemplate => {
                    step_index.get(name).copied()
                }
                (_, Some(name)) => resolver.resolve(&svc.document, name).map(|k| n_steps + k),
                _ => None,
            };
            if let Some(to) = to.filter(|to| *to != i) {
                graph.edge(i, to, None);
            }
        }
    }
    let session_edges = |graph: &mut DependencyGraph, i: usize, row: &[bool]| {
        for (e, enters) in row.iter().enumerate() {
            if !enters {
                continue;
            }
            for &k in &env_lists[e] {
                graph.edge(i, n_steps + k, Some(env_labels[e].clone()));
            }
        }
    };
    for (i, row) in entered.iter_mut().enumerate() {
        if pending[i] {
            row.iter_mut().for_each(|enters| *enters = false);
        } else {
            session_edges(&mut graph, i, row);
        }
    }
    // §9.1 rules 1–3 from the Steps, deciding each pending entity's
    // Environments once a Step reaches it.
    let mut reached = vec![false; graph.labels.len()];
    let mut work: std::collections::VecDeque<usize> = (0..n_steps).collect();
    reached[..n_steps].iter_mut().for_each(|r| *r = true);
    while let Some(from) = work.pop_front() {
        let mut e = 0;
        while let Some(edge) = graph.edges[from].get(e) {
            let to = edge.to;
            e += 1;
            if reached[to] {
                continue;
            }
            reached[to] = true;
            if pending[to] {
                let row = decide(to);
                debug_assert_eq!(row.len(), envs.len());
                session_edges(&mut graph, to, &row);
                entered[to] = row;
            }
            work.push_back(to);
        }
    }
    if let Some(cycle) = graph.find_cycle() {
        // Each node's document: a Step's is the Job Template.
        let node_document = |label: &String| -> Option<&job::Document> {
            let i = graph.labels.iter().position(|l| l == label)?;
            Some(
                i.checked_sub(n_steps)
                    .map_or(&jt, |k| &services[k].document),
            )
        };
        // An attached Service's edges reach only its own document's
        // Services and earlier attachments', never back, so a cycle through
        // one stays in its document; the check on every node keeps that an
        // invariant this code does not rely on.
        let first = cycle.path.first().and_then(node_document);
        let cycle_document = first
            .filter(|d| **d != job::Document::JobTemplate)
            .filter(|d| cycle.path.iter().all(|l| node_document(l) == Some(*d)))
            .cloned();
        return Composition {
            cycle: Some(cycle),
            cycle_document,
            scopes: Vec::new(),
            reached,
        };
    }

    // For each node, the Steps that reach it; the graph is acyclic, so
    // propagation reaches a fixed point.
    let n = graph.labels.len();
    let mut reverse: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (i, edges) in graph.edges.iter().enumerate() {
        for e in edges {
            reverse[e.to].push(i);
        }
    }
    let mut reach: Vec<BTreeSet<usize>> = (0..n)
        .map(|i| {
            if i < n_steps {
                std::iter::once(i).collect()
            } else {
                BTreeSet::new()
            }
        })
        .collect();
    loop {
        let mut changed = false;
        for to in n_steps..n {
            let add: Vec<usize> = reverse[to]
                .iter()
                .flat_map(|from| reach[*from].iter().copied())
                .collect();
            for s in add {
                changed |= reach[to].insert(s);
            }
        }
        if !changed {
            break;
        }
    }
    // `AllSteps`: listed by a Job Environment every Step enters, or
    // depended on by a Service that is.
    let mut all_steps = vec![false; n];
    for (e, listed) in env_lists.iter().enumerate() {
        if n_steps > 0 && (0..n_steps).all(|s| entered[s][e]) {
            for &k in listed {
                all_steps[n_steps + k] = true;
            }
        }
    }
    loop {
        let mut changed = false;
        for from in n_steps..n {
            if !all_steps[from] {
                continue;
            }
            for e in &graph.edges[from] {
                if e.to >= n_steps && !all_steps[e.to] {
                    all_steps[e.to] = true;
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }
    let scopes = (0..services.len())
        .map(|k| {
            let node = n_steps + k;
            if all_steps[node] {
                ServiceScope::AllSteps
            } else {
                ServiceScope::steps(reach[node].iter().map(|s| job.steps[*s].name.clone()))
            }
        })
        .collect();
    Composition {
        cycle: None,
        cycle_document: None,
        scopes,
        reached,
    }
}
