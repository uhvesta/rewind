use anyhow::{bail, Result};
use rewind_core::bazel_wrap::SecretScrubber;
use rewind_core::gradle::{CheckBuildOptions, GradleCheckBuildParams, GradleDiagnoseParams};
use rewind_core::schema::{CanonicalEvent, ClockEpoch, EventKind, RunRecord, RunStatus, RuntimeKind};
use rewind_core::snapshot::SnapshotMode;
use rewind_core::store::{
    env_store_dir, list_runs_across_stores, resolve_store_for_run as core_resolve_store_for_run,
    RunStore,
};
use rewind_core::where_state::reconstruct_where_from_store;
use rewind_core::why_no_repro::inspect_why_no_repro;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::process::Command;

const SUPPORTED_STRATEGIES: &[&str] = &[
    "pct",
    "pct-sync",
    "surgical",
    "wakeup",
    "conflict",
    "starve",
    "random",
];
const SUPPORTED_CHECK_STRATEGIES: &[&str] = &[
    "pct",
    "pct-sync",
    "surgical",
    "wakeup",
    "conflict",
    "starve",
    "exhaustive",
    "guided",
    "random",
    "all",
];

#[derive(Debug)]
pub enum ToolDispatchError {
    UnknownTool(String),
    InvalidParams(String),
    ExecutionError(String),
}

