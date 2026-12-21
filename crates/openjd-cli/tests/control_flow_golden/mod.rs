// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Golden-file tests of `openjd` on the RFC 0011, RFC 0012 and RFC 0013
//! (CONTROL_FLOW) sample templates and the plan's progressive binding templates.
//!
//! Each case runs `openjd` on a template in `tests/templates/control_flow/`,
//! normalizes the output, and compares it with `<case>.expected.txt` beside
//! the template. `OPENJD_UPDATE_GOLDEN=1 cargo test -p openjd-cli` rewrites
//! the expected files instead. See `tests/templates/control_flow/README.md`
//! for the samples, their stubs, and how a case is set up.
//!
//! The samples' `bash` scripts rely on GNU coreutils (`stat -c`, unpadded
//! `wc -l`), so these tests run on Linux only.

use super::{cli_command, templates_dir};
use std::path::{Path, PathBuf};

/// One `openjd` invocation and its expected output.
struct Case<'a> {
    /// The expected file is `control_flow/<name>.expected.txt`.
    name: &'a str,
    /// The `openjd` arguments. `{T}` stands for the `control_flow` template
    /// directory and `{W}` for the case's scratch directory, which is also
    /// the working directory and `TMPDIR`.
    args: &'a [&'a str],
    /// Extra environment variables for the stubs, written to the expected
    /// file's header.
    env: &'a [(&'a str, &'a str)],
    /// A `control_flow/fixtures/` directory copied to `{W}/s3`, which the
    /// boto3 stub serves as its buckets.
    s3: Option<&'a str>,
}

