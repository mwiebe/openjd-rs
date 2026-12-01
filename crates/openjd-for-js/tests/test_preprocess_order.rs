// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! `preprocessJobParameters` lists parameters in the job template's
//! definition order, as `Job.parameters` does.

use openjd_for_js::model::{
    decode_job_template_str, preprocess_job_parameters_with_map, JsPathParameterOptions,
};

#[test]
fn preprocess_lists_parameters_in_definition_order() {
    let template_json = r#"{
        "specificationVersion": "jobtemplate-2023-09",
        "name": "T",
        "parameterDefinitions": [
            {"name": "Zeta", "type": "STRING", "default": "z"},
            {"name": "Alpha", "type": "INT", "default": 1},
            {"name": "Mid", "type": "STRING", "default": "m"},
            {"name": "Beta", "type": "FLOAT", "default": 2.5},
            {"name": "Omega", "type": "STRING"},
            {"name": "Gamma", "type": "STRING", "default": "g"}
        ],
        "steps": [
            {"name": "S", "script": {"actions": {"onRun": {"command": "x"}}}}
        ]
    }"#;
    let template =
        decode_job_template_str(template_json, None, None, None).expect("template decodes");
    let opts = JsPathParameterOptions::new("/tmpl", "/cwd");
    // Each run builds a fresh input HashMap, whose iteration order is
    // seeded per map, so an order taken from a map can differ between runs.
    for run in 0..32 {
        let raw: std::collections::HashMap<String, String> = [
            ("Omega".to_string(), "o".to_string()),
            ("Alpha".to_string(), "7".to_string()),
        ]
        .into_iter()
        .collect();
        let map = preprocess_job_parameters_with_map(&template, raw, &opts).expect("preprocess");
        let names: Vec<&str> = map.keys().map(String::as_str).collect();
        assert_eq!(
            names,
            ["Zeta", "Alpha", "Mid", "Beta", "Omega", "Gamma"],
            "run {run}"
        );
        assert_eq!(
            serde_json::to_string(&map).unwrap(),
            concat!(
                r#"{"Zeta":{"type":"String","value":"z"},"Alpha":{"type":"Int","value":"7"},"#,
                r#""Mid":{"type":"String","value":"m"},"Beta":{"type":"Float","value":"2.5"},"#,
                r#""Omega":{"type":"String","value":"o"},"Gamma":{"type":"String","value":"g"}}"#
            ),
            "run {run}"
        );
    }
}
