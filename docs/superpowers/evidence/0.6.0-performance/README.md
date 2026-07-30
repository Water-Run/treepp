# treepp 0.6.0 performance evidence

This directory records the reproducible release-gate comparison between the
pinned 0.5.0 baseline commit
`47f19fa110f6ba1d9671048a72d41fd281720e03` and one frozen 0.6.0 candidate
checkpoint.

Timing evidence is not collected by ordinary CI. Normal tests validate the
statistics, schemas, rejection rules, threshold boundaries, and scanner
invariants without launching timed child processes. The manual PowerShell
runner is the sole owner of all warmup and timed processes.

## Reproduction

From the frozen candidate worktree:

```powershell
$Checkpoint = (git rev-parse HEAD).Trim()
$Digest = ./scripts/Get-TreeppBuildInputDigest.ps1 -RepositoryRoot $PWD

./scripts/benchmark-0.6.0.ps1 `
  -RepositoryRoot $PWD `
  -CandidateCheckpoint $Checkpoint `
  -BuildInputDigest $Digest `
  -EvidenceRoot ./docs/superpowers/evidence/0.6.0-performance
```

`-WhatIf` validates candidate provenance, clean build inputs, the digest, target
configuration, ordered case list, sample count, and evidence location without
creating worktrees, fixtures, builds, or artifacts.

The runner creates GUID-scoped temporary baseline/candidate worktrees and
separate Cargo target directories. It builds both revisions with their own
lockfiles, the same installed stable Rust toolchain, the
`x86_64-pc-windows-msvc` target, and the release profiles present at each
revision. Rust 1.85 compatibility is verified separately because the pinned
0.5.0 source uses syntax accepted by the current stable compiler but not by
1.85.

## Build identity

The candidate checkpoint identifies the pre-squash source subject. Its
build-input digest covers the tracked `HEAD` Git blobs for:

```text
Cargo.toml
Cargo.lock
src/**
.cargo/**
build.rs                 # when present
rust-toolchain*          # when present
```

Reading Git blobs makes the digest independent of checkout newline conversion.
Paths are normalized to `/`, rejected if they contain a newline, sorted by the
ordinal order of their UTF-8 bytes, and represented as:

```text
<lowercase file SHA-256><two spaces><normalized path><LF>
```

The digest is SHA-256 of the complete UTF-8-without-BOM manifest. Tests,
documentation, and evidence are intentionally excluded to avoid
self-reference. After the required soft squash, the digest and final binary
SHA-256 must still equal the recorded candidate values.

## Workloads and collection

The 13 ordered cases are:

```text
streaming_core
batch_t1
batch_t2
batch_t4
batch_t8
batch_t16
batch_t32
disk_usage
deep_disk_usage_level
gitignore_dense
wide
deep
many_small_files
```

Every compatibility workload uses `/NB /NAE`. Before timing, baseline and
candidate must have equal fixture/workload digests, arguments, exit code,
empty expected stderr, output SHA-256, and visible-node count.

Each implementation receives two untimed warmups and 20 timed samples per
case. A fixed alternating ABBA/BAAB schedule balances order effects.
PowerShell starts the actual executable directly, drains stdout and stderr to
the Windows null device, waits for that exact process, and records elapsed
nanoseconds and `Process.PeakWorkingSet64`.

The run is invalid if any required case, implementation, iteration, or order
slot is missing or duplicated; if either side has unequal sample counts or
workload digests; or if elapsed time/peak working set is zero or an exit status
is nonzero.

The runner also executes:

- exact scanner invariants for hidden-node allocation, directory reads,
  `.gitignore` discovery, and single-pass visible statistics;
- five ConPTY ordering repetitions proving the 0.5.0 buffered baseline omits a
  post-header sentinel while 0.6.0 observes it;