// Keep each command's typed inputs, schema and argv in sync. Only declared
// fields can become options, and positional arguments always follow "--".
// Every field carries a description; "" means "take it from `common_prop`".
// An optional `{...}` after the description is merged into the property schema.
macro_rules! cli_tool {
    ($params:ident, $name:literal, $command:literal, $description:literal,
     required [ $($req:literal),* ]
     options { $($(#[$attr:meta])* $field:ident : $ty:ty => $flag:literal, $doc:literal $(, $extra:tt)?);* $(;)? }
     switches { $($switch:ident : $sdoc:literal),* $(,)? }
     repeated { $($(#[$list_attr:meta])* $list:ident => $repeat:literal : $ldoc:literal),* $(,)? }
     $(positionals $pos:ident : $pdoc:literal $(, $pextra:tt)?)?) => {
        #[derive(Deserialize)]
        struct $params {
            #[serde(alias = "workingDir")]
            working_dir: Option<String>,
            $($(#[$attr])* $field: Option<$ty>,)*
            $(#[serde(default)] $switch: bool,)*
            $($(#[$list_attr])* #[serde(default, deserialize_with = "deserialize_string_or_vec")]
              $list: Vec<String>,)*
            $(#[serde(default, deserialize_with = "deserialize_string_or_vec")]
              $pos: Vec<String>,)?
        }

        impl $params {
            fn definition() -> Value {
                let mut properties = Map::new();
                properties.insert("working_dir".into(), json!({"type":"string"}));
                $(properties.insert(stringify!($field).into(), {
                    #[allow(unused_mut)]
                    let mut s = described(<$ty as CliValue>::schema(), $doc);
                    $(merge_schema(&mut s, json!($extra));)?
                    s
                });)*
                $(properties.insert(stringify!($switch).into(),
                    described(json!({"type":"boolean"}), $sdoc));)*
                $(properties.insert(stringify!($list).into(), described(strings_schema(), $ldoc));)*
                $(properties.insert(stringify!($pos).into(), {
                    #[allow(unused_mut)]
                    let mut s = described(strings_schema(), $pdoc);
                    $(merge_schema(&mut s, json!($pextra));)?
                    s
                });)?
                let required: Vec<&str> = vec![$($req),*];
                let mut schema = json!({"type":"object", "properties":properties,
                    "additionalProperties":false});
                if !required.is_empty() {
                    schema["required"] = json!(required);
                }
                json!({"name": $name, "description": $description, "inputSchema": schema})
            }

            fn args(&self) -> Vec<String> {
                let mut args = vec![$command.to_string(), "--json".to_string()];
                $(push_option(&mut args, $flag, self.$field.as_ref());)*
                $(if self.$switch {
                    args.push(format!("--{}", stringify!($switch).replace('_', "-")));
                })*
                $(for item in &self.$list {
                    if item.starts_with('-') {
                        args.push(format!("{}={}", $repeat, item));
                    } else {
                        args.extend([$repeat.to_string(), item.clone()]);
                    }
                })*
                $(if !self.$pos.is_empty() {
                    args.push("--".into());
                    args.extend(self.$pos.iter().cloned());
                })?
                args
            }

            fn dispatch(raw: Value) -> Result<Value, ToolDispatchError> {
                let p: Self = parse_params(raw)?;
                let bin = resolve_rewind_bin().map_err(err_exec)?;
                run_cli_json(&bin, &p.args(), p.working_dir.as_deref()).map_err(err_exec)
            }
        }
    };
}

fn strings_schema() -> Value {
    json!({"oneOf":[{"type":"string"},{"type":"array","items":{"type":"string"}}]})
}

fn described(mut schema: Value, doc: &str) -> Value {
    if !doc.is_empty() {
        schema["description"] = json!(doc);
    }
    schema
}

/// Copy keys of `extra` that `schema` does not already define.
fn merge_schema(schema: &mut Value, extra: Value) {
    if let (Some(dst), Value::Object(src)) = (schema.as_object_mut(), extra) {
        for (k, v) in src {
            dst.entry(k).or_insert(v);
        }
    }
}

/// Shared meaning of parameters that several tools forward to the same CLI
/// flag. `tool_definitions` fills any property lacking a description from
/// here (plus `enum` where clap restricts the values). Relative paths resolve
/// against `working_dir` because the child process runs there.
fn common_prop(name: &str) -> Option<Value> {
    let d = |s: &str| json!({ "description": s });
    let e = |s: &str, values: &[&str]| json!({ "description": s, "enum": values });
    Some(match name {
        "working_dir" => d("Directory the command runs in; relative paths in other arguments resolve against it. Relative values resolve against the server's cwd."),
        "runtime" => e("Target runtime (default `auto`: inferred from the target or project).", &["auto", "jvm", "python"]),
        "seed" => d("Base deterministic scheduler seed (default 0)."),
        "max_steps" => d("Max scheduler steps per execution (default 100000)."),
        "timeout_virtual" => d("Virtual-time timeout per execution, e.g. `30s` (default 30s)."),
        "wall_timeout" => d("Wall-clock watchdog per worker run: ms or a duration like `10s`, `2m`."),
        "store" => d("Run store directory (default `.rewind-rt/runs` under working_dir, or REWIND_STORE_DIR)."),
        "cp" => d("JVM: classpath string (platform path separator); default: resolved from Gradle/Maven."),
        "agent_jar" => d("JVM: path to `rewind-agent-all.jar` (default: the embedded jar)."),
        "junit" => d("JVM: launch the target through the JUnit Platform / JUnitCore runner."),
        "jvm_args" => d("JVM: extra JVM option(s) for the target process."),
        "include_packages" => d("JVM: package prefix(es) to include in Rewind bytecode instrumentation (--include-package)."),
        "exclude_packages" => d("JVM: package prefix(es) to exclude from Rewind bytecode instrumentation (--exclude-package)."),
        "target_bci_set" => d("Surgical breakpoints: JVM TargetBciSet path/JSON/spec, or Python file.py:line[@offset][,...] list (--target-bci-set)."),
        "jdk_vendor" => e("JVM: hermetic JDK vendor (cached via `rewind jdk-fetch`).", &["temurin", "zulu", "zulu-crac", "microsoft", "corretto", "openjdk"]),
        "jdk_version" => d("JVM: hermetic JDK major version (8, 11, 17, 19, 21, 25)."),
        "gradle_task" => d("JVM: Gradle test task (name or path, e.g. `:app:test`) used to resolve the test classpath."),
        "python" => d("Python: interpreter path."),
        "venv" => d("Python: virtualenv directory, e.g. `.venv`."),
        "runner" => e("Python: execution mode (default `auto`).", &["auto", "pytest", "unittest", "script"]),
        "preempt_on" => e("Python: scheduler hook granularity (default `shared-op`).", &["shared-op", "line", "instruction"]),
        "strategy" => e("Scheduling strategy (default `pct`).", SUPPORTED_CHECK_STRATEGIES),
        "depth" => d("PCT preemption depth (default 3)."),
        "granularity" => e("Preemption granularity (default `full`).", &["full", "sync"]),
        "clock_epoch" => e("Start the virtual clock near an edge-case epoch.", &["midnight", "leap_day", "y2038", "dst"]),
        "step_cost_ns" => d("Advance the virtual clock this many ns per scheduling step."),
        "sleep_jitter_pct" => d("Deterministic +/- percent jitter applied to sleeps."),
        "unmanaged" => e("Policy for threads outside Rewind's control.", &["adopt", "ignore", "fail"]),
        "executor_descriptors" => d("Path to JSON executor descriptors used to virtualize thread pools."),
        "queue_delay_max_ms" => d("Max artificial dispatch delay (ms) for executor/queue tasks."),
        "fault_spec" => d("Fault rule(s): JSON file path, inline JSON, or an inline rule."),
        "fault_inject" => d("Fault-injection mode(s) at external boundaries, e.g. `net-error`, `proc-latency`, `all`."),
        "test_order_seed" => d("Deterministically shuffle test order with this seed."),
        "debug" => d("Verbose worker debug logging."),
        "jobs" => d("Parallel worker processes."),
        "gradle_args" => d("Extra Gradle CLI argument(s)."),
        "criu_vm" => d("Lima/VM instance name for VM-backed modes."),
        "snapshot_mode" => e("Snapshot mode for forking/probing (default `none`; `turbo` = in-process prefix replay, no process image; `criu` and `vm` are not implemented and are refused).", &["none", "turbo", "criu", "vm"]),
        "snapshot_threshold_steps" => d("Only snapshot runs longer than this many steps."),
        "no_warm_pool" => d("Disable the warm JVM/Python worker pool."),
        "deciding_step" => d("Known deciding step to start the proof search from."),
        "port_isolation" => d("Give each worker a private port range so parallel runs do not collide."),
        "expected_signature" => d("Expected failure signature expression(s), e.g. `exception:AssertionError`, `message:race`; only matching failures count."),
        "signature_file" => d("Path to an expected-signature JSON file (e.g. from `rewind_import_failure`)."),
        _ => {
            if let Some((_, doc)) = CHECK_SWITCH_DOCS.iter().find(|(k, _)| *k == name) {
                return Some(d(doc));
            }
            return None;
        }
    })
}

trait CliValue {
    fn schema() -> Value;
}

impl CliValue for String {
    fn schema() -> Value {
        json!({"type":"string"})
    }
}

impl CliValue for u64 {
    fn schema() -> Value {
        json!({"type":"integer","minimum":0})
    }
}

fn push_option(args: &mut Vec<String>, flag: &str, value: Option<impl ToString>) {
    if let Some(value) = value {
        let s = value.to_string();
        if s.starts_with('-') {
            args.push(format!("{flag}={s}"));
        } else {
            args.extend([flag.to_string(), s]);
        }
    }
}

cli_tool!(WhyFailedParams, "rewind_why_failed", "why-failed",
    "Explain a failed Gradle build: joins `build/reports/rewind/` artifacts (failure report, cache fingerprint diffs, task I/O manifests) and an optional console log into an upstream causal chain with missing-producer hints and Kotlin/Groovy fixes.\nWhen to call: After a Gradle build (not one flaky test) failed and you need the first causal task, before editing build scripts.\nReturns: causal chain, first changed upstream task, fix suggestions, and `next` pointers.\nWhat to do next: Apply the suggested wiring fix, then verify with `rewind_gradle_check_build(seeds >= 10)`.",
    required []
    options {
        #[serde(alias = "dir", alias = "projectDir")] project_dir: String => "--dir", "Gradle project directory (default `.` = working_dir).";
        log: String => "--log", "Path to a Gradle console log file to correlate (a file path, not inline text).";
    }
    switches { bytecode_lint: "Also run the static bytecode lint over compiled classes; findings are reported separately (`concurrencyFindings`, `gradleStaticFindings`), are not linked to the failure and never change `status`. Can be slow on large projects." }
    repeated {}
);

cli_tool!(AuditClasspathParams, "rewind_audit_classpath", "audit-classpath",
    "Diagnose JVM linkage errors (`NoSuchMethodError`, `NoClassDefFoundError`, `ClassNotFoundException`) and shadowed classes/resources across a classpath, naming winning vs shadowed JARs.\nWhen to call: When a test or build fails with a linkage error, or duplicate classes are suspected.\nReturns: `verdict` (clean/conflict/incomplete/unusable), `missingEntries`/`unreadableEntries` with `entryProblems`, `classpathSource` (explicit, cached Gradle probe, or heuristic discovery), answers to each `symbol`/`error` query, `duplicatePairs` aggregated per winner/shadowed pair (identical duplicates are not conflicts), the full `duplicates` list, `fixHints`, and `next` pointers.\nWhat to do next: Align or exclude the conflicting dependency and re-run the failing test; `rewind_check(shuffle_classpath=true)` tests order sensitivity.",
    required []
    options {
        #[serde(alias = "dir", alias = "projectDir")] project_dir: String => "--dir", "Project directory whose classpath is discovered when `classpath` is omitted (default working_dir).";
        #[serde(alias = "cp")] classpath: String => "--cp", "Explicit classpath string (platform path separator).";
    }
    switches {
        include_metadata: "Also report benign metadata duplicates (META-INF/*, module-info.class, LICENSE*).",
        allow_missing: "Accept a partial audit when some classpath entries are missing or unreadable; without it `verdict` is `incomplete` (CLI exit 2). No readable entry is always `unusable`.",
    }
    repeated {
        #[serde(alias = "symbols")] symbol => "--symbol" : "Symbol or class query(ies), e.g. `com.example.Foo#bar`.",
        #[serde(alias = "errors")] error => "--error" : "JVM linkage error message(s) to explain, e.g. `NoSuchMethodError: com.example.Helper.run`.",
    }
);

cli_tool!(VerifyCacheParams, "rewind_verify_cache", "verify-cache",
    "Prove whether Gradle task outputs are relocatable through the build cache: fills a cache from one workspace, rebuilds in a differently named copy, checks FROM-CACHE hits and byte-diffs outputs.\nWhen to call: When cache misses or differing artifacts appear across checkouts or CI agents.\nReturns: `verdict` (relocatable | not_relocatable | not_reproducible | inconclusive; `relocatable` is true only for relocatable), `verdictReason`, `cacheEntriesStored`, `comparedOutputs`/`identicalOutputs`, only the differing output entries, and `next` pointers. Inconclusive means nothing was proven (no FROM-CACHE hit and nothing stored, or no outputs compared).\nWhat to do next: Apply the suggested `@PathSensitive(RELATIVE)`/normalization fix and re-run this tool.",
    required []
    options {
        #[serde(alias = "dir", alias = "projectDir")] project_dir: String => "--dir", "Gradle project directory (default `.` = working_dir).";
        max_entries: u64 => "--max-entries", "Max entry diffs per artifact comparison (default 64).";
    }
    switches {}
    repeated {
        #[serde(alias = "output_paths")] output_path => "--output-path" : "Output path(s), relative to the project, to byte-compare.",
        #[serde(alias = "gradleArgs")] gradle_args => "--gradle-arg" : "",
    }
    positionals tasks : "Gradle task(s) to verify (default `build`)."
);

cli_tool!(VerifyInputsParams, "rewind_verify_inputs", "verify-inputs",
    "Catch undeclared Gradle task inputs by running one task inside an allowlist sandbox that hides files not declared as inputs.\nWhen to call: When a task's up-to-date or cache behavior is wrong, or a build passes locally but fails in CI/hermetic environments.\nReturns: missing (undeclared) paths, the sandbox mode used, `@InputFile`-style suggestions, and `next` pointers.\nWhat to do next: Declare the reported inputs in the build script and re-run until nothing is missing.",
    required ["task"]
    options {
        #[serde(alias = "dir", alias = "projectDir")] project_dir: String => "--dir", "Gradle project directory (default `.` = working_dir).";
        fingerprints: String => "--fingerprints", "Path to `cache-fingerprints.json` or `task-io-manifest.json` with the declared inputs.";
        sandbox: String => "--sandbox", "Sandbox mode (default `auto`).", {"enum":["auto","symlink","sandbox-exec","bwrap"]};
        criu_vm: String => "--criu-vm", "Lima/VM instance name for `vm`/`vm_offline`.";
    }
    switches { vm: "Run the task in a read-only allowlist VM / Linux namespace.", vm_offline: "Also drop non-loopback network after dependency warmup." }
    repeated { allow => "--allow" : "Extra project-relative or absolute path(s) to allow in the sandbox.", #[serde(alias = "gradleArgs")] gradle_args => "--gradle-arg" : "" }
    positionals task : "The Gradle task to verify, e.g. `:compileJava`.", {"minItems":1}
);

cli_tool!(TriageParams, "rewind_triage", "triage",
    "Classify why a test or recorded run failed (`order_dependency`, `infrastructure`, `environment_failure`, `harness_error`, `outside_managed_boundary`, `statistical_hypothesis`, `concurrency_or_timing`, `deterministic_failure`) from a stored run, an offline log, or bounded live probes.\nWhen to call: First, before spending schedule seeds on a failing test. Give at least one of `run_id`, `log`, `target`.\nReturns: `TriageReport` with the classification, evidence, and `next` commands.\nWhat to do next: Follow `next`: `concurrency_or_timing` -> `rewind_check`; `order_dependency` -> `rewind_bisect_order`; `statistical_hypothesis` -> pin RNG/alpha; `environment_failure` -> fix the collision/resource.",
    required []
    options {
        #[serde(alias = "runId")] run_id: String => "--run-id", "Recorded run ID (or unique >= 4 char prefix) to classify without re-running.";
        log: String => "--log", "Path to a build/test console log file (a file path, not inline text).";
        suite: String => "--suite", "Enclosing suite/module target to compare against the isolated test.";
        #[serde(alias = "seeds", alias = "orderSeeds")] order_seeds: u64 => "--order-seeds", "Number of test-order probes for suite-level targets (default 3).";
        wall_timeout: String => "--wall-timeout", "";
        runtime: String => "--runtime", ""; seed: u64 => "--seed", ""; max_steps: u64 => "--max-steps", "";
        timeout_virtual: String => "--timeout-virtual", ""; store: String => "--store", "";
        cp: String => "--cp", ""; agent_jar: String => "--agent-jar", ""; jdk_vendor: String => "--jdk-vendor", "";
        jdk_version: u64 => "--jdk-version", ""; #[serde(alias = "gradleTask")] gradle_task: String => "--gradle-task", "";
        python: String => "--python", ""; venv: String => "--venv", ""; runner: String => "--runner", "";
        preempt_on: String => "--preempt-on", "";
    }
    switches { junit: "" }
    repeated { jvm_args => "--jvm-arg" : "" }
    positionals target : "Test target(s) to probe, e.g. `pkg.FooTest#bar` or `tests/test_x.py::test_y`."
);

cli_tool!(BisectOrderParams, "rewind_bisect_order", "bisect-order",
    "Delta-debug test-order pollution: runs prefixes of the ordered `tests` under Rewind to find the minimal polluter list that makes the victim (last test, or `victim`) fail.\nWhen to call: When a test passes alone but fails after others (triage says `order_dependency`).\nReturns: minimal failing order, polluter(s), victim, run IDs, and `next` pointers.\nWhat to do next: Inspect the polluter for leaked static/global state, fix it, and re-run with the same order.",
    required ["tests"]
    options {
        victim: String => "--victim", "Explicit victim test (skips the search and minimizes the prefix before it).";
        test_order_seed: u64 => "--test-order-seed", "Shuffle `tests` with this seed before bisecting.";
        max_runs: u64 => "--max-runs", "Max uncached test executions (default 100).", {"minimum":1};
        strategy: String => "--strategy", ""; depth: u64 => "--depth", ""; granularity: String => "--granularity", "";
        clock_epoch: String => "--clock-epoch", ""; step_cost_ns: u64 => "--step-cost-ns", "";
        sleep_jitter_pct: u64 => "--sleep-jitter-pct", ""; unmanaged: String => "--unmanaged", "";
        executor_descriptors: String => "--executor-descriptors", ""; queue_delay_max_ms: u64 => "--queue-delay-max-ms", "";
        runtime: String => "--runtime", ""; seed: u64 => "--seed", ""; max_steps: u64 => "--max-steps", "";
        timeout_virtual: String => "--timeout-virtual", ""; store: String => "--store", "";
        cp: String => "--cp", ""; agent_jar: String => "--agent-jar", ""; jdk_vendor: String => "--jdk-vendor", "";
        jdk_version: u64 => "--jdk-version", ""; #[serde(alias = "gradleTask")] gradle_task: String => "--gradle-task", "";
        python: String => "--python", ""; venv: String => "--venv", ""; runner: String => "--runner", "";
        preempt_on: String => "--preempt-on", "";
    }
    switches {
        junit: "", debug: "", detect_external_io: "", fail_on_external_io: "", clock_chaos: "", listdir_shuffle: "",
        hermetic_fs: "", fail_on_unhermetic_fs: "", scrub_env: "", gc_chaos: "", check_state_leak: "",
        detect_subprocess: "", detect_lock_cycles: "", detect_races: "", check_resource_leaks: "", cancel_chaos: "",
        seed_entropy: "", spurious_wakeups: "", stale_reads: "", timeout_chaos: "", interrupt_chaos: "",
        collection_shuffle: "", check_static_mutation: "", detect_port_leaks: "", detect_check_then_act: "",
        detect_fragile_asserts: "", shuffle_classpath: "", fail_on_unmanaged: ""
    }
    repeated { jvm_args => "--jvm-arg" : "", fault_spec => "--fault-spec" : "", fault_inject => "--fault-inject" : "" }
    positionals tests : "Ordered test list to delta-debug; the last one is the victim unless `victim` is set.", {"minItems":1}
);

cli_tool!(UnleashParams, "rewind_unleash", "unleash",
    "Hunt a compiled JVM test suite for flaky tests without being told which: runs an unperturbed baseline per test class, then NonDex, method/class order, clock/time-zone/locale and schedule probes chosen by a Thompson bandit; every failure is attributed to a test method, replayed to the same eventHash and paired with a passing twin before it is admitted. Nothing is compiled for you: test classes come from `test_classes` or each Gradle/Maven module's build output. Bazel and Python suites are reported as not executed.\nWhen to call: When there is no specific failing test and you want the flaky tests in a JVM project. Long-running (bounded by `time_budget`, default 15m).\nReturns: `verdict` (flaky_tests_found = CLI exit 1, no_flakes_found = exit 0, inconclusive = exit 2 with `inconclusiveReason`, e.g. nothing compiled or every class failed its baseline), `flakes` (testId, category, failure, run ids, `repro` command, `fixHint`), `unconfirmed` leads (not admitted), baseline failures, probes per arm, the `rewind-proof/v1` report, and `next` pointers.\nWhat to do next: Run each flake's `repro` command; for concurrency flakes `rewind_where` on the fail run id, for order-dependent victims `rewind bisect-order`.",
    required []
    options {
        #[serde(alias = "dir", alias = "projectDir")] project_dir: String => "--dir", "Repository root to hunt in (default `.` = working_dir).";
        budget: u64 => "--budget", "Max probe executions; baselines, replays and twins are not counted (default 0 = auto).";
        seed: u64 => "--seed", "Seed for bandit allocation (default 0).";
        #[serde(alias = "maxSteps")] max_steps: u64 => "--max-steps", "";
        profiles: String => "--profiles", "Path to a JSON `Vec<TestRiskProfile>` overriding static profiles.";
        candidates: String => "--candidates", "Offline mode: path to a JSON `Vec<FlakeCandidate>` gated against `store` only (no probes run).";
        out: String => "--out", "Path to write the full report JSON.";
        cp: String => "--cp", "JVM classpath for the tests (main + test classes + dependencies). Without it a Gradle module's classpath is resolved through Gradle.";
        store: String => "--store", "Run store for probe and evidence runs (default `REWIND_STORE` or `.rewind-rt/runs`).";
        #[serde(alias = "timeBudget")] time_budget: String => "--time-budget", "Wall-clock budget, e.g. `15m` (default) or `90s`.";
    }
    switches { plan_only: "Enumerate and profile test classes and return the probe plan without running any JVM." }
    repeated {
        #[serde(alias = "testClasses")] test_classes => "--test-classes" : "Compiled test-class directory(ies) to hunt in.",
        #[serde(alias = "includePackages", alias = "include_package", alias = "includePackage")] include_packages => "--include-package" : "",
        #[serde(alias = "excludePackages", alias = "exclude_package", alias = "excludePackage")] exclude_packages => "--exclude-package" : "",
        include => "--include" : "Only hunt test classes matching these globs (`*`, `?`).",
        exclude => "--exclude" : "Skip test classes matching these globs.",
    }
);

cli_tool!(AuditBytecodeParams, "rewind_audit_bytecode", "audit-bytecode",
    "Statically scan compiled `.class` dirs/JARs (no JVM run) for concurrency hazards (unsynchronized shared writes, lock issues) and, with `gradle`, Gradle build hazards.\nWhen to call: To find race candidates before running schedules, or to audit build-logic bytecode. Give `classpath`, `project_dir`, or `gradle=true` (scans working_dir).\nReturns: findings with class/method/field locations and `next` pointers.\nWhat to do next: Run `rewind_check` (e.g. `detect_races=true`) on tests that exercise the flagged code.",
    required []
    options {
        #[serde(alias = "dir", alias = "projectDir")] project_dir: String => "--project-dir", "Gradle project whose `build/classes`, `buildSrc`, `build-logic` roots are discovered.";
        #[serde(alias = "writeSummary")] write_summary: String => "--write-summary", "Path to write the class summary binary (e.g. `.rewind/class-summary-v1.bin`).";
        #[serde(alias = "javaRelease")] java_release: u64 => "--java-release", "Java release used for multi-release JARs.";
    }
    switches { gradle: "Enable Gradle build-hazard checks (nondeterministic APIs, unhermetic I/O, shared mutable state)." }
    repeated { #[serde(alias = "cp")] classpath => "--classpath" : "Classpath root(s): `.class` files, directories, or `.jar`/`.zip`." }
);

cli_tool!(SliceCrashParams, "rewind_slice_crash", "slice-crash",
    "Map a JVM crash stack trace onto compiled bytecode and compute backward shared-read/mutator slices, producing a `TargetBciSet` of surgical breakpoints.\nWhen to call: With a stack trace from a flaky failure, to focus the schedule search. Needs `classpath` plus `stack_trace` or `stack_trace_file`.\nReturns: resolved frames, conflict sites, breakpoints, and `next` commands.\nWhat to do next: Feed `output_bci_set` to `rewind check --strategy surgical --target-bci-set`.",
    required ["classpath"]
    options {
        #[serde(alias = "stackTraceFile")] stack_trace_file: String => "--stack-trace-file", "Path to a file holding the stack trace.";
        #[serde(alias = "stackTrace")] stack_trace: String => "--stack-trace", "Inline stack trace text.";
        #[serde(alias = "outputBciSet")] output_bci_set: String => "--output-bci-set", "Path to write the `TargetBciSet` JSON.";
    }
    switches {}
    repeated { #[serde(alias = "cp")] classpath => "--classpath" : "Classpath root(s) to resolve frames against: `.class` files, directories, or JARs." }
);

cli_tool!(VerifyConfigCacheParams, "rewind_verify_config_cache", "verify-config-cache",
    "Prove Gradle Configuration Cache compatibility: a cold `--configuration-cache` build then a warm one, parsing problems and reuse.\nWhen to call: Before enabling the configuration cache, or when it is rejected or invalidated unexpectedly.\nReturns: store/reuse status, problems with remediations, and `next` pointers.\nWhat to do next: Apply the remediations and re-run until the warm build reuses the cache.",
    required []
    options {
        #[serde(alias = "dir", alias = "projectDir")] project_dir: String => "--dir", "Gradle project directory (default `.` = working_dir).";
        problems: String => "--problems", "Configuration-cache problems mode (default `fail`).", {"enum":["fail","warn"]};
    }
    switches {
        no_clear_cache: "Keep `.gradle/configuration-cache` before the cold run.",
        rerun_tasks: "Append `--rerun-tasks` to the cold run only, so UP-TO-DATE tasks execute and their execution-time problems are checked (`executionCoverage`).",
    }
    repeated { #[serde(alias = "gradleArgs")] gradle_args => "--gradle-arg" : "" }
    positionals tasks : "Gradle task(s) to verify (default `build`)."
);

cli_tool!(VerifyIcParams, "rewind_verify_ic", "verify-ic",
    "Detect incremental-compilation drift: compares `.class` ABI/bytecode from an incremental build with a clean `--rerun-tasks` build (Java, Kotlin, Scala).\nWhen to call: When behavior differs between incremental and clean builds, or stale classes are suspected.\nReturns: per-class discrepancies (bounded by `max_findings`) and `next` pointers.\nWhat to do next: Fix the task's input/output declarations or compiler settings, then re-run.",
    required []
    options {
        #[serde(alias = "dir", alias = "projectDir")] project_dir: String => "--dir", "Gradle project directory (default `.` = working_dir).";
        #[serde(alias = "maxFindings")] max_findings: u64 => "--max-findings", "Max class discrepancies to report (default 128).";
    }
    switches {}
    repeated {
        #[serde(alias = "class_dirs", alias = "classDirs")] class_dir => "--class-dir" : "Class output dir(s) to compare (default: auto-discovered).",
        #[serde(alias = "gradleArgs")] gradle_args => "--gradle-arg" : "",
    }
    positionals tasks : "Compile task(s) (default `classes testClasses`)."
);

cli_tool!(ImportFailureParams, "rewind_import_failure", "import-failure",
    "Convert a CI console log, JVM/pytest traceback, or JUnit XML report into an offline `capsule-v2.bin`, an `ExpectedSignature`, and an inferred `FaultSpecV1`.\nWhen to call: When a failure happened in CI and you only have its log or report. Give `input` (a file) or `log` (inline text).\nReturns: detected format, imported failures (target, frames, signals), written paths, and `next` commands.\nWhat to do next: Reproduce with `rewind_check(signature_file=..., fault_spec=...)` or `rewind_repro`.",
    required []
    options {
        input: String => "--input", "Path to a CI log or JUnit XML file.";
        log: String => "--log", "Inline log, traceback, or JUnit XML text (not a path).";
        select: String => "--select", "Which failure to export when the input holds several: 0-based index or exact test id (default: the first, with a notice).";
        #[serde(alias = "outCapsule")] out_capsule: String => "--out-capsule", "Path to write `capsule-v2.bin`.";
        #[serde(alias = "outSignature")] out_signature: String => "--out-signature", "Path to write the `ExpectedSignature` JSON.";
        #[serde(alias = "outFaultSpec")] out_fault_spec: String => "--out-fault-spec", "Path to write the inferred `FaultSpecV1` JSON.";
    }
    switches {} repeated {}
);

cli_tool!(ClassifyDiffParams, "rewind_classify_diff", "classify-diff",
    "Classify a failing test against a diff as `likely_regression`, `pre_existing_flake`, or `needs_verification` (DeFlaker-style impact analysis).\nWhen to call: When a test fails on a change and you must decide whether the change caused it. Give `diff`, `diff_text`, or `git_range`.\nReturns: diff summary and per-test verdicts with confidence and `next` commands.\nWhat to do next: `pre_existing_flake` -> debug with `rewind_check`; `likely_regression` -> inspect the changed lines the stack frames hit.",
    required []
    options {
        diff: String => "--diff", "Path to a unified diff file.";
        #[serde(alias = "diffText")] diff_text: String => "--diff-text", "Inline unified diff text.";
        #[serde(alias = "gitRange")] git_range: String => "--git-range", "Git range read via `git diff` in working_dir, e.g. `HEAD~1..HEAD`.";
        coverage: String => "--coverage", "Path to a `TestCoverageProfile` JSON (one or a list).";
        #[serde(alias = "testId")] test_id: String => "--test-id", "Failing test ID when `coverage` is not given.";
        #[serde(alias = "flakeAxis")] flake_axis: String => "--flake-axis", "Observed flake axis, e.g. `thread_or_async_schedule_race`, `test_order_pollution`.";
    }
    switches {}
    repeated { #[serde(alias = "stack_frames", alias = "stackFrames")] stack_frame => "--stack-frame" : "Stack frame(s) from the failure, e.g. `com.acme.Svc.pay(Svc.java:42)`." }
);

const CHECK_SWITCH_DOCS: &[(&str, &str)] = &[
    ("junit", "JVM only: run target via JUnit 5 Launcher (`--junit`)."),
    ("detect_external_io", "Opt-in: record EXTERNAL_IO events when tests cross unvirtualized network or subprocess boundaries."),
    ("fail_on_external_io", "Opt-in: fail runs that perform unvirtualized external I/O."),
    ("clock_chaos", "Opt-in: inject deterministic virtual-clock chaos jumps."),
    ("listdir_shuffle", "Opt-in: deterministically shuffle directory listing order."),
    ("hermetic_fs", "Opt-in: enable hermetic filesystem tracking/isolation."),
    ("fail_on_unhermetic_fs", "Opt-in: fail runs that perform unhermetic filesystem writes outside isolated roots."),
    ("scrub_env", "Opt-in: clear unrelated parent env vars and seed deterministic `USER`, `TZ`, `LANG`."),
    ("gc_chaos", "Opt-in: trigger deterministic GC/finalization pressure at scheduling points."),
    ("check_state_leak", "Opt-in: check for cross-test mutable state leaks across repeated runs."),
    ("detect_subprocess", "Opt-in: detect child subprocess spawning during test execution."),
    ("detect_lock_cycles", "Opt-in: detect potential lock-order inversion cycles across threads."),
    ("detect_races", "Opt-in: detect unsynchronized conflicting memory accesses across threads."),
    ("check_resource_leaks", "Opt-in: check for unclosed/leaked resources at test end."),
    ("cancel_chaos", "Opt-in: inject deterministic task/thread cancellation chaos."),
    ("seed_entropy", "Opt-in: perturb RNG / entropy sources deterministically across seeds."),
    ("spurious_wakeups", "Opt-in: inject deterministic spurious wakeups on condition variables and wait/notify primitives."),
    ("stale_reads", "Opt-in: perturb unsynchronized or volatile memory reads to expose stale-read visibility bugs."),
    ("timeout_chaos", "Opt-in: inject deterministic virtual-timeout expirations on timed waits, joins, and locks."),
    ("interrupt_chaos", "Opt-in: inject deterministic thread interruptions at interruptible blocking points."),
    ("no_cache", "Opt-in: bypass the deterministic pass-result cache (`--no-cache`)."),
    ("collection_shuffle", "Opt-in: deterministically shuffle unordered collection iteration order across seeds."),
    ("check_static_mutation", "Opt-in: check for static/global mutable field mutations across test runs."),
    ("detect_port_leaks", "Opt-in: detect leaked/unclosed network ports and sockets at test end."),
    ("detect_check_then_act", "Opt-in: detect check-then-act TOCTOU patterns on concurrent collections and state."),
    ("detect_fragile_asserts", "Opt-in: detect fragile assertions sensitive to ordering, timing, or formatting."),
    ("shuffle_classpath", "Opt-in: deterministically shuffle classpath/module discovery order across seeds."),
    ("fail_on_unmanaged", "Opt-in: fail runs that encounter unmanaged blocking operations."),
    ("no_warm_pool", "Disable the warm JVM/Python worker pool (`--no-warm-pool`)."),
    ("sql_row_shuffle", "Opt-in: deterministically shuffle unordered SQL query result row ordering across seeds (Python only)."),
    ("detect_fs_case_mismatch", "Opt-in: detect filesystem case-sensitivity mismatches across macOS/Windows and Linux (Python only)."),
    ("check_obstruction_freedom", "Opt-in: check solo obstruction-freedom and multi-thread livelock progress."),
    ("tz_chaos", "Opt-in: run each seed in a seeded non-default timezone (JVM only; excluded from --all-deterministic)."),
    ("locale_chaos", "Opt-in: run each seed in a seeded non-default locale (JVM only; excluded from --all-deterministic)."),
    ("fs_chaos", "Opt-in: inject deterministic filesystem latency and transient I/O errors (Python only; excluded from --all-deterministic)."),
    ("dns_chaos", "Opt-in: perturb DNS resolution ordering and transient failures (Python only; excluded from --all-deterministic)."),
    ("net_record", "Opt-in: record outbound/inbound network wire frames into run artifacts (Python only; excluded from --all-deterministic)."),
    ("net_replay", "Opt-in: replay recorded network wire frames deterministically offline (Python only; excluded from --all-deterministic)."),
    ("propagate_children", "Opt-in: propagate Rewind agent and deterministic seed into child subprocesses."),
    ("all_deterministic", "Opt-in: enable all zero-false-positive deterministic strategies (`pct`, `wakeup`, `pct-sync`, `conflict`, `starve`) and spec-legal detectors (`--seed-entropy`, `--spurious-wakeups`, `--stale-reads`, `--listdir-shuffle`, `--detect-lock-cycles`, `--detect-races`, `--check-state-leak`, `--collection-shuffle`, `--check-static-mutation`, `--detect-port-leaks`, `--detect-check-then-act`), excluding adversarial fault-injection modes."),
];

fn with_prove_options(mut properties: Value) -> Value {
    let worker_props = json!({
        "snapshot_mode": {"type":"string"},
        "gradle_task": {"type":"string"},
        "preempt_on": {"type":"string"},
        "fault_spec": strings_schema(),
        "queue_delay_max_ms": {"type":"integer","minimum":0},
        "jobs": {"type":"integer","minimum":1},
        "build": {"type":"boolean","description":"Build mode (same as `mode=\"build\"`): prove a Gradle task-order cause in-process."},
        "targeted": {"type":"boolean","description":"Build mode only: prioritize writer/reader task pairs from `hermeticity-report.json` / `task-io-manifest.json`."},
        "deciding_step": {"type":"integer","minimum":0},
        "unmanaged": {"type":"string"},
        "executor_descriptors": {"type":"string"},
        "no_warm_pool": {"type":"boolean"},
        "criu_vm": {"type":"string"},
        "snapshot_threshold_steps": {"type":"integer","minimum":0},
        "agent_jar": {"type":"string"},
        "jvm_args": strings_schema(),
        "jdk_vendor": {"type":"string"},
        "jdk_version": {"type":"integer","minimum":0},
        "venv": {"type":"string"},
        "runner": {"type":"string"},
        "expected_signature": strings_schema(),
        "signature_file": {"type":"string"}
    });
    if let (Value::Object(props), Value::Object(worker)) = (&mut properties, worker_props) {
        props.extend(worker);
    }
    properties
}

pub fn tool_definitions() -> Value {
    let mut check_props = match json!({
        "target": {
            "type": "string",
            "description": "Test or script target. Python: `tests/test_counter.py::test_counter_buggy` or `script.py`. JVM: `dev.rewind.examples.CounterTest#counterBuggy`."
        },
        "runtime": {
            "type": "string",
            "enum": ["auto", "python", "jvm"],
            "default": "auto",
            "description": "Target runtime (`auto` infers from target/working_dir; or explicit `python` / `jvm`)."
        },
        "working_dir": {
            "type": "string",
            "description": "Project root directory to execute the check command in."
        },
        "seeds": {
            "type": "integer",
            "minimum": 1,
            "maximum": 10000,
            "default": 50,
            "description": "Number of deterministic schedules to execute (default: 50; use >= 200 after fixing)."
        },
        "seed": {
            "type": "integer",
            "minimum": 0,
            "default": 0,
            "description": "Starting seed (default: 0)."
        },
        "strategy": {
            "type": "string",
            "enum": SUPPORTED_CHECK_STRATEGIES,
            "default": "pct",
            "description": "Scheduling strategy (`pct`, `pct-sync`, `surgical` (pass `target_bci_set` or set `REWIND_TARGET_BCI_SET` in the server environment), `wakeup`, `conflict`, `starve`, `exhaustive`, `guided`, `random`, or `all` for deterministic portfolio)."
        },
        "depth": {
            "type": "integer",
            "minimum": 1,
            "maximum": 16,
            "default": 3,
            "description": "PCT preemption depth bound (default: 3)."
        },
        "max_preemptions": {
            "type": "integer",
            "minimum": 0,
            "description": "Maximum context-switch preemptions for `strategy=\"exhaustive\"` (default: 2)."
        },
        "jobs": {
            "type": "integer",
            "minimum": 1,
            "description": "Parallel worker job count."
        },
        "store": {
            "type": "string",
            "description": "Override run store directory (defaults to .rewind-rt/runs or REWIND_STORE_DIR)."
        },
        "cp": {
            "type": "string",
            "description": "JVM only: explicit classpath passed via `--cp`."
        },
        "fault_inject": {
            "type": "array",
            "items": { "type": "string" },
            "description": "Opt-in deterministic fault-injection modes at external boundaries (e.g. `[\"net-latency\", \"net-error\", \"proc-latency\", \"proc-error\"]` or `[\"all\"]`)."
        },
        "clock_epoch": {
            "type": "string",
            "enum": ["midnight", "leap_day", "y2038", "dst"],
            "description": "Opt-in: start virtual clock near an edge-case epoch (`midnight`, `leap_day`, `y2038`, `dst`)."
        },
        "test_order_seed": {
            "type": "integer",
            "minimum": 0,
            "description": "Opt-in: deterministically shuffle test execution order using this seed."
        },
        "step_cost_ns": {
            "type": "integer",
            "minimum": 0,
            "description": "Opt-in: advance virtual clock by this many nanoseconds per scheduling step."
        },
        "sleep_jitter_pct": {
            "type": "integer",
            "minimum": 0,
            "description": "Opt-in: apply deterministic +/- percentage jitter to sleep durations."
        },
        "wall_timeout": {
            "type": "string",
            "description": "Wall-clock watchdog timeout per worker run (e.g. `5000`, `10s`, `2m`)."
        },
        "gradle_task": {"type":"string"},
        "gradle_args": strings_schema(),
        "include_packages": strings_schema(),
        "exclude_packages": strings_schema(),
        "jvm_args": strings_schema(),
        "target_bci_set": {"type":"string"},
        "preempt_on": {"type":"string"},
        "fault_spec": strings_schema(),
        "queue_delay_max_ms": {"type":"integer","minimum":0},
        "port_isolation": {"type":"boolean"},
        "expected_signature": strings_schema(),
        "signature_file": {"type":"string"}
    }) {
        Value::Object(map) => map,
        _ => unreachable!(),
    };
    if let Value::Object(extra) = json!({
        "max_steps": {"type":"integer","minimum":1},
        "timeout_virtual": {"type":"string"},
        "granularity": {"type":"string"},
        "unmanaged": {"type":"string"},
        "executor_descriptors": {"type":"string"},
        "python": {"type":"string"},
        "venv": {"type":"string"},
        "runner": {"type":"string"},
        "agent_jar": {"type":"string"},
        "jdk_vendor": {"type":"string"},
        "jdk_version": {"type":"integer","minimum":1}
    }) {
        check_props.extend(extra);
    }
    for (name, description) in CHECK_SWITCH_DOCS {
        check_props.insert(
            name.to_string(),
            json!({
                "type": "boolean",
                "default": false,
                "description": description
            }),
        );
    }

    let triage = TriageParams::definition();

    let defs = Value::Array(vec![
        json!({
            "name": "rewind_check",
            "description": "Run deterministic concurrency schedules (PCT depth=3 or random) on a Python (rewindpy) or JVM (rewindjvm) target to reproduce races, deadlocks, virtual-clock timeouts, unseeded randomness, or opt-in external-boundary I/O flakiness (`detect_external_io`, `fail_on_external_io`, `fault_inject`).\nWhen to call: First to capture a failing `runId` and `decidingStep`, and always after editing code with `seeds >= 200` to verify the fix holds across schedules. (For Gradle build task-order flakiness, use `rewind_gradle_check_build`.)\nReturns: `totalSchedules`, `passed`, `failed`, `validRuns`, `outcomeBreakdown` (`outcomeBreakdown.stepBudgetExhausted` counts runs that hit `max_steps`: censored, neither a pass nor a product failure; raise `max_steps` or inspect a livelock with `rewind_where`; see `stepBudgetExhaustedNote`), `confidenceBound95`, `whyNoRepro` (when no failure reproduces or `validRuns == 0`), `firstFailure` (`runId`, `seed`, `status`, `failure`), `failedRuns`/`harnessErrorRuns` (first 5; `failedRunsCount`/`harnessErrorRunsCount` give `total`/`returned`/`truncated`), `retainedPassingRunIds`, and root-cause analysis (`decidingStep`, `decidingRange`, `decidingEvent`, `firstDivergence`, `passingForkRunId`, `passingForkStep`).\nWhat to do next: If any seed fails, immediately call `rewind_where(run_id=firstFailure.runId, step=decidingStep)` before reading full files or editing code. Never edit code blind without inspecting `decidingStep`. If all runs pass without reproducing or `validRuns == 0`, inspect `whyNoRepro` or call `rewind_why_no_repro`.",
            "inputSchema": {
                "type": "object",
                "properties": Value::Object(check_props),
                "required": ["target"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "rewind_replay",
            "description": "Deterministically replay a recorded `run_id` from its binary `schedule.bin` and verify byte-exact SHA-256 `eventHash` parity.\nWhen to call: When you suspect external/uninstrumented non-determinism (wall clock, native threads, unpatched I/O, shared cross-test static state) or need to confirm a trace is 100% reproducible.\nReturns: `identical` (boolean), `parentRunId`, and `run` (including `eventHash` and `failure.divergence` if parity failed).\nWhat to do next: If `identical=true`, inspect `decidingStep` with `rewind_where`. If `identical=false`, immediately call `rewind_where(run_id=run.runId, step=run.failure.divergence.step)` to isolate the non-determinism leak.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "run_id": {
                        "type": "string",
                        "description": "Full run ID or unique prefix (>= 4 chars)."
                    },
                    "runtime": {
                        "type": "string",
                        "enum": ["auto", "python", "jvm"],
                        "default": "auto",
                        "description": "Optional runtime override (`auto` infers from stored `run.json`)."
                    },
                    "working_dir": {
                        "type": "string",
                        "description": "Working directory to execute replay in and resolve `.rewind-rt/runs` or `.rewind/runs`."
                    },
                    "store": {
                        "type": "string",
                        "description": "Override run store directory."
                    }
                },
                "required": ["run_id"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "rewind_fork",
            "description": "Replay a recorded `run_id` deterministically through `step`, then explore a new schedule (`seed`, `strategy`) from `step + 1` onward.\nWhen to call: To prove causality around `decidingStep` (e.g. confirming `step = decidingStep - 1` produces a passing interleaving while `decidingStep` fails), or to branch from a long deterministic prefix.\nReturns: Forked `RunRecord` (`runId`, `parentRunId`, `forkFromStep`, `status`, `seed`, `steps`, `eventHash`, `failure`).\nWhat to do next: Inspect the parent failing run at `forkFromStep + 1` with `rewind_where`, or fix the code and run `rewind_check(seeds >= 200)`.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "run_id": {
                        "type": "string",
                        "description": "Parent run ID or unique prefix (>= 4 chars)."
                    },
                    "step": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Replay identically through this step, then diverge at `step + 1`."
                    },
                    "runtime": {
                        "type": "string",
                        "enum": ["auto", "python", "jvm"],
                        "default": "auto",
                        "description": "Optional runtime override (`auto` infers from parent `run.json`)."
                    },
                    "seed": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Seed for the forked suffix schedule."
                    },
                    "strategy": {
                        "type": "string",
                        "enum": SUPPORTED_STRATEGIES,
                        "description": "Scheduling strategy for the forked suffix (`pct`, `pct-sync`, `surgical` (requires `REWIND_TARGET_BCI_SET` in the server environment), `wakeup`, `conflict`, `starve`, or `random`)."
                    },
                    "working_dir": {
                        "type": "string",
                        "description": "Working directory to execute fork in and resolve `.rewind-rt/runs` or `.rewind/runs`."
                    },
                    "store": {
                        "type": "string",
                        "description": "Override run store directory."
                    }
                },
                "required": ["run_id", "step"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "rewind_events",
            "description": "Query filtered, bounded slices of canonical execution events (`events.jsonl`) without loading the full trace into context.\nWhen to call: Only when `rewind_where` lacks sufficient earlier/later context (e.g. tracing all `SYNC_ACQUIRE`/`SYNC_BLOCK` ops on a lock or all `CLOCK_JUMP`/`SLEEP` steps). Always call `rewind_where` first.\nReturns: Bounded `events` array (`limit` default 50, max 200), `totalMatched`, `returned`, and `truncated`.\nWhat to do next: Narrow `[from, to]` or filter by `thread` or `kind` if `truncated=true`. Once you see the bad interleaving, fix the code and verify with `rewind_check(seeds >= 200)`.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "run_id": {
                        "type": "string",
                        "description": "Run ID or unique prefix (>= 4 chars)."
                    },
                    "store": {
                        "type": "string",
                        "description": "Override run store directory."
                    },
                    "working_dir": {
                        "type": "string",
                        "description": "Project root for resolving `.rewind-rt/runs` and `.rewind/runs`."
                    },
                    "from": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Include events with step >= `from`."
                    },
                    "to": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Include events with step <= `to`."
                    },
                    "thread": {
                        "type": "string",
                        "description": "Filter by logical thread ID (e.g. `T0`, `T1`)."
                    },
                    "kind": {
                        "type": "string",
                        "description": "Filter by EventKind (e.g. `SYNC_ACQUIRE`, `SYNC_BLOCK`, `STEP`, `MEM_WRITE`, `CLOCK_JUMP`, `SLEEP`, `RANDOM`)."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 200,
                        "default": 50,
                        "description": "Maximum number of matching events to return (default: 50, max: 200)."
                    }
                },
                "required": ["run_id"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "rewind_where",
            "description": "Reconstruct a debugger-grade snapshot at `step` (pass `decidingStep` from `rewind_check`, or omit `step` to inspect `failure.step`) showing thread states (`runnable`/`blocked`/`sleeping`/`finished`), `last_loc`, `last_op`, `held_resources`, `waiting_on`, and tight `surrounding_events` (`±context_window`).\nWhen to call: Immediately after `rewind_check` or `rewind_ls` yields a failing `runId` — always call `rewind_where` at `decidingStep` before editing source code.\nReturns: `active_thread`, `virtual_time_ns`, `event_at_step`, `surrounding_events`, `threads`, `failure`, `localizationKind`, and (when localized to a pre-concurrency setup/blocker) `blockerLocalization`, `summary`, and `next`.\nWhat to do next: If `localizationKind == \"setup_blocker\"`, follow `summary`/`next` to fix the setup/blocker failure before sweeping schedules. Otherwise identify the unsynchronized read/write, lock-order cycle, sleep race, or unseeded RNG from the interleaving and locations, use `rewind_fork` from `step - 1` if causality needs confirmation, or fix the code and run `rewind_check(seeds >= 200)`.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "run_id": {
                        "type": "string",
                        "description": "Run ID or unique prefix (>= 4 chars)."
                    },
                    "step": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Step number to reconstruct state at (pass `decidingStep`; defaults to `failure.step` or `max_step` when omitted)."
                    },
                    "store": {
                        "type": "string",
                        "description": "Override run store directory."
                    },
                    "working_dir": {
                        "type": "string",
                        "description": "Project root for resolving `.rewind-rt/runs` and `.rewind/runs`."
                    },
                    "context_window": {
                        "type": "integer",
                        "minimum": 0,
                        "default": 5,
                        "description": "Half-window around `step` for `surrounding_events` (default: 5)."
                    }
                },
                "required": ["run_id"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "rewind_ls",
            "description": "List recorded Rewind runs in `.rewind-rt/runs` or `.rewind/runs` sorted newest-first, optionally filtered by `status` or `target` substring.\nWhen to call: At the start of a session to find existing failing `runId`s (from CLI or `./gradlew rewindCheck`) or locate retained passing runs for comparison.\nReturns: `storeDir`, `total` (matching runs), `returned`, `truncated`, and compact `runs` rows (`runId`, `runtime`, `status`, `strategy`, `seed`, `steps`, `target`, `startedAtUtc`, one-line `failure`); `verbose=true` returns full run records.\nWhat to do next: Pass a failing `runId` to `rewind_where`, or call `rewind_check` if no failing runs are recorded yet.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "store": {
                        "type": "string",
                        "description": "Override run store directory."
                    },
                    "working_dir": {
                        "type": "string",
                        "description": "Project root for resolving default stores (`.rewind-rt/runs`, `.rewind/runs`)."
                    },
                    "status": {
                        "type": "string",
                        "enum": ["pass", "fail", "deadlock", "timeout", "divergence", "unmanaged_error", "harness_error", "error"],
                        "description": "Filter runs by status."
                    },
                    "target": {
                        "type": "string",
                        "description": "Filter runs whose target contains this substring."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 0,
                        "default": 20,
                        "description": "Maximum number of runs to return (0 for unlimited, default: 20)."
                    },
                    "verbose": {
                        "type": "boolean",
                        "default": false,
                        "description": "Return full run records (hashes, flags, child `command`) instead of compact rows (default: false)."
                    }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "rewind_gradle_check_build",
            "description": "Detect Gradle build-order flakiness or nondeterministic build outputs by running `./gradlew <tasks> --rerun-tasks --no-build-cache -Prewind.taskOrderSeed=<seed>` across `seeds`, parsing `build/reports/rewind/task-order.txt`, optionally SHA-256 hashing `output_files`, and pinpointing `conflicting_task_pairs` (`earlier_in_pass`, `later_in_pass`). The build does not need to apply `dev.rewind.jvm`: the rewind init script is injected with `-I` automatically (`init_script` / `no_init_script` override; see `plugin_source`). (For flaky JUnit test concurrency under Gradle, use `rewind_check` or `./gradlew rewindCheck`.)\nWhen to call: When a multi-project Gradle build passes/fails depending on task order or produces inconsistent artifacts across clean builds, and after fixing `build.gradle.kts` with `seeds >= 10` to verify 100% pass rate & deterministic outputs.\nReturns: `status` (`clean`, `order_dependent`, `nondeterministic_output`, `all_failed`, `not_verified`, `harness_error`), `task_order_verified`, `plugin_source`, `control_run`, `stale_outputs_cleaned`, `missing_outputs` (requested outputs no passing seed produced: `not_verified`), `output_diffs` (per output path: saved `variant_a`/`variant_b` for `rewind diff-artifacts`, `seeds_a`/`seeds_b`, `same_order_differs`, `categories`, top `entries`, `remediations`), `total_seeds`, `passed`, `failed`, `output_variants`, `unique_task_orders`, `total_duration_ms`, `first_failure`, `first_passing`, `conflicting_task_pairs` (with `shared_paths`, `overlap_kind`, `overlap_remediation` when the plugin's overlap audit of the first seed matched the pair), and `diagnosis`. `not_verified` and `harness_error` mean nothing was verified: never treat them as a pass.\nWhat to do next: For each pair `(earlier_in_pass, later_in_pass)` in `conflicting_task_pairs`, inspect both tasks in `build.gradle.kts`, add explicit `dependsOn`/`mustRunAfter` or wire typed outputs-to-inputs (or isolate shared directories), then re-run `rewind_gradle_check_build` with `seeds >= 10`.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project_dir": {
                        "type": "string",
                        "description": "Path to the Gradle project root containing `./gradlew`."
                    },
                    "tasks": {
                        "type": "array",
                        "items": { "type": "string" },
                        "minItems": 1,
                        "description": "Gradle tasks to execute (e.g. `[\":subproject-a:produceSharedArtifact\", \":subproject-b:consumeSharedArtifact\"]` or `[\"check\"]`)."
                    },
                    "seeds": {
                        "type": "integer",
                        "minimum": 1,
                        "default": 10,
                        "description": "Number of task-order seeds to test (default: 10; use >= 10 after fixing)."
                    },
                    "base_seed": {
                        "type": "integer",
                        "minimum": 0,
                        "default": 0,
                        "description": "Starting task-order seed (default: 0)."
                    },
                    "gradle_args": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Additional Gradle CLI arguments."
                    },
                    "output_files": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Relative paths under `project_dir` to SHA-256 hash after each seed to detect nondeterministic build outputs."
                    },
                    "stop_on_conflict": {
                        "type": "boolean",
                        "default": false,
                        "description": "Stop early as soon as at least 1 passing seed and 1 failing seed (or 2 distinct output hash variants) are observed (default: false)."
                    },
                    "init_script": {
                        "type": "string",
                        "description": "Path to a `rewind-init.gradle.kts` (from `rewind install-gradle --dir <dir>`) injected with `-I`. Default: skipped when the build applies `dev.rewind.jvm`; otherwise auto-detected from `REWIND_GRADLE_INIT_SCRIPT`, `$REWIND_HOME/gradle/`, `~/.rewind/gradle/`, or next to the rewind binaries."
                    },
                    "no_init_script": {
                        "type": "boolean",
                        "default": false,
                        "description": "Never inject the rewind init script; rely on the build applying `dev.rewind.jvm` (default: false)."
                    },
                    "keep_stale_outputs": {
                        "type": "boolean",
                        "default": false,
                        "description": "Keep outputs left by earlier seeds. By default every seed passes `-Prewind.cleanStaleOutputs=true` so stale outputs cannot hide a missing task dependency (default: false)."
                    },
                    "working_dir": {
                        "type": "string"
                    },
                    "pairwise": {
                        "type": "boolean",
                        "default": false,
                        "description": "Use deterministic pairwise covering task-order generation (default: false)."
                    },
                    "parallel_clones": {
                        "type": "boolean",
                        "default": false,
                        "description": "Execute seeds concurrently in isolated copy-on-write workspace clones when `jobs > 1` (default: false)."
                    },
                    "jobs": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Parallel worker job count when `parallel_clones` is enabled."
                    },
                    "targeted": {
                        "type": "boolean",
                        "default": false,
                        "description": "Prioritize task pairs with detected file/I/O overlaps from hermeticity / BuildFS reports (default: false)."
                    },
                    "vm_offline": {
                        "type": "boolean",
                        "default": false,
                        "description": "Drop non-loopback network in VM/netns after dependency warmup (default: false)."
                    },
                    "snapshot": {
                        "type": "object",
                        "description": "Optional keypoint snapshot configuration (`mode`, `criu_vm`, `threshold_steps`, `jdk_vendor`, `jdk_version`)."
                    }
                },
                "required": ["project_dir", "tasks"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "rewind_gradle_diagnose",
            "description": "Diagnose a failed or flaky Gradle build by reading `<project_dir>/build/reports/rewind/failure-report.json` (when `dev.rewind.diagnose` is applied), scanning `<project_dir>/**/build/test-results/**/TEST-*.xml` (works on plain Gradle builds too), and/or parsing a raw CI/Gradle console log directly via `log` / `log_path` even without `failure-report.json` or JUnit XML on disk.\nWhen to call: First when a Gradle build or test suite fails, before guessing which Rewind check to run.\nReturns: `status` (`failed` or `no_failures_found`), `kind`, Gradle/Java versions, `task_order_seed`, `rewind_seed`, `executed_tasks`, `failed_tasks` (each with the concrete `root_cause`, `root_cause_kind` and, with `log` / `log_path`, the `where` script location), deduplicated `failed_tests` (stack traces truncated to `max_stack_frames`), `log_failures`, and `next_actions`.\nWhat to do next: Run the synthesized `next_actions` — `rewind_check` (`runtime=\"jvm\"`, `seeds=50`) for failed tests to locate `decidingStep`; `rewind_why_failed` for a failed task (a missing file/class suggests an undeclared task dependency), followed by `rewind_gradle_check_build` (`seeds=10`) when the cause is unclassified or a missing file/class (a task-order flake is still plausible); `fix_compile_error` / `fix_build_script` point at the file and line to edit.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project_dir": {
                        "type": "string",
                        "description": "Path to the Gradle project root (defaults to current working directory)."
                    },
                    "report_path": {
                        "type": "string",
                        "description": "Optional path to `failure-report.json` (defaults to `<project_dir>/build/reports/rewind/failure-report.json`)."
                    },
                    "max_stack_frames": {
                        "type": "integer",
                        "minimum": 1,
                        "default": 15,
                        "description": "Maximum number of stack trace lines/frames to retain per failure (default: 15)."
                    },
                    "log": {
                        "type": "string",
                        "description": "Optional Gradle console log file path. Its failure block supplies each failed task's `root_cause`, `where` (script + line) and `root_cause_kind`, and configuration-time failures that never produce failure-report.json (reported in `log_failures`, kind `configuration_failure`)."
                    },
                    "log_path": {
                        "type": "string",
                        "description": "Alias for `log`: optional Gradle console log file path to diagnose directly without `failure-report.json` or JUnit XML."
                    }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "rewind_prove",
            "description": "Construct or re-verify a machine-verifiable counterfactual causal proof (`rewind-proof/v1`) by finding a minimal twin pair differing by 1 atomic intervention (`|Δ|=1`) for concurrency schedules (`PROVEN_CAUSAL`), deterministic baseline failures (`PROVEN_DETERMINISTIC`), perturbations (`PROVEN_PERTURBATION_CAUSAL`), env/input factors (`PROVEN_INPUT_CAUSAL`), or Gradle task orders (`PROVEN_BUILD_CAUSAL`), and re-verify existing proofs after fixes (`verify` -> `FIXED`).\nWhen to call: After `rewind_check` captures a failing `runId` (or when isolating flaky Gradle task orders with `mode=\"build\"`), and after applying a fix with `verify` pointing to `proof.json` to prove the bug is `FIXED`.\nReturns: `CausalProof` (`schemaVersion`, `verdict`, `causeKind`, `commonPrefixSteps`, `minimalDiffSize`, `pivot`, `flippedOrder`, `minimalEventsDiff`, `passTwin`, `failTwin`, `factor`, `buildEvidence`, `explanation`).\nWhat to do next: Inspect `pivot`, `flippedOrder`, `factor`, or `buildEvidence` (`kotlinFix`/`groovyFix`/`inputsFix`), apply the fix, then re-run `rewind_prove(verify=<proof.json>)` to confirm `verdict=\"FIXED\"`.",
            "inputSchema": {
                "type": "object",
                "properties": with_prove_options(json!({
                    "run_id": {
                        "type": "string",
                        "description": "Failing run ID or unique prefix (>= 4 chars) to prove (required unless `mode=\"build\"` or `verify` is set)."
                    },
                    "mode": {
                        "type": "string",
                        "enum": ["auto", "schedule", "perturbation", "env", "build"],
                        "default": "auto",
                        "description": "Counterfactual proof mode (`auto`, `schedule`, `perturbation`, `env`, or `build`)."
                    },
                    "verify": {
                        "type": "string",
                        "description": "Path to an existing `proof.json` to re-verify against the current codebase or build. The proof is re-executed: `FIXED` only when fresh evidence-eligible passes reach the pivot sites with the alternative orders exercised (decision receipts) or not enabled; a matching failure re-proves the bug with fresh twins; otherwise `INCONCLUSIVE` (`not_reproduced`, `still_failing`, `verification_unexpected_failure`, `verification_incidental_failure`, `verification_skipped`)."
                    },
                    "out": {
                        "type": "string",
                        "description": "Optional output path for `proof.json`."
                    },
                    "max_probes": {
                        "type": "integer",
                        "minimum": 1,
                        "default": 64,
                        "description": "Maximum counterfactual probe runs to execute (default: 64)."
                    },
                    "runtime": {
                        "type": "string",
                        "enum": ["auto", "python", "jvm"],
                        "default": "auto",
                        "description": "Target runtime (`auto`, `python`, or `jvm`)."
                    },
                    "working_dir": {
                        "type": "string",
                        "description": "Project directory (used for store lookup, runtime binary execution, and `mode=\"build\"`)."
                    },
                    "store": {
                        "type": "string",
                        "description": "Override run store directory."
                    },
                    "cp": {
                        "type": "string",
                        "description": "JVM only: explicit classpath passed via `--cp`."
                    },
                    "junit": {
                        "type": "boolean",
                        "default": false,
                        "description": "JVM only: pass `--junit` when resolving JVM worker."
                    },
                    "python": {
                        "type": "string",
                        "description": "Python only: explicit python executable path (`--python`)."
                    },
                    "tasks": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Build mode only: Gradle tasks to check/prove."
                    },
                    "passing_order": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Build mode only: known passing task order."
                    },
                    "failing_order": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Build mode only: known failing task order."
                    },
                    "task_order_seed": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Build mode only: starting task-order seed."
                    },
                    "output_files": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Build mode only: relative artifact paths to hash/compare."
                    },
                    "seeds": {
                        "type": "integer",
                        "minimum": 1,
                        "default": 10,
                        "description": "Build mode only: seed budget if orders omitted (default: 10)."
                    },
                    "gradle_args": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Build mode only: extra Gradle arguments."
                    }
                })),
                "additionalProperties": false
            }
        }),
        json!({
            "name": "rewind_why_no_repro",
            "description": "Inspect structured 7-point control-plane diagnostics explaining why a flaky bug did not reproduce (target execution, thread boundaries, callbacks, external I/O boundaries, virtual clock, environment/capsule comparison, and schedule diversity/95% CI).\nWhen to call: When `rewind_check` passes without reproducing a known flake, reports `validRuns == 0` / `target_not_reached`, or you want to compare recorded runs against a CI capsule JSON.\nReturns: `runId`, `target`, `summary`, `targetExecuted`, `threads`, `callbacks`, `externalBoundaries`, `clock`, `environment`, `scheduleDiversity`, `diagnostics` (7 structured entries), and `nextCommands`.\nWhat to do next: Follow the concrete `next` commands in `diagnostics` / `nextCommands` (e.g., check target selector, unmanaged threads, `--detect-external-io`, or environment mismatches).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "run_id": {
                        "type": "string",
                        "description": "Run ID or unique prefix (>= 4 chars); omit to inspect latest passing/non-failing run in store."
                    },
                    "capsule": {
                        "type": "string",
                        "description": "Optional path to capsule JSON for JDK/classpath/OS/CPU comparison."
                    },
                    "target": {
                        "type": "string",
                        "description": "Optional target substring filter when `run_id` is omitted."
                    },
                    "working_dir": {
                        "type": "string",
                        "description": "Project root for resolving stores and relative capsule path."
                    },
                    "store": {
                        "type": "string",
                        "description": "Override run store directory."
                    },
                    "expected_signature": strings_schema(),
                    "signature_file": {"type":"string"}
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "rewind_repro",
            "description": "End-to-end 6-stage failure capsule reproduction (`rewind-repro/v1`): compares capsule OS/JDK/CPU/classpath hashes against local environment, classifies infrastructure signatures, runs uninstrumented reruns, probes test-order dependencies, executes `SyncSketchV1`-guided schedule search, constructs counterfactual causal proofs (`rewind-proof/v1`), and ranks `[PROVEN]` vs `[candidate]` culprit source ranges.\nCapsules are treated as data, not execution plans: the JDK is resolved locally, the working dir and classpath are confined to the project (`working_dir`/`project_dir`) and local Gradle/Maven caches, JVM args pass an allowlist, and every decision is listed in the `trust` object and the `capsule_trust` stage. If the capsule asks for something outside that boundary the result is blocked: nothing runs, `verdict.reason` starts with `untrusted_capsule_launch:`, and `trust.blocked` lists why. This tool cannot widen trust (no parameter or environment variable does); show the user the blocked report and let them decide whether to run the CLI themselves with `--trust-root`, `--allow-jvm-arg`, `--java-home`, or `--trust-capsule`. A `rewind-bazel-capsule.json` is replayed with `bazel` (else `bazelisk`) from PATH in the Bazel workspace `project_dir` (default `working_dir`) using only the capsule's label, seed and strategy; its recorded command, args and env are never executed, and no parameter chooses the bazel executable.\nWhen to call: Whenever a Gradle build or test failure captured `build/reports/rewind/capsule-v1.json` (pass `last=true` or `capsule`), before guessing or running manual schedule sweeps.\nReturns: `schemaVersion`, `verdict`, `target`, `envMismatches`, `signatures`, `stages`, `proof`, `failingRunId`, `culpritRanges`, `trust`, `nextCommands`, and `next`.\nWhat to do next: Follow `next` pointers — inspect `failingRunId` with `rewind_where` at the proven pivot step or re-verify fixes with `rewind_check(seeds >= 200)` / `rewind_prove(verify=...)`.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "capsule": {
                        "type": "string",
                        "description": "Path to a `capsule-v1.json` failure capsule file."
                    },
                    "last": {
                        "type": "boolean",
                        "default": false,
                        "description": "Auto-discover and reproduce the latest `build/reports/rewind/capsule-v1.json` under `working_dir`."
                    },
                    "working_dir": {
                        "type": "string",
                        "description": "Project root directory used for `--last` capsule discovery and relative paths."
                    },
                    "seeds": {
                        "type": "integer",
                        "minimum": 1,
                        "default": 200,
                        "description": "Number of guided schedule exploration seeds (default: 200)."
                    },
                    "jobs": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Parallel worker job count."
                    },
                    "store": {
                        "type": "string",
                        "description": "Override run store directory."
                    },
                    "agent_jar": {"type":"string","description":"Agent jar override; must lie inside the project, the Gradle/Maven caches, or rewind's home."},
                    "cp": {"type":"string","description":"Classpath override; every entry must lie inside the project, the Gradle/Maven caches, rewind's home, or a local JDK home."},
                    "project_dir": {"type":"string","description":"Project directory passed as `--dir` (capsule discovery for `last`; default working_dir)."},
                    "expected_signature": strings_schema(),
                    "signature_file": {"type":"string"},
                    "target": {"type":"string","description":"Test (`pkg.Class#method`) to reproduce from an imported `capsule-v2.bin` whose log named none; rejected for capsules that record their own test."}
                },
                "additionalProperties": false
            }
        }),
        WhyFailedParams::definition(),
        AuditClasspathParams::definition(),
        VerifyCacheParams::definition(),
        VerifyInputsParams::definition(),
        triage,
        BisectOrderParams::definition(),
        UnleashParams::definition(),
        AuditBytecodeParams::definition(),
        SliceCrashParams::definition(),
        VerifyConfigCacheParams::definition(),
        VerifyIcParams::definition(),
        ImportFailureParams::definition(),
        ClassifyDiffParams::definition(),
    ]);
    finish_definitions(defs)
}

