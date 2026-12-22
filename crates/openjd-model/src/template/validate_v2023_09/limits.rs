// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Pass 5: Enforce limits.
//!
//! Walks the template and checks every name length, list count, and string length
//! against `EffectiveLimits`, with no extension checks. An Environment's name
//! gets all its rules here (`validate_environment_name`): non-empty, its length,
//! and no control characters. A Job Template's `parameterDefinitions` count and
//! name lengths are checked with their other rules in pass 6.

use super::EffectiveLimits;
use crate::error::{path_field, path_index, PathElement, ValidationErrors};
use crate::template::*;
pub fn enforce_limits(jt: &JobTemplate, limits: &EffectiveLimits, errors: &mut ValidationErrors) {
    let root: Vec<PathElement> = vec![];

    // Job name
    let name = jt.name.raw();
    if name.chars().count() > limits.max_job_name_len {
        errors.add(
            &path_field(&root, "name"),
            format!("exceeds {} characters.", limits.max_job_name_len),
        );
    }

    // Loops (RFC 0013): the name, and the parameterSpace's Task parameter
    // names, as for a Step
    for (i, entry) in jt.steps.iter().enumerate() {
        if let StepEntry::Loop(l) = entry {
            let entry_path = path_index(&path_field(&root, "steps"), i);
            if l.name.chars().count() > limits.max_step_name_len {
                errors.add(
                    &path_field(&entry_path, "name"),
                    format!("exceeds {} characters.", limits.max_step_name_len),
                );
            }
            if let Some(ps) = &l.parameter_space {
                enforce_task_parameter_name_limits(
                    ps,
                    &path_field(&entry_path, "parameterSpace"),
                    limits,
                    errors,
                );
            }
        }
    }

    // Steps, top-level and in loop bodies
    for st in jt.step_templates() {
        let step = st.step;
        let step_path = st.path();
        let name = &step.name;
        if name.chars().count() > limits.max_step_name_len {
            errors.add(
                &path_field(&step_path, "name"),
                format!("exceeds {} characters.", limits.max_step_name_len),
            );
        }

        // Step environments
        if let Some(envs) = &step.step_environments {
            let envs_path = path_field(&step_path, "stepEnvironments");
            for (j, env) in envs.iter().enumerate() {
                let env_path = path_index(&envs_path, j);
                enforce_environment_limits(env, &env_path, limits, errors);
            }
        }

        // Embedded files
        if let Some(script) = &step.script {
            if let Some(files) = &script.embedded_files {
                let files_path = path_field(&path_field(&step_path, "script"), "embeddedFiles");
                for (j, f) in files.iter().enumerate() {
                    let f_path = path_index(&files_path, j);
                    if f.name.chars().count() > limits.max_identifier_len {
                        errors.add(
                            &path_field(&f_path, "name"),
                            format!("exceeds {} characters.", limits.max_identifier_len),
                        );
                    }
                    if let Some(filename) = &f.filename {
                        if filename.chars().count() > limits.max_filename_len {
                            errors.add(
                                &path_field(&f_path, "filename"),
                                format!("exceeds {} characters.", limits.max_filename_len),
                            );
                        }
                    }
                }
            }
        }

        // Task parameter names
        if let Some(ps) = &step.parameter_space {
            enforce_task_parameter_name_limits(
                ps,
                &path_field(&step_path, "parameterSpace"),
                limits,
                errors,
            );
        }
    }

    // jobEnvironments entries
    if let Some(envs) = &jt.job_environments {
        let envs_path = path_field(&root, "jobEnvironments");
        for (i, env) in envs.iter().enumerate() {
            let env_path = path_index(&envs_path, i);
            enforce_environment_limits(env, &env_path, limits, errors);
        }
    }
}

/// Pass 5 for an Environment Template: the limits of its Environment, at
/// `environment`, as for a Job Template's Environments. Its parameter definitions'
/// count and name lengths are checked with their other rules in
/// `validate_environment_template`.
pub fn enforce_environment_template_limits(
    et: &EnvironmentTemplate,
    limits: &EffectiveLimits,
    errors: &mut ValidationErrors,
) {
    let env_path = vec![PathElement::Field("environment".into())];
    enforce_environment_limits(&et.environment, &env_path, limits, errors);
}

/// The limits of one Environment at `path`: its name, with all its §4.1
/// rules (`validate_environment_name`), then its script's embedded file
/// names and filenames. The name is checked here rather than in pass 6
/// so that its errors come before the Environment's other errors, as in
/// the Python reference.
fn enforce_environment_limits(
    env: &Environment,
    path: &[PathElement],
    limits: &EffectiveLimits,
    errors: &mut ValidationErrors,
) {
    super::helpers::validate_environment_name(&env.name, &path_field(path, "name"), limits, errors);
    if let Some(script) = &env.script {
        if let Some(files) = &script.embedded_files {
            let files_path = path_field(&path_field(path, "script"), "embeddedFiles");
            for (j, f) in files.iter().enumerate() {
                let f_path = path_index(&files_path, j);
                if f.name.chars().count() > limits.max_identifier_len {
                    errors.add(
                        &path_field(&f_path, "name"),
                        format!("exceeds {} characters.", limits.max_identifier_len),
                    );
                }
                if let Some(filename) = &f.filename {
                    if filename.chars().count() > limits.max_filename_len {
                        errors.add(
                            &path_field(&f_path, "filename"),
                            format!("exceeds {} characters.", limits.max_filename_len),
                        );
                    }
                }
            }
        }
    }
}

/// The length of each Task parameter name of the `parameterSpace` at
/// `ps_path`, a Step's or a loop's.
fn enforce_task_parameter_name_limits(
    ps: &StepParameterSpaceDefinition,
    ps_path: &[PathElement],
    limits: &EffectiveLimits,
    errors: &mut ValidationErrors,
) {
    let tpd_path = path_field(ps_path, "taskParameterDefinitions");
    for (j, tp) in ps.task_parameter_definitions.iter().enumerate() {
        if tp.name().chars().count() > limits.max_identifier_len {
            errors.add(
                &path_index(&tpd_path, j),
                format!("name exceeds {} characters.", limits.max_identifier_len),
            );
        }
    }
}