- an explicit backend check for
  `portable_pty::win::conpty::ConPtySystem` using `portable-pty` 0.9.0
  (MIT, edition 2018, builds at treepp's Rust 1.85 MSRV);
- startup banner observations kept outside the core timing gates.

## Release gates

Gates are evaluated only after work equivalence succeeds:

| Case | Required result |
|---|---|
| `streaming_core` | Candidate median no more than 5% slower |
| `batch_t1` … `batch_t32` | Candidate median no more than 5% slower |
| `deep_disk_usage_level` | Median at least 15% faster, p95 peak working set at least 20% lower, hidden node constructions exactly 0 |
| `gitignore_dense` | Median at least 10% faster |
| Other cases | Observation only |

Median uses the exact midpoint rule for even samples. Peak working set uses
nearest-rank p95. Threshold comparisons use checked integer arithmetic rather
than floating-point rounding.

## Raw artifacts

The frozen run creates and tracks exactly:

- `raw/samples.csv` — one row per timed sample;
- `raw/environment.json` — commits, build/binary/lockfile hashes, toolchain,
  machine state, workloads, scanner invariants, and ConPTY evidence;
- `raw/gate-report.json` — statistics and every gate decision;
- `raw/artifact-manifest.json` — SHA-256 of the other three files, never of
  itself.

`tests/performance_test.rs::validate_release_evidence` reads these files only
after all six explicit `TREEPP_*` inputs are supplied. It never launches a
timed process.

## Frozen-run result

The frozen run was accepted on 2026-07-31:

```text
candidate checkpoint: edf8fd7658f5291190db9e38f40bf45605c76c84
build-input digest:   8fc4938365df3208e2f8369b8ddc04e2aa15a7790884cf59bcb3ae7bce93ea03
baseline binary:      30cfe2a3f34ef3f743ae2308abf9e4636a11ee88026667db56e97e00c3ff83d4
candidate binary:     1e8ba81ab5fcc95408e0224351467de95bcf5eb0b9d887cf2e8428f8a2d98fa2
toolchain:             rustc 1.95.0 (59807616e 2026-04-14)
samples:               520 (20 per implementation/case)
warmups:               2 per implementation/case
ConPTY observations:   baseline 0/5; candidate 5/5
hidden nodes at /L:    0
overall gate result:   PASS
```

Observed medians and nearest-rank p95 peak working sets:

| Case | Baseline median (ms) | Candidate median (ms) | Candidate / baseline | Baseline p95 (MiB) | Candidate p95 (MiB) | Gate |
|---|---:|---:|---:|---:|---:|---|
| `streaming_core` | 45.619 | 46.899 | 1.028 | 4.52 | 4.72 | pass |
| `batch_t1` | 63.032 | 47.130 | 0.748 | 6.29 | 6.63 | pass |
| `batch_t2` | 49.015 | 37.691 | 0.769 | 6.81 | 7.10 | pass |
| `batch_t4` | 41.149 | 32.132 | 0.781 | 6.78 | 7.29 | pass |
| `batch_t8` | 23.992 | 23.366 | 0.974 | 7.18 | 8.24 | pass |
| `batch_t16` | 23.443 | 23.280 | 0.993 | 8.55 | 10.23 | pass |
| `batch_t32` | 23.891 | 24.258 | 1.015 | 9.79 | 12.00 | pass |
| `disk_usage` | 24.137 | 24.697 | 1.023 | 7.84 | 8.64 | observation |
| `deep_disk_usage_level` | 99.776 | 68.003 | 0.682 | 17.55 | 6.40 | pass |
| `gitignore_dense` | 41.278 | 26.227 | 0.635 | 7.24 | 8.29 | pass |
| `wide` | 111.908 | 113.816 | 1.017 | 7.69 | 10.64 | observation |
| `deep` | 20.325 | 20.170 | 0.992 | 4.87 | 4.50 | observation |
| `many_small_files` | 32.331 | 36.879 | 1.141 | 15.24 | 24.50 | observation |

These are fixture results from the recorded machine and environment, not
general hardware claims. The accepted raw rows, environment, exact gate
decisions, and self-checking artifact hashes are committed under `raw/`.
