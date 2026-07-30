//! Directory tree scanning engine and unified intermediate representation.
//!
//! This module provides directory tree traversal and construction with:
//!
//! - **Unified IR**: `TreeNode` and `EntryKind` represent directory tree structure
//! - **Scan outcomes**: `ScanOutcome` records results, diagnostics, and timing
//! - **Parallel scanning**: Uses rayon divide-and-conquer strategy with configurable thread count
//! - **Streaming scanning**: `scan_streaming` supports callback-based real-time output
//! - **Filtering**: Include/exclude glob patterns, depth limits, empty directory pruning
//! - **Gitignore support**: Layered strict `.gitignore` parsing with inheritance
//! - **Deterministic sorting**: Windows-style sorting with optional reverse order
//!
//! File: src/scan.rs
//! Author: WaterRun
//! Date: 2026-06-03

#![forbid(unsafe_code)]

mod batch;
mod filter;
mod gitignore;
mod model;
mod reader;
mod sort;
mod streaming;

use std::ffi::OsString;
use std::io;
use std::path::Path;
#[cfg(test)]
use std::path::PathBuf;
#[cfg(test)]
use std::time::{Duration, Instant, SystemTime};

use rayon::ThreadPoolBuilder;

use crate::config::Config;
#[cfg(test)]
use crate::error::MatchError;
use crate::error::{ScanError, TreeppError, TreeppResult};
use crate::output::ScanExclusions;

#[cfg(test)]
use filter::CompiledRules;
pub use filter::{compile_pattern, is_hidden};
use gitignore::GitignoreChain;
pub(crate) use gitignore::{GitignoreBuildFn, build_gitignore};
use model::ActiveScanTimer;
#[cfg(test)]
use model::record_or_fail;
pub use model::{
    Clock, Diagnostic, DiagnosticKind, DiagnosticOperation, EntryKind, EntryMetadata, ScanOutcome,
    StreamControl, StreamEntry, StreamEvent, SystemClock, TreeNode, VisibleStats,
};
use sort::sort_diagnostics;
pub use sort::sort_tree;
#[cfg(test)]
use sort::{windows_char_priority, windows_compare_names};

use reader::DirectoryKernel;
// Kept in the crate facade for injected reader adapters in later scanner tasks.
#[allow(unused_imports)]
pub(crate) use reader::DirectoryRead;
#[cfg(test)]
use reader::ExclusionMatcher;
pub(crate) use reader::{
    DirectoryReader, MetadataSnapshot, RawDirEntry, ScanServices, StdDirectoryReader,
};

fn root_entry(path: &Path) -> RawDirEntry {
    RawDirEntry {
        original_index: 0,
        name: path
            .file_name()
            .map_or_else(|| path.as_os_str().to_os_string(), OsString::from),
        path: path.to_path_buf(),
        platform_entry: None,
    }
}

fn root_status(path: &Path, directories: &dyn DirectoryReader) -> TreeppResult<MetadataSnapshot> {
    let status = match directories.entry_status(&root_entry(path)) {
        Ok(status) => status,
        Err(source) => {
            return Err(match source.kind() {
                io::ErrorKind::NotFound => ScanError::PathNotFound {
                    path: path.to_path_buf(),
                },
                io::ErrorKind::PermissionDenied => ScanError::PermissionDenied {
                    path: path.to_path_buf(),
                },
                _ => ScanError::MetadataFailed {
                    path: path.to_path_buf(),
                    source,
                },
            }
            .into());
        }
    };
    if status.kind != EntryKind::Directory {
        return Err(ScanError::NotADirectory {
            path: path.to_path_buf(),
        }
        .into());
    }
    Ok(status)
}

fn root_metadata(status: &MetadataSnapshot, config: &Config) -> EntryMetadata {
    EntryMetadata {
        size: 0,
        modified: if config.needs_time_info() {
            status.modified
        } else {
            None
        },
        created: if config.needs_time_info() {
            status.created
        } else {
            None
        },
    }
}

impl<'a> ScanServices<'a> {
    pub(crate) fn with_scan_exclusions(
        directories: &'a dyn DirectoryReader,
        exclusions: &'a ScanExclusions,
        clock: &'a dyn Clock,
    ) -> Self {
        Self::with_scan_exclusions_and_gitignore_builder(
            directories,
            exclusions,
            clock,
            build_gitignore,
        )
    }

    pub(crate) fn with_scan_exclusions_and_gitignore_builder(
        directories: &'a dyn DirectoryReader,
        exclusions: &'a ScanExclusions,
        clock: &'a dyn Clock,
        gitignore_build: GitignoreBuildFn,
    ) -> Self {
        Self {
            directories,
            exclusions,
            clock,
            gitignore_build,
        }
    }
}

/// Scans a directory tree and returns the result with statistics.
///
/// Uses rayon for parallel scanning with configurable thread count.
///
/// # Arguments
///
/// * `config` - Scan configuration specifying root path, filters, and options.
/// * `exclusions` - Exact output paths that must not appear in the scan.
///
/// # Returns
///
/// `ScanOutcome<TreeNode>` containing the tree, timing, visible counts,
/// diagnostics, and completeness on success.
///
/// # Errors
///
/// Returns `ScanError::PathNotFound` if the root path doesn't exist.
/// Returns `ScanError::NotADirectory` if the root path is not a directory.
/// Returns `ScanError::ExclusionIdentityFailed` if an output exclusion identity
/// cannot be inspected.
/// Returns `MatchError` if pattern compilation fails.
///
/// # Examples
///
/// ```no_run
/// use std::path::PathBuf;
/// use treepp::config::Config;
/// use treepp::output::ScanExclusions;
/// use treepp::scan::scan;
///
/// let config = Config::with_root(PathBuf::from(".")).validate().unwrap();
/// let exclusions = ScanExclusions::default();
/// let outcome = scan(&config, &exclusions).expect("scan failed");
/// println!(
///     "{} directories, {} files",
///     outcome.visible_stats.directories,
///     outcome.visible_stats.files
/// );
/// ```
pub fn scan(config: &Config, exclusions: &ScanExclusions) -> TreeppResult<ScanOutcome<TreeNode>> {
    let directories = StdDirectoryReader;
    let clock = SystemClock;
    let services = ScanServices::with_scan_exclusions(&directories, exclusions, &clock);
    scan_with_services(config, &services)
}

pub(crate) fn scan_with_services(
    config: &Config,
    services: &ScanServices<'_>,
) -> TreeppResult<ScanOutcome<TreeNode>> {
    scan_with_services_and_factory(config, services, &batch::ProductionNodeFactory)
}

fn scan_with_services_and_factory<N: batch::NodeFactory>(
    config: &Config,
    services: &ScanServices<'_>,
    factory: &N,
) -> TreeppResult<ScanOutcome<TreeNode>> {
    let timer = ActiveScanTimer::start(services.clock);
    let root_status = root_status(&config.root_path, services.directories)?;
    let root_metadata = root_metadata(&root_status, config);
    let kernel = DirectoryKernel::new(config, services)?;
    let options = batch::BatchOptions::from_config(config);
    let root_path = config.root_path.clone();
    let walk_root_path = root_path.clone();
    let root_chain = GitignoreChain::new();
    let thread_count = config.scan.thread_count.get();
    let error_policy = config.scan.error_policy;
    let show_disk_usage = config.render.show_disk_usage;

    let pool = ThreadPoolBuilder::new()
        .num_threads(thread_count)
        .build()
        .map_err(|source| ScanError::WalkError {
            message: format!("thread pool creation failed: {source}"),
            path: Some(root_path.clone()),
        })?;

    let mut directory = pool.install(|| {
        batch::walk_directory(walk_root_path, 0, &kernel, options, &root_chain, factory)
    })?;

    if error_policy == crate::config::ErrorPolicy::Warn {
        sort_diagnostics(&mut directory.diagnostics);
    }
    let root_disk_usage = show_disk_usage.then_some(directory.bytes);
    let root = batch::make_directory_node(
        factory,
        0,
        root_path,
        root_metadata,
        directory.children,
        root_disk_usage,
    );
    let duration = timer.finish();

    Ok(ScanOutcome {
        value: root,
        visible_stats: directory.visible_stats,
        diagnostics: directory.diagnostics,
        complete: directory.complete,
        duration,
    })
}

/// Performs streaming scan with callback-based output.
///
/// Traverses depth-first, calling the callback for each discovered entry.
/// Suitable for real-time output without building the full tree in memory.
///
/// # Arguments
///
/// * `config` - Scan configuration.
/// * `exclusions` - Exact output paths that must not appear in the scan.
/// * `callback` - Function called for each `StreamEvent`.
///
/// # Returns
///
/// `ScanOutcome<()>` with visible counts, diagnostics, completeness, and scan
/// timing on success.
///
/// # Errors
///
/// Returns `ScanError::PathNotFound` if the root path doesn't exist.
/// Returns `ScanError::NotADirectory` if the root path is not a directory.
/// Returns `ScanError::ExclusionIdentityFailed` if an output exclusion identity
/// cannot be inspected.
/// Propagates any error returned by the callback.
///
/// # Examples
///
/// ```no_run
/// use std::path::PathBuf;
/// use treepp::config::Config;
/// use treepp::output::ScanExclusions;
/// use treepp::scan::{scan_streaming, EntryKind, StreamControl, StreamEvent};
///
/// let config = Config::with_root(PathBuf::from(".")).validate().unwrap();
/// let exclusions = ScanExclusions::default();
/// let outcome = scan_streaming(&config, &exclusions, |event| {
///     if let StreamEvent::Entry(entry) = event {
///         println!("{}: {}", if entry.kind == EntryKind::Directory { "dir" } else { "file" }, entry.name);
///     }
///     Ok(StreamControl::Continue)
/// }).expect("scan failed");
/// println!(
///     "{} directories, {} files",
///     outcome.visible_stats.directories,
///     outcome.visible_stats.files
/// );
/// ```
pub fn scan_streaming<F>(
    config: &Config,
    exclusions: &ScanExclusions,
    callback: F,
) -> TreeppResult<ScanOutcome<()>>
where
    F: FnMut(StreamEvent) -> Result<StreamControl, TreeppError>,
{
    let directories = StdDirectoryReader;
    let clock = SystemClock;
    let services = ScanServices::with_scan_exclusions(&directories, exclusions, &clock);
    scan_streaming_with_services(config, &services, callback)
}

pub(crate) fn scan_streaming_with_services<F>(
    config: &Config,
    services: &ScanServices<'_>,
    mut callback: F,
) -> TreeppResult<ScanOutcome<()>>
where
    F: FnMut(StreamEvent) -> Result<StreamControl, TreeppError>,
{
    let mut timer = ActiveScanTimer::start(services.clock);
    root_status(&config.root_path, services.directories)?;
    let kernel = DirectoryKernel::new(config, services)?;
    let mut walk = streaming::walk(config, &kernel, &mut timer, &mut callback)?;
    if config.scan.error_policy == crate::config::ErrorPolicy::Warn {
        sort_diagnostics(&mut walk.diagnostics);
    }
    let duration = timer.finish();

    Ok(ScanOutcome {
        value: (),
        visible_stats: walk.visible_stats,
        diagnostics: walk.diagnostics,
        complete: walk.complete,
        duration,
    })
}