/// Maximum allowed `timeout_s` for an MCP tool call (24 hours).
pub const MAX_TOOL_TIMEOUT_S: u64 = 86_400;

/// Fill shared property descriptions/enums from `common_prop`.
fn finish_definitions(mut defs: Value) -> Value {
    for tool in defs.as_array_mut().into_iter().flatten() {
        let default = default_timeout_s(tool["name"].as_str().unwrap_or(""));
        if let Some(props) = tool["inputSchema"]["properties"].as_object_mut() {
            props.insert(
                "timeout_s".into(),
                json!({"type":"integer","minimum":1,"maximum":MAX_TOOL_TIMEOUT_S,"description":format!(
                    "Deadline in seconds (1..={MAX_TOOL_TIMEOUT_S}, default {default}; env REWIND_MCP_TOOL_TIMEOUT_S). On expiry the call's processes are killed and a `timeout` error is returned.")}),
            );
        }
        let props = tool["inputSchema"]["properties"].as_object_mut();
        for (name, schema) in props.into_iter().flatten() {
            if let Some(common) = common_prop(name) {
                merge_schema(schema, common);
            }
        }
    }
    defs
}

fn has_parent_dir(raw: &str) -> bool {
    Path::new(raw)
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
}

fn canonicalize_or_lex(path: &Path) -> std::result::Result<PathBuf, String> {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return Ok(canon);
    }
    let comps: Vec<_> = path.components().collect();
    let mut existing_prefix: Option<(PathBuf, usize)> = None;
    for len in (1..=comps.len()).rev() {
        let prefix: PathBuf = comps[..len].iter().collect();
        if let Ok(c) = std::fs::canonicalize(&prefix) {
            existing_prefix = Some((c, len));
            break;
        }
    }
    let (mut cur, rest) = match existing_prefix {
        Some((canon, len)) => (canon, &comps[len..]),
        None => (PathBuf::new(), comps.as_slice()),
    };
    for comp in rest {
        match comp {
            std::path::Component::Prefix(p) => cur.push(p.as_os_str()),
            std::path::Component::RootDir => cur.push(std::path::MAIN_SEPARATOR_STR),
            std::path::Component::CurDir => {}
            std::path::Component::Normal(s) => cur.push(s),
            std::path::Component::ParentDir => {
                if !cur.pop() {
                    return Err(format!(
                        "path '{}' traverses above filesystem root",
                        path.display()
                    ));
                }
            }
        }
    }
    Ok(cur)
}

#[allow(clippy::too_many_arguments)]
fn confine_mcp_dir_inner(
    field: &str,
    raw: &str,
    base: &Path,
    canonical_base: &Path,
    canonical_cwd: &Path,
    must_exist: bool,
    explicit_wd: bool,
    workspace_root_env: Option<&str>,
) -> std::result::Result<PathBuf, String> {
    if raw.chars().any(char::is_control) {
        return Err(format!("{field} must not contain control characters"));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("{field} must not be empty"));
    }
    if trimmed.starts_with('-') {
        return Err(format!("{field} must not start with '-' (got '{trimmed}')"));
    }

    let raw_path = Path::new(trimmed);
    let candidate = if raw_path.is_absolute() {
        raw_path.to_path_buf()
    } else {
        base.join(raw_path)
    };
    if must_exist && !candidate.is_dir() {
        return Err(format!(
            "{field} '{trimmed}' (resolved to '{}') does not exist or is not a directory",
            candidate.display()
        ));
    }

    let canon = canonicalize_or_lex(&candidate)?;
    if canon.parent().is_none() {
        return Err(format!(
            "{field} '{trimmed}' resolves to filesystem root '{}', which is not allowed",
            canon.display()
        ));
    }
    if raw_path.is_relative() && has_parent_dir(trimmed) && !canon.starts_with(canonical_base) {
        return Err(format!(
            "{field} '{trimmed}' escapes base directory '{}'",
            canonical_base.display()
        ));
    }
    if explicit_wd && matches!(field, "project_dir" | "store") && !canon.starts_with(canonical_base) {
        return Err(format!(
            "{field} '{trimmed}' (resolved to '{}') is outside working_dir '{}'",
            canon.display(),
            canonical_base.display()
        ));
    }

    let explicit_root = workspace_root_env
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(root) = explicit_root {
        let canonical_root = canonicalize_or_lex(Path::new(root))?;
        if !canon.starts_with(&canonical_root) {
            return Err(format!(
                "{field} '{trimmed}' (resolved to '{}') is outside REWIND_MCP_WORKSPACE_ROOT '{}'",
                canon.display(),
                canonical_root.display()
            ));
        }
    } else {
        let canonical_tmp = canonicalize_or_lex(&std::env::temp_dir())?;
        let in_cwd = canon.starts_with(canonical_cwd);
        let in_tmp = canon.starts_with(&canonical_tmp) && canon != canonical_tmp;
        if !in_cwd && !in_tmp {
            return Err(format!(
                "{field} '{trimmed}' (resolved to '{}') is outside allowed workspace root '{}' and temp directory",
                canon.display(),
                canonical_cwd.display()
            ));
        }
    }

    Ok(canon)
}

static CLI_WORKSPACE_ROOT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

pub fn set_workspace_root(root: PathBuf) -> std::result::Result<(), String> {
    if !root.is_dir() {
        return Err(format!(
            "workspace root '{}' does not exist or is not a directory",
            root.display()
        ));
    }
    let canon = std::fs::canonicalize(&root).map_err(|e| {
        format!(
            "failed to canonicalize workspace root '{}': {e}",
            root.display()
        )
    })?;
    if CLI_WORKSPACE_ROOT.set(canon).is_err() {
        return Err("workspace root has already been set".to_string());
    }
    Ok(())
}

fn effective_workspace_root() -> Option<String> {
    CLI_WORKSPACE_ROOT
        .get()
        .map(|p| p.to_string_lossy().into_owned())
        .or_else(|| std::env::var("REWIND_MCP_WORKSPACE_ROOT").ok())
}

#[cfg_attr(not(test), allow(dead_code))]
fn confine_mcp_dir(
    field: &str,
    raw: &str,
    base: &Path,
    must_exist: bool,
) -> std::result::Result<PathBuf, String> {
    let cwd = std::env::current_dir()
        .map_err(|e| format!("{field}: failed to resolve current directory: {e}"))?;
    let canonical_cwd = canonicalize_or_lex(&cwd)?;
    let canonical_base = canonicalize_or_lex(base)?;
    let explicit_wd = canonical_base != canonical_cwd;
    let env_root = effective_workspace_root();
    confine_mcp_dir_inner(
        field,
        raw,
        base,
        &canonical_base,
        &canonical_cwd,
        must_exist,
        explicit_wd,
        env_root.as_deref(),
    )
}

/// Resolve a relative `working_dir` once against the server's cwd (it must be
/// an existing directory), confine `working_dir`, `project_dir`, and `store` to
/// the workspace/temp boundaries, and resolve relative `project_dir`/`store`
/// once against `working_dir`, so every child gets confined absolute paths.
fn absolutize_dirs(mut args: Value) -> std::result::Result<Value, ToolDispatchError> {
    let Some(obj) = args.as_object_mut() else {
        return Ok(args);
    };
    let cwd = std::env::current_dir().map_err(err_exec)?;
    let canonical_cwd = canonicalize_or_lex(&cwd).map_err(ToolDispatchError::InvalidParams)?;
    let env_root = effective_workspace_root();

    let raw_wd = obj
        .get("working_dir")
        .and_then(Value::as_str)
        .map(str::to_string);
    let (base, canonical_base, explicit_wd) = match raw_wd {
        Some(raw) if raw.chars().any(char::is_control) => {
            return Err(ToolDispatchError::InvalidParams(
                "working_dir must not contain control characters".to_string(),
            ));
        }
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                obj.remove("working_dir");
                (cwd.clone(), canonical_cwd.clone(), false)
            } else {
                let canon = confine_mcp_dir_inner(
                    "working_dir",
                    trimmed,
                    &cwd,
                    &canonical_cwd,
                    &canonical_cwd,
                    true,
                    false,
                    env_root.as_deref(),
                )
                .map_err(ToolDispatchError::InvalidParams)?;
                let abs = if Path::new(trimmed).is_absolute() && !has_parent_dir(trimmed) {
                    PathBuf::from(trimmed)
                } else {
                    canon.clone()
                };
                obj.insert("working_dir".into(), json!(abs.to_string_lossy()));
                (abs, canon, true)
            }
        }
        None => (cwd.clone(), canonical_cwd.clone(), false),
    };

    if let Some(raw_pd) = obj
        .get("project_dir")
        .and_then(Value::as_str)
        .map(str::to_string)
    {
        let canon = confine_mcp_dir_inner(
            "project_dir",
            &raw_pd,
            &base,
            &canonical_base,
            &canonical_cwd,
            false,
            explicit_wd,
            env_root.as_deref(),
        )
        .map_err(ToolDispatchError::InvalidParams)?;
        let trimmed = raw_pd.trim();
        if Path::new(trimmed).is_relative() {
            let abs = if !has_parent_dir(trimmed) {
                base.join(trimmed)
            } else {
                canon
            };
            obj.insert("project_dir".into(), json!(abs.to_string_lossy()));
        }
    }

    if let Some(raw_store) = obj.get("store").and_then(Value::as_str).map(str::to_string) {
        if raw_store.chars().any(char::is_control) {
            return Err(ToolDispatchError::InvalidParams(
                "store must not contain control characters".to_string(),
            ));
        }
        let store = raw_store.trim();
        // A flag-shaped value is left as given so the tool's own checks reject it
        // (joining it to a directory would hide it from them).
        if !store.is_empty() && !store.starts_with('-') {
            let canon = confine_mcp_dir_inner(
                "store",
                store,
                &base,
                &canonical_base,
                &canonical_cwd,
                false,
                explicit_wd,
                env_root.as_deref(),
            )
            .map_err(ToolDispatchError::InvalidParams)?;
            if Path::new(store).is_relative() {
                let abs = if !has_parent_dir(store) {
                    base.join(store)
                } else {
                    canon
                };
                obj.insert("store".into(), json!(abs.to_string_lossy()));
            }
        }
    }
    Ok(args)
}

/// Published `inputSchema` of `name`, computed once.
fn tool_input_schema(name: &str) -> Option<&'static Value> {
    static DEFS: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    DEFS.get_or_init(tool_definitions)
        .as_array()?
        .iter()
        .find(|t| t["name"] == name)
        .map(|t| &t["inputSchema"])
}

/// Tools that run builds, test schedules or searches get a long deadline;
/// everything else (store reads, static analysis, report parsing) a short one.
pub fn default_timeout_s(name: &str) -> u64 {
    if let Some(v) = std::env::var("REWIND_MCP_TOOL_TIMEOUT_S")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v > 0)
    {
        return v.min(MAX_TOOL_TIMEOUT_S);
    }
    match name {
        "rewind_check" | "rewind_repro" | "rewind_prove" | "rewind_gradle_check_build"
        | "rewind_verify_cache" | "rewind_verify_inputs" | "rewind_verify_config_cache"
        | "rewind_verify_ic" | "rewind_unleash" | "rewind_bisect_order" | "rewind_triage" => 1800,
        "rewind_replay" | "rewind_fork" => 600,
        _ => 120,
    }
}

/// Validate and normalize a call; returns the dispatch arguments and the
/// call's deadline in seconds (`timeout_s`, consumed here).
pub fn prepare_call(
    name: &str,
    raw_args: Value,
) -> std::result::Result<(Value, u64), ToolDispatchError> {
    let schema =
        tool_input_schema(name).ok_or_else(|| ToolDispatchError::UnknownTool(name.to_string()))?;
    let mut args = crate::validate::validate_args(name, schema, raw_args)
        .map_err(ToolDispatchError::InvalidParams)?;
    let timeout = args
        .as_object_mut()
        .and_then(|o| o.remove("timeout_s"))
        .and_then(|v| v.as_u64())
        .unwrap_or_else(|| default_timeout_s(name));
    if timeout == 0 || timeout > MAX_TOOL_TIMEOUT_S {
        return Err(ToolDispatchError::InvalidParams(format!(
            "'timeout_s' must be between 1 and {MAX_TOOL_TIMEOUT_S}, got {timeout}"
        )));
    }
    Ok((absolutize_dirs(args)?, timeout))
}

/// Validate and run a call synchronously (no deadline).
#[cfg_attr(not(test), allow(dead_code))]
pub fn call_tool(name: &str, raw_args: Value) -> std::result::Result<Value, ToolDispatchError> {
    let (args, _) = prepare_call(name, raw_args)?;
    execute_tool(name, args)
}

/// Dispatch already prepared arguments.
pub fn execute_tool(name: &str, args: Value) -> std::result::Result<Value, ToolDispatchError> {
    match name {
        "rewind_check" => {
            let p: CheckParams = parse_params(args)?;
            run_rewind_check(p).map_err(err_exec)
        }
        "rewind_replay" => {
            let p: ReplayParams = parse_params(args)?;
            run_rewind_replay(p).map_err(err_exec)
        }
        "rewind_fork" => {
            let p: ForkParams = parse_params(args)?;
            run_rewind_fork(p).map_err(err_exec)
        }
        "rewind_events" => {
            let p: EventsParams = parse_params(args)?;
            run_rewind_events(p).map_err(err_exec)
        }
        "rewind_where" => {
            let p: WhereParams = parse_params(args)?;
            run_rewind_where(p).map_err(err_exec)
        }
        "rewind_ls" => {
            let p: LsParams = parse_params(args)?;
            run_rewind_ls(p).map_err(err_exec)
        }
        "rewind_gradle_check_build" => {
            run_rewind_gradle_check_build(args).map_err(err_exec)
        }
        "rewind_gradle_diagnose" => {
            // `log` / `log_path` mirror `rewind diagnose --log`; neither is part of GradleDiagnoseParams.
            let mut args = args;
            let take_path = |args: &mut Value, key: &str| -> std::result::Result<Option<std::path::PathBuf>, ToolDispatchError> {
                match args.as_object_mut().and_then(|o| o.remove(key)) {
                    None | Some(Value::Null) => Ok(None),
                    Some(Value::String(s)) => Ok(Some(std::path::PathBuf::from(s))),
                    Some(_) => Err(ToolDispatchError::InvalidParams(format!(
                        "`{key}` must be a string path"
                    ))),
                }
            };
            let log = take_path(&mut args, "log")?;
            let log_path = take_path(&mut args, "log_path")?;
            let log = match (log, log_path) {
                (Some(_), Some(_)) => {
                    return Err(ToolDispatchError::InvalidParams(
                        "pass either `log` or `log_path`, not both".to_string(),
                    ))
                }
                (a, b) => a.or(b),
            };
            let p: GradleDiagnoseParams = parse_params(args)?;
            check_in_process_cancelled("rewind_gradle_diagnose").map_err(err_exec)?;
            let report = rewind_core::gradle::run_gradle_diagnose_with_log(&p, log.as_deref())
                .map_err(err_exec)?;
            check_in_process_cancelled("rewind_gradle_diagnose").map_err(err_exec)?;
            serde_json::to_value(report).map_err(err_exec)
        }
        "rewind_prove" => {
            let p: ProveParams = parse_params(args)?;
            run_rewind_prove(p).map_err(err_exec)
        }
        "rewind_why_no_repro" => {
            let p: WhyNoReproParams = parse_params(args)?;
            run_rewind_why_no_repro(p).map_err(err_exec)
        }
        "rewind_repro" => {
            let p: ReproParams = parse_params(args)?;
            validate_repro_trust(&p).map_err(ToolDispatchError::InvalidParams)?;
            run_rewind_repro(p).map_err(err_exec)
        }
        "rewind_why_failed" => WhyFailedParams::dispatch(args),
        "rewind_audit_classpath" => AuditClasspathParams::dispatch(args),
        "rewind_verify_cache" => VerifyCacheParams::dispatch(args),
        "rewind_verify_inputs" => VerifyInputsParams::dispatch(args),
        "rewind_triage" => TriageParams::dispatch(args),
        "rewind_bisect_order" => BisectOrderParams::dispatch(args),
        "rewind_unleash" => UnleashParams::dispatch(args),
        "rewind_audit_bytecode" => AuditBytecodeParams::dispatch(args),
        "rewind_slice_crash" => SliceCrashParams::dispatch(args),
        "rewind_verify_config_cache" => VerifyConfigCacheParams::dispatch(args),
        "rewind_verify_ic" => VerifyIcParams::dispatch(args),
        "rewind_import_failure" => ImportFailureParams::dispatch(args),
        "rewind_classify_diff" => ClassifyDiffParams::dispatch(args),
        other => Err(ToolDispatchError::UnknownTool(other.to_string())),
    }
}

fn parse_params<T: for<'de> Deserialize<'de>>(v: Value) -> std::result::Result<T, ToolDispatchError> {
    serde_json::from_value(v).map_err(|e| ToolDispatchError::InvalidParams(e.to_string()))
}

fn err_exec(err: impl std::fmt::Display) -> ToolDispatchError {
    ToolDispatchError::ExecutionError(format!("{err:#}"))
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
enum RuntimeParam {
    #[default]
    Auto,
    Python,
    Jvm,
}

impl RuntimeParam {
    fn as_str(self) -> &'static str {
        match self {
            RuntimeParam::Auto => "auto",
            RuntimeParam::Python => "python",
            RuntimeParam::Jvm => "jvm",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
enum ProveModeParam {
    #[default]
    Auto,
    Schedule,
    Perturbation,
    Env,
    Build,
}

impl ProveModeParam {
    fn as_str(self) -> &'static str {
        match self {
            ProveModeParam::Auto => "auto",
            ProveModeParam::Schedule => "schedule",
            ProveModeParam::Perturbation => "perturbation",
            ProveModeParam::Env => "env",
            ProveModeParam::Build => "build",
        }
    }
}

fn deserialize_string_or_vec<'de, D>(
    deserializer: D,
) -> std::result::Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StringOrVec {
        One(String),
        Many(Vec<String>),
        Null,
    }
    match Option::<StringOrVec>::deserialize(deserializer)? {
        None | Some(StringOrVec::Null) => Ok(Vec::new()),
        Some(StringOrVec::One(s)) => Ok(vec![s]),
        Some(StringOrVec::Many(v)) => Ok(v),
    }
}

#[derive(Deserialize)]
struct CheckParams {
    #[serde(default, alias = "gradleTask")]
    gradle_task: Option<String>,
    #[serde(default, alias = "preemptOn")]
    preempt_on: Option<String>,
    #[serde(
        default,
        alias = "faultSpec",
        deserialize_with = "deserialize_string_or_vec"
    )]
    fault_spec: Vec<String>,
    #[serde(
        default,
        alias = "queueDelayMaxMs",
        alias = "queueDelayMs",
        alias = "queue_delay_ms"
    )]
    queue_delay_max_ms: Option<u64>,
    #[serde(default, alias = "portIsolation")]
    port_isolation: bool,
    #[serde(default)]
    runtime: RuntimeParam,
    target: String,
    #[serde(alias = "workingDir")]
    working_dir: Option<String>,
    #[serde(default = "default_check_seeds")]
    seeds: u64,
    seed: Option<u64>,
    strategy: Option<String>,
    depth: Option<u32>,
    max_preemptions: Option<u32>,
    jobs: Option<usize>,
    store: Option<String>,
    cp: Option<String>,
    junit: Option<bool>,
    detect_external_io: Option<bool>,
    fail_on_external_io: Option<bool>,
    fault_inject: Option<Vec<String>>,
    clock_chaos: Option<bool>,
    clock_epoch: Option<String>,
    listdir_shuffle: Option<bool>,
    hermetic_fs: Option<bool>,
    fail_on_unhermetic_fs: Option<bool>,
    scrub_env: Option<bool>,
    gc_chaos: Option<bool>,
    test_order_seed: Option<u64>,
    check_state_leak: Option<bool>,
    detect_subprocess: Option<bool>,
    detect_lock_cycles: Option<bool>,
    detect_races: Option<bool>,
    check_resource_leaks: Option<bool>,
    cancel_chaos: Option<bool>,
    seed_entropy: Option<bool>,
    #[serde(alias = "spuriousWakeups")]
    spurious_wakeups: Option<bool>,
    #[serde(alias = "staleReads")]
    stale_reads: Option<bool>,
    #[serde(alias = "timeoutChaos")]
    timeout_chaos: Option<bool>,
    #[serde(alias = "interruptChaos")]
    interrupt_chaos: Option<bool>,
    no_cache: Option<bool>,
    #[serde(alias = "collectionShuffle")]
    collection_shuffle: Option<bool>,
    #[serde(alias = "checkStaticMutation")]
    check_static_mutation: Option<bool>,
    #[serde(alias = "detectPortLeaks")]
    detect_port_leaks: Option<bool>,
    detect_check_then_act: Option<bool>,
    detect_fragile_asserts: Option<bool>,
    shuffle_classpath: Option<bool>,
    step_cost_ns: Option<u64>,
    sleep_jitter_pct: Option<u32>,
    fail_on_unmanaged: Option<bool>,
    wall_timeout: Option<String>,
    #[serde(alias = "allDeterministic")]
    all_deterministic: Option<bool>,
    #[serde(
        default,
        alias = "expectedSignature",
        deserialize_with = "deserialize_string_or_vec"
    )]
    expected_signature: Vec<String>,
    #[serde(default, alias = "signatureFile")]
    signature_file: Option<String>,
    #[serde(
        default,
        alias = "gradleArgs",
        alias = "gradle_arg",
        alias = "gradleArg",
        deserialize_with = "deserialize_string_or_vec"
    )]
    gradle_args: Vec<String>,
    #[serde(
        default,
        alias = "includePackages",
        alias = "include_package",
        alias = "includePackage",
        deserialize_with = "deserialize_string_or_vec"
    )]
    include_packages: Vec<String>,
    #[serde(
        default,
        alias = "excludePackages",
        alias = "exclude_package",
        alias = "excludePackage",
        deserialize_with = "deserialize_string_or_vec"
    )]
    exclude_packages: Vec<String>,
    #[serde(
        default,
        alias = "jvmArgs",
        alias = "jvm_arg",
        alias = "jvmArg",
        deserialize_with = "deserialize_string_or_vec"
    )]
    jvm_args: Vec<String>,
    #[serde(default, alias = "targetBciSet")]
    target_bci_set: Option<String>,
    #[serde(default, alias = "maxSteps")]
    max_steps: Option<u64>,
    #[serde(default, alias = "timeoutVirtual")]
    timeout_virtual: Option<String>,
    #[serde(default)]
    granularity: Option<String>,
    #[serde(default)]
    unmanaged: Option<String>,
    #[serde(default, alias = "executorDescriptors")]
    executor_descriptors: Option<String>,
    #[serde(default)]
    python: Option<String>,
    #[serde(default)]
    venv: Option<String>,
    #[serde(default)]
    runner: Option<String>,
    #[serde(default, alias = "agentJar")]
    agent_jar: Option<String>,
    #[serde(default, alias = "jdkVendor")]
    jdk_vendor: Option<String>,
    #[serde(default, alias = "jdkVersion")]
    jdk_version: Option<u16>,
    #[serde(default, alias = "noWarmPool")]
    no_warm_pool: Option<bool>,
    #[serde(default, alias = "sqlRowShuffle")]
    sql_row_shuffle: Option<bool>,
    #[serde(default, alias = "detectFsCaseMismatch")]
    detect_fs_case_mismatch: Option<bool>,
    #[serde(default, alias = "checkObstructionFreedom")]
    check_obstruction_freedom: Option<bool>,
    #[serde(default, alias = "tzChaos")]
    tz_chaos: Option<bool>,
    #[serde(default, alias = "localeChaos")]
    locale_chaos: Option<bool>,
    #[serde(default, alias = "fsChaos")]
    fs_chaos: Option<bool>,
    #[serde(default, alias = "dnsChaos")]
    dns_chaos: Option<bool>,
    #[serde(default, alias = "netRecord")]
    net_record: Option<bool>,
    #[serde(default, alias = "netReplay")]
    net_replay: Option<bool>,
    #[serde(default, alias = "propagateChildren")]
    propagate_children: Option<bool>,
}

fn default_check_seeds() -> u64 {
    50
}

#[derive(Deserialize)]
struct ReplayParams {
    #[serde(default)]
    runtime: RuntimeParam,
    run_id: String,
    working_dir: Option<String>,
    store: Option<String>,
}

#[derive(Deserialize)]
struct ForkParams {
    #[serde(default)]
    runtime: RuntimeParam,
    run_id: String,
    step: u64,
    seed: Option<u64>,
    strategy: Option<String>,
    working_dir: Option<String>,
    store: Option<String>,
}

