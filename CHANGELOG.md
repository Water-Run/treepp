# Changelog

## 1.0.0

- Declared the first stable treepp release after the Windows-only behavior,
  output schemas, error semantics, and compatibility scope were frozen.

- Unified streaming and batch traversal around one ordered scanner, with
  `warn`, `strict`, and `ignore` error policies.
- Replaced the inconsistent structured model with recursive
  `treepp.pretty.v2` nodes shared by JSON, YAML, and TOML. This is a breaking
  schema change; no v1 compatibility switch is provided.
- Made file output transactional, excluded output artifacts from traversal,
  kept structured stdout machine-readable, and moved notices to stderr.
- Added `--`, `/AE`, `--format`, `--errors`, and `--output -`; developer
  directory exclusions are disabled by default.
- Corrected `/DU + /L + /RP` visibility and metadata behavior across text and
  structured formats.
- Made terminal streaming observably incremental and classified writer failures
  as output errors.
- Reworked the native Windows banner probe to use `tree.com` once per run,
  decode with the system OEM code page, time out safely, and perform no
  filesystem writes.
- Scoped portable live `tree.com` document comparisons to `/A`; default
  Unicode connectors retain native four-column widths under exact UTF-8
  goldens because redirected native glyph bytes depend on the console code
  page.
- Declared Windows as the only supported platform, removed portability
  fallbacks, and added Windows CI, MSRV 1.85, native compatibility, ConPTY,
  regression, and benchmark-evidence contracts.
- Passed the frozen 520-sample ABBA release gates, including lower time and
  peak memory for deep `/DU + /L` and lower time for gitignore-dense scanning.