fn control_flow_dir() -> PathBuf {
    templates_dir().join("control_flow")
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// Copy the command stubs in `from` (`control_flow/stubs/bin`) to `to`,
/// each with mode 0755. The samples run the stubs by name through `PATH`, so
/// they must be executable, and a copy of the tree need not keep the mode
/// git records for them: cargo-mutants' copies of the tree drop it.
fn copy_stubs_executable(from: &Path, to: &Path) {
    use std::os::unix::fs::PermissionsExt;
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        std::fs::copy(entry.path(), &target).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

/// The output with each log line's relative timestamp removed, the template
/// and scratch directories replaced by `{T}` and `{W}`, the stubs' copy by
/// `{T}/stubs/bin`, where they come from, and the session duration (also in
/// `--output json`) replaced by `{DURATION}`.
fn normalize(text: &str, dir: &str, scratch: &str, stubs: &str) -> String {
    let mut out = String::new();
    for line in text.lines() {
        // A log line is `H:MM:SS.mmm<TAB>message`.
        let line = match line.split_once('\t') {
            Some((stamp, rest))
                if !stamp.is_empty()
                    && stamp
                        .chars()
                        .all(|c| c.is_ascii_digit() || c == ':' || c == '.') =>
            {
                rest
            }
            _ => line,
        };
        let line = line
            .replace(scratch, "{W}")
            .replace(stubs, "{T}/stubs/bin")
            .replace(dir, "{T}");
        let line = match line.strip_prefix("Duration: ") {
            Some(rest) if rest.ends_with(" seconds") => "Duration: {DURATION}".to_string(),
            // `--output json`'s top-level field, which is indented two spaces.
            _ if line.starts_with("  \"duration\": ") => {
                let comma = if line.ends_with(',') { "," } else { "" };
                format!("  \"duration\": {{DURATION}}{comma}")
            }
            _ => line,
        };
        out.push_str(&line);
        out.push('\n');
    }
    out
}

fn check(case: Case) {
    let dir = control_flow_dir();
    let scratch = tempfile::tempdir().unwrap();
    let scratch_path = scratch.path().canonicalize().unwrap();
    let (dir_s, scratch_s) = (dir.to_str().unwrap(), scratch_path.to_str().unwrap());
    let args: Vec<String> = case
        .args
        .iter()
        .map(|a| a.replace("{T}", dir_s).replace("{W}", scratch_s))
        .collect();
    let mut cmd = cli_command(&args.iter().map(String::as_str).collect::<Vec<_>>());
    // Put the command stubs first on the PATH that cli_command chose, which
    // may already start with its python shim. The stubs run from a copy
    // outside the scratch directory, made executable whatever mode the
    // template directory's copies have.
    let stubs = tempfile::tempdir().unwrap();
    let stubs_path = stubs.path().canonicalize().unwrap();
    copy_stubs_executable(&dir.join("stubs/bin"), &stubs_path);
    let base_path = cmd
        .get_envs()
        .find(|(k, _)| *k == "PATH")
        .and_then(|(_, v)| v.map(|v| v.to_os_string()))
        .or_else(|| std::env::var_os("PATH"))
        .unwrap_or_default();
    let path = std::env::join_paths(
        std::iter::once(stubs_path.clone()).chain(std::env::split_paths(&base_path)),
    )
    .unwrap();
    // Variables from the developer's shell that change what the samples'
    // bash scripts, their Python, or the stubs print. The PYTHON* variables
    // the harness needs are set below.
    for var in ["BASH_ENV", "ENV", "CDPATH", "SHELLOPTS", "BASHOPTS"] {
        cmd.env_remove(var);
    }
    for (var, _) in std::env::vars_os() {
        let name = var.to_string_lossy();
        if name.starts_with("PYTHON") || name.starts_with("OPENJD_GOLDEN_") {
            cmd.env_remove(&var);
        }
    }
    cmd.current_dir(&scratch_path)
        .env("PATH", path)
        .env("PYTHONPATH", dir.join("stubs/python"))
        .env("PYTHONDONTWRITEBYTECODE", "1")
        // Unbuffered, so a script's own lines and those of the stub
        // commands it runs appear in the order they were printed.
        .env("PYTHONUNBUFFERED", "1")
        .env("TMPDIR", &scratch_path);
    for (k, v) in case.env {
        cmd.env(k, v);
    }
    if let Some(fixture) = case.s3 {
        let s3 = scratch_path.join("s3");
        copy_dir(&dir.join("fixtures").join(fixture), &s3);
        cmd.env("OPENJD_GOLDEN_S3", &s3);
    }
    let output = cmd.output().expect("failed to execute openjd");

    // Arguments with spaces are quoted, so the command line reads as one.
    let shown: Vec<String> = case
        .args
        .iter()
        .map(|a| {
            if a.contains(' ') {
                format!("'{a}'")
            } else {
                a.to_string()
            }
        })
        .collect();
    let mut actual = format!("$ openjd {}\n", shown.join(" "));
    for (k, v) in case.env {
        actual.push_str(&format!("$ env {k}={v}\n"));
    }
    if let Some(fixture) = case.s3 {
        actual.push_str(&format!("$ s3 fixtures/{fixture}\n"));
    }
    actual.push_str(&format!(
        "exit code: {}\n",
        output.status.code().unwrap_or(-1)
    ));
    for (label, bytes) in [("stdout", &output.stdout), ("stderr", &output.stderr)] {
        actual.push_str(&format!("--- {label}\n"));
        actual.push_str(&normalize(
            &String::from_utf8_lossy(bytes),
            dir_s,
            scratch_s,
            stubs_path.to_str().unwrap(),
        ));
    }

    let expected_path = dir.join(format!("{}.expected.txt", case.name));
    if std::env::var_os("OPENJD_UPDATE_GOLDEN").is_some_and(|v| v == "1") {
        std::fs::write(&expected_path, &actual).unwrap();
        return;
    }
    let expected = std::fs::read_to_string(&expected_path).unwrap_or_else(|e| {
        panic!(
            "{}: {e}; run with OPENJD_UPDATE_GOLDEN=1 to create it",
            expected_path.display()
        )
    });
    if actual != expected {
        let (a, e): (Vec<_>, Vec<_>) = (actual.lines().collect(), expected.lines().collect());
        let line = a
            .iter()
            .zip(&e)
            .position(|(a, e)| a != e)
            .unwrap_or(a.len().min(e.len()));
        panic!(
            "{} differs from the actual output at line {}:\n  expected: {:?}\n  actual:   {:?}\n\
             Run with OPENJD_UPDATE_GOLDEN=1 to update it.\n--- actual output\n{actual}",
            expected_path.display(),
            line + 1,
            e.get(line).copied().unwrap_or("<end of file>"),
            a.get(line).copied().unwrap_or("<end of output>"),
        );
    }
}

/// Expands to one `#[test]` per case, and `CASES`, the expected file names.
macro_rules! golden {
    ($($test:ident: $case:expr;)*) => {
        $(
            #[test]
            fn $test() {
                check($case);
            }
        )*
        const CASES: &[&str] = &[$($case.name),*];
    };
}

/// Every expected file belongs to a case, so a removed or renamed case
/// doesn't leave a stale file behind.
#[test]
fn every_expected_file_has_a_case() {
    let mut stale = Vec::new();
    for entry in std::fs::read_dir(control_flow_dir()).unwrap() {
        let name = entry.unwrap().file_name().into_string().unwrap();
        if let Some(case) = name.strip_suffix(".expected.txt") {
            if !CASES.contains(&case) {
                stale.push(name);
            }
        }
    }
    assert!(stale.is_empty(), "expected files with no case: {stale:?}");
}

const NO_ENV: &[(&str, &str)] = &[];

/// A stub without its execute bit, as in a copy of the tree that drops the
/// mode git records, still runs by name from the harness's copy.
#[test]
fn a_stub_without_its_execute_bit_runs_from_the_copy() {
    use std::os::unix::fs::PermissionsExt;
    let (from, to) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let stub = from.path().join("hello-stub");
    std::fs::write(&stub, "#!/bin/sh\necho hello from the stub\n").unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o644)).unwrap();
    copy_stubs_executable(from.path(), to.path());
    let copy = to.path().join("hello-stub");
    assert_eq!(
        std::fs::metadata(&copy).unwrap().permissions().mode() & 0o777,
        0o755
    );
    let output = std::process::Command::new("/bin/sh")
        .args(["-c", "hello-stub"])
        .env("PATH", to.path())
        .output()
        .unwrap();
    assert_eq!(
        (output.status.code(), output.stdout.as_slice()),
        (Some(0), b"hello from the stub\n".as_slice()),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A stub's path in the output is written where the stub comes from, not
/// where the harness copied it, so it is the same in every run.
#[test]
fn the_stubs_copy_is_written_as_the_template_stubs_directory() {
    assert_eq!(
        normalize(
            "0:00:01.000\tFile \"/s/x/render\", in /w/a with /t/b.yaml\n",
            "/t",
            "/w",
            "/s/x"
        ),
        "File \"{T}/stubs/bin/render\", in {W}/a with {T}/b.yaml\n"
    );
}

golden! {
    // Video frame count: VideoToFrames reports FrameCount=3, which gives
    // StylizeFrame 3 Tasks, and a scalar FrameRate that FramesToVideo reads
    // in its script, a host-scope field.
    video_frame_count: Case {
        name: "video_frame_count",
        args: &["run", "{T}/video_frame_count.yaml",
            "-p", "InputVideo={T}/fixtures/three_frames.video",
            "-p", "WorkDir={W}/work", "-p", "OutputVideo={W}/out.mp4"],
        env: NO_ENV, s3: None,
    };
    // StylizeFrame run alone, with its producer's output given on the command line.
    video_frame_count_step_inputs: Case {
        name: "video_frame_count.step_inputs",
        args: &["run", "{T}/video_frame_count.yaml", "--step", "StylizeFrame",
            "--step-inputs",
            r#"{"Steps.VideoToFrames.Output.FrameCount": 2, "Steps.VideoToFrames.Output.FrameRate": "30/1"}"#,
            "-p", "InputVideo={T}/fixtures/three_frames.video",
            "-p", "WorkDir={W}/work", "-p", "OutputVideo={W}/out.mp4"],
        env: NO_ENV, s3: None,
    };
    // Chunked render: two chunks of three frames, each reporting RenderTimeS[frame].
    chunked_render: Case {
        name: "chunked_render",
        args: &["run", "{T}/chunked_render.yaml"],
        env: NO_ENV, s3: None,
    };
    // Frame 5 reports no RenderTimeS, so its chunk fails.
    chunked_render_omit_frame: Case {
        name: "chunked_render_omit_frame",
        args: &["run", "{T}/chunked_render_omit_frame.yaml"],
        env: NO_ENV, s3: None,
    };
    // Task metrics: frames_done reported twice (LAST), three chunk_error_mm
    // values (APPEND), and the three ONCE metrics, each shown with its unit.
    task_metrics: Case {
        name: "task_metrics",
        args: &["run", "{T}/task_metrics.yaml"],
        env: NO_ENV, s3: None,
    };
    // mpjpe_mm (ONCE) reported twice fails the Task.
    task_metrics_duplicate_once: Case {
        name: "task_metrics.duplicate_once",
        args: &["run", "{T}/task_metrics.yaml"],
        env: &[("OPENJD_GOLDEN_DUPLICATE_MPJPE", "1")], s3: None,
    };
    // S3 fan-out with no .mov keys: a zero-Task Transcode, and a manifest with totalBytes 0.
    s3_fan_out_no_keys: Case {
        name: "s3_fan_out.no_keys",
        args: &["run", "{T}/s3_fan_out.yaml",
            "-p", "Bucket=media", "-p", "Prefix=shots/", "-p", "OutputPrefix=transcoded"],
        env: NO_ENV, s3: Some("s3_no_keys"),
    };
    // S3 fan-out with two .mov keys.
    s3_fan_out_two_keys: Case {
        name: "s3_fan_out.two_keys",
        args: &["run", "{T}/s3_fan_out.yaml",
            "-p", "Bucket=media", "-p", "Prefix=shots/", "-p", "OutputPrefix=transcoded"],
        env: NO_ENV, s3: Some("s3_two_keys"),
    };
    // --maximum-tasks 1 runs one of Transcode's two Tasks, which blocks Manifest.
    s3_fan_out_maximum_tasks: Case {
        name: "s3_fan_out.maximum_tasks",
        args: &["run", "{T}/s3_fan_out.yaml", "--maximum-tasks", "1",
            "-p", "Bucket=media", "-p", "Prefix=shots/", "-p", "OutputPrefix=transcoded"],
        env: NO_ENV, s3: Some("s3_two_keys"),
    };
    // Sweep with a winner: the job outputs VideoCount, BestSingleTaskErrorMm
    // and ResultDirs appear after Discover, Sweep and RunWinner.
    sweep_winner: Case {
        name: "sweep.winner",
        args: &["run", "{T}/sweep.yaml", "-p", "EpisodeCount=2",
            "-p", "BenchmarkDir={T}/fixtures/benchmark", "-p", "DatasetBucket=datasets",
            "-p", "DatasetPrefix=hot3d/", "-p", "OutputDir={W}/results"],
        env: NO_ENV, s3: Some("s3_videos"),
    };
    // No configuration reaches MinFps, so RunWinner fails at binding with the fail(...) message.
    sweep_no_fast_configuration: Case {
        name: "sweep.no_fast_configuration",
        args: &["run", "{T}/sweep.yaml", "-p", "EpisodeCount=2", "-p", "MinFps=100",
            "-p", "BenchmarkDir={T}/fixtures/benchmark", "-p", "DatasetBucket=datasets",
            "-p", "DatasetPrefix=hot3d/", "-p", "OutputDir={W}/results"],
        env: NO_ENV, s3: Some("s3_videos"),
    };
    // With a path mapping rule, the Tasks write under {W}/mapped, and
    // ResultDirs names the directories in the submission form, /submit/....
    sweep_path_mapping: Case {
        name: "sweep.path_mapping",
        args: &["run", "{T}/sweep.yaml", "-p", "EpisodeCount=2",
            "-p", "BenchmarkDir={T}/fixtures/benchmark", "-p", "DatasetBucket=datasets",
            "-p", "DatasetPrefix=hot3d/", "-p", "OutputDir=/submit/results",
            "--path-mapping-rules",
            r#"{"version": "pathmapping-1.0", "path_mapping_rules": [{"source_path_format": "POSIX", "source_path": "/submit", "destination_path": "{W}/mapped"}]}"#],
        env: NO_ENV, s3: Some("s3_videos"),
    };
    // The scene-graph sample needs TASK_DEPENDENCIES, which is not
    // supported. Template parsing rejects the unknown dependsOnSubspace field
    // before it checks extension names, so the error names the field.
    scene_graph_check: Case {
        name: "scene_graph.check",
        args: &["check", "{T}/scene_graph.yaml"],
        env: NO_ENV, s3: None,
    };
    // Without dependsOnSubspace, the TASK_DEPENDENCIES extension itself is
    // rejected as unsupported.
    scene_graph_extension_check: Case {
        name: "scene_graph_extension.check",
        args: &["check", "{T}/scene_graph_extension.yaml"],
        env: NO_ENV, s3: None,
    };
    // Without dependsOnSubspace, BakeNode's Tasks come from the computed node count.
    scene_graph_no_subspace: Case {
        name: "scene_graph_no_subspace",
        args: &["run", "{T}/scene_graph_no_subspace.yaml",
            "-p", "Scene={T}/fixtures/scene_graph.json", "-p", "BakeDir={W}/bakes"],
        env: NO_ENV, s3: None,
    };
    // A clean render: BadFrames=[] gives a zero-Task Rerender, and noise
    // under the threshold skips Denoise.
    render_qc_clean: Case {
        name: "render_qc.clean",
        args: &["run", "{T}/render_qc.yaml", "-p", "Frames=1-3",
            "-p", "SceneFile={T}/fixtures/clean.scene",
            "-p", "OutputPattern={W}/out/beauty_####.exr", "-p", "OutputVideo={W}/out/beauty.mp4"],
        env: NO_ENV, s3: None,
    };
    // A noisy frame: Rerender runs one Task, and noise over the threshold enables Denoise.
    render_qc_noisy: Case {
        name: "render_qc.noisy",
        args: &["run", "{T}/render_qc.yaml", "-p", "Frames=1-3",
            "-p", "SceneFile={T}/fixtures/noisy.scene",
            "-p", "OutputPattern={W}/out/beauty_####.exr", "-p", "OutputVideo={W}/out/beauty.mp4"],
        env: NO_ENV, s3: None,
    };
    // EncodeVideo=false skips the EncodeVideo Step at Job creation, so Publish prints "frames only".
    render_qc_no_encode: Case {
        name: "render_qc.no_encode",
        args: &["run", "{T}/render_qc.yaml", "-p", "Frames=1-3", "-p", "EncodeVideo=false",
            "-p", "SceneFile={T}/fixtures/clean.scene",
            "-p", "OutputPattern={W}/out/beauty_####.exr", "-p", "OutputVideo={W}/out/beauty.mp4"],
        env: NO_ENV, s3: None,
    };
    // C's Tasks are known after P, and C is ready after Q.
    progressive: Case {
        name: "progressive",
        args: &["run", "{T}/progressive.yaml"],
        env: NO_ENV, s3: None,
    };
    // summary shows C's Tasks determined at run time from P, and its host requirements waiting for Q.
    progressive_summary: Case {
        name: "progressive.summary",
        args: &["summary", "{T}/progressive.yaml"],
        env: NO_ENV, s3: None,
    };
    // C's range fails as soon as P succeeds, and Q never runs.
    progressive_range_fails: Case {
        name: "progressive.range_fails",
        args: &["run", "{T}/progressive.yaml", "-p", "N=0"],
        env: NO_ENV, s3: None,
    };
    // C's enableIf reads Q and is false, so its failing range is never evaluated.
    progressive_enable_if: Case {
        name: "progressive_enable_if",
        args: &["run", "{T}/progressive_enable_if.yaml", "-p", "N=0"],
        env: NO_ENV, s3: None,
    };
    // summary shows a known Task count for a Step pending on its step let.
    progressive_let_summary: Case {
        name: "progressive_let.summary",
        args: &["summary", "{T}/progressive_let.yaml"],
        env: NO_ENV, s3: None,
    };
    progressive_let: Case {
        name: "progressive_let",
        args: &["run", "{T}/progressive_let.yaml"],
        env: NO_ENV, s3: None,
    };
    // RFC 0013 render-until-clean: frames 2 and 3 are noisy at 64 samples,
    // frame 3 still at 128, and none at 256, so Refine runs 3 iterations.
    refine: Case {
        name: "refine",
        args: &["run", "{T}/refine.yaml", "-p", "Frames=1-4",
            "-p", "SceneFile={T}/fixtures/refine.scene",
            "-p", "OutputPattern={W}/out/beauty_####.exr", "-p", "OutputVideo={W}/out/beauty.mp4"],
        env: NO_ENV, s3: None,
    };
    // MaxPasses=2: frame 3 is still noisy after 2 iterations, so Refine
    // reaches maxIterations and fails, and EncodeVideo is blocked.
    refine_max_passes: Case {
        name: "refine.max_passes",
        args: &["run", "{T}/refine.yaml", "-p", "Frames=1-4", "-p", "MaxPasses=2",
            "-p", "SceneFile={T}/fixtures/refine.scene",
            "-p", "OutputPattern={W}/out/beauty_####.exr", "-p", "OutputVideo={W}/out/beauty.mp4"],
        env: NO_ENV, s3: None,
    };
    // summary shows the loop's condition, bound, variables, outputs and body.
    refine_summary: Case {
        name: "refine.summary",
        args: &["summary", "{T}/refine.yaml", "-p", "SceneFile={T}/fixtures/refine.scene"],
        env: NO_ENV, s3: None,
    };
    // summary --step for the loop.
    refine_summary_loop: Case {
        name: "refine.summary_loop",
        args: &["summary", "{T}/refine.yaml", "--step", "Refine",
            "-p", "SceneFile={T}/fixtures/refine.scene"],
        env: NO_ENV, s3: None,
    };
    // EncodeVideo run alone, with the loop's outputs given in their declared
    // types: one value for LAST, the whole list for APPEND.
    refine_step_inputs: Case {
        name: "refine.step_inputs",
        args: &["run", "{T}/refine.yaml", "--step", "EncodeVideo", "-p", "Frames=1-4",
            "--step-inputs",
            r#"{"Steps.Refine.Output.FinalSamples": 256, "Steps.Refine.Output.NoisyFrameCounts": [2, 1, 0], "Steps.Refine.Output.MeanNoise": [0.0275, 0.0225, 0.015]}"#,
            "-p", "SceneFile={T}/fixtures/refine.scene",
            "-p", "OutputPattern={W}/out/beauty_####.exr", "-p", "OutputVideo={W}/beauty.mp4"],
        env: NO_ENV, s3: None,
    };
    // --maximum-tasks applies to each body Step instance: Refine[0].RenderPass
    // runs 2 of its 4 Tasks. CheckPass reads none of RenderPass's outputs, so
    // it still runs, finds frame 3 not rendered, and fails the loop.
    refine_maximum_tasks: Case {
        name: "refine.maximum_tasks",
        args: &["run", "{T}/refine.yaml", "-p", "Frames=1-4", "--maximum-tasks", "2",
            "-p", "SceneFile={T}/fixtures/refine.scene",
            "-p", "OutputPattern={W}/out/beauty_####.exr", "-p", "OutputVideo={W}/out/beauty.mp4"],
        env: NO_ENV, s3: None,
    };
    // The flag rules for a loop: --tasks, --task-param and an explicit
    // --maximum-tasks are rejected with --step naming the loop, and --step
    // naming a body Step names its loop.
    refine_loop_tasks: Case {
        name: "refine.loop_tasks",
        args: &["run", "{T}/refine.yaml", "--step", "Refine", "--tasks", "0",
            "-p", "SceneFile={T}/fixtures/refine.scene",
            "-p", "OutputPattern={W}/out/beauty_####.exr", "-p", "OutputVideo={W}/out/beauty.mp4"],
        env: NO_ENV, s3: None,
    };
    refine_loop_task_param: Case {
        name: "refine.loop_task_param",
        args: &["run", "{T}/refine.yaml", "--step", "Refine", "--task-param", "Frame=1",
            "-p", "SceneFile={T}/fixtures/refine.scene",
            "-p", "OutputPattern={W}/out/beauty_####.exr", "-p", "OutputVideo={W}/out/beauty.mp4"],
        env: NO_ENV, s3: None,
    };
    refine_loop_maximum_tasks: Case {
        name: "refine.loop_maximum_tasks",
        args: &["run", "{T}/refine.yaml", "--step", "Refine", "--maximum-tasks", "1",
            "-p", "SceneFile={T}/fixtures/refine.scene",
            "-p", "OutputPattern={W}/out/beauty_####.exr", "-p", "OutputVideo={W}/out/beauty.mp4"],
        env: NO_ENV, s3: None,
    };
    refine_body_step: Case {
        name: "refine.body_step",
        args: &["run", "{T}/refine.yaml", "--step", "CheckPass",
            "-p", "SceneFile={T}/fixtures/refine.scene",
            "-p", "OutputPattern={W}/out/beauty_####.exr", "-p", "OutputVideo={W}/out/beauty.mp4"],
        env: NO_ENV, s3: None,
    };
    // RFC 0013 iterative solver: step 1 overshoots, which halves Damping, and
    // the residual is under the tolerance after 8 iterations.
    solver: Case {
        name: "solver",
        args: &["run", "{T}/solver.yaml", "-p", "Mesh={T}/fixtures/mesh.txt",
            "-p", "WorkDir={W}/work", "-p", "Tolerance=0.01"],
        env: NO_ENV, s3: None,
    };
    // The same with --output json: the loop's record, with each iteration's
    // values, and one record per body Step instance.
    solver_json: Case {
        name: "solver.json",
        args: &["run", "{T}/solver.yaml", "-p", "Mesh={T}/fixtures/mesh.txt",
            "-p", "WorkDir={W}/work", "-p", "Tolerance=0.1", "--output", "json"],
        env: NO_ENV, s3: None,
    };
    // The loop run alone, with its dependency's output given on the command line.
    solver_step_inputs: Case {
        name: "solver.step_inputs",
        args: &["run", "{T}/solver.yaml", "--step", "Relax",
            "--step-inputs", r#"{"Steps.Prepare.Output.Residual": 0.5}"#,
            "-p", "Mesh={T}/fixtures/mesh.txt", "-p", "WorkDir={W}/work", "-p", "Tolerance=0.1"],
        env: NO_ENV, s3: None,
    };
    // RelaxStep fails in iteration 2, which fails the loop: the earlier
    // iterations' values are shown, and the job outputs are not evaluated.
    solver_body_fails: Case {
        name: "solver.body_fails",
        args: &["run", "{T}/solver.yaml", "-p", "Mesh={T}/fixtures/mesh.txt",
            "-p", "WorkDir={W}/work", "-p", "Tolerance=0.01"],
        env: &[("OPENJD_GOLDEN_SOLVER_FAIL_STEP", "2")], s3: None,
    };
    // StartDamping=0.0015: the overshoot in iteration 1 halves Damping to
    // 0.00075, under its minValue, so Damping's next fails the loop.
    solver_damping_collapses: Case {
        name: "solver.damping_collapses",
        args: &["run", "{T}/solver.yaml", "-p", "Mesh={T}/fixtures/mesh.txt",
            "-p", "WorkDir={W}/work", "-p", "StartDamping=0.0015"],
        env: NO_ENV, s3: None,
    };
    // Prepare's residual, 1.0, is under Tolerance=2, so Relax's enableIf is
    // false at run time: the loop is skipped, and --output json shows both of
    // its outputs as null (not [] for the APPEND one).
    solver_optional_skipped: Case {
        name: "solver_optional.skipped",
        args: &["run", "{T}/solver_optional.yaml", "-p", "Mesh={T}/fixtures/mesh.txt",
            "-p", "WorkDir={W}/work", "-p", "Tolerance=2", "--output", "json"],
        env: NO_ENV, s3: None,
    };
    // summary shows a loop pending on its dependency for its enableIf and start.
    solver_optional_summary: Case {
        name: "solver_optional.summary",
        args: &["summary", "{T}/solver_optional.yaml", "-p", "Mesh={T}/fixtures/mesh.txt",
            "-p", "WorkDir={W}/work"],
        env: NO_ENV, s3: None,
    };
    // RFC 0013 paginated listing: three keys in pages of two, so ListPage runs
    // twice, and ProcessPage fans out over the two manifests.
    s3_pages_two_pages: Case {
        name: "s3_pages.two_pages",
        args: &["run", "{T}/s3_pages.yaml",
            "-p", "Bucket=media", "-p", "Prefix=shots/", "-p", "WorkDir={W}/work"],
        env: &[("OPENJD_GOLDEN_S3_PAGE_SIZE", "2")], s3: Some("s3_two_keys"),
    };
    // An empty prefix: one ListPage instance reports Count 0, and ProcessPage
    // runs one Task over an empty manifest.
    s3_pages_empty: Case {
        name: "s3_pages.empty",
        args: &["run", "{T}/s3_pages.yaml",
            "-p", "Bucket=media", "-p", "Prefix=none/", "-p", "WorkDir={W}/work"],
        env: NO_ENV, s3: Some("s3_two_keys"),
    };
    // Without "Loop.Iteration == 0 or", the first while is false: zero
    // iterations, empty APPEND outputs, and a zero-Task ProcessPage.
    s3_pages_zero: Case {
        name: "s3_pages_zero",
        args: &["run", "{T}/s3_pages_zero.yaml",
            "-p", "Bucket=media", "-p", "Prefix=shots/", "-p", "WorkDir={W}/work"],
        env: NO_ENV, s3: Some("s3_two_keys"),
    };
}