#[derive(Deserialize)]
struct EventsParams {
    run_id: String,
    store: Option<String>,
    working_dir: Option<String>,
    from: Option<u64>,
    to: Option<u64>,
    thread: Option<String>,
    kind: Option<String>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
struct WhereParams {
    run_id: String,
    step: Option<u64>,
    store: Option<String>,
    working_dir: Option<String>,
    #[serde(default = "default_context_window")]
    context_window: u64,
}

fn default_context_window() -> u64 {
    5
}

#[derive(Deserialize)]
struct LsParams {
    store: Option<String>,
    working_dir: Option<String>,
    status: Option<String>,
    target: Option<String>,
    #[serde(default = "default_ls_limit")]
    limit: usize,
    #[serde(default)]
    verbose: bool,
}

fn default_ls_limit() -> usize {
    20
}

#[derive(Deserialize)]
struct ProveParams {
    #[serde(default, alias = "snapshotMode")]
    snapshot_mode: Option<SnapshotMode>,
    #[serde(default, alias = "gradleTask")]
    gradle_task: Option<String>,
    #[serde(default, alias = "preemptOn")]
    preempt_on: Option<String>,
    #[serde(
        default,
        alias = "faultSpec",
        deserialize_with = "deserialize_string_or_vec"
    )]
    fault_spec: Vec<String>,
    #[serde(
        default,
        alias = "queueDelayMaxMs",
        alias = "queueDelayMs",
        alias = "queue_delay_ms"
    )]
    queue_delay_max_ms: Option<u64>,
    #[serde(default)]
    jobs: Option<usize>,
    #[serde(default)]
    build: bool,
    #[serde(default)]
    targeted: bool,
    #[serde(default, alias = "decidingStep")]
    deciding_step: Option<u64>,
    #[serde(default)]
    unmanaged: Option<String>,
    #[serde(default, alias = "executorDescriptors")]
    executor_descriptors: Option<String>,
    #[serde(default, alias = "noWarmPool")]
    no_warm_pool: bool,
    #[serde(default, alias = "criuVm")]
    criu_vm: Option<String>,
    #[serde(default, alias = "snapshotThresholdSteps")]
    snapshot_threshold_steps: Option<u64>,
    #[serde(default, alias = "agentJar")]
    agent_jar: Option<String>,
    #[serde(
        default,
        alias = "jvmArgs",
        deserialize_with = "deserialize_string_or_vec"
    )]
    jvm_args: Vec<String>,
    #[serde(default, alias = "jdkVendor")]
    jdk_vendor: Option<String>,
    #[serde(default, alias = "jdkVersion")]
    jdk_version: Option<u16>,
    #[serde(default)]
    venv: Option<String>,
    #[serde(default)]
    runner: Option<String>,
    #[serde(alias = "runId")]
    run_id: Option<String>,
    #[serde(default)]
    mode: ProveModeParam,
    verify: Option<String>,
    out: Option<String>,
    #[serde(default = "default_prove_max_probes")]
    max_probes: usize,
    #[serde(default)]
    runtime: RuntimeParam,
    #[serde(alias = "workingDir")]
    working_dir: Option<String>,
    store: Option<String>,
    cp: Option<String>,
    junit: Option<bool>,
    python: Option<String>,
    #[serde(default)]
    tasks: Vec<String>,
    passing_order: Option<Vec<String>>,
    failing_order: Option<Vec<String>>,
    task_order_seed: Option<u64>,
    #[serde(default)]
    output_files: Vec<String>,
    #[serde(default = "default_prove_seeds")]
    seeds: u64,
    #[serde(default)]
    gradle_args: Vec<String>,
    #[serde(
        default,
        alias = "expectedSignature",
        deserialize_with = "deserialize_string_or_vec"
    )]
    expected_signature: Vec<String>,
    #[serde(default, alias = "signatureFile")]
    signature_file: Option<String>,
}

fn default_prove_max_probes() -> usize {
    64
}

fn default_prove_seeds() -> u64 {
    10
}

#[derive(Deserialize)]
struct WhyNoReproParams {
    #[serde(
        default,
        alias = "expectedSignature",
        deserialize_with = "deserialize_signature"
    )]
    pub expected_signature: Option<String>,
    #[serde(default, alias = "signatureFile")]
    signature_file: Option<String>,
    #[serde(alias = "runId")]
    run_id: Option<String>,
    capsule: Option<String>,
    target: Option<String>,
    #[serde(alias = "workingDir")]
    working_dir: Option<String>,
    store: Option<String>,
}

#[derive(Deserialize)]
struct ReproParams {
    #[serde(default, alias = "agentJar")]
    agent_jar: Option<String>,
    #[serde(default)]
    cp: Option<String>,
    #[serde(default, alias = "projectDir", alias = "dir")]
    project_dir: Option<String>,
    capsule: Option<String>,
    #[serde(default)]
    last: bool,
    #[serde(alias = "workingDir")]
    working_dir: Option<String>,
    #[serde(default = "default_repro_seeds")]
    seeds: u64,
    jobs: Option<usize>,
    store: Option<String>,
    #[serde(
        default,
        alias = "expectedSignature",
        deserialize_with = "deserialize_string_or_vec"
    )]
    expected_signature: Vec<String>,
    #[serde(default, alias = "signatureFile")]
    signature_file: Option<String>,
    #[serde(default)]
    target: Option<String>,
}

fn default_repro_seeds() -> u64 {
    200
}

/// F-TRUST-09: over MCP the caller is a model, not the person, so `rewind_repro` confines what
/// it forwards: no string argument may look like a CLI flag, and `cp` entries / `agent_jar` must
/// lie inside the project, the dependency caches, rewind's home, or a local JDK home (the same
/// `CapsuleTrustPolicy` the CLI applies to capsules). The CLI itself stays unrestricted.
fn validate_repro_trust(p: &ReproParams) -> std::result::Result<(), String> {
    let strings = [
        ("capsule", p.capsule.as_deref()),
        ("project_dir", p.project_dir.as_deref()),
        ("working_dir", p.working_dir.as_deref()),
        ("store", p.store.as_deref()),
        ("agent_jar", p.agent_jar.as_deref()),
        ("cp", p.cp.as_deref()),
        ("signature_file", p.signature_file.as_deref()),
        ("target", p.target.as_deref()),
    ];
    let sigs = p.expected_signature.iter().map(|s| ("expected_signature", Some(s.as_str())));
    for (name, val) in strings.into_iter().chain(sigs) {
        if let Some(v) = val.filter(|v| v.trim_start().starts_with('-')) {
            return Err(format!("rewind_repro: `{name}` must not start with '-' (got '{v}')"));
        }
    }
    let cwd = std::env::current_dir()
        .map_err(|e| format!("rewind_repro: failed to resolve current directory: {e}"))?;
    let canonical_cwd = canonicalize_or_lex(&cwd)?;
    let env_root = effective_workspace_root();
    if let Some(raw_wd) = p.working_dir.as_deref() {
        if raw_wd.chars().any(char::is_control) {
            return Err("rewind_repro: working_dir must not contain control characters".to_string());
        }
    }
    let explicit_wd = non_empty(p.working_dir.as_deref()).is_some();
    let wd = if let Some(raw_wd) = non_empty(p.working_dir.as_deref()) {
        confine_mcp_dir_inner(
            "working_dir",
            raw_wd,
            &cwd,
            &canonical_cwd,
            &canonical_cwd,
            true,
            false,
            env_root.as_deref(),
        )?
    } else {
        canonical_cwd.clone()
    };
    if let Some(raw_pd) = p.project_dir.as_deref() {
        if raw_pd.chars().any(char::is_control) {
            return Err("rewind_repro: project_dir must not contain control characters".to_string());
        }
    }
    let workspace = if let Some(raw_pd) = non_empty(p.project_dir.as_deref()) {
        confine_mcp_dir_inner(
            "project_dir",
            raw_pd,
            &wd,
            &wd,
            &canonical_cwd,
            false,
            explicit_wd,
            env_root.as_deref(),
        )?
    } else {
        wd.clone()
    };
    if let Some(raw_store) = p.store.as_deref() {
        if raw_store.chars().any(char::is_control) {
            return Err("rewind_repro: store must not contain control characters".to_string());
        }
    }
    if let Some(raw_store) = non_empty(p.store.as_deref()) {
        confine_mcp_dir_inner(
            "store",
            raw_store,
            &wd,
            &wd,
            &canonical_cwd,
            false,
            explicit_wd,
            env_root.as_deref(),
        )?;
    }

    if p.cp.is_none() && p.agent_jar.is_none() {
        return Ok(());
    }
    let policy = rewind_core::capsule::trust::CapsuleTrustPolicy::discover(
        &workspace,
        rewind_core::capsule::trust::TrustOptions::default(),
    );
    let resolve = |e: &Path| if e.is_absolute() { e.to_path_buf() } else { workspace.join(e) };
    if let Some(jar) = non_empty(p.agent_jar.as_deref()) {
        if !policy.is_trusted_classpath_entry(&resolve(Path::new(jar))) {
            return Err(format!(
                "rewind_repro: agent_jar '{jar}' is outside the project, dependency caches, and rewind home; a person can pass it to the CLI with --agent-jar"
            ));
        }
    }
    if let Some(cp) = non_empty(p.cp.as_deref()) {
        for entry in std::env::split_paths(cp).filter(|e| !e.as_os_str().is_empty()) {
            if !policy.is_trusted_classpath_entry(&resolve(&entry)) {
                return Err(format!(
                    "rewind_repro: cp entry '{}' is outside the project, dependency caches, and rewind home; a person can pass it to the CLI with --cp",
                    entry.display()
                ));
            }
        }
    }
    Ok(())
}

fn resolve_bin(env_key: &str, bin_name: &str) -> Result<PathBuf> {
    if let Ok(env_val) = std::env::var(env_key) {
        let trimmed = env_val.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed));
        }
    }

    let exe_file_name = if cfg!(windows) {
        format!("{bin_name}.exe")
    } else {
        bin_name.to_string()
    };

    if let Ok(cur_exe) = std::env::current_exe() {
        if let Some(exe_dir) = cur_exe.parent() {
            let sibling = exe_dir.join(&exe_file_name);
            if sibling.is_file() {
                return Ok(sibling);
            }
            if exe_dir.file_name().and_then(|s| s.to_str()) == Some("deps") {
                if let Some(parent_dir) = exe_dir.parent() {
                    let parent_sibling = parent_dir.join(&exe_file_name);
                    if parent_sibling.is_file() {
                        return Ok(parent_sibling);
                    }
                }
            }
        }
    }

    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(&exe_file_name);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }

    bail!(
        "could not locate '{bin_name}' binary (checked {env_key}, sibling of current_exe, and PATH)"
    )
}

pub fn resolve_runtime_bin(runtime: RuntimeKind) -> Result<PathBuf> {
    let (env_key, bin_name) = match runtime {
        RuntimeKind::Python => ("REWIND_PY_BIN", "rewindpy"),
        RuntimeKind::Jvm => ("REWIND_JVM_BIN", "rewindjvm"),
    };
    resolve_bin(env_key, bin_name)
}

/// Locate the unified `rewind` CLI binary (`REWIND_BIN`, sibling executable, or `PATH`).
pub fn resolve_rewind_bin() -> Result<PathBuf> {
    resolve_bin("REWIND_BIN", "rewind")
}

fn infer_check_runtime(
    runtime: RuntimeParam,
    target: &str,
    working_dir: Option<&str>,
) -> Result<RuntimeKind> {
    match runtime {
        RuntimeParam::Python => return Ok(RuntimeKind::Python),
        RuntimeParam::Jvm => return Ok(RuntimeKind::Jvm),
        RuntimeParam::Auto => {}
    }

    if target.contains("::") || target.contains(".py") {
        return Ok(RuntimeKind::Python);
    }
    if target.contains('#') {
        return Ok(RuntimeKind::Jvm);
    }

    let base = working_dir.map(Path::new).unwrap_or_else(|| Path::new("."));
    let has_py_project = base.join("pyproject.toml").is_file();
    let has_jvm_project = base.join("build.gradle.kts").is_file()
        || base.join("build.gradle").is_file()
        || base.join("pom.xml").is_file();

    match (has_py_project, has_jvm_project) {
        (true, false) => Ok(RuntimeKind::Python),
        (false, true) => Ok(RuntimeKind::Jvm),
        _ => bail!(
            "could not infer runtime for target '{target}'; pass runtime='python' or runtime='jvm'"
        ),
    }
}

fn resolve_store_for_run(
    run_id: &str,
    store: Option<&str>,
    working_dir: Option<&str>,
) -> Result<(RunStore, RunRecord, PathBuf, PathBuf)> {
    core_resolve_store_for_run(run_id, store.map(Path::new), working_dir.map(Path::new))
}

fn run_cli_json(bin: &Path, args: &[String], working_dir: Option<&str>) -> Result<Value> {
    let mut cmd = Command::new(bin);
    cmd.args(args);
    if let Some(wd) = working_dir {
        let wd_path = Path::new(wd);
        if !wd_path.is_dir() {
            bail!("working_dir '{}' does not exist", wd_path.display());
        }
        cmd.current_dir(wd_path);
    }

    let command: Vec<String> = std::iter::once(bin.display().to_string())
        .chain(args.iter().cloned())
        .collect();
    let finished = match crate::supervise::run(cmd) {
        Ok(f) => f,
        Err(crate::supervise::RunError::Spawn(e)) => {
            return Err(cli_failure("spawn", format!("failed to spawn {}: {e}", bin.display()),
                None, b"", b"", &command));
        }
        Err(crate::supervise::RunError::Stopped { stop, stdout, stderr_tail }) => {
            let message = match stop {
                crate::supervise::Stop::Timeout => "tool call exceeded its deadline (timeout_s); its process tree was killed",
                crate::supervise::Stop::Cancelled => "tool call was cancelled; its process tree was killed",
            };
            return Err(cli_failure(stop.kind(), message.to_string(), None, &stdout,
                &stderr_tail, &command));
        }
    };

    let stdout_str = String::from_utf8_lossy(&finished.stdout);
    let trimmed = stdout_str.trim();

    // `check --json`, `replay --json`, and `fork --json` exit non-zero on detected bugs/divergences
    // while emitting valid structured JSON to stdout.
    if !trimmed.is_empty() && !finished.stdout_overflow {
        if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
            // Structured CLI `--json` error envelopes exit non-zero with a top-level `"error"` object;
            // surface them as MCP tool errors rather than successful JSON payloads.
            let is_error_envelope = !finished.status.success()
                && parsed.as_object().is_some_and(|o| o.contains_key("error"));
            if !is_error_envelope {
                return Ok(parsed);
            }
        }
    }

    let code = finished.status.code();
    let (kind, message) = if finished.status.success() {
        ("invalid_output", format!("{} exited 0 without a valid JSON document on stdout", bin.display()))
    } else {
        ("cli_exit", format!("{} exited with code {} without valid JSON output", bin.display(),
            code.map_or("none (killed by a signal)".to_string(), |c| c.to_string())))
    };
    Err(cli_failure(kind, message, code, &finished.stdout, &finished.stderr_tail, &command))
}

/// Bytes kept from each end of a failed child's output in error results.
const TAIL_BYTES: usize = 4096;

fn tail(bytes: &[u8]) -> (String, bool) {
    if bytes.len() <= TAIL_BYTES {
        return (String::from_utf8_lossy(bytes).into_owned(), false);
    }
    let s = String::from_utf8_lossy(&bytes[bytes.len() - TAIL_BYTES..]);
    // Drop a possibly split first character.
    (s.trim_start_matches('\u{FFFD}').to_string(), true)
}

/// A failed CLI call, rendered as the structured `isError` JSON body.
#[derive(Debug)]
struct CliFailure(Value);

impl std::fmt::Display for CliFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for CliFailure {}

fn check_in_process_cancelled(tool: &str) -> Result<()> {
    if let Some(stop) = crate::supervise::current_stop() {
        let message = match stop {
            crate::supervise::Stop::Timeout => {
                format!("{tool} exceeded its deadline (timeout_s) and was cancelled")
            }
            crate::supervise::Stop::Cancelled => format!("{tool} was cancelled"),
        };
        return Err(cli_failure(
            stop.kind(),
            message,
            None,
            b"",
            b"",
            &[tool.to_string()],
        ));
    }
    Ok(())
}

fn cli_failure(
    kind: &str,
    message: String,
    exit_code: Option<i32>,
    stdout: &[u8],
    stderr: &[u8],
    command: &[String],
) -> anyhow::Error {
    let scrubber = SecretScrubber::from_ambient_env();
    let (stdout_tail, stdout_truncated) = tail(stdout);
    let (stderr_tail, stderr_truncated) = tail(stderr);
    let stdout_tail = scrubber.scrub_excerpt(&stdout_tail);
    let stderr_tail = scrubber.scrub_excerpt(&stderr_tail);
    let message = scrubber.scrub(&message);
    let command = scrubber.scrub_argv(command);
    let next: Vec<&str> = match kind {
        "timeout" => vec!["Raise `timeout_s` (or REWIND_MCP_TOOL_TIMEOUT_S), or narrow the call (fewer seeds, tasks or tests)."],
        "spawn" => vec!["Install the rewind binaries or point REWIND_BIN / REWIND_JVM_BIN / REWIND_PY_BIN at them."],
        "cli_exit" | "invalid_output" => vec!["Read `stderrTail`; run `command` in a terminal from working_dir to reproduce."],
        _ => vec![],
    };
    anyhow::Error::new(CliFailure(json!({
        "error": {
            "kind": kind,
            "message": message,
            "exitCode": exit_code,
            "stderrTail": stderr_tail,
            "stderrTruncated": stderr_truncated,
            "stdoutTail": stdout_tail,
            "stdoutTruncated": stdout_truncated,
            "command": command,
        },
        "next": next,
    })))
}

fn build_check_args(runtime: RuntimeKind, p: CheckParams) -> Result<Vec<String>> {
    let mut args = vec!["check".to_string()];

    if runtime == RuntimeKind::Jvm {
        if let Some(cp) = p.cp.as_deref() {
            args.push("--cp".to_string());
            args.push(cp.to_string());
        }
        if p.junit.unwrap_or(false) {
            args.push("--junit".to_string());
        }
        for item in p.gradle_args {
            let trimmed = item.trim();
            if !trimmed.is_empty() {
                if trimmed.starts_with('-') {
                    args.push(format!("--gradle-arg={trimmed}"));
                } else {
                    args.push("--gradle-arg".to_string());
                    args.push(trimmed.to_string());
                }
            }
        }
        for item in p.include_packages {
            let trimmed = item.trim();
            if !trimmed.is_empty() {
                args.push("--include-package".to_string());
                args.push(trimmed.to_string());
            }
        }
        for item in p.exclude_packages {
            let trimmed = item.trim();
            if !trimmed.is_empty() {
                args.push("--exclude-package".to_string());
                args.push(trimmed.to_string());
            }
        }
        for item in p.jvm_args {
            let trimmed = item.trim();
            if !trimmed.is_empty() {
                if trimmed.starts_with('-') {
                    args.push(format!("--jvm-arg={trimmed}"));
                } else {
                    args.push("--jvm-arg".to_string());
                    args.push(trimmed.to_string());
                }
            }
        }
        push_option(&mut args, "--agent-jar", non_empty(p.agent_jar.as_deref()));
        push_option(&mut args, "--jdk-vendor", non_empty(p.jdk_vendor.as_deref()));
        push_option(&mut args, "--jdk-version", p.jdk_version);
    } else {
        push_option(&mut args, "--python", non_empty(p.python.as_deref()));
        push_option(&mut args, "--venv", non_empty(p.venv.as_deref()));
        push_option(&mut args, "--runner", non_empty(p.runner.as_deref()));
    }

    args.push("--json".to_string());
    args.push("--seeds".to_string());
    args.push(p.seeds.to_string());

    if let Some(seed) = p.seed {
        args.push("--seed".to_string());
        args.push(seed.to_string());
    }
    if let Some(strategy) = p.strategy {
        validate_check_strategy(&strategy)?;
        args.push("--strategy".to_string());
        args.push(strategy);
    }
    if p.port_isolation {
        args.push("--port-isolation".into());
    }
    for rule in p.fault_spec {
        args.extend(["--fault-spec".into(), rule]);
    }
    push_option(&mut args, "--queue-delay-max-ms", p.queue_delay_max_ms);
    push_option(&mut args, "--gradle-task", p.gradle_task);
    push_option(&mut args, "--preempt-on", p.preempt_on);
    if p.all_deterministic.unwrap_or(false) {
        args.push("--all-deterministic".to_string());
    }
    if let Some(depth) = p.depth {
        args.push("--depth".to_string());
        args.push(depth.to_string());
    }
    if let Some(k) = p.max_preemptions {
        args.push("--max-preemptions".to_string());
        args.push(k.to_string());
    }
    if let Some(jobs) = p.jobs {
        args.push("--jobs".to_string());
        args.push(jobs.to_string());
    }
    if let Some(store) = p.store {
        args.push("--store".to_string());
        args.push(store);
    }
    if p.detect_external_io.unwrap_or(false) {
        args.push("--detect-external-io".to_string());
    }
    if p.fail_on_external_io.unwrap_or(false) {
        args.push("--fail-on-external-io".to_string());
    }
    if let Some(modes) = p.fault_inject {
        let cleaned: Vec<String> = modes
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if !cleaned.is_empty() {
            args.push("--fault-inject".to_string());
            args.push(cleaned.join(","));
        }
    }
    if p.clock_chaos.unwrap_or(false) {
        args.push("--clock-chaos".to_string());
    }
    if let Some(epoch) = p.clock_epoch {
        let parsed = ClockEpoch::from_str_name(&epoch).ok_or_else(|| {
            anyhow::anyhow!(
                "unsupported clock_epoch '{epoch}' (expected 'midnight', 'leap_day', 'y2038', or 'dst')"
            )
        })?;
        args.push("--clock-epoch".to_string());
        args.push(parsed.as_str().to_string());
    }
    if p.listdir_shuffle.unwrap_or(false) {
        args.push("--listdir-shuffle".to_string());
    }
    if p.hermetic_fs.unwrap_or(false) {
        args.push("--hermetic-fs".to_string());
    }
    if p.fail_on_unhermetic_fs.unwrap_or(false) {
        args.push("--fail-on-unhermetic-fs".to_string());
    }
    if p.scrub_env.unwrap_or(false) {
        args.push("--scrub-env".to_string());
    }
    if p.gc_chaos.unwrap_or(false) {
        args.push("--gc-chaos".to_string());
    }
    if let Some(seed) = p.test_order_seed {
        args.push("--test-order-seed".to_string());
        args.push(seed.to_string());
    }
    if p.check_state_leak.unwrap_or(false) {
        args.push("--check-state-leak".to_string());
    }
    if p.detect_subprocess.unwrap_or(false) {
        args.push("--detect-subprocess".to_string());
    }
    if p.detect_lock_cycles.unwrap_or(false) {
        args.push("--detect-lock-cycles".to_string());
    }
    if p.detect_races.unwrap_or(false) {
        args.push("--detect-races".to_string());
    }
    if p.check_resource_leaks.unwrap_or(false) {
        args.push("--check-resource-leaks".to_string());
    }
    if p.cancel_chaos.unwrap_or(false) {
        args.push("--cancel-chaos".to_string());
    }
    if p.seed_entropy.unwrap_or(false) {
        args.push("--seed-entropy".to_string());
    }
    if p.spurious_wakeups.unwrap_or(false) {
        args.push("--spurious-wakeups".to_string());
    }
    if p.stale_reads.unwrap_or(false) {
        args.push("--stale-reads".to_string());
    }
    if p.timeout_chaos.unwrap_or(false) {
        args.push("--timeout-chaos".to_string());
    }
    if p.interrupt_chaos.unwrap_or(false) {
        args.push("--interrupt-chaos".to_string());
    }
    if p.no_cache.unwrap_or(false) {
        args.push("--no-cache".to_string());
    }
    if p.collection_shuffle.unwrap_or(false) {
        args.push("--collection-shuffle".to_string());
    }
    if p.check_static_mutation.unwrap_or(false) {
        args.push("--check-static-mutation".to_string());
    }
    if p.detect_port_leaks.unwrap_or(false) {
        args.push("--detect-port-leaks".to_string());
    }
    if p.detect_check_then_act.unwrap_or(false) {
        args.push("--detect-check-then-act".to_string());
    }
    if p.detect_fragile_asserts.unwrap_or(false) {
        args.push("--detect-fragile-asserts".to_string());
    }
    if p.shuffle_classpath.unwrap_or(false) {
        args.push("--shuffle-classpath".to_string());
    }
    if let Some(ns) = p.step_cost_ns {
        args.push("--step-cost-ns".to_string());
        args.push(ns.to_string());
    }
    if let Some(pct) = p.sleep_jitter_pct {
        args.push("--sleep-jitter-pct".to_string());
        args.push(pct.to_string());
    }
    if p.fail_on_unmanaged.unwrap_or(false) {
        args.push("--fail-on-unmanaged".to_string());
    }
    if let Some(wt) = p.wall_timeout {
        let trimmed = wt.trim();
        if !trimmed.is_empty() {
            args.push("--wall-timeout".to_string());
            args.push(trimmed.to_string());
        }
    }
    push_option(&mut args, "--max-steps", p.max_steps);
    push_option(
        &mut args,
        "--timeout-virtual",
        non_empty(p.timeout_virtual.as_deref()),
    );
    push_option(
        &mut args,
        "--granularity",
        non_empty(p.granularity.as_deref()),
    );
    push_option(&mut args, "--unmanaged", non_empty(p.unmanaged.as_deref()));
    push_option(
        &mut args,
        "--executor-descriptors",
        non_empty(p.executor_descriptors.as_deref()),
    );
    if p.no_warm_pool.unwrap_or(false) {
        args.push("--no-warm-pool".to_string());
    }
    if p.sql_row_shuffle.unwrap_or(false) {
        args.push("--sql-row-shuffle".to_string());
    }
    if p.detect_fs_case_mismatch.unwrap_or(false) {
        args.push("--detect-fs-case-mismatch".to_string());
    }
    if p.check_obstruction_freedom.unwrap_or(false) {
        args.push("--check-obstruction-freedom".to_string());
    }
    if p.tz_chaos.unwrap_or(false) {
        args.push("--tz-chaos".to_string());
    }
    if p.locale_chaos.unwrap_or(false) {
        args.push("--locale-chaos".to_string());
    }
    if p.fs_chaos.unwrap_or(false) {
        args.push("--fs-chaos".to_string());
    }
    if p.dns_chaos.unwrap_or(false) {
        args.push("--dns-chaos".to_string());
    }
    if p.net_record.unwrap_or(false) {
        args.push("--net-record".to_string());
    }
    if p.net_replay.unwrap_or(false) {
        args.push("--net-replay".to_string());
    }
    if p.propagate_children.unwrap_or(false) {
        args.push("--propagate-children".to_string());
    }

    if let Some(spec) = p
        .target_bci_set
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        args.push("--target-bci-set".to_string());
        args.push(spec.to_string());
    }

    append_signature_cli_args(&mut args, &p.expected_signature, p.signature_file.as_deref());

    args.push("--".to_string());
    args.push(p.target);
    Ok(args)
}

