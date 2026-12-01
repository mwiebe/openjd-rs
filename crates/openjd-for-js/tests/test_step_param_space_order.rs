// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! `StepParameterSpaceIterator` lists a step's task parameters in the
//! step's definition order: in each task's map and in `names`.

use openjd_for_js::model::{
    create_job_with_map, decode_job_template_str, JsJob, JsPathParameterOptions,
    JsStepParameterSpaceIterator,
};

fn job(template_json: &str) -> JsJob {
    let template =
        decode_job_template_str(template_json, None, None, None).expect("template decodes");
    let opts = JsPathParameterOptions::new("/tmpl", "/cwd");
    create_job_with_map(&template, Default::default(), &opts, None).expect("job creates")
}

/// The combination lists the parameters in another order than their
/// definitions, so neither the combination order nor name order can pass.
const TEMPLATE: &str = r#"{
    "specificationVersion": "jobtemplate-2023-09",
    "name": "T",
    "steps": [{
        "name": "S",
        "parameterSpace": {
            "taskParameterDefinitions": [
                {"name": "Zeta", "type": "INT", "range": "1-2"},
                {"name": "Alpha", "type": "STRING", "range": ["a", "b"]},
                {"name": "Mid", "type": "FLOAT", "range": ["1.5"]},
                {"name": "Beta", "type": "PATH", "range": ["/p"]}
            ],
            "combination": "(Alpha, Zeta) * Beta * Mid"
        },
        "script": {"actions": {"onRun": {"command": "x"}}}
    }]
}"#;

#[test]
fn task_maps_and_names_follow_definition_order() {
    let job = job(TEMPLATE);
    let iter = JsStepParameterSpaceIterator::new(&job, "S").expect("iterator");
    assert_eq!(iter.names(), ["Zeta", "Alpha", "Mid", "Beta"]);
    assert_eq!(iter.count(), 2);
    // A map whose order came from a fresh HashMap could differ from call
    // to call, so read each task many times.
    for run in 0..32 {
        let tasks: Vec<Vec<(String, String)>> = (0..2)
            .map(|i| {
                iter.task(i)
                    .expect("task in range")
                    .into_iter()
                    .collect::<Vec<_>>()
            })
            .collect();
        let pairs = |v: &[(&str, &str)]| {
            v.iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            tasks,
            [
                pairs(&[
                    ("Zeta", "1"),
                    ("Alpha", "a"),
                    ("Mid", "1.5"),
                    ("Beta", "/p")
                ]),
                pairs(&[
                    ("Zeta", "2"),
                    ("Alpha", "b"),
                    ("Mid", "1.5"),
                    ("Beta", "/p")
                ]),
            ],
            "run {run}"
        );
    }
    assert!(iter.task(2).is_none());
}

/// An adaptively chunked parameter is iterated last whatever its
/// position; its definition position still decides the names order.
#[test]
fn adaptive_chunk_parameter_keeps_its_definition_position_in_names() {
    let job = job(r#"{
        "specificationVersion": "jobtemplate-2023-09",
        "name": "T",
        "extensions": ["TASK_CHUNKING"],
        "steps": [{
            "name": "S",
            "parameterSpace": {
                "taskParameterDefinitions": [
                    {"name": "F", "type": "CHUNK[INT]", "range": "1-10",
                     "chunks": {"defaultTaskCount": 2, "targetRuntimeSeconds": 60,
                                "rangeConstraint": "NONCONTIGUOUS"}},
                    {"name": "Cam", "type": "STRING", "range": ["c1", "c2"]}
                ]
            },
            "script": {"actions": {"onRun": {"command": "x"}}}
        }]
    }"#);
    let iter = JsStepParameterSpaceIterator::new(&job, "S").expect("iterator");
    assert_eq!(iter.names(), ["F", "Cam"]);
    // Adaptive chunking has no random access.
    assert!(iter.task(0).is_none());
}

#[test]
fn step_without_parameter_space_has_one_empty_task() {
    let job = job(r#"{
        "specificationVersion": "jobtemplate-2023-09",
        "name": "T",
        "steps": [{"name": "S", "script": {"actions": {"onRun": {"command": "x"}}}}]
    }"#);
    let iter = JsStepParameterSpaceIterator::new(&job, "S").expect("iterator");
    assert!(iter.names().is_empty());
    assert_eq!(iter.count(), 1);
    assert!(iter.task(0).expect("task 0").is_empty());
}
