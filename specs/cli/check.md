# check Command

## Purpose

`openjd check <path>` validates a job template or environment template file against the
OpenJD 2023-09 specification. It reports whether the template passes all validation checks
or prints the error it found.

This is the simplest command — it parses, detects the template type, validates, and prints
a success or error message (with `CONTROL_FLOW`, after any null-discard warnings on stderr;
see [Null-discard warning](#null-discard-warning)). No job instantiation occurs, and Job
Parameter definitions are merged only with `--environment`. With
`ENV_PARAMS`, the success message follows lines naming the Environments that each Step
certainly leaves out ([Disabled Environments](#disabled-environments)), and `--environment`
checks a Job Template against the Environment Templates a queue would attach ([Checking
against Environment Templates](#checking-against-environment-templates)).

## Interface

```
openjd check <PATH> [--extensions <EXTENSIONS>] [--environment <PATH>]...
```

### Arguments

| Argument | Type | Required | Description |
|----------|------|----------|-------------|
| `path` | `PathBuf` | Yes | Path to the template file (YAML or JSON) |
| `--extensions` | `Option<String>` | No | Comma-separated extension names. Defaults to all supported. Empty string disables all. |
| `--environment` (alias `--env`) | `Vec<PathBuf>` | No | Environment Template files to check a Job Template against, in attachment order (repeatable). Rejected when `path` is an Environment Template. |

### CheckArgs Struct

```rust
#[derive(Args)]
pub struct CheckArgs {
    pub path: PathBuf,
    #[arg(long = "extensions")]
    pub extensions: Option<String>,
    #[arg(long = "environment", alias = "env")]
    pub environments: Vec<PathBuf>,
}
```

The struct uses clap's `Args` derive. `path` is a positional argument. `--extensions` is
optional with no default value at the clap level — the default is applied in `execute()`.

## Execution Pipeline

```
execute(args)
  │
  ├── Read file content via common::read_input_file()
  │   (single read that maps errors to:
  │    "does not exist" / "is not a file" / "Cannot read ...")
  │
  ├── Detect document type from file extension
  │   └── .json → DocumentType::Json, anything else → DocumentType::Yaml
  │
  ├── Parse to serde_json::Value via parse::document_string_to_object()
  │
  ├── Extract specificationVersion string from the parsed value
  │
  ├── Resolve extensions list
  │   ├── --extensions "" → empty vec (no extensions)
  │   ├── --extensions "A,B" → vec!["A", "B"]
  │   └── (not provided) → every ModelExtension::ALL name (TASK_CHUNKING, REDACTED_ENV_VARS,
  │       FEATURE_BUNDLE_1, EXPR, WRAP_ACTIONS, ENV_PARAMS, CONTROL_FLOW)
  │
  ├── Parse specificationVersion into TemplateSpecificationVersion
  │
  ├── Dispatch on template type
  │   ├── Job template → parse::decode_job_template_with_warnings(value, extensions, caller_limits)
  │   │   ├── Print its warnings to stderr as "WARNING: <path>: <message>"
  │   │   │   (see Null-discard warning below)
  │   │   ├── With --environment: decode each Environment Template (an error
  │   │   │   names the file), openjd_model::merge_job_parameter_definitions and each
  │   │   │   merged definition's validate_satisfiable(),
  │   │   │   then openjd_model::check_environment_templates(job_template, attached, ctx);
  │   │   │   print its warnings to stderr as "WARNING: <path>: <message>"
  │   │   └── When the Job Template or an attachment lists ENV_PARAMS:
  │   │       openjd_model::known_environment_statuses(job_template, attached, ctx);
  │   │       print the Environments each Step certainly leaves out (see
  │   │       [Disabled Environments](#disabled-environments))
  │   └── Environment template → reject --environment, then
  │       parse::decode_environment_template(value, extensions, caller_limits)
  │
  └── Print "Template at '<path>' passes validation checks."
```

## Null-discard warning

With `CONTROL_FLOW`, template validation warns where the Expression Language would discard
a skipped producer's `null` silently (RFC 0011 §Validation item 7, Template Schemas §7.4):
a `{{ }}` expression interpolated into text, a whole-field list item or optional field, or
a whole-field action `command` or embedded-file `data` (where this implementation turns a
`null` into the empty string),
whose static type includes `nulltype` and that reads a `Steps.*` value of a Step with an
`enableIf`, or a `LAST` output of a loop with `while`, directly or through a `let`
binding. `check` prints each warning of a valid Job Template to stderr, before any
`--environment` warning, and still passes:

For `args: ["--size {{Steps.P.Output.X}}"]` in Step `steps[1]`, where Step `P` has an
`enableIf`:

```
WARNING: steps[1] -> script -> actions -> onRun -> args[0]: Expression 'Steps.P.Output.X' can be null and reads Steps.P.Output.X, which can be null; here a null becomes the empty string. Handle the null with an 'or' default, such as 'Steps.P.Output.X or <default>', or a conditional expression whose branches cannot be null.
Template at 'job.yaml' passes validation checks.
```

The path is relative to the Job Template, with or without `--environment`, while an
`--environment` warning's path starts with the document (`JobTemplate -> ...`), so the two
kinds look different in one stream. The warnings come in the order validation finds them,
which is not document order. They are printed before the Environment Templates are read, so
they appear even when an `--environment` check then fails, before its `ERROR:` line and
with exit status 1. An invalid Job Template prints its errors and no warning. The positions and messages are in
[validation.md](../model/validation.md#the-null-discard-warning-control_flow-rfc-0011).
`openjd run` and `openjd summary` validate the same template but do not print these
warnings.

## Disabled Environments

With `ENV_PARAMS`, an Environment's own `enableIf` (§4 item 6) and its `exclusiveGroup` (§4
item 7) can keep a Step's Sessions out of it. For a valid Job Template, `check` prints to
stdout, before the success line, what `openjd_model::known_environment_statuses` knows of
this for certain before the Job is created, given the `--environment` attachments (none
without it). When neither the Job Template nor any attachment lists `ENV_PARAMS`, no
Environment can be left out this way, and `check` does not compute the statuses. For each Step, in order, it prints one line naming the Environments its
`enableIf` disables, then one line for each Environment that an earlier one of its
`exclusiveGroup` supersedes, naming the winner when it is known:

```
Step 'S': enableIf: false disables Environments 'Off' (jobEnvironments), 'Scratch' (stepEnvironments) for its Sessions.
Step 'S': exclusiveGroup 'G' supersedes Environment 'B' (jobEnvironments) with 'A' (jobEnvironments) for its Sessions.
```

With `CONTROL_FLOW`, a loop's body Steps get lines too, named `Step 'B' (body Step of loop
'L')`, and a Step, or a body Step of a loop, whose own `enableIf` or whose loop's `enableIf`
is the boolean scalar `false` gets none: it is skipped and has no Sessions (RFC 0011
`<Environment>` item 3). A body Step of a loop whose `while` is the scalar `false` still
gets its lines, as for any loop whose iterations are not known before it runs.

Environments are named in Session order and labeled by where they come from: an attached one
with its document's name (its path, or `EnvironmentTemplate[i]`), then `jobEnvironments`,
then the Step's `stepEnvironments`. An Environment whose state is not certain is not listed,
nor is one that the Step declines with a disabled entry (§3.2 item 3.2). A Job Template with
no such Environment prints only the success line. The lines are informational: a listed
Environment still applies to the Step (§3.2 constraint 7). `openjd summary` shows each
Step's Environments with the Job Parameter values (see [summary.md](summary.md)).

## Checking against Environment Templates

§3.2 lets a validator that is given the Environment Templates a queue will attach check
constraints 5–7 before the Job is created. `--environment` does that for a Job Template. The
templates are attached in the order given, each labeled with its path as given when job
creation accepts that as a label (`AttachedEnvironmentTemplate::is_valid_label`), the path
does not repeat an earlier one, and it does not start with `EnvironmentTemplate[`; otherwise
it is named by its position, `EnvironmentTemplate[i]`, so any path works and one file may be
given twice (as for `openjd run`, see [run.md](run.md)), and a file that does not parse or
validate is named in the error (`Environment Template '<path>': ...`). With `CONTROL_FLOW`,
the per-Step checks of Environment selection are made only for a Step known to be enabled
([validation.md](../model/validation.md#known-to-be-enabled-control_flow)); for any other
Step they are left to `openjd run`, except the attachment-level errors. The errors in a Step's
own fields that the attachments make through `Job.EnvNames` are reported whatever its
`enableIf` and, for a body Step, its loop's `enableIf` and `while` (RFC 0011 Validation item 10). An enabled entry's
ambiguous name is one of the per-Step checks, since Template Schemas §3.2.1 item 3 makes it an
error only for an enabled entry, and so is an ambiguous attachment's parameter that no Step
can supply, a constraint 7 error of each Step it applies to. `check` then:

1. merges the Job Parameter definitions of the Job Template and the Environment Templates
   (`openjd_model::merge_job_parameter_definitions`, §1.2.1), so a conflicting definition is
   reported as `openjd run` reports it, and checks that each merged definition's constraints
   can be met (`MergedParameterDefinition::validate_satisfiable`: a range with no values, no
   common `allowedValues`, or a STRING default outside them). It reports every such
   definition, one line each, as one `Validation error`, the lines `openjd run` prints first;
   `openjd run` then adds what it finds checking each value. A default that breaks another
   merged constraint, such as a list default longer than the merged `maxLength`, is checked
   only by `openjd run`, as a value;
2. runs `openjd_model::check_environment_templates`, the checks of job creation that need
   no Job Parameter values (see
   [job-creation.md](../model/job-creation.md#check_environment_templates)), and prints its
   warnings to stderr as `WARNING: <path>: <message>`.

An error is one `Submission` validation error whose paths start with the document (`JobTemplate`,
or the Environment Template's path or positional name), with the messages `openjd run` reports for
the same submission, except, with `CONTROL_FLOW`, the errors that template validation reports
whatever skips the field, such as a loop's `until`, which `openjd run` evaluates only when the
field is reached, and the messages of a loop's `maxIterations`, `initial` values and first
`while`, which are template validation's. With `CONTROL_FLOW` an error that stops Job creation
(an abort) is reported alone, where `openjd run` also reports the errors it found before it (see
[job-creation.md](../model/job-creation.md#check_environment_templates)). As
in `openjd run`, a Step with an error from §7.4.1 steps 2–4 is stopped: its value, constraint 7,
single-layer and host-requirement errors, and the errors of attachments that only it applies, are
reported once that error is fixed. A single-layer or host-requirement error names only what is
certain without Job Parameter values, so `openjd run` can name more. Format-string values,
non-literal `default`s and host requirements, and `enableIf`s not known before the Job is created
need Job Parameter values, so only `openjd run` checks them. Without `--environment`, `check` makes
no assumption about which Environments a queue attaches and runs none of these checks.

## Caller-Limits Policy

Every decode call passes `common::caller_limits()` — the library defaults
plus `max_resolved_arg_len` set to `common::DEFAULT_MAX_ARG_LEN` (32K
characters, uniform across platforms). Template Schemas §5.1/§5.2 set no
maximum of their own but note the OS imposes one; the CLI surfaces
hopeless values at `check` time whenever an action `command`/`args` value
is *guaranteed* to exceed the cap (the lower bound of every possible
resolution is over it). 32K is an opinionated *reasonable default*, not
an encoding of any particular OS limit — the real OS limits are measured
in different units (Linux `MAX_ARG_STRLEN` is bytes; the Windows command
line is UTF-16 code units), so no character count maps exactly onto
them. 32K characters is at most 128 KiB of UTF-8 (within Linux's
per-string limit) and approximately the Windows command-line capacity;
the OS itself and the worker's run-time enforcement remain
authoritative. The cap bounds each single argument — nothing bounds the
argv element count or the argv total (`ARG_MAX`-style budgets are
possible future work). Library users of `openjd-model` get no cap by
default — this is CLI policy.

`caller_limits()` also sets `max_loop_value_bytes` to
`common::DEFAULT_MAX_LOOP_VALUE_BYTES`, EXPR's default memory limit of 100,000,000 bytes,
for `CONTROL_FLOW` loops (RFC 0013 §Limits item 4 requires at least 1 MiB), measured as that
item says, by JSON serialization (a float as its number): the same number as EXPR's memory
limit, so a loop's values, by that measure, are about what one expression may build, and
without a cap they grow with every iteration.
The two measures differ (a string of `"` characters is twice as long in JSON), so a value an
expression can read may still be over it. A loop over it fails with `Loop 'L': its loop variable and loop output
values total <n> bytes, over the limit of 100000000 bytes.` In a loop with a `parameterSpace`
the limit applies to each strand's values, as RFC 0013's floor does (`Loop 'L' strand [T=2]:
the strand's loop variable and loop output values total <n> bytes, ...`). The strand limit of
RFC 0013 §Limits item 6 is the strands' `job::strand_charge` within EXPR's memory limit,
`max_eval_memory_bytes` (`specs/model/job-creation.md` § Loops, Limits), which charges the
strands' loop parameter values at their size: at the CLI's default, 7,659 strands for a loop
with one `INT` loop parameter and one loop output, and 396 for one with 16 `STRING` loop
parameters of 1,024 characters. The CLI's `max_loop_memory_bytes` (16 GiB) also caps every
loop at 1,818 strands, so that each strand may hold RFC 0013 §Limits item 4's 1 MiB of
loop values (`specs/model/job-creation.md` § Loops, Limits, "The floor for every strand"):
a loop with one `INT` parameter and one loop output has at most 1,818 (453 on a 32-bit
build).

It sets `max_job_output_bytes` to `common::DEFAULT_MAX_JOB_OUTPUT_BYTES`, the same
100,000,000 bytes, for `CONTROL_FLOW` job outputs (RFC 0011 §Job outputs item 7 requires
at least 1 MiB), measured the same way. An output that would take the Job's total over it
fails with `Job output 'X': the Job's job output values would total <n> bytes, over the
limit of 100000000 bytes.` and the `value` line ([job-outputs.md](../model/job-outputs.md)).

What a loop holds in memory is a multiple of that measure, so `caller_limits()` also sets
`max_loop_memory_bytes` to `common::DEFAULT_MAX_LOOP_MEMORY_BYTES`, 16 GiB: **an openjd-rs
limit that the RFCs do not state**, on the memory a loop's values take, measured as the
process holds them, with the symbol tables of its body Step instances and each copy counted
(`specs/model/job-creation.md` § Limits). It is well above what a loop within RFC 0013's
1 MiB floor takes: it refuses one only when its body Step instances' tables hold many copies
of its values, counting each copy in the running instance's table 8 times and 2 more for each
of its Step Environments. That is a few copies when its floats keep spellings near 1,024
characters (for example one body Step whose table holds `Loop.V`, `RawLoop.V` and a
step-level `let` copy of it, or one whose table holds only `Loop.V` and that has 5 Step
Environments) and hundreds for short values, or other large values the body Steps read (the
exact condition is in job-creation.md), which departs from
§Limits item 4's MUST in those templates. It counts a 64-byte slot per list element, more
than a stored `LIST[INT]` (8 bytes) or `LIST[BOOL]` (1 byte) element takes, so such lists are
refused well before they hold 16 GiB: 16 `LIST[INT]` variables of about 29 MB as JSON in all
are refused at about 2 GB of real memory. The `Steps.*` values added to a body Step instance
before its Tasks run, values a Session computes as it runs an action (such as script-level
`let` bindings), and path mapping's growth of a path are not counted. The limit is per loop, over every strand of it: a Job
holds every bound loop's start values at once. A loop over it fails as soon as the values
evaluated so far are over it, before they all take the memory, with `Loop 'L': its loop
variable and loop output values take <n> bytes of memory, counting each copy this
implementation holds, over its limit of 17179869184 bytes.`, or, as a body Step instance is
bound, `Loop 'L': the loop variable and loop output values of iteration <N>, with the symbol
tables of its body Step instances so far, take <n> bytes of memory, counting each copy this
implementation holds, over its limit of 17179869184 bytes.` (`usize::MAX` where `usize`
cannot hold 16 GiB.)

## Template Type Detection

The command determines whether the file is a job template or environment template by
parsing the `specificationVersion` field and calling `is_job_template()` or
`is_environment_template()` on the parsed version enum. This mirrors the Python CLI's
approach of inspecting the version string prefix (`jobtemplate-` vs `environment-`).

If the version string doesn't match any known pattern, the command reports an error with
the unrecognized version string.

## Error Handling

The function returns `Result<(), Box<dyn std::error::Error>>`. Errors propagate to `main()`
which prints them to stderr and exits with code 1. Error sources:

- File not found or not a regular file (checked explicitly before reading)
- File read failure (I/O error from `read_to_string`)
- Parse failure (malformed YAML/JSON)
- Missing `specificationVersion` field
- Unknown specification version
- Validation errors from `decode_job_template_with_warnings` or `decode_environment_template`
- `--environment` given with an Environment Template (`--environment applies only when
  checking a Job Template; this is an Environment Template.`)
- With `--environment`: an Environment Template that fails to read, parse, or validate, a
  Job Parameter merge conflict, and errors from `check_environment_templates`

Validation errors from the model crate include structured paths (e.g.,
`steps[0] -> script -> actions -> onRun -> command`) that help users locate the problem
in their template file.

## Differences from Python CLI

| Aspect | Python | Rust |
|--------|--------|------|
| Output formatting | `@print_cli_result` decorator, supports `--output` (human/json/yaml) | Plain `println!`, no `--output` flag |
| Return type | `OpenJDCliResult` dataclass with status/message | `Result<(), Box<dyn Error>>` |
| Common args | Uses `CommonArgument.PATH` for shared path argument | Defines `path` directly in `CheckArgs` |

The Rust `check` command does not support `--output` for structured output. The Python CLI
wraps the result in an `OpenJDCliResult` dataclass and formats it according to `--output`,
but for a simple pass/fail validation command, the structured output adds little value.
Adding `--output` support would be straightforward if needed for tooling integration.