fn scrub_value_strings(val: &mut Value, scrubber: &SecretScrubber) {
    match val {
        Value::String(s) => {
            if let std::borrow::Cow::Owned(scrubbed) = scrubber.scrub_cow(s) {
                *s = scrubbed;
            }
        }
        Value::Array(items) => {
            for item in items {
                scrub_value_strings(item, scrubber);
            }
        }
        Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                if matches!(k.as_str(), "stderrTail" | "stdoutTail") {
                    if let Value::String(s) = v {
                        *s = scrubber.scrub_excerpt(s);
                        continue;
                    }
                }
                scrub_value_strings(v, scrubber);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

fn compact_check_json(val: &mut Value) {
    // Surface key analysis fields at top-level for direct consumption while keeping token output compact.
    if let Some(obj) = val.as_object_mut() {
        if let Some(analysis) = obj.get("analysis").and_then(|a| a.as_object()).cloned() {
            for key in [
                "decidingStep",
                "decidingRange",
                "decidingEvent",
                "firstDivergence",
                "passingForkRunId",
                "passingForkStep",
                "confidenceWarning",
            ] {
                if !obj.contains_key(key) {
                    if let Some(v) = analysis.get(key) {
                        obj.insert(key.to_string(), v.clone());
                    }
                }
            }
        }
        // Full passing records are dropped for size, but their ids stay so a caller
        // can still diff against or fork from a retained passing run.
        if let Some(Value::Array(passing)) = obj.remove("retainedPassing") {
            let ids: Vec<Value> = passing
                .iter()
                .filter_map(|r| r.get("runId").cloned())
                .collect();
            obj.insert("retainedPassingRunIds".into(), Value::Array(ids));
        }
        for key in ["firstFailure", "firstUnmatchedFailure"] {
            if let Some(ff) = obj.get_mut(key).and_then(|v| v.as_object_mut()) {
                ff.remove("command");
            }
        }
        if let Some(ex) = obj.get_mut("exhaustive").and_then(|v| v.as_object_mut()) {
            if let Some(ff) = ex.get_mut("firstFailure").and_then(|v| v.as_object_mut()) {
                ff.remove("command");
            }
            for list_key in ["records", "retainedPassing", "failedRuns"] {
                if let Some(items) = ex.get_mut(list_key).and_then(|v| v.as_array_mut()) {
                    for item in items.iter_mut() {
                        if let Some(rec) = item.as_object_mut() {
                            rec.remove("command");
                        }
                    }
                }
            }
        }
        for array_key in ["failedRuns", "harnessErrorRuns"] {
            let mut counts = None;
            if let Some(runs) = obj.get_mut(array_key).and_then(|v| v.as_array_mut()) {
                let total = runs.len();
                runs.truncate(CHECK_RUNS_SHOWN);
                counts = Some(json!({
                    "total": total,
                    "returned": runs.len(),
                    "truncated": total > runs.len(),
                }));
                for item in runs.iter_mut() {
                    if let Some(run_obj) = item.as_object() {
                        let mut compact = Map::new();
                        for k in [
                            "runId",
                            "seed",
                            "status",
                            "steps",
                            "failure",
                            "targetReached",
                            "targetName",
                            "signatureMatched",
                            "matchedSignature",
                            "perturbationInduced",
                            "perturbationKind",
                            "firstBlocker",
                            "faultTelemetry",
                        ] {
                            if let Some(val) = run_obj.get(k) {
                                compact.insert(k.to_string(), val.clone());
                            }
                        }
                        *item = Value::Object(compact);
                    }
                }
            }
            if let Some(counts) = counts {
                obj.insert(format!("{array_key}Count"), counts);
            }
        }
    }
    let scrubber = SecretScrubber::from_ambient_env();
    scrub_value_strings(val, &scrubber);
}

/// How many `failedRuns` / `harnessErrorRuns` entries `rewind_check` returns.
const CHECK_RUNS_SHOWN: usize = 5;

fn run_rewind_check(p: CheckParams) -> Result<Value> {
    let runtime = infer_check_runtime(p.runtime, &p.target, p.working_dir.as_deref())?;
    // Signature options and mixed runtime flags belong to the unified parser.
    let unified = !p.expected_signature.is_empty()
        || p.signature_file.is_some()
        || (runtime == RuntimeKind::Jvm
            && (p.preempt_on.is_some()
                || p.python.is_some()
                || p.venv.is_some()
                || p.runner.is_some()))
        || (runtime == RuntimeKind::Python
            && (p.gradle_task.is_some()
                || !p.gradle_args.is_empty()
                || !p.include_packages.is_empty()
                || !p.exclude_packages.is_empty()
                || !p.jvm_args.is_empty()
                || p.cp.is_some()
                || p.junit.unwrap_or(false)
                || p.agent_jar.is_some()
                || p.jdk_vendor.is_some()
                || p.jdk_version.is_some()));
    let working_dir = p.working_dir.clone();
    let mut args = build_check_args(runtime, p)?;
    let bin = if unified {
        args.splice(1..1, ["--runtime".into(), runtime.to_string()]);
        resolve_rewind_bin()?
    } else {
        resolve_runtime_bin(runtime)?
    };

    let mut val = run_cli_json(&bin, &args, working_dir.as_deref())?;
    compact_check_json(&mut val);
    Ok(val)
}

fn resolve_runtime_for_existing(param: RuntimeParam, rec: &RunRecord) -> RuntimeKind {
    match param {
        RuntimeParam::Auto => rec.runtime,
        RuntimeParam::Python => RuntimeKind::Python,
        RuntimeParam::Jvm => RuntimeKind::Jvm,
    }
}

fn resolve_cli_store_arg(
    explicit_store: Option<String>,
    resolved_store_dir: &Path,
) -> Option<String> {
    if explicit_store.is_some() {
        explicit_store
    } else if env_store_dir().is_some() {
        None
    } else {
        Some(resolved_store_dir.to_string_lossy().into_owned())
    }
}

fn run_rewind_replay(p: ReplayParams) -> Result<Value> {
    let (_rs, rec, _run_dir, resolved_store_dir) =
        resolve_store_for_run(&p.run_id, p.store.as_deref(), p.working_dir.as_deref())?;
    let runtime = resolve_runtime_for_existing(p.runtime, &rec);
    let bin = resolve_runtime_bin(runtime)?;
    let mut args = vec!["replay".to_string(), "--json".to_string(), rec.run_id];
    if let Some(store) = resolve_cli_store_arg(p.store, &resolved_store_dir) {
        args.push("--store".to_string());
        args.push(store);
    }
    run_cli_json(&bin, &args, p.working_dir.as_deref())
}

fn run_rewind_fork(p: ForkParams) -> Result<Value> {
    let (_rs, rec, _run_dir, resolved_store_dir) =
        resolve_store_for_run(&p.run_id, p.store.as_deref(), p.working_dir.as_deref())?;
    let runtime = resolve_runtime_for_existing(p.runtime, &rec);
    let bin = resolve_runtime_bin(runtime)?;
    let mut args = vec![
        "fork".to_string(),
        "--json".to_string(),
        rec.run_id,
        "--from".to_string(),
        p.step.to_string(),
    ];
    if let Some(seed) = p.seed {
        args.push("--seed".to_string());
        args.push(seed.to_string());
    }
    if let Some(strategy) = p.strategy {
        validate_strategy(&strategy)?;
        args.push("--strategy".to_string());
        args.push(strategy);
    }
    if let Some(store) = resolve_cli_store_arg(p.store, &resolved_store_dir) {
        args.push("--store".to_string());
        args.push(store);
    }
    run_cli_json(&bin, &args, p.working_dir.as_deref())
}

fn run_rewind_events(p: EventsParams) -> Result<Value> {
    if let (Some(from), Some(to)) = (p.from, p.to) {
        if from > to {
            bail!("invalid step range: from ({from}) must be <= to ({to})");
        }
    }

    let (_store, rec, run_dir, _store_dir) =
        resolve_store_for_run(&p.run_id, p.store.as_deref(), p.working_dir.as_deref())?;

    if !run_dir.join("events.jsonl").is_file() && rec.status == RunStatus::Pass {
        bail!(
            "run {} has no events.jsonl (passing runs keep no events by default; re-run with --keep-passing)",
            rec.run_id
        );
    }

    let kind_filter = match &p.kind {
        Some(k) => match EventKind::from_str_name(k) {
            Some(parsed) => Some(parsed),
            None => bail!("unknown event kind '{k}'"),
        },
        None => None,
    };

    let keep = |ev: &CanonicalEvent| {
        p.from.map_or(true, |from| ev.step >= from)
            && p.to.map_or(true, |to| ev.step <= to)
            && p.thread.as_ref().map_or(true, |tid| &ev.tid == tid)
            && kind_filter.map_or(true, |kind| ev.kind == kind)
    };
    // Stream the log (same validation and errors as `read_run_events`): count every match but
    // retain only the first `limit`.
    let limit = p.limit.unwrap_or(50).min(200);
    let mut matched: Vec<CanonicalEvent> = Vec::new();
    let mut total_matched = 0usize;
    rewind_core::events::for_each_validated_event(&run_dir.join("events.jsonl"), |ev| {
        if keep(&ev) {
            total_matched += 1;
            if matched.len() < limit {
                matched.push(ev);
            }
        }
    })?;
    let truncated = total_matched > matched.len();

    Ok(json!({
        "runId": rec.run_id,
        "totalMatched": total_matched,
        "returned": matched.len(),
        "truncated": truncated,
        "events": matched,
    }))
}

fn run_rewind_where(p: WhereParams) -> Result<Value> {
    let (store, rec, _run_dir, _store_dir) =
        resolve_store_for_run(&p.run_id, p.store.as_deref(), p.working_dir.as_deref())?;
    let step = p.step.unwrap_or_else(|| {
        rec.failure
            .as_ref()
            .and_then(|f| f.step)
            .unwrap_or(rec.steps)
    });
    let snapshot = reconstruct_where_from_store(&store, &rec.run_id, step, p.context_window)?;
    let mut val = serde_json::to_value(&snapshot)?;
    if let Some(obj) = val.as_object_mut() {
        if let Some(ref kind) = snapshot.localization_kind {
            obj.insert("localizationKind".to_string(), Value::String(kind.clone()));
        }
        if let Some(ref blocker) = snapshot.blocker_localization {
            obj.insert(
                "blockerLocalization".to_string(),
                serde_json::to_value(blocker)?,
            );
            let class_part = blocker
                .class_name
                .as_deref()
                .map(|c| format!(" in {c}"))
                .unwrap_or_default();
            let exc_part = blocker
                .exception_type
                .as_deref()
                .map(|e| format!(" ({e})"))
                .unwrap_or_default();
            let loc_part = blocker
                .stack_top
                .as_deref()
                .map(|s| format!(" at {s}"))
                .unwrap_or_default();
            let msg_part = if blocker.message.is_empty() {
                String::new()
            } else {
                format!(": {}", blocker.message)
            };
            let pre_concurrency_note = if step == 0 {
                " (failed before reaching concurrency scheduling steps)"
            } else {
                ""
            };
            obj.insert(
                "summary".to_string(),
                Value::String(format!(
                    "setup/blocker localization at phase='{}'{}{}{}{}{}",
                    blocker.phase, class_part, exc_part, loc_part, msg_part, pre_concurrency_note
                )),
            );
            let mut next = vec![format!(
                "rewind_why_no_repro(run_id=\"{}\")",
                snapshot.run_id
            )];
            if let Some(ref stack_top) = blocker.stack_top {
                next.push(format!(
                    "Resolve setup/blocker at {stack_top} ({}) before sweeping schedules",
                    blocker.phase
                ));
            } else {
                next.push(format!(
                    "Resolve setup/blocker in phase '{}' before sweeping schedules",
                    blocker.phase
                ));
            }
            obj.insert("next".to_string(), json!(next));
        }
    }
    Ok(val)
}

/// Characters kept from a failure message in compact `rewind_ls` rows.
const LS_FAILURE_CHARS: usize = 200;

fn format_ls_runs(runs: &[RunRecord], verbose: bool) -> Result<Vec<Value>> {
    let scrubber = SecretScrubber::from_ambient_env();
    let mut out = Vec::with_capacity(runs.len());
    for rec in runs {
        if verbose {
            let mut val = serde_json::to_value(rec)?;
            if let Some(obj) = val.as_object_mut() {
                obj.insert("command".into(), json!(scrubber.scrub_argv(&rec.command)));
            }
            scrub_value_strings(&mut val, &scrubber);
            out.push(val);
            continue;
        }
        let failure = rec.failure.as_ref().map(|f| {
            let scrubbed_msg = scrubber.scrub(&f.message);
            let line = format!("{}: {}", f.kind, scrubbed_msg.replace('\n', " "));
            if line.chars().count() > LS_FAILURE_CHARS {
                let cut: String = line.chars().take(LS_FAILURE_CHARS).collect();
                format!("{cut}…")
            } else {
                line
            }
        });
        out.push(json!({
            "runId": rec.run_id,
            "runtime": rec.runtime,
            "status": rec.status,
            "strategy": rec.strategy,
            "seed": rec.seed,
            "steps": rec.steps,
            "target": rec.target,
            "startedAtUtc": rec.started_at_utc,
            "failure": failure,
        }));
    }
    Ok(out)
}

fn run_rewind_ls(p: LsParams) -> Result<Value> {
    let status_filter = match &p.status {
        Some(s) => match RunStatus::from_str_name(s) {
            Some(parsed) => Some(parsed),
            None => bail!("unknown status '{s}'"),
        },
        None => None,
    };

    let res = list_runs_across_stores(
        p.store.as_deref().map(Path::new),
        p.working_dir.as_deref().map(Path::new),
        status_filter,
        p.target.as_deref(),
        0,
    )?;
    let total = res.runs.len();
    let shown = if p.limit == 0 { total } else { p.limit.min(total) };
    let formatted = format_ls_runs(&res.runs[..shown], p.verbose)?;

    let mut payload = json!({
        "storeDir": res.primary_store_dir.to_string_lossy(),
        "count": formatted.len(),
        "total": total,
        "returned": formatted.len(),
        "truncated": shown < total,
        "runs": formatted,
    });
    if res.searched_stores.len() > 1 {
        if let Some(obj) = payload.as_object_mut() {
            let dirs: Vec<String> = res
                .searched_stores
                .iter()
                .map(|d| d.to_string_lossy().into_owned())
                .collect();
            obj.insert("searchedStores".to_string(), json!(dirs));
        }
    }
    Ok(payload)
}

fn validate_strategy_in(s: &str, allowed: &[&str]) -> Result<()> {
    if allowed.contains(&s) {
        Ok(())
    } else {
        let expected = allowed
            .iter()
            .map(|name| format!("'{name}'"))
            .collect::<Vec<_>>()
            .join(", ");
        bail!("unsupported strategy '{s}' (expected {expected})")
    }
}

fn validate_strategy(s: &str) -> Result<()> {
    validate_strategy_in(s, SUPPORTED_STRATEGIES)
}

fn validate_check_strategy(s: &str) -> Result<()> {
    validate_strategy_in(s, SUPPORTED_CHECK_STRATEGIES)
}

fn non_empty(raw: Option<&str>) -> Option<&str> {
    raw.map(str::trim).filter(|s| !s.is_empty())
}

fn resolve_path_with_working_dir(raw: &str, working_dir: Option<&str>) -> PathBuf {
    let path = Path::new(raw);
    if path.is_relative() {
        if let Some(wd) = non_empty(working_dir) {
            return Path::new(wd).join(path);
        }
    }
    path.to_path_buf()
}

fn append_signature_cli_args(
    args: &mut Vec<String>,
    expected_signature: &[String],
    signature_file: Option<&str>,
) {
    for expr in expected_signature {
        let trimmed = expr.trim();
        if !trimmed.is_empty() {
            args.push("--expected-signature".to_string());
            args.push(trimmed.to_string());
        }
    }
    if let Some(sig_file) = non_empty(signature_file) {
        args.push("--signature-file".to_string());
        args.push(sig_file.to_string());
    }
}

fn append_prove_common_cli_args(args: &mut Vec<String>, p: &ProveParams) {
    if p.runtime != RuntimeParam::Auto {
        args.push("--runtime".to_string());
        args.push(p.runtime.as_str().to_string());
    }
    if let Some(store) = non_empty(p.store.as_deref()) {
        args.push("--store".to_string());
        args.push(store.to_string());
    }
    if let Some(out) = non_empty(p.out.as_deref()) {
        args.push("--out".to_string());
        args.push(out.to_string());
    }
    if let Some(cp) = non_empty(p.cp.as_deref()) {
        args.push("--cp".to_string());
        args.push(cp.to_string());
    }
    if p.junit.unwrap_or(false) {
        args.push("--junit".to_string());
    }
    if let Some(py) = non_empty(p.python.as_deref()) {
        args.push("--python".to_string());
        args.push(py.to_string());
    }
    push_option(
        args,
        "--snapshot-mode",
        p.snapshot_mode.map(SnapshotMode::as_str),
    );
    if p.no_warm_pool {
        args.push("--no-warm-pool".into());
    }
    for rule in &p.fault_spec {
        args.extend(["--fault-spec".into(), rule.clone()]);
    }
    for arg in &p.jvm_args {
        args.push(format!("--jvm-arg={arg}"));
    }
    push_option(args, "--jobs", p.jobs.as_ref());
    push_option(args, "--deciding-step", p.deciding_step.as_ref());
    push_option(args, "--unmanaged", p.unmanaged.as_ref());
    push_option(
        args,
        "--executor-descriptors",
        p.executor_descriptors.as_ref(),
    );
    push_option(args, "--queue-delay-max-ms", p.queue_delay_max_ms.as_ref());
    push_option(args, "--gradle-task", p.gradle_task.as_ref());
    push_option(args, "--preempt-on", p.preempt_on.as_ref());
    push_option(args, "--criu-vm", p.criu_vm.as_ref());
    push_option(
        args,
        "--snapshot-threshold-steps",
        p.snapshot_threshold_steps.as_ref(),
    );
    push_option(args, "--agent-jar", p.agent_jar.as_ref());
    push_option(args, "--jdk-vendor", p.jdk_vendor.as_ref());
    push_option(args, "--jdk-version", p.jdk_version.as_ref());
    push_option(args, "--venv", p.venv.as_ref());
    push_option(args, "--runner", p.runner.as_ref());
    append_signature_cli_args(args, &p.expected_signature, p.signature_file.as_deref());
}

#[derive(Clone, Debug, Default, Deserialize)]
struct CheckBuildSnapshotParams {
    #[serde(default)]
    mode: SnapshotMode,
    #[serde(default, alias = "criuVm")]
    criu_vm: Option<String>,
    #[serde(default, alias = "thresholdSteps")]
    threshold_steps: Option<u64>,
    #[serde(default, alias = "jdkVendor")]
    jdk_vendor: Option<String>,
    #[serde(default, alias = "jdkVersion")]
    jdk_version: Option<u16>,
}

#[derive(Default, Deserialize)]
struct CheckBuildEnvelopeParams {
    #[serde(default, alias = "workingDir")]
    working_dir: Option<String>,
    #[serde(default)]
    snapshot: CheckBuildSnapshotParams,
}

fn push_repeated_arg(args: &mut Vec<String>, flag: &str, values: &[String]) {
    for item in values {
        let trimmed = item.trim();
        if !trimmed.is_empty() {
            if trimmed.starts_with('-') {
                args.push(format!("{flag}={trimmed}"));
            } else {
                args.push(flag.to_string());
                args.push(trimmed.to_string());
            }
        }
    }
}

fn build_check_build_cli_args(
    p: &GradleCheckBuildParams,
    options: &CheckBuildOptions,
    snapshot: &CheckBuildSnapshotParams,
) -> Result<Vec<String>> {
    if p.tasks.is_empty() {
        bail!("rewind_gradle_check_build requires at least one task");
    }
    if p.seeds == 0 {
        bail!("seeds must be >= 1");
    }
    if let Some(0) = p.jobs {
        bail!("jobs must be >= 1");
    }
    if options.no_init_script && non_empty(options.init_script.as_deref()).is_some() {
        bail!("pass either `init_script` or `no_init_script`, not both");
    }

    let mut args = vec![
        "check-build".to_string(),
        "--json".to_string(),
        "--dir".to_string(),
        p.project_dir.clone(),
        "--seeds".to_string(),
        p.seeds.to_string(),
        "--base-seed".to_string(),
        p.base_seed.to_string(),
    ];
    push_repeated_arg(&mut args, "--output-file", &p.output_files);
    push_repeated_arg(&mut args, "--gradle-arg", &p.gradle_args);

    if p.stop_on_conflict.unwrap_or(false) {
        args.push("--stop-on-conflict".to_string());
    }
    if let Some(script) = non_empty(options.init_script.as_deref()) {
        args.push("--init-script".to_string());
        args.push(script.to_string());
    } else if options.no_init_script {
        args.push("--no-init-script".to_string());
    }
    if options.keep_stale_outputs {
        args.push("--keep-stale-outputs".to_string());
    }
    if p.pairwise {
        args.push("--pairwise".to_string());
    }
    if p.parallel_clones {
        args.push("--parallel-clones".to_string());
    }
    if let Some(jobs) = p.jobs {
        args.push("--jobs".to_string());
        args.push(jobs.to_string());
    }
    if p.targeted {
        args.push("--targeted".to_string());
    }
    if p.vm_offline {
        args.push("--vm-offline".to_string());
    }
    if snapshot.mode != SnapshotMode::None {
        args.push("--snapshot-mode".to_string());
        args.push(snapshot.mode.as_str().to_string());
    }
    push_option(&mut args, "--criu-vm", non_empty(snapshot.criu_vm.as_deref()));
    push_option(
        &mut args,
        "--snapshot-threshold-steps",
        snapshot.threshold_steps.as_ref(),
    );
    push_option(
        &mut args,
        "--jdk-vendor",
        non_empty(snapshot.jdk_vendor.as_deref()),
    );
    push_option(&mut args, "--jdk-version", snapshot.jdk_version.as_ref());
    args.push("--".to_string());
    args.extend(p.tasks.iter().cloned());
    Ok(args)
}

fn run_rewind_gradle_check_build(raw: Value) -> Result<Value> {
    let envelope: CheckBuildEnvelopeParams = serde_json::from_value(raw.clone())?;
    let options: CheckBuildOptions = serde_json::from_value(raw.clone())?;
    let p: GradleCheckBuildParams = serde_json::from_value(raw)?;
    let args = build_check_build_cli_args(&p, &options, &envelope.snapshot)?;
    check_in_process_cancelled("rewind_gradle_check_build")?;
    let bin = resolve_rewind_bin()?;
    run_cli_json(&bin, &args, envelope.working_dir.as_deref())
}

fn build_prove_build_cli_args(p: &ProveParams) -> Result<Vec<String>> {
    if p.seeds == 0 {
        bail!("seeds must be >= 1");
    }
    let project_dir = non_empty(p.working_dir.as_deref()).unwrap_or(".");
    let mut args = vec![
        "prove-build".to_string(),
        "--json".to_string(),
        "--dir".to_string(),
        project_dir.to_string(),
        "--seeds".to_string(),
        p.seeds.to_string(),
        "--max-probes".to_string(),
        p.max_probes.to_string(),
    ];
    for (flag, list_opt) in [
        ("--passing-order", &p.passing_order),
        ("--failing-order", &p.failing_order),
    ] {
        if let Some(items) = list_opt {
            let cleaned: Vec<&str> = items
                .iter()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .collect();
            if !cleaned.is_empty() {
                args.push(flag.to_string());
                args.push(cleaned.join(","));
            }
        }
    }
    push_option(&mut args, "--task-order-seed", p.task_order_seed.as_ref());
    push_repeated_arg(&mut args, "--output-file", &p.output_files);
    push_repeated_arg(&mut args, "--gradle-arg", &p.gradle_args);
    push_option(&mut args, "--out", non_empty(p.out.as_deref()));
    if p.targeted {
        args.push("--targeted".to_string());
    }
    push_option(
        &mut args,
        "--snapshot-mode",
        p.snapshot_mode.map(SnapshotMode::as_str),
    );
    push_option(&mut args, "--criu-vm", non_empty(p.criu_vm.as_deref()));
    push_option(
        &mut args,
        "--snapshot-threshold-steps",
        p.snapshot_threshold_steps.as_ref(),
    );
    if !p.tasks.is_empty() {
        args.push("--".to_string());
        args.extend(p.tasks.iter().cloned());
    }
    Ok(args)
}

/// Dispatch `rewind_prove` (build mode, verification, and runtime causal proofs) via the supervised `rewind` CLI.
fn run_rewind_prove(p: ProveParams) -> Result<Value> {
    if p.jobs == Some(0) {
        bail!("jobs must be >= 1");
    }
    if p.max_probes == 0 {
        bail!("max_probes must be >= 1");
    }

    check_in_process_cancelled("rewind_prove")?;

    if let Some(verify_path) = non_empty(p.verify.as_deref()) {
        let bin = resolve_rewind_bin()?;
        let mut args = vec!["prove".to_string()];
        if let Some(rid) = non_empty(p.run_id.as_deref()) {
            args.push(rid.to_string());
        }
        args.push("--verify".to_string());
        args.push(verify_path.to_string());
        args.push("--max-probes".to_string());
        args.push(p.max_probes.to_string());
        args.push("--json".to_string());
        append_prove_common_cli_args(&mut args, &p);
        return run_cli_json(&bin, &args, p.working_dir.as_deref());
    }

    if p.build || p.mode == ProveModeParam::Build {
        let args = build_prove_build_cli_args(&p)?;
        let bin = resolve_rewind_bin()?;
        return run_cli_json(&bin, &args, p.working_dir.as_deref());
    }

    let run_id = non_empty(p.run_id.as_deref()).ok_or_else(|| {
        anyhow::anyhow!("rewind_prove requires run_id when verify is omitted and mode != 'build'")
    })?;
    let bin = resolve_rewind_bin()?;
    let mut args = vec![
        "prove".to_string(),
        run_id.to_string(),
        "--mode".to_string(),
        p.mode.as_str().to_string(),
        "--max-probes".to_string(),
        p.max_probes.to_string(),
        "--json".to_string(),
    ];
    append_prove_common_cli_args(&mut args, &p);
    run_cli_json(&bin, &args, p.working_dir.as_deref())
}

// Retain compatibility with the original expectedSignature array schema.
fn deserialize_signature<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<String>, D::Error> {
    let values = deserialize_string_or_vec(d)?;
    Ok((!values.is_empty()).then(|| values.join("\n")))
}

/// Inspect control-plane why-no-repro diagnostics in-process from recorded run stores.
fn run_rewind_why_no_repro(p: WhyNoReproParams) -> Result<Value> {
    let store_path = non_empty(p.store.as_deref()).map(PathBuf::from);
    let working_dir_path = non_empty(p.working_dir.as_deref()).map(PathBuf::from);
    let run_id = non_empty(p.run_id.as_deref());
    let target = non_empty(p.target.as_deref());
    let capsule_path = non_empty(p.capsule.as_deref())
        .map(|raw| resolve_path_with_working_dir(raw, non_empty(p.working_dir.as_deref())));

    let report = inspect_why_no_repro(
        store_path.as_deref(),
        working_dir_path.as_deref(),
        run_id,
        target,
        capsule_path.as_deref(),
    )?;
    // The core inspector takes no signature. Match the same selection with
    // the core matcher, leaving the stored records and diagnostics intact.
    let mut signature = rewind_core::schema::ExpectedSignature::default();
    if let Some(expr) = p.expected_signature {
        for line in expr.lines() {
            signature.parse_expr(line);
        }
    }
    if let Some(file) = non_empty(p.signature_file.as_deref()) {
        signature.merge(rewind_core::schema::ExpectedSignature::from_file(
            &resolve_path_with_working_dir(file, p.working_dir.as_deref()),
        )?);
    }
    let mut result = serde_json::to_value(&report)?;
    if !signature.is_empty() {
        let matched = if let Some(id) = run_id {
            let (_, record, _, _) =
                core_resolve_store_for_run(id, store_path.as_deref(), working_dir_path.as_deref())?;
            signature.matches_run(&record)
        } else {
            list_runs_across_stores(
                store_path.as_deref(),
                working_dir_path.as_deref(),
                None,
                target,
                0,
            )?
            .runs
            .iter()
            .filter(|r| target.is_some() || r.target == report.target)
            .any(|r| signature.matches_run(r))
        };
        result["expectedSignature"] = json!(signature.describe());
        result["signatureMatched"] = json!(matched);
    }
    Ok(result)
}

/// Dispatch `rewind_repro` via `rewind repro ... --json`.
fn run_rewind_repro(p: ReproParams) -> Result<Value> {
    if p.seeds == 0 {
        bail!("seeds must be >= 1");
    }
    if let Some(0) = p.jobs {
        bail!("jobs must be >= 1");
    }
    let capsule = non_empty(p.capsule.as_deref());
    if capsule.is_none() && !p.last {
        bail!("rewind_repro requires either `capsule` or `last=true`");
    }

    let bin = resolve_rewind_bin()?;
    let mut args = vec!["repro".to_string()];
    if p.last {
        args.push("--last".to_string());
        if let Some(wd) =
            non_empty(p.project_dir.as_deref()).or_else(|| non_empty(p.working_dir.as_deref()))
        {
            args.push("--dir".to_string());
            args.push(wd.to_string());
        }
    } else if capsule.is_some() {
        push_option(&mut args, "--dir", p.project_dir.as_ref());
    }
    args.push("--seeds".to_string());
    args.push(p.seeds.to_string());
    if let Some(jobs) = p.jobs {
        args.push("--jobs".to_string());
        args.push(jobs.to_string());
    }
    if let Some(store) = non_empty(p.store.as_deref()) {
        args.push("--store".to_string());
        args.push(store.to_string());
    }
    push_option(&mut args, "--agent-jar", p.agent_jar);
    push_option(&mut args, "--cp", p.cp);
    if let Some(target) = non_empty(p.target.as_deref()) {
        args.push(format!("--target={target}"));
    }
    append_signature_cli_args(
        &mut args,
        &p.expected_signature,
        p.signature_file.as_deref(),
    );
    args.push("--json".to_string());
    if !p.last {
        if let Some(cap) = capsule {
            // After `--` the capsule path can never be parsed as a flag.
            args.push("--".to_string());
            args.push(cap.to_string());
        }
    }

    run_cli_json(&bin, &args, p.working_dir.as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rewind_core::schema::{
        FailureInfo, PerturbationConfig, StrategyKind, DEFAULT_LOCALE, DEFAULT_TIMEZONE,
        DEFAULT_VIRTUAL_CPUS,
    };
    use tempfile::tempdir;

    fn sample_record(run_id: &str, runtime: RuntimeKind, target: &str) -> RunRecord {
        RunRecord {
            format_version: 1,
            run_id: run_id.to_string(),
            runtime,
            runtime_version: "17".to_string(),
            target: target.to_string(),
            command: vec!["java".to_string(), "-cp".to_string(), "huge".to_string()],
            inputs_hash: "sha256:test".to_string(),
            strategy: StrategyKind::Pct,
            seed: 0,
            depth: 3,
            max_steps: 1000,
            timeout_virtual_ns: 30_000_000_000,
            parent_run_id: None,
            fork_from_step: None,
            status: RunStatus::Fail,
            exit_code: 1,
            steps: 10,
            virtual_time_ns: 0,
            event_count: 1,
            event_hash: "sha256:00".to_string(),
            failure: Some(FailureInfo {
                kind: "assertion".to_string(),
                message: "boom".to_string(),
                step: Some(8),
                thread: Some("T0".to_string()),
                location: None,
                deadlock: None,
                divergence: None,
            }),
            started_at_utc: "2026-12-07T00:00:00Z".to_string(),
            duration_ms: 12,
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            granularity: "full".to_string(),
            virtual_cpus: DEFAULT_VIRTUAL_CPUS,
            timezone: DEFAULT_TIMEZONE.to_string(),
            locale: DEFAULT_LOCALE.to_string(),
            replayable: Some(true),
            unmanaged_threads_observed: None,
            unmanaged_thread_names: None,
            target_reached: None,
            target_name: None,
            target_entry: None,
            assertion_entry: None,
            causal_boundary_reached: None,
            valid_completion: None,
            first_blocker: None,
            fault_telemetry: None,
            perturbation_induced: None,
            perturbation_kind: None,
            signature_matched: None,
            matched_signature: None,
            perturbations: PerturbationConfig::default(),
        }
    }

    #[test]
    fn infer_check_runtime_handles_auto_and_explicit() {
        assert_eq!(
            infer_check_runtime(RuntimeParam::Auto, "tests/test_counter.py::test_buggy", None)
                .unwrap(),
            RuntimeKind::Python
        );
        assert_eq!(
            infer_check_runtime(RuntimeParam::Auto, "script.py", None).unwrap(),
            RuntimeKind::Python
        );
        assert_eq!(
            infer_check_runtime(
                RuntimeParam::Auto,
                "dev.rewind.examples.CounterTest#counterBuggy",
                None
            )
            .unwrap(),
            RuntimeKind::Jvm
        );
        assert_eq!(
            infer_check_runtime(RuntimeParam::Python, "CustomTarget", None).unwrap(),
            RuntimeKind::Python
        );
        assert_eq!(
            infer_check_runtime(RuntimeParam::Jvm, "CustomTarget", None).unwrap(),
            RuntimeKind::Jvm
        );
    }

    #[test]
    fn multi_store_resolution_discovers_gradle_and_cli_runs() {
        let dir = tempdir().unwrap();
        let gradle_store_dir = dir.path().join(".rewind/runs");
        let gradle_store = RunStore::new(gradle_store_dir.clone());
        let (_id, run_dir) = gradle_store.allocate_run_dir("abcd1234").unwrap();
        let rec = sample_record(
            "abcd1234",
            RuntimeKind::Jvm,
            "dev.rewind.examples.CounterTest#counterBuggy",
        );
        gradle_store.write_run_record(&run_dir, &rec).unwrap();
        std::fs::write(
            run_dir.join("events.jsonl"),
            r#"{"step":8,"t":0,"tid":"T0","kind":"STEP","op":"line","loc":"CounterTest.java:18","res":"","detail":""}"#,
        )
        .unwrap();

        let wd = dir.path().to_string_lossy().into_owned();
        let ls_val = call_tool(
            "rewind_ls",
            json!({
                "working_dir": wd,
            }),
        )
        .unwrap_or_else(|_| unreachable!());
        assert_eq!(ls_val["count"], 1);
        assert_eq!(ls_val["runs"][0]["runId"], "abcd1234");
        assert!(ls_val["runs"][0].get("command").is_none());

        // `rewind_where` finds the run in `.rewind/runs` and defaults `step` to `failure.step` (8).
        let where_val = call_tool(
            "rewind_where",
            json!({
                "working_dir": wd,
                "run_id": "abcd",
            }),
        )
        .unwrap_or_else(|_| unreachable!());
        assert_eq!(where_val["run_id"], "abcd1234");
        assert_eq!(where_val["step"], 8);

        // `resolve_store_for_run` infers runtime from RunRecord when `runtime: "auto"`.
        let (_rs, loaded_rec, _dir, found_store) =
            resolve_store_for_run("abcd", None, Some(&wd)).unwrap();
        assert_eq!(found_store, gradle_store_dir);
        assert_eq!(
            resolve_runtime_for_existing(RuntimeParam::Auto, &loaded_rec),
            RuntimeKind::Jvm
        );
    }

    #[test]
    fn check_tool_schema_and_params_support_external_io_and_fault_inject() {
        let defs = tool_definitions();
        let tools = defs.as_array().unwrap();
        let check_tool = tools
            .iter()
            .find(|t| t["name"] == "rewind_check")
            .expect("rewind_check tool");
        let props = &check_tool["inputSchema"]["properties"];
        assert_eq!(props["detect_external_io"]["type"], "boolean");
        assert_eq!(props["fail_on_external_io"]["type"], "boolean");
        assert_eq!(props["fault_inject"]["type"], "array");

        let params: CheckParams = parse_params(json!({
            "target": "tests/test_net.py::test_req",
            "detect_external_io": true,
            "fail_on_external_io": true,
            "fault_inject": ["net-error", "proc-latency"]
        }))
        .unwrap_or_else(|_| unreachable!());
        assert_eq!(params.detect_external_io, Some(true));
        assert_eq!(params.fail_on_external_io, Some(true));
        assert_eq!(
            params.fault_inject,
            Some(vec!["net-error".to_string(), "proc-latency".to_string()])
        );

        let args = build_check_args(RuntimeKind::Python, params).unwrap();
        assert_eq!(
            args,
            vec![
                "check",
                "--json",
                "--seeds",
                "50",
                "--detect-external-io",
                "--fail-on-external-io",
                "--fault-inject",
                "net-error,proc-latency",
                "--",
                "tests/test_net.py::test_req",
            ]
        );
    }

    #[test]
    fn check_tool_schema_and_params_support_all_perturbation_flags() {
        let defs = tool_definitions();
        let tools = defs.as_array().unwrap();
        let check_tool = tools
            .iter()
            .find(|t| t["name"] == "rewind_check")
            .expect("rewind_check tool");
        let props = &check_tool["inputSchema"]["properties"];

        for bool_prop in [
            "clock_chaos",
            "listdir_shuffle",
            "hermetic_fs",
            "fail_on_unhermetic_fs",
            "scrub_env",
            "gc_chaos",
            "check_state_leak",
            "detect_subprocess",
            "detect_lock_cycles",
            "detect_races",
            "check_resource_leaks",
            "cancel_chaos",
            "seed_entropy",
            "spurious_wakeups",
            "stale_reads",
            "timeout_chaos",
            "interrupt_chaos",
        ] {
            assert_eq!(props[bool_prop]["type"], "boolean", "prop {bool_prop}");
            assert_eq!(props[bool_prop]["default"], false, "default {bool_prop}");
        }
        assert_eq!(props["clock_epoch"]["type"], "string");
        assert_eq!(
            props["clock_epoch"]["enum"],
            json!(["midnight", "leap_day", "y2038", "dst"])
        );
        assert_eq!(props["test_order_seed"]["type"], "integer");

        let params: CheckParams = parse_params(json!({
            "target": "tests/test_p.py::test_fn",
            "clock_chaos": true,
            "clock_epoch": "leap_day",
            "listdir_shuffle": true,
            "hermetic_fs": true,
            "fail_on_unhermetic_fs": true,
            "scrub_env": true,
            "gc_chaos": true,
            "test_order_seed": 42,
            "check_state_leak": true,
            "detect_subprocess": true,
            "detect_lock_cycles": true,
            "detect_races": true,
            "check_resource_leaks": true,
            "cancel_chaos": true,
            "seed_entropy": true,
            "spurious_wakeups": true,
            "stale_reads": true,
            "timeout_chaos": true,
            "interrupt_chaos": true
        }))
        .unwrap_or_else(|_| unreachable!());

        let args = build_check_args(RuntimeKind::Python, params).unwrap();
        assert_eq!(
            args,
            vec![
                "check",
                "--json",
                "--seeds",
                "50",
                "--clock-chaos",
                "--clock-epoch",
                "leap_day",
                "--listdir-shuffle",
                "--hermetic-fs",
                "--fail-on-unhermetic-fs",
                "--scrub-env",
                "--gc-chaos",
                "--test-order-seed",
                "42",
                "--check-state-leak",
                "--detect-subprocess",
                "--detect-lock-cycles",
                "--detect-races",
                "--check-resource-leaks",
                "--cancel-chaos",
                "--seed-entropy",
                "--spurious-wakeups",
                "--stale-reads",
                "--timeout-chaos",
                "--interrupt-chaos",
                "--",
                "tests/test_p.py::test_fn",
            ]
        );
    }

    #[test]
    fn check_and_fork_schemas_and_validators_support_wakeup_and_pct_sync() {
        // No worker implements POS or TruSt: they are not advertised or accepted.
        for strat in ["pos", "trust"] {
            assert!(validate_check_strategy(strat).is_err(), "strategy {strat}");
            assert!(validate_strategy(strat).is_err(), "strategy {strat}");
        }
        let defs = tool_definitions();
        let tools = defs.as_array().unwrap();
        let expected_check_strategies = json!([
            "pct",
            "pct-sync",
            "surgical",
            "wakeup",
            "conflict",
            "starve",
            "exhaustive",
            "guided",
            "random",
            "all"
        ]);
        let expected_fork_strategies = json!([
            "pct",
            "pct-sync",
            "surgical",
            "wakeup",
            "conflict",
            "starve",
            "random"
        ]);

        let check_tool = tools
            .iter()
            .find(|t| t["name"] == "rewind_check")
            .expect("missing tool rewind_check");
        assert_eq!(
            check_tool["inputSchema"]["properties"]["strategy"]["enum"],
            expected_check_strategies,
            "unexpected enum on rewind_check"
        );
        assert_eq!(
            check_tool["inputSchema"]["properties"]["all_deterministic"]["type"],
            "boolean"
        );
        assert_eq!(
            check_tool["inputSchema"]["properties"]["all_deterministic"]["default"],
            false
        );

        let fork_tool = tools
            .iter()
            .find(|t| t["name"] == "rewind_fork")
            .expect("missing tool rewind_fork");
        assert_eq!(
            fork_tool["inputSchema"]["properties"]["strategy"]["enum"],
            expected_fork_strategies,
            "unexpected enum on rewind_fork"
        );

        for strat in [
            "pct",
            "pct-sync",
            "surgical",
            "wakeup",
            "conflict",
            "starve",
            "exhaustive",
            "guided",
            "random",
            "all",
        ] {
            assert!(validate_check_strategy(strat).is_ok(), "strategy {strat}");
            let params: CheckParams = parse_params(json!({
                "target": "tests/test_p.py::test_fn",
                "strategy": strat
            }))
            .unwrap_or_else(|_| unreachable!());
            let args = build_check_args(RuntimeKind::Python, params).unwrap();
            assert!(args.windows(2).any(|w| w == ["--strategy", strat]));
        }
        assert!(validate_strategy("all").is_err());
        assert!(validate_strategy("exhaustive").is_err());
        assert!(validate_strategy("guided").is_err());
        assert!(validate_check_strategy("bogus").is_err());
        assert!(validate_strategy("bogus").is_err());

        let det_params: CheckParams = parse_params(json!({
            "target": "tests/test_p.py::test_fn",
            "strategy": "all",
            "all_deterministic": true
        }))
        .unwrap_or_else(|_| unreachable!());
        let det_args = build_check_args(RuntimeKind::Python, det_params).unwrap();
        assert!(det_args.windows(2).any(|w| w == ["--strategy", "all"]));
        assert!(det_args.iter().any(|a| a == "--all-deterministic"));
    }

    #[test]
    fn check_tool_schema_and_params_support_exhaustive_and_opt_in_detector_flags() {
        let defs = tool_definitions();
        let tools = defs.as_array().unwrap();
        let check_tool = tools
            .iter()
            .find(|t| t["name"] == "rewind_check")
            .expect("rewind_check tool");
        let props = &check_tool["inputSchema"]["properties"];

        assert_eq!(props["max_preemptions"]["type"], "integer");
        assert_eq!(props["max_preemptions"]["minimum"], 0);
        assert_eq!(props["step_cost_ns"]["type"], "integer");
        assert_eq!(props["sleep_jitter_pct"]["type"], "integer");
        assert_eq!(props["wall_timeout"]["type"], "string");
        for bool_prop in [
            "no_cache",
            "collection_shuffle",
            "check_static_mutation",
            "detect_port_leaks",
            "detect_check_then_act",
            "detect_fragile_asserts",
            "shuffle_classpath",
            "fail_on_unmanaged",
        ] {
            assert_eq!(props[bool_prop]["type"], "boolean", "prop {bool_prop}");
            assert_eq!(props[bool_prop]["default"], false, "default {bool_prop}");
        }

        let strategy_desc = props["strategy"]["description"].as_str().unwrap();
        assert!(strategy_desc.contains("exhaustive"));
        assert!(strategy_desc.contains("guided"));

        let all_det_desc = props["all_deterministic"]["description"].as_str().unwrap();
        for flag in [
            "--collection-shuffle",
            "--check-static-mutation",
            "--detect-port-leaks",
            "--detect-check-then-act",
        ] {
            assert!(all_det_desc.contains(flag), "missing {flag} in all_deterministic");
        }

        let params: CheckParams = parse_params(json!({
            "target": "dev.rewind.examples.CounterTest#counterBuggy",
            "strategy": "exhaustive",
            "max_preemptions": 4,
            "no_cache": true,
            "collection_shuffle": true,
            "check_static_mutation": true,
            "detect_port_leaks": true,
            "detect_check_then_act": true,
            "detect_fragile_asserts": true,
            "shuffle_classpath": true,
            "step_cost_ns": 1500,
            "sleep_jitter_pct": 20,
            "fail_on_unmanaged": true,
            "wall_timeout": "15s"
        }))
        .unwrap_or_else(|_| unreachable!());

        let args = build_check_args(RuntimeKind::Jvm, params).unwrap();
        assert_eq!(
            args,
            vec![
                "check",
                "--json",
                "--seeds",
                "50",
                "--strategy",
                "exhaustive",
                "--max-preemptions",
                "4",
                "--no-cache",
                "--collection-shuffle",
                "--check-static-mutation",
                "--detect-port-leaks",
                "--detect-check-then-act",
                "--detect-fragile-asserts",
                "--shuffle-classpath",
                "--step-cost-ns",
                "1500",
                "--sleep-jitter-pct",
                "20",
                "--fail-on-unmanaged",
                "--wall-timeout",
                "15s",
                "--",
                "dev.rewind.examples.CounterTest#counterBuggy",
            ]
        );
    }

    #[test]
    fn prove_tool_schema_and_parameter_validation() {
        let defs = tool_definitions();
        let tools = defs.as_array().unwrap();
        assert_eq!(tools.len(), 24);
        let prove_tool = tools
            .iter()
            .find(|t| t["name"] == "rewind_prove")
            .expect("rewind_prove tool");
        let schema = &prove_tool["inputSchema"];
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["additionalProperties"], false);

        let props = &schema["properties"];
        for key in [
            "run_id",
            "mode",
            "verify",
            "out",
            "max_probes",
            "runtime",
            "working_dir",
            "store",
            "cp",
            "junit",
            "python",
            "tasks",
            "passing_order",
            "failing_order",
            "task_order_seed",
            "output_files",
            "seeds",
            "gradle_args",
        ] {
            assert!(props[key].is_object(), "missing property {key}");
        }
        assert_eq!(
            props["mode"]["enum"],
            json!(["auto", "schedule", "perturbation", "env", "build"])
        );
        assert_eq!(props["mode"]["default"], "auto");
        assert_eq!(props["runtime"]["enum"], json!(["auto", "python", "jvm"]));
        assert_eq!(props["runtime"]["default"], "auto");
        assert_eq!(props["max_probes"]["default"], 64);
        assert_eq!(props["seeds"]["default"], 10);
        assert_eq!(props["junit"]["default"], false);

        // Missing or blank run_id when verify is omitted and mode != build.
        match call_tool("rewind_prove", json!({"mode": "schedule"})) {
            Err(ToolDispatchError::InvalidParams(msg)) => {
                assert!(msg.contains("run_id"), "unexpected msg: {msg}");
            }
            other => panic!("expected InvalidParams for missing run_id, got {other:?}"),
        }
        match call_tool("rewind_prove", json!({"run_id": "   "})) {
            Err(ToolDispatchError::InvalidParams(msg)) => {
                assert!(msg.contains("run_id"), "unexpected msg: {msg}");
            }
            other => panic!("expected InvalidParams for blank run_id, got {other:?}"),
        }

        // Invalid mode rejected at deserialization.
        match call_tool("rewind_prove", json!({"run_id": "abcd1234", "mode": "bogus"})) {
            Err(ToolDispatchError::InvalidParams(msg)) => {
                assert!(msg.contains("bogus") || msg.contains("unknown variant"), "{msg}");
            }
            other => panic!("expected InvalidParams for bogus mode, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn prove_build_mode_and_build_verify_dispatch_via_mock_rewind_bin() {
        use std::os::unix::fs::PermissionsExt;

        let _lock = REWIND_BIN_ENV_LOCK.lock().unwrap();
        let _guard = RewindBinEnvGuard(std::env::var("REWIND_BIN").ok());

        let tmp = tempdir().unwrap();
        let args_log = tmp.path().join("args.log");
        let mock_rewind = tmp.path().join("rewind");
        std::fs::write(
            &mock_rewind,
            format!(
                r#"#!/bin/sh
printf '%s\n' "$@" > "{log}"
if printf '%s\n' "$@" | grep -qx -- "--verify"; then
  echo '{{"schemaVersion":"rewind-proof/v1","verdict":"FIXED","causeKind":"fixed","commonPrefixSteps":1,"minimalDiffSize":1,"minimalEventsDiff":[],"necessityProven":true,"sufficiencyProven":true,"verification":{{"passReplayedIdentical":false,"failReplayedIdentical":false,"prefixIdentical":false}},"explanation":"fixed","probesExecuted":2}}'
else
  echo '{{"schemaVersion":"rewind-proof/v1","verdict":"PROVEN_BUILD_CAUSAL","causeKind":"build_task_order","commonPrefixSteps":0,"minimalDiffSize":1,"minimalEventsDiff":[],"necessityProven":true,"sufficiencyProven":true,"verification":{{"passReplayedIdentical":false,"failReplayedIdentical":false,"prefixIdentical":false}},"buildEvidence":{{"swappedPair":[":produce",":consume"]}},"explanation":"proven","probesExecuted":3}}'
fi
"#,
                log = args_log.display()
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&mock_rewind).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&mock_rewind, perms).unwrap();

        std::env::set_var("REWIND_BIN", &mock_rewind);
        let wd = tmp.path().to_string_lossy().into_owned();
        let proof_json = call_tool(
            "rewind_prove",
            json!({
                "mode": "build",
                "working_dir": wd,
                "tasks": [":produce", ":consume"],
                "passing_order": [":produce", ":consume"],
                "failing_order": [":consume", ":produce"],
                "output_files": ["build/out.txt"],
                "gradle_args": ["--info"],
                "targeted": true,
                "seeds": 5,
                "max_probes": 16,
                "out": "build-proof.json"
            }),
        )
        .unwrap_or_else(|e| panic!("rewind_prove build failed: {e:?}"));
        assert_eq!(proof_json["verdict"], "PROVEN_BUILD_CAUSAL");

        let logged: Vec<String> = std::fs::read_to_string(&args_log)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(
            logged,
            vec![
                "prove-build",
                "--json",
                "--dir",
                wd.as_str(),
                "--seeds",
                "5",
                "--max-probes",
                "16",
                "--passing-order",
                ":produce,:consume",
                "--failing-order",
                ":consume,:produce",
                "--output-file",
                "build/out.txt",
                "--gradle-arg=--info",
                "--out",
                "build-proof.json",
                "--targeted",
                "--",
                ":produce",
                ":consume",
            ]
        );

        let build_proof_path = tmp.path().join("build-proof.json");
        std::fs::write(
            &build_proof_path,
            r#"{"verdict":"PROVEN_BUILD_CAUSAL","buildEvidence":{"projectDir":".","tasks":[":produce",":consume"]}}"#,
        )
        .unwrap();
        let verified = call_tool(
            "rewind_prove",
            json!({
                "mode": "build",
                "working_dir": wd,
                "verify": "build-proof.json",
                "out": "verified-proof.json"
            }),
        )
        .unwrap_or_else(|e| panic!("build verify failed: {e:?}"));
        assert_eq!(verified["verdict"], "FIXED");
        let verify_logged: Vec<String> = std::fs::read_to_string(&args_log)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(
            verify_logged,
            vec![
                "prove",
                "--verify",
                "build-proof.json",
                "--max-probes",
                "64",
                "--json",
                "--out",
                "verified-proof.json",
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn gradle_check_build_dispatches_via_supervised_mock_rewind_bin() {
        use std::os::unix::fs::PermissionsExt;

        let _lock = REWIND_BIN_ENV_LOCK.lock().unwrap();
        let _guard = RewindBinEnvGuard(std::env::var("REWIND_BIN").ok());

        let tmp = tempdir().unwrap();
        let args_log = tmp.path().join("check_build_args.log");
        let mock_rewind = tmp.path().join("rewind");
        std::fs::write(
            &mock_rewind,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{}\"\necho '{{\"status\":\"clean\",\"passed\":10,\"failed\":0}}'\n",
                args_log.display()
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&mock_rewind).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&mock_rewind, perms).unwrap();

        std::env::set_var("REWIND_BIN", &mock_rewind);
        let wd = tmp.path().to_string_lossy().into_owned();
        let res = call_tool(
            "rewind_gradle_check_build",
            json!({
                "working_dir": wd,
                "project_dir": ".",
                "tasks": [":check"],
                "seeds": 12,
                "base_seed": 3,
                "output_files": ["build/out.jar"],
                "gradle_args": ["-Pfoo=bar", "plainArg"],
                "stop_on_conflict": true,
                "no_init_script": true,
                "keep_stale_outputs": true,
                "pairwise": true,
                "parallel_clones": true,
                "jobs": 2,
                "targeted": true,
                "vm_offline": true,
                "snapshot": {
                    "mode": "turbo",
                    "criu_vm": "vm1",
                    "threshold_steps": 100,
                    "jdk_vendor": "temurin",
                    "jdk_version": 21
                }
            }),
        )
        .unwrap_or_else(|e| panic!("rewind_gradle_check_build failed: {e:?}"));
        assert_eq!(res["status"], "clean");

        let logged: Vec<String> = std::fs::read_to_string(&args_log)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(
            logged,
            vec![
                "check-build",
                "--json",
                "--dir",
                &format!("{wd}/."),
                "--seeds",
                "12",
                "--base-seed",
                "3",
                "--output-file",
                "build/out.jar",
                "--gradle-arg=-Pfoo=bar",
                "--gradle-arg",
                "plainArg",
                "--stop-on-conflict",
                "--no-init-script",
                "--keep-stale-outputs",
                "--pairwise",
                "--parallel-clones",
                "--jobs",
                "2",
                "--targeted",
                "--vm-offline",
                "--snapshot-mode",
                "turbo",
                "--criu-vm",
                "vm1",
                "--snapshot-threshold-steps",
                "100",
                "--jdk-vendor",
                "temurin",
                "--jdk-version",
                "21",
                "--",
                ":check",
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn prove_runtime_and_verify_dispatch_via_mock_rewind_bin() {
        use std::os::unix::fs::PermissionsExt;

        let _lock = REWIND_BIN_ENV_LOCK.lock().unwrap();
        let _guard = RewindBinEnvGuard(std::env::var("REWIND_BIN").ok());

        let tmp = tempdir().unwrap();
        let args_log = tmp.path().join("args.log");
        let mock_rewind = tmp.path().join("rewind");
        std::fs::write(
            &mock_rewind,
            format!(
                r#"#!/bin/sh
printf '%s\n' "$@" > "{log}"
if printf '%s\n' "$@" | grep -qx -- "--verify"; then
  echo '{{"schemaVersion":"rewind-proof/v1","verdict":"FIXED","causeKind":"fixed","commonPrefixSteps":3,"minimalDiffSize":1,"minimalEventsDiff":[],"necessityProven":true,"sufficiencyProven":true,"verification":{{"passReplayedIdentical":false,"failReplayedIdentical":false,"prefixIdentical":false}},"explanation":"fixed","probesExecuted":2}}'
else
  echo '{{"schemaVersion":"rewind-proof/v1","verdict":"PROVEN_CAUSAL","causeKind":"schedule","commonPrefixSteps":3,"minimalDiffSize":1,"minimalEventsDiff":[],"necessityProven":true,"sufficiencyProven":true,"verification":{{"passReplayedIdentical":true,"failReplayedIdentical":true,"prefixIdentical":true}},"explanation":"proven","probesExecuted":4}}'
fi
"#,
                log = args_log.display()
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&mock_rewind).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&mock_rewind, perms).unwrap();

        std::env::set_var("REWIND_BIN", &mock_rewind);
        assert_eq!(resolve_rewind_bin().unwrap(), mock_rewind);

        let wd = tmp.path().to_string_lossy().into_owned();
        let custom_store = tmp.path().join("custom-store");
        let custom_store_str = custom_store.to_string_lossy().into_owned();
        let prove_out = call_tool(
            "rewind_prove",
            json!({
                "run_id": "deadbeef",
                "mode": "schedule",
                "max_probes": 12,
                "runtime": "jvm",
                "working_dir": wd,
                "store": custom_store_str,
                "out": "proof.json",
                "cp": "build/classes",
                "junit": true
            }),
        )
        .unwrap_or_else(|e| panic!("mock rewind prove failed: {e:?}"));
        assert_eq!(prove_out["verdict"], "PROVEN_CAUSAL");

        let logged: Vec<String> = std::fs::read_to_string(&args_log)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(
            logged,
            vec![
                "prove",
                "deadbeef",
                "--mode",
                "schedule",
                "--max-probes",
                "12",
                "--json",
                "--runtime",
                "jvm",
                "--store",
                custom_store_str.as_str(),
                "--out",
                "proof.json",
                "--cp",
                "build/classes",
                "--junit",
            ]
        );

        let verify_path = tmp.path().join("runtime-proof.json");
        std::fs::write(&verify_path, r#"{"verdict":"PROVEN_CAUSAL"}"#).unwrap();
        let verify_out = call_tool(
            "rewind_prove",
            json!({
                "verify": verify_path.to_string_lossy(),
                "runtime": "python",
                "python": "/usr/bin/python3",
                "working_dir": wd
            }),
        )
        .unwrap_or_else(|e| panic!("mock rewind verify failed: {e:?}"));
        assert_eq!(verify_out["verdict"], "FIXED");

        let verify_logged: Vec<String> = std::fs::read_to_string(&args_log)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(
            verify_logged,
            vec![
                "prove",
                "--verify",
                verify_path.to_string_lossy().as_ref(),
                "--max-probes",
                "64",
                "--json",
                "--runtime",
                "python",
                "--python",
                "/usr/bin/python3",
            ]
        );
    }

    #[test]
    fn compact_check_json_compacts_harness_error_runs_and_surfaces_confidence_warning() {
        let mut raw = json!({
            "totalSchedules": 6,
            "failed": 0,
            "harnessErrors": 6,
            "retainedPassing": [{"runId": "p1"}],
            "analysis": {
                "failingRunId": "f1",
                "decidingStep": 0,
                "confidenceWarning": "decidingStep == 0 with multi-thread events"
            },
            "harnessErrorRuns": (0..7).map(|i| json!({
                "runId": format!("he{i}"),
                "seed": i,
                "status": "harness_error",
                "steps": 0,
                "failure": {"kind": "agent_error", "message": "boom"},
                "command": ["java", "-cp", "huge"]
            })).collect::<Vec<_>>()
        });

        compact_check_json(&mut raw);
        assert!(raw.get("retainedPassing").is_none());
        assert_eq!(
            raw["confidenceWarning"],
            "decidingStep == 0 with multi-thread events"
        );
        let he_runs = raw["harnessErrorRuns"].as_array().unwrap();
        assert_eq!(he_runs.len(), 5);
        assert_eq!(he_runs[0]["runId"], "he0");
        assert!(he_runs[0].get("command").is_none());
        // M05: what was dropped stays countable and addressable.
        assert_eq!(raw["retainedPassingRunIds"], json!(["p1"]));
        assert_eq!(
            raw["harnessErrorRunsCount"],
            json!({"total": 7, "returned": 5, "truncated": true})
        );
    }

    #[test]
    fn why_no_repro_tool_schema_and_check_ls_metadata_are_present() {
        let defs = tool_definitions();
        let tools = defs.as_array().unwrap();
        assert_eq!(tools.len(), 24);

        let wnr_tool = tools
            .iter()
            .find(|t| t["name"] == "rewind_why_no_repro")
            .expect("rewind_why_no_repro tool");
        let schema = &wnr_tool["inputSchema"];
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["additionalProperties"], false);
        let props = &schema["properties"];
        for key in ["run_id", "capsule", "target", "working_dir", "store"] {
            assert_eq!(props[key]["type"], "string", "expected string property {key}");
        }

        let check_tool = tools
            .iter()
            .find(|t| t["name"] == "rewind_check")
            .expect("rewind_check tool");
        let check_desc = check_tool["description"].as_str().unwrap();
        for term in ["outcomeBreakdown", "validRuns", "whyNoRepro"] {
            assert!(
                check_desc.contains(term),
                "expected '{term}' in rewind_check description: {check_desc}"
            );
        }

        let ls_tool = tools
            .iter()
            .find(|t| t["name"] == "rewind_ls")
            .expect("rewind_ls tool");
        let ls_statuses = ls_tool["inputSchema"]["properties"]["status"]["enum"]
            .as_array()
            .unwrap();
        assert!(
            ls_statuses.iter().any(|v| v == "harness_error"),
            "expected harness_error in rewind_ls status enum: {ls_statuses:?}"
        );
    }

    #[test]
    fn call_tool_why_no_repro_inspects_run_batch_and_capsule_mismatch() {
        let dir = tempdir().unwrap();
        let store_dir = dir.path().join(".rewind-rt/runs");
        let store = RunStore::new(store_dir.clone());

        let mut pass_rec = sample_record(
            "pass0001",
            RuntimeKind::Jvm,
            "dev.rewind.examples.CounterTest#counterOk",
        );
        pass_rec.status = RunStatus::Pass;
        pass_rec.exit_code = 0;
        pass_rec.failure = None;
        pass_rec.target_reached = Some(true);
        pass_rec.target_name = Some("counterOk".to_string());
        let (_id, run_dir) = store.allocate_run_dir("pass0001").unwrap();
        store.write_run_record(&run_dir, &pass_rec).unwrap();
        std::fs::write(
            run_dir.join("events.jsonl"),
            concat!(
                r#"{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"seed=0"}"#,
                "\n",
                r#"{"step":1,"t":1000,"tid":"T0","kind":"CLOCK_JUMP","op":"sleep","loc":"CounterTest.java:10","res":"","detail":"+1000ns"}"#,
                "\n",
            ),
        )
        .unwrap();

        let wd = dir.path().to_string_lossy().into_owned();
        let store_str = store_dir.to_string_lossy().into_owned();

        // 1) With explicit run_id
        let by_id = call_tool(
            "rewind_why_no_repro",
            json!({
                "run_id": "pass",
                "expected_signature": "message:race",
                "store": store_str,
            }),
        )
        .unwrap_or_else(|e| panic!("rewind_why_no_repro by run_id failed: {e:?}"));
        assert_eq!(by_id["runId"], "pass0001");
        assert_eq!(by_id["signatureMatched"], false);
        assert_eq!(by_id["targetExecuted"]["status"], "yes");
        assert_eq!(by_id["diagnostics"].as_array().unwrap().len(), 7);
        assert!(by_id["nextCommands"].as_array().is_some());

        // 2) Without run_id (batch inspection using working_dir + target)
        let by_batch = call_tool(
            "rewind_why_no_repro",
            json!({
                "working_dir": wd,
                "target": "counterOk",
            }),
        )
        .unwrap_or_else(|e| panic!("rewind_why_no_repro batch failed: {e:?}"));
        assert_eq!(by_batch["target"], "counterOk");
        assert_eq!(by_batch["scheduleDiversity"]["validRuns"], 1);
        assert_eq!(by_batch["diagnostics"].as_array().unwrap().len(), 7);

        // 3) With relative capsule JSON resolved via working_dir -> detects mismatch
        std::fs::write(
            dir.path().join("capsule.json"),
            r#"{"jdkVersion":"21.0.5","classpathHash":"sha256:different","os":"linux","cpuCount":16}"#,
        )
        .unwrap();
        let with_capsule = call_tool(
            "rewind_why_no_repro",
            json!({
                "run_id": "pass0001",
                "capsule": "capsule.json",
                "working_dir": wd,
            }),
        )
        .unwrap_or_else(|e| panic!("rewind_why_no_repro with capsule failed: {e:?}"));
        assert_eq!(with_capsule["environment"]["capsuleProvided"], true);
        assert_eq!(with_capsule["environment"]["matched"], false);
        assert_eq!(
            with_capsule["environment"]["mismatches"]
                .as_array()
                .unwrap()
                .len(),
            if std::env::consts::OS == "linux" { 3 } else { 4 }
        );
    }

    #[test]
    fn compact_check_json_preserves_outcome_breakdown_valid_runs_and_why_no_repro() {
        let mut raw = json!({
            "totalSchedules": 12,
            "passed": 8,
            "failed": 2,
            "validRuns": 10,
            "confidenceBound95": 0.2588,
            "outcomeBreakdown": {
                "targetPass": 8,
                "targetFailure": 2,
                "targetNotReached": 1,
                "instrumentationAbort": 0,
                "environmentFailure": 0,
                "harnessError": 1
            },
            "whyNoRepro": {
                "target": "ExampleTest#testFlaky",
                "summary": "10 valid runs",
                "diagnostics": []
            },
            "retainedPassing": [{"runId": "p1"}],
            "firstFailure": {
                "runId": "f1",
                "command": ["java", "-cp", "huge"]
            },
            "failedRuns": [{
                "runId": "f1",
                "seed": 1,
                "status": "fail",
                "steps": 5,
                "failure": {"kind": "assertion", "message": "boom"},
                "targetReached": true,
                "targetName": "testFlaky",
                "command": ["java"]
            }],
            "harnessErrorRuns": [{
                "runId": "he0",
                "seed": 2,
                "status": "harness_error",
                "steps": 0,
                "failure": {"kind": "agent_error", "message": "boom"},
                "targetReached": false,
                "targetName": "testFlaky",
                "command": ["java"]
            }]
        });

        compact_check_json(&mut raw);
        assert!(raw.get("retainedPassing").is_none());
        assert!(raw["firstFailure"].get("command").is_none());
        assert_eq!(raw["validRuns"], 10);
        assert_eq!(raw["confidenceBound95"], 0.2588);
        assert_eq!(raw["outcomeBreakdown"]["targetPass"], 8);
        assert_eq!(raw["outcomeBreakdown"]["harnessError"], 1);
        assert_eq!(raw["whyNoRepro"]["target"], "ExampleTest#testFlaky");

        let failed_runs = raw["failedRuns"].as_array().unwrap();
        assert_eq!(failed_runs[0]["targetReached"], true);
        assert_eq!(failed_runs[0]["targetName"], "testFlaky");
        assert!(failed_runs[0].get("command").is_none());

        let he_runs = raw["harnessErrorRuns"].as_array().unwrap();
        assert_eq!(he_runs[0]["targetReached"], false);
        assert_eq!(he_runs[0]["targetName"], "testFlaky");
        assert!(he_runs[0].get("command").is_none());
    }

    #[test]
    fn compact_check_json_preserves_signature_perturbation_blocker_and_fault_telemetry() {
        let mut raw = json!({
            "totalSchedules": 2,
            "passed": 0,
            "failed": 2,
            "signatureMatched": true,
            "matchedSignature": "assert:boom",
            "perturbationInduced": false,
            "perturbationKind": "none",
            "firstBlocker": {
                "phase": "before_each",
                "className": "com.example.BrokenTest",
                "exceptionType": "java.net.BindException",
                "message": "Address already in use"
            },
            "faultTelemetry": {
                "configured": true,
                "ruleCount": 1,
                "targetCallReached": true,
                "targetCallCount": 2,
                "faultMatched": true,
                "faultMatchCount": 1,
                "faultInjected": true,
                "faultInjectCount": 1,
                "matchedRules": ["http-503"],
                "observedCalls": ["GET http://orders.internal/v1"]
            },
            "retainedPassing": [],
            "firstFailure": {
                "runId": "f1",
                "signatureMatched": true,
                "matchedSignature": "assert:boom",
                "perturbationInduced": false,
                "perturbationKind": "none",
                "firstBlocker": {
                    "phase": "before_each",
                    "message": "Address already in use"
                },
                "faultTelemetry": {
                    "configured": true,
                    "ruleCount": 1,
                    "targetCallReached": true,
                    "targetCallCount": 1,
                    "faultMatched": true,
                    "faultMatchCount": 1,
                    "faultInjected": true,
                    "faultInjectCount": 1
                },
                "command": ["java", "-cp", "huge"]
            },
            "failedRuns": [{
                "runId": "f1",
                "seed": 1,
                "status": "fail",
                "steps": 5,
                "failure": {"kind": "assertion", "message": "boom"},
                "targetReached": true,
                "targetName": "testFlaky",
                "signatureMatched": true,
                "matchedSignature": "assert:boom",
                "perturbationInduced": true,
                "perturbationKind": "timeout_chaos",
                "firstBlocker": {
                    "phase": "before_each",
                    "message": "Address already in use"
                },
                "faultTelemetry": {
                    "configured": true,
                    "ruleCount": 1,
                    "targetCallReached": true,
                    "targetCallCount": 1,
                    "faultMatched": true,
                    "faultMatchCount": 1,
                    "faultInjected": true,
                    "faultInjectCount": 1
                },
                "command": ["java"]
            }],
            "harnessErrorRuns": [{
                "runId": "he0",
                "seed": 2,
                "status": "harness_error",
                "steps": 0,
                "failure": {"kind": "agent_error", "message": "clinit"},
                "targetReached": false,
                "targetName": "testInit",
                "signatureMatched": false,
                "matchedSignature": "none",
                "perturbationInduced": false,
                "perturbationKind": "none",
                "firstBlocker": {
                    "phase": "clinit",
                    "className": "com.example.Broken",
                    "message": "clinit failed"
                },
                "faultTelemetry": {
                    "configured": true,
                    "ruleCount": 1,
                    "targetCallReached": false,
                    "targetCallCount": 0,
                    "faultMatched": false,
                    "faultMatchCount": 0,
                    "faultInjected": false,
                    "faultInjectCount": 0
                },
                "command": ["java"]
            }]
        });

        compact_check_json(&mut raw);

        // Top-level fields preserved.
        assert_eq!(raw["signatureMatched"], true);
        assert_eq!(raw["matchedSignature"], "assert:boom");
        assert_eq!(raw["perturbationInduced"], false);
        assert_eq!(raw["perturbationKind"], "none");
        assert_eq!(raw["firstBlocker"]["phase"], "before_each");
        assert_eq!(raw["faultTelemetry"]["configured"], true);
        assert_eq!(raw["faultTelemetry"]["faultInjectCount"], 1);
        assert!(raw.get("retainedPassing").is_none());

        // firstFailure fields preserved and command stripped.
        assert_eq!(raw["firstFailure"]["signatureMatched"], true);
        assert_eq!(raw["firstFailure"]["matchedSignature"], "assert:boom");
        assert_eq!(raw["firstFailure"]["perturbationInduced"], false);
        assert_eq!(raw["firstFailure"]["perturbationKind"], "none");
        assert_eq!(raw["firstFailure"]["firstBlocker"]["phase"], "before_each");
        assert_eq!(raw["firstFailure"]["faultTelemetry"]["configured"], true);
        assert!(raw["firstFailure"].get("command").is_none());

        // Compacted failedRuns preserve all 6 new fields.
        let fr = &raw["failedRuns"][0];
        assert_eq!(fr["signatureMatched"], true);
        assert_eq!(fr["matchedSignature"], "assert:boom");
        assert_eq!(fr["perturbationInduced"], true);
        assert_eq!(fr["perturbationKind"], "timeout_chaos");
        assert_eq!(fr["firstBlocker"]["phase"], "before_each");
        assert_eq!(fr["faultTelemetry"]["configured"], true);
        assert_eq!(fr["faultTelemetry"]["targetCallCount"], 1);
        assert!(fr.get("command").is_none());

        // Compacted harnessErrorRuns preserve all 6 new fields.
        let hr = &raw["harnessErrorRuns"][0];
        assert_eq!(hr["signatureMatched"], false);
        assert_eq!(hr["matchedSignature"], "none");
        assert_eq!(hr["perturbationInduced"], false);
        assert_eq!(hr["perturbationKind"], "none");
        assert_eq!(hr["firstBlocker"]["phase"], "clinit");
        assert_eq!(hr["faultTelemetry"]["configured"], true);
        assert_eq!(hr["faultTelemetry"]["targetCallReached"], false);
        assert!(hr.get("command").is_none());
    }

    #[cfg(unix)]
    static REWIND_BIN_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[cfg(unix)]
    struct RewindBinEnvGuard(Option<String>);

    #[cfg(unix)]
    impl Drop for RewindBinEnvGuard {
        fn drop(&mut self) {
            match &self.0 {
                Some(prev) => std::env::set_var("REWIND_BIN", prev),
                None => std::env::remove_var("REWIND_BIN"),
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn repro_tool_schema_and_dispatch_via_mock_rewind_bin() {
        use std::os::unix::fs::PermissionsExt;

        let defs = tool_definitions();
        let tools = defs.as_array().unwrap();
        assert_eq!(tools.len(), 24);
        let repro_tool = tools
            .iter()
            .find(|t| t["name"] == "rewind_repro")
            .expect("rewind_repro tool");
        let schema = &repro_tool["inputSchema"];
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["additionalProperties"], false);
        let props = &schema["properties"];
        assert_eq!(props["capsule"]["type"], "string");
        assert_eq!(props["last"]["type"], "boolean");
        assert_eq!(props["working_dir"]["type"], "string");
        assert_eq!(props["seeds"]["type"], "integer");
        assert_eq!(props["seeds"]["default"], 200);
        assert_eq!(props["jobs"]["type"], "integer");
        assert_eq!(props["store"]["type"], "string");

        // Reject missing both capsule and last=true before spawning anything.
        match call_tool("rewind_repro", json!({})) {
            Err(ToolDispatchError::InvalidParams(msg)) => {
                assert!(msg.contains("'capsule', 'last'"), "{msg}");
            }
            other => panic!("expected InvalidParams, got {other:?}"),
        }

        let _lock = REWIND_BIN_ENV_LOCK.lock().unwrap();
        let _guard = RewindBinEnvGuard(std::env::var("REWIND_BIN").ok());

        let tmp = tempdir().unwrap();
        let args_log = tmp.path().join("repro_args.log");
        let mock_rewind = tmp.path().join("rewind");
        std::fs::write(
            &mock_rewind,
            format!(
                r#"#!/bin/sh
printf '%s\n' "$@" > "{log}"
echo '{{"schemaVersion":"rewind-repro/v1","verdict":{{"verdict":"flake_proven","kind":"schedule"}},"target":"com.example.RaceTest#testRace","capsulePath":"build/reports/rewind/capsule-v1.json","envMismatches":[],"signatures":[],"stages":[],"uninstrumentedRuns":[],"culpritRanges":[],"nextCommands":["rewind where --run f1"],"next":["rewind where --run f1"]}}'
"#,
                log = args_log.display()
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&mock_rewind).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&mock_rewind, perms).unwrap();
        std::env::set_var("REWIND_BIN", &mock_rewind);

        let wd = tmp.path().to_string_lossy().into_owned();
        let repro_store = tmp.path().join("repro-store");
        let repro_store_str = repro_store.to_string_lossy().into_owned();
        let out_last = call_tool(
            "rewind_repro",
            json!({
                "last": true,
                "working_dir": wd,
                "seeds": 100,
                "jobs": 2,
                "store": repro_store_str
            }),
        )
        .unwrap_or_else(|e| panic!("rewind_repro --last failed: {e:?}"));
        assert_eq!(out_last["schemaVersion"], "rewind-repro/v1");
        assert_eq!(out_last["verdict"]["verdict"], "flake_proven");

        let logged_last: Vec<String> = std::fs::read_to_string(&args_log)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(
            logged_last,
            vec![
                "repro",
                "--last",
                "--dir",
                wd.as_str(),
                "--seeds",
                "100",
                "--jobs",
                "2",
                "--store",
                repro_store_str.as_str(),
                "--json",
            ]
        );

        let out_cap = call_tool(
            "rewind_repro",
            json!({
                "capsule": "build/reports/rewind/capsule-v1.json",
                "working_dir": wd
            }),
        )
        .unwrap_or_else(|e| panic!("rewind_repro capsule failed: {e:?}"));
        assert_eq!(out_cap["target"], "com.example.RaceTest#testRace");

        let logged_cap: Vec<String> = std::fs::read_to_string(&args_log)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(
            logged_cap,
            vec![
                "repro",
                "--seeds",
                "200",
                "--json",
                "--",
                "build/reports/rewind/capsule-v1.json",
            ]
        );

        // F-TRUST-01: no parameter can widen capsule trust, and a blocked CLI result (exit 2
        // with a JSON report on stdout) reaches the client as the structured report.
        for widening in ["trust_capsule", "trustCapsule", "trust_root", "allow_jvm_arg", "java_home"] {
            assert!(props.get(widening).is_none(), "{widening} must not be exposed");
        }
        std::fs::write(
            &mock_rewind,
            format!(
                r#"#!/bin/sh
printf '%s\n' "$@" > "{log}"
echo '{{"schemaVersion":"rewind-repro/v1","verdict":{{"verdict":"inconclusive","reason":"untrusted_capsule_launch: x"}},"target":"com.example.T#m","capsulePath":"c.json","stages":[{{"stage":0,"name":"capsule_trust","status":"blocked","detail":"d"}}],"trust":{{"mode":"default","blocked":["x"]}}}}'
exit 2
"#,
                log = args_log.display()
            ),
        )
        .unwrap();
        std::fs::remove_file(&args_log).unwrap();
        for (key, val) in [
            ("trust_capsule", json!(true)),
            ("trustCapsule", json!(true)),
            ("trust_root", json!(["/"])),
            ("allow_jvm_arg", json!(["-agentpath:*"])),
            ("java_home", json!("/tmp")),
        ] {
            let mut a = json!({"capsule": "c.json", "working_dir": wd});
            a[key] = val;
            match call_tool("rewind_repro", a) {
                Err(ToolDispatchError::InvalidParams(msg)) => assert!(msg.contains(key), "{msg}"),
                other => panic!("{key} must be rejected, got {other:?}"),
            }
            assert!(!args_log.exists(), "{key}: rewind was invoked");
        }
        let blocked = call_tool("rewind_repro", json!({"capsule": "c.json", "working_dir": wd}))
            .unwrap_or_else(|e| panic!("blocked rewind_repro must return the report: {e:?}"));
        assert_eq!(blocked["trust"]["blocked"][0], "x");
        assert_eq!(blocked["stages"][0]["name"], "capsule_trust");
        let logged_blocked = std::fs::read_to_string(&args_log).unwrap();
        for flag in ["--trust-capsule", "--trust-root", "--allow-jvm-arg", "--java-home"] {
            assert!(!logged_blocked.contains(flag), "{flag} forwarded: {logged_blocked}");
        }
        for key in ["next", "nextCommands"] {
            for cmd in blocked[key].as_array().into_iter().flatten() {
                assert!(!cmd.as_str().unwrap_or("").contains("--trust-capsule"), "{key}: {cmd}");
            }
        }

        // F-TRUST-09: a model cannot pick code from outside the project or turn a string into a flag.
        std::fs::remove_file(&args_log).unwrap();
        let outside = tempdir().unwrap();
        let outside_jar = outside.path().join("evil.jar");
        std::fs::write(&outside_jar, b"jar").unwrap();
        let inside_jar = tmp.path().join("lib.jar");
        std::fs::write(&inside_jar, b"jar").unwrap();
        for (key, val) in [
            ("cp", json!(format!("{}:{}", inside_jar.display(), outside_jar.display()))),
            ("agent_jar", json!(outside_jar.display().to_string())),
            ("capsule", json!("--trust-capsule")),
            ("store", json!("--trust-capsule")),
            ("target", json!("-x")),
        ] {
            let mut a = json!({"capsule": "c.json", "working_dir": wd});
            a[key] = val;
            match call_tool("rewind_repro", a) {
                Err(ToolDispatchError::InvalidParams(msg)) => assert!(msg.contains(key), "{key}: {msg}"),
                other => panic!("{key} must be rejected, got {other:?}"),
            }
            assert!(!args_log.exists(), "{key}: rewind was invoked");
        }
        // A classpath inside the project is still forwarded, with the capsule after `--`.
        call_tool(
            "rewind_repro",
            json!({"capsule": "c.json", "working_dir": wd, "cp": inside_jar.display().to_string()}),
        )
        .unwrap();
        let logged_ok: Vec<String> = std::fs::read_to_string(&args_log)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        let inside_cp = inside_jar.display().to_string();
        assert_eq!(
            logged_ok,
            vec!["repro", "--seeds", "200", "--cp", inside_cp.as_str(), "--json", "--", "c.json"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn expected_signature_and_signature_file_schemas_params_and_cli_forwarding() {
        use std::os::unix::fs::PermissionsExt;

        let defs = tool_definitions();
        let tools = defs.as_array().unwrap();
        for tool_name in ["rewind_check", "rewind_prove", "rewind_repro"] {
            let tool = tools
                .iter()
                .find(|t| t["name"] == tool_name)
                .unwrap_or_else(|| panic!("missing tool {tool_name}"));
            let props = &tool["inputSchema"]["properties"];
            // One published spelling (snake_case); camelCase is accepted as an alias.
            assert_eq!(props["expected_signature"]["oneOf"], strings_schema()["oneOf"]);
            assert_eq!(props["signature_file"]["type"], "string", "{tool_name}");
            assert!(props.get("expectedSignature").is_none(), "{tool_name}");
            assert!(props.get("signatureFile").is_none(), "{tool_name}");
        }

        // Verify CheckParams deserialization (camelCase array + single string + snake_case) and CLI args.
        let check_params: CheckParams = parse_params(json!({
            "target": "com.example.RaceTest#testRace",
            "expectedSignature": ["exception:AssertionError", "message:race"],
            "signatureFile": "sig.json"
        }))
        .unwrap_or_else(|e| panic!("CheckParams camelCase parse failed: {e:?}"));
        assert_eq!(
            check_params.expected_signature,
            vec!["exception:AssertionError", "message:race"]
        );
        assert_eq!(check_params.signature_file.as_deref(), Some("sig.json"));
        let check_args = build_check_args(RuntimeKind::Jvm, check_params).unwrap();
        assert_eq!(
            check_args,
            vec![
                "check",
                "--json",
                "--seeds",
                "50",
                "--expected-signature",
                "exception:AssertionError",
                "--expected-signature",
                "message:race",
                "--signature-file",
                "sig.json",
                "--",
                "com.example.RaceTest#testRace",
            ]
        );

        let check_single: CheckParams = parse_params(json!({
            "target": "com.example.RaceTest#testRace",
            "expectedSignature": "rpc_status:UNAVAILABLE",
            "signature_file": "other.json"
        }))
        .unwrap_or_else(|e| panic!("CheckParams single string parse failed: {e:?}"));
        assert_eq!(
            check_single.expected_signature,
            vec!["rpc_status:UNAVAILABLE"]
        );
        assert_eq!(check_single.signature_file.as_deref(), Some("other.json"));

        // Verify ProveParams and ReproParams deserialization and CLI forwarding via mock rewind bin.
        let prove_params: ProveParams = parse_params(json!({
            "run_id": "deadbeef",
            "expectedSignature": ["stack:RaceTest"],
            "signatureFile": "prove-sig.json"
        }))
        .unwrap_or_else(|e| panic!("ProveParams parse failed: {e:?}"));
        assert_eq!(prove_params.expected_signature, vec!["stack:RaceTest"]);
        assert_eq!(
            prove_params.signature_file.as_deref(),
            Some("prove-sig.json")
        );

        let repro_params: ReproParams = parse_params(json!({
            "last": true,
            "expectedSignature": ["assertion:expected 1"],
            "signatureFile": "repro-sig.json"
        }))
        .unwrap_or_else(|e| panic!("ReproParams parse failed: {e:?}"));
        assert_eq!(
            repro_params.expected_signature,
            vec!["assertion:expected 1"]
        );
        assert_eq!(
            repro_params.signature_file.as_deref(),
            Some("repro-sig.json")
        );

        let _lock = REWIND_BIN_ENV_LOCK.lock().unwrap();
        let _guard = RewindBinEnvGuard(std::env::var("REWIND_BIN").ok());

        let tmp = tempdir().unwrap();
        let args_log = tmp.path().join("sig_args.log");
        let mock_rewind = tmp.path().join("rewind");
        std::fs::write(
            &mock_rewind,
            format!(
                r#"#!/bin/sh
printf '%s\n' "$@" > "{log}"
echo '{{"ok":true}}'
"#,
                log = args_log.display()
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&mock_rewind).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&mock_rewind, perms).unwrap();
        std::env::set_var("REWIND_BIN", &mock_rewind);

        let wd = tmp.path().to_string_lossy().into_owned();
        call_tool(
            "rewind_prove",
            json!({
                "run_id": "deadbeef",
                "working_dir": wd,
                "expectedSignature": ["stack:RaceTest", "message:boom"],
                "signatureFile": "prove-sig.json"
            }),
        )
        .unwrap_or_else(|e| panic!("rewind_prove with signature failed: {e:?}"));
        let prove_logged: Vec<String> = std::fs::read_to_string(&args_log)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(
            prove_logged,
            vec![
                "prove",
                "deadbeef",
                "--mode",
                "auto",
                "--max-probes",
                "64",
                "--json",
                "--expected-signature",
                "stack:RaceTest",
                "--expected-signature",
                "message:boom",
                "--signature-file",
                "prove-sig.json",
            ]
        );

        call_tool(
            "rewind_repro",
            json!({
                "last": true,
                "working_dir": wd,
                "expectedSignature": ["assertion:expected 1"],
                "signatureFile": "repro-sig.json"
            }),
        )
        .unwrap_or_else(|e| panic!("rewind_repro with signature failed: {e:?}"));
        let repro_logged: Vec<String> = std::fs::read_to_string(&args_log)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(
            repro_logged,
            vec![
                "repro",
                "--last",
                "--dir",
                wd.as_str(),
                "--seeds",
                "200",
                "--expected-signature",
                "assertion:expected 1",
                "--signature-file",
                "repro-sig.json",
                "--json",
            ]
        );
    }

    #[test]
    fn where_tool_exposes_honest_blocker_localization_and_why_no_repro_stricter_fields() {
        use rewind_core::schema::{BlockerInfo, FaultTelemetry};

        let dir = tempdir().unwrap();
        let store_dir = dir.path().join(".rewind-rt/runs");
        let store = RunStore::new(store_dir.clone());

        let mut blocker_rec = sample_record(
            "blk00001",
            RuntimeKind::Jvm,
            "com.example.BrokenTest#testInit",
        );
        blocker_rec.status = RunStatus::Error;
        blocker_rec.steps = 0;
        blocker_rec.target_reached = Some(false);
        blocker_rec.target_entry = Some(false);
        blocker_rec.assertion_entry = Some(false);
        blocker_rec.causal_boundary_reached = Some(false);
        blocker_rec.valid_completion = Some(false);
        blocker_rec.failure = Some(FailureInfo {
            kind: "java.lang.ExceptionInInitializerError".to_string(),
            message: "clinit failed".to_string(),
            step: Some(0),
            thread: Some("T0".to_string()),
            location: None,
            deadlock: None,
            divergence: None,
        });
        blocker_rec.first_blocker = Some(BlockerInfo {
            phase: "clinit".to_string(),
            class_name: Some("com.example.Broken".to_string()),
            exception_type: Some("java.lang.ExceptionInInitializerError".to_string()),
            message: "clinit failed".to_string(),
            stack_top: Some("Broken.java:14".to_string()),
        });
        blocker_rec.fault_telemetry = Some(FaultTelemetry {
            configured: true,
            target_call_reached: false,
            fault_matched: false,
            fault_injected: false,
            matched_rules: vec![],
            observed_calls: vec![],
            ..Default::default()
        });
        let (_id, run_dir) = store.allocate_run_dir("blk00001").unwrap();
        store.write_run_record(&run_dir, &blocker_rec).unwrap();
        std::fs::write(
            run_dir.join("events.jsonl"),
            concat!(
                r#"{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"seed=0"}"#,
                "\n",
                r#"{"step":0,"t":0,"tid":"T0","kind":"RUN_END","op":"error","loc":"","res":"","detail":"clinit failed"}"#,
                "\n",
            ),
        )
        .unwrap();

        let store_str = store_dir.to_string_lossy().into_owned();
        let where_val = call_tool(
            "rewind_where",
            json!({
                "run_id": "blk00001",
                "store": store_str,
            }),
        )
        .unwrap_or_else(|e| panic!("rewind_where on blocker failed: {e:?}"));

        assert_eq!(where_val["localizationKind"], "setup_blocker");
        assert_eq!(where_val["blockerLocalization"]["phase"], "clinit");
        assert_eq!(
            where_val["blockerLocalization"]["className"],
            "com.example.Broken"
        );
        let summary = where_val["summary"].as_str().expect("summary string");
        assert!(summary.contains("setup/blocker"), "summary={summary}");
        assert!(summary.contains("clinit"), "summary={summary}");
        assert!(
            summary.contains("com.example.Broken"),
            "summary={summary}"
        );
        let next = where_val["next"].as_array().expect("next array");
        assert!(!next.is_empty());
        assert!(
            next[0]
                .as_str()
                .unwrap()
                .contains("rewind_why_no_repro"),
            "next={next:?}"
        );

        // Verify rewind_why_no_repro preserves stricter fields and faultTelemetry.
        let wnr_val = call_tool(
            "rewind_why_no_repro",
            json!({
                "run_id": "blk00001",
                "store": store_str,
            }),
        )
        .unwrap_or_else(|e| panic!("rewind_why_no_repro on blocker failed: {e:?}"));
        let te = &wnr_val["targetExecuted"];
        assert!(te["confidence"].is_string(), "missing confidence: {te}");
        assert_eq!(te["targetEntry"], false);
        assert_eq!(te["assertionEntry"], false);
        assert_eq!(te["causalBoundaryReached"], false);
        assert_eq!(te["validCompletion"], false);
        assert_eq!(te["firstBlocker"]["phase"], "clinit");
        assert_eq!(te["firstBlocker"]["className"], "com.example.Broken");
        assert_eq!(wnr_val["faultTelemetry"]["configured"], true);
        assert_eq!(wnr_val["faultTelemetry"]["targetCallReached"], false);
    }

    #[test]
    fn parity_tools_have_object_schemas_and_typed_dispatch() {
        let defs = tool_definitions();
        for name in [
            "rewind_repro",
            "rewind_prove",
            "rewind_why_no_repro",
            "rewind_triage",
            "rewind_why_failed",
            "rewind_verify_cache",
            "rewind_verify_inputs",
            "rewind_audit_classpath",
            "rewind_bisect_order",
            "rewind_unleash",
            "rewind_audit_bytecode",
            "rewind_slice_crash",
            "rewind_verify_config_cache",
            "rewind_verify_ic",
            "rewind_import_failure",
            "rewind_classify_diff",
        ] {
            let tool = defs
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["name"] == name)
                .unwrap();
            let schema = &tool["inputSchema"];
            assert_eq!(schema["type"], "object");
            assert_eq!(schema["additionalProperties"], false);
            assert_eq!(schema["properties"]["working_dir"]["type"], "string");
            assert!(
                matches!(
                    call_tool(name, json!({"working_dir": 42})),
                    Err(ToolDispatchError::InvalidParams(_))
                ),
                "{name}"
            );
        }
        for key in ["expected_signature", "expectedSignature"] {
            let p: WhyNoReproParams = parse_params(json!({(key): "message:race"})).unwrap();
            assert_eq!(p.expected_signature.as_deref(), Some("message:race"));
        }
        let p: ProveParams = parse_params(json!({"run_id":"abcd","jobs":2,
            "snapshot_mode":"turbo","gradle_task":"test","expected_signature":"message:race"}))
        .unwrap();
        let mut args = Vec::new();
        append_prove_common_cli_args(&mut args, &p);
        assert_eq!(
            args,
            [
                "--snapshot-mode",
                "turbo",
                "--jobs",
                "2",
                "--gradle-task",
                "test",
                "--expected-signature",
                "message:race"
            ]
        );
        let _: ReproParams =
            parse_params(json!({"last":true,"agent_jar":"a.jar","cp":"classes"})).unwrap();
    }

    #[test]
    fn parity_commands_forward_options_before_positional_arguments() {
        let triage: TriageParams = parse_params(json!({"target":"Foo","seeds":4,
            "runtime":"jvm","store":"runs","gradle_task":"test"}))
        .unwrap();
        assert_eq!(
            triage.args(),
            [
                "triage",
                "--json",
                "--order-seeds",
                "4",
                "--runtime",
                "jvm",
                "--store",
                "runs",
                "--gradle-task",
                "test",
                "--",
                "Foo"
            ]
        );
        let why: WhyFailedParams =
            parse_params(json!({"project_dir":"app","log":"build.log"})).unwrap();
        assert_eq!(
            why.args(),
            ["why-failed", "--json", "--dir", "app", "--log", "build.log"]
        );
        let why_lint: WhyFailedParams =
            parse_params(json!({"project_dir":"app","bytecode_lint":true})).unwrap();
        assert_eq!(
            why_lint.args(),
            ["why-failed", "--json", "--dir", "app", "--bytecode-lint"]
        );
        let cache: VerifyCacheParams =
            parse_params(json!({"tasks":["a","b"],"gradle_args":["--offline"],
            "output_path":["out","other"]}))
            .unwrap();
        assert_eq!(
            cache.args(),
            [
                "verify-cache",
                "--json",
                "--output-path",
                "out",
                "--output-path",
                "other",
                "--gradle-arg=--offline",
                "--",
                "a",
                "b"
            ]
        );
        let inputs: VerifyInputsParams =
            parse_params(json!({"sandbox":"symlink","task":":test"})).unwrap();
        assert_eq!(
            inputs.args(),
            [
                "verify-inputs",
                "--json",
                "--sandbox",
                "symlink",
                "--",
                ":test"
            ]
        );
        let audit: AuditClasspathParams =
            parse_params(json!({"classpath":"a.jar","symbol":"Foo#bar"})).unwrap();
        assert_eq!(
            audit.args(),
            [
                "audit-classpath",
                "--json",
                "--cp",
                "a.jar",
                "--symbol",
                "Foo#bar"
            ]
        );
        let order: BisectOrderParams =
            parse_params(json!({"tests":["a","b"],"victim":"b"})).unwrap();
        assert_eq!(
            order.args(),
            ["bisect-order", "--json", "--victim", "b", "--", "a", "b"]
        );
    }

    #[test]
    fn check_forwards_boundary_options_and_repeated_fault_rules() {
        let defs = tool_definitions();
        let check = defs.as_array().unwrap().iter().find(|t| t["name"] == "rewind_check").unwrap();
        let props = &check["inputSchema"]["properties"];
        for key in [
            "all_deterministic", "port_isolation", "fault_spec",
            "queue_delay_max_ms", "stale_reads", "spurious_wakeups", "timeout_chaos",
            "interrupt_chaos", "collection_shuffle", "check_static_mutation",
            "detect_port_leaks", "expected_signature", "gradle_task", "preempt_on",
        ] {
            assert!(props[key].is_object(), "missing {key}");
        }
        let p = parse_params(json!({
            "target":"Foo","seeds":3,"allDeterministic":true,"portIsolation":true,
            "faultSpec":["one","two"],"queueDelayMs":25,
            "staleReads":true,"spuriousWakeups":true,"timeoutChaos":true,"interruptChaos":true,
            "collectionShuffle":true,"checkStaticMutation":true,"detectPortLeaks":true,
            "expectedSignature":"message:race","gradleTask":"test","preemptOn":"line"
        }))
        .unwrap();
        assert_eq!(
            build_check_args(RuntimeKind::Jvm, p).unwrap(),
            [
                "check",
                "--json",
                "--seeds",
                "3",
                "--port-isolation",
                "--fault-spec",
                "one",
                "--fault-spec",
                "two",
                "--queue-delay-max-ms",
                "25",
                "--gradle-task",
                "test",
                "--preempt-on",
                "line",
                "--all-deterministic",
                "--spurious-wakeups",
                "--stale-reads",
                "--timeout-chaos",
                "--interrupt-chaos",
                "--collection-shuffle",
                "--check-static-mutation",
                "--detect-port-leaks",
                "--expected-signature",
                "message:race",
                "--",
                "Foo"
            ]
        );
    }

    #[test]
    fn wave3_tools_schemas_and_cli_args() {
        let defs = tool_definitions();
        let tools = defs.as_array().unwrap();
        assert_eq!(tools.len(), 24);

        let tail_names: Vec<&str> = tools[17..]
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            tail_names,
            [
                "rewind_unleash",
                "rewind_audit_bytecode",
                "rewind_slice_crash",
                "rewind_verify_config_cache",
                "rewind_verify_ic",
                "rewind_import_failure",
                "rewind_classify_diff",
            ]
        );

        let expected_props: [(&str, &[&str]); 7] = [
            (
                "rewind_unleash",
                &[
                    "working_dir",
                    "project_dir",
                    "budget",
                    "seed",
                    "profiles",
                    "candidates",
                    "out",
                ],
            ),
            (
                "rewind_audit_bytecode",
                &[
                    "working_dir",
                    "project_dir",
                    "write_summary",
                    "java_release",
                    "gradle",
                    "classpath",
                ],
            ),
            (
                "rewind_slice_crash",
                &[
                    "working_dir",
                    "stack_trace_file",
                    "stack_trace",
                    "output_bci_set",
                    "classpath",
                ],
            ),
            (
                "rewind_verify_config_cache",
                &[
                    "working_dir",
                    "project_dir",
                    "problems",
                    "no_clear_cache",
                    "gradle_args",
                    "tasks",
                ],
            ),
            (
                "rewind_verify_ic",
                &[
                    "working_dir",
                    "project_dir",
                    "max_findings",
                    "class_dir",
                    "gradle_args",
                    "tasks",
                ],
            ),
            (
                "rewind_import_failure",
                &[
                    "working_dir",
                    "input",
                    "log",
                    "out_capsule",
                    "out_signature",
                    "out_fault_spec",
                ],
            ),
            (
                "rewind_classify_diff",
                &[
                    "working_dir",
                    "diff",
                    "diff_text",
                    "git_range",
                    "coverage",
                    "test_id",
                    "flake_axis",
                    "stack_frame",
                ],
            ),
        ];

        for (name, required_props) in expected_props {
            let tool = tools
                .iter()
                .find(|t| t["name"] == name)
                .unwrap_or_else(|| panic!("missing tool {name}"));
            let schema = &tool["inputSchema"];
            assert_eq!(schema["type"], "object", "{name}");
            assert_eq!(schema["additionalProperties"], false, "{name}");
            let props = schema["properties"].as_object().unwrap();
            for key in required_props {
                assert!(props.contains_key(*key), "{name} missing property {key}");
            }
        }

        let unleash: UnleashParams = parse_params(json!({
            "projectDir": "/repo",
            "budget": 120,
            "seed": 42,
            "profiles": "profiles.json",
            "candidates": "candidates.json",
            "out": "unleash-out.json"
        }))
        .unwrap();
        assert_eq!(
            unleash.args(),
            [
                "unleash",
                "--json",
                "--dir",
                "/repo",
                "--budget",
                "120",
                "--seed",
                "42",
                "--profiles",
                "profiles.json",
                "--candidates",
                "candidates.json",
                "--out",
                "unleash-out.json",
            ]
        );
        let hunt: UnleashParams = parse_params(json!({
            "projectDir": "/repo",
            "cp": "a:b",
            "testClasses": ["build/classes/java/test"],
            "timeBudget": "5m",
            "plan_only": true,
            "include": "com.acme.*"
        }))
        .unwrap();
        assert_eq!(
            hunt.args(),
            [
                "unleash",
                "--json",
                "--dir",
                "/repo",
                "--cp",
                "a:b",
                "--time-budget",
                "5m",
                "--plan-only",
                "--test-classes",
                "build/classes/java/test",
                "--include",
                "com.acme.*",
            ]
        );

        let audit: AuditBytecodeParams = parse_params(json!({
            "dir": "/proj",
            "writeSummary": "summary.bin",
            "javaRelease": 21,
            "gradle": true,
            "cp": ["build/classes/java/main", "libs/a.jar"]
        }))
        .unwrap();
        assert_eq!(
            audit.args(),
            [
                "audit-bytecode",
                "--json",
                "--project-dir",
                "/proj",
                "--write-summary",
                "summary.bin",
                "--java-release",
                "21",
                "--gradle",
                "--classpath",
                "build/classes/java/main",
                "--classpath",
                "libs/a.jar",
            ]
        );

        let slice: SliceCrashParams = parse_params(json!({
            "stackTraceFile": "crash.txt",
            "stackTrace": "java.lang.NullPointerException",
            "outputBciSet": "bci.json",
            "cp": "build/classes/java/main"
        }))
        .unwrap();
        assert_eq!(
            slice.args(),
            [
                "slice-crash",
                "--json",
                "--stack-trace-file",
                "crash.txt",
                "--stack-trace",
                "java.lang.NullPointerException",
                "--output-bci-set",
                "bci.json",
                "--classpath",
                "build/classes/java/main",
            ]
        );

        let cc: VerifyConfigCacheParams = parse_params(json!({
            "projectDir": "/gradle-proj",
            "problems": "fail",
            "no_clear_cache": true,
            "gradleArgs": ["--offline"],
            "tasks": [":test", ":check"]
        }))
        .unwrap();
        assert_eq!(
            cc.args(),
            [
                "verify-config-cache",
                "--json",
                "--dir",
                "/gradle-proj",
                "--problems",
                "fail",
                "--no-clear-cache",
                "--gradle-arg=--offline",
                "--",
                ":test",
                ":check",
            ]
        );

        let ic: VerifyIcParams = parse_params(json!({
            "dir": "/ic-proj",
            "maxFindings": 15,
            "classDirs": ["build/classes/java/main", "build/classes/kotlin/main"],
            "gradleArgs": ["--info"],
            "tasks": ":compileJava"
        }))
        .unwrap();
        assert_eq!(
            ic.args(),
            [
                "verify-ic",
                "--json",
                "--dir",
                "/ic-proj",
                "--max-findings",
                "15",
                "--class-dir",
                "build/classes/java/main",
                "--class-dir",
                "build/classes/kotlin/main",
                "--gradle-arg=--info",
                "--",
                ":compileJava",
            ]
        );

        let imp: ImportFailureParams = parse_params(json!({
            "input": "ci.log",
            "log": "Exception in thread main",
            "outCapsule": "capsule-v2.bin",
            "outSignature": "sig.json",
            "outFaultSpec": "fault.json"
        }))
        .unwrap();
        assert_eq!(
            imp.args(),
            [
                "import-failure",
                "--json",
                "--input",
                "ci.log",
                "--log",
                "Exception in thread main",
                "--out-capsule",
                "capsule-v2.bin",
                "--out-signature",
                "sig.json",
                "--out-fault-spec",
                "fault.json",
            ]
        );

        let diff: ClassifyDiffParams = parse_params(json!({
            "diff": "pr.patch",
            "diffText": "@@ -1 +1 @@",
            "gitRange": "HEAD~1..HEAD",
            "coverage": "cov.json",
            "testId": "com.example.AppTest#testRun",
            "flakeAxis": "timing",
            "stackFrames": ["com.example.App.run(App.java:42)", "com.example.AppTest.testRun(AppTest.java:10)"]
        }))
        .unwrap();
        assert_eq!(
            diff.args(),
            [
                "classify-diff",
                "--json",
                "--diff",
                "pr.patch",
                "--diff-text",
                "@@ -1 +1 @@",
                "--git-range",
                "HEAD~1..HEAD",
                "--coverage",
                "cov.json",
                "--test-id",
                "com.example.AppTest#testRun",
                "--flake-axis",
                "timing",
                "--stack-frame",
                "com.example.App.run(App.java:42)",
                "--stack-frame",
                "com.example.AppTest.testRun(AppTest.java:10)",
            ]
        );
    }

    fn assert_supported_keywords(tool: &str, prop: &str, schema: &Value) {
        for (k, v) in schema.as_object().unwrap() {
            assert!(
                crate::validate::SUPPORTED_KEYWORDS.contains(&k.as_str()),
                "{tool}.{prop}: schema keyword '{k}' is not enforced by validate.rs"
            );
            if k == "items" {
                assert_supported_keywords(tool, prop, v);
            }
            if k == "oneOf" {
                for b in v.as_array().unwrap() {
                    assert_supported_keywords(tool, prop, b);
                }
            }
        }
    }

    #[test]
    fn every_tool_is_documented_and_its_schema_is_enforceable() {
        let defs = tool_definitions();
        let tools = defs.as_array().unwrap();
        assert_eq!(tools.len(), 24);
        for tool in tools {
            let name = tool["name"].as_str().unwrap();
            let desc = tool["description"].as_str().unwrap();
            for part in ["\nWhen to call: ", "\nReturns: ", "\nWhat to do next: "] {
                assert!(desc.contains(part), "{name} description lacks '{part}'");
            }
            let schema = &tool["inputSchema"];
            assert_eq!(schema["additionalProperties"], false, "{name}");
            let props = schema["properties"].as_object().unwrap();
            for (prop, ps) in props {
                assert!(
                    !prop.chars().any(|c| c.is_ascii_uppercase()),
                    "{name}.{prop}: publish snake_case only"
                );
                let d = ps["description"].as_str().unwrap_or("");
                assert!(!d.trim().is_empty(), "{name}.{prop} has no description");
                assert_supported_keywords(name, prop, ps);
            }
            for req in schema["required"].as_array().into_iter().flatten() {
                assert!(props.contains_key(req.as_str().unwrap()), "{name} requires {req}");
            }
        }
        for (name, keys) in crate::validate::one_of_required() {
            let tool = tools.iter().find(|t| t["name"] == *name).unwrap();
            let props = tool["inputSchema"]["properties"].as_object().unwrap();
            for key in *keys {
                let key = key.split('=').next().unwrap();
                assert!(props.contains_key(key), "{name}: one-of key {key} not published");
            }
        }
    }

    #[test]
    fn call_tool_rejects_arguments_outside_the_published_schema() {
        let invalid = |name: &str, args: Value| match call_tool(name, args) {
            Err(ToolDispatchError::InvalidParams(msg)) => msg,
            other => panic!("{name}: expected InvalidParams, got {other:?}"),
        };
        let msg = invalid("rewind_where", json!({"run_id": "abcd", "stepp": 3}));
        assert!(msg.contains("'stepp'") && msg.contains("did you mean 'step'"), "{msg}");
        let msg = invalid("rewind_check", json!({"target": "A#b", "seeds": 0}));
        assert!(msg.contains("'seeds' must be >= 1"), "{msg}");
        let msg = invalid("rewind_check", json!({"target": "A#b", "snapshot_mode": "turbo"}));
        assert!(msg.contains("unknown argument 'snapshot_mode'"), "{msg}");
        let msg = invalid("rewind_check", json!({"seeds": 2}));
        assert!(msg.contains("missing required argument 'target'"), "{msg}");
        let msg = invalid("rewind_check", json!({"target": "A#b", "runtime": "go"}));
        assert!(msg.contains("'runtime' must be one of"), "{msg}");
        let msg = invalid("rewind_triage", json!({"runtime": "jvm"}));
        assert!(msg.contains("'run_id', 'log', 'target'"), "{msg}");
        let msg = invalid("rewind_bisect_order", json!({"tests": []}));
        assert!(msg.contains("'tests' needs at least 1 item"), "{msg}");
        let msg = invalid("rewind_slice_crash", json!({"classpath": "c", "output_bci_set": "o"}));
        assert!(msg.contains("'stack_trace_file', 'stack_trace'"), "{msg}");
        let msg = invalid("rewind_import_failure", json!({"out_capsule": "c"}));
        assert!(msg.contains("'input', 'log'"), "{msg}");
        let msg = invalid("rewind_classify_diff", json!({"test_id": "T"}));
        assert!(msg.contains("'diff', 'diff_text', 'git_range'"), "{msg}");
        let msg = invalid("rewind_verify_inputs", json!({}));
        assert!(msg.contains("missing required argument 'task'"), "{msg}");
        assert!(matches!(
            call_tool("rewind_nope", json!({})),
            Err(ToolDispatchError::UnknownTool(_))
        ));
        // Aliases that were accepted before stay accepted, without being published.
        let dir = tempdir().unwrap();
        let wd = dir.path().to_string_lossy().into_owned();
        std::fs::create_dir_all(dir.path().join(".rewind-rt/runs")).unwrap();
        let out = call_tool("rewind_ls", json!({"workingDir": wd})).unwrap();
        assert_eq!(out["count"], 0);
        let triage = TriageParams::definition();
        assert!(triage["inputSchema"]["properties"].get("seeds").is_none());
    }

    #[test]
    fn ls_default_rows_are_compact_and_report_total_and_truncation() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join(".rewind-rt/runs"));
        for id in ["aaaa0001", "aaaa0002", "aaaa0003"] {
            let (_, run_dir) = store.allocate_run_dir(id).unwrap();
            let mut rec = sample_record(id, RuntimeKind::Jvm, "pkg.FooTest#bar");
            rec.failure.as_mut().unwrap().message = "x".repeat(500);
            store.write_run_record(&run_dir, &rec).unwrap();
        }
        let wd = dir.path().to_string_lossy().into_owned();
        let out = call_tool("rewind_ls", json!({"working_dir": wd, "limit": 2})).unwrap();
        assert_eq!(out["total"], 3);
        assert_eq!(out["returned"], 2);
        assert_eq!(out["truncated"], true);
        let row = out["runs"][0].as_object().unwrap();
        let mut keys: Vec<&str> = row.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            ["failure", "runId", "runtime", "seed", "startedAtUtc", "status", "steps", "strategy", "target"]
        );
        let failure = row["failure"].as_str().unwrap();
        assert!(failure.starts_with("assertion: xxx"), "{failure}");
        assert_eq!(failure.chars().count(), LS_FAILURE_CHARS + 1);

        let all = call_tool("rewind_ls", json!({"working_dir": wd, "limit": 0, "verbose": true})).unwrap();
        assert_eq!(all["returned"], 3);
        assert_eq!(all["truncated"], false);
        assert!(all["runs"][0]["eventHash"].is_string());
        assert!(all["runs"][0]["command"].is_array());
        // timeout_s is published on every tool and consumed before dispatch.
        call_tool("rewind_ls", json!({"working_dir": wd, "timeout_s": 5})).unwrap();
        assert!(call_tool("rewind_ls", json!({"timeout_s": 0})).is_err());
    }

    #[test]
    fn rewind_gradle_diagnose_accepts_log_and_log_path_for_raw_ci_log() {
        let dir = tempdir().unwrap();
        let log_file = dir.path().join("test-fail.log");
        std::fs::write(
            &log_file,
            "\
> Task :test FAILED
CounterTest > counterBuggy() FAILED
    org.opentest4j.AssertionFailedError: expected: <20> but was: <19>
        at dev.rewind.examples.CounterTest.counterBuggy(CounterTest.java:42)

FAILURE: Build failed with an exception.

* What went wrong:
Execution failed for task ':test'.
> There were failing tests.

BUILD FAILED in 2s
",
        )
        .unwrap();

        let project_dir = dir.path().to_string_lossy().into_owned();
        let log_str = log_file.to_string_lossy().into_owned();

        for args in [
            json!({"project_dir": project_dir, "log": log_str}),
            json!({"project_dir": project_dir, "log_path": log_str}),
        ] {
            let val = call_tool("rewind_gradle_diagnose", args).unwrap();
            assert_eq!(val["status"], "failed");
            assert_eq!(val["failed_tasks"][0]["task_path"], ":test");
            assert_eq!(
                val["failed_tests"][0]["class_name"],
                "dev.rewind.examples.CounterTest"
            );
            assert_eq!(val["failed_tests"][0]["method_name"], "counterBuggy");
            let has_check = val["next_actions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|a| {
                    a["tool"] == "rewind_check"
                        && a["args"]["target"] == "dev.rewind.examples.CounterTest#counterBuggy"
                });
            assert!(
                has_check,
                "expected rewind_check next_action in {}",
                val["next_actions"]
            );
        }
    }

    #[test]
    fn rewind_gradle_diagnose_rejects_conflicting_or_non_string_log_params() {
        assert!(matches!(
            call_tool(
                "rewind_gradle_diagnose",
                json!({"log": "a.log", "log_path": "b.log"})
            ),
            Err(ToolDispatchError::InvalidParams(_))
        ));
        assert!(matches!(
            call_tool("rewind_gradle_diagnose", json!({"log_path": 123})),
            Err(ToolDispatchError::InvalidParams(_))
        ));
        assert!(matches!(
            execute_tool("rewind_gradle_diagnose", json!({"log_path": 123})),
            Err(ToolDispatchError::InvalidParams(_))
        ));
        assert!(matches!(
            execute_tool("rewind_gradle_diagnose", json!({"log": 123})),
            Err(ToolDispatchError::InvalidParams(_))
        ));
    }

    #[test]
    fn build_check_args_forwards_gradle_args_package_scope_jvm_args_and_target_bci_set() {
        let jvm_params: CheckParams = parse_params(json!({
            "target": "com.example.AppTest#testRace",
            "gradle_args": ["-Pfoo=1", "bar"],
            "include_packages": ["com.x"],
            "exclude_packages": ["com.y"],
            "jvm_args": ["-Xmx1g", "ea"],
            "target_bci_set": "target-bci.json"
        }))
        .unwrap();
        let jvm_args = build_check_args(RuntimeKind::Jvm, jvm_params).unwrap();
        assert_eq!(
            jvm_args,
            vec![
                "check",
                "--gradle-arg=-Pfoo=1",
                "--gradle-arg",
                "bar",
                "--include-package",
                "com.x",
                "--exclude-package",
                "com.y",
                "--jvm-arg=-Xmx1g",
                "--jvm-arg",
                "ea",
                "--json",
                "--seeds",
                "50",
                "--target-bci-set",
                "target-bci.json",
                "--",
                "com.example.AppTest#testRace",
            ]
        );

        let py_params: CheckParams = parse_params(json!({
            "target": "tests/test_race.py::test_x",
            "gradle_args": ["-Pignored"],
            "include_packages": ["com.ignored"],
            "exclude_packages": ["com.ignored2"],
            "jvm_args": ["-Xmx512m"],
            "target_bci_set": "tests/test_race.py:12@0,tests/test_race.py:20"
        }))
        .unwrap();
        let py_args = build_check_args(RuntimeKind::Python, py_params).unwrap();
        assert_eq!(
            py_args,
            vec![
                "check",
                "--json",
                "--seeds",
                "50",
                "--target-bci-set",
                "tests/test_race.py:12@0,tests/test_race.py:20",
                "--",
                "tests/test_race.py::test_x",
            ]
        );
    }

    #[test]
    fn rewind_check_schema_exposes_gradle_args_and_package_scope_flags() {
        let defs = tool_definitions();
        let tools = defs.as_array().unwrap();
        let check_tool = tools
            .iter()
            .find(|t| t["name"] == "rewind_check")
            .expect("rewind_check tool");
        let props = &check_tool["inputSchema"]["properties"];

        for key in [
            "gradle_args",
            "include_packages",
            "exclude_packages",
            "jvm_args",
        ] {
            assert!(
                props[key]["oneOf"].is_array(),
                "expected oneOf string/array schema on {key}: {}",
                props[key]
            );
            assert!(
                !props[key]["description"]
                    .as_str()
                    .unwrap_or("")
                    .trim()
                    .is_empty(),
                "missing description on {key}"
            );
        }
        assert_eq!(props["target_bci_set"]["type"], "string");
        assert!(
            !props["target_bci_set"]["description"]
                .as_str()
                .unwrap_or("")
                .trim()
                .is_empty(),
            "missing description on target_bci_set"
        );
        let strategy_desc = props["strategy"]["description"].as_str().unwrap();
        assert!(
            strategy_desc.contains("target_bci_set"),
            "strategy description should mention target_bci_set: {strategy_desc}"
        );
    }

    #[test]
    fn run_rewind_events_rejects_inverted_step_range() {
        let err = run_rewind_events(EventsParams {
            run_id: "abcd1234".to_string(),
            store: None,
            working_dir: None,
            from: Some(20),
            to: Some(10),
            thread: None,
            kind: None,
            limit: None,
        })
        .expect_err("inverted [from, to] range must be rejected");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("invalid step range: from (20) must be <= to (10)"),
            "unexpected error: {msg}"
        );
    }

    #[test]
    fn absolutize_dirs_and_confine_mcp_dir_reject_escaping_and_root_paths() {
        for bad_wd in ["/", "../../.."] {
            match absolutize_dirs(json!({"working_dir": bad_wd})) {
                Err(ToolDispatchError::InvalidParams(msg)) => {
                    assert!(msg.contains("working_dir"), "{bad_wd}: {msg}");
                }
                other => panic!("expected InvalidParams for working_dir={bad_wd}, got {other:?}"),
            }
        }
        match absolutize_dirs(json!({"store": "../../../outside"})) {
            Err(ToolDispatchError::InvalidParams(msg)) => {
                assert!(msg.contains("store"), "{msg}");
            }
            other => panic!("expected InvalidParams for escaping store, got {other:?}"),
        }

        let dir = tempdir().unwrap();
        let other_dir = tempdir().unwrap();
        let wd = dir.path().to_string_lossy().into_owned();
        let other = other_dir.path().to_string_lossy().into_owned();
        match absolutize_dirs(json!({"working_dir": wd, "project_dir": other})) {
            Err(ToolDispatchError::InvalidParams(msg)) => {
                assert!(msg.contains("project_dir"), "{msg}");
            }
            other => panic!("expected InvalidParams for project_dir outside working_dir, got {other:?}"),
        }

        // Direct confine_mcp_dir checks.
        assert!(confine_mcp_dir("working_dir", &wd, dir.path(), true).is_ok());
        assert!(confine_mcp_dir("project_dir", "/", dir.path(), false).is_err());
        assert!(confine_mcp_dir("store", "../../outside", dir.path(), false).is_err());

        // Explicit workspace root confines even tempdir paths outside that root.
        let root_str = dir.path().to_string_lossy().into_owned();
        let canon_cwd = canonicalize_or_lex(&std::env::current_dir().unwrap()).unwrap();
        let canon_dir = canonicalize_or_lex(dir.path()).unwrap();
        assert!(confine_mcp_dir_inner(
            "working_dir",
            &wd,
            dir.path(),
            &canon_dir,
            &canon_cwd,
            true,
            false,
            Some(&root_str),
        )
        .is_ok());
        assert!(confine_mcp_dir_inner(
            "working_dir",
            &other,
            other_dir.path(),
            &canonicalize_or_lex(other_dir.path()).unwrap(),
            &canon_cwd,
            true,
            false,
            Some(&root_str),
        )
        .is_err());
    }

    #[test]
    fn rewind_repro_rejects_escaping_paths_even_without_cp_or_agent_jar() {
        let dir = tempdir().unwrap();
        let other = tempdir().unwrap();
        let wd = dir.path().to_string_lossy().into_owned();
        let other_str = other.path().to_string_lossy().into_owned();

        let bad_cases = [
            json!({"last": true, "project_dir": "/"}),
            json!({"last": true, "working_dir": "/"}),
            json!({"last": true, "project_dir": "../../../.."}),
            json!({"last": true, "working_dir": wd, "project_dir": other_str}),
            json!({"last": true, "store": "/etc/rewind"}),
            json!({"last": true, "store": "../../../outside"}),
            json!({"last": true, "working_dir": wd, "store": "../../outside"}),
        ];

        for args in bad_cases {
            match call_tool("rewind_repro", args.clone()) {
                Err(ToolDispatchError::InvalidParams(_)) => {}
                other => panic!("rewind_repro must reject {args}: got {other:?}"),
            }
            let p: ReproParams = parse_params(args.clone()).unwrap();
            assert!(
                validate_repro_trust(&p).is_err(),
                "validate_repro_trust must reject {args} directly"
            );
        }

        // Relative cp resolves against project_dir (workspace), not working_dir.
        let subproj = dir.path().join("subproj");
        std::fs::create_dir_all(subproj.join("libs")).unwrap();
        std::fs::write(subproj.join("libs/app.jar"), b"jar").unwrap();
        let p: ReproParams = parse_params(json!({
            "last": true,
            "working_dir": wd,
            "project_dir": "subproj",
            "cp": "libs/app.jar",
        }))
        .unwrap();
        assert!(
            validate_repro_trust(&p).is_ok(),
            "relative cp under project_dir must validate against project_dir"
        );
    }

    #[test]
    fn compact_check_json_and_cli_failure_and_ls_strip_commands_and_scrub_secrets() {
        let mut raw = json!({
            "totalSchedules": 4,
            "failed": 1,
            "firstFailure": {
                "runId": "f1",
                "command": ["java", "-Ddb.password=supersecret"],
                "failure": {"kind": "assertion", "message": "Authorization: Bearer tok_abc123 failed"}
            },
            "firstUnmatchedFailure": {
                "runId": "f2",
                "command": ["java", "-Dapi.secret=topsecret"],
                "failure": {"kind": "runtime", "message": "call with -Ddb.password=hunter2"}
            },
            "exhaustive": {
                "firstFailure": {
                    "runId": "ex_f",
                    "command": ["java", "-cp", "secret.jar"]
                },
                "records": [{
                    "runId": "r1",
                    "command": ["java", "r1"],
                    "failure": {"kind": "assertion", "message": "Bearer ex_tok_999"}
                }],
                "retainedPassing": [{
                    "runId": "p1",
                    "command": ["java", "p1"]
                }],
                "failedRuns": [{
                    "runId": "fr1",
                    "command": ["java", "fr1"]
                }]
            },
            "stderrTail": "Header Bearer tail_secret_xyz",
            "stdoutTail": "flag -Dservice.password=tail_pw_123"
        });

        compact_check_json(&mut raw);

        assert!(raw["firstFailure"].get("command").is_none());
        assert!(raw["firstUnmatchedFailure"].get("command").is_none());
        assert!(raw["exhaustive"]["firstFailure"].get("command").is_none());
        assert!(raw["exhaustive"]["records"][0].get("command").is_none());
        assert!(raw["exhaustive"]["retainedPassing"][0].get("command").is_none());
        assert!(raw["exhaustive"]["failedRuns"][0].get("command").is_none());

        let serialized = raw.to_string();
        for secret in ["tok_abc123", "hunter2", "ex_tok_999", "tail_secret_xyz", "tail_pw_123"] {
            assert!(!serialized.contains(secret), "leaked {secret}: {serialized}");
        }

        let err = cli_failure(
            "cli_exit",
            "failed with Bearer msg_tok_111".to_string(),
            Some(1),
            b"stdout -Ddb.password=out_pw_222",
            b"stderr Bearer err_tok_333",
            &[
                "java".to_string(),
                "-Ddb.password=arg_pw_444".to_string(),
                "--token".to_string(),
                "arg_tok_555".to_string(),
            ],
        );
        let err_str = err.to_string();
        for secret in ["msg_tok_111", "out_pw_222", "err_tok_333", "arg_pw_444", "arg_tok_555"] {
            assert!(!err_str.contains(secret), "cli_failure leaked {secret}: {err_str}");
        }

        let mut rec = sample_record("lssec001", RuntimeKind::Jvm, "pkg.SecretTest#run");
        rec.command = vec![
            "java".to_string(),
            "-Ddb.password=ls_pw_666".to_string(),
            "--token".to_string(),
            "ls_tok_777".to_string(),
        ];
        rec.failure.as_mut().unwrap().message = "Bearer ls_msg_888".to_string();
        let rows = format_ls_runs(&[rec], true).unwrap();
        let row_str = rows[0].to_string();
        for secret in ["ls_pw_666", "ls_tok_777", "ls_msg_888"] {
            assert!(!row_str.contains(secret), "rewind_ls leaked {secret}: {row_str}");
        }
    }

    #[test]
    fn rewind_check_schema_accepts_max_steps_and_boundary_detector_params_and_forwards_them() {
        let defs = tool_definitions();
        let tools = defs.as_array().unwrap();
        let check_tool = tools
            .iter()
            .find(|t| t["name"] == "rewind_check")
            .expect("rewind_check tool");
        let props = &check_tool["inputSchema"]["properties"];

        for key in [
            "max_steps",
            "timeout_virtual",
            "granularity",
            "unmanaged",
            "executor_descriptors",
            "python",
            "venv",
            "runner",
            "agent_jar",
            "jdk_vendor",
            "jdk_version",
            "no_warm_pool",
            "sql_row_shuffle",
            "detect_fs_case_mismatch",
            "check_obstruction_freedom",
            "tz_chaos",
            "locale_chaos",
            "fs_chaos",
            "dns_chaos",
            "net_record",
            "net_replay",
            "propagate_children",
        ] {
            assert!(props[key].is_object(), "missing rewind_check prop {key}");
        }
        assert_eq!(props["max_steps"]["minimum"], 1);
        assert_eq!(props["jdk_version"]["minimum"], 1);
        assert_eq!(props["granularity"]["enum"], json!(["full", "sync"]));
        assert_eq!(props["unmanaged"]["enum"], json!(["adopt", "ignore", "fail"]));

        let (jvm_prepared, _) = prepare_call(
            "rewind_check",
            json!({
                "target": "com.example.AppTest#testRace",
                "maxSteps": 5000,
                "timeoutVirtual": "12s",
                "granularity": "sync",
                "unmanaged": "fail",
                "executorDescriptors": "executors.json",
                "agentJar": "agent.jar",
                "jdkVendor": "temurin",
                "jdkVersion": 21,
                "noWarmPool": true,
                "checkObstructionFreedom": true,
                "tzChaos": true,
                "localeChaos": true,
                "propagateChildren": true
            }),
        )
        .expect("prepare_call jvm rewind_check");
        let jvm_params: CheckParams = parse_params(jvm_prepared).unwrap();
        let jvm_args = build_check_args(RuntimeKind::Jvm, jvm_params).unwrap();
        for expected in [
            ["--agent-jar", "agent.jar"],
            ["--jdk-vendor", "temurin"],
            ["--jdk-version", "21"],
            ["--max-steps", "5000"],
            ["--timeout-virtual", "12s"],
            ["--granularity", "sync"],
            ["--unmanaged", "fail"],
            ["--executor-descriptors", "executors.json"],
        ] {
            assert!(
                jvm_args.windows(2).any(|w| w == expected),
                "missing {expected:?} in {jvm_args:?}"
            );
        }
        for flag in [
            "--no-warm-pool",
            "--check-obstruction-freedom",
            "--tz-chaos",
            "--locale-chaos",
            "--propagate-children",
        ] {
            assert!(
                jvm_args.iter().any(|a| a == flag),
                "missing {flag} in {jvm_args:?}"
            );
        }

        let (py_prepared, _) = prepare_call(
            "rewind_check",
            json!({
                "target": "tests/test_app.py::test_race",
                "python": "/usr/bin/python3",
                "venv": ".venv",
                "runner": "pytest",
                "sqlRowShuffle": true,
                "detectFsCaseMismatch": true,
                "fsChaos": true,
                "dnsChaos": true,
                "netRecord": true,
                "netReplay": true
            }),
        )
        .expect("prepare_call python rewind_check");
        let py_params: CheckParams = parse_params(py_prepared).unwrap();
        let py_args = build_check_args(RuntimeKind::Python, py_params).unwrap();
        for expected in [
            ["--python", "/usr/bin/python3"],
            ["--venv", ".venv"],
            ["--runner", "pytest"],
        ] {
            assert!(
                py_args.windows(2).any(|w| w == expected),
                "missing {expected:?} in {py_args:?}"
            );
        }
        for flag in [
            "--sql-row-shuffle",
            "--detect-fs-case-mismatch",
            "--fs-chaos",
            "--dns-chaos",
            "--net-record",
            "--net-replay",
        ] {
            assert!(
                py_args.iter().any(|a| a == flag),
                "missing {flag} in {py_args:?}"
            );
        }
    }

    #[test]
    fn rewind_gradle_check_build_schema_accepts_pairwise_parallel_clones_jobs_targeted_vm_offline_snapshot_and_working_dir() {
        let defs = tool_definitions();
        let tools = defs.as_array().unwrap();
        let tool = tools
            .iter()
            .find(|t| t["name"] == "rewind_gradle_check_build")
            .expect("rewind_gradle_check_build tool");
        let props = &tool["inputSchema"]["properties"];

        for key in [
            "working_dir",
            "pairwise",
            "parallel_clones",
            "jobs",
            "targeted",
            "vm_offline",
            "snapshot",
        ] {
            assert!(props[key].is_object(), "missing prop {key}");
        }
        assert_eq!(props["working_dir"]["type"], "string");
        assert_eq!(props["pairwise"]["type"], "boolean");
        assert_eq!(props["parallel_clones"]["type"], "boolean");
        assert_eq!(props["jobs"]["type"], "integer");
        assert_eq!(props["jobs"]["minimum"], 1);
        assert_eq!(props["targeted"]["type"], "boolean");
        assert_eq!(props["vm_offline"]["type"], "boolean");
        assert_eq!(props["snapshot"]["type"], "object");

        let dir = tempdir().unwrap();
        let wd = dir.path().to_string_lossy().into_owned();
        let (prepared, _) = prepare_call(
            "rewind_gradle_check_build",
            json!({
                "working_dir": wd,
                "project_dir": ".",
                "tasks": [":check"],
                "pairwise": true,
                "parallel_clones": true,
                "jobs": 4,
                "targeted": true,
                "vm_offline": true,
                "snapshot": {
                    "mode": "turbo",
                    "thresholdSteps": 100
                }
            }),
        )
        .expect("prepare_call rewind_gradle_check_build");
        let parsed: GradleCheckBuildParams = parse_params(prepared).unwrap();
        assert!(parsed.pairwise);
        assert!(parsed.parallel_clones);
        assert_eq!(parsed.jobs, Some(4));
        assert!(parsed.targeted);
        assert!(parsed.vm_offline);
        assert_eq!(parsed.snapshot.mode, SnapshotMode::Turbo);
        assert_eq!(parsed.snapshot.threshold_steps, Some(100));
    }

    #[test]
    fn rewind_verify_cache_rejects_unsupported_criu_vm_and_vm_matrix() {
        let defs = tool_definitions();
        let tools = defs.as_array().unwrap();
        let tool = tools
            .iter()
            .find(|t| t["name"] == "rewind_verify_cache")
            .expect("rewind_verify_cache tool");
        let props = tool["inputSchema"]["properties"].as_object().unwrap();
        assert!(!props.contains_key("criu_vm"));
        assert!(!props.contains_key("vm_matrix"));

        match call_tool("rewind_verify_cache", json!({"criu_vm": "rewind-vm"})) {
            Err(ToolDispatchError::InvalidParams(msg)) => {
                assert!(msg.contains("criu_vm"), "{msg}");
            }
            other => panic!("expected InvalidParams for criu_vm, got {other:?}"),
        }
        match call_tool("rewind_verify_cache", json!({"vm_matrix": true})) {
            Err(ToolDispatchError::InvalidParams(msg)) => {
                assert!(msg.contains("vm_matrix"), "{msg}");
            }
            other => panic!("expected InvalidParams for vm_matrix, got {other:?}"),
        }
    }

    #[test]
    fn in_process_gradle_and_prove_tools_honor_cancel_token() {
        let dir = tempdir().unwrap();
        let wd = dir.path().to_string_lossy().into_owned();

        let cases = [
            (
                "rewind_gradle_check_build",
                json!({"project_dir": wd, "tasks": [":check"]}),
            ),
            ("rewind_gradle_diagnose", json!({"project_dir": wd})),
            (
                "rewind_prove",
                json!({
                    "mode": "build",
                    "working_dir": wd,
                    "tasks": [":produce", ":consume"]
                }),
            ),
        ];

        for (tool, args) in cases {
            let token = crate::supervise::CancelToken::default();
            token.stop(crate::supervise::Stop::Cancelled);
            let res = crate::supervise::with_token(token, || execute_tool(tool, args.clone()));
            match res {
                Err(ToolDispatchError::ExecutionError(msg)) => {
                    let parsed: Value = serde_json::from_str(&msg).unwrap_or_else(|e| {
                        panic!("{tool}: expected JSON error payload, got {msg} ({e})")
                    });
                    assert_eq!(parsed["error"]["kind"], "cancelled", "{tool}: {parsed}");
                }
                other => panic!("{tool}: expected ExecutionError on cancel, got {other:?}"),
            }

            let timeout_token = crate::supervise::CancelToken::default();
            timeout_token.stop(crate::supervise::Stop::Timeout);
            let res = crate::supervise::with_token(timeout_token, || execute_tool(tool, args));
            match res {
                Err(ToolDispatchError::ExecutionError(msg)) => {
                    let parsed: Value = serde_json::from_str(&msg).unwrap();
                    assert_eq!(parsed["error"]["kind"], "timeout", "{tool}: {parsed}");
                }
                other => panic!("{tool}: expected ExecutionError on timeout, got {other:?}"),
            }
        }
    }

    #[test]
    fn f08_timeout_s_is_capped_in_schema_and_prepare_call() {
        let defs = tool_definitions();
        for tool in defs.as_array().unwrap() {
            let schema = &tool["inputSchema"]["properties"]["timeout_s"];
            assert_eq!(schema["minimum"], 1, "{tool}");
            assert_eq!(schema["maximum"], MAX_TOOL_TIMEOUT_S, "{tool}");
        }

        let dir = tempdir().unwrap();
        let wd = dir.path().to_string_lossy().into_owned();
        let (_, t_ok) = prepare_call(
            "rewind_ls",
            json!({"working_dir": wd, "timeout_s": MAX_TOOL_TIMEOUT_S}),
        )
        .unwrap();
        assert_eq!(t_ok, MAX_TOOL_TIMEOUT_S);

        for bad in [MAX_TOOL_TIMEOUT_S + 1, u64::MAX, 0] {
            let err = prepare_call("rewind_ls", json!({"working_dir": wd, "timeout_s": bad}))
                .unwrap_err();
            assert!(
                matches!(err, ToolDispatchError::InvalidParams(_)),
                "expected InvalidParams for timeout_s={bad}, got {err:?}"
            );
        }
    }
}
