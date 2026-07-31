# `tree++`: A Much Better Windows `tree` Command

*[中文](./README-zh.md)*

`tree++` is a Windows-only replacement for the built-in `tree.com`. It keeps
the familiar CMD options and text layout while adding filtering, metadata,
bounded traversal, parallel batch scanning, and machine-readable output.

Highlights in 1.0.0:

- Streaming text output is the default; batch mode builds a complete in-memory
  result and enables parallel traversal, directory disk usage, and structured
  formats.
- JSON, YAML, and TOML share one recursive `treepp.pretty.v2` schema.
- Recoverable scan failures follow an explicit `warn`, `strict`, or `ignore`
  policy. The default is `warn`.
- File output is written transactionally through a same-directory temporary
  file. The destination and its temporary file are excluded from the scan.
- The optional native banner is fetched once from `%SystemRoot%\System32\tree.com`,
  decoded with the active Windows OEM code page, and never creates probe files
  or directories.
- The built-in developer-directory exclusion preset is opt-in with `/AE`; the
  default traversal does not hide `build`, `node_modules`, `target`, or similar
  directories.

The portable process-level compatibility matrix covers `/A` and `/A /F` on
ordinary visible entries, comparing the complete text document with `tree.com`.
The only normalizations are CRLF versus LF and the volatile volume-serial
token. Native extended connector bytes depend on the inherited console output
code page and can degrade when redirected, so default Unicode output is instead
held to exact UTF-8 layout goldens with the native four-column widths. Extended
metadata, filtering, reports, structured output, and other `tree++` features
have their own contracts and are not claimed to be native `tree.com` output.

