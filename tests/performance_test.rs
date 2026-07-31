//! Deterministic validation for externally collected 1.0.0 benchmark evidence.
//!
//! Normal tests never time or launch child processes. PowerShell owns every
//! timed process; this target validates raw samples, provenance, statistics,
//! artifact hashes, equal work, and release gates.

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::io::Read;
use std::path::Path;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const BASELINE_COMMIT: &str = "47f19fa110f6ba1d9671048a72d41fd281720e03";
const MIN_SAMPLES_PER_SIDE: usize = 20;
const ENVIRONMENT_SCHEMA: &str = "treepp.benchmark.environment.v1";
const GATE_REPORT_SCHEMA: &str = "treepp.benchmark.gates.v1";
const ARTIFACT_MANIFEST_SCHEMA: &str = "treepp.benchmark.artifacts.v1";
const CSV_HEADER: &str = "case,implementation,iteration,order_slot,elapsed_ns,peak_working_set_bytes,exit_code,workload_digest";
const REQUIRED_CASES: [&str; 13] = [
    "streaming_core",
    "batch_t1",
    "batch_t2",
    "batch_t4",
    "batch_t8",
    "batch_t16",
    "batch_t32",
    "disk_usage",
    "deep_disk_usage_level",
    "gitignore_dense",
    "wide",
    "deep",
    "many_small_files",
];
const REQUIRED_INVARIANT_TESTS: [&str; 4] = [
    "scan::batch::tests::disk_usage_depth_boundary_uses_no_hidden_nodes",
    "scan::reader::tests::directory_reader_reads_once_and_statuses_each_retained_entry_once",
    "scan::reader::tests::directory_reader_uses_only_exact_gitignore_name_independent_of_raw_order",
    "scan::batch::tests::batch_counts_visible_nodes_during_ordered_construction",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Implementation {
    Baseline,
    Candidate,
}

impl Implementation {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Baseline => "baseline",
            Self::Candidate => "candidate",
        }
    }

    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "baseline" => Ok(Self::Baseline),
            "candidate" => Ok(Self::Candidate),
            _ => Err(format!("unknown implementation '{value}'")),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct BenchmarkSample {
    case: String,
    implementation: String,
    iteration: u32,
    order_slot: u32,
    elapsed_ns: u128,
    peak_working_set_bytes: u64,
    exit_code: i32,
    workload_digest: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct WorkloadEvidence {
    case: String,
    arguments: Vec<String>,
    fixture_digest: String,
    workload_digest: String,
    baseline_output_digest: String,
    candidate_output_digest: String,
    baseline_visible_node_count: u64,
    candidate_visible_node_count: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct EnvironmentEvidence {
    schema: String,
    baseline_commit: String,
    candidate_checkpoint: String,
    build_input_digest: String,
    baseline_binary_sha256: String,
    candidate_binary_sha256: String,
    baseline_lockfile_sha256: String,
    candidate_lockfile_sha256: String,
    rustc: String,
    os: String,
    cpu: String,
    memory_bytes: u64,
    disk: String,
    antivirus: String,
    warmup_count: u32,
    sample_count_per_side: u32,
    portable_pty_version: String,
    conpty_backend: String,
    conpty_repetitions: u32,
    conpty_baseline_sentinel_observations: u32,
    conpty_candidate_sentinel_observations: u32,
    invariant_tests: Vec<String>,
    workloads: Vec<WorkloadEvidence>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct CaseGate {
    case: String,
    gate: String,
    baseline_median_ns: u128,
    candidate_median_ns: u128,
    baseline_p95_peak_working_set_bytes: u64,
    candidate_p95_peak_working_set_bytes: u64,
    passed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct GateReport {
    schema: String,
    passed: bool,
    candidate_hidden_node_constructions: u64,
    cases: Vec<CaseGate>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct ArtifactManifest {
    schema: String,
    artifacts: BTreeMap<String, String>,
}

fn median(samples: &[u128]) -> Result<u128, String> {
    if samples.is_empty() {
        return Err("median requires at least one sample".to_owned());
    }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let middle = sorted.len() / 2;
    if sorted.len() % 2 == 0 {
        let lower = sorted[middle - 1];
        let upper = sorted[middle];
        Ok(lower / 2 + upper / 2 + (lower % 2 + upper % 2) / 2)
    } else {
        Ok(sorted[middle])
    }
}

fn nearest_rank_p95(samples: &[u128]) -> Result<u128, String> {
    if samples.is_empty() {
        return Err("p95 requires at least one sample".to_owned());
    }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let rank = (95 * sorted.len()).div_ceil(100);
    Ok(sorted[rank - 1])
}

fn abba_schedule(rounds: usize) -> Vec<Implementation> {
    let mut schedule = Vec::with_capacity(rounds.saturating_mul(4));
    for round in 0..rounds {
        if round % 2 == 0 {
            schedule.extend([
                Implementation::Baseline,
                Implementation::Candidate,
                Implementation::Candidate,
                Implementation::Baseline,
            ]);
        } else {
            schedule.extend([
                Implementation::Candidate,
                Implementation::Baseline,
                Implementation::Baseline,
                Implementation::Candidate,
            ]);
        }
    }
    schedule
}

fn validate_lower_hex(value: &str, byte_count: usize, name: &str) -> Result<(), String> {
    if value.len() != byte_count.saturating_mul(2)
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(format!("{name} must be lowercase hexadecimal"));
    }
    Ok(())
}

fn group_samples(
    samples: &[BenchmarkSample],
) -> Result<BTreeMap<String, Vec<&BenchmarkSample>>, String> {
    let required = REQUIRED_CASES.into_iter().collect::<BTreeSet<_>>();
    let mut grouped: BTreeMap<String, Vec<&BenchmarkSample>> = BTreeMap::new();
    let mut keys = BTreeSet::new();

    for sample in samples {
        if !required.contains(sample.case.as_str()) {
            return Err(format!("unknown benchmark case '{}'", sample.case));
        }
        Implementation::parse(&sample.implementation)?;
        if sample.elapsed_ns == 0 {
            return Err(format!(
                "{} {} iteration {} has zero elapsed time",
                sample.case, sample.implementation, sample.iteration
            ));
        }
        if sample.peak_working_set_bytes == 0 {
            return Err(format!(
                "{} {} iteration {} has zero peak working set",
                sample.case, sample.implementation, sample.iteration
            ));
        }
        if sample.exit_code != 0 {
            return Err(format!(
                "{} {} iteration {} exited with {}",
                sample.case, sample.implementation, sample.iteration, sample.exit_code
            ));
        }
        validate_lower_hex(&sample.workload_digest, 32, "workload digest")?;
        let key = (
            sample.case.clone(),
            sample.implementation.clone(),
            sample.iteration,
            sample.order_slot,
        );
        if !keys.insert(key) {
            return Err(format!(
                "duplicate sample {} {} iteration {} order slot {}",
                sample.case, sample.implementation, sample.iteration, sample.order_slot
            ));
        }
        grouped.entry(sample.case.clone()).or_default().push(sample);
    }
    Ok(grouped)
}

fn validate_equal_workload(samples: &[BenchmarkSample]) -> Result<(), String> {
    let grouped = group_samples(samples)?;
    for case in REQUIRED_CASES {
        let case_samples = grouped
            .get(case)
            .ok_or_else(|| format!("missing samples for {case}"))?;
        let mut by_side = BTreeMap::new();
        for implementation in [Implementation::Baseline, Implementation::Candidate] {
            let mut side = case_samples
                .iter()
                .copied()
                .filter(|sample| sample.implementation == implementation.as_str())
                .collect::<Vec<_>>();
            side.sort_by_key(|sample| sample.iteration);
            if side.len() < MIN_SAMPLES_PER_SIDE {
                return Err(format!(
                    "{case} {} has {} samples; at least {MIN_SAMPLES_PER_SIDE} are required",
                    implementation.as_str(),
                    side.len()
                ));
            }
            let expected_iterations = (0..side.len() as u32).collect::<Vec<_>>();
            let actual_iterations = side
                .iter()
                .map(|sample| sample.iteration)
                .collect::<Vec<_>>();
            if actual_iterations != expected_iterations {
                return Err(format!(
                    "{case} {} iterations are not contiguous from zero",
                    implementation.as_str()
                ));
            }
            by_side.insert(implementation, side);
        }

        let baseline = by_side
            .get(&Implementation::Baseline)
            .expect("baseline side was inserted");
        let candidate = by_side
            .get(&Implementation::Candidate)
            .expect("candidate side was inserted");
        if baseline.len() != candidate.len() {
            return Err(format!(
                "{case} baseline/candidate sample counts differ: {} versus {}",
                baseline.len(),
                candidate.len()
            ));
        }
        if baseline.len() % 2 != 0 {
            return Err(format!(
                "{case} requires an even sample count for complete ABBA rounds"
            ));
        }

        let mut ordered = case_samples.clone();
        ordered.sort_by_key(|sample| sample.order_slot);
        let actual_slots = ordered
            .iter()
            .map(|sample| sample.order_slot)
            .collect::<Vec<_>>();
        let expected_slots = (0..ordered.len() as u32).collect::<Vec<_>>();
        if actual_slots != expected_slots {
            return Err(format!("{case} order slots are not contiguous from zero"));
        }
        let actual_schedule = ordered
            .iter()
            .map(|sample| Implementation::parse(&sample.implementation))
            .collect::<Result<Vec<_>, _>>()?;
        if actual_schedule != abba_schedule(baseline.len() / 2) {
            return Err(format!("{case} does not follow the fixed ABBA schedule"));
        }

        let workload_digests = case_samples
            .iter()
            .map(|sample| sample.workload_digest.as_str())
            .collect::<BTreeSet<_>>();
        if workload_digests.len() != 1 {
            return Err(format!("{case} baseline/candidate workload digests differ"));
        }
    }
    Ok(())
}

fn ratio_at_most(
    candidate: u128,
    baseline: u128,
    allowed_numerator: u128,
    allowed_denominator: u128,
) -> Result<bool, String> {
    let candidate = candidate
        .checked_mul(allowed_denominator)
        .ok_or_else(|| "candidate ratio multiplication overflowed".to_owned())?;
    let baseline = baseline
        .checked_mul(allowed_numerator)
        .ok_or_else(|| "baseline ratio multiplication overflowed".to_owned())?;
    Ok(candidate <= baseline)
}

fn case_gate_name(case: &str) -> &'static str {
    match case {
        "streaming_core" | "batch_t1" | "batch_t2" | "batch_t4" | "batch_t8" | "batch_t16"
        | "batch_t32" => "core_median_regression_max_5_percent",
        "deep_disk_usage_level" => "median_improvement_15_and_peak_improvement_20_percent",
        "gitignore_dense" => "median_improvement_10_percent",
        "disk_usage" | "wide" | "deep" | "many_small_files" => "observation_only",
        _ => "unknown",
    }
}

fn evaluate_release_gates(
    samples: &[BenchmarkSample],
    candidate_hidden_node_constructions: u64,
) -> Result<GateReport, String> {
    validate_equal_workload(samples)?;
    let grouped = group_samples(samples)?;
    let mut cases = Vec::new();

    for case in REQUIRED_CASES {
        let case_samples = grouped
            .get(case)
            .expect("required case was checked by equal-work validation");
        let side_metrics = |implementation: Implementation| -> Result<(u128, u64), String> {
            let side = case_samples
                .iter()
                .copied()
                .filter(|sample| sample.implementation == implementation.as_str())
                .collect::<Vec<_>>();
            let elapsed = side
                .iter()
                .map(|sample| sample.elapsed_ns)
                .collect::<Vec<_>>();
            let peak = side
                .iter()
                .map(|sample| u128::from(sample.peak_working_set_bytes))
                .collect::<Vec<_>>();
            let peak = nearest_rank_p95(&peak)?;
            Ok((
                median(&elapsed)?,
                u64::try_from(peak).map_err(|_| "p95 peak exceeds u64".to_owned())?,
            ))
        };
        let (baseline_median, baseline_peak) = side_metrics(Implementation::Baseline)?;
        let (candidate_median, candidate_peak) = side_metrics(Implementation::Candidate)?;
        let gate = case_gate_name(case);
        let passed = match gate {
            "core_median_regression_max_5_percent" => {
                ratio_at_most(candidate_median, baseline_median, 105, 100)?
            }
            "median_improvement_15_and_peak_improvement_20_percent" => {
                ratio_at_most(candidate_median, baseline_median, 85, 100)?
                    && ratio_at_most(
                        u128::from(candidate_peak),
                        u128::from(baseline_peak),
                        80,
                        100,
                    )?
                    && candidate_hidden_node_constructions == 0
            }
            "median_improvement_10_percent" => {
                ratio_at_most(candidate_median, baseline_median, 90, 100)?
            }
            "observation_only" => true,
            _ => return Err(format!("unknown release gate for {case}")),
        };
        cases.push(CaseGate {
            case: case.to_owned(),
            gate: gate.to_owned(),
            baseline_median_ns: baseline_median,
            candidate_median_ns: candidate_median,
            baseline_p95_peak_working_set_bytes: baseline_peak,
            candidate_p95_peak_working_set_bytes: candidate_peak,
            passed,
        });
    }
    let passed = candidate_hidden_node_constructions == 0
        && cases
            .iter()
            .filter(|case| case.gate != "observation_only")
            .all(|case| case.passed);
    Ok(GateReport {
        schema: GATE_REPORT_SCHEMA.to_owned(),
        passed,
        candidate_hidden_node_constructions,
        cases,
    })
}

fn validate_environment(
    environment: &EnvironmentEvidence,
    samples: &[BenchmarkSample],
) -> Result<(), String> {
    if environment.schema != ENVIRONMENT_SCHEMA {
        return Err(format!(
            "unsupported environment schema '{}'",
            environment.schema
        ));
    }
    if environment.baseline_commit != BASELINE_COMMIT {
        return Err(format!("baseline commit must be exactly {BASELINE_COMMIT}"));
    }
    validate_lower_hex(
        &environment.candidate_checkpoint,
        20,
        "candidate checkpoint",
    )?;
    validate_lower_hex(&environment.build_input_digest, 32, "build input digest")?;
    for (value, name) in [
        (
            environment.baseline_binary_sha256.as_str(),
            "baseline binary SHA-256",
        ),
        (
            environment.candidate_binary_sha256.as_str(),
            "candidate binary SHA-256",
        ),
        (
            environment.baseline_lockfile_sha256.as_str(),
            "baseline lockfile SHA-256",
        ),
        (
            environment.candidate_lockfile_sha256.as_str(),
            "candidate lockfile SHA-256",
        ),
    ] {
        validate_lower_hex(value, 32, name)?;
    }
    if environment.baseline_binary_sha256 == environment.candidate_binary_sha256 {
        return Err("baseline and candidate binary hashes must differ".to_owned());
    }
    if environment.warmup_count != 2 {
        return Err("warmup_count must be exactly 2".to_owned());
    }
    if environment.sample_count_per_side < MIN_SAMPLES_PER_SIDE as u32 {
        return Err(format!(
            "sample_count_per_side must be at least {MIN_SAMPLES_PER_SIDE}"
        ));
    }
    for (value, name) in [
        (environment.rustc.as_str(), "rustc"),
        (environment.os.as_str(), "os"),
        (environment.cpu.as_str(), "cpu"),
        (environment.disk.as_str(), "disk"),
        (environment.antivirus.as_str(), "antivirus"),
    ] {
        if value.trim().is_empty() {
            return Err(format!("{name} metadata must not be empty"));
        }
    }
    if environment.memory_bytes == 0 {
        return Err("memory_bytes must be greater than zero".to_owned());
    }
    if environment.portable_pty_version != "0.9.0"
        || environment.conpty_backend != "portable_pty::win::conpty::ConPtySystem"
        || environment.conpty_repetitions != 5
        || environment.conpty_baseline_sentinel_observations != 0
        || environment.conpty_candidate_sentinel_observations != environment.conpty_repetitions
    {
        return Err("ConPTY provenance or ordering evidence is incomplete".to_owned());
    }
    let expected_invariants = REQUIRED_INVARIANT_TESTS
        .into_iter()
        .collect::<BTreeSet<_>>();
    let actual_invariants = environment
        .invariant_tests
        .iter()
        .map(String::as_str)
        .collect::<BTreeSet<_>>();
    if actual_invariants != expected_invariants
        || actual_invariants.len() != environment.invariant_tests.len()
    {
        return Err("scanner invariant test evidence is incomplete".to_owned());
    }

    let required = REQUIRED_CASES.into_iter().collect::<BTreeSet<_>>();
    let actual = environment
        .workloads
        .iter()
        .map(|workload| workload.case.as_str())
        .collect::<BTreeSet<_>>();
    if actual != required || actual.len() != environment.workloads.len() {
        return Err(
            "environment workloads must contain every required case exactly once".to_owned(),
        );
    }
    for workload in &environment.workloads {
        if workload.arguments.is_empty() {
            return Err(format!("{} has no recorded arguments", workload.case));
        }
        for (value, name) in [
            (workload.fixture_digest.as_str(), "fixture digest"),
            (workload.workload_digest.as_str(), "workload digest"),
            (
                workload.baseline_output_digest.as_str(),
                "baseline output digest",
            ),
            (
                workload.candidate_output_digest.as_str(),
                "candidate output digest",
            ),
        ] {
            validate_lower_hex(value, 32, name)?;
        }
        if workload.baseline_output_digest != workload.candidate_output_digest {
            return Err(format!(
                "{} baseline/candidate output digests differ",
                workload.case
            ));
        }
        if workload.baseline_visible_node_count != workload.candidate_visible_node_count {
            return Err(format!(
                "{} baseline/candidate visible node counts differ",
                workload.case
            ));
        }
        if workload.baseline_visible_node_count == 0 {
            return Err(format!("{} visible node count is zero", workload.case));
        }
        let sample_digests = samples
            .iter()
            .filter(|sample| sample.case == workload.case)
            .map(|sample| sample.workload_digest.as_str())
            .collect::<BTreeSet<_>>();
        if sample_digests != BTreeSet::from([workload.workload_digest.as_str()]) {
            return Err(format!(
                "{} samples do not match the recorded workload digest",
                workload.case
            ));
        }
    }
    Ok(())
}

fn samples_to_csv(samples: &[BenchmarkSample]) -> String {
    let mut output = format!("{CSV_HEADER}\n");
    for sample in samples {
        output.push_str(&format!(
            "{},{},{},{},{},{},{},{}\n",
            sample.case,
            sample.implementation,
            sample.iteration,
            sample.order_slot,
            sample.elapsed_ns,
            sample.peak_working_set_bytes,
            sample.exit_code,
            sample.workload_digest,
        ));
    }
    output
}

fn parse_csv_field<T>(value: &str, line: usize, name: &str) -> Result<T, String>
where
    T: FromStr,
    T::Err: std::fmt::Display,
{
    value
        .parse()
        .map_err(|error| format!("CSV line {line} has invalid {name}: {error}"))
}

fn parse_samples_csv(text: &str) -> Result<Vec<BenchmarkSample>, String> {
    let mut lines = text.lines();
    let header = lines.next().ok_or_else(|| "CSV is empty".to_owned())?;
    if header != CSV_HEADER {
        return Err(format!("unexpected CSV header '{header}'"));
    }
    lines
        .enumerate()
        .map(|(index, line)| {
            let line_number = index + 2;
            let fields = line.split(',').collect::<Vec<_>>();
            if fields.len() != 8 {
                return Err(format!(
                    "CSV line {line_number} has {} fields; expected 8",
                    fields.len()
                ));
            }
            Ok(BenchmarkSample {
                case: fields[0].to_owned(),
                implementation: fields[1].to_owned(),
                iteration: parse_csv_field(fields[2], line_number, "iteration")?,
                order_slot: parse_csv_field(fields[3], line_number, "order_slot")?,
                elapsed_ns: parse_csv_field(fields[4], line_number, "elapsed_ns")?,
                peak_working_set_bytes: parse_csv_field(
                    fields[5],
                    line_number,
                    "peak_working_set_bytes",
                )?,
                exit_code: parse_csv_field(fields[6], line_number, "exit_code")?,
                workload_digest: fields[7].to_owned(),
            })
        })
        .collect()
}

fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file =
        fs::File::open(path).map_err(|error| format!("open '{}': {error}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1_024];
    loop {
        let count = file
            .read(&mut buffer)
            .map_err(|error| format!("read '{}': {error}", path.display()))?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn read_json<T>(path: &Path) -> Result<T, String>
where
    T: for<'de> Deserialize<'de>,
{
    let bytes = fs::read(path).map_err(|error| format!("read '{}': {error}", path.display()))?;
    serde_json::from_slice(&bytes).map_err(|error| format!("parse '{}': {error}", path.display()))
}

fn validate_canonical_text_files(paths: &[&Path]) -> Result<(), String> {
    for path in paths {
        let bytes =
            fs::read(path).map_err(|error| format!("read '{}': {error}", path.display()))?;
        if bytes.contains(&b'\r') {
            return Err(format!(
                "'{}' must use canonical LF line endings before hashing",
                path.display()
            ));
        }
    }
    Ok(())
}

fn validate_release_files(
    evidence_dir: &Path,
    baseline_bin: &Path,
    candidate_bin: &Path,
    candidate_checkpoint: &str,
    build_input_digest: &str,
) -> Result<(), String> {
    if !baseline_bin.is_file() {
        return Err(format!(
            "baseline binary does not exist: '{}'",
            baseline_bin.display()
        ));
    }
    if !candidate_bin.is_file() {
        return Err(format!(
            "candidate binary does not exist: '{}'",
            candidate_bin.display()
        ));
    }
    let raw = evidence_dir.join("raw");
    let samples_path = raw.join("samples.csv");
    let environment_path = raw.join("environment.json");
    let report_path = raw.join("gate-report.json");
    let manifest_path = raw.join("artifact-manifest.json");

    validate_canonical_text_files(&[
        &samples_path,
        &environment_path,
        &report_path,
        &manifest_path,
    ])?;

    let samples = parse_samples_csv(
        &fs::read_to_string(&samples_path)
            .map_err(|error| format!("read '{}': {error}", samples_path.display()))?,
    )?;
    validate_equal_workload(&samples)?;
    let environment: EnvironmentEvidence = read_json(&environment_path)?;
    validate_environment(&environment, &samples)?;
    if environment.candidate_checkpoint != candidate_checkpoint {
        return Err("candidate checkpoint does not match explicit input".to_owned());
    }
    if environment.build_input_digest != build_input_digest {
        return Err("build-input digest does not match explicit input".to_owned());
    }
    if sha256_file(baseline_bin)? != environment.baseline_binary_sha256 {
        return Err("baseline binary hash does not match environment metadata".to_owned());
    }
    if sha256_file(candidate_bin)? != environment.candidate_binary_sha256 {
        return Err("candidate binary hash does not match environment metadata".to_owned());
    }

    let expected_report =
        evaluate_release_gates(&samples, 0).map_err(|error| format!("evaluate gates: {error}"))?;
    let actual_report: GateReport = read_json(&report_path)?;
    if actual_report != expected_report {
        return Err("gate-report.json does not match recomputed statistics".to_owned());
    }
    if !actual_report.passed {
        return Err("one or more release performance gates failed".to_owned());
    }

    let manifest: ArtifactManifest = read_json(&manifest_path)?;
    if manifest.schema != ARTIFACT_MANIFEST_SCHEMA {
        return Err(format!(
            "unsupported artifact manifest schema '{}'",
            manifest.schema
        ));
    }
    let expected_names = ["environment.json", "gate-report.json", "samples.csv"]
        .into_iter()
        .collect::<BTreeSet<_>>();
    let actual_names = manifest
        .artifacts
        .keys()
        .map(String::as_str)
        .collect::<BTreeSet<_>>();
    if actual_names != expected_names {
        return Err("artifact manifest must hash exactly the other three raw artifacts".to_owned());
    }
    for (name, digest) in &manifest.artifacts {
        validate_lower_hex(digest, 32, "artifact SHA-256")?;
        if sha256_file(&raw.join(name))? != *digest {
            return Err(format!("artifact hash mismatch for {name}"));
        }
    }
    Ok(())
}

fn valid_samples() -> Vec<BenchmarkSample> {
    let schedule = abba_schedule(MIN_SAMPLES_PER_SIDE / 2);
    let mut samples = Vec::new();
    for case in REQUIRED_CASES {
        let mut iterations = BTreeMap::from([
            (Implementation::Baseline, 0_u32),
            (Implementation::Candidate, 0_u32),
        ]);
        for (order_slot, implementation) in schedule.iter().copied().enumerate() {
            let iteration = iterations
                .get_mut(&implementation)
                .expect("both implementations have counters");
            let (elapsed_ns, peak) = match (case_gate_name(case), implementation) {
                ("core_median_regression_max_5_percent", Implementation::Baseline) => {
                    (100_u128, 1_000_u64)
                }
                ("core_median_regression_max_5_percent", Implementation::Candidate) => (105, 1_000),
                (
                    "median_improvement_15_and_peak_improvement_20_percent",
                    Implementation::Baseline,
                ) => (100, 1_000),
                (
                    "median_improvement_15_and_peak_improvement_20_percent",
                    Implementation::Candidate,
                ) => (85, 800),
                ("median_improvement_10_percent", Implementation::Baseline) => (100, 1_000),
                ("median_improvement_10_percent", Implementation::Candidate) => (90, 1_000),
                ("observation_only", _) => (100, 1_000),
                _ => unreachable!("all release cases have a gate"),
            };
            samples.push(BenchmarkSample {
                case: case.to_owned(),
                implementation: implementation.as_str().to_owned(),
                iteration: *iteration,
                order_slot: order_slot as u32,
                elapsed_ns,
                peak_working_set_bytes: peak,
                exit_code: 0,
                workload_digest: "a".repeat(64),
            });
            *iteration += 1;
        }
    }
    samples
}

fn valid_environment(baseline_hash: &str, candidate_hash: &str) -> EnvironmentEvidence {
    EnvironmentEvidence {
        schema: ENVIRONMENT_SCHEMA.to_owned(),
        baseline_commit: BASELINE_COMMIT.to_owned(),
        candidate_checkpoint: "1".repeat(40),
        build_input_digest: "2".repeat(64),
        baseline_binary_sha256: baseline_hash.to_owned(),
        candidate_binary_sha256: candidate_hash.to_owned(),
        baseline_lockfile_sha256: "3".repeat(64),
        candidate_lockfile_sha256: "4".repeat(64),
        rustc: "rustc 1.95.0 (mock)".to_owned(),
        os: "Windows test fixture".to_owned(),
        cpu: "test CPU".to_owned(),
        memory_bytes: 16 * 1024 * 1024,
        disk: "test disk".to_owned(),
        antivirus: "recorded test state".to_owned(),
        warmup_count: 2,
        sample_count_per_side: MIN_SAMPLES_PER_SIDE as u32,
        portable_pty_version: "0.9.0".to_owned(),
        conpty_backend: "portable_pty::win::conpty::ConPtySystem".to_owned(),
        conpty_repetitions: 5,
        conpty_baseline_sentinel_observations: 0,
        conpty_candidate_sentinel_observations: 5,
        invariant_tests: REQUIRED_INVARIANT_TESTS
            .into_iter()
            .map(str::to_owned)
            .collect(),
        workloads: REQUIRED_CASES
            .into_iter()
            .map(|case| WorkloadEvidence {
                case: case.to_owned(),
                arguments: vec!["/NB".to_owned(), "/NAE".to_owned()],
                fixture_digest: "5".repeat(64),
                workload_digest: "a".repeat(64),
                baseline_output_digest: "6".repeat(64),
                candidate_output_digest: "6".repeat(64),
                baseline_visible_node_count: 42,
                candidate_visible_node_count: 42,
            })
            .collect(),
    }
}

#[test]
fn sample_serde_and_csv_round_trip_preserve_the_exact_evidence_shape() {
    let samples = valid_samples();
    let json = serde_json::to_vec(&samples).expect("serialize samples");
    assert_eq!(
        serde_json::from_slice::<Vec<BenchmarkSample>>(&json).expect("deserialize samples"),
        samples
    );
    let csv = samples_to_csv(&samples);
    assert_eq!(csv.lines().next(), Some(CSV_HEADER));
    assert_eq!(parse_samples_csv(&csv).expect("parse CSV"), samples);
}

#[test]
fn median_and_nearest_rank_p95_cover_empty_odd_even_and_rank_boundaries() {
    assert_eq!(
        median(&[]),
        Err("median requires at least one sample".to_owned())
    );
    assert_eq!(median(&[9]), Ok(9));
    assert_eq!(median(&[9, 1, 5]), Ok(5));
    assert_eq!(median(&[10, 2, 8, 4]), Ok(6));
    assert_eq!(
        nearest_rank_p95(&[]),
        Err("p95 requires at least one sample".to_owned())
    );
    assert_eq!(nearest_rank_p95(&[7]), Ok(7));
    assert_eq!(
        nearest_rank_p95(&(1_u128..=20).rev().collect::<Vec<_>>()),
        Ok(19)
    );
    assert_eq!(
        nearest_rank_p95(&(1_u128..=21).rev().collect::<Vec<_>>()),
        Ok(20)
    );
}

#[test]
fn abba_schedule_is_balanced_and_alternates_positional_assignment() {
    let schedule = abba_schedule(10);
    assert_eq!(
        &schedule[..8],
        &[
            Implementation::Baseline,
            Implementation::Candidate,
            Implementation::Candidate,
            Implementation::Baseline,
            Implementation::Candidate,
            Implementation::Baseline,
            Implementation::Baseline,
            Implementation::Candidate,
        ]
    );
    assert_eq!(schedule.len(), 40);
    assert_eq!(
        schedule
            .iter()
            .filter(|implementation| **implementation == Implementation::Baseline)
            .count(),
        20
    );
    assert_eq!(
        schedule
            .iter()
            .filter(|implementation| **implementation == Implementation::Candidate)
            .count(),
        20
    );
}

#[test]
fn exactly_twenty_samples_per_side_with_fixed_abba_order_are_valid() {
    let samples = valid_samples();
    validate_equal_workload(&samples).expect("valid evidence should pass");
    for case in REQUIRED_CASES {
        for implementation in ["baseline", "candidate"] {
            assert_eq!(
                samples
                    .iter()
                    .filter(|sample| {
                        sample.case == case && sample.implementation == implementation
                    })
                    .count(),
                MIN_SAMPLES_PER_SIDE
            );
        }
    }
}

#[test]
fn sample_validation_rejects_missing_short_duplicate_gap_and_unknown_side() {
    let valid = valid_samples();
    let missing = valid
        .iter()
        .filter(|sample| sample.case != "streaming_core")
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(
        validate_equal_workload(&missing),
        Err("missing samples for streaming_core".to_owned())
    );

    let short = valid
        .iter()
        .filter(|sample| {
            !(sample.case == "streaming_core"
                && sample.implementation == "candidate"
                && sample.iteration == 19)
        })
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(
        validate_equal_workload(&short),
        Err("streaming_core candidate has 19 samples; at least 20 are required".to_owned())
    );

    let mut duplicate = valid.clone();
    duplicate.push(valid[0].clone());
    assert_eq!(
        validate_equal_workload(&duplicate),
        Err("duplicate sample streaming_core baseline iteration 0 order slot 0".to_owned())
    );

    let mut gap = valid.clone();
    gap.iter_mut()
        .find(|sample| {
            sample.case == "streaming_core"
                && sample.implementation == "candidate"
                && sample.iteration == 19
        })
        .expect("candidate iteration 19")
        .iteration = 20;
    assert_eq!(
        validate_equal_workload(&gap),
        Err("streaming_core candidate iterations are not contiguous from zero".to_owned())
    );

    let mut unknown = valid;
    unknown[0].implementation = "native".to_owned();
    assert_eq!(
        validate_equal_workload(&unknown),
        Err("unknown implementation 'native'".to_owned())
    );
}

#[test]
fn sample_validation_rejects_zero_peak_nonzero_exit_and_unequal_workload() {
    let mut zero_peak = valid_samples();
    zero_peak[0].peak_working_set_bytes = 0;
    assert_eq!(
        validate_equal_workload(&zero_peak),
        Err("streaming_core baseline iteration 0 has zero peak working set".to_owned())
    );

    let mut failed = valid_samples();
    failed[0].exit_code = 3;
    assert_eq!(
        validate_equal_workload(&failed),
        Err("streaming_core baseline iteration 0 exited with 3".to_owned())
    );

    let mut digest = valid_samples();
    digest
        .iter_mut()
        .find(|sample| {
            sample.case == "batch_t8"
                && sample.implementation == "candidate"
                && sample.iteration == 0
        })
        .expect("candidate digest mutation")
        .workload_digest = "b".repeat(64);
    assert_eq!(
        validate_equal_workload(&digest),
        Err("batch_t8 baseline/candidate workload digests differ".to_owned())
    );
}

fn gate_boundary_samples(case: &str, baseline: u128, candidate: u128) -> Vec<BenchmarkSample> {
    let mut samples = valid_samples();
    for sample in &mut samples {
        if sample.case == case {
            sample.elapsed_ns = if sample.implementation == "baseline" {
                baseline
            } else {
                candidate
            };
        }
    }
    samples
}

#[test]
fn every_timing_threshold_accepts_exact_and_one_unit_pass_then_rejects_one_unit_fail() {
    for (case, exact, one_unit_pass, one_unit_fail) in [
        ("streaming_core", 105, 104, 106),
        ("batch_t8", 105, 104, 106),
        ("deep_disk_usage_level", 85, 84, 86),
        ("gitignore_dense", 90, 89, 91),
    ] {
        assert!(
            evaluate_release_gates(&gate_boundary_samples(case, 100, exact), 0)
                .expect("exact boundary report")
                .cases
                .iter()
                .find(|gate| gate.case == case)
                .expect("case gate")
                .passed,
            "{case}: exact boundary"
        );
        assert!(
            evaluate_release_gates(&gate_boundary_samples(case, 100, one_unit_pass), 0)
                .expect("one-unit pass report")
                .cases
                .iter()
                .find(|gate| gate.case == case)
                .expect("case gate")
                .passed,
            "{case}: one-unit pass"
        );
        assert!(
            !evaluate_release_gates(&gate_boundary_samples(case, 100, one_unit_fail), 0)
                .expect("one-unit failure report")
                .cases
                .iter()
                .find(|gate| gate.case == case)
                .expect("case gate")
                .passed,
            "{case}: one-unit failure"
        );
    }
}

#[test]
fn deep_peak_and_hidden_allocation_gates_accept_exact_then_reject_one_unit() {
    let exact = evaluate_release_gates(&valid_samples(), 0).expect("exact deep gates");
    assert!(exact.passed);
    let mut peak_failure = valid_samples();
    for sample in &mut peak_failure {
        if sample.case == "deep_disk_usage_level" && sample.implementation == "candidate" {
            sample.peak_working_set_bytes = 801;
        }
    }
    let peak_failure =
        evaluate_release_gates(&peak_failure, 0).expect("evaluate peak failure evidence");
    assert!(!peak_failure.passed);
    assert!(
        !peak_failure
            .cases
            .iter()
            .find(|gate| gate.case == "deep_disk_usage_level")
            .expect("deep gate")
            .passed
    );
    assert!(
        !evaluate_release_gates(&valid_samples(), 1)
            .expect("evaluate hidden-allocation failure")
            .passed
    );
}

#[test]
fn environment_rejects_output_digest_and_visible_count_mismatches() {
    let samples = valid_samples();
    let mut environment = valid_environment(&"7".repeat(64), &"8".repeat(64));
    environment.workloads[0].candidate_output_digest = "9".repeat(64);
    assert_eq!(
        validate_environment(&environment, &samples),
        Err("streaming_core baseline/candidate output digests differ".to_owned())
    );

    let mut environment = valid_environment(&"7".repeat(64), &"8".repeat(64));
    environment.workloads[0].candidate_visible_node_count += 1;
    assert_eq!(
        validate_environment(&environment, &samples),
        Err("streaming_core baseline/candidate visible node counts differ".to_owned())
    );
}

#[test]
fn complete_raw_artifact_set_is_recomputed_and_validated() {
    let fixture = tempfile::tempdir().expect("create raw-evidence fixture");
    let evidence_dir = fixture.path().join("evidence");
    let raw = evidence_dir.join("raw");
    fs::create_dir_all(&raw).expect("create raw-evidence directory");
    let baseline = fixture.path().join("baseline.exe");
    let candidate = fixture.path().join("candidate.exe");
    fs::write(&baseline, b"baseline binary").expect("write baseline fixture");
    fs::write(&candidate, b"candidate binary").expect("write candidate fixture");
    let samples = valid_samples();
    let environment = valid_environment(
        &sha256_file(&baseline).expect("hash baseline"),
        &sha256_file(&candidate).expect("hash candidate"),
    );
    let report = evaluate_release_gates(&samples, 0).expect("evaluate valid gates");
    fs::write(raw.join("samples.csv"), samples_to_csv(&samples)).expect("write samples");
    fs::write(
        raw.join("environment.json"),
        serde_json::to_vec_pretty(&environment).expect("serialize environment"),
    )
    .expect("write environment");
    fs::write(
        raw.join("gate-report.json"),
        serde_json::to_vec_pretty(&report).expect("serialize report"),
    )
    .expect("write report");
    let manifest = ArtifactManifest {
        schema: ARTIFACT_MANIFEST_SCHEMA.to_owned(),
        artifacts: ["environment.json", "gate-report.json", "samples.csv"]
            .into_iter()
            .map(|name| {
                (
                    name.to_owned(),
                    sha256_file(&raw.join(name)).expect("hash raw artifact"),
                )
            })
            .collect(),
    };
    fs::write(
        raw.join("artifact-manifest.json"),
        serde_json::to_vec_pretty(&manifest).expect("serialize manifest"),
    )
    .expect("write manifest");

    validate_release_files(
        &evidence_dir,
        &baseline,
        &candidate,
        &environment.candidate_checkpoint,
        &environment.build_input_digest,
    )
    .expect("complete raw evidence should validate");
}

#[test]
fn checked_in_1_0_0_release_evidence_is_complete_and_self_consistent() {
    const CANDIDATE_CHECKPOINT: &str = "19cc33f45eda6a5583aaad36d9a2286bcfaf2e6b";
    const BUILD_INPUT_DIGEST: &str =
        "b6c69c4196a7a85b9e2618998eafa550e841b9b9952882c872b7e13fc3bd1d81";
    const CANDIDATE_BINARY_SHA256: &str =
        "c159bd2db262bbc1acddebaf79475d484685fdb138277ef16e5839d7894316a6";

    let raw = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("docs/superpowers/evidence/1.0.0-performance/raw");
    let samples_path = raw.join("samples.csv");
    let environment_path = raw.join("environment.json");
    let report_path = raw.join("gate-report.json");
    let manifest_path = raw.join("artifact-manifest.json");
    validate_canonical_text_files(&[
        &samples_path,
        &environment_path,
        &report_path,
        &manifest_path,
    ])
    .expect("checked-in evidence must have canonical line endings");

    let samples = parse_samples_csv(
        &fs::read_to_string(&samples_path).expect("read checked-in benchmark samples"),
    )
    .expect("checked-in samples must parse");
    validate_equal_workload(&samples).expect("checked-in samples must perform equal work");
    assert_eq!(
        samples.len(),
        REQUIRED_CASES.len() * MIN_SAMPLES_PER_SIDE * 2
    );

    let environment: EnvironmentEvidence =
        read_json(&environment_path).expect("read checked-in environment");
    validate_environment(&environment, &samples)
        .expect("checked-in environment must match every sample and workload");
    assert_eq!(environment.candidate_checkpoint, CANDIDATE_CHECKPOINT);
    assert_eq!(environment.build_input_digest, BUILD_INPUT_DIGEST);
    assert_eq!(environment.candidate_binary_sha256, CANDIDATE_BINARY_SHA256);

    let actual_report: GateReport = read_json(&report_path).expect("read checked-in gate report");
    let expected_report =
        evaluate_release_gates(&samples, actual_report.candidate_hidden_node_constructions)
            .expect("recompute checked-in release gates");
    assert_eq!(actual_report, expected_report);
    assert!(
        actual_report.passed,
        "every checked-in release gate must pass"
    );

    let manifest: ArtifactManifest =
        read_json(&manifest_path).expect("read checked-in artifact manifest");
    assert_eq!(manifest.schema, ARTIFACT_MANIFEST_SCHEMA);
    let expected_names = ["environment.json", "gate-report.json", "samples.csv"]
        .into_iter()
        .collect::<BTreeSet<_>>();
    assert_eq!(
        manifest
            .artifacts
            .keys()
            .map(String::as_str)
            .collect::<BTreeSet<_>>(),
        expected_names
    );
    for (name, digest) in manifest.artifacts {
        validate_lower_hex(&digest, 32, "artifact SHA-256").expect("manifest digest must be valid");
        assert_eq!(
            sha256_file(&raw.join(&name)).expect("hash checked-in raw artifact"),
            digest,
            "artifact hash mismatch for {name}"
        );
    }
}

#[test]
#[ignore = "manual 1.0.0 release evidence; validates files and never launches timed samples"]
fn validate_release_evidence() {
    let baseline_bin = env::var_os("TREEPP_BASELINE_BIN")
        .expect("TREEPP_BASELINE_BIN must identify the pinned baseline binary");
    let candidate_bin = env::var_os("TREEPP_CANDIDATE_BIN")
        .expect("TREEPP_CANDIDATE_BIN must identify the frozen candidate binary");
    let evidence_dir = env::var_os("TREEPP_EVIDENCE_DIR")
        .expect("TREEPP_EVIDENCE_DIR must identify the requested evidence root");
    let baseline_commit = env::var("TREEPP_BASELINE_COMMIT")
        .expect("TREEPP_BASELINE_COMMIT must be supplied explicitly");
    let candidate_checkpoint = env::var("TREEPP_CANDIDATE_CHECKPOINT")
        .expect("TREEPP_CANDIDATE_CHECKPOINT must be supplied explicitly");
    let build_input_digest = env::var("TREEPP_BUILD_INPUT_DIGEST")
        .expect("TREEPP_BUILD_INPUT_DIGEST must be supplied explicitly");
    assert_eq!(
        baseline_commit, BASELINE_COMMIT,
        "baseline commit must be the pinned 0.5.0 commit"
    );
    validate_release_files(
        Path::new(&evidence_dir),
        Path::new(&baseline_bin),
        Path::new(&candidate_bin),
        &candidate_checkpoint,
        &build_input_digest,
    )
    .expect("release benchmark evidence must satisfy every invariant and gate");
}
