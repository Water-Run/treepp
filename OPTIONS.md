# `tree++` 0.6.0 option reference

*[中文](./OPTIONS-zh.md)*

`tree++` is a Windows-only command-line application.

## Syntax

```text
treepp [<PATH>] [<OPTIONS>...]
```

`PATH` defaults to the current directory and may appear before, between, or
after options. At most one path is accepted. Use `--` to stop option parsing:

```powershell
treepp /F -- -switch-like-directory
```

Three option styles may be mixed:

- CMD options such as `/F` and `/DU` are ASCII case-insensitive.
- Short options such as `-f` and `-H` are case-sensitive.
- Long options such as `--files` are case-sensitive. Value options also accept
  `--option=value`.

All options except `--include` and `--exclude` may be specified at most once.
`--auto-exclude` and `--no-auto-exclude` conflict.

## Execution and output modes

Streaming text mode is the default. It reads and sorts one directory at a time,
renders complete lines during traversal, and periodically flushes an
interactive terminal. It does not retain the complete tree.

`--batch` constructs the visible result in memory. It enables a bounded Rayon
thread pool, cumulative directory sizes, and structured formats. Its default
thread count is `min(available logical processors, 8)`, with a minimum of one.

Text is the default format. JSON, YAML, and TOML require `--batch`.

## Complete option table

| Equivalent forms | Value | Meaning |
|---|---:|---|
| `--help` `-h` `/?` | — | Show help and exit |
| `--version` `-v` `/V` | — | Show version and exit |
| `--files` `-f` `/F` | — | Include files |
| `--full-path` `-p` `/FP` | — | Show a full path for every entry |
| `--size` `-s` `/S` | — | Show file size in bytes |
| `--human-readable` `-H` `/HR` | — | Show scaled file sizes; implies `/S` |
| `--date` `-d` `/DT` | — | Show last modification time |
| `--disk-usage` `-u` `/DU` | — | Show recursive directory byte totals; implies `/S`, requires `/B` |
| `--ascii` `-a` `/A` | — | Use ASCII connectors |
| `--no-indent` `-i` `/NI` | — | Omit connector glyphs |
| `--reverse` `-r` `/R` | — | Reverse the deterministic entry order |
| `--level` `-L` `/L` | non-negative integer | Limit visible recursion depth |
| `--include` `-m` `/M` | glob | Include matching files; repeatable |
| `--exclude` `-I` `/X` | glob | Exclude matching file or directory names; repeatable |
| `--gitignore` `-g` `/G` | — | Apply inherited `.gitignore` rules |
| `--auto-exclude` `/AE` | — | Enable the developer-directory exclusion preset |
| `--no-auto-exclude` `/NAE` | — | Explicitly leave that preset disabled |
| `--all` `-k` `/AL` | — | Include entries carrying the Windows hidden attribute |
| `--report` `-e` `/RP` | — | Append visible counts and elapsed time |
| `--no-win-banner` `-N` `/NB` | — | Do not acquire or render the native banner |
| `--silent` `-l` `/SI` | — | Suppress stdout and the success notice; requires a real output file |
| `--output` `-o` `/O` | file or `-` | Also write a file, or explicitly select stdout |
| `--format` `/FMT` | `text`, `json`, `yaml`, `toml` | Select the output format |
| `--errors` `-E` `/ERR` | `warn`, `strict`, `ignore` | Select recoverable scan-error behavior |
| `--batch` `-b` `/B` | — | Enable batch processing |
| `--thread` `-t` `/T` | positive integer | Set batch scan threads; requires `/B` |

## Text layout

The default Unicode connectors match the native four-column layout:

```text
├───
└───
│
```

`/A` uses `+---`, `\---`, and `|   `. `/NI` keeps hierarchy through spaces but
removes connector glyphs. Files are emitted before child directories, and
names use deterministic case-insensitive Windows ordering. `/R` reverses that
order.

Without `/F`, files are not visible or included in `/RP` file counts. `/DU`
still reads the descendants needed for cumulative sizes, but `/L` continues to
control visible nodes, structured children, and report counts.

The native banner is enabled by default. It is acquired once per run from
`%SystemRoot%\System32\tree.com`, decoded strictly with the active Windows OEM
code page, and parsed before output begins. The probe uses a guaranteed-missing
path and performs no filesystem writes. Acquisition, decoding, or parsing
failure stops the command with output exit code 3; `/NB` avoids the probe.

## Depth, matching, and visibility

The root is depth 0:

- `/L 0` renders only the root and any requested header/report.
- `/L 1` renders direct children.
- Higher values add the corresponding visible descendant levels.

Glob matching is ASCII case-insensitive and applies to entry names:

- `/M` restricts files; directories remain traversable so matching descendants
  can be found.
- `/X` excludes both matching files and matching directory subtrees.
- Multiple `/M` patterns are ORed. Multiple `/X` patterns are ORed.
- `/G` loads inherited `.gitignore` rules through the same scanner pipeline.

Entries with the Windows hidden attribute are excluded unless `/AL` is used.
Directory reparse points and symbolic links are displayed when otherwise
visible but are not traversed, preventing cycles.

`/AE` excludes directories whose names match this preset
case-insensitively:

```text
.git .hg .idea .mypy_cache .next .node .nuxt .pytest_cache
.ruff_cache .svn .venv .vscode __pycache__ build dist
node_modules target venv
```

The preset is disabled by default. It only applies to directories, not
same-named files.

## Scan-error policies

Recoverable failures include opening/iterating a directory, reading an entry
or metadata, and reading/parsing/building `.gitignore` rules.

| Policy | Behavior | Exit status after only recoverable failures |
|---|---|---:|
| `warn` (default) | Continue, retain ordered diagnostics, write warnings to stderr | 0 |
| `strict` | Stop at the first diagnostic | 2 |
| `ignore` | Continue without diagnostic detail | 0 |

Both `warn` and `ignore` mark a structured document as `complete: false`.
Unrecoverable scan failures, including size overflow, remain exit 2 for every
policy.

Text warnings are written only to stderr. Structured output contains stable
diagnostic records and, under `warn`, also reports them on stderr. Control
characters in human-readable diagnostics are escaped.

## Output destinations

With no `--output`, content is written to stdout. A real output path writes the
same bytes to stdout and the file; add `/SI` to write only the file.
`--output -` explicitly selects stdout and cannot be combined with `/SI`.

If `--format` is omitted, a real output path infers the format from `.json`,
`.yml`, `.yaml`, or `.toml`; every other extension selects text. An explicit
`--format` wins over the extension.

File handling is transactional:

1. Missing parent directories are created.
2. Content is written and synchronized through a uniquely named temporary file
   in the destination directory.
3. The temporary file atomically replaces the destination only after all
   content succeeds.
4. The destination and active temporary file are excluded from traversal,
   including equivalent path aliases.

An existing destination therefore remains unchanged when rendering,
serialization, or file writing fails. Streaming stdout cannot be rolled back
after bytes have already been observed.

Successful file writes produce `output: <path>` on stderr after commit.
`/SI` suppresses that notice, but not scan warnings or fatal errors.
Structured stdout is never polluted by notices.

## Structured output

JSON, YAML, and TOML serialize the same recursive
`treepp.pretty.v2` document and end with one newline:

```text
schema
complete
diagnostics[]
summary?                 # present with /RP
root
  type = directory
  name
  path                   # always present for root
  modified?              # /DT
  disk_usage?            # /DU
  children[]
    type = directory | file
    name
    path?                # /FP for descendants
    modified?            # /DT
    disk_usage? | size?  # /DU for directories; /S or /HR for files
    children[]?          # directories only
```

Version 2 has no compatibility switch for the former schema. Optional fields
are omitted instead of serialized as null. Byte sizes are integers in all
formats, timestamps are UTC RFC 3339 values with millisecond precision, and
node order matches text order including `/R`.

TOML integers are limited to `i64::MAX`; an out-of-range value is an output
error and does not replace an existing destination.

## Common examples

```powershell
# Native-style tree with files, no banner probe
treepp C:\src /F /NB

# Two include globs, an excluded directory, hidden entries, and depth 3
treepp C:\src /F /AL /L 3 /M *.rs /M *.toml /X target

# Visible directory totals and report, using four batch threads
treepp C:\src /B /F /DU /RP /T 4

# Clean JSON on stdout
treepp C:\src /B /F /S /DT /RP --format json

# Atomic YAML file only
treepp C:\src /B /F --format yaml /O reports\tree.yaml /SI

# Fail on the first recoverable scanner problem
treepp C:\src /F --errors strict
```

## Restrictions

- `/DU` requires `/B`.
- JSON, YAML, and TOML require `/B`.
- `/T` requires `/B` and must be greater than zero.
- `/L` accepts zero or a positive integer.
- `/SI` requires a real output file and conflicts with `/O -`.
- `/AE` conflicts with `/NAE`.
- Only `/M` and `/X` are repeatable.
- Exactly zero or one path is accepted.

## Exit codes

| Code | Meaning |
|---:|---|
| 0 | Success, including completed `warn`/`ignore` scans |
| 1 | CLI or configuration error |
| 2 | Scan or matching failure |
| 3 | Rendering, banner, serialization, stdout/stderr, or file-output failure |