`tree++` is implemented in Rust and is open-sourced on
[GitHub](https://github.com/Water-Run/treepp).

## Installation

Download `treepp-v1.0.0-windows-x64.zip` from
[Releases](https://github.com/Water-Run/treepp/releases), extract it, and add
the directory containing `treepp.exe` to `PATH`.

Open Windows Terminal and run:

```powershell
treepp /v
```

You should see output like:

```plaintext
treepp 1.0.0
```

Installation is now complete.

After that, you can use it the same way as the normal Windows `tree` command:

```powershell
treepp /f
```

These fixture-based examples are also executed by the documentation contract
test:

<!-- treepp-tested-examples:start -->
```powershell
treepp <PATH> /F /NB
treepp <PATH> /B /F /NB --format json
```
<!-- treepp-tested-examples:end -->

## Quick Reference

| Equivalent forms | Description |
|---|---|
| `--help` `-h` `/?` | Show help |
| `--version` `-v` `/V` | Show version |
| `--files` `-f` `/F` | Show files |
| `--full-path` `-p` `/FP` | Show full paths |
| `--size` `-s` `/S` | Show byte sizes |
| `--human-readable` `-H` `/HR` | Show human-readable sizes |
| `--date` `-d` `/DT` | Show modification times |
| `--disk-usage` `-u` `/DU` | Show cumulative directory sizes; requires `/B` |
| `--ascii` `-a` `/A` | Use native-style ASCII connectors |
| `--no-indent` `-i` `/NI` | Omit connector glyphs |
| `--reverse` `-r` `/R` | Reverse the deterministic sort order |
| `--level` `-L` `/L <N>` | Limit visible recursion depth; `0` shows only the root |
| `--include` `-m` `/M <GLOB>` | Include matching files; repeatable |
| `--exclude` `-I` `/X <GLOB>` | Exclude matching entry names; repeatable |
| `--gitignore` `-g` `/G` | Respect `.gitignore` |
| `--auto-exclude` `/AE` | Enable the developer-directory exclusion preset |
| `--no-auto-exclude` `/NAE` | Explicitly keep the default preset disabled |
| `--all` `-k` `/AL` | Show entries with the Windows hidden attribute |
| `--report` `-e` `/RP` | Show visible directory/file counts and elapsed time |
| `--no-win-banner` `-N` `/NB` | Skip the native Windows banner |
| `--silent` `-l` `/SI` | Suppress stdout; requires a real output file |
| `--output` `-o` `/O <FILE\|->` | Write to a file, or use `-` for stdout |
| `--format` `/FMT <FORMAT>` | Select `text`, `json`, `yaml`, or `toml` |
| `--errors` `-E` `/ERR <POLICY>` | Select `warn`, `strict`, or `ignore` |
| `--batch` `-b` `/B` | Enable batch mode |
| `--thread` `-t` `/T <N>` | Batch threads; default is `min(logical CPUs, 8)` |

Use `--` to stop option parsing when a path begins with `-` or `/`:

```powershell
treepp /F -- -switch-like-directory
```

## Verified Release Evidence

The frozen 1.0.0 candidate was compared with 0.5.0 on 13 deterministic Windows
fixtures. Both binaries performed byte-identical visible work. Each
implementation received two warmups and 20 timed samples per case in a fixed
ABBA/BAAB order, for 520 accepted samples. Times below are medians; memory is
nearest-rank p95 peak working set. A negative change is faster.

Test host: Windows NT 10.0.26220.0, Intel Core i7-14650HX, 39.8 GiB RAM, NTFS,
Rust 1.95.0, Microsoft Defender real-time protection enabled.

<!-- treepp-performance-table:start -->
| Case | 0.5.0 median (ms) | 1.0.0 median (ms) | Time change | 0.5.0 p95 (MiB) | 1.0.0 p95 (MiB) | Gate |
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
<!-- treepp-performance-table:end -->

Core streaming and batch cases allow at most 5% median regression.
`deep_disk_usage_level` requires at least 15% lower median time, at least 20%
lower p95 memory, and zero hidden-node construction. `gitignore_dense`
requires at least 10% lower median time. Rows marked `observation` are reported
without a release threshold and are not performance claims.

These are fixture results from one recorded machine, not general hardware
claims. The exact samples, workload-equivalence digests, scanner invariants,
ConPTY observations, environment, binary hashes, gate decisions, and
reproduction command are committed in the
[1.0.0 performance evidence](./docs/superpowers/evidence/1.0.0-performance/README.md).

## Structured Output

Batch mode can emit JSON, YAML, or TOML from the same recursive
`treepp.pretty.v2` document. Structured stdout contains document bytes only;
warnings and successful file-output notices go to stderr. Use
`--format json|yaml|toml`, for example:

```powershell
treepp /B /F --format json
```

There is no v1 output switch. Version 2 is a breaking schema change introduced
by treepp 1.0.0: every
level uses the same recursive node representation, optional fields are omitted
rather than written as null, sizes remain integers, and timestamps use RFC
3339. `complete` is false after any recoverable scan failure, including when
`--errors ignore` suppresses diagnostic records.

<!-- treepp-structured-v2-json:start -->
```json
{
  "schema": "treepp.pretty.v2",
  "complete": false,
  "diagnostics": [
    {
      "path": "D:\\fixture\\root\\alpha\\gone.txt",
      "operation": "metadata",
      "kind": "not_found",
      "message": "entry vanished",
      "os_code": 2
    },
    {
      "path": "D:\\fixture\\root\\omega\\.gitignore",
      "operation": "gitignore_parse",
      "kind": "invalid_data",
      "message": "bad rule"
    }
  ],
  "summary": {
    "directories": 4,
    "files": 5,
    "elapsed_ms": 7
  },
  "root": {
    "type": "directory",
    "name": "root",
    "path": "D:\\fixture\\root",
    "modified": "2026-07-18T10:20:30.123Z",
    "disk_usage": 1500,
    "children": [
      {
        "type": "file",
        "name": "root.txt",
        "path": "D:\\fixture\\root\\root.txt",
        "modified": "2026-07-18T10:20:30.124Z",
        "size": 100
      },
      {
        "type": "file",
        "name": "z.bin",
        "path": "D:\\fixture\\root\\z.bin",
        "size": 200
      },
      {
        "type": "directory",
        "name": "alpha",
        "path": "D:\\fixture\\root\\alpha",
        "modified": "2026-07-18T10:20:30.125Z",
        "disk_usage": 700,
        "children": [
          {
            "type": "file",
            "name": "nested.rs",
            "path": "D:\\fixture\\root\\alpha\\nested.rs",
            "modified": "2026-07-18T10:20:30.126Z",
            "size": 300
          },
          {
            "type": "directory",
            "name": "empty",
            "path": "D:\\fixture\\root\\alpha\\empty",
            "disk_usage": 0,
            "children": []
          },
          {
            "type": "directory",
            "name": "grand",
            "path": "D:\\fixture\\root\\alpha\\grand",
            "modified": "2026-07-18T10:20:30.127Z",
            "disk_usage": 400,
            "children": [
              {
                "type": "file",
                "name": "deep.log",
                "path": "D:\\fixture\\root\\alpha\\grand\\deep.log",
                "modified": "2026-07-18T10:20:30.128Z",
                "size": 400
              }
            ]
          }
        ]
      },
      {
        "type": "directory",
        "name": "omega",
        "path": "D:\\fixture\\root\\omega",
        "modified": "2026-07-18T10:20:30.129Z",
        "disk_usage": 500,
        "children": [
          {
            "type": "file",
            "name": "only.dat",
            "path": "D:\\fixture\\root\\omega\\only.dat",
            "modified": "2026-07-18T10:20:30.130Z",
            "size": 500
          }
        ]
      }
    ]
  }
}
```
<!-- treepp-structured-v2-json:end -->

The three checked-in structured goldens are regenerated only through the
explicitly ignored, environment-gated test:

```powershell
$env:TREEPP_UPDATE_STRUCTURED_GOLDENS='1'
cargo test --locked --test structured_output_test update_structured_v2_goldens -- --ignored --exact
```

After regeneration, deliberately review all three golden assets, then copy and
review the JSON bytes in the marked README block separately.

> For the full option set, see: [tree++ Options Documentation](./OPTIONS.md)