// ============================================================================
// Unit Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ErrorPolicy;
    use crate::error::{OutputError, ScanError, TreeppError};
    use crate::output::{OutputSession, ScanExclusions};
    use ignore::gitignore::GitignoreBuilder;
    use std::cell::Cell;
    use std::collections::{HashMap, VecDeque};
    use std::ffi::OsString;
    use std::fs::{self, File};
    use std::io::{self, Write};
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::sync::{Arc, Mutex};
    use tempfile::TempDir;

    use super::reader::{
        DirectoryRead, DirectoryReader, MetadataSnapshot, RawDirEntry, ScanServices,
    };

    fn scan(config: &Config, exclusions: &ScanExclusions) -> TreeppResult<ScanOutcome<TreeNode>> {
        super::scan(config, exclusions)
    }

    #[test]
    fn scan_diagnostic_preserves_operation_and_path() {
        let operations = [
            DiagnosticOperation::ReadDirectory,
            DiagnosticOperation::ReadEntry,
            DiagnosticOperation::Metadata,
            DiagnosticOperation::GitignoreRead,
            DiagnosticOperation::GitignoreParse,
            DiagnosticOperation::GitignoreBuild,
        ];

        for (index, operation) in operations.into_iter().enumerate() {
            let path = PathBuf::from(format!(r"C:\fixtures\entry-{index}"));
            let message = format!("diagnostic-{index}");
            let diagnostic = Diagnostic {
                path: path.clone(),
                operation,
                kind: DiagnosticKind::InvalidData,
                message: message.clone(),
                os_code: Some(index as i32),
            };

            assert_eq!(diagnostic.path, path);
            assert_eq!(diagnostic.operation, operation);
            assert_eq!(diagnostic.kind, DiagnosticKind::InvalidData);
            assert_eq!(diagnostic.message, message);
            assert_eq!(diagnostic.os_code, Some(index as i32));
            assert_eq!(diagnostic.clone(), diagnostic);
            assert!(format!("{diagnostic:?}").contains(&format!("entry-{index}")));
        }

        assert!(operations.windows(2).all(|pair| pair[0] < pair[1]));
        let kinds = [
            DiagnosticKind::PermissionDenied,
            DiagnosticKind::NotFound,
            DiagnosticKind::InvalidData,
            DiagnosticKind::Io,
        ];
        assert!(kinds.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn diagnostic_from_io_preserves_raw_os_code_and_kind() {
        let cases = [
            (
                io::Error::new(io::ErrorKind::PermissionDenied, "permission"),
                DiagnosticKind::PermissionDenied,
            ),
            (
                io::Error::new(io::ErrorKind::NotFound, "missing"),
                DiagnosticKind::NotFound,
            ),
            (
                io::Error::new(io::ErrorKind::InvalidData, "malformed"),
                DiagnosticKind::InvalidData,
            ),
            (
                io::Error::new(io::ErrorKind::UnexpectedEof, "truncated"),
                DiagnosticKind::Io,
            ),
        ];

        for (index, (source, expected_kind)) in cases.into_iter().enumerate() {
            let path = PathBuf::from(format!(r"C:\fixtures\io-{index}"));
            let diagnostic =
                Diagnostic::from_io(path.clone(), DiagnosticOperation::Metadata, &source);

            assert_eq!(diagnostic.path, path);
            assert_eq!(diagnostic.operation, DiagnosticOperation::Metadata);
            assert_eq!(diagnostic.kind, expected_kind);
            assert!(!diagnostic.message.trim().is_empty());
            assert_eq!(diagnostic.os_code, source.raw_os_error());
        }

        let source = io::Error::from_raw_os_error(5);
        let diagnostic = Diagnostic::from_io(
            PathBuf::from(r"C:\fixtures\denied"),
            DiagnosticOperation::ReadDirectory,
            &source,
        );
        assert_eq!(diagnostic.kind, DiagnosticKind::PermissionDenied);
        assert_eq!(diagnostic.os_code, Some(5));
        assert!(!diagnostic.message.trim().is_empty());
    }

    #[test]
    fn diagnostic_constructors_replace_empty_messages_with_stable_fallbacks() {
        let empty_io = io::Error::other(" \t ");
        let io_diagnostic = Diagnostic::from_io(
            PathBuf::from(r"C:\fixtures\empty-io"),
            DiagnosticOperation::ReadEntry,
            &empty_io,
        );
        assert_eq!(io_diagnostic.kind, DiagnosticKind::Io);
        assert_eq!(io_diagnostic.message, "I/O operation failed");

        let invalid_diagnostic = Diagnostic::invalid_data(
            PathBuf::from(r"C:\fixtures\empty-data"),
            DiagnosticOperation::GitignoreParse,
            "\r\n",
        );
        assert_eq!(invalid_diagnostic.kind, DiagnosticKind::InvalidData);
        assert_eq!(invalid_diagnostic.message, "Invalid scanner data");
        assert_eq!(invalid_diagnostic.os_code, None);
    }

    #[test]
    fn clean_scan_outcome_is_complete() {
        let outcome = ScanOutcome {
            value: String::from("tree"),
            visible_stats: VisibleStats {
                directories: 3,
                files: 7,
            },
            diagnostics: Vec::new(),
            complete: true,
            duration: Duration::from_millis(17),
        };

        assert_eq!(outcome.value, "tree");
        assert_eq!(
            outcome.visible_stats,
            VisibleStats {
                directories: 3,
                files: 7,
            }
        );
        assert!(outcome.diagnostics.is_empty());
        assert!(outcome.complete);
        assert_eq!(outcome.duration, Duration::from_millis(17));
        assert_eq!(outcome.clone(), outcome);
        assert!(format!("{outcome:?}").contains("17ms"));
    }

    #[test]
    fn diagnostic_failure_keeps_a_cloneable_snapshot_without_error_source() {
        let diagnostic = Diagnostic::invalid_data(
            PathBuf::from(r"C:\fixtures\.gitignore"),
            DiagnosticOperation::GitignoreBuild,
            "invalid matcher",
        );
        let snapshot = diagnostic.clone();
        let error = ScanError::from_diagnostic(diagnostic);

        assert_eq!(error.diagnostic(), Some(&snapshot));
        assert_eq!(
            error.diagnostic().expect("diagnostic snapshot").clone(),
            snapshot
        );
        assert!(std::error::Error::source(&error).is_none());
        let display = error.to_string();
        assert!(display.contains(r"C:\fixtures\.gitignore"));
        assert!(display.contains("GitignoreBuild"));
        assert!(display.contains("invalid matcher"));
    }

    #[test]
    fn disk_usage_overflow_is_not_a_policy_diagnostic() {
        let path = PathBuf::from(r"C:\fixtures\overflow");
        let error = ScanError::DiskUsageOverflow { path: path.clone() };

        match &error {
            ScanError::DiskUsageOverflow { path: actual } => assert_eq!(actual, &path),
            other => panic!("expected disk-usage overflow, got {other:?}"),
        }
        assert_eq!(error.diagnostic(), None);
        assert!(std::error::Error::source(&error).is_none());
        assert!(error.to_string().contains(r"C:\fixtures\overflow"));
    }

    fn policy_diagnostic() -> Diagnostic {
        Diagnostic {
            path: PathBuf::from(r"C:\fixtures\denied"),
            operation: DiagnosticOperation::Metadata,
            kind: DiagnosticKind::PermissionDenied,
            message: "access denied".to_string(),
            os_code: Some(5),
        }
    }

    #[test]
    fn diagnostic_policy_strict_returns_exact_first_diagnostic() {
        let diagnostic = policy_diagnostic();
        let mut diagnostics = Vec::new();
        let mut complete = true;

        let error = record_or_fail(
            ErrorPolicy::Strict,
            &mut diagnostics,
            &mut complete,
            diagnostic.clone(),
        )
        .expect_err("strict policy must stop");

        assert_eq!(error.diagnostic(), Some(&diagnostic));
        assert!(diagnostics.is_empty());
        assert!(!complete);
    }

    #[test]
    fn diagnostic_policy_warn_records_each_failure_once_and_continues() {
        let diagnostic = policy_diagnostic();
        let mut diagnostics = Vec::new();
        let mut complete = true;

        record_or_fail(
            ErrorPolicy::Warn,
            &mut diagnostics,
            &mut complete,
            diagnostic.clone(),
        )
        .expect("warn policy must continue");
        assert_eq!(diagnostics, vec![diagnostic.clone()]);
        assert!(!complete);

        record_or_fail(
            ErrorPolicy::Warn,
            &mut diagnostics,
            &mut complete,
            diagnostic.clone(),
        )
        .expect("warn policy must not deduplicate");
        assert_eq!(diagnostics, vec![diagnostic.clone(), diagnostic]);
    }

    #[test]
    fn diagnostic_policy_ignore_drops_detail_and_marks_incomplete() {
        let mut diagnostics = Vec::new();
        let mut complete = true;

        record_or_fail(
            ErrorPolicy::Ignore,
            &mut diagnostics,
            &mut complete,
            policy_diagnostic(),
        )
        .expect("ignore policy must continue");

        assert!(diagnostics.is_empty());
        assert!(!complete);
    }

    fn sortable_diagnostic(
        path: PathBuf,
        operation: DiagnosticOperation,
        kind: DiagnosticKind,
        message: &str,
        os_code: Option<i32>,
    ) -> Diagnostic {
        Diagnostic {
            path,
            operation,
            kind,
            message: message.to_string(),
            os_code,
        }
    }

    fn path_with_unpaired_surrogate(uppercase: bool) -> PathBuf {
        let mut units: Vec<u16> = if uppercase {
            r"C:\TIE\RAW".encode_utf16().collect()
        } else {
            "c:/tie/raw".encode_utf16().collect()
        };
        units.push(0xD800);
        PathBuf::from(OsString::from_wide(&units))
    }

    #[test]
    fn diagnostic_sort_uses_complete_windows_total_order() {
        let entry_upper = PathBuf::from(r"C:\TIE\ENTRY");
        let entry_lower = PathBuf::from("c:/tie/entry");
        let raw_upper = path_with_unpaired_surrogate(true);
        let raw_lower = path_with_unpaired_surrogate(false);

        let expected = vec![
            sortable_diagnostic(
                PathBuf::from(r"C:\alpha"),
                DiagnosticOperation::Metadata,
                DiagnosticKind::Io,
                "zulu",
                Some(99),
            ),
            sortable_diagnostic(
                entry_lower.clone(),
                DiagnosticOperation::ReadDirectory,
                DiagnosticKind::Io,
                "zulu",
                Some(99),
            ),
            sortable_diagnostic(
                entry_upper.clone(),
                DiagnosticOperation::Metadata,
                DiagnosticKind::PermissionDenied,
                "zulu",
                Some(99),
            ),
            sortable_diagnostic(
                entry_upper.clone(),
                DiagnosticOperation::Metadata,
                DiagnosticKind::Io,
                "alpha",
                Some(99),
            ),
            sortable_diagnostic(
                entry_upper.clone(),
                DiagnosticOperation::Metadata,
                DiagnosticKind::Io,
                "same",
                None,
            ),
            sortable_diagnostic(
                entry_upper.clone(),
                DiagnosticOperation::Metadata,
                DiagnosticKind::Io,
                "same",
                Some(-5),
            ),
            sortable_diagnostic(
                entry_upper,
                DiagnosticOperation::Metadata,
                DiagnosticKind::Io,
                "same",
                Some(2),
            ),
            sortable_diagnostic(
                entry_lower,
                DiagnosticOperation::Metadata,
                DiagnosticKind::Io,
                "same",
                Some(2),
            ),
            sortable_diagnostic(
                raw_upper,
                DiagnosticOperation::Metadata,
                DiagnosticKind::Io,
                "same",
                Some(2),
            ),
            sortable_diagnostic(
                raw_lower,
                DiagnosticOperation::Metadata,
                DiagnosticKind::Io,
                "same",
                Some(2),
            ),
        ];
        let mut shuffled = vec![
            expected[9].clone(),
            expected[5].clone(),
            expected[2].clone(),
            expected[7].clone(),
            expected[0].clone(),
            expected[4].clone(),
            expected[8].clone(),
            expected[1].clone(),
            expected[6].clone(),
            expected[3].clone(),
        ];

        sort_diagnostics(&mut shuffled);
        assert_eq!(shuffled, expected);

        let mut reversed = expected.clone();
        reversed.reverse();
        sort_diagnostics(&mut reversed);
        assert_eq!(reversed, expected);

        let mut path_only_mutation = expected;
        path_only_mutation[0].path = PathBuf::from(r"C:\zulu");
        sort_diagnostics(&mut path_only_mutation);
        assert_ne!(path_only_mutation[0].path, PathBuf::from(r"C:\zulu"));
    }

    struct ScriptedClock {
        now: Cell<Instant>,
    }

    impl ScriptedClock {
        fn new() -> Self {
            Self {
                now: Cell::new(Instant::now()),
            }
        }

        fn advance(&self, duration: Duration) {
            self.now.set(self.now.get() + duration);
        }
    }

    impl Clock for ScriptedClock {
        fn now(&self) -> Instant {
            self.now.get()
        }
    }

    #[test]
    fn active_scan_timer_excludes_callback_time() {
        let clock = ScriptedClock::new();
        let mut timer = ActiveScanTimer::start(&clock);

        clock.advance(Duration::from_millis(5));
        timer.without_timing(|| clock.advance(Duration::from_millis(100)));
        clock.advance(Duration::from_millis(7));

        assert_eq!(timer.finish(), Duration::from_millis(12));
    }

    #[test]
    fn active_scan_timer_pause_resume_are_idempotent() {
        let clock = ScriptedClock::new();
        let mut timer = ActiveScanTimer::start(&clock);

        timer.pause();
        timer.pause();
        clock.advance(Duration::from_millis(100));
        timer.resume();
        clock.advance(Duration::from_millis(4));
        timer.resume();
        clock.advance(Duration::from_millis(3));
        timer.pause();
        timer.pause();
        clock.advance(Duration::from_millis(100));

        assert_eq!(timer.finish(), Duration::from_millis(7));
    }

    #[test]
    fn active_scan_timer_without_timing_preserves_paused_state() {
        let clock = ScriptedClock::new();
        let mut timer = ActiveScanTimer::start(&clock);

        timer.pause();
        clock.advance(Duration::from_millis(10));
        timer.without_timing(|| clock.advance(Duration::from_millis(100)));
        clock.advance(Duration::from_millis(10));

        assert_eq!(timer.finish(), Duration::ZERO);
    }

    #[derive(Clone, Debug)]
    enum MigrationFailure {
        Kind {
            kind: io::ErrorKind,
            message: &'static str,
        },
        Raw(i32),
    }

    impl MigrationFailure {
        const fn kind(kind: io::ErrorKind, message: &'static str) -> Self {
            Self::Kind { kind, message }
        }

        const fn raw(code: i32) -> Self {
            Self::Raw(code)
        }

        fn into_io(self) -> io::Error {
            match self {
                Self::Kind { kind, message } => io::Error::new(kind, message),
                Self::Raw(code) => io::Error::from_raw_os_error(code),
            }
        }
    }

    #[derive(Clone, Debug)]
    enum MigrationReadItem {
        Entry {
            original_index: usize,
            name: OsString,
            path: PathBuf,
        },
        Error(MigrationFailure),
    }

    impl MigrationReadItem {
        fn entry(parent: &Path, original_index: usize, name: impl Into<OsString>) -> Self {
            let name = name.into();
            Self::Entry {
                original_index,
                path: parent.join(&name),
                name,
            }
        }
    }

    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    struct MigrationCallLog {
        directory_reads: Vec<PathBuf>,
        statuses: Vec<(PathBuf, usize)>,
        file_reads: Vec<PathBuf>,
    }

    #[derive(Default)]
    struct MigrationReader {
        directories: HashMap<PathBuf, Result<Vec<MigrationReadItem>, MigrationFailure>>,
        statuses: HashMap<PathBuf, Result<MetadataSnapshot, MigrationFailure>>,
        indexed_statuses: HashMap<(PathBuf, usize), Result<MetadataSnapshot, MigrationFailure>>,
        files: HashMap<PathBuf, Result<Vec<u8>, MigrationFailure>>,
        calls: Mutex<MigrationCallLog>,
    }

    impl MigrationReader {
        fn with_directory(mut self, path: &Path, entries: Vec<MigrationReadItem>) -> Self {
            self.directories.insert(path.to_path_buf(), Ok(entries));
            self
        }

        fn with_directory_error(mut self, path: &Path, failure: MigrationFailure) -> Self {
            self.directories.insert(path.to_path_buf(), Err(failure));
            self
        }

        fn with_status(
            mut self,
            path: &Path,
            status: Result<MetadataSnapshot, MigrationFailure>,
        ) -> Self {
            self.statuses.insert(path.to_path_buf(), status);
            self
        }

        fn with_indexed_status(
            mut self,
            path: &Path,
            original_index: usize,
            status: Result<MetadataSnapshot, MigrationFailure>,
        ) -> Self {
            self.indexed_statuses
                .insert((path.to_path_buf(), original_index), status);
            self
        }

        fn with_file(mut self, path: &Path, bytes: Result<Vec<u8>, MigrationFailure>) -> Self {
            self.files.insert(path.to_path_buf(), bytes);
            self
        }

        fn calls(&self) -> MigrationCallLog {
            self.calls.lock().unwrap().clone()
        }
    }

    impl DirectoryReader for MigrationReader {
        fn read_directory(&self, path: &Path) -> io::Result<DirectoryRead> {
            self.calls
                .lock()
                .unwrap()
                .directory_reads
                .push(path.to_path_buf());
            let entries = self
                .directories
                .get(path)
                .cloned()
                .unwrap_or_else(|| {
                    Err(MigrationFailure::kind(
                        io::ErrorKind::NotFound,
                        "unscripted directory",
                    ))
                })
                .map_err(MigrationFailure::into_io)?;
            Ok(DirectoryRead {
                entries: entries
                    .into_iter()
                    .map(|item| match item {
                        MigrationReadItem::Entry {
                            original_index,
                            name,
                            path,
                        } => Ok(RawDirEntry {
                            original_index,
                            name,
                            path,
                            platform_entry: None,
                        }),
                        MigrationReadItem::Error(failure) => Err(failure.into_io()),
                    })
                    .collect(),
            })
        }

        fn entry_status(&self, entry: &RawDirEntry) -> io::Result<MetadataSnapshot> {
            self.calls
                .lock()
                .unwrap()
                .statuses
                .push((entry.path.clone(), entry.original_index));
            self.indexed_statuses
                .get(&(entry.path.clone(), entry.original_index))
                .or_else(|| self.statuses.get(&entry.path))
                .cloned()
                .unwrap_or_else(|| {
                    Err(MigrationFailure::kind(
                        io::ErrorKind::NotFound,
                        "unscripted metadata",
                    ))
                })
                .map_err(MigrationFailure::into_io)
        }

        fn read_file(&self, path: &Path) -> io::Result<Vec<u8>> {
            self.calls
                .lock()
                .unwrap()
                .file_reads
                .push(path.to_path_buf());
            self.files
                .get(path)
                .cloned()
                .unwrap_or_else(|| {
                    Err(MigrationFailure::kind(
                        io::ErrorKind::NotFound,
                        "unscripted file",
                    ))
                })
                .map_err(MigrationFailure::into_io)
        }
    }

    #[derive(Default)]
    struct MigrationExclusions {
        failure: Option<(PathBuf, MigrationFailure)>,
        calls: Mutex<Vec<(PathBuf, PathBuf)>>,
    }

    impl MigrationExclusions {
        fn failing_at(path: PathBuf, failure: MigrationFailure) -> Self {
            Self {
                failure: Some((path, failure)),
                ..Self::default()
            }
        }

        fn calls(&self) -> Vec<(PathBuf, PathBuf)> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl ExclusionMatcher for MigrationExclusions {
        fn contains(&self, parent: &Path, entry: &Path) -> io::Result<bool> {
            self.calls
                .lock()
                .unwrap()
                .push((parent.to_path_buf(), entry.to_path_buf()));
            if let Some((failing_path, failure)) = &self.failure {
                if entry == failing_path {
                    return Err(failure.clone().into_io());
                }
            }
            Ok(false)
        }
    }

    struct SequenceClock {
        values: Mutex<VecDeque<Instant>>,
        calls: Mutex<usize>,
    }

    impl SequenceClock {
        fn with_duration(duration: Duration) -> Self {
            let start = Instant::now();
            Self {
                values: Mutex::new(VecDeque::from([start, start + duration])),
                calls: Mutex::new(0),
            }
        }

        fn call_count(&self) -> usize {
            *self.calls.lock().unwrap()
        }
    }

    impl Clock for SequenceClock {
        fn now(&self) -> Instant {
            *self.calls.lock().unwrap() += 1;
            self.values
                .lock()
                .unwrap()
                .pop_front()
                .expect("scripted clock exhausted")
        }
    }

    fn migration_services<'a>(
        reader: &'a dyn DirectoryReader,
        exclusions: &'a dyn ExclusionMatcher,
        clock: &'a dyn Clock,
    ) -> ScanServices<'a> {
        ScanServices {
            directories: reader,
            exclusions,
            clock,
            gitignore_build: build_gitignore,
        }
    }

    fn migration_status(
        kind: EntryKind,
        size: u64,
        seconds: u64,
        reparse: bool,
    ) -> MetadataSnapshot {
        MetadataSnapshot {
            kind,
            len: size,
            modified: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)),
            created: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds + 1)),
            is_symlink: false,
            is_reparse_point: reparse,
            windows_attributes: match (kind, reparse) {
                (EntryKind::Directory, true) => 0x10 | 0x400,
                (EntryKind::Directory, false) => 0x10,
                (EntryKind::File, true) => 0x400,
                (EntryKind::File, false) => 0,
            },
        }
    }

    fn migration_config(root: &Path) -> Config {
        let mut config = Config::with_root(root.to_path_buf());
        config.scan.show_files = true;
        config.scan.respect_gitignore = true;
        config.render.show_size = true;
        config.render.show_date = true;
        config
    }

    fn primary_unpaired_name() -> OsString {
        OsString::from_wide(&[0xD800, b'.' as u16, b't' as u16, b'x' as u16, b't' as u16])
    }

    fn primary_reader(root: &Path, reverse_enumeration: bool) -> MigrationReader {
        let exact_gitignore = root.join(".gitignore");
        let case_variant = root.join(".GITIGNORE");
        let same = root.join("same.txt");
        let alpha_dir = root.join("alpha-dir");
        let reparse_dir = root.join("middle-link");
        let zulu_dir = root.join("zulu-dir");
        let unpaired = primary_unpaired_name();
        let mut root_entries = vec![
            MigrationReadItem::entry(root, 90, ".gitignore"),
            MigrationReadItem::entry(root, 91, ".GITIGNORE"),
            MigrationReadItem::entry(root, 80, "keep.tmp"),
            MigrationReadItem::entry(root, 81, "drop.tmp"),
            MigrationReadItem::entry(root, 70, "Alpha.txt"),
            MigrationReadItem::entry(root, 71, "alpha.txt"),
            MigrationReadItem::entry(root, 7, "same.txt"),
            MigrationReadItem::entry(root, 12, "same.txt"),
            MigrationReadItem::entry(root, 1, "same.txt"),
            MigrationReadItem::entry(root, 60, "树.txt"),
            MigrationReadItem::entry(root, 61, unpaired.clone()),
            MigrationReadItem::entry(root, 40, "alpha-dir"),
            MigrationReadItem::entry(root, 41, "middle-link"),
            MigrationReadItem::entry(root, 42, "zulu-dir"),
        ];
        if reverse_enumeration {
            root_entries.reverse();
        }

        MigrationReader::default()
            .with_status(
                root,
                Ok(migration_status(EntryKind::Directory, 999, 1_000, false)),
            )
            .with_directory(root, root_entries)
            .with_status(
                &exact_gitignore,
                Ok(migration_status(EntryKind::File, 1, 101, false)),
            )
            .with_status(
                &case_variant,
                Ok(migration_status(EntryKind::File, 2, 102, false)),
            )
            .with_status(
                &root.join("keep.tmp"),
                Ok(migration_status(EntryKind::File, 3, 103, false)),
            )
            .with_status(
                &root.join("drop.tmp"),
                Ok(migration_status(EntryKind::File, 4, 104, false)),
            )
            .with_status(
                &root.join("Alpha.txt"),
                Ok(migration_status(EntryKind::File, 5, 105, false)),
            )
            .with_status(
                &root.join("alpha.txt"),
                Ok(migration_status(EntryKind::File, 6, 106, false)),
            )
            .with_indexed_status(
                &same,
                1,
                Ok(migration_status(EntryKind::File, 10, 110, false)),
            )
            .with_indexed_status(
                &same,
                7,
                Ok(migration_status(EntryKind::File, 70, 170, false)),
            )
            .with_indexed_status(
                &same,
                12,
                Ok(migration_status(EntryKind::File, 120, 220, false)),
            )
            .with_status(
                &root.join("树.txt"),
                Ok(migration_status(EntryKind::File, 8, 108, false)),
            )
            .with_status(
                &root.join(&unpaired),
                Ok(migration_status(EntryKind::File, 9, 109, false)),
            )
            .with_status(
                &alpha_dir,
                Ok(migration_status(EntryKind::Directory, 0, 201, false)),
            )
            .with_status(
                &reparse_dir,
                Ok(migration_status(EntryKind::Directory, 0, 202, true)),
            )
            .with_status(
                &zulu_dir,
                Ok(migration_status(EntryKind::Directory, 0, 203, false)),
            )
            .with_directory(
                &alpha_dir,
                vec![MigrationReadItem::entry(&alpha_dir, 0, "inside-a.txt")],
            )
            .with_status(
                &alpha_dir.join("inside-a.txt"),
                Ok(migration_status(EntryKind::File, 21, 301, false)),
            )
            .with_directory(
                &zulu_dir,
                vec![MigrationReadItem::entry(&zulu_dir, 0, "inside-z.txt")],
            )
            .with_status(
                &zulu_dir.join("inside-z.txt"),
                Ok(migration_status(EntryKind::File, 22, 302, false)),
            )
            .with_file(&exact_gitignore, Ok(b"drop.tmp\n".to_vec()))
            .with_file(&case_variant, Ok(b"keep.tmp\n".to_vec()))
    }

    fn raw_path_units(path: &Path) -> Vec<u16> {
        path.as_os_str().encode_wide().collect()
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct FlatTreeNode {
        depth: usize,
        raw_path: Vec<u16>,
        display_name: String,
        kind: EntryKind,
        size: u64,
        modified: Option<SystemTime>,
        created: Option<SystemTime>,
    }

    fn flatten_tree(node: &TreeNode, depth: usize, output: &mut Vec<FlatTreeNode>) {
        output.push(FlatTreeNode {
            depth,
            raw_path: raw_path_units(&node.path),
            display_name: node.name.clone(),
            kind: node.kind,
            size: node.metadata.size,
            modified: node.metadata.modified,
            created: node.metadata.created,
        });
        for child in &node.children {
            flatten_tree(child, depth + 1, output);
        }
    }

    fn expected_file_order(reverse: bool) -> Vec<(OsString, u64, u64)> {
        let mut expected = vec![
            (OsString::from(".GITIGNORE"), 2, 102),
            (OsString::from(".gitignore"), 1, 101),
            (OsString::from("Alpha.txt"), 5, 105),
            (OsString::from("alpha.txt"), 6, 106),
            (OsString::from("keep.tmp"), 3, 103),
            (OsString::from("same.txt"), 10, 110),
            (OsString::from("same.txt"), 70, 170),
            (OsString::from("same.txt"), 120, 220),
            (OsString::from("树.txt"), 8, 108),
            (primary_unpaired_name(), 9, 109),
        ];
        if reverse {
            expected.reverse();
        }
        expected
    }

    fn expected_directory_order(reverse: bool) -> Vec<&'static str> {
        if reverse {
            vec!["zulu-dir", "middle-link", "alpha-dir"]
        } else {
            vec!["alpha-dir", "middle-link", "zulu-dir"]
        }
    }

    fn expected_flat_node(
        path: PathBuf,
        depth: usize,
        kind: EntryKind,
        size: u64,
        seconds: u64,
    ) -> FlatTreeNode {
        FlatTreeNode {
            depth,
            raw_path: raw_path_units(&path),
            display_name: path
                .file_name()
                .unwrap_or_else(|| path.as_os_str())
                .to_string_lossy()
                .into_owned(),
            kind,
            size,
            modified: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)),
            created: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds + 1)),
        }
    }

    fn expected_tree_projection(root: &Path, reverse: bool) -> Vec<FlatTreeNode> {
        let mut expected = vec![expected_flat_node(
            root.to_path_buf(),
            0,
            EntryKind::Directory,
            0,
            1_000,
        )];
        for (name, size, seconds) in expected_file_order(reverse) {
            expected.push(expected_flat_node(
                root.join(name),
                1,
                EntryKind::File,
                size,
                seconds,
            ));
        }
        for name in expected_directory_order(reverse) {
            let (seconds, child) = match name {
                "alpha-dir" => (201, Some(("inside-a.txt", 21, 301))),
                "middle-link" => (202, None),
                "zulu-dir" => (203, Some(("inside-z.txt", 22, 302))),
                _ => unreachable!(),
            };
            let directory = root.join(name);
            expected.push(expected_flat_node(
                directory.clone(),
                1,
                EntryKind::Directory,
                0,
                seconds,
            ));
            if let Some((child_name, size, child_seconds)) = child {
                expected.push(expected_flat_node(
                    directory.join(child_name),
                    2,
                    EntryKind::File,
                    size,
                    child_seconds,
                ));
            }
        }
        expected
    }

    fn sorted_path_log(mut paths: Vec<PathBuf>) -> Vec<Vec<u16>> {
        let mut units: Vec<_> = paths.drain(..).map(|path| raw_path_units(&path)).collect();
        units.sort();
        units
    }

    fn sorted_status_log(mut statuses: Vec<(PathBuf, usize)>) -> Vec<(Vec<u16>, usize)> {
        let mut projected: Vec<_> = statuses
            .drain(..)
            .map(|(path, index)| (raw_path_units(&path), index))
            .collect();
        projected.sort();
        projected
    }

    fn expected_primary_status_log(root: &Path) -> Vec<(Vec<u16>, usize)> {
        sorted_status_log(vec![
            (root.to_path_buf(), 0),
            (root.join(".gitignore"), 90),
            (root.join(".GITIGNORE"), 91),
            (root.join("keep.tmp"), 80),
            (root.join("drop.tmp"), 81),
            (root.join("Alpha.txt"), 70),
            (root.join("alpha.txt"), 71),
            (root.join("same.txt"), 7),
            (root.join("same.txt"), 12),
            (root.join("same.txt"), 1),
            (root.join("树.txt"), 60),
            (root.join(primary_unpaired_name()), 61),
            (root.join("alpha-dir"), 40),
            (root.join("middle-link"), 41),
            (root.join("zulu-dir"), 42),
            (root.join("alpha-dir").join("inside-a.txt"), 0),
            (root.join("zulu-dir").join("inside-z.txt"), 0),
        ])
    }

    fn sorted_exclusion_log(mut calls: Vec<(PathBuf, PathBuf)>) -> Vec<(Vec<u16>, Vec<u16>)> {
        let mut projected: Vec<_> = calls
            .drain(..)
            .map(|(parent, entry)| (raw_path_units(&parent), raw_path_units(&entry)))
            .collect();
        projected.sort();
        projected
    }

    fn expected_primary_exclusion_log(root: &Path) -> Vec<(Vec<u16>, Vec<u16>)> {
        let mut calls = vec![
            (root.to_path_buf(), root.join(".gitignore")),
            (root.to_path_buf(), root.join(".GITIGNORE")),
            (root.to_path_buf(), root.join("keep.tmp")),
            (root.to_path_buf(), root.join("drop.tmp")),
            (root.to_path_buf(), root.join("Alpha.txt")),
            (root.to_path_buf(), root.join("alpha.txt")),
            (root.to_path_buf(), root.join("same.txt")),
            (root.to_path_buf(), root.join("same.txt")),
            (root.to_path_buf(), root.join("same.txt")),
            (root.to_path_buf(), root.join("树.txt")),
            (root.to_path_buf(), root.join(primary_unpaired_name())),
            (root.to_path_buf(), root.join("alpha-dir")),
            (root.to_path_buf(), root.join("middle-link")),
            (root.to_path_buf(), root.join("zulu-dir")),
        ];
        calls.push((
            root.join("alpha-dir"),
            root.join("alpha-dir").join("inside-a.txt"),
        ));
        calls.push((
            root.join("zulu-dir"),
            root.join("zulu-dir").join("inside-z.txt"),
        ));
        sorted_exclusion_log(calls)
    }

    #[test]
    fn legacy_walkers_share_one_reader_kernel() {
        let root = PathBuf::from(r"C:\synthetic\primary");
        let expected_directories = sorted_path_log(vec![
            root.clone(),
            root.join("alpha-dir"),
            root.join("zulu-dir"),
        ]);
        let reader = primary_reader(&root, true);
        let exclusions = MigrationExclusions::default();
        let clock = SequenceClock::with_duration(Duration::from_millis(13));
        let services = migration_services(&reader, &exclusions, &clock);
        let config = migration_config(&root);

        let outcome = scan_with_services(&config, &services).unwrap();
        assert_eq!(outcome.visible_stats.directories, 3);
        assert_eq!(outcome.visible_stats.files, 12);
        assert!(outcome.complete);
        assert!(outcome.diagnostics.is_empty());

        let calls = reader.calls();
        assert_eq!(
            sorted_path_log(calls.directory_reads),
            expected_directories,
            "one kernel directory read per visited directory"
        );
        assert_eq!(
            sorted_status_log(calls.statuses),
            expected_primary_status_log(&root),
            "every raw entry is statused exactly once and child metadata is inherited"
        );
        assert_eq!(calls.file_reads, vec![root.join(".gitignore")]);
        assert!(!calls.file_reads.contains(&root.join(".GITIGNORE")));
        assert_eq!(
            sorted_exclusion_log(exclusions.calls()),
            expected_primary_exclusion_log(&root),
            "every enumerated entry receives exactly one exclusion check"
        );
        assert_eq!(clock.call_count(), 2);
    }

    #[test]
    fn legacy_walkers_preserve_exact_tree_events_and_stats() {
        let root = PathBuf::from(r"C:\synthetic\projection");
        for reverse in [false, true] {
            let mut config = migration_config(&root);
            config.render.reverse_sort = reverse;

            let batch_reader = primary_reader(&root, !reverse);
            let batch_exclusions = MigrationExclusions::default();
            let batch_clock = SequenceClock::with_duration(Duration::from_millis(21));
            let batch = scan_with_services(
                &config,
                &migration_services(&batch_reader, &batch_exclusions, &batch_clock),
            )
            .unwrap();
            let mut tree_projection = Vec::new();
            flatten_tree(&batch.value, 0, &mut tree_projection);
            assert_eq!(tree_projection, expected_tree_projection(&root, reverse));
            assert_eq!(batch.visible_stats.directories, 3);
            assert_eq!(batch.visible_stats.files, 12);
            assert_eq!(batch.duration, Duration::from_millis(21));
            assert!(batch.complete);
            assert!(batch.diagnostics.is_empty());
        }
    }

    #[test]
    fn legacy_walkers_map_root_status_and_preserve_root_metadata() {
        let root = PathBuf::from(r"C:\synthetic\root-matrix");
        let run_error = |policy: ErrorPolicy,
                         status: Result<MetadataSnapshot, MigrationFailure>,
                         open: Option<MigrationFailure>| {
            let mut reader = MigrationReader::default().with_status(&root, status);
            reader = if let Some(failure) = open {
                reader.with_directory_error(&root, failure)
            } else {
                reader.with_directory(&root, Vec::new())
            };
            let exclusions = MigrationExclusions::default();
            let clock = SequenceClock::with_duration(Duration::from_millis(1));
            let mut config = migration_config(&root);
            config.scan.error_policy = policy;
            let result =
                scan_with_services(&config, &migration_services(&reader, &exclusions, &clock))
                    .map(|_| ());
            (
                result.expect_err("root matrix case must fail"),
                reader.calls(),
                clock.call_count(),
            )
        };

        for policy in [ErrorPolicy::Strict, ErrorPolicy::Warn, ErrorPolicy::Ignore] {
            let (not_found, calls, clock_calls) = run_error(
                policy,
                Err(MigrationFailure::kind(
                    io::ErrorKind::NotFound,
                    "root missing",
                )),
                None,
            );
            assert!(matches!(
                not_found,
                TreeppError::Scan(ScanError::PathNotFound { path }) if path == root
            ));
            assert_eq!(calls.statuses, vec![(root.clone(), 0)]);
            assert!(calls.directory_reads.is_empty());
            assert_eq!(clock_calls, 1);

            let (denied, calls, _) = run_error(
                policy,
                Err(MigrationFailure::kind(
                    io::ErrorKind::PermissionDenied,
                    "root denied",
                )),
                None,
            );
            assert!(matches!(
                denied,
                TreeppError::Scan(ScanError::PermissionDenied { path }) if path == root
            ));
            assert_eq!(calls.statuses, vec![(root.clone(), 0)]);
            assert!(calls.directory_reads.is_empty());

            let (metadata, calls, _) = run_error(
                policy,
                Err(MigrationFailure::kind(
                    io::ErrorKind::Other,
                    "root metadata other",
                )),
                None,
            );
            match metadata {
                TreeppError::Scan(ScanError::MetadataFailed { path, source }) => {
                    assert_eq!(path, root);
                    assert_eq!(source.kind(), io::ErrorKind::Other);
                    assert_eq!(source.raw_os_error(), None);
                    assert_eq!(source.to_string(), "root metadata other");
                }
                other => panic!("expected root MetadataFailed, got {other:?}"),
            }
            assert_eq!(calls.statuses, vec![(root.clone(), 0)]);
            assert!(calls.directory_reads.is_empty());

            let raw_metadata_source = MigrationFailure::raw(123);
            let expected_raw_metadata_source = raw_metadata_source.clone().into_io();
            let (raw_metadata, calls, _) = run_error(policy, Err(raw_metadata_source), None);
            match raw_metadata {
                TreeppError::Scan(ScanError::MetadataFailed { path, source }) => {
                    assert_eq!(path, root);
                    assert_eq!(source.kind(), expected_raw_metadata_source.kind());
                    assert_eq!(source.raw_os_error(), Some(123));
                    assert_eq!(source.to_string(), expected_raw_metadata_source.to_string());
                }
                other => panic!("expected raw root MetadataFailed, got {other:?}"),
            }
            assert_eq!(calls.statuses, vec![(root.clone(), 0)]);
            assert!(calls.directory_reads.is_empty());

            let (not_directory, calls, _) = run_error(
                policy,
                Ok(migration_status(EntryKind::File, 88, 50, false)),
                None,
            );
            assert!(matches!(
                not_directory,
                TreeppError::Scan(ScanError::NotADirectory { path }) if path == root
            ));
            assert_eq!(calls.statuses, vec![(root.clone(), 0)]);
            assert!(calls.directory_reads.is_empty());

            for (failure, expected_kind) in [
                (
                    MigrationFailure::kind(io::ErrorKind::NotFound, "open missing"),
                    io::ErrorKind::NotFound,
                ),
                (
                    MigrationFailure::kind(io::ErrorKind::PermissionDenied, "open denied"),
                    io::ErrorKind::PermissionDenied,
                ),
            ] {
                let (error, calls, _) = run_error(
                    policy,
                    Ok(migration_status(EntryKind::Directory, 0, 60, false)),
                    Some(failure),
                );
                match expected_kind {
                    io::ErrorKind::NotFound => assert!(matches!(
                        error,
                        TreeppError::Scan(ScanError::PathNotFound { path }) if path == root
                    )),
                    io::ErrorKind::PermissionDenied => assert!(matches!(
                        error,
                        TreeppError::Scan(ScanError::PermissionDenied { path }) if path == root
                    )),
                    _ => unreachable!(),
                }
                assert_eq!(calls.statuses, vec![(root.clone(), 0)]);
                assert_eq!(calls.directory_reads, vec![root.clone()]);
            }

            let (open_other, calls, _) = run_error(
                policy,
                Ok(migration_status(EntryKind::Directory, 0, 70, false)),
                Some(MigrationFailure::kind(
                    io::ErrorKind::Other,
                    "root open other",
                )),
            );
            match open_other {
                TreeppError::Scan(ScanError::ReadDirFailed { path, source }) => {
                    assert_eq!(path, root);
                    assert_eq!(source.kind(), io::ErrorKind::Other);
                    assert_eq!(source.raw_os_error(), None);
                    assert_eq!(source.to_string(), "root open other");
                }
                other => panic!("expected root Other ReadDirFailed, got {other:?}"),
            }
            assert_eq!(calls.statuses, vec![(root.clone(), 0)]);
            assert_eq!(calls.directory_reads, vec![root.clone()]);

            let raw_source = MigrationFailure::raw(123);
            let expected_source = raw_source.clone().into_io();
            let (raw_open, calls, _) = run_error(
                policy,
                Ok(migration_status(EntryKind::Directory, 0, 70, false)),
                Some(raw_source),
            );
            match raw_open {
                TreeppError::Scan(ScanError::ReadDirFailed { path, source }) => {
                    assert_eq!(path, root);
                    assert_eq!(source.kind(), expected_source.kind());
                    assert_eq!(source.raw_os_error(), Some(123));
                    assert_eq!(source.to_string(), expected_source.to_string());
                }
                other => panic!("expected root ReadDirFailed, got {other:?}"),
            }
            assert_eq!(calls.statuses, vec![(root.clone(), 0)]);
            assert_eq!(calls.directory_reads, vec![root.clone()]);
        }

        let requested_reader = MigrationReader::default()
            .with_status(
                &root,
                Ok(migration_status(EntryKind::Directory, 999, 800, false)),
            )
            .with_directory(&root, Vec::new());
        let exclusions = MigrationExclusions::default();
        let clock = SequenceClock::with_duration(Duration::from_millis(2));
        let requested = scan_with_services(
            &migration_config(&root),
            &migration_services(&requested_reader, &exclusions, &clock),
        )
        .unwrap();
        assert_eq!(requested.value.metadata.size, 0);
        assert_eq!(
            requested.value.metadata.modified,
            Some(SystemTime::UNIX_EPOCH + Duration::from_secs(800))
        );
        assert_eq!(
            requested.value.metadata.created,
            Some(SystemTime::UNIX_EPOCH + Duration::from_secs(801))
        );

        let unrequested_reader = MigrationReader::default()
            .with_status(
                &root,
                Ok(migration_status(EntryKind::Directory, 999, 900, false)),
            )
            .with_directory(&root, Vec::new());
        let unrequested_clock = SequenceClock::with_duration(Duration::from_millis(3));
        let unrequested = scan_with_services(
            &Config::with_root(root.clone()),
            &migration_services(&unrequested_reader, &exclusions, &unrequested_clock),
        )
        .unwrap();
        assert_eq!(unrequested.value.metadata.size, 0);
        assert_eq!(unrequested.value.metadata.modified, None);
        assert_eq!(unrequested.value.metadata.created, None);
    }

    #[test]
    fn legacy_walkers_use_injected_clock_at_legacy_boundaries() {
        let root = PathBuf::from(r"C:\synthetic\timing");
        let config = migration_config(&root);
        let exclusions = MigrationExclusions::default();

        let batch_reader = primary_reader(&root, true);
        let batch_clock = SequenceClock::with_duration(Duration::from_millis(37));
        let batch = scan_with_services(
            &config,
            &migration_services(&batch_reader, &exclusions, &batch_clock),
        )
        .unwrap();
        assert_eq!(batch.duration, Duration::from_millis(37));
        assert_eq!(batch_clock.call_count(), 2);
    }

    #[test]
    fn legacy_walkers_keep_discovered_directory_on_nested_read_failure() {
        let root = PathBuf::from(r"C:\synthetic\nested-open");
        let broken = root.join("broken");
        let make_reader = || {
            MigrationReader::default()
                .with_status(
                    &root,
                    Ok(migration_status(EntryKind::Directory, 0, 10, false)),
                )
                .with_directory(&root, vec![MigrationReadItem::entry(&root, 0, "broken")])
                .with_status(
                    &broken,
                    Ok(migration_status(EntryKind::Directory, 0, 20, false)),
                )
                .with_directory_error(
                    &broken,
                    MigrationFailure::kind(io::ErrorKind::PermissionDenied, "nested denied"),
                )
        };

        for policy in [ErrorPolicy::Warn, ErrorPolicy::Ignore] {
            let mut config = migration_config(&root);
            config.scan.respect_gitignore = false;
            config.scan.error_policy = policy;
            let exclusions = MigrationExclusions::default();

            let batch_reader = make_reader();
            let batch_clock = SequenceClock::with_duration(Duration::from_millis(5));
            let batch = scan_with_services(
                &config,
                &migration_services(&batch_reader, &exclusions, &batch_clock),
            )
            .unwrap();
            assert_eq!(batch.value.children.len(), 1);
            assert_eq!(batch.value.children[0].path, broken);
            assert_eq!(batch.value.children[0].kind, EntryKind::Directory);
            assert!(batch.value.children[0].children.is_empty());
            assert_eq!(batch.visible_stats.directories, 1);
            assert_eq!(batch.visible_stats.files, 0);
            assert!(!batch.complete);

            match policy {
                ErrorPolicy::Warn => {
                    assert_eq!(batch.diagnostics.len(), 1);
                    assert_eq!(batch.diagnostics[0].path, broken);
                    assert_eq!(
                        batch.diagnostics[0].operation,
                        DiagnosticOperation::ReadDirectory
                    );
                    assert_eq!(batch.diagnostics[0].kind, DiagnosticKind::PermissionDenied);
                }
                ErrorPolicy::Ignore => {
                    assert!(batch.diagnostics.is_empty());
                }
                ErrorPolicy::Strict => unreachable!(),
            }
        }
    }

    fn expected_policy_directory_order(reverse: bool) -> [(&'static str, u64); 2] {
        if reverse {
            [("zulu-child", 30), ("alpha-child", 20)]
        } else {
            [("alpha-child", 20), ("zulu-child", 30)]
        }
    }

    fn expected_policy_tree_projection(root: &Path, reverse: bool) -> Vec<FlatTreeNode> {
        let mut expected = vec![expected_flat_node(
            root.to_path_buf(),
            0,
            EntryKind::Directory,
            0,
            10,
        )];
        expected.extend(expected_policy_directory_order(reverse).into_iter().map(
            |(name, seconds)| {
                expected_flat_node(root.join(name), 1, EntryKind::Directory, 0, seconds)
            },
        ));
        expected
    }

    #[test]
    fn legacy_walkers_preserve_incomplete_warn_and_ignore_sidecars() {
        let root = PathBuf::from(r"C:\synthetic\policy");
        let alpha = root.join("alpha-child");
        let zulu = root.join("zulu-child");
        let bad_alpha = alpha.join("bad.txt");
        let make_reader = || {
            MigrationReader::default()
                .with_status(
                    &root,
                    Ok(migration_status(EntryKind::Directory, 0, 10, false)),
                )
                .with_directory(
                    &root,
                    vec![
                        MigrationReadItem::entry(&root, 8, "zulu-child"),
                        MigrationReadItem::Error(MigrationFailure::kind(
                            io::ErrorKind::Other,
                            "root iterator",
                        )),
                        MigrationReadItem::entry(&root, 2, "alpha-child"),
                    ],
                )
                .with_status(
                    &alpha,
                    Ok(migration_status(EntryKind::Directory, 0, 20, false)),
                )
                .with_status(
                    &zulu,
                    Ok(migration_status(EntryKind::Directory, 0, 30, false)),
                )
                .with_directory(&alpha, vec![MigrationReadItem::entry(&alpha, 0, "bad.txt")])
                .with_status(
                    &bad_alpha,
                    Err(MigrationFailure::kind(
                        io::ErrorKind::PermissionDenied,
                        "alpha metadata",
                    )),
                )
                .with_directory_error(
                    &zulu,
                    MigrationFailure::kind(io::ErrorKind::NotFound, "zulu vanished"),
                )
        };
        let expected_diagnostics = vec![
            Diagnostic {
                path: root.clone(),
                operation: DiagnosticOperation::ReadEntry,
                kind: DiagnosticKind::Io,
                message: "root iterator".to_string(),
                os_code: None,
            },
            Diagnostic {
                path: bad_alpha.clone(),
                operation: DiagnosticOperation::Metadata,
                kind: DiagnosticKind::PermissionDenied,
                message: "alpha metadata".to_string(),
                os_code: None,
            },
            Diagnostic {
                path: zulu.clone(),
                operation: DiagnosticOperation::ReadDirectory,
                kind: DiagnosticKind::NotFound,
                message: "zulu vanished".to_string(),
                os_code: None,
            },
        ];

        for reverse in [false, true] {
            let reader = make_reader();
            let exclusions = MigrationExclusions::default();
            let clock = SequenceClock::with_duration(Duration::from_millis(7));
            let mut config = migration_config(&root);
            config.scan.respect_gitignore = false;
            config.scan.error_policy = ErrorPolicy::Warn;
            config.render.reverse_sort = reverse;
            let outcome =
                scan_with_services(&config, &migration_services(&reader, &exclusions, &clock))
                    .unwrap();
            let mut tree_projection = Vec::new();
            flatten_tree(&outcome.value, 0, &mut tree_projection);
            assert_eq!(
                tree_projection,
                expected_policy_tree_projection(&root, reverse)
            );
            assert_eq!(outcome.visible_stats.directories, 2);
            assert_eq!(outcome.visible_stats.files, 0);
            assert_eq!(outcome.diagnostics, expected_diagnostics);
            assert!(!outcome.complete);
        }

        for reverse in [false, true] {
            let reader = make_reader();
            let exclusions = MigrationExclusions::default();
            let clock = SequenceClock::with_duration(Duration::from_millis(8));
            let mut config = migration_config(&root);
            config.scan.respect_gitignore = false;
            config.scan.error_policy = ErrorPolicy::Ignore;
            config.render.reverse_sort = reverse;
            let outcome =
                scan_with_services(&config, &migration_services(&reader, &exclusions, &clock))
                    .unwrap();
            let mut tree_projection = Vec::new();
            flatten_tree(&outcome.value, 0, &mut tree_projection);
            assert_eq!(
                tree_projection,
                expected_policy_tree_projection(&root, reverse)
            );
            assert_eq!(outcome.visible_stats.directories, 2);
            assert_eq!(outcome.visible_stats.files, 0);
            assert!(outcome.diagnostics.is_empty());
            assert!(!outcome.complete);
        }

        let strict_root = PathBuf::from(r"C:\synthetic\strict-numeric");
        let faulty = strict_root.join("alpha-child");
        let gitignore = faulty.join(".gitignore");
        let lines = [
            "*.tmp", "[z-a]two", "# 3", "# 4", "# 5", "# 6", "# 7", "# 8", "# 9", "[z-a]ten",
        ];
        let reader = MigrationReader::default()
            .with_status(
                &strict_root,
                Ok(migration_status(EntryKind::Directory, 0, 40, false)),
            )
            .with_directory(
                &strict_root,
                vec![MigrationReadItem::entry(&strict_root, 0, "alpha-child")],
            )
            .with_status(
                &faulty,
                Ok(migration_status(EntryKind::Directory, 0, 41, false)),
            )
            .with_directory(
                &faulty,
                vec![MigrationReadItem::entry(&faulty, 0, ".gitignore")],
            )
            .with_status(
                &gitignore,
                Ok(migration_status(EntryKind::File, 1, 42, false)),
            )
            .with_file(&gitignore, Ok(lines.join("\n").into_bytes()));
        let exclusions = MigrationExclusions::default();
        let clock = SequenceClock::with_duration(Duration::from_millis(9));
        let mut config = migration_config(&strict_root);
        config.scan.error_policy = ErrorPolicy::Strict;
        let result = scan_with_services(&config, &migration_services(&reader, &exclusions, &clock))
            .map(|_| ());
        let diagnostic = match result.expect_err("strict parse must fail") {
            TreeppError::Scan(ScanError::DiagnosticFailure { diagnostic }) => diagnostic,
            other => panic!("expected strict diagnostic failure, got {other:?}"),
        };
        assert_eq!(diagnostic.path, gitignore);
        assert_eq!(diagnostic.operation, DiagnosticOperation::GitignoreParse);
        assert!(
            diagnostic.message.starts_with("line 2:"),
            "strict walker applied a second lexical policy pass: {}",
            diagnostic.message
        );
    }

    #[test]
    fn legacy_walkers_never_recurse_directory_reparse_points() {
        let root = PathBuf::from(r"C:\synthetic\reparse");
        let alpha = root.join("alpha");
        let link = root.join("middle-link");
        let zulu = root.join("zulu");
        let make_reader = || {
            MigrationReader::default()
                .with_status(
                    &root,
                    Ok(migration_status(EntryKind::Directory, 0, 10, false)),
                )
                .with_directory(
                    &root,
                    vec![
                        MigrationReadItem::entry(&root, 9, "zulu"),
                        MigrationReadItem::entry(&root, 5, "middle-link"),
                        MigrationReadItem::entry(&root, 1, "alpha"),
                    ],
                )
                .with_status(
                    &alpha,
                    Ok(migration_status(EntryKind::Directory, 0, 20, false)),
                )
                .with_status(
                    &link,
                    Ok(migration_status(EntryKind::Directory, 0, 21, true)),
                )
                .with_status(
                    &zulu,
                    Ok(migration_status(EntryKind::Directory, 0, 22, false)),
                )
                .with_directory(&alpha, Vec::new())
                .with_directory(&zulu, Vec::new())
        };

        for reverse in [false, true] {
            let mut config = migration_config(&root);
            config.scan.respect_gitignore = false;
            config.render.reverse_sort = reverse;
            let exclusions = MigrationExclusions::default();

            let batch_reader = make_reader();
            let batch_clock = SequenceClock::with_duration(Duration::from_millis(1));
            let batch = scan_with_services(
                &config,
                &migration_services(&batch_reader, &exclusions, &batch_clock),
            )
            .unwrap();
            let actual: Vec<_> = batch
                .value
                .children
                .iter()
                .map(|child| child.path.clone())
                .collect();
            let expected = if reverse {
                vec![zulu.clone(), link.clone(), alpha.clone()]
            } else {
                vec![alpha.clone(), link.clone(), zulu.clone()]
            };
            assert_eq!(actual, expected);
            assert!(
                !batch_reader.calls().directory_reads.contains(&link),
                "Rayon recursion must keep the reparse leaf in place without reading it"
            );
        }
    }

    fn setup_test_dir() -> TempDir {
        let dir = TempDir::new().expect("创建临时目录失败");
        let root = dir.path();

        fs::create_dir(root.join("src")).unwrap();
        fs::create_dir(root.join("tests")).unwrap();
        fs::create_dir(root.join("empty")).unwrap();

        File::create(root.join("Cargo.toml"))
            .unwrap()
            .write_all(b"[package]")
            .unwrap();
        File::create(root.join("README.md"))
            .unwrap()
            .write_all(b"# Test")
            .unwrap();
        File::create(root.join("src/main.rs"))
            .unwrap()
            .write_all(b"fn main() {}")
            .unwrap();
        File::create(root.join("src/lib.rs"))
            .unwrap()
            .write_all(b"pub fn lib() {}")
            .unwrap();
        File::create(root.join("tests/test.rs"))
            .unwrap()
            .write_all(b"#[test]")
            .unwrap();

        dir
    }

    fn setup_gitignore_dir() -> TempDir {
        let dir = setup_test_dir();
        let root = dir.path();

        File::create(root.join(".gitignore"))
            .unwrap()
            .write_all(b"target/\n*.log\n")
            .unwrap();

        fs::create_dir(root.join("target")).unwrap();
        File::create(root.join("target/debug"))
            .unwrap()
            .write_all(b"")
            .unwrap();
        File::create(root.join("app.log"))
            .unwrap()
            .write_all(b"log")
            .unwrap();

        dir
    }

    fn setup_nested_gitignore_dir() -> TempDir {
        let dir = TempDir::new().expect("创建临时目录失败");
        let root = dir.path();

        fs::create_dir(root.join("level1")).unwrap();
        fs::create_dir(root.join("level1/level2")).unwrap();
        fs::create_dir(root.join("level1/level2/level3")).unwrap();

        File::create(root.join(".gitignore"))
            .unwrap()
            .write_all(b"*.tmp\n")
            .unwrap();

        File::create(root.join("level1/.gitignore"))
            .unwrap()
            .write_all(b"*.bak\n")
            .unwrap();

        File::create(root.join("level1/level2/.gitignore"))
            .unwrap()
            .write_all(b"*.cache\n")
            .unwrap();

        File::create(root.join("root.tmp"))
            .unwrap()
            .write_all(b"")
            .unwrap();
        File::create(root.join("root.txt"))
            .unwrap()
            .write_all(b"")
            .unwrap();

        File::create(root.join("level1/l1.tmp"))
            .unwrap()
            .write_all(b"")
            .unwrap();
        File::create(root.join("level1/l1.bak"))
            .unwrap()
            .write_all(b"")
            .unwrap();
        File::create(root.join("level1/l1.txt"))
            .unwrap()
            .write_all(b"")
            .unwrap();

        File::create(root.join("level1/level2/l2.tmp"))
            .unwrap()
            .write_all(b"")
            .unwrap();
        File::create(root.join("level1/level2/l2.bak"))
            .unwrap()
            .write_all(b"")
            .unwrap();
        File::create(root.join("level1/level2/l2.cache"))
            .unwrap()
            .write_all(b"")
            .unwrap();
        File::create(root.join("level1/level2/l2.txt"))
            .unwrap()
            .write_all(b"")
            .unwrap();

        File::create(root.join("level1/level2/level3/l3.tmp"))
            .unwrap()
            .write_all(b"")
            .unwrap();
        File::create(root.join("level1/level2/level3/l3.bak"))
            .unwrap()
            .write_all(b"")
            .unwrap();
        File::create(root.join("level1/level2/level3/l3.cache"))
            .unwrap()
            .write_all(b"")
            .unwrap();
        File::create(root.join("level1/level2/level3/l3.txt"))
            .unwrap()
            .write_all(b"")
            .unwrap();

        dir
    }

    fn collect_names(node: &TreeNode) -> Vec<String> {
        let mut names = vec![node.name.clone()];
        for child in &node.children {
            names.extend(collect_names(child));
        }
        names.sort();
        names
    }

    fn collect_paths(node: &TreeNode) -> Vec<PathBuf> {
        let mut paths = vec![node.path.clone()];
        for child in &node.children {
            paths.extend(collect_paths(child));
        }
        paths
    }

    struct ScriptedExclusionMatcher {
        failing_path: PathBuf,
        error_kind: io::ErrorKind,
        error_message: &'static str,
        visited: Mutex<Vec<PathBuf>>,
    }

    impl ScriptedExclusionMatcher {
        fn failing_at(path: PathBuf, error_message: &'static str) -> Self {
            Self {
                failing_path: path,
                error_kind: io::ErrorKind::Other,
                error_message,
                visited: Mutex::new(Vec::new()),
            }
        }

        fn visited(&self) -> Vec<PathBuf> {
            self.visited.lock().unwrap().clone()
        }
    }

    impl ExclusionMatcher for ScriptedExclusionMatcher {
        fn contains(&self, _parent: &Path, entry: &Path) -> io::Result<bool> {
            self.visited.lock().unwrap().push(entry.to_path_buf());
            if entry == self.failing_path {
                Err(io::Error::new(self.error_kind, self.error_message))
            } else {
                Ok(false)
            }
        }
    }

    struct RecordingStdDirectoryReader {
        inner: StdDirectoryReader,
        directory_reads: Mutex<Vec<PathBuf>>,
    }

    impl RecordingStdDirectoryReader {
        fn new() -> Self {
            Self {
                inner: StdDirectoryReader,
                directory_reads: Mutex::new(Vec::new()),
            }
        }

        fn directory_reads(&self) -> Vec<PathBuf> {
            self.directory_reads.lock().unwrap().clone()
        }
    }

    impl DirectoryReader for RecordingStdDirectoryReader {
        fn read_directory(&self, path: &Path) -> io::Result<DirectoryRead> {
            self.directory_reads
                .lock()
                .unwrap()
                .push(path.to_path_buf());
            self.inner.read_directory(path)
        }

        fn entry_status(&self, entry: &RawDirEntry) -> io::Result<MetadataSnapshot> {
            self.inner.entry_status(entry)
        }

        fn read_file(&self, path: &Path) -> io::Result<Vec<u8>> {
            self.inner.read_file(path)
        }
    }

    fn has_node_with_name(node: &TreeNode, name: &str) -> bool {
        if node.name == name {
            return true;
        }
        node.children.iter().any(|c| has_node_with_name(c, name))
    }

    fn count_files_in_tree(node: &TreeNode) -> usize {
        let self_count = if node.kind == EntryKind::File { 1 } else { 0 };
        self_count + node.children.iter().map(count_files_in_tree).sum::<usize>()
    }

    #[test]
    fn entry_kind_from_file_metadata() {
        let dir = TempDir::new().unwrap();
        let file_path = dir.path().join("test.txt");
        File::create(&file_path).unwrap();

        let file_meta = fs::symlink_metadata(&file_path).unwrap();
        assert_eq!(EntryKind::from_metadata(&file_meta), EntryKind::File);
    }

    #[test]
    fn entry_kind_from_directory_metadata() {
        let dir = TempDir::new().unwrap();
        let dir_meta = fs::symlink_metadata(dir.path()).unwrap();
        assert_eq!(EntryKind::from_metadata(&dir_meta), EntryKind::Directory);
    }

    #[test]
    fn entry_kind_equality_comparison() {
        assert_eq!(EntryKind::Directory, EntryKind::Directory);
        assert_eq!(EntryKind::File, EntryKind::File);
        assert_ne!(EntryKind::Directory, EntryKind::File);
    }

    #[test]
    fn entry_kind_hash_consistency() {
        use std::collections::HashSet;
        let mut set = HashSet::new();
        set.insert(EntryKind::File);
        set.insert(EntryKind::Directory);
        assert_eq!(set.len(), 2);
        set.insert(EntryKind::File);
        assert_eq!(set.len(), 2);
    }

    #[test]
    fn entry_metadata_default_values() {
        let meta = EntryMetadata::default();
        assert_eq!(meta.size, 0);
        assert!(meta.modified.is_none());
        assert!(meta.created.is_none());
    }

    #[test]
    fn entry_metadata_from_file_fs_metadata() {
        let dir = TempDir::new().unwrap();
        let file_path = dir.path().join("test.txt");
        File::create(&file_path)
            .unwrap()
            .write_all(b"hello world")
            .unwrap();

        let fs_meta = fs::symlink_metadata(&file_path).unwrap();
        let entry_meta = EntryMetadata::from_fs_metadata(&fs_meta);

        assert_eq!(entry_meta.size, 11);
        assert!(entry_meta.modified.is_some());
    }

    #[test]
    fn entry_metadata_directory_has_zero_size() {
        let dir = TempDir::new().unwrap();
        let fs_meta = fs::symlink_metadata(dir.path()).unwrap();
        let entry_meta = EntryMetadata::from_fs_metadata(&fs_meta);

        assert_eq!(entry_meta.size, 0);
    }

    #[test]
    fn entry_metadata_clone_preserves_values() {
        let meta = EntryMetadata {
            size: 42,
            modified: Some(SystemTime::UNIX_EPOCH),
            created: None,
        };
        let cloned = meta.clone();
        assert_eq!(cloned.size, 42);
        assert_eq!(cloned.modified, Some(SystemTime::UNIX_EPOCH));
    }

    #[test]
    fn tree_node_new_extracts_name_from_path() {
        let node = TreeNode::new(
            PathBuf::from("/test/main.rs"),
            EntryKind::File,
            EntryMetadata {
                size: 1024,
                ..Default::default()
            },
        );

        assert_eq!(node.name, "main.rs");
        assert_eq!(node.path, PathBuf::from("/test/main.rs"));
        assert_eq!(node.kind, EntryKind::File);
        assert_eq!(node.metadata.size, 1024);
        assert!(node.children.is_empty());
        assert!(node.disk_usage.is_none());
    }

    #[test]
    fn tree_node_new_handles_root_path() {
        let node = TreeNode::new(
            PathBuf::from("/"),
            EntryKind::Directory,
            EntryMetadata::default(),
        );
        assert_eq!(node.name, "/");
    }

    #[test]
    fn tree_node_with_children_sets_children() {
        let child = TreeNode::new(
            PathBuf::from("file.txt"),
            EntryKind::File,
            EntryMetadata::default(),
        );

        let node = TreeNode::with_children(
            PathBuf::from("dir"),
            EntryKind::Directory,
            EntryMetadata::default(),
            vec![child],
        );

        assert_eq!(node.name, "dir");
        assert_eq!(node.children.len(), 1);
        assert_eq!(node.children[0].name, "file.txt");
    }

    #[test]
    fn tree_node_count_files_single_file() {
        let node = TreeNode::new(
            PathBuf::from("file.txt"),
            EntryKind::File,
            EntryMetadata::default(),
        );
        assert_eq!(node.count_files(), 1);
    }

    #[test]
    fn tree_node_count_files_nested_structure() {
        let mut root = TreeNode::new(
            PathBuf::from("."),
            EntryKind::Directory,
            EntryMetadata::default(),
        );
        root.children.push(TreeNode::new(
            PathBuf::from("a.txt"),
            EntryKind::File,
            EntryMetadata::default(),
        ));
        root.children.push(TreeNode::new(
            PathBuf::from("b.txt"),
            EntryKind::File,
            EntryMetadata::default(),
        ));

        let mut subdir = TreeNode::new(
            PathBuf::from("sub"),
            EntryKind::Directory,
            EntryMetadata::default(),
        );
        subdir.children.push(TreeNode::new(
            PathBuf::from("c.txt"),
            EntryKind::File,
            EntryMetadata::default(),
        ));
        root.children.push(subdir);

        assert_eq!(root.count_files(), 3);
    }

    #[test]
    fn tree_node_count_files_directory_only() {
        let root = TreeNode::new(
            PathBuf::from("."),
            EntryKind::Directory,
            EntryMetadata::default(),
        );
        assert_eq!(root.count_files(), 0);
    }

    #[test]
    fn tree_node_count_directories_empty() {
        let root = TreeNode::new(
            PathBuf::from("."),
            EntryKind::Directory,
            EntryMetadata::default(),
        );
        assert_eq!(root.count_directories(), 0);
    }

    #[test]
    fn tree_node_count_directories_nested() {
        let mut root = TreeNode::new(
            PathBuf::from("."),
            EntryKind::Directory,
            EntryMetadata::default(),
        );

        let mut sub1 = TreeNode::new(
            PathBuf::from("sub1"),
            EntryKind::Directory,
            EntryMetadata::default(),
        );
        sub1.children.push(TreeNode::new(
            PathBuf::from("nested"),
            EntryKind::Directory,
            EntryMetadata::default(),
        ));

        root.children.push(sub1);
        root.children.push(TreeNode::new(
            PathBuf::from("sub2"),
            EntryKind::Directory,
            EntryMetadata::default(),
        ));

        assert_eq!(root.count_directories(), 3);
    }

    #[test]
    fn stream_entry_creation() {
        let entry = StreamEntry {
            path: PathBuf::from("src/main.rs"),
            name: "main.rs".to_string(),
            kind: EntryKind::File,
            metadata: EntryMetadata {
                size: 1024,
                ..Default::default()
            },
            depth: 1,
            is_last: true,
            is_file: true,
            has_more_dirs: false,
        };

        assert_eq!(entry.name, "main.rs");
        assert_eq!(entry.kind, EntryKind::File);
        assert_eq!(entry.depth, 1);
        assert!(entry.is_last);
        assert!(entry.is_file);
        assert!(!entry.has_more_dirs);
        assert_eq!(entry.metadata.size, 1024);
    }

    #[test]
    fn stream_entry_clone() {
        let entry = StreamEntry {
            path: PathBuf::from("test.txt"),
            name: "test.txt".to_string(),
            kind: EntryKind::File,
            metadata: EntryMetadata::default(),
            depth: 0,
            is_last: true,
            is_file: true,
            has_more_dirs: false,
        };
        let cloned = entry.clone();
        assert_eq!(cloned.name, "test.txt");
    }

    #[test]
    fn stream_event_entry_variant() {
        let entry = StreamEntry {
            path: PathBuf::from("test.txt"),
            name: "test.txt".to_string(),
            kind: EntryKind::File,
            metadata: EntryMetadata::default(),
            depth: 0,
            is_last: true,
            is_file: true,
            has_more_dirs: false,
        };
        let event = StreamEvent::Entry(entry);
        if let StreamEvent::Entry(e) = event {
            assert_eq!(e.name, "test.txt");
        } else {
            panic!("Expected Entry variant");
        }
    }

    #[test]
    fn stream_event_enter_dir_variant() {
        let event = StreamEvent::EnterDir { is_last: true };
        if let StreamEvent::EnterDir { is_last } = event {
            assert!(is_last);
        } else {
            panic!("Expected EnterDir variant");
        }
    }

    #[test]
    fn stream_event_leave_dir_variant() {
        let event = StreamEvent::LeaveDir;
        assert!(matches!(event, StreamEvent::LeaveDir));
    }

    #[test]
    fn gitignore_chain_new_empty() {
        let chain = GitignoreChain::new();
        assert!(!chain.is_ignored(Path::new("test.txt"), false));
        assert!(!chain.is_ignored(Path::new("anything"), true));
    }

    #[test]
    fn gitignore_chain_with_child_creates_independent_chain() {
        let chain1 = GitignoreChain::new();
        let chain2 = chain1.clone();
        assert_eq!(chain1.rules.len(), chain2.rules.len());
    }

    #[test]
    fn gitignore_chain_is_ignored_basic() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let mut builder = GitignoreBuilder::new(root);
        builder.add_line(None, "*.log").unwrap();
        let gi = builder.build().unwrap();
        let chain = GitignoreChain::new().with_child(Arc::new(gi));

        assert!(chain.is_ignored(&root.join("test.log"), false));
        assert!(!chain.is_ignored(&root.join("test.txt"), false));
    }

    #[test]
    fn compile_pattern_basic() {
        let pattern = compile_pattern("*.rs").expect("编译失败");
        assert!(pattern.matches("main.rs"));
        assert!(pattern.matches("lib.rs"));
        assert!(!pattern.matches("main.txt"));
    }

    #[test]
    fn compile_pattern_invalid() {
        let result = compile_pattern("[invalid");
        assert!(result.is_err());

        if let Err(MatchError::InvalidPattern { pattern, .. }) = result {
            assert_eq!(pattern, "[invalid");
        } else {
            panic!("Expected InvalidPattern error");
        }
    }

    #[test]
    fn compile_pattern_complex_glob() {
        let pattern = compile_pattern("test_*.rs").unwrap();
        assert!(pattern.matches("test_foo.rs"));
        assert!(!pattern.matches("foo_test.rs"));
    }

    #[test]
    fn compiled_rules_should_include_with_pattern() {
        let mut config = Config::default();
        config.matching.include_patterns = vec!["*.rs".to_string()];

        let rules = CompiledRules::compile(&config).unwrap();

        assert!(rules.should_include("main.rs", false));
        assert!(!rules.should_include("main.txt", false));
    }

    #[test]
    fn compiled_rules_should_include_no_patterns() {
        let config = Config::default();
        let rules = CompiledRules::compile(&config).unwrap();

        assert!(rules.should_include("any.rs", false));
        assert!(rules.should_include("any.txt", false));
    }

    #[test]
    fn compiled_rules_should_include_directory_always() {
        let mut config = Config::default();
        config.matching.include_patterns = vec!["*.rs".to_string()];

        let rules = CompiledRules::compile(&config).unwrap();

        assert!(rules.should_include("src", true));
        assert!(rules.should_include("tests", true));
    }

    #[test]
    fn compiled_rules_should_exclude_no_patterns() {
        let config = Config::default();
        let rules = CompiledRules::compile(&config).unwrap();

        assert!(!rules.should_exclude("any.rs"));
        assert!(!rules.should_exclude("any.txt"));
    }

    #[test]
    fn compiled_rules_should_exclude_with_pattern() {
        let mut config = Config::default();
        config.matching.exclude_patterns = vec!["*.log".to_string()];

        let rules = CompiledRules::compile(&config).unwrap();

        assert!(rules.should_exclude("app.log"));
        assert!(!rules.should_exclude("app.txt"));
    }

    #[test]
    fn compiled_rules_multiple_patterns() {
        let mut config = Config::default();
        config.matching.include_patterns = vec!["*.rs".to_string(), "*.toml".to_string()];
        config.matching.exclude_patterns = vec!["test_*".to_string()];

        let rules = CompiledRules::compile(&config).unwrap();

        assert!(rules.should_include("main.rs", false));
        assert!(rules.should_include("Cargo.toml", false));
        assert!(!rules.should_include("README.md", false));
        assert!(rules.should_exclude("test_foo.rs"));
    }

    #[test]
    fn windows_char_priority_ordering() {
        let (pri_dot, _) = windows_char_priority('.');
        let (pri_dash, _) = windows_char_priority('-');
        let (pri_digit, _) = windows_char_priority('5');
        let (pri_letter, _) = windows_char_priority('a');
        let (pri_underscore, _) = windows_char_priority('_');

        assert!(pri_dot < pri_digit, "dot should come before digit");
        assert!(pri_dash < pri_digit, "dash should come before digit");
        assert!(pri_digit < pri_letter, "digit should come before letter");
        assert!(
            pri_letter < pri_underscore,
            "letter should come before underscore"
        );
    }

    #[test]
    fn windows_char_priority_case_insensitive() {
        let (pri_upper, char_upper) = windows_char_priority('A');
        let (pri_lower, char_lower) = windows_char_priority('a');
        assert_eq!(pri_upper, pri_lower);
        assert_eq!(char_upper, char_lower);
    }

    #[test]
    fn windows_compare_names_underscore_after_letter() {
        assert_eq!(
            windows_compare_names("_test", "apple"),
            std::cmp::Ordering::Greater,
            "_test should come after apple"
        );
        assert_eq!(
            windows_compare_names("_zebra", "apple"),
            std::cmp::Ordering::Greater,
            "_zebra should come after apple"
        );
    }

    #[test]
    fn windows_compare_names_utf8_case() {
        assert_eq!(
            windows_compare_names("utf8parse", "utf8_iter"),
            std::cmp::Ordering::Less,
            "utf8parse should come before utf8_iter"
        );
    }

    #[test]
    fn windows_compare_names_special_chars_first() {
        assert_eq!(
            windows_compare_names(".hidden", "apple"),
            std::cmp::Ordering::Less,
            ".hidden should come before apple"
        );
        assert_eq!(
            windows_compare_names("-dash", "apple"),
            std::cmp::Ordering::Less,
            "-dash should come before apple"
        );
    }

    #[test]
    fn windows_compare_names_numbers_before_letters() {
        assert_eq!(
            windows_compare_names("123", "abc"),
            std::cmp::Ordering::Less,
            "123 should come before abc"
        );
        assert_eq!(
            windows_compare_names("1file", "afile"),
            std::cmp::Ordering::Less,
            "1file should come before afile"
        );
    }

    #[test]
    fn windows_compare_names_case_insensitive() {
        assert_eq!(
            windows_compare_names("Apple", "apple"),
            std::cmp::Ordering::Equal,
            "Apple and apple should be equal"
        );
        assert_eq!(
            windows_compare_names("ZEBRA", "apple"),
            std::cmp::Ordering::Greater,
            "ZEBRA should come after apple"
        );
    }

    #[test]
    fn windows_compare_names_length_matters() {
        assert_eq!(windows_compare_names("ab", "abc"), std::cmp::Ordering::Less);
        assert_eq!(
            windows_compare_names("abc", "ab"),
            std::cmp::Ordering::Greater
        );
    }

    #[test]
    fn sort_tree_by_name() {
        let mut root = TreeNode::new(
            PathBuf::from("."),
            EntryKind::Directory,
            EntryMetadata::default(),
        );
        root.children.push(TreeNode::new(
            PathBuf::from("zebra.txt"),
            EntryKind::File,
            EntryMetadata::default(),
        ));
        root.children.push(TreeNode::new(
            PathBuf::from("alpha.txt"),
            EntryKind::File,
            EntryMetadata::default(),
        ));
        root.children.push(TreeNode::new(
            PathBuf::from("beta.txt"),
            EntryKind::File,
            EntryMetadata::default(),
        ));

        sort_tree(&mut root, false);

        assert_eq!(root.children[0].name, "alpha.txt");
        assert_eq!(root.children[1].name, "beta.txt");
        assert_eq!(root.children[2].name, "zebra.txt");
    }

    #[test]
    fn sort_tree_reverse() {
        let mut root = TreeNode::new(
            PathBuf::from("."),
            EntryKind::Directory,
            EntryMetadata::default(),
        );
        root.children.push(TreeNode::new(
            PathBuf::from("a.txt"),
            EntryKind::File,
            EntryMetadata::default(),
        ));
        root.children.push(TreeNode::new(
            PathBuf::from("b.txt"),
            EntryKind::File,
            EntryMetadata::default(),
        ));
        root.children.push(TreeNode::new(
            PathBuf::from("c.txt"),
            EntryKind::File,
            EntryMetadata::default(),
        ));

        sort_tree(&mut root, true);

        assert_eq!(root.children[0].name, "c.txt");
        assert_eq!(root.children[1].name, "b.txt");
        assert_eq!(root.children[2].name, "a.txt");
    }

    #[test]
    fn sort_tree_files_before_dirs() {
        let mut root = TreeNode::new(
            PathBuf::from("."),
            EntryKind::Directory,
            EntryMetadata::default(),
        );
        root.children.push(TreeNode::new(
            PathBuf::from("dir"),
            EntryKind::Directory,
            EntryMetadata::default(),
        ));
        root.children.push(TreeNode::new(
            PathBuf::from("file.txt"),
            EntryKind::File,
            EntryMetadata::default(),
        ));

        sort_tree(&mut root, false);

        assert_eq!(root.children[0].kind, EntryKind::File);
        assert_eq!(root.children[1].kind, EntryKind::Directory);
    }

    #[test]
    fn sort_tree_recursive() {
        let mut root = TreeNode::new(
            PathBuf::from("."),
            EntryKind::Directory,
            EntryMetadata::default(),
        );

        let mut subdir = TreeNode::new(
            PathBuf::from("sub"),
            EntryKind::Directory,
            EntryMetadata::default(),
        );
        subdir.children.push(TreeNode::new(
            PathBuf::from("z.txt"),
            EntryKind::File,
            EntryMetadata::default(),
        ));
        subdir.children.push(TreeNode::new(
            PathBuf::from("a.txt"),
            EntryKind::File,
            EntryMetadata::default(),
        ));

        root.children.push(subdir);

        sort_tree(&mut root, false);

        assert_eq!(root.children[0].children[0].name, "a.txt");
        assert_eq!(root.children[0].children[1].name, "z.txt");
    }

    #[test]
    fn sort_tree_windows_style() {
        let mut root = TreeNode::new(
            PathBuf::from("."),
            EntryKind::Directory,
            EntryMetadata::default(),
        );

        let names = vec!["_underscore", "apple", ".dotfile", "123", "Banana"];
        for name in names {
            root.children.push(TreeNode::new(
                PathBuf::from(name),
                EntryKind::File,
                EntryMetadata::default(),
            ));
        }

        sort_tree(&mut root, false);

        let sorted_names: Vec<_> = root.children.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            sorted_names,
            vec![".dotfile", "123", "apple", "Banana", "_underscore"],
            "sort should follow Windows tree style"
        );
    }

    #[test]
    fn scan_basic() {
        let dir = setup_test_dir();
        let mut config = Config::with_root(dir.path().to_path_buf());
        config.scan.show_files = true;

        let stats = scan(&config, &ScanExclusions::default()).expect("扫描失败");

        assert_eq!(stats.visible_stats.directories, 3);
        assert_eq!(stats.visible_stats.files, 5);
    }

    #[test]
    fn output_session_batch_scan_excludes_requested_and_temporary_paths() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let keep_path = root.join("keep.txt");
        let output_path = root.join("tree.txt");
        fs::write(&keep_path, b"keep").unwrap();
        fs::write(&output_path, b"old output").unwrap();

        let mut config = Config::with_root(root.to_path_buf());
        config.scan.show_files = true;
        config.output.output_path = Some(output_path);
        let session = OutputSession::prepare(&config, io::sink(), false).unwrap();

        let stats = scan(&config, session.scan_exclusions()).unwrap();

        assert_eq!(
            collect_paths(&stats.value),
            vec![root.to_path_buf(), keep_path]
        );
        assert_eq!(stats.visible_stats.directories, 0);
        assert_eq!(stats.visible_stats.files, 1);
        drop(session);
    }

    #[test]
    fn output_session_streaming_scan_excludes_requested_and_temporary_paths() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let keep_path = root.join("keep.txt");
        let output_path = root.join("tree.txt");
        fs::write(&keep_path, b"keep").unwrap();
        fs::write(&output_path, b"old output").unwrap();

        let mut config = Config::with_root(root.to_path_buf());
        config.scan.show_files = true;
        config.output.output_path = Some(output_path);
        let session = OutputSession::prepare(&config, io::sink(), false).unwrap();
        let mut visited_paths = Vec::new();
        let mut callback_count = 0;

        let stats = scan_streaming(&config, session.scan_exclusions(), |event| {
            callback_count += 1;
            match event {
                StreamEvent::Entry(entry) => visited_paths.push(entry.path),
                StreamEvent::EnterDir { .. } | StreamEvent::LeaveDir => {
                    panic!("the fixture has no visible directories")
                }
            }
            Ok(StreamControl::Continue)
        })
        .unwrap();

        assert_eq!(visited_paths, vec![keep_path]);
        assert_eq!(callback_count, 1);
        assert_eq!(stats.visible_stats.directories, 0);
        assert_eq!(stats.visible_stats.files, 1);
        drop(session);
    }

    #[test]
    fn output_session_streaming_stop_success_is_terminal() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("a_parent")).unwrap();
        fs::write(root.join("a_parent/a_stop.txt"), b"stop").unwrap();
        fs::write(root.join("a_parent/z_after.txt"), b"later sibling").unwrap();
        fs::create_dir(root.join("a_parent/z_nested")).unwrap();
        fs::write(
            root.join("a_parent/z_nested/unreachable.txt"),
            b"nested after stop",
        )
        .unwrap();
        fs::create_dir(root.join("z_later_parent")).unwrap();
        fs::write(
            root.join("z_later_parent/unreachable.txt"),
            b"later root sibling",
        )
        .unwrap();

        let mut config = Config::with_root(root.to_path_buf());
        config.scan.show_files = true;
        let exclusions = ScanExclusions::default();
        let mut callbacks = Vec::new();

        let stats = scan_streaming(&config, &exclusions, |event| {
            let control = match event {
                StreamEvent::Entry(entry) => {
                    callbacks.push(format!("entry:{}", entry.name));
                    if entry.name == "a_stop.txt" {
                        StreamControl::StopSuccess
                    } else {
                        StreamControl::Continue
                    }
                }
                StreamEvent::EnterDir { .. } => {
                    callbacks.push("enter".to_string());
                    StreamControl::Continue
                }
                StreamEvent::LeaveDir => {
                    callbacks.push("leave".to_string());
                    StreamControl::Continue
                }
            };
            Ok(control)
        })
        .unwrap();

        assert_eq!(
            callbacks,
            vec!["entry:a_parent", "enter", "entry:a_stop.txt"]
        );
        assert_eq!(stats.visible_stats.directories, 1);
        assert_eq!(stats.visible_stats.files, 1);
    }

    #[test]
    fn output_session_callback_output_error_is_not_retyped() {
        let dir = TempDir::new().unwrap();
        let failing_path = dir.path().join("tree.txt");
        fs::write(dir.path().join("entry.txt"), b"entry").unwrap();

        let mut config = Config::with_root(dir.path().to_path_buf());
        config.scan.show_files = true;
        let exclusions = ScanExclusions::default();
        let mut callback_count = 0;

        let result = scan_streaming(&config, &exclusions, |_| {
            callback_count += 1;
            Err(TreeppError::from(OutputError::WriteFailed {
                path: failing_path.clone(),
                source: io::Error::new(io::ErrorKind::WriteZero, "injected callback write failure"),
            }))
        });

        assert_eq!(callback_count, 1);
        match result.unwrap_err() {
            TreeppError::Output(OutputError::WriteFailed { path, source }) => {
                assert_eq!(path, failing_path);
                assert_eq!(source.kind(), io::ErrorKind::WriteZero);
                assert_eq!(source.to_string(), "injected callback write failure");
            }
            other => panic!("callback error was retyped as {other:?}"),
        }
    }

    #[test]
    fn output_exclusion_error_from_rayon_child_is_not_swallowed() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let failing_path = root.join("a_child/error.txt");
        fs::create_dir(root.join("a_child")).unwrap();
        fs::write(&failing_path, b"error").unwrap();
        fs::create_dir(root.join("z_child")).unwrap();
        fs::write(root.join("z_child/keep.txt"), b"keep").unwrap();

        let mut config = Config::with_root(root.to_path_buf());
        config.scan.show_files = true;
        config.scan.thread_count = std::num::NonZeroUsize::new(4).unwrap();
        let matcher = ScriptedExclusionMatcher::failing_at(
            failing_path.clone(),
            "scripted Rayon exclusion identity failure",
        );
        let directories = RecordingStdDirectoryReader::new();
        let clock = SystemClock;
        let services = migration_services(&directories, &matcher, &clock);

        let result = scan_with_services(&config, &services);

        assert_eq!(
            matcher
                .visited()
                .iter()
                .filter(|path| *path == &failing_path)
                .count(),
            1
        );
        let directory_reads = directories.directory_reads();
        assert!(directory_reads.contains(&root.to_path_buf()));
        assert!(directory_reads.contains(&root.join("a_child")));
        match result.unwrap_err() {
            TreeppError::Scan(ScanError::ExclusionIdentityFailed { path, source }) => {
                assert_eq!(path, failing_path);
                assert_eq!(source.kind(), io::ErrorKind::Other);
                assert_eq!(
                    source.to_string(),
                    "scripted Rayon exclusion identity failure"
                );
            }
            other => panic!("Rayon exclusion error was swallowed or retyped as {other:?}"),
        }
    }

    #[test]
    fn output_exclusion_error_in_streaming_scan_precedes_callbacks() {
        let dir = TempDir::new().unwrap();
        let failing_path = dir.path().join("error.txt");
        fs::write(&failing_path, b"error").unwrap();
        fs::create_dir(dir.path().join("z_later")).unwrap();

        let mut config = Config::with_root(dir.path().to_path_buf());
        config.scan.show_files = true;
        let matcher = ScriptedExclusionMatcher::failing_at(
            failing_path.clone(),
            "scripted streaming exclusion identity failure",
        );
        let directories = RecordingStdDirectoryReader::new();
        let clock = SystemClock;
        let services = migration_services(&directories, &matcher, &clock);
        let mut callback_count = 0;

        let result = scan_streaming_with_services(&config, &services, |_| {
            callback_count += 1;
            Ok(StreamControl::Continue)
        });

        assert_eq!(callback_count, 0);
        assert_eq!(
            matcher
                .visited()
                .iter()
                .filter(|path| *path == &failing_path)
                .count(),
            1
        );
        assert_eq!(
            directories.directory_reads(),
            vec![dir.path().to_path_buf()]
        );
        match result.unwrap_err() {
            TreeppError::Scan(ScanError::ExclusionIdentityFailed { path, source }) => {
                assert_eq!(path, failing_path);
                assert_eq!(source.kind(), io::ErrorKind::Other);
                assert_eq!(
                    source.to_string(),
                    "scripted streaming exclusion identity failure"
                );
            }
            other => panic!("streaming exclusion error was retyped as {other:?}"),
        }
    }

    #[test]
    fn scan_dirs_only() {
        let dir = setup_test_dir();
        let config = Config::with_root(dir.path().to_path_buf());

        let stats = scan(&config, &ScanExclusions::default()).expect("扫描失败");

        assert_eq!(stats.visible_stats.directories, 3);
        assert_eq!(stats.visible_stats.files, 0);
    }

    #[test]
    fn scan_max_depth_zero() {
        let dir = setup_test_dir();
        let mut config = Config::with_root(dir.path().to_path_buf());
        config.scan.show_files = true;
        config.scan.max_depth = Some(0);

        let stats = scan(&config, &ScanExclusions::default()).expect("扫描失败");

        assert_eq!(stats.visible_stats.directories, 0);
        assert_eq!(stats.visible_stats.files, 0);
    }

    #[test]
    fn scan_max_depth_one() {
        let dir = setup_test_dir();
        let mut config = Config::with_root(dir.path().to_path_buf());
        config.scan.show_files = true;
        config.scan.max_depth = Some(1);

        let stats = scan(&config, &ScanExclusions::default()).expect("扫描失败");

        assert_eq!(stats.visible_stats.directories, 3);
        assert_eq!(stats.visible_stats.files, 2);
    }

    #[test]
    fn scan_with_include() {
        let dir = setup_test_dir();
        let mut config = Config::with_root(dir.path().to_path_buf());
        config.scan.show_files = true;
        config.matching.include_patterns = vec!["*.rs".to_string()];

        let stats = scan(&config, &ScanExclusions::default()).expect("扫描失败");

        assert_eq!(stats.visible_stats.files, 3);
    }

    #[test]
    fn scan_with_exclude() {
        let dir = setup_test_dir();
        let mut config = Config::with_root(dir.path().to_path_buf());
        config.scan.show_files = true;
        config.matching.exclude_patterns = vec!["*.md".to_string()];

        let stats = scan(&config, &ScanExclusions::default()).expect("扫描失败");

        assert_eq!(stats.visible_stats.files, 4);
        assert!(!has_node_with_name(&stats.value, "README.md"));
    }

    #[test]
    fn scan_nonexistent_path() {
        let config = Config::with_root(PathBuf::from("/nonexistent/path/12345"));
        let result = scan(&config, &ScanExclusions::default());
        assert!(result.is_err());
    }

    #[test]
    fn scan_file_as_root() {
        let dir = TempDir::new().unwrap();
        let file_path = dir.path().join("file.txt");
        File::create(&file_path).unwrap();

        let config = Config::with_root(file_path);
        let result = scan(&config, &ScanExclusions::default());
        assert!(result.is_err());
    }

    #[test]
    fn scan_with_gitignore() {
        let dir = setup_gitignore_dir();
        let mut config = Config::with_root(dir.path().to_path_buf());
        config.scan.show_files = true;
        config.scan.respect_gitignore = true;

        let stats = scan(&config, &ScanExclusions::default()).expect("扫描失败");

        assert!(!has_node_with_name(&stats.value, "target"));
        assert!(!has_node_with_name(&stats.value, "app.log"));
        assert!(has_node_with_name(&stats.value, "Cargo.toml"));
    }

    #[test]
    fn scan_without_gitignore() {
        let dir = setup_gitignore_dir();
        let mut config = Config::with_root(dir.path().to_path_buf());
        config.scan.show_files = true;
        config.scan.respect_gitignore = false;
        config.scan.auto_exclude = false;

        let stats = scan(&config, &ScanExclusions::default()).expect("扫描失败");

        assert!(has_node_with_name(&stats.value, "target"));
        assert!(has_node_with_name(&stats.value, "app.log"));
    }

    #[test]
    fn scan_auto_exclude_filters_common_generated_directories_when_enabled() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".git/objects")).unwrap();
        fs::create_dir_all(root.join("node_modules/package")).unwrap();
        fs::create_dir_all(root.join("__pycache__")).unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        File::create(root.join("src/main.rs")).unwrap();

        let mut config = Config::with_root(root.to_path_buf());
        config.scan.show_files = true;
        config.scan.auto_exclude = true;

        let stats = scan(&config, &ScanExclusions::default()).expect("扫描失败");

        assert!(!has_node_with_name(&stats.value, ".git"));
        assert!(!has_node_with_name(&stats.value, "node_modules"));
        assert!(!has_node_with_name(&stats.value, "__pycache__"));
        assert!(has_node_with_name(&stats.value, "src"));
        assert!(has_node_with_name(&stats.value, "main.rs"));
    }

    #[test]
    fn scan_no_auto_exclude_keeps_common_generated_directories() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("target/debug")).unwrap();
        File::create(root.join("target/debug/app.exe")).unwrap();

        let mut config = Config::with_root(root.to_path_buf());
        config.scan.show_files = true;
        config.scan.auto_exclude = false;

        let stats = scan(&config, &ScanExclusions::default()).expect("扫描失败");

        assert!(has_node_with_name(&stats.value, "target"));
        assert!(has_node_with_name(&stats.value, "app.exe"));
    }

    #[test]
    fn scan_nested_gitignore_inheritance() {
        let dir = setup_nested_gitignore_dir();
        let mut config = Config::with_root(dir.path().to_path_buf());
        config.scan.show_files = true;
        config.scan.respect_gitignore = true;

        let stats = scan(&config, &ScanExclusions::default()).expect("扫描失败");

        assert!(!has_node_with_name(&stats.value, "root.tmp"));
        assert!(!has_node_with_name(&stats.value, "l1.tmp"));
        assert!(!has_node_with_name(&stats.value, "l2.tmp"));
        assert!(!has_node_with_name(&stats.value, "l3.tmp"));

        assert!(!has_node_with_name(&stats.value, "l1.bak"));
        assert!(!has_node_with_name(&stats.value, "l2.bak"));
        assert!(!has_node_with_name(&stats.value, "l3.bak"));

        assert!(!has_node_with_name(&stats.value, "l2.cache"));
        assert!(!has_node_with_name(&stats.value, "l3.cache"));

        assert!(has_node_with_name(&stats.value, "root.txt"));
        assert!(has_node_with_name(&stats.value, "l1.txt"));
        assert!(has_node_with_name(&stats.value, "l2.txt"));
        assert!(has_node_with_name(&stats.value, "l3.txt"));
    }

    #[test]
    fn scan_single_thread() {
        let dir = setup_test_dir();
        let mut config = Config::with_root(dir.path().to_path_buf());
        config.scan.show_files = true;
        config.scan.thread_count = std::num::NonZeroUsize::new(1).unwrap();

        let stats = scan(&config, &ScanExclusions::default()).expect("扫描失败");

        assert_eq!(stats.visible_stats.directories, 3);
        assert_eq!(stats.visible_stats.files, 5);
    }

    #[test]
    fn scan_multi_thread() {
        let dir = setup_test_dir();
        let mut config = Config::with_root(dir.path().to_path_buf());
        config.scan.show_files = true;
        config.scan.thread_count = std::num::NonZeroUsize::new(4).unwrap();

        let stats = scan(&config, &ScanExclusions::default()).expect("扫描失败");

        assert_eq!(stats.visible_stats.directories, 3);
        assert_eq!(stats.visible_stats.files, 5);
    }

    #[test]
    fn scan_thread_count_consistency() {
        let dir = setup_test_dir();

        let mut config1 = Config::with_root(dir.path().to_path_buf());
        config1.scan.show_files = true;
        config1.scan.thread_count = std::num::NonZeroUsize::new(1).unwrap();

        let mut config4 = Config::with_root(dir.path().to_path_buf());
        config4.scan.show_files = true;
        config4.scan.thread_count = std::num::NonZeroUsize::new(4).unwrap();

        let mut config8 = Config::with_root(dir.path().to_path_buf());
        config8.scan.show_files = true;
        config8.scan.thread_count = std::num::NonZeroUsize::new(8).unwrap();

        let stats1 = scan(&config1, &ScanExclusions::default()).expect("单线程扫描失败");
        let stats4 = scan(&config4, &ScanExclusions::default()).expect("4线程扫描失败");
        let stats8 = scan(&config8, &ScanExclusions::default()).expect("8线程扫描失败");

        assert_eq!(stats1.visible_stats.files, stats4.visible_stats.files);
        assert_eq!(stats4.visible_stats.files, stats8.visible_stats.files);
        assert_eq!(
            stats1.visible_stats.directories,
            stats4.visible_stats.directories
        );
        assert_eq!(
            stats4.visible_stats.directories,
            stats8.visible_stats.directories
        );

        let names1 = collect_names(&stats1.value);
        let names4 = collect_names(&stats4.value);
        let names8 = collect_names(&stats8.value);
        assert_eq!(names1, names4);
        assert_eq!(names4, names8);
    }

    #[test]
    fn scan_with_gitignore_thread_consistency() {
        let dir = setup_nested_gitignore_dir();

        let mut config1 = Config::with_root(dir.path().to_path_buf());
        config1.scan.show_files = true;
        config1.scan.respect_gitignore = true;
        config1.scan.thread_count = std::num::NonZeroUsize::new(1).unwrap();

        let mut config8 = Config::with_root(dir.path().to_path_buf());
        config8.scan.show_files = true;
        config8.scan.respect_gitignore = true;
        config8.scan.thread_count = std::num::NonZeroUsize::new(8).unwrap();

        let stats1 = scan(&config1, &ScanExclusions::default()).expect("单线程扫描失败");
        let stats8 = scan(&config8, &ScanExclusions::default()).expect("8线程扫描失败");

        assert_eq!(stats1.visible_stats.files, stats8.visible_stats.files);
        assert_eq!(
            stats1.visible_stats.directories,
            stats8.visible_stats.directories
        );

        let names1 = collect_names(&stats1.value);
        let names8 = collect_names(&stats8.value);
        assert_eq!(names1, names8);
    }

    #[test]
    fn scan_streaming_basic() {
        let dir = setup_test_dir();
        let mut config = Config::with_root(dir.path().to_path_buf());
        config.scan.show_files = true;

        let mut entries = Vec::new();
        let mut enter_count = 0;
        let mut leave_count = 0;

        let stats = scan_streaming(&config, &ScanExclusions::default(), |event| {
            match event {
                StreamEvent::Entry(entry) => {
                    entries.push(entry);
                }
                StreamEvent::EnterDir { .. } => {
                    enter_count += 1;
                }
                StreamEvent::LeaveDir => {
                    leave_count += 1;
                }
            }
            Ok(StreamControl::Continue)
        })
        .expect("流式扫描失败");

        assert_eq!(stats.visible_stats.directories, 3);
        assert_eq!(stats.visible_stats.files, 5);
        assert_eq!(entries.len(), 8);
        assert_eq!(enter_count, 3);
        assert_eq!(leave_count, 3);
    }

    #[test]
    fn scan_streaming_dirs_only() {
        let dir = setup_test_dir();
        let config = Config::with_root(dir.path().to_path_buf());

        let mut entries = Vec::new();

        let stats = scan_streaming(&config, &ScanExclusions::default(), |event| {
            if let StreamEvent::Entry(entry) = event {
                entries.push(entry);
            }
            Ok(StreamControl::Continue)
        })
        .expect("流式扫描失败");

        assert_eq!(stats.visible_stats.directories, 3);
        assert_eq!(stats.visible_stats.files, 0);
        assert_eq!(entries.len(), 3);

        for entry in &entries {
            assert_eq!(entry.kind, EntryKind::Directory);
        }
    }

    #[test]
    fn scan_streaming_with_gitignore() {
        let dir = setup_gitignore_dir();
        let mut config = Config::with_root(dir.path().to_path_buf());
        config.scan.show_files = true;
        config.scan.respect_gitignore = true;

        let mut names = Vec::new();

        let _stats = scan_streaming(&config, &ScanExclusions::default(), |event| {
            if let StreamEvent::Entry(entry) = event {
                names.push(entry.name.clone());
            }
            Ok(StreamControl::Continue)
        })
        .expect("流式扫描失败");

        assert!(!names.contains(&"target".to_string()));
        assert!(!names.contains(&"app.log".to_string()));
    }

    #[test]
    fn scan_streaming_depth_info() {
        let dir = setup_test_dir();
        let mut config = Config::with_root(dir.path().to_path_buf());
        config.scan.show_files = true;

        let mut entries = Vec::new();

        let _stats = scan_streaming(&config, &ScanExclusions::default(), |event| {
            if let StreamEvent::Entry(entry) = event {
                entries.push((entry.name.clone(), entry.depth));
            }
            Ok(StreamControl::Continue)
        })
        .expect("流式扫描失败");

        let root_entries: Vec<_> = entries.iter().filter(|(_, d)| *d == 0).collect();
        assert!(!root_entries.is_empty());

        let nested_entries: Vec<_> = entries.iter().filter(|(_, d)| *d == 1).collect();
        assert!(!nested_entries.is_empty());
    }

    #[test]
    fn scan_streaming_is_last_flag() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();

        File::create(root.join("a.txt")).unwrap();
        File::create(root.join("b.txt")).unwrap();
        File::create(root.join("c.txt")).unwrap();

        let mut config = Config::with_root(root.to_path_buf());
        config.scan.show_files = true;

        let mut entries = Vec::new();

        let _stats = scan_streaming(&config, &ScanExclusions::default(), |event| {
            if let StreamEvent::Entry(entry) = event {
                entries.push((entry.name.clone(), entry.is_last));
            }
            Ok(StreamControl::Continue)
        })
        .expect("流式扫描失败");

        assert_eq!(entries.len(), 3);

        let last_count = entries.iter().filter(|(_, is_last)| *is_last).count();
        assert_eq!(last_count, 1);
    }

    #[test]
    fn scan_streaming_nonexistent_path() {
        let config = Config::with_root(PathBuf::from("/nonexistent/path/12345"));

        let result = scan_streaming(&config, &ScanExclusions::default(), |_| {
            Ok(StreamControl::Continue)
        });
        assert!(result.is_err());
    }

    #[test]
    fn scan_streaming_max_depth() {
        let dir = setup_test_dir();
        let mut config = Config::with_root(dir.path().to_path_buf());
        config.scan.show_files = true;
        config.scan.max_depth = Some(1);

        let mut entries = Vec::new();

        let stats = scan_streaming(&config, &ScanExclusions::default(), |event| {
            if let StreamEvent::Entry(entry) = event {
                entries.push(entry);
            }
            Ok(StreamControl::Continue)
        })
        .expect("流式扫描失败");

        assert_eq!(stats.visible_stats.directories, 3);
        assert_eq!(stats.visible_stats.files, 2);
    }

    #[test]
    fn scan_streaming_callback_error_propagation() {
        let dir = setup_test_dir();
        let mut config = Config::with_root(dir.path().to_path_buf());
        config.scan.show_files = true;

        let mut count = 0;
        let result = scan_streaming(&config, &ScanExclusions::default(), |event| {
            if let StreamEvent::Entry(_) = event {
                count += 1;
                if count >= 2 {
                    return Err(ScanError::WalkError {
                        message: "test error".to_string(),
                        path: None,
                    }
                    .into());
                }
            }
            Ok(StreamControl::Continue)
        });

        assert!(result.is_err());
    }

    #[test]
    fn streaming_vs_batch_entry_names() {
        let dir = setup_test_dir();
        let mut config = Config::with_root(dir.path().to_path_buf());
        config.scan.show_files = true;

        let batch_stats = scan(&config, &ScanExclusions::default()).expect("批处理扫描失败");
        let batch_names = collect_names(&batch_stats.value);

        let mut stream_names = Vec::new();
        let _stream_stats = scan_streaming(&config, &ScanExclusions::default(), |event| {
            if let StreamEvent::Entry(entry) = event {
                stream_names.push(entry.name.clone());
            }
            Ok(StreamControl::Continue)
        })
        .expect("流式扫描失败");
        stream_names.sort();

        let batch_without_root: Vec<_> = batch_names
            .into_iter()
            .filter(|n| n != &batch_stats.value.name)
            .collect();

        assert_eq!(stream_names, batch_without_root);
    }

    #[test]
    fn streaming_vs_batch_counts() {
        let dir = setup_test_dir();
        let mut config = Config::with_root(dir.path().to_path_buf());
        config.scan.show_files = true;

        let batch_stats = scan(&config, &ScanExclusions::default()).expect("批处理扫描失败");
        let stream_stats = scan_streaming(&config, &ScanExclusions::default(), |_| {
            Ok(StreamControl::Continue)
        })
        .expect("流式扫描失败");

        assert_eq!(
            batch_stats.visible_stats.directories,
            stream_stats.visible_stats.directories
        );
        assert_eq!(
            batch_stats.visible_stats.files,
            stream_stats.visible_stats.files
        );
    }

    #[test]
    fn scan_empty_directory() {
        let dir = TempDir::new().unwrap();
        let mut config = Config::with_root(dir.path().to_path_buf());
        config.scan.show_files = true;

        let stats = scan(&config, &ScanExclusions::default()).expect("扫描失败");

        assert_eq!(stats.visible_stats.directories, 0);
        assert_eq!(stats.visible_stats.files, 0);
    }

    #[test]
    fn scan_single_file_directory() {
        let dir = TempDir::new().unwrap();
        File::create(dir.path().join("only.txt")).unwrap();

        let mut config = Config::with_root(dir.path().to_path_buf());
        config.scan.show_files = true;

        let stats = scan(&config, &ScanExclusions::default()).expect("扫描失败");

        assert_eq!(stats.visible_stats.files, 1);
    }

    #[test]
    fn scan_deeply_nested() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();

        let mut current = root.to_path_buf();
        for i in 0..5 {
            current = current.join(format!("level{}", i));
            fs::create_dir(&current).unwrap();
        }
        File::create(current.join("deep.txt")).unwrap();

        let mut config = Config::with_root(root.to_path_buf());
        config.scan.show_files = true;

        let stats = scan(&config, &ScanExclusions::default()).expect("扫描失败");

        assert_eq!(stats.visible_stats.directories, 5);
        assert_eq!(stats.visible_stats.files, 1);
        assert!(has_node_with_name(&stats.value, "deep.txt"));
    }

    #[test]
    fn scan_stats_duration_is_measured() {
        let dir = setup_test_dir();
        let config = Config::with_root(dir.path().to_path_buf());

        let stats = scan(&config, &ScanExclusions::default()).expect("扫描失败");

        assert!(stats.duration.as_nanos() > 0);
    }

    #[test]
    fn scan_stats_counts_match_tree() {
        let dir = setup_test_dir();
        let mut config = Config::with_root(dir.path().to_path_buf());
        config.scan.show_files = true;

        let stats = scan(&config, &ScanExclusions::default()).expect("扫描失败");

        assert_eq!(
            stats.visible_stats.directories,
            u64::try_from(stats.value.count_directories()).unwrap()
        );
        assert_eq!(
            stats.visible_stats.files,
            u64::try_from(stats.value.count_files()).unwrap()
        );
    }

    #[test]
    fn streaming_outcome_duration_is_measured() {
        let dir = setup_test_dir();
        let config = Config::with_root(dir.path().to_path_buf());

        let stats = scan_streaming(&config, &ScanExclusions::default(), |_| {
            Ok(StreamControl::Continue)
        })
        .expect("扫描失败");

        assert!(stats.duration.as_nanos() > 0);
    }

    #[test]
    fn stream_entry_new_fields() {
        let entry = StreamEntry {
            path: PathBuf::from("test.txt"),
            name: "test.txt".to_string(),
            kind: EntryKind::File,
            metadata: EntryMetadata::default(),
            depth: 0,
            is_last: true,
            is_file: true,
            has_more_dirs: false,
        };

        assert!(entry.is_file);
        assert!(!entry.has_more_dirs);
    }

    #[test]
    fn scan_collects_files_for_disk_usage_even_without_show_files() {
        let dir = setup_test_dir();
        let mut config = Config::with_root(dir.path().to_path_buf());
        config.batch_mode = true;
        config.scan.show_files = false;
        config.render.show_disk_usage = true;

        let stats = scan(&config, &ScanExclusions::default()).expect("扫描失败");

        assert!(stats.value.disk_usage.is_some());
        assert!(stats.value.disk_usage.unwrap() > 0);
    }

    #[test]
    fn scan_disk_usage_correct_without_show_files() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();

        fs::create_dir(root.join("subdir")).unwrap();
        File::create(root.join("file1.txt"))
            .unwrap()
            .write_all(b"12345")
            .unwrap();
        File::create(root.join("subdir/file2.txt"))
            .unwrap()
            .write_all(b"1234567890")
            .unwrap();

        let mut config = Config::with_root(root.to_path_buf());
        config.batch_mode = true;
        config.scan.show_files = false;
        config.render.show_disk_usage = true;

        let stats = scan(&config, &ScanExclusions::default()).expect("扫描失败");

        assert_eq!(stats.value.disk_usage, Some(15));
    }

    #[test]
    fn scan_no_files_collected_when_neither_show_files_nor_disk_usage() {
        let dir = setup_test_dir();
        let mut config = Config::with_root(dir.path().to_path_buf());
        config.scan.show_files = false;
        config.render.show_disk_usage = false;

        let stats = scan(&config, &ScanExclusions::default()).expect("扫描失败");

        assert_eq!(stats.visible_stats.files, 0);
        assert_eq!(count_files_in_tree(&stats.value), 0);
    }

    #[test]
    fn scan_disk_usage_with_max_depth_collects_full_size() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("a/b")).unwrap();
        File::create(root.join("a/b/deep.txt"))
            .unwrap()
            .write_all(b"1234567")
            .unwrap();

        let mut config = Config::with_root(root.to_path_buf());
        config.batch_mode = true;
        config.render.show_disk_usage = true;
        config.scan.show_files = false;
        config.scan.max_depth = Some(1);

        let stats = scan(&config, &ScanExclusions::default()).expect("扫描失败");

        assert_eq!(stats.value.disk_usage, Some(7));
        let dir_a = stats.value.children.iter().find(|c| c.name == "a").unwrap();
        assert_eq!(dir_a.disk_usage, Some(7));
    }

    #[test]
    fn scan_with_multiple_exclude_patterns() {
        let dir = setup_test_dir();
        let mut config = Config::with_root(dir.path().to_path_buf());
        config.scan.show_files = true;
        config.matching.exclude_patterns = vec!["*.md".to_string(), "*.toml".to_string()];

        let stats = scan(&config, &ScanExclusions::default()).expect("扫描失败");

        assert!(!has_node_with_name(&stats.value, "README.md"));
        assert!(!has_node_with_name(&stats.value, "Cargo.toml"));
        assert!(has_node_with_name(&stats.value, "main.rs"));
    }

    #[test]
    fn scan_streaming_with_exclude() {
        let dir = setup_test_dir();
        let mut config = Config::with_root(dir.path().to_path_buf());
        config.scan.show_files = true;
        config.matching.exclude_patterns = vec!["*.md".to_string()];

        let mut names = Vec::new();
        let _stats = scan_streaming(&config, &ScanExclusions::default(), |event| {
            if let StreamEvent::Entry(entry) = event {
                names.push(entry.name.clone());
            }
            Ok(StreamControl::Continue)
        })
        .expect("流式扫描失败");

        assert!(!names.contains(&"README.md".to_string()));
    }

    #[test]
    fn tree_node_clone() {
        let mut original = TreeNode::new(
            PathBuf::from("test"),
            EntryKind::Directory,
            EntryMetadata {
                size: 0,
                ..Default::default()
            },
        );
        original.children.push(TreeNode::new(
            PathBuf::from("child.txt"),
            EntryKind::File,
            EntryMetadata::default(),
        ));
        original.disk_usage = Some(100);

        let cloned = original.clone();

        assert_eq!(cloned.name, "test");
        assert_eq!(cloned.children.len(), 1);
        assert_eq!(cloned.disk_usage, Some(100));
    }

    #[test]
    fn scan_handles_special_characters_in_filenames() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();

        File::create(root.join("file with spaces.txt")).unwrap();
        File::create(root.join("file-with-dashes.txt")).unwrap();
        File::create(root.join("file_with_underscores.txt")).unwrap();

        let mut config = Config::with_root(root.to_path_buf());
        config.scan.show_files = true;

        let stats = scan(&config, &ScanExclusions::default()).expect("扫描失败");

        assert_eq!(stats.visible_stats.files, 3);
        assert!(has_node_with_name(&stats.value, "file with spaces.txt"));
        assert!(has_node_with_name(&stats.value, "file-with-dashes.txt"));
        assert!(has_node_with_name(
            &stats.value,
            "file_with_underscores.txt"
        ));
    }

    #[test]
    fn scan_streaming_has_more_dirs_flag() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();

        File::create(root.join("file.txt")).unwrap();
        fs::create_dir(root.join("dir1")).unwrap();
        fs::create_dir(root.join("dir2")).unwrap();

        let mut config = Config::with_root(root.to_path_buf());
        config.scan.show_files = true;

        let mut file_entries = Vec::new();
        let _stats = scan_streaming(&config, &ScanExclusions::default(), |event| {
            if let StreamEvent::Entry(entry) = event {
                if entry.is_file {
                    file_entries.push(entry);
                }
            }
            Ok(StreamControl::Continue)
        })
        .expect("流式扫描失败");

        assert!(!file_entries.is_empty());
        assert!(file_entries[0].has_more_dirs);
    }

    #[test]
    fn streaming_vs_batch_order_consistency() {
        let dir = setup_test_dir();
        let mut config = Config::with_root(dir.path().to_path_buf());
        config.scan.show_files = true;

        let batch_stats = scan(&config, &ScanExclusions::default()).expect("批处理扫描失败");

        let mut batch_order = Vec::new();
        fn collect_order(node: &TreeNode, order: &mut Vec<String>) {
            for child in &node.children {
                order.push(child.name.clone());
                if child.kind == EntryKind::Directory {
                    collect_order(child, order);
                }
            }
        }
        collect_order(&batch_stats.value, &mut batch_order);

        let mut stream_order = Vec::new();
        let _stream_stats = scan_streaming(&config, &ScanExclusions::default(), |event| {
            if let StreamEvent::Entry(entry) = event {
                stream_order.push(entry.name.clone());
            }
            Ok(StreamControl::Continue)
        })
        .expect("流式扫描失败");

        assert_eq!(batch_order, stream_order);
    }

    #[test]
    fn is_hidden_returns_false_for_normal_file() {
        let dir = TempDir::new().unwrap();
        let file_path = dir.path().join("normal.txt");
        File::create(&file_path).unwrap();

        let meta = fs::symlink_metadata(&file_path).unwrap();
        assert!(!is_hidden(&meta));
    }

    #[test]
    fn is_hidden_detects_hidden_attribute() {
        use std::process::Command;

        let dir = TempDir::new().unwrap();
        let file_path = dir.path().join("hidden.txt");
        File::create(&file_path).unwrap();

        // Set hidden attribute using attrib command
        let _ = Command::new("attrib")
            .args(["+H", file_path.to_str().unwrap()])
            .output();

        let meta = fs::symlink_metadata(&file_path).unwrap();
        assert!(is_hidden(&meta));
    }
}
