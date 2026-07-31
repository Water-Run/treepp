# treepp 1.0.0 performance evidence

This directory records the reproducible release-gate comparison between the
pinned 0.5.0 baseline commit
`47f19fa110f6ba1d9671048a72d41fd281720e03` and the frozen 1.0.0 candidate
checkpoint `19cc33f45eda6a5583aaad36d9a2286bcfaf2e6b`.

Ordinary CI never launches timed benchmark processes. It validates the
checked-in schemas, samples, workload equivalence, statistics, gates, scanner
invariants, and artifact hashes. The PowerShell runner is the sole owner of
warmup and timed child processes.

## Reproduction

From the frozen candidate worktree:

```powershell
$Checkpoint = (git rev-parse HEAD).Trim()
$Digest = ./scripts/Get-TreeppBuildInputDigest.ps1 -RepositoryRoot $PWD

./scripts/benchmark-1.0.0.ps1 `
  -RepositoryRoot $PWD `
  -CandidateCheckpoint $Checkpoint `
  -BuildInputDigest $Digest `
  -EvidenceRoot ./docs/superpowers/evidence/1.0.0-performance
```

`-WhatIf` validates candidate provenance, clean build inputs, the digest,
target configuration, ordered cases, sample count, and evidence location
without creating worktrees, fixtures, builds, or artifacts.

The runner creates GUID-scoped temporary baseline and candidate worktrees with
separate Cargo target directories. It builds both revisions with their own
lockfiles, the installed stable Rust toolchain, the
`x86_64-pc-windows-msvc` target, and each revision's release profile.

## Build identity

The build-input digest covers tracked `HEAD` Git blobs for:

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
documentation, and evidence are intentionally excluded to prevent
self-reference.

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
expected-empty stderr, output SHA-256, and visible-node count.

Each implementation receives two untimed warmups and 20 timed samples per
case. A fixed alternating ABBA/BAAB schedule balances order effects.
PowerShell starts each executable directly, drains stdout and stderr to the
Windows null device, waits for that exact process, and records elapsed
nanoseconds and `Process.PeakWorkingSet64`.

The run is rejected if any case, implementation, iteration, or order slot is
missing or duplicated; if either side has unequal sample counts or workload
digests; or if elapsed time or peak working set is zero or an exit status is
nonzero.

The runner also executes:

- exact scanner invariants for hidden-node allocation, directory reads,
  `.gitignore` discovery, and single-pass visible statistics;
- five ConPTY repetitions proving the buffered 0.5.0 baseline observes no
  post-header sentinel while 1.0.0 observes it in every repetition;
- an explicit `portable_pty::win::conpty::ConPtySystem` backend check;
- startup-banner observations outside the core timing gates.

## Release gates

Gates are evaluated only after work equivalence succeeds:

| Case | Required result |
|---|---|
| `streaming_core` | Candidate median no more than 5% slower |
| `batch_t1` … `batch_t32` | Candidate median no more than 5% slower |
| `deep_disk_usage_level` | Median at least 15% faster, p95 peak working set at least 20% lower, hidden node constructions exactly 0 |
| `gitignore_dense` | Median at least 10% faster |
| Other cases | Observation only |

Median uses the exact midpoint rule for even sample counts. Peak working set
uses nearest-rank p95. Threshold comparisons use checked integer arithmetic
instead of floating-point rounding.

## Frozen-run result

The frozen run was accepted on 2026-07-31:

```text
candidate checkpoint: 19cc33f45eda6a5583aaad36d9a2286bcfaf2e6b
build-input digest:   b6c69c4196a7a85b9e2618998eafa550e841b9b9952882c872b7e13fc3bd1d81
baseline binary:      77e110cac620381fb64beb67e8c7df039d0d058b2fd97b52ba94077de311e4a3
candidate binary:     c159bd2db262bbc1acddebaf79475d484685fdb138277ef16e5839d7894316a6
candidate lockfile:   1f9b0e00c7ba0d6b98592059f9ec6d381a848c711fd05460288cac43d7ffc114
toolchain:             rustc 1.95.0 (59807616e 2026-04-14)
samples:               520 (20 per implementation/case)
warmups:               2 per implementation/case
ConPTY observations:   baseline 0/5; candidate 5/5
hidden nodes at /L:    0
overall gate result:   PASS
```

The candidate checkpoint above identifies the build-bearing pre-evidence
source. Its build-input digest and deterministic release binary remain the
authoritative identities after documentation and evidence are added.

Observed medians and nearest-rank p95 peak working sets:

| Case | Baseline median (ms) | Candidate median (ms) | Time change | Baseline p95 (MiB) | Candidate p95 (MiB) | Gate |
|---|---:|---:|---:|---:|---:|---|
| `streaming_core` | 47.378 | 47.393 | +0.0% | 4.54 | 4.68 | pass |
| `batch_t1` | 66.424 | 48.610 | -26.8% | 6.46 | 6.74 | pass |
| `batch_t2` | 49.563 | 38.416 | -22.5% | 6.70 | 6.91 | pass |
| `batch_t4` | 41.477 | 36.331 | -12.4% | 6.79 | 6.86 | pass |
| `batch_t8` | 37.975 | 29.962 | -21.1% | 7.06 | 7.79 | pass |
| `batch_t16` | 39.435 | 29.970 | -24.0% | 7.87 | 9.47 | pass |
| `batch_t32` | 24.175 | 23.348 | -3.4% | 8.25 | 12.11 | pass |
| `disk_usage` | 23.739 | 24.829 | +4.6% | 7.36 | 8.55 | observation |
| `deep_disk_usage_level` | 98.332 | 67.141 | -31.7% | 17.46 | 6.40 | pass |
| `gitignore_dense` | 81.413 | 38.701 | -52.5% | 7.05 | 7.36 | pass |
| `wide` | 274.411 | 277.115 | +1.0% | 7.70 | 10.64 | observation |
| `deep` | 25.204 | 26.537 | +5.3% | 4.34 | 4.23 | observation |
| `many_small_files` | 32.832 | 38.440 | +17.1% | 15.27 | 24.43 | observation |

These are fixture results from the recorded machine and environment, not
general hardware claims.

## Raw artifacts

The accepted run tracks exactly:

- `raw/samples.csv` — one row per timed sample;
- `raw/environment.json` — commits, build/binary/lockfile hashes, toolchain,
  machine state, workloads, scanner invariants, and ConPTY evidence;
- `raw/gate-report.json` — recomputable statistics and every gate decision;
- `raw/artifact-manifest.json` — SHA-256 of the other three files, never of
  itself.

The artifact manifest contains:

```text
environment.json: 2ead51d02de78140c07e25b80dad59c1d547857f424c093810dff347bf825dca
gate-report.json: 10cda6c6d1f82c06df15b86b98afed6a915cf6ed07c071afdc98d94f83a522ab
samples.csv:      21dc8d263d4ce3deece216ed2de1872ecff7b0b47335224e95dc2356e25ee8ac
```
