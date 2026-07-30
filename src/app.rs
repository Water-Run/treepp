//! Application boundary for the treepp command-line program.

#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::io::Write;
use std::path::Path;

use crate::cli::{CliParser, ParseResult};
use crate::config::{Config, OutputFormat};
use crate::error::{CliError, OutputError, RenderError, ScanError, TreeppError};
use crate::output::{OutputSession, OutputWriter, StructuredDocument};
use crate::render::{StreamRenderConfig, StreamRenderer, WinBanner, fetch_system_banner};
pub use crate::scan::{Clock, SystemClock};
use crate::scan::{
    Diagnostic, DiagnosticKind, DiagnosticOperation, DirectoryReader, EntryKind, GitignoreBuildFn,
    ScanOutcome, ScanServices, StdDirectoryReader, StreamControl, StreamEvent, TreeNode,
    build_gitignore, scan_streaming_with_services, scan_with_services,
};

type BannerAcquireFn =
    fn(&Config, &mut dyn BannerProvider) -> Result<Option<WinBanner>, RenderError>;

type TextRenderFn =
    fn(&ScanOutcome<TreeNode>, &Config, Option<&WinBanner>) -> Result<String, RenderError>;

type DocumentSerializer = fn(&StructuredDocument) -> Result<String, OutputError>;

/// Stable process exit status returned by [`run`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppExit(u8);

impl AppExit {
    /// Successful execution.
    pub const SUCCESS: Self = Self(0);
    /// Command-line or configuration failure.
    pub const CONFIG: Self = Self(1);
    /// Filesystem scanning or matching failure.
    pub const SCAN: Self = Self(2);
    /// Rendering or output failure.
    pub const OUTPUT: Self = Self(3);

    /// Returns the numeric process exit code.
    #[must_use]
    pub const fn code(self) -> u8 {
        self.0
    }
}

/// Supplies the localized Windows tree banner for one application run.
pub trait BannerProvider {
    /// Fetches a banner appropriate for `root`.
    ///
    /// # Errors
    ///
    /// Returns a render error when the system banner cannot be acquired.
    fn fetch(&mut self, root: &Path) -> Result<WinBanner, RenderError>;
}

/// Banner provider backed by the current native Windows banner implementation.
pub struct SystemBannerProvider;

impl BannerProvider for SystemBannerProvider {
    fn fetch(&mut self, root: &Path) -> Result<WinBanner, RenderError> {
        fetch_system_banner(root)
    }
}

/// Injectable process environment used by [`run`].
pub struct Environment<'a> {
    /// Destination for command content.
    pub stdout: &'a mut dyn Write,
    /// Destination for diagnostics and success notices.
    pub stderr: &'a mut dyn Write,
    /// Whether stdout is attached to an interactive terminal.
    pub stdout_is_terminal: bool,
    /// Monotonic clock implementation.
    pub clock: &'a dyn Clock,
    /// Localized banner provider.
    pub banner_provider: &'a mut dyn BannerProvider,
}

/// Parses raw arguments and executes the requested command.
///
/// This is the sole reusable application boundary. It never writes through
/// global stdout or stderr handles.
#[must_use]
pub fn run(args: impl IntoIterator<Item = OsString>, environment: &mut Environment<'_>) -> AppExit {
    let directories = StdDirectoryReader;
    run_with_scanner(args, environment, &directories, build_gitignore)
}

fn run_with_scanner(
    args: impl IntoIterator<Item = OsString>,
    environment: &mut Environment<'_>,
    directories: &dyn DirectoryReader,
    gitignore_build: GitignoreBuildFn,
) -> AppExit {
    match CliParser::from_args_os(args).parse() {
        Ok(ParseResult::Help) => write_line(environment.stdout, crate::cli::help_text()),
        Ok(ParseResult::Version) => write_line(environment.stdout, crate::cli::version_text()),
        Ok(ParseResult::Config(config)) => {
            match execute_config_with_reader(
                config,
                environment,
                directories,
                gitignore_build,
                acquire_text_banner,
                crate::render::render,
            ) {
                Ok(()) => AppExit::SUCCESS,
                Err(error) => report_error(&error, environment.stderr),
            }
        }
        Err(error) => report_error(&TreeppError::Cli(error), environment.stderr),
    }
}

fn write_line(writer: &mut dyn Write, text: &str) -> AppExit {
    if writer.write_all(text.as_bytes()).is_err() || writer.write_all(b"\n").is_err() {
        AppExit::OUTPUT
    } else {
        AppExit::SUCCESS
    }
}

fn execute_config_with_reader(
    config: Config,
    environment: &mut Environment<'_>,
    directories: &dyn DirectoryReader,
    gitignore_build: GitignoreBuildFn,
    banner_acquire: BannerAcquireFn,
    text_render: TextRenderFn,
) -> Result<(), TreeppError> {
    let Environment {
        stdout,
        stderr,
        stdout_is_terminal,
        clock,
        banner_provider,
    } = environment;

    let mut session = OutputSession::prepare(&config, &mut **stdout, *stdout_is_terminal)?;

    let diagnostics = match config.output.format {
        OutputFormat::Txt => {
            let banner = banner_acquire(&config, &mut **banner_provider)?;
            if config.batch_mode {
                execute_batch_with_reader(
                    &config,
                    banner.as_ref(),
                    &mut session,
                    *clock,
                    directories,
                    gitignore_build,
                    text_render,
                )?
                .diagnostics
            } else {
                let execution = execute_streaming_with_reader(
                    &config,
                    banner.as_ref(),
                    &mut session,
                    *clock,
                    directories,
                    gitignore_build,
                )?;
                match execution {
                    StreamingExecution::StoppedBeforeScan => {
                        let outcome = session.finish()?;
                        debug_assert_eq!(outcome.control, StreamControl::StopSuccess);
                        return Ok(());
                    }
                    StreamingExecution::Scanned(outcome) => outcome.diagnostics,
                }
            }
        }
        _ => {
            debug_assert!(config.batch_mode);
            execute_batch_with_reader(
                &config,
                None,
                &mut session,
                *clock,
                directories,
                gitignore_build,
                text_render,
            )?
            .diagnostics
        }
    };

    write_scan_diagnostics(&diagnostics, &mut **stderr)?;
    let outcome = session.finish()?;
    if outcome.control == StreamControl::StopSuccess {
        return Ok(());
    }
    if !config.output.silent {
        if let Some(path) = outcome.committed_path {
            write_stderr(
                &mut **stderr,
                format!("output: {}\n", path.display()).as_bytes(),
            )?;
        }
    }

    Ok(())
}

fn acquire_text_banner(
    config: &Config,
    provider: &mut dyn BannerProvider,
) -> Result<Option<WinBanner>, RenderError> {
    if config.render.no_win_banner {
        return Ok(None);
    }

    provider.fetch(&config.root_path).map(Some)
}

fn execute_batch_with_reader<W: Write>(
    config: &Config,
    banner: Option<&WinBanner>,
    session: &mut OutputSession<W>,
    clock: &dyn Clock,
    directories: &dyn DirectoryReader,
    gitignore_build: GitignoreBuildFn,
    text_render: TextRenderFn,
) -> Result<ScanOutcome<TreeNode>, TreeppError> {
    let services = ScanServices::with_scan_exclusions_and_gitignore_builder(
        directories,
        session.scan_exclusions(),
        clock,
        gitignore_build,
    );
    let outcome = scan_with_services(config, &services)?;
    match config.output.format {
        OutputFormat::Txt => {
            let content = text_render(&outcome, config, banner)?;
            let _ = session.write_chunk(content.as_bytes())?;
        }
        OutputFormat::Json => {
            let _ =
                write_structured_outcome(config, &outcome, session, crate::output::serialize_json)?;
        }
        OutputFormat::Yaml => {
            let _ =
                write_structured_outcome(config, &outcome, session, crate::output::serialize_yaml)?;
        }
        OutputFormat::Toml => {
            let _ =
                write_structured_outcome(config, &outcome, session, crate::output::serialize_toml)?;
        }
    }
    Ok(outcome)
}

fn write_structured_outcome<W: Write>(
    config: &Config,
    outcome: &ScanOutcome<TreeNode>,
    session: &mut OutputSession<W>,
    serializer: DocumentSerializer,
) -> Result<StreamControl, TreeppError> {
    let document = crate::output::build_document(outcome, config)?;
    let serialized = serializer(&document)?;
    session
        .write_chunk(serialized.as_bytes())
        .map_err(Into::into)
}

#[derive(Debug)]
enum StreamingExecution {
    StoppedBeforeScan,
    Scanned(ScanOutcome<()>),
}

fn execute_streaming_with_reader<W: Write>(
    config: &Config,
    banner: Option<&WinBanner>,
    session: &mut OutputSession<W>,
    clock: &dyn Clock,
    directories: &dyn DirectoryReader,
    gitignore_build: GitignoreBuildFn,
) -> Result<StreamingExecution, TreeppError> {
    let mut renderer = StreamRenderer::new(StreamRenderConfig::from_config(config));
    let mut has_subdirs = false;
    let mut has_files = false;
    let mut stopped = false;

    let outcome = {
        let (exclusions, mut writer) = session.split_for_scan();
        let header =
            renderer.render_header(&config.root_path, config.path_explicitly_set, banner)?;
        if writer.write_chunk(header.as_bytes())? == StreamControl::StopSuccess {
            return Ok(StreamingExecution::StoppedBeforeScan);
        }

        let services = ScanServices::with_scan_exclusions_and_gitignore_builder(
            directories,
            exclusions,
            clock,
            gitignore_build,
        );
        let outcome = scan_streaming_with_services(config, &services, |event| {
            let control = render_stream_event(
                event,
                &mut renderer,
                &mut writer,
                &mut has_subdirs,
                &mut has_files,
            )?;
            if control == StreamControl::StopSuccess {
                stopped = true;
            }
            Ok(control)
        })?;

        if !stopped {
            let postlude = renderer.render_empty_notice(has_subdirs, has_files, banner);
            if !postlude.is_empty()
                && writer.write_chunk(postlude.as_bytes())? == StreamControl::StopSuccess
            {
                stopped = true;
            }
        }

        if !stopped {
            let report = renderer.render_report(outcome.visible_stats, outcome.duration);
            if !report.is_empty() {
                let _ = writer.write_chunk(report.as_bytes())?;
            }
        }
        outcome
    };

    Ok(StreamingExecution::Scanned(outcome))
}

fn render_stream_event<W: Write>(
    event: StreamEvent,
    renderer: &mut StreamRenderer,
    writer: &mut OutputWriter<'_, W>,
    has_subdirs: &mut bool,
    has_files: &mut bool,
) -> Result<StreamControl, TreeppError> {
    match event {
        StreamEvent::Entry(entry) => {
            if entry.kind == EntryKind::Directory {
                *has_subdirs = true;
            } else {
                *has_files = true;
            }
            write_rendered_line(writer, renderer.render_entry(&entry))
        }
        StreamEvent::EnterDir { is_last } => {
            renderer.push_level(!is_last);
            Ok(StreamControl::Continue)
        }
        StreamEvent::LeaveDir => match renderer.pop_level() {
            Some(trailing) => write_rendered_line(writer, trailing),
            None => Ok(StreamControl::Continue),
        },
    }
}

fn write_rendered_line<W: Write>(
    writer: &mut OutputWriter<'_, W>,
    mut rendered: String,
) -> Result<StreamControl, TreeppError> {
    rendered.push('\n');
    writer.write_chunk(rendered.as_bytes()).map_err(Into::into)
}

fn write_stderr(writer: &mut dyn Write, bytes: &[u8]) -> Result<(), OutputError> {
    writer
        .write_all(bytes)
        .map_err(|source| OutputError::StderrFailed { source })
}

fn write_scan_diagnostics(
    diagnostics: &[Diagnostic],
    stderr: &mut dyn Write,
) -> Result<(), OutputError> {
    for diagnostic in diagnostics {
        let path = escaped_path(&diagnostic.path);
        let message = escape_control_characters(&diagnostic.message);
        let os_code = diagnostic
            .os_code
            .map_or_else(|| "none".to_string(), |code| code.to_string());
        let line = format!(
            "tree++: warning: scan operation={} kind={} os_code={} path={}: {}\n",
            warning_operation_label(diagnostic.operation),
            diagnostic_kind_label(diagnostic.kind),
            os_code,
            path,
            message,
        );
        write_stderr(stderr, line.as_bytes())?;
    }
    Ok(())
}

fn warning_operation_label(operation: DiagnosticOperation) -> &'static str {
    match operation {
        DiagnosticOperation::ReadDirectory => "read_directory",
        DiagnosticOperation::ReadEntry => "read_entry",
        DiagnosticOperation::Metadata => "metadata",
        DiagnosticOperation::GitignoreRead => "gitignore_read",
        DiagnosticOperation::GitignoreParse => "gitignore_parse",
        DiagnosticOperation::GitignoreBuild => "gitignore_build",
    }
}

fn strict_operation_label(operation: DiagnosticOperation) -> &'static str {
    match operation {
        DiagnosticOperation::ReadDirectory => "ReadDirectory",
        DiagnosticOperation::ReadEntry => "ReadEntry",
        DiagnosticOperation::Metadata => "Metadata",
        DiagnosticOperation::GitignoreRead => "GitignoreRead",
        DiagnosticOperation::GitignoreParse => "GitignoreParse",
        DiagnosticOperation::GitignoreBuild => "GitignoreBuild",
    }
}

fn diagnostic_kind_label(kind: DiagnosticKind) -> &'static str {
    match kind {
        DiagnosticKind::PermissionDenied => "permission_denied",
        DiagnosticKind::NotFound => "not_found",
        DiagnosticKind::InvalidData => "invalid_data",
        DiagnosticKind::Io => "io",
    }
}

fn escaped_path(path: &Path) -> String {
    escape_control_characters(&path.to_string_lossy())
}

fn escape_control_characters(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        if character.is_control() {
            escaped.extend(character.escape_default());
        } else {
            escaped.push(character);
        }
    }
    escaped
}

fn report_error(error: &TreeppError, stderr: &mut dyn Write) -> AppExit {
    let exit = error_exit(error);
    if write_error(error, stderr).is_err() {
        AppExit::OUTPUT
    } else {
        exit
    }
}

fn error_exit(error: &TreeppError) -> AppExit {
    match error {
        TreeppError::Cli(_) | TreeppError::Config(_) => AppExit::CONFIG,
        TreeppError::Scan(_) | TreeppError::Match(_) => AppExit::SCAN,
        TreeppError::Render(_) | TreeppError::Output(_) => AppExit::OUTPUT,
    }
}

fn write_error(error: &TreeppError, stderr: &mut dyn Write) -> std::io::Result<()> {
    use std::error::Error as _;

    if let TreeppError::Scan(ScanError::DiagnosticFailure { diagnostic }) = error {
        return writeln!(
            stderr,
            "tree++: Scan error: Scan failed during {} at {}: {}",
            strict_operation_label(diagnostic.operation),
            escaped_path(&diagnostic.path),
            escape_control_characters(&diagnostic.message),
        );
    }

    let prefix = match error {
        TreeppError::Cli(_) => "CLI error",
        TreeppError::Config(_) => "Config error",
        TreeppError::Scan(_) => "Scan error",
        TreeppError::Match(_) => "Match error",
        TreeppError::Render(_) => "Render error",
        TreeppError::Output(_) => "Output error",
    };
    writeln!(stderr, "tree++: {prefix}: {error}")?;

    let mut source = match error {
        TreeppError::Cli(inner) => inner.source(),
        TreeppError::Config(inner) => inner.source(),
        TreeppError::Scan(inner) => inner.source(),
        TreeppError::Match(inner) => inner.source(),
        TreeppError::Render(inner) => inner.source(),
        TreeppError::Output(inner) => inner.source(),
    };
    while let Some(cause) = source {
        writeln!(stderr, "Caused by: {cause}")?;
        source = cause.source();
    }

    if matches!(error, TreeppError::Render(inner) if inner.is_banner_error()) {
        writeln!(
            stderr,
            "Hint: retry with `/NB` or `--no-win-banner` to disable the native Windows banner."
        )?;
    }

    match error {
        TreeppError::Cli(CliError::UnknownOption { .. }) => {
            writeln!(
                stderr,
                "Hint: run `treepp --help` to list available options"
            )?;
        }
        TreeppError::Cli(CliError::MultiplePaths { .. }) => {
            writeln!(stderr, "Hint: only one target path can be specified.")?;
        }
        _ => {}
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::collections::HashMap;
    use std::ffi::OsString;
    use std::fs;
    use std::io::{self, Write};
    use std::os::windows::ffi::OsStringExt;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant, SystemTime};

    use crate::cli::{CliParser, ParseResult};
    use crate::config::{Config, ErrorPolicy, OutputFormat, RenderOptions};
    use crate::error::{
        BannerProcessOperation, BannerProcessStream, OutputError, RenderError, ScanError,
        TreeppError,
    };
    use crate::output::{OutputSession, StructuredDocument};
    use crate::render::WinBanner;
    use crate::scan::{
        Diagnostic, DiagnosticKind, DiagnosticOperation, DirectoryRead, DirectoryReader, EntryKind,
        EntryMetadata, MetadataSnapshot, RawDirEntry, ScanOutcome, ScanServices, StreamControl,
        TreeNode, VisibleStats, build_gitignore, scan_streaming_with_services, scan_with_services,
    };

    use super::{
        AppExit, BannerProvider, Clock, Environment, StreamingExecution, acquire_text_banner,
        error_exit, execute_config_with_reader, execute_streaming_with_reader, report_error, run,
        run_with_scanner, write_scan_diagnostics, write_structured_outcome,
    };

    static STRUCTURED_SERIALIZER_CALLS: AtomicUsize = AtomicUsize::new(0);
    static STRUCTURED_BANNER_ACQUIRE_CALLS: AtomicUsize = AtomicUsize::new(0);
    static STRUCTURED_TEXT_RENDER_CALLS: AtomicUsize = AtomicUsize::new(0);

    fn counting_document_serializer(document: &StructuredDocument) -> Result<String, OutputError> {
        STRUCTURED_SERIALIZER_CALLS.fetch_add(1, Ordering::SeqCst);
        crate::output::serialize_json(document)
    }

    fn counting_banner_acquire(
        _config: &Config,
        _provider: &mut dyn BannerProvider,
    ) -> Result<Option<WinBanner>, RenderError> {
        STRUCTURED_BANNER_ACQUIRE_CALLS.fetch_add(1, Ordering::SeqCst);
        Ok(None)
    }

    fn counting_text_render(
        outcome: &ScanOutcome<TreeNode>,
        config: &Config,
        banner: Option<&WinBanner>,
    ) -> Result<String, RenderError> {
        STRUCTURED_TEXT_RENDER_CALLS.fetch_add(1, Ordering::SeqCst);
        crate::render::render(outcome, config, banner)
    }

    struct FixedClock(Instant);

    impl Clock for FixedClock {
        fn now(&self) -> Instant {
            self.0
        }
    }

    struct AppSequenceClock {
        start: Instant,
        calls: Cell<usize>,
    }

    impl AppSequenceClock {
        fn new() -> Self {
            Self {
                start: Instant::now(),
                calls: Cell::new(0),
            }
        }

        fn calls(&self) -> usize {
            self.calls.get()
        }
    }

    impl Clock for AppSequenceClock {
        fn now(&self) -> Instant {
            let call = self.calls.get();
            self.calls.set(call + 1);
            match call {
                0 => self.start,
                1 => self.start + Duration::from_millis(12),
                _ => panic!("batch coordinator sampled the application clock more than twice"),
            }
        }
    }

    struct UnexpectedBanner;

    impl BannerProvider for UnexpectedBanner {
        fn fetch(&mut self, _root: &Path) -> Result<WinBanner, RenderError> {
            panic!("help must not fetch a banner")
        }
    }

    struct CommitObservingStderr {
        target: std::path::PathBuf,
        bytes_at_first_write: Option<Vec<u8>>,
        bytes: Vec<u8>,
    }

    impl Write for CommitObservingStderr {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.bytes_at_first_write.is_none() {
                self.bytes_at_first_write = Some(fs::read(&self.target)?);
            }
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct CommitTimelineStderr {
        target: PathBuf,
        target_snapshots: Vec<Vec<u8>>,
        writes: Vec<Vec<u8>>,
    }

    impl Write for CommitTimelineStderr {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.target_snapshots.push(fs::read(&self.target)?);
            self.writes.push(bytes.to_vec());
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct NonBrokenFailingStdout;

    impl Write for NonBrokenFailingStdout {
        fn write(&mut self, _bytes: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "injected non-Broken-Pipe stdout failure",
            ))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct FailingStderr {
        calls: usize,
    }

    impl Write for FailingStderr {
        fn write(&mut self, _bytes: &[u8]) -> io::Result<usize> {
            self.calls += 1;
            Err(io::Error::other("injected warning stderr failure"))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct SingleUseBanner {
        calls: usize,
    }

    impl BannerProvider for SingleUseBanner {
        fn fetch(&mut self, _root: &Path) -> Result<WinBanner, RenderError> {
            self.calls += 1;
            assert_eq!(self.calls, 1, "banner provider was called more than once");
            Ok(WinBanner {
                volume_line: "DISTINCT VOLUME".to_string(),
                serial_line: "DISTINCT SERIAL".to_string(),
                no_subfolder: "DISTINCT NO SUBFOLDERS".to_string(),
            })
        }
    }

    struct FailingBanner {
        calls: usize,
    }

    impl BannerProvider for FailingBanner {
        fn fetch(&mut self, _root: &Path) -> Result<WinBanner, RenderError> {
            self.calls += 1;
            Err(RenderError::BannerProbeNonceFailed {
                reason: "injected banner failure".to_string(),
            })
        }
    }

    struct EmptyBanner {
        calls: usize,
    }

    impl BannerProvider for EmptyBanner {
        fn fetch(&mut self, _root: &Path) -> Result<WinBanner, RenderError> {
            self.calls += 1;
            Ok(WinBanner {
                volume_line: String::new(),
                serial_line: String::new(),
                no_subfolder: String::new(),
            })
        }
    }

    struct RecordingBanner {
        roots: Vec<PathBuf>,
        panic_on_second_call: bool,
    }

    impl RecordingBanner {
        fn single_use() -> Self {
            Self {
                roots: Vec::new(),
                panic_on_second_call: true,
            }
        }
    }

    impl BannerProvider for RecordingBanner {
        fn fetch(&mut self, root: &Path) -> Result<WinBanner, RenderError> {
            if self.panic_on_second_call && !self.roots.is_empty() {
                panic!("banner provider was called more than once in one application run");
            }
            self.roots.push(root.to_path_buf());
            Ok(WinBanner {
                volume_line: "TASK4 DISTINCT VOLUME".to_string(),
                serial_line: "TASK4 DISTINCT SERIAL".to_string(),
                no_subfolder: "TASK4 DISTINCT NO SUBFOLDERS   ".to_string(),
            })
        }
    }

    struct ErrorBanner {
        calls: usize,
        error: RenderError,
    }

    impl BannerProvider for ErrorBanner {
        fn fetch(&mut self, _root: &Path) -> Result<WinBanner, RenderError> {
            self.calls += 1;
            Err(self.error.clone())
        }
    }

    fn banner_error_variants() -> Vec<RenderError> {
        vec![
            RenderError::BannerProbeEnvironmentMissing {
                variable: "SystemRoot".to_string(),
            },
            RenderError::BannerProbeEnvironmentInvalid {
                variable: "SystemRoot".to_string(),
                value: OsString::from("TASK4_INVALID"),
                reason: "injected invalid environment".to_string(),
            },
            RenderError::BannerProbeRootUnsupported {
                root: PathBuf::from(r"C:\task4-root"),
                reason: "injected unsupported root".to_string(),
            },
            RenderError::BannerProbeNonceFailed {
                reason: "injected nonce failure".to_string(),
            },
            RenderError::BannerProbeCandidateCheckFailed {
                candidate: PathBuf::from(r"C:\task4-candidate"),
                reason: "injected candidate check failure".to_string(),
                os_code: Some(5),
            },
            RenderError::BannerProbeCollisionsExhausted {
                root: PathBuf::from(r"C:\task4-root"),
                attempts: 3,
            },
            RenderError::BannerProcessFailed {
                operation: BannerProcessOperation::Spawn,
                executable: PathBuf::from(r"C:\Windows\System32\tree.com"),
                reason: "injected spawn failure".to_string(),
                os_code: Some(2),
            },
            RenderError::BannerProcessTimedOut {
                executable: PathBuf::from(r"C:\Windows\System32\tree.com"),
                candidate: PathBuf::from(
                    r"C:\root\__TREEPP_PROBE_00001234_0000000000000007_ABABABABABABABABABABABABABABABAB__",
                ),
                timeout_ms: 5_000,
            },
            RenderError::BannerProcessOutputTooLarge {
                stream: BannerProcessStream::Stdout,
                limit_bytes: 262_144,
            },
            RenderError::BannerProcessExited {
                executable: PathBuf::from(r"C:\Windows\System32\tree.com"),
                exit_code: Some(7),
                stderr_len: 3,
                stderr_prefix_hex: "414243".to_string(),
            },
            RenderError::BannerProcessUnexpectedStderr {
                executable: PathBuf::from(r"C:\Windows\System32\tree.com"),
                stderr_len: 3,
                stderr_prefix_hex: "444546".to_string(),
            },
            RenderError::BannerDecodeFailed {
                encoding: "OEM code page 936".to_string(),
                reason: "injected decode failure".to_string(),
                os_code: Some(1113),
            },
            RenderError::BannerParseFailed {
                field: "probe_candidate".to_string(),
                line: Some(2),
                reason: "injected parse failure".to_string(),
            },
        ]
    }

    fn assert_structured_parses(format: &str, bytes: &[u8]) {
        let document: crate::output::StructuredDocument = match format {
            "json" => serde_json::from_slice(bytes).unwrap(),
            "yaml" => serde_yaml::from_slice(bytes).unwrap(),
            "toml" => toml::from_str(std::str::from_utf8(bytes).unwrap()).unwrap(),
            _ => panic!("unexpected structured format: {format}"),
        };
        assert_eq!(document.schema, crate::output::SCHEMA_VERSION);
        assert!(document.complete);
        assert!(document.diagnostics.is_empty());
        match document.root {
            crate::output::StructuredNode::Directory { children, .. } => {
                assert_eq!(children.len(), 1);
                assert!(matches!(
                    children.first(),
                    Some(crate::output::StructuredNode::File { .. })
                ));
            }
            crate::output::StructuredNode::File { .. } => {
                panic!("structured root must be a directory")
            }
        }
    }

    #[derive(Default)]
    struct ReadGate {
        state: Mutex<(bool, bool)>,
        changed: Condvar,
    }

    impl ReadGate {
        fn block_until_released(&self) {
            let mut state = self.state.lock().expect("gate lock should be available");
            state.0 = true;
            self.changed.notify_all();
            while !state.1 {
                state = self
                    .changed
                    .wait(state)
                    .expect("gate lock should remain available");
            }
        }

        fn wait_until_blocked(&self) {
            let state = self.state.lock().expect("gate lock should be available");
            let (state, timeout) = self
                .changed
                .wait_timeout_while(state, Duration::from_secs(10), |state| !state.0)
                .expect("gate lock should remain available");
            assert!(!timeout.timed_out(), "second directory read never blocked");
            assert!(state.0);
        }

        fn release(&self) {
            let mut state = self.state.lock().expect("gate lock should be available");
            state.1 = true;
            self.changed.notify_all();
        }
    }

    #[derive(Clone, Copy)]
    struct ScriptedFailure {
        kind: io::ErrorKind,
        message: &'static str,
    }

    impl ScriptedFailure {
        const fn new(kind: io::ErrorKind, message: &'static str) -> Self {
            Self { kind, message }
        }

        fn to_io(self) -> io::Error {
            io::Error::new(self.kind, self.message)
        }
    }

    #[derive(Clone)]
    enum AppReadItem {
        Entry {
            original_index: usize,
            name: OsString,
        },
        Failure(ScriptedFailure),
    }

    impl AppReadItem {
        fn entry(original_index: usize, name: impl Into<OsString>) -> Self {
            Self::Entry {
                original_index,
                name: name.into(),
            }
        }
    }

    struct AppScriptedReader {
        root: PathBuf,
        directories: HashMap<PathBuf, Vec<AppReadItem>>,
        directory_failures: HashMap<PathBuf, ScriptedFailure>,
        status_failures: HashMap<PathBuf, ScriptedFailure>,
        file_contents: HashMap<PathBuf, Vec<u8>>,
        file_failures: HashMap<PathBuf, ScriptedFailure>,
        file_lengths: HashMap<PathBuf, u64>,
        reads: Mutex<Vec<PathBuf>>,
        statuses: Mutex<Vec<(PathBuf, usize)>>,
        file_reads: Mutex<Vec<PathBuf>>,
        completions: Mutex<Vec<PathBuf>>,
        block_second_read: bool,
        gate: Arc<ReadGate>,
    }

    impl AppScriptedReader {
        fn blocking_fixture(root: &Path) -> Self {
            let child = root.join("child");
            Self {
                root: root.to_path_buf(),
                directories: HashMap::from([
                    (root.to_path_buf(), vec![AppReadItem::entry(1, "child")]),
                    (child, vec![AppReadItem::entry(2, "nested.txt")]),
                ]),
                directory_failures: HashMap::new(),
                status_failures: HashMap::new(),
                file_contents: HashMap::new(),
                file_failures: HashMap::new(),
                file_lengths: HashMap::new(),
                reads: Mutex::new(Vec::new()),
                statuses: Mutex::new(Vec::new()),
                file_reads: Mutex::new(Vec::new()),
                completions: Mutex::new(Vec::new()),
                block_second_read: true,
                gate: Arc::new(ReadGate::default()),
            }
        }

        fn writer_error_fixture(root: &Path) -> Self {
            let later = root.join("z-later");
            Self {
                root: root.to_path_buf(),
                directories: HashMap::from([
                    (
                        root.to_path_buf(),
                        vec![
                            AppReadItem::entry(1, "first.txt"),
                            AppReadItem::entry(2, "z-later"),
                        ],
                    ),
                    (later, Vec::new()),
                ]),
                directory_failures: HashMap::new(),
                status_failures: HashMap::new(),
                file_contents: HashMap::new(),
                file_failures: HashMap::new(),
                file_lengths: HashMap::new(),
                reads: Mutex::new(Vec::new()),
                statuses: Mutex::new(Vec::new()),
                file_reads: Mutex::new(Vec::new()),
                completions: Mutex::new(Vec::new()),
                block_second_read: false,
                gate: Arc::new(ReadGate::default()),
            }
        }

        fn single_file_fixture(root: &Path, size: u64) -> Self {
            let visible = root.join("visible.txt");
            Self {
                root: root.to_path_buf(),
                directories: HashMap::from([(
                    root.to_path_buf(),
                    vec![AppReadItem::entry(1, "visible.txt")],
                )]),
                directory_failures: HashMap::new(),
                status_failures: HashMap::new(),
                file_contents: HashMap::new(),
                file_failures: HashMap::new(),
                file_lengths: HashMap::from([(visible, size)]),
                reads: Mutex::new(Vec::new()),
                statuses: Mutex::new(Vec::new()),
                file_reads: Mutex::new(Vec::new()),
                completions: Mutex::new(Vec::new()),
                block_second_read: false,
                gate: Arc::new(ReadGate::default()),
            }
        }

        fn reads(&self) -> Vec<PathBuf> {
            self.reads
                .lock()
                .expect("read log lock should remain available")
                .clone()
        }
    }

    impl DirectoryReader for AppScriptedReader {
        fn read_directory(&self, path: &Path) -> io::Result<DirectoryRead> {
            let read_number = {
                let mut reads = self
                    .reads
                    .lock()
                    .expect("read log lock should remain available");
                reads.push(path.to_path_buf());
                reads.len()
            };
            if self.block_second_read && read_number == 2 {
                self.gate.block_until_released();
            }
            if let Some(failure) = self.directory_failures.get(path) {
                return Err(failure.to_io());
            }
            let entries = self
                .directories
                .get(path)
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "unscripted directory"))?
                .iter()
                .map(|item| match item {
                    AppReadItem::Entry {
                        original_index,
                        name,
                    } => Ok(RawDirEntry {
                        original_index: *original_index,
                        name: name.clone(),
                        path: path.join(name),
                        platform_entry: None,
                    }),
                    AppReadItem::Failure(failure) => Err(failure.to_io()),
                })
                .collect();
            self.completions
                .lock()
                .expect("completion log lock should remain available")
                .push(path.to_path_buf());
            Ok(DirectoryRead { entries })
        }

        fn entry_status(&self, entry: &RawDirEntry) -> io::Result<MetadataSnapshot> {
            self.statuses
                .lock()
                .expect("status log lock should remain available")
                .push((entry.path.clone(), entry.original_index));
            if let Some(failure) = self.status_failures.get(&entry.path) {
                return Err(failure.to_io());
            }
            let kind = if entry.path == self.root
                || self.directories.contains_key(&entry.path)
                || self.directory_failures.contains_key(&entry.path)
            {
                EntryKind::Directory
            } else {
                EntryKind::File
            };
            Ok(MetadataSnapshot {
                kind,
                len: if kind == EntryKind::File {
                    self.file_lengths.get(&entry.path).copied().unwrap_or(7)
                } else {
                    0
                },
                modified: Some(SystemTime::UNIX_EPOCH),
                created: Some(SystemTime::UNIX_EPOCH),
                is_symlink: false,
                is_reparse_point: false,
                windows_attributes: if kind == EntryKind::Directory {
                    0x10
                } else {
                    0
                },
            })
        }

        fn read_file(&self, path: &Path) -> io::Result<Vec<u8>> {
            self.file_reads
                .lock()
                .expect("file-read log lock should remain available")
                .push(path.to_path_buf());
            if let Some(failure) = self.file_failures.get(path) {
                return Err(failure.to_io());
            }
            Ok(self.file_contents.get(path).cloned().unwrap_or_default())
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum AppFault {
        NestedPermissionDenied,
        MidIterationIo,
        MetadataNotFoundAfterEnumeration,
        GitignoreRead,
        GitignoreParse,
        GitignoreBuild,
    }

    impl AppFault {
        const ALL: [Self; 6] = [
            Self::NestedPermissionDenied,
            Self::MidIterationIo,
            Self::MetadataNotFoundAfterEnumeration,
            Self::GitignoreRead,
            Self::GitignoreParse,
            Self::GitignoreBuild,
        ];

        const fn uses_gitignore(self) -> bool {
            matches!(
                self,
                Self::GitignoreRead | Self::GitignoreParse | Self::GitignoreBuild
            )
        }
    }

    fn failed_gitignore_build(
        _builder: &ignore::gitignore::GitignoreBuilder,
    ) -> Result<ignore::gitignore::Gitignore, ignore::Error> {
        Err(ignore::Error::InvalidDefinition)
    }

    impl AppScriptedReader {
        fn fault_fixture(root: &Path, fault: AppFault) -> Self {
            let a_good = root.join("a-good");
            let b_fault = root.join("b-fault");
            let z_later = root.join("z-later");
            let gitignore = root.join(".gitignore");
            let vanished = b_fault.join("vanished.txt");

            let mut root_items = vec![
                AppReadItem::entry(6, "z-later"),
                AppReadItem::entry(5, "b-fault"),
                AppReadItem::entry(4, "a-good"),
                AppReadItem::entry(3, "keep-root.txt"),
            ];
            if fault.uses_gitignore() {
                root_items.push(AppReadItem::entry(2, "drop.tmp"));
                root_items.push(AppReadItem::entry(1, ".gitignore"));
            }
            if fault == AppFault::MidIterationIo {
                root_items.insert(
                    2,
                    AppReadItem::Failure(ScriptedFailure::new(
                        io::ErrorKind::Other,
                        "injected entry iteration failure",
                    )),
                );
            }

            let mut reader = Self {
                root: root.to_path_buf(),
                directories: HashMap::from([
                    (root.to_path_buf(), root_items),
                    (a_good, vec![AppReadItem::entry(10, "keep-a.txt")]),
                    (
                        b_fault.clone(),
                        vec![
                            AppReadItem::entry(12, "vanished.txt"),
                            AppReadItem::entry(11, "keep-before.txt"),
                        ],
                    ),
                    (z_later, vec![AppReadItem::entry(13, "keep-z.txt")]),
                ]),
                directory_failures: HashMap::new(),
                status_failures: HashMap::new(),
                file_contents: HashMap::new(),
                file_failures: HashMap::new(),
                file_lengths: HashMap::new(),
                reads: Mutex::new(Vec::new()),
                statuses: Mutex::new(Vec::new()),
                file_reads: Mutex::new(Vec::new()),
                completions: Mutex::new(Vec::new()),
                block_second_read: false,
                gate: Arc::new(ReadGate::default()),
            };

            match fault {
                AppFault::NestedPermissionDenied => {
                    reader.directory_failures.insert(
                        b_fault,
                        ScriptedFailure::new(
                            io::ErrorKind::PermissionDenied,
                            "injected child permission denial",
                        ),
                    );
                }
                AppFault::MidIterationIo => {}
                AppFault::MetadataNotFoundAfterEnumeration => {
                    reader.status_failures.insert(
                        vanished,
                        ScriptedFailure::new(
                            io::ErrorKind::NotFound,
                            "injected post-enumeration deletion",
                        ),
                    );
                }
                AppFault::GitignoreRead => {
                    reader.file_failures.insert(
                        gitignore,
                        ScriptedFailure::new(
                            io::ErrorKind::PermissionDenied,
                            "injected gitignore read denial",
                        ),
                    );
                }
                AppFault::GitignoreParse => {
                    reader
                        .file_contents
                        .insert(gitignore, b"*.tmp\n[z-a]\n".to_vec());
                }
                AppFault::GitignoreBuild => {
                    reader.file_contents.insert(gitignore, b"*.tmp\n".to_vec());
                }
            }
            reader
        }

        fn root_failure_fixture(root: &Path) -> Self {
            let mut reader = Self::fault_fixture(root, AppFault::MidIterationIo);
            reader.directories.insert(root.to_path_buf(), Vec::new());
            reader.directory_failures.insert(
                root.to_path_buf(),
                ScriptedFailure::new(
                    io::ErrorKind::PermissionDenied,
                    "injected post-validation root denial",
                ),
            );
            reader
        }

        fn strict_first_fixture(root: &Path) -> Self {
            let a_first = root.join("a-first");
            let z_later = root.join("z-later");
            Self {
                root: root.to_path_buf(),
                directories: HashMap::from([(
                    root.to_path_buf(),
                    vec![
                        AppReadItem::entry(2, "z-later"),
                        AppReadItem::entry(1, "a-first"),
                    ],
                )]),
                directory_failures: HashMap::from([
                    (
                        a_first,
                        ScriptedFailure::new(
                            io::ErrorKind::PermissionDenied,
                            "injected a-first failure",
                        ),
                    ),
                    (
                        z_later,
                        ScriptedFailure::new(io::ErrorKind::Other, "injected z-later failure"),
                    ),
                ]),
                status_failures: HashMap::new(),
                file_contents: HashMap::new(),
                file_failures: HashMap::new(),
                file_lengths: HashMap::new(),
                reads: Mutex::new(Vec::new()),
                statuses: Mutex::new(Vec::new()),
                file_reads: Mutex::new(Vec::new()),
                completions: Mutex::new(Vec::new()),
                block_second_read: false,
                gate: Arc::new(ReadGate::default()),
            }
        }

        fn broken_pipe_fixture(root: &Path, visible_file: bool) -> Self {
            let mut items = vec![AppReadItem::Failure(ScriptedFailure::new(
                io::ErrorKind::Other,
                "injected entry iteration failure",
            ))];
            if visible_file {
                items.push(AppReadItem::entry(1, "visible.txt"));
            }
            Self {
                root: root.to_path_buf(),
                directories: HashMap::from([(root.to_path_buf(), items)]),
                directory_failures: HashMap::new(),
                status_failures: HashMap::new(),
                file_contents: HashMap::new(),
                file_failures: HashMap::new(),
                file_lengths: HashMap::new(),
                reads: Mutex::new(Vec::new()),
                statuses: Mutex::new(Vec::new()),
                file_reads: Mutex::new(Vec::new()),
                completions: Mutex::new(Vec::new()),
                block_second_read: false,
                gate: Arc::new(ReadGate::default()),
            }
        }

        fn overflow_fixture(root: &Path) -> Self {
            let maximum = root.join("a-maximum.bin");
            let one = root.join("b-one.bin");
            Self {
                root: root.to_path_buf(),
                directories: HashMap::from([(
                    root.to_path_buf(),
                    vec![
                        AppReadItem::entry(2, "b-one.bin"),
                        AppReadItem::entry(1, "a-maximum.bin"),
                    ],
                )]),
                directory_failures: HashMap::new(),
                status_failures: HashMap::new(),
                file_contents: HashMap::new(),
                file_failures: HashMap::new(),
                file_lengths: HashMap::from([(maximum, u64::MAX), (one, 1)]),
                reads: Mutex::new(Vec::new()),
                statuses: Mutex::new(Vec::new()),
                file_reads: Mutex::new(Vec::new()),
                completions: Mutex::new(Vec::new()),
                block_second_read: false,
                gate: Arc::new(ReadGate::default()),
            }
        }

        fn report_fixture(root: &Path) -> Self {
            let faulted = root.join("a-fault");
            let visible = root.join("b-visible");
            let boundary = visible.join("deep-boundary");
            let hidden = boundary.join("hidden-subtree");
            let vanished = root.join("vanished-root.txt");
            Self {
                root: root.to_path_buf(),
                directories: HashMap::from([
                    (
                        root.to_path_buf(),
                        vec![
                            AppReadItem::entry(4, "b-visible"),
                            AppReadItem::entry(3, "a-fault"),
                            AppReadItem::entry(2, "vanished-root.txt"),
                            AppReadItem::entry(1, "keep-root.txt"),
                        ],
                    ),
                    (
                        visible,
                        vec![
                            AppReadItem::entry(6, "deep-boundary"),
                            AppReadItem::entry(5, "keep-child.txt"),
                        ],
                    ),
                    (
                        boundary,
                        vec![
                            AppReadItem::entry(8, "hidden-subtree"),
                            AppReadItem::entry(7, "hidden.txt"),
                        ],
                    ),
                    (hidden, vec![AppReadItem::entry(9, "still-hidden.txt")]),
                ]),
                directory_failures: HashMap::from([(
                    faulted,
                    ScriptedFailure::new(
                        io::ErrorKind::PermissionDenied,
                        "injected visible empty directory denial",
                    ),
                )]),
                status_failures: HashMap::from([(
                    vanished,
                    ScriptedFailure::new(
                        io::ErrorKind::NotFound,
                        "injected visible metadata disappearance",
                    ),
                )]),
                file_contents: HashMap::new(),
                file_failures: HashMap::new(),
                file_lengths: HashMap::new(),
                reads: Mutex::new(Vec::new()),
                statuses: Mutex::new(Vec::new()),
                file_reads: Mutex::new(Vec::new()),
                completions: Mutex::new(Vec::new()),
                block_second_read: false,
                gate: Arc::new(ReadGate::default()),
            }
        }

        fn disk_usage_report_fixture(root: &Path) -> Self {
            let boundary = root.join("boundary");
            let deep = boundary.join("deep");
            Self {
                root: root.to_path_buf(),
                directories: HashMap::from([
                    (
                        root.to_path_buf(),
                        vec![
                            AppReadItem::entry(2, "boundary"),
                            AppReadItem::entry(1, "root.bin"),
                        ],
                    ),
                    (
                        boundary.clone(),
                        vec![
                            AppReadItem::entry(4, "after.bin"),
                            AppReadItem::entry(3, "deep"),
                            AppReadItem::Failure(ScriptedFailure::new(
                                io::ErrorKind::Other,
                                "injected measure-only iteration failure",
                            )),
                            AppReadItem::entry(2, "before.bin"),
                        ],
                    ),
                    (deep.clone(), vec![AppReadItem::entry(5, "hidden.bin")]),
                ]),
                directory_failures: HashMap::new(),
                status_failures: HashMap::new(),
                file_contents: HashMap::new(),
                file_failures: HashMap::new(),
                file_lengths: HashMap::from([
                    (root.join("root.bin"), 2),
                    (boundary.join("before.bin"), 3),
                    (boundary.join("after.bin"), 5),
                    (deep.join("hidden.bin"), 7),
                ]),
                reads: Mutex::new(Vec::new()),
                statuses: Mutex::new(Vec::new()),
                file_reads: Mutex::new(Vec::new()),
                completions: Mutex::new(Vec::new()),
                block_second_read: false,
                gate: Arc::new(ReadGate::default()),
            }
        }

        fn non_unicode_fixture(
            root: &Path,
            retained_raw_first: &OsString,
            retained_lossy_first: &OsString,
            fault_name: &OsString,
        ) -> Self {
            let fault_path = root.join(fault_name);
            Self {
                root: root.to_path_buf(),
                directories: HashMap::from([(
                    root.to_path_buf(),
                    vec![
                        AppReadItem::entry(3, retained_lossy_first.clone()),
                        AppReadItem::entry(2, fault_name.clone()),
                        AppReadItem::entry(1, retained_raw_first.clone()),
                    ],
                )]),
                directory_failures: HashMap::new(),
                status_failures: HashMap::from([(
                    fault_path,
                    ScriptedFailure::new(io::ErrorKind::Other, "metadata\nfailure\rwith\ttab\0nul"),
                )]),
                file_contents: HashMap::new(),
                file_failures: HashMap::new(),
                file_lengths: HashMap::new(),
                reads: Mutex::new(Vec::new()),
                statuses: Mutex::new(Vec::new()),
                file_reads: Mutex::new(Vec::new()),
                completions: Mutex::new(Vec::new()),
                block_second_read: false,
                gate: Arc::new(ReadGate::default()),
            }
        }

        fn gitignore_build_for(fault: AppFault) -> super::GitignoreBuildFn {
            if fault == AppFault::GitignoreBuild {
                failed_gitignore_build
            } else {
                build_gitignore
            }
        }

        fn file_reads(&self) -> Vec<PathBuf> {
            self.file_reads
                .lock()
                .expect("file-read log lock should remain available")
                .clone()
        }

        fn statuses(&self) -> Vec<(PathBuf, usize)> {
            self.statuses
                .lock()
                .expect("status log lock should remain available")
                .clone()
        }

        fn completions(&self) -> Vec<PathBuf> {
            self.completions
                .lock()
                .expect("completion log lock should remain available")
                .clone()
        }
    }

    #[derive(Clone, Default)]
    struct RecordingWriter {
        bytes: Arc<Mutex<Vec<u8>>>,
    }

    impl RecordingWriter {
        fn snapshot(&self) -> Vec<u8> {
            self.bytes
                .lock()
                .expect("recording writer lock should remain available")
                .clone()
        }
    }

    impl Write for RecordingWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.bytes
                .lock()
                .expect("recording writer lock should remain available")
                .extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[derive(Clone, Default)]
    struct BrokenPipeWriter {
        calls: Arc<AtomicUsize>,
    }

    impl Write for BrokenPipeWriter {
        fn write(&mut self, _bytes: &[u8]) -> io::Result<usize> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "injected header broken pipe",
            ))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[derive(Clone, Default)]
    struct FailAfterHeaderWriter {
        writes: Arc<AtomicUsize>,
        accepted: Arc<Mutex<Vec<u8>>>,
    }

    #[derive(Clone)]
    struct BrokenPipeAtWriter {
        fail_at: usize,
        writes: Arc<AtomicUsize>,
        accepted: Arc<Mutex<Vec<u8>>>,
    }

    impl BrokenPipeAtWriter {
        fn new(fail_at: usize) -> Self {
            Self {
                fail_at,
                writes: Arc::new(AtomicUsize::new(0)),
                accepted: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn snapshot(&self) -> Vec<u8> {
            self.accepted
                .lock()
                .expect("accepted-byte lock should remain available")
                .clone()
        }
    }

    impl Write for BrokenPipeAtWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let index = self.writes.fetch_add(1, Ordering::SeqCst);
            if index == self.fail_at {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "injected phase Broken Pipe",
                ));
            }
            self.accepted
                .lock()
                .expect("accepted-byte lock should remain available")
                .extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Write for FailAfterHeaderWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let index = self.writes.fetch_add(1, Ordering::SeqCst);
            if index == 0 {
                self.accepted
                    .lock()
                    .expect("accepted-byte lock should remain available")
                    .extend_from_slice(bytes);
                Ok(bytes.len())
            } else {
                Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "injected record write failure",
                ))
            }
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn app_streaming_config(root: &Path) -> Config {
        let mut config = Config::with_root(root.to_path_buf());
        config.scan.show_files = true;
        config.render.no_win_banner = true;
        config.render.no_indent = true;
        config
    }

    struct CapturedRun {
        exit: AppExit,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    }

    fn utf8(bytes: &[u8]) -> &str {
        std::str::from_utf8(bytes).expect("test output must be valid UTF-8")
    }

    fn fault_diagnostic(root: &Path, fault: AppFault) -> Diagnostic {
        match fault {
            AppFault::NestedPermissionDenied => Diagnostic {
                path: root.join("b-fault"),
                operation: DiagnosticOperation::ReadDirectory,
                kind: DiagnosticKind::PermissionDenied,
                message: "injected child permission denial".to_string(),
                os_code: None,
            },
            AppFault::MidIterationIo => Diagnostic {
                path: root.to_path_buf(),
                operation: DiagnosticOperation::ReadEntry,
                kind: DiagnosticKind::Io,
                message: "injected entry iteration failure".to_string(),
                os_code: None,
            },
            AppFault::MetadataNotFoundAfterEnumeration => Diagnostic {
                path: root.join("b-fault").join("vanished.txt"),
                operation: DiagnosticOperation::Metadata,
                kind: DiagnosticKind::NotFound,
                message: "injected post-enumeration deletion".to_string(),
                os_code: None,
            },
            AppFault::GitignoreRead => Diagnostic {
                path: root.join(".gitignore"),
                operation: DiagnosticOperation::GitignoreRead,
                kind: DiagnosticKind::PermissionDenied,
                message: "injected gitignore read denial".to_string(),
                os_code: None,
            },
            AppFault::GitignoreParse => Diagnostic {
                path: root.join(".gitignore"),
                operation: DiagnosticOperation::GitignoreParse,
                kind: DiagnosticKind::InvalidData,
                message: "line 2: error parsing glob '[z-a]': invalid range; 'z' > 'a'".to_string(),
                os_code: None,
            },
            AppFault::GitignoreBuild => Diagnostic {
                path: root.join(".gitignore"),
                operation: DiagnosticOperation::GitignoreBuild,
                kind: DiagnosticKind::InvalidData,
                message: concat!(
                    "invalid definition (format is type:glob, e.g., ",
                    "html:*.html)"
                )
                .to_string(),
                os_code: None,
            },
        }
    }

    fn expected_warning(root: &Path, fault: AppFault) -> String {
        let diagnostic = fault_diagnostic(root, fault);
        let operation = match diagnostic.operation {
            DiagnosticOperation::ReadDirectory => "read_directory",
            DiagnosticOperation::ReadEntry => "read_entry",
            DiagnosticOperation::Metadata => "metadata",
            DiagnosticOperation::GitignoreRead => "gitignore_read",
            DiagnosticOperation::GitignoreParse => "gitignore_parse",
            DiagnosticOperation::GitignoreBuild => "gitignore_build",
        };
        let kind = match diagnostic.kind {
            DiagnosticKind::PermissionDenied => "permission_denied",
            DiagnosticKind::NotFound => "not_found",
            DiagnosticKind::InvalidData => "invalid_data",
            DiagnosticKind::Io => "io",
        };
        format!(
            "tree++: warning: scan operation={operation} kind={kind} \
             os_code=none path={}: {}\n",
            diagnostic.path.display(),
            diagnostic.message
        )
    }

    fn expected_strict(root: &Path, fault: AppFault) -> String {
        let diagnostic = fault_diagnostic(root, fault);
        let operation = match diagnostic.operation {
            DiagnosticOperation::ReadDirectory => "ReadDirectory",
            DiagnosticOperation::ReadEntry => "ReadEntry",
            DiagnosticOperation::Metadata => "Metadata",
            DiagnosticOperation::GitignoreRead => "GitignoreRead",
            DiagnosticOperation::GitignoreParse => "GitignoreParse",
            DiagnosticOperation::GitignoreBuild => "GitignoreBuild",
        };
        format!(
            "tree++: Scan error: Scan failed during {operation} at {}: {}\n",
            diagnostic.path.display(),
            diagnostic.message
        )
    }

    fn expected_fault_tree(root: &Path, fault: AppFault, report: bool) -> String {
        let header = crate::render::format_root_path_display(root, true).unwrap();
        let (root_files, b_files, visible_files): (&str, &str, u64) = match fault {
            AppFault::NestedPermissionDenied => ("keep-root.txt\n", "", 3),
            AppFault::MetadataNotFoundAfterEnumeration => {
                ("keep-root.txt\n", "  keep-before.txt\n", 4)
            }
            AppFault::GitignoreParse => (
                ".gitignore\nkeep-root.txt\n",
                "  keep-before.txt\n  vanished.txt\n",
                6,
            ),
            AppFault::GitignoreRead | AppFault::GitignoreBuild => (
                ".gitignore\ndrop.tmp\nkeep-root.txt\n",
                "  keep-before.txt\n  vanished.txt\n",
                7,
            ),
            AppFault::MidIterationIo => {
                ("keep-root.txt\n", "  keep-before.txt\n  vanished.txt\n", 5)
            }
        };
        let mut expected = format!(
            "{header}\n{root_files}a-good\n  keep-a.txt\nb-fault\n\
             {b_files}z-later\n  keep-z.txt\n"
        );
        if report {
            expected.push_str(&format!("3 directory, {visible_files} files in 0.000s\n"));
        }
        expected
    }

    fn expected_strict_streaming_prefix(root: &Path, fault: AppFault) -> String {
        let header = format!(
            "{}\n",
            crate::render::format_root_path_display(root, true).unwrap()
        );
        match fault {
            AppFault::NestedPermissionDenied | AppFault::MetadataNotFoundAfterEnumeration => {
                format!("{header}keep-root.txt\na-good\n  keep-a.txt\nb-fault\n")
            }
            AppFault::MidIterationIo
            | AppFault::GitignoreRead
            | AppFault::GitignoreParse
            | AppFault::GitignoreBuild => header,
        }
    }

    fn run_fault_application(
        root: &Path,
        reader: &AppScriptedReader,
        fault: AppFault,
        policy: ErrorPolicy,
        batch_threads: Option<usize>,
        report: bool,
        extra_args: &[OsString],
    ) -> CapturedRun {
        let policy_name = match policy {
            ErrorPolicy::Strict => "strict",
            ErrorPolicy::Warn => "warn",
            ErrorPolicy::Ignore => "ignore",
        };
        let mut args = vec![
            root.as_os_str().to_os_string(),
            OsString::from("/F"),
            OsString::from("/NB"),
            OsString::from("/NI"),
            OsString::from("--errors"),
            OsString::from(policy_name),
        ];
        if fault.uses_gitignore() {
            args.push(OsString::from("/G"));
        }
        if let Some(threads) = batch_threads {
            args.extend([
                OsString::from("/B"),
                OsString::from("/T"),
                OsString::from(threads.to_string()),
            ]);
        }
        if report {
            args.push(OsString::from("/RP"));
        }
        args.extend_from_slice(extra_args);

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let clock = FixedClock(Instant::now());
        let mut banner = UnexpectedBanner;
        let mut environment = Environment {
            stdout: &mut stdout,
            stderr: &mut stderr,
            stdout_is_terminal: false,
            clock: &clock,
            banner_provider: &mut banner,
        };
        let exit = run_with_scanner(
            args,
            &mut environment,
            reader,
            AppScriptedReader::gitignore_build_for(fault),
        );
        CapturedRun {
            exit,
            stdout,
            stderr,
        }
    }

    fn run_scripted_application(
        reader: &AppScriptedReader,
        args: impl IntoIterator<Item = OsString>,
    ) -> CapturedRun {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let clock = FixedClock(Instant::now());
        let mut banner = UnexpectedBanner;
        let mut environment = Environment {
            stdout: &mut stdout,
            stderr: &mut stderr,
            stdout_is_terminal: false,
            clock: &clock,
            banner_provider: &mut banner,
        };
        let exit = run_with_scanner(args, &mut environment, reader, build_gitignore);
        CapturedRun {
            exit,
            stdout,
            stderr,
        }
    }

    #[test]
    fn scanner_diagnostic_renderer_is_exact_single_line_and_order_preserving() {
        let raw_path = PathBuf::from(OsString::from_wide(&[
            b'C' as u16,
            b':' as u16,
            b'\\' as u16,
            b'r' as u16,
            b'a' as u16,
            b'w' as u16,
            b'-' as u16,
            0xD800,
            b'-' as u16,
            b'\n' as u16,
            b'\r' as u16,
            b'\t' as u16,
            0,
            0x001F,
            b'.' as u16,
            b't' as u16,
            b'x' as u16,
            b't' as u16,
        ]));
        let first = Diagnostic {
            path: raw_path,
            operation: DiagnosticOperation::ReadDirectory,
            kind: DiagnosticKind::PermissionDenied,
            message: "denied\nline\rreturn\ttab\0nul\u{1f}unit".to_string(),
            os_code: Some(-5),
        };
        let duplicate = Diagnostic {
            path: PathBuf::from(r"C:\later\same.txt"),
            operation: DiagnosticOperation::Metadata,
            kind: DiagnosticKind::Io,
            message: "metadata failed".to_string(),
            os_code: None,
        };
        let diagnostics = vec![first.clone(), duplicate.clone(), duplicate];

        let mut warnings = Vec::new();
        write_scan_diagnostics(&diagnostics, &mut warnings).expect("diagnostics should render");
        let expected_warnings = concat!(
            "tree++: warning: scan operation=read_directory kind=permission_denied ",
            "os_code=-5 path=C:\\raw-�-\\n\\r\\t\\u{0}\\u{1f}.txt: ",
            "denied\\nline\\rreturn\\ttab\\u{0}nul\\u{1f}unit\n",
            "tree++: warning: scan operation=metadata kind=io os_code=none ",
            "path=C:\\later\\same.txt: metadata failed\n",
            "tree++: warning: scan operation=metadata kind=io os_code=none ",
            "path=C:\\later\\same.txt: metadata failed\n",
        );
        assert_eq!(warnings, expected_warnings.as_bytes());

        let mut strict = Vec::new();
        let exit = report_error(
            &TreeppError::Scan(ScanError::from_diagnostic(first)),
            &mut strict,
        );
        assert_eq!(exit, AppExit::SCAN);
        let expected_strict = concat!(
            "tree++: Scan error: Scan failed during ReadDirectory at ",
            "C:\\raw-�-\\n\\r\\t\\u{0}\\u{1f}.txt: ",
            "denied\\nline\\rreturn\\ttab\\u{0}nul\\u{1f}unit\n",
        );
        assert_eq!(strict, expected_strict.as_bytes());

        let mutations = [
            expected_warnings.replacen("read_directory", "read_entry", 1),
            expected_warnings.replacen("permission_denied", "not_found", 1),
            expected_warnings.replacen("os_code=-5", "os_code=5", 1),
            expected_warnings.replacen('�', "?", 1),
            expected_warnings.replacen("metadata failed", "metadata changed", 1),
            expected_warnings.replacen("path=C:\\later\\same.txt: metadata failed\n", "", 1),
        ];
        for mutation in mutations {
            assert_ne!(warnings, mutation.as_bytes());
        }
        assert_ne!(
            strict,
            expected_strict
                .replacen("ReadDirectory", "ReadEntry", 1)
                .as_bytes()
        );
    }

    #[test]
    fn scanner_policy_matrix_is_exact_across_streaming_batch_and_threads() {
        let fixture = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(fixture.path()).unwrap();
        let modes = [None, Some(1), Some(2), Some(4), Some(8)];
        let policies = [ErrorPolicy::Strict, ErrorPolicy::Warn, ErrorPolicy::Ignore];

        for fault in AppFault::ALL {
            for mode in modes {
                for policy in policies {
                    let reader = AppScriptedReader::fault_fixture(&root, fault);
                    let result =
                        run_fault_application(&root, &reader, fault, policy, mode, false, &[]);
                    let context = format!("fault={fault:?} mode={mode:?} policy={policy:?}");

                    match policy {
                        ErrorPolicy::Strict => {
                            assert_eq!(result.exit, AppExit::SCAN, "{context}");
                            assert_eq!(
                                result.stderr,
                                expected_strict(&root, fault).as_bytes(),
                                "{context}"
                            );
                            let expected_stdout = if mode.is_some() {
                                String::new()
                            } else {
                                expected_strict_streaming_prefix(&root, fault)
                            };
                            assert_eq!(result.stdout, expected_stdout.as_bytes(), "{context}");
                        }
                        ErrorPolicy::Warn => {
                            assert_eq!(result.exit, AppExit::SUCCESS, "{context}");
                            assert_eq!(
                                result.stdout,
                                expected_fault_tree(&root, fault, false).as_bytes(),
                                "{context}"
                            );
                            assert_eq!(
                                result.stderr,
                                expected_warning(&root, fault).as_bytes(),
                                "{context}"
                            );
                        }
                        ErrorPolicy::Ignore => {
                            assert_eq!(result.exit, AppExit::SUCCESS, "{context}");
                            assert_eq!(
                                result.stdout,
                                expected_fault_tree(&root, fault, false).as_bytes(),
                                "{context}"
                            );
                            assert!(result.stderr.is_empty(), "{context}");
                        }
                    }

                    let reads = reader.reads();
                    assert_eq!(
                        reads.iter().filter(|path| *path == &root).count(),
                        1,
                        "{context}"
                    );
                    let mut read_counts = HashMap::<PathBuf, usize>::new();
                    for path in &reads {
                        *read_counts.entry(path.clone()).or_default() += 1;
                    }
                    assert!(
                        read_counts.values().all(|count| *count == 1),
                        "{context}: {read_counts:?}"
                    );
                    if policy == ErrorPolicy::Strict
                        && (mode.is_none()
                            || !matches!(
                                fault,
                                AppFault::NestedPermissionDenied
                                    | AppFault::MetadataNotFoundAfterEnumeration
                            ))
                    {
                        let expected_reads = if matches!(
                            fault,
                            AppFault::NestedPermissionDenied
                                | AppFault::MetadataNotFoundAfterEnumeration
                        ) {
                            vec![root.clone(), root.join("a-good"), root.join("b-fault")]
                        } else {
                            vec![root.clone()]
                        };
                        assert_eq!(reads, expected_reads, "{context}");
                    } else {
                        let mut sorted_reads = reads.clone();
                        sorted_reads.sort();
                        let mut expected_reads = vec![
                            root.clone(),
                            root.join("a-good"),
                            root.join("b-fault"),
                            root.join("z-later"),
                        ];
                        expected_reads.sort();
                        assert_eq!(sorted_reads, expected_reads, "{context}");
                    }
                    let statuses = reader.statuses();
                    let mut status_counts = HashMap::<PathBuf, usize>::new();
                    for (path, _) in statuses {
                        *status_counts.entry(path).or_default() += 1;
                    }
                    assert!(
                        status_counts.values().all(|count| *count == 1),
                        "{context}: {status_counts:?}"
                    );
                    assert_eq!(
                        reader.file_reads(),
                        if fault.uses_gitignore() {
                            vec![root.join(".gitignore")]
                        } else {
                            Vec::new()
                        },
                        "{context}"
                    );
                    if mode.is_some() {
                        let completions = reader.completions();
                        assert_eq!(completions.first(), Some(&root), "{context}");
                    }
                }
            }

            for mode in [None, Some(4)] {
                let reader = AppScriptedReader::fault_fixture(&root, fault);
                let result = run_fault_application(
                    &root,
                    &reader,
                    fault,
                    ErrorPolicy::Warn,
                    mode,
                    true,
                    &[],
                );
                assert_eq!(result.exit, AppExit::SUCCESS, "report {fault:?} {mode:?}");
                assert_eq!(
                    result.stdout,
                    expected_fault_tree(&root, fault, true).as_bytes(),
                    "report {fault:?} {mode:?}"
                );
                assert_eq!(
                    result.stderr,
                    expected_warning(&root, fault).as_bytes(),
                    "report {fault:?} {mode:?}"
                );
            }

            for policy in [ErrorPolicy::Warn, ErrorPolicy::Ignore] {
                let reader = AppScriptedReader::fault_fixture(&root, fault);
                let mut config = app_streaming_config(&root);
                config.scan.error_policy = policy;
                config.scan.respect_gitignore = fault.uses_gitignore();
                let clock = FixedClock(Instant::now());
                let exclusions = crate::output::ScanExclusions::default();
                let services = ScanServices::with_scan_exclusions_and_gitignore_builder(
                    &reader,
                    &exclusions,
                    &clock,
                    AppScriptedReader::gitignore_build_for(fault),
                );
                let outcome = scan_streaming_with_services(&config, &services, |_| {
                    Ok(StreamControl::Continue)
                })
                .unwrap();
                assert!(!outcome.complete, "direct outcome {fault:?} {policy:?}");
                assert_eq!(
                    outcome.diagnostics,
                    if policy == ErrorPolicy::Warn {
                        vec![fault_diagnostic(&root, fault)]
                    } else {
                        Vec::new()
                    },
                    "direct outcome {fault:?} {policy:?}"
                );
            }
        }
    }

    #[test]
    fn scanner_root_read_failure_is_fatal_for_every_policy_and_mode() {
        let fixture = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(fixture.path()).unwrap();
        let expected_stderr = format!(
            "tree++: Scan error: Permission denied: {}\n",
            root.display()
        );
        let expected_header = format!(
            "{}\n",
            crate::render::format_root_path_display(&root, true).unwrap()
        );

        for mode in [None, Some(4)] {
            for policy in [ErrorPolicy::Strict, ErrorPolicy::Warn, ErrorPolicy::Ignore] {
                let reader = AppScriptedReader::root_failure_fixture(&root);
                let result = run_fault_application(
                    &root,
                    &reader,
                    AppFault::MidIterationIo,
                    policy,
                    mode,
                    false,
                    &[],
                );
                assert_eq!(result.exit, AppExit::SCAN, "{mode:?} {policy:?}");
                assert_eq!(
                    result.stdout,
                    if mode.is_some() {
                        b"".as_slice()
                    } else {
                        expected_header.as_bytes()
                    },
                    "{mode:?} {policy:?}"
                );
                assert_eq!(
                    result.stderr,
                    expected_stderr.as_bytes(),
                    "{mode:?} {policy:?}"
                );
                assert_eq!(reader.reads(), vec![root.clone()]);
                assert_eq!(reader.statuses(), vec![(root.clone(), 0)]);
            }
        }
    }

    #[test]
    fn scanner_strict_first_error_is_mode_thread_and_reverse_stable() {
        let fixture = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(fixture.path()).unwrap();

        for reverse in [false, true] {
            let selected_name = if reverse { "z-later" } else { "a-first" };
            let selected_message = if reverse {
                "injected z-later failure"
            } else {
                "injected a-first failure"
            };
            let expected_stderr = format!(
                "tree++: Scan error: Scan failed during ReadDirectory at {}: \
                 {selected_message}\n",
                root.join(selected_name).display()
            );
            let expected_streaming = format!(
                "{}\n{selected_name}\n",
                crate::render::format_root_path_display(&root, true).unwrap()
            );
            let reverse_args = if reverse {
                vec![OsString::from("/R")]
            } else {
                Vec::new()
            };

            for _ in 0..25 {
                let stream_reader = AppScriptedReader::strict_first_fixture(&root);
                let stream = run_fault_application(
                    &root,
                    &stream_reader,
                    AppFault::MidIterationIo,
                    ErrorPolicy::Strict,
                    None,
                    false,
                    &reverse_args,
                );
                assert_eq!(stream.exit, AppExit::SCAN);
                assert_eq!(stream.stdout, expected_streaming.as_bytes());
                assert_eq!(stream.stderr, expected_stderr.as_bytes());
                assert_eq!(
                    stream_reader.reads(),
                    vec![root.clone(), root.join(selected_name)]
                );

                for threads in [1, 2, 4, 8] {
                    let batch_reader = AppScriptedReader::strict_first_fixture(&root);
                    let batch = run_fault_application(
                        &root,
                        &batch_reader,
                        AppFault::MidIterationIo,
                        ErrorPolicy::Strict,
                        Some(threads),
                        false,
                        &reverse_args,
                    );
                    assert_eq!(batch.exit, AppExit::SCAN, "threads={threads}");
                    assert!(batch.stdout.is_empty(), "threads={threads}");
                    assert_eq!(
                        batch.stderr,
                        expected_stderr.as_bytes(),
                        "threads={threads}"
                    );
                    let mut reads = batch_reader.reads();
                    reads.sort();
                    let mut expected_reads =
                        vec![root.clone(), root.join("a-first"), root.join("z-later")];
                    expected_reads.sort();
                    assert_eq!(reads, expected_reads, "threads={threads}");
                }
            }
        }
    }

    #[test]
    fn scanner_ignore_is_silent_but_outcome_is_incomplete() {
        let fixture = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(fixture.path()).unwrap();

        for batch in [false, true] {
            for policy in [ErrorPolicy::Warn, ErrorPolicy::Ignore] {
                let reader =
                    AppScriptedReader::fault_fixture(&root, AppFault::NestedPermissionDenied);
                let mut config = app_streaming_config(&root);
                config.batch_mode = batch;
                config.scan.error_policy = policy;
                let clock = FixedClock(Instant::now());
                let exclusions = crate::output::ScanExclusions::default();
                let services = ScanServices::with_scan_exclusions(&reader, &exclusions, &clock);
                let (visible_stats, diagnostics, complete) = if batch {
                    let outcome = scan_with_services(&config, &services).unwrap();
                    (outcome.visible_stats, outcome.diagnostics, outcome.complete)
                } else {
                    let outcome = scan_streaming_with_services(&config, &services, |_| {
                        Ok(StreamControl::Continue)
                    })
                    .unwrap();
                    (outcome.visible_stats, outcome.diagnostics, outcome.complete)
                };
                assert_eq!(
                    visible_stats,
                    crate::scan::VisibleStats {
                        directories: 3,
                        files: 3,
                    }
                );
                assert!(!complete);
                assert_eq!(
                    diagnostics,
                    if policy == ErrorPolicy::Warn {
                        vec![fault_diagnostic(&root, AppFault::NestedPermissionDenied)]
                    } else {
                        Vec::new()
                    }
                );

                let public_reader =
                    AppScriptedReader::fault_fixture(&root, AppFault::NestedPermissionDenied);
                let result = run_fault_application(
                    &root,
                    &public_reader,
                    AppFault::NestedPermissionDenied,
                    policy,
                    batch.then_some(4),
                    false,
                    &[],
                );
                assert_eq!(
                    result.stdout,
                    expected_fault_tree(&root, AppFault::NestedPermissionDenied, false).as_bytes()
                );
                assert_eq!(
                    result.stderr,
                    if policy == ErrorPolicy::Warn {
                        expected_warning(&root, AppFault::NestedPermissionDenied).into_bytes()
                    } else {
                        Vec::new()
                    }
                );
            }
        }
    }

    #[test]
    fn scanner_silent_suppresses_notice_not_warning() {
        let fixture = tempfile::tempdir().unwrap();
        let real_root = fixture.path().join("root");
        fs::create_dir(&real_root).unwrap();
        let root = dunce::canonicalize(&real_root).unwrap();
        let expected_tree = expected_fault_tree(&root, AppFault::NestedPermissionDenied, false);
        let warning = expected_warning(&root, AppFault::NestedPermissionDenied);

        for (index, policy, silent) in [
            (0, ErrorPolicy::Warn, false),
            (1, ErrorPolicy::Warn, true),
            (2, ErrorPolicy::Ignore, true),
        ] {
            let output_path = fixture.path().join(format!("result-{index}.txt"));
            let reader = AppScriptedReader::fault_fixture(&root, AppFault::NestedPermissionDenied);
            let mut extra = vec![OsString::from("/O"), output_path.as_os_str().to_os_string()];
            if silent {
                extra.push(OsString::from("/SI"));
            }
            let result = run_fault_application(
                &root,
                &reader,
                AppFault::NestedPermissionDenied,
                policy,
                None,
                false,
                &extra,
            );

            assert_eq!(result.exit, AppExit::SUCCESS);
            assert_eq!(fs::read(&output_path).unwrap(), expected_tree.as_bytes());
            assert_eq!(
                result.stdout,
                if silent {
                    Vec::new()
                } else {
                    expected_tree.as_bytes().to_vec()
                }
            );
            let expected_stderr = match (policy, silent) {
                (ErrorPolicy::Warn, false) => {
                    format!("{warning}output: {}\n", output_path.display()).into_bytes()
                }
                (ErrorPolicy::Warn, true) => warning.as_bytes().to_vec(),
                (ErrorPolicy::Ignore, true) => Vec::new(),
                _ => unreachable!(),
            };
            assert_eq!(result.stderr, expected_stderr);
        }
    }

    #[test]
    fn scanner_strict_streaming_file_preserves_target_and_removes_temp() {
        let fixture = tempfile::tempdir().unwrap();
        let real_root = fixture.path().join("root");
        fs::create_dir(&real_root).unwrap();
        let root = dunce::canonicalize(&real_root).unwrap();

        for silent in [false, true] {
            let output_path = fixture
                .path()
                .join(if silent { "silent.txt" } else { "normal.txt" });
            fs::write(&output_path, b"old destination").unwrap();
            let mut before = fs::read_dir(fixture.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<Vec<_>>();
            before.sort();

            let reader = AppScriptedReader::fault_fixture(&root, AppFault::NestedPermissionDenied);
            let mut extra = vec![OsString::from("/O"), output_path.as_os_str().to_os_string()];
            if silent {
                extra.push(OsString::from("/SI"));
            }
            let result = run_fault_application(
                &root,
                &reader,
                AppFault::NestedPermissionDenied,
                ErrorPolicy::Strict,
                None,
                false,
                &extra,
            );

            assert_eq!(result.exit, AppExit::SCAN);
            assert_eq!(fs::read(&output_path).unwrap(), b"old destination");
            assert_eq!(
                result.stdout,
                if silent {
                    Vec::new()
                } else {
                    expected_strict_streaming_prefix(&root, AppFault::NestedPermissionDenied)
                        .into_bytes()
                }
            );
            assert_eq!(
                result.stderr,
                expected_strict(&root, AppFault::NestedPermissionDenied).as_bytes()
            );
            let mut after = fs::read_dir(fixture.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<Vec<_>>();
            after.sort();
            assert_eq!(after, before, "temporary output artifact leaked");
        }
    }

    #[test]
    fn scanner_strict_streaming_stdout_retains_only_written_prefix() {
        let fixture = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(fixture.path()).unwrap();
        let expected_prefix =
            expected_strict_streaming_prefix(&root, AppFault::NestedPermissionDenied);

        for _ in 0..4 {
            let reader = AppScriptedReader::fault_fixture(&root, AppFault::NestedPermissionDenied);
            let result = run_fault_application(
                &root,
                &reader,
                AppFault::NestedPermissionDenied,
                ErrorPolicy::Strict,
                None,
                false,
                &[],
            );
            assert_eq!(result.exit, AppExit::SCAN);
            assert_eq!(result.stdout, expected_prefix.as_bytes());
            assert_eq!(
                result.stderr,
                expected_strict(&root, AppFault::NestedPermissionDenied).as_bytes()
            );
            assert_eq!(
                reader.reads(),
                vec![root.clone(), root.join("a-good"), root.join("b-fault")]
            );
            assert!(
                !String::from_utf8(result.stdout)
                    .unwrap()
                    .contains("z-later")
            );
        }
    }

    #[test]
    fn scanner_output_failures_are_exit_three_not_scan() {
        let fixture = tempfile::tempdir().unwrap();
        let real_root = fixture.path().join("root");
        fs::create_dir(&real_root).unwrap();
        let root = dunce::canonicalize(&real_root).unwrap();

        for batch in [false, true] {
            let output_path = fixture
                .path()
                .join(if batch { "batch.txt" } else { "stream.txt" });
            fs::write(&output_path, b"old destination").unwrap();
            let mut before = fs::read_dir(fixture.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<Vec<_>>();
            before.sort();
            let reader = AppScriptedReader::writer_error_fixture(&root);
            let mut stdout: Box<dyn Write> = if batch {
                Box::new(NonBrokenFailingStdout)
            } else {
                Box::new(FailAfterHeaderWriter::default())
            };
            let mut stderr = Vec::new();
            let clock = FixedClock(Instant::now());
            let mut banner = UnexpectedBanner;
            let mut environment = Environment {
                stdout: &mut stdout,
                stderr: &mut stderr,
                stdout_is_terminal: true,
                clock: &clock,
                banner_provider: &mut banner,
            };
            let mut args = vec![
                root.as_os_str().to_os_string(),
                OsString::from("/F"),
                OsString::from("/NB"),
                OsString::from("/NI"),
                OsString::from("/O"),
                output_path.as_os_str().to_os_string(),
            ];
            if batch {
                args.push(OsString::from("/B"));
            }

            let exit = run_with_scanner(args, &mut environment, &reader, build_gitignore);
            assert_eq!(exit, AppExit::OUTPUT);
            assert_eq!(fs::read(&output_path).unwrap(), b"old destination");
            let source_message = if batch {
                "injected non-Broken-Pipe stdout failure"
            } else {
                "injected record write failure"
            };
            assert_eq!(
                stderr,
                format!(
                    "tree++: Output error: Failed to write to stdout\n\
                     Caused by: {source_message}\n"
                )
                .as_bytes()
            );
            assert!(!String::from_utf8(stderr).unwrap().contains("Scan error"));
            let mut after = fs::read_dir(fixture.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<Vec<_>>();
            after.sort();
            assert_eq!(after, before, "temporary output artifact leaked");
        }
    }

    #[test]
    fn scanner_warning_write_failure_is_exit_three_and_aborts_file() {
        let fixture = tempfile::tempdir().unwrap();
        let real_root = fixture.path().join("root");
        fs::create_dir(&real_root).unwrap();
        let root = dunce::canonicalize(&real_root).unwrap();
        let output_path = fixture.path().join("result.txt");
        fs::write(&output_path, b"old destination").unwrap();
        let mut before = fs::read_dir(fixture.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        before.sort();

        let reader = AppScriptedReader::fault_fixture(&root, AppFault::NestedPermissionDenied);
        let mut stdout = Vec::new();
        let mut stderr = FailingStderr::default();
        let clock = FixedClock(Instant::now());
        let mut banner = UnexpectedBanner;
        let mut environment = Environment {
            stdout: &mut stdout,
            stderr: &mut stderr,
            stdout_is_terminal: false,
            clock: &clock,
            banner_provider: &mut banner,
        };
        let exit = run_with_scanner(
            [
                root.as_os_str().to_os_string(),
                OsString::from("/F"),
                OsString::from("/NB"),
                OsString::from("/NI"),
                OsString::from("--errors"),
                OsString::from("warn"),
                OsString::from("/O"),
                output_path.as_os_str().to_os_string(),
            ],
            &mut environment,
            &reader,
            build_gitignore,
        );

        assert_eq!(exit, AppExit::OUTPUT);
        assert_eq!(stderr.calls, 2, "warning and error report each try once");
        assert_eq!(
            stdout,
            expected_fault_tree(&root, AppFault::NestedPermissionDenied, false).as_bytes()
        );
        assert_eq!(fs::read(&output_path).unwrap(), b"old destination");
        let mut after = fs::read_dir(fixture.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        after.sort();
        assert_eq!(after, before, "temporary output artifact leaked");

        let direct_reader =
            AppScriptedReader::fault_fixture(&root, AppFault::NestedPermissionDenied);
        let mut direct_stdout = Vec::new();
        let mut direct_stderr = FailingStderr::default();
        let mut direct_banner = UnexpectedBanner;
        let mut direct_environment = Environment {
            stdout: &mut direct_stdout,
            stderr: &mut direct_stderr,
            stdout_is_terminal: false,
            clock: &clock,
            banner_provider: &mut direct_banner,
        };
        let mut config = app_streaming_config(&root);
        config.scan.error_policy = ErrorPolicy::Warn;
        config.output.output_path = Some(output_path.clone());
        let error = execute_config_with_reader(
            config,
            &mut direct_environment,
            &direct_reader,
            build_gitignore,
            acquire_text_banner,
            crate::render::render,
        )
        .unwrap_err();
        let TreeppError::Output(OutputError::StderrFailed { source }) = error else {
            panic!("warning failure was retyped: {error:?}");
        };
        assert_eq!(source.kind(), io::ErrorKind::Other);
        assert_eq!(source.to_string(), "injected warning stderr failure");
        assert_eq!(fs::read(&output_path).unwrap(), b"old destination");
    }

    #[test]
    fn scanner_broken_pipe_phase_and_sink_matrix_preserves_execution_state() {
        #[derive(Clone, Copy, Debug)]
        enum Phase {
            Header,
            Event,
            Postlude,
            Report,
        }

        impl Phase {
            const ALL: [Self; 4] = [Self::Header, Self::Event, Self::Postlude, Self::Report];

            const fn visible_file(self) -> bool {
                !matches!(self, Self::Postlude)
            }

            const fn report(self) -> bool {
                matches!(self, Self::Report)
            }

            const fn fail_at(self) -> usize {
                match self {
                    Self::Header => 0,
                    Self::Event | Self::Postlude => 1,
                    Self::Report => 3,
                }
            }
        }

        let fixture = tempfile::tempdir().unwrap();
        let real_root = fixture.path().join("root");
        fs::create_dir(&real_root).unwrap();
        let root = dunce::canonicalize(&real_root).unwrap();
        let header = format!(
            "{}\n",
            crate::render::format_root_path_display(&root, true).unwrap()
        );
        let warning = expected_warning(&root, AppFault::MidIterationIo);

        for phase in Phase::ALL {
            let expected_prefix = match phase {
                Phase::Header => String::new(),
                Phase::Event | Phase::Postlude => header.clone(),
                Phase::Report => format!("{header}visible.txt\n\n"),
            };
            let expected_document = match phase {
                Phase::Postlude => format!("{header}\n"),
                Phase::Report => {
                    format!("{header}visible.txt\n\n0 directory, 1 files in 0.000s\n")
                }
                Phase::Header | Phase::Event => format!("{header}visible.txt\n\n"),
            };

            let direct_reader = AppScriptedReader::broken_pipe_fixture(&root, phase.visible_file());
            let direct_writer = BrokenPipeAtWriter::new(phase.fail_at());
            let mut config = app_streaming_config(&root);
            config.scan.error_policy = ErrorPolicy::Warn;
            config.render.show_report = phase.report();
            let mut session = OutputSession::prepare(&config, direct_writer.clone(), true).unwrap();
            let clock = FixedClock(Instant::now());
            let execution = execute_streaming_with_reader(
                &config,
                None,
                &mut session,
                &clock,
                &direct_reader,
                build_gitignore,
            )
            .unwrap();
            match (phase, execution) {
                (Phase::Header, StreamingExecution::StoppedBeforeScan) => {
                    assert!(direct_reader.reads().is_empty());
                    assert!(direct_reader.statuses().is_empty());
                }
                (
                    Phase::Event | Phase::Postlude | Phase::Report,
                    StreamingExecution::Scanned(outcome),
                ) => {
                    assert_eq!(
                        outcome.visible_stats,
                        crate::scan::VisibleStats {
                            directories: 0,
                            files: if phase.visible_file() { 1 } else { 0 },
                        }
                    );
                    assert!(!outcome.complete);
                    assert_eq!(
                        outcome.diagnostics,
                        vec![fault_diagnostic(&root, AppFault::MidIterationIo)]
                    );
                }
                (phase, execution) => {
                    panic!("wrong execution state for {phase:?}: {execution:?}")
                }
            }
            assert_eq!(direct_writer.snapshot(), expected_prefix.as_bytes());
            assert_eq!(
                session.finish().unwrap().control,
                StreamControl::StopSuccess
            );

            let stdout_only_reader =
                AppScriptedReader::broken_pipe_fixture(&root, phase.visible_file());
            let mut stdout_only = BrokenPipeAtWriter::new(phase.fail_at());
            let stdout_observer = stdout_only.clone();
            let mut stderr = Vec::new();
            let mut banner = UnexpectedBanner;
            let mut environment = Environment {
                stdout: &mut stdout_only,
                stderr: &mut stderr,
                stdout_is_terminal: true,
                clock: &clock,
                banner_provider: &mut banner,
            };
            let mut args = vec![
                root.as_os_str().to_os_string(),
                OsString::from("/F"),
                OsString::from("/NB"),
                OsString::from("/NI"),
                OsString::from("--errors"),
                OsString::from("warn"),
            ];
            if phase.report() {
                args.push(OsString::from("/RP"));
            }
            let exit = run_with_scanner(
                args.clone(),
                &mut environment,
                &stdout_only_reader,
                build_gitignore,
            );
            assert_eq!(exit, AppExit::SUCCESS, "{phase:?}");
            assert_eq!(stdout_observer.snapshot(), expected_prefix.as_bytes());
            assert_eq!(
                stderr,
                if matches!(phase, Phase::Header) {
                    Vec::new()
                } else {
                    warning.as_bytes().to_vec()
                },
                "{phase:?}"
            );

            let output_path = fixture.path().join(format!("broken-pipe-{phase:?}.txt"));
            let dual_reader = AppScriptedReader::broken_pipe_fixture(&root, phase.visible_file());
            let mut dual_stdout = BrokenPipeAtWriter::new(phase.fail_at());
            let dual_observer = dual_stdout.clone();
            let mut dual_stderr = Vec::new();
            let mut dual_banner = UnexpectedBanner;
            let mut dual_environment = Environment {
                stdout: &mut dual_stdout,
                stderr: &mut dual_stderr,
                stdout_is_terminal: true,
                clock: &clock,
                banner_provider: &mut dual_banner,
            };
            args.extend([OsString::from("/O"), output_path.as_os_str().to_os_string()]);
            let exit = run_with_scanner(args, &mut dual_environment, &dual_reader, build_gitignore);
            assert_eq!(exit, AppExit::SUCCESS, "{phase:?}");
            assert_eq!(dual_observer.snapshot(), expected_prefix.as_bytes());
            assert_eq!(
                fs::read(&output_path).unwrap(),
                expected_document.as_bytes(),
                "{phase:?}"
            );
            assert_eq!(
                dual_stderr,
                format!("{warning}output: {}\n", output_path.display()).as_bytes(),
                "{phase:?}"
            );
        }
    }

    #[test]
    fn scanner_disk_usage_overflow_is_exit_two_for_every_policy() {
        let fixture = tempfile::tempdir().unwrap();
        let real_root = fixture.path().join("root");
        fs::create_dir(&real_root).unwrap();
        let root = dunce::canonicalize(&real_root).unwrap();
        let output_path = fixture.path().join("result.txt");
        let expected_stderr = format!(
            "tree++: Scan error: Disk usage overflow while scanning: {}\n",
            root.display()
        );

        for (policy, policy_name) in [
            (ErrorPolicy::Strict, "strict"),
            (ErrorPolicy::Warn, "warn"),
            (ErrorPolicy::Ignore, "ignore"),
        ] {
            fs::write(&output_path, b"old destination").unwrap();
            let mut before = fs::read_dir(fixture.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<Vec<_>>();
            before.sort();

            let reader = AppScriptedReader::overflow_fixture(&root);
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let clock = FixedClock(Instant::now());
            let mut banner = UnexpectedBanner;
            let mut environment = Environment {
                stdout: &mut stdout,
                stderr: &mut stderr,
                stdout_is_terminal: false,
                clock: &clock,
                banner_provider: &mut banner,
            };
            let exit = run_with_scanner(
                [
                    root.as_os_str().to_os_string(),
                    OsString::from("/B"),
                    OsString::from("/DU"),
                    OsString::from("/NB"),
                    OsString::from("/O"),
                    output_path.as_os_str().to_os_string(),
                    OsString::from("--errors"),
                    OsString::from(policy_name),
                ],
                &mut environment,
                &reader,
                build_gitignore,
            );

            assert_eq!(exit, AppExit::SCAN, "{policy:?}");
            assert_eq!(exit.code(), 2, "{policy:?}");
            assert!(stdout.is_empty(), "{policy:?}");
            assert_eq!(stderr, expected_stderr.as_bytes(), "{policy:?}");
            assert_eq!(fs::read(&output_path).unwrap(), b"old destination");
            let mut after = fs::read_dir(fixture.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<Vec<_>>();
            after.sort();
            assert_eq!(
                after, before,
                "temporary output artifact leaked: {policy:?}"
            );

            for forbidden in ["tree++: warning:", "Caused by:", "output:"] {
                assert!(
                    !utf8(&stderr).contains(forbidden),
                    "{policy:?}: {forbidden}"
                );
            }

            let direct_reader = AppScriptedReader::overflow_fixture(&root);
            let mut config = Config::with_root(root.clone());
            config.path_explicitly_set = true;
            config.batch_mode = true;
            config.scan.error_policy = policy;
            config.render.no_win_banner = true;
            config.render.show_disk_usage = true;
            let mut session = OutputSession::prepare(&config, Vec::new(), false).unwrap();
            let direct_error = super::execute_batch_with_reader(
                &config,
                None,
                &mut session,
                &clock,
                &direct_reader,
                build_gitignore,
                crate::render::render,
            )
            .unwrap_err();
            match direct_error {
                TreeppError::Scan(ScanError::DiskUsageOverflow { path }) => {
                    assert_eq!(path, root, "{policy:?}");
                }
                error => panic!("overflow was retyped for {policy:?}: {error:?}"),
            }
        }

        assert_ne!(
            expected_stderr,
            expected_stderr.replacen("Disk usage overflow", "Scan operation warning", 1)
        );
        assert_ne!(fs::read(&output_path).unwrap(), b"changed destination");
    }

    #[test]
    fn scanner_report_uses_visible_stats_after_partial_scan() {
        let fixture = tempfile::tempdir().unwrap();
        let real_root = fixture.path().join("root");
        fs::create_dir(&real_root).unwrap();
        let root = dunce::canonicalize(&real_root).unwrap();
        let header = crate::render::format_root_path_display(&root, true).unwrap();
        let expected_files = format!(
            "{header}\nkeep-root.txt\na-fault\nb-visible\n  keep-child.txt\n  \
             deep-boundary\n3 directory, 2 files in 0.000s\n"
        );
        let expected_directories = format!(
            "{header}\na-fault\nb-visible\n  deep-boundary\n\
             3 directory in 0.000s\n"
        );
        let expected_warnings = format!(
            "tree++: warning: scan operation=read_directory \
             kind=permission_denied os_code=none path={}: \
             injected visible empty directory denial\n\
             tree++: warning: scan operation=metadata kind=not_found \
             os_code=none path={}: injected visible metadata disappearance\n",
            root.join("a-fault").display(),
            root.join("vanished-root.txt").display(),
        );

        for show_files in [true, false] {
            for batch in [false, true] {
                for (policy, policy_name) in
                    [(ErrorPolicy::Warn, "warn"), (ErrorPolicy::Ignore, "ignore")]
                {
                    let reader = AppScriptedReader::report_fixture(&root);
                    let mut args = vec![
                        root.as_os_str().to_os_string(),
                        OsString::from("/NB"),
                        OsString::from("/NI"),
                        OsString::from("/L"),
                        OsString::from("2"),
                        OsString::from("/RP"),
                        OsString::from("--errors"),
                        OsString::from(policy_name),
                    ];
                    if show_files {
                        args.push(OsString::from("/F"));
                    }
                    if batch {
                        args.extend([
                            OsString::from("/B"),
                            OsString::from("/T"),
                            OsString::from("4"),
                        ]);
                    }

                    let result = run_scripted_application(&reader, args);
                    let context =
                        format!("show_files={show_files} batch={batch} policy={policy:?}");
                    assert_eq!(result.exit, AppExit::SUCCESS, "{context}");
                    assert_eq!(
                        result.stdout,
                        if show_files {
                            expected_files.as_bytes()
                        } else {
                            expected_directories.as_bytes()
                        },
                        "{context}"
                    );
                    assert_eq!(
                        result.stderr,
                        if policy == ErrorPolicy::Warn {
                            expected_warnings.as_bytes()
                        } else {
                            b""
                        },
                        "{context}"
                    );

                    let mut reads = reader.reads();
                    reads.sort();
                    let mut expected_reads =
                        vec![root.clone(), root.join("a-fault"), root.join("b-visible")];
                    expected_reads.sort();
                    assert_eq!(reads, expected_reads, "{context}");
                    assert!(
                        !reader
                            .reads()
                            .contains(&root.join("b-visible/deep-boundary")),
                        "depth-hidden subtree was read: {context}"
                    );
                }
            }
        }

        let expected_disk_usage = format!(
            "{header}\nroot.bin        2\nboundary        15\n\
             1 directory, 1 files in 0.000s\n"
        );
        let expected_disk_usage_warning = format!(
            "tree++: warning: scan operation=read_entry kind=io \
             os_code=none path={}: injected measure-only iteration failure\n",
            root.join("boundary").display(),
        );
        for (policy, policy_name) in [(ErrorPolicy::Warn, "warn"), (ErrorPolicy::Ignore, "ignore")]
        {
            let reader = AppScriptedReader::disk_usage_report_fixture(&root);
            let result = run_scripted_application(
                &reader,
                [
                    root.as_os_str().to_os_string(),
                    OsString::from("/F"),
                    OsString::from("/B"),
                    OsString::from("/DU"),
                    OsString::from("/L"),
                    OsString::from("1"),
                    OsString::from("/RP"),
                    OsString::from("/NB"),
                    OsString::from("/NI"),
                    OsString::from("--errors"),
                    OsString::from(policy_name),
                ],
            );
            assert_eq!(result.exit, AppExit::SUCCESS, "{policy:?}");
            assert_eq!(result.stdout, expected_disk_usage.as_bytes(), "{policy:?}");
            assert_eq!(
                result.stderr,
                if policy == ErrorPolicy::Warn {
                    expected_disk_usage_warning.as_bytes()
                } else {
                    b""
                },
                "{policy:?}"
            );

            let direct_reader = AppScriptedReader::disk_usage_report_fixture(&root);
            let mut config = Config::with_root(root.clone());
            config.path_explicitly_set = true;
            config.batch_mode = true;
            config.scan.show_files = true;
            config.scan.max_depth = Some(1);
            config.scan.error_policy = policy;
            config.render.no_win_banner = true;
            config.render.no_indent = true;
            config.render.show_disk_usage = true;
            config.render.show_size = true;
            config.render.show_report = true;
            let clock = FixedClock(Instant::now());
            let exclusions = crate::output::ScanExclusions::default();
            let services = ScanServices::with_scan_exclusions(&direct_reader, &exclusions, &clock);
            let outcome = scan_with_services(&config, &services).unwrap();
            assert_eq!(
                outcome.visible_stats,
                crate::scan::VisibleStats {
                    directories: 1,
                    files: 1,
                }
            );
            assert!(!outcome.complete);
            assert_eq!(outcome.value.disk_usage, Some(17));
            let boundary = outcome
                .value
                .children
                .iter()
                .find(|child| child.name == "boundary")
                .unwrap();
            assert_eq!(boundary.disk_usage, Some(15));
            assert!(boundary.children.is_empty());
            assert_eq!(
                outcome.diagnostics,
                if policy == ErrorPolicy::Warn {
                    vec![Diagnostic {
                        path: root.join("boundary"),
                        operation: DiagnosticOperation::ReadEntry,
                        kind: DiagnosticKind::Io,
                        message: "injected measure-only iteration failure".to_string(),
                        os_code: None,
                    }]
                } else {
                    Vec::new()
                }
            );
        }

        for mutation in [
            expected_files.replacen("deep-boundary", "missing-boundary", 1),
            expected_files.replacen("3 directory", "4 directory", 1),
            expected_files.replacen("2 files", "3 files", 1),
        ] {
            assert_ne!(expected_files.as_bytes(), mutation.as_bytes());
        }
        for mutation in [
            expected_warnings.replacen("read_directory", "read_entry", 1),
            expected_warnings.replacen("permission_denied", "not_found", 1),
            expected_warnings.replacen("a-fault", "b-visible", 1),
        ] {
            assert_ne!(expected_warnings.as_bytes(), mutation.as_bytes());
        }
    }

    #[test]
    fn scanner_non_unicode_path_is_lossy_only_at_text_boundary() {
        let fixture = tempfile::tempdir().unwrap();
        let real_root = fixture.path().join("root");
        fs::create_dir(&real_root).unwrap();
        let root = dunce::canonicalize(&real_root).unwrap();

        let retained_raw_first = OsString::from_wide(&[
            b'k' as u16,
            b'e' as u16,
            b'p' as u16,
            b't' as u16,
            b'-' as u16,
            0xD800,
            b'-' as u16,
            b'z' as u16,
            b'.' as u16,
            b't' as u16,
            b'x' as u16,
            b't' as u16,
        ]);
        let retained_lossy_first = OsString::from_wide(&[
            b'k' as u16,
            b'e' as u16,
            b'p' as u16,
            b't' as u16,
            b'-' as u16,
            0xD801,
            b'-' as u16,
            b'a' as u16,
            b'.' as u16,
            b't' as u16,
            b'x' as u16,
            b't' as u16,
        ]);
        let fault_name = OsString::from_wide(&[
            b'f' as u16,
            b'a' as u16,
            b'u' as u16,
            b'l' as u16,
            b't' as u16,
            b'-' as u16,
            0xD800,
            b'-' as u16,
            b'\n' as u16,
            b'\r' as u16,
            b'\t' as u16,
            0,
            b'.' as u16,
            b't' as u16,
            b'x' as u16,
            b't' as u16,
        ]);
        let raw_first_path = root.join(&retained_raw_first);
        let lossy_first_path = root.join(&retained_lossy_first);
        let fault_path = root.join(&fault_name);
        let lossy_reconstructed_raw_first =
            root.join(retained_raw_first.to_string_lossy().into_owned());
        let lossy_reconstructed_lossy_first =
            root.join(retained_lossy_first.to_string_lossy().into_owned());

        let header = crate::render::format_root_path_display(&root, true).unwrap();
        let expected_complete = format!("{header}\nkept-�-z.txt\nkept-�-a.txt\n\n");
        let expected_strict_prefix = format!("{header}\n");
        let expected_warning = format!(
            "tree++: warning: scan operation=metadata kind=io os_code=none \
             path={}\\fault-�-\\n\\r\\t\\u{{0}}.txt: \
             metadata\\nfailure\\rwith\\ttab\\u{{0}}nul\n",
            root.display(),
        );
        let expected_strict = format!(
            "tree++: Scan error: Scan failed during Metadata at \
             {}\\fault-�-\\n\\r\\t\\u{{0}}.txt: \
             metadata\\nfailure\\rwith\\ttab\\u{{0}}nul\n",
            root.display(),
        );

        for _ in 0..4 {
            for batch in [false, true] {
                for (policy, policy_name) in [
                    (ErrorPolicy::Strict, "strict"),
                    (ErrorPolicy::Warn, "warn"),
                    (ErrorPolicy::Ignore, "ignore"),
                ] {
                    let reader = AppScriptedReader::non_unicode_fixture(
                        &root,
                        &retained_raw_first,
                        &retained_lossy_first,
                        &fault_name,
                    );
                    let mut args = vec![
                        root.as_os_str().to_os_string(),
                        OsString::from("/F"),
                        OsString::from("/NB"),
                        OsString::from("/NI"),
                        OsString::from("--errors"),
                        OsString::from(policy_name),
                    ];
                    if batch {
                        args.extend([
                            OsString::from("/B"),
                            OsString::from("/T"),
                            OsString::from("4"),
                        ]);
                    }
                    let result = run_scripted_application(&reader, args);
                    let context = format!("batch={batch} policy={policy:?}");
                    match policy {
                        ErrorPolicy::Strict => {
                            assert_eq!(result.exit, AppExit::SCAN, "{context}");
                            assert_eq!(
                                result.stdout,
                                if batch {
                                    b"".as_slice()
                                } else {
                                    expected_strict_prefix.as_bytes()
                                },
                                "{context}"
                            );
                            assert_eq!(result.stderr, expected_strict.as_bytes(), "{context}");
                        }
                        ErrorPolicy::Warn => {
                            assert_eq!(result.exit, AppExit::SUCCESS, "{context}");
                            assert_eq!(result.stdout, expected_complete.as_bytes(), "{context}");
                            assert_eq!(result.stderr, expected_warning.as_bytes(), "{context}");
                        }
                        ErrorPolicy::Ignore => {
                            assert_eq!(result.exit, AppExit::SUCCESS, "{context}");
                            assert_eq!(result.stdout, expected_complete.as_bytes(), "{context}");
                            assert!(result.stderr.is_empty(), "{context}");
                        }
                    }

                    let status_paths = reader
                        .statuses()
                        .into_iter()
                        .map(|(path, _)| path)
                        .collect::<Vec<_>>();
                    assert!(status_paths.contains(&raw_first_path), "{context}");
                    assert!(status_paths.contains(&lossy_first_path), "{context}");
                    assert!(status_paths.contains(&fault_path), "{context}");
                    assert!(
                        !status_paths.contains(&lossy_reconstructed_raw_first),
                        "lossy retained path was fed back to metadata: {context}"
                    );
                    assert!(
                        !status_paths.contains(&lossy_reconstructed_lossy_first),
                        "second lossy retained path was fed back to metadata: {context}"
                    );
                }
            }
        }

        let reader = AppScriptedReader::non_unicode_fixture(
            &root,
            &retained_raw_first,
            &retained_lossy_first,
            &fault_name,
        );
        let mut config = app_streaming_config(&root);
        config.scan.error_policy = ErrorPolicy::Warn;
        let clock = FixedClock(Instant::now());
        let exclusions = crate::output::ScanExclusions::default();
        let services = ScanServices::with_scan_exclusions(&reader, &exclusions, &clock);
        let mut emitted_paths = Vec::new();
        let outcome = scan_streaming_with_services(&config, &services, |event| {
            if let crate::scan::StreamEvent::Entry(entry) = event {
                emitted_paths.push(entry.path);
            }
            Ok(StreamControl::Continue)
        })
        .unwrap();
        assert_eq!(
            emitted_paths,
            vec![raw_first_path.clone(), lossy_first_path.clone()],
            "lossy names would reverse this raw UTF-16 ordering"
        );
        assert_eq!(
            outcome.diagnostics,
            vec![Diagnostic {
                path: fault_path,
                operation: DiagnosticOperation::Metadata,
                kind: DiagnosticKind::Io,
                message: "metadata\nfailure\rwith\ttab\0nul".to_string(),
                os_code: None,
            }]
        );
        assert!(!outcome.complete);

        for mutation in [
            expected_warning.replacen('�', "?", 1),
            expected_warning.replacen("\\n", "\n", 1),
            expected_warning.replacen("\\r", "\r", 1),
            expected_warning.replacen("\\t", "\t", 1),
            expected_warning.replacen("\\u{0}", "\0", 1),
        ] {
            assert_ne!(expected_warning.as_bytes(), mutation.as_bytes());
        }
        assert_ne!(
            expected_strict.as_bytes(),
            expected_strict
                .replacen("Metadata", "ReadEntry", 1)
                .as_bytes()
        );
    }

    #[test]
    fn output_session_help_uses_injected_stdout_with_one_final_newline() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let clock = FixedClock(Instant::now());
        let mut banner_provider = UnexpectedBanner;
        let mut environment = Environment {
            stdout: &mut stdout,
            stderr: &mut stderr,
            stdout_is_terminal: false,
            clock: &clock,
            banner_provider: &mut banner_provider,
        };

        let exit = run([OsString::from("--help")], &mut environment);

        assert_eq!(exit, AppExit::SUCCESS);
        assert_eq!(stdout, format!("{}\n", crate::cli::help_text()).as_bytes());
        assert!(stdout.ends_with(b"\n"));
        assert!(!stdout.ends_with(b"\n\n"));
        assert!(stderr.is_empty());
    }

    #[test]
    fn output_session_version_uses_injected_stdout_with_one_final_newline() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let clock = FixedClock(Instant::now());
        let mut banner_provider = UnexpectedBanner;
        let mut environment = Environment {
            stdout: &mut stdout,
            stderr: &mut stderr,
            stdout_is_terminal: false,
            clock: &clock,
            banner_provider: &mut banner_provider,
        };

        let exit = run([OsString::from("--version")], &mut environment);

        assert_eq!(exit, AppExit::SUCCESS);
        assert_eq!(
            stdout,
            format!("{}\n", crate::cli::version_text()).as_bytes()
        );
        assert!(stdout.ends_with(b"\n"));
        assert!(!stdout.ends_with(b"\n\n"));
        assert!(stderr.is_empty());
    }

    #[test]
    fn output_session_help_and_version_stdout_failures_are_exit_three_without_panicking() {
        for option in ["--help", "--version"] {
            let mut stdout = NonBrokenFailingStdout;
            let mut stderr = Vec::new();
            let clock = FixedClock(Instant::now());
            let mut banner_provider = UnexpectedBanner;
            let mut environment = Environment {
                stdout: &mut stdout,
                stderr: &mut stderr,
                stdout_is_terminal: true,
                clock: &clock,
                banner_provider: &mut banner_provider,
            };

            let exit = run([OsString::from(option)], &mut environment);

            assert_eq!(exit, AppExit::OUTPUT);
            assert!(stderr.is_empty());
        }
    }

    #[test]
    fn output_session_cli_error_uses_injected_stderr_and_exit_one() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let clock = FixedClock(Instant::now());
        let mut banner_provider = UnexpectedBanner;
        let mut environment = Environment {
            stdout: &mut stdout,
            stderr: &mut stderr,
            stdout_is_terminal: false,
            clock: &clock,
            banner_provider: &mut banner_provider,
        };

        let exit = run(
            [OsString::from("--definitely-not-a-treepp-option")],
            &mut environment,
        );

        assert_eq!(exit, AppExit::CONFIG);
        assert!(stdout.is_empty());
        let diagnostic = String::from_utf8(stderr).unwrap();
        assert!(diagnostic.starts_with("tree++: CLI error: Unknown option:"));
        assert!(diagnostic.contains("Hint: run `treepp --help`"));
    }

    #[test]
    fn output_session_success_notice_is_written_after_atomic_commit() {
        let fixture = tempfile::tempdir().unwrap();
        fs::write(fixture.path().join("visible.txt"), b"fixture").unwrap();
        let output_path = fixture.path().join("result.txt");
        let mut stdout = Vec::new();
        let mut stderr = CommitObservingStderr {
            target: output_path.clone(),
            bytes_at_first_write: None,
            bytes: Vec::new(),
        };
        let clock = FixedClock(Instant::now());
        let mut banner_provider = UnexpectedBanner;
        let mut environment = Environment {
            stdout: &mut stdout,
            stderr: &mut stderr,
            stdout_is_terminal: false,
            clock: &clock,
            banner_provider: &mut banner_provider,
        };

        let exit = run(
            [
                fixture.path().as_os_str().to_os_string(),
                OsString::from("/B"),
                OsString::from("/F"),
                OsString::from("/NB"),
                OsString::from("/O"),
                output_path.as_os_str().to_os_string(),
            ],
            &mut environment,
        );

        assert_eq!(exit, AppExit::SUCCESS);
        let committed = fs::read(&output_path).unwrap();
        assert!(!committed.is_empty());
        assert_eq!(stdout, committed);
        assert_eq!(stderr.bytes_at_first_write, Some(committed));
        assert_eq!(
            stderr.bytes,
            format!("output: {}\n", output_path.display()).into_bytes()
        );
    }

    #[test]
    fn output_session_non_broken_stdout_failure_is_exit_three_and_aborts_file() {
        let fixture = tempfile::tempdir().unwrap();
        fs::write(fixture.path().join("visible.txt"), b"fixture").unwrap();
        let output_path = fixture.path().join("result.txt");
        fs::write(&output_path, b"old destination").unwrap();
        let mut before: Vec<_> = fs::read_dir(fixture.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        before.sort();
        let mut stdout = NonBrokenFailingStdout;
        let mut stderr = Vec::new();
        let clock = FixedClock(Instant::now());
        let mut banner_provider = UnexpectedBanner;
        let mut environment = Environment {
            stdout: &mut stdout,
            stderr: &mut stderr,
            stdout_is_terminal: true,
            clock: &clock,
            banner_provider: &mut banner_provider,
        };

        let exit = run(
            [
                fixture.path().as_os_str().to_os_string(),
                OsString::from("/B"),
                OsString::from("/F"),
                OsString::from("/NB"),
                OsString::from("/O"),
                output_path.as_os_str().to_os_string(),
            ],
            &mut environment,
        );

        assert_eq!(exit, AppExit::OUTPUT);
        assert_eq!(fs::read(&output_path).unwrap(), b"old destination");
        let mut after: Vec<_> = fs::read_dir(fixture.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        after.sort();
        assert_eq!(after, before, "temporary output artifact leaked");
        let diagnostic = String::from_utf8(stderr).unwrap();
        assert!(diagnostic.starts_with("tree++: Output error: "));
        assert!(diagnostic.contains("injected non-Broken-Pipe stdout failure"));
        assert!(!diagnostic.contains("output: "));
    }

    #[test]
    fn output_session_silent_match_failure_preserves_target_cleans_temp_and_reports_error() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("root");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("visible.txt"), b"fixture").unwrap();
        let output_path = fixture.path().join("result.txt");
        fs::write(&output_path, b"old destination").unwrap();
        let mut before: Vec<_> = fs::read_dir(fixture.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        before.sort();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let clock = FixedClock(Instant::now());
        let mut banner_provider = UnexpectedBanner;
        let mut environment = Environment {
            stdout: &mut stdout,
            stderr: &mut stderr,
            stdout_is_terminal: false,
            clock: &clock,
            banner_provider: &mut banner_provider,
        };

        let exit = run(
            [
                root.as_os_str().to_os_string(),
                OsString::from("/B"),
                OsString::from("/F"),
                OsString::from("/NB"),
                OsString::from("/SI"),
                OsString::from("--include"),
                OsString::from("["),
                OsString::from("/O"),
                output_path.as_os_str().to_os_string(),
            ],
            &mut environment,
        );

        assert_eq!(exit, AppExit::SCAN);
        assert!(stdout.is_empty());
        assert_eq!(fs::read(&output_path).unwrap(), b"old destination");
        let mut after: Vec<_> = fs::read_dir(fixture.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        after.sort();
        assert_eq!(after, before, "temporary output artifact leaked");
        let diagnostic = String::from_utf8(stderr).unwrap();
        assert!(diagnostic.starts_with("tree++: Match error: "));
        assert!(!diagnostic.contains("output: "));
    }

    #[test]
    fn banner_text_modes_fetch_once_and_reuse_one_value() {
        #[derive(Clone, Copy)]
        enum FixtureContent {
            Empty,
            Directory,
            File,
        }

        struct Case {
            name: &'static str,
            batch: bool,
            content: FixtureContent,
            output_file: bool,
            silent: bool,
            stdout_is_terminal: bool,
        }

        let cases = [
            Case {
                name: "streaming directory",
                batch: false,
                content: FixtureContent::Directory,
                output_file: false,
                silent: false,
                stdout_is_terminal: false,
            },
            Case {
                name: "streaming empty",
                batch: false,
                content: FixtureContent::Empty,
                output_file: false,
                silent: false,
                stdout_is_terminal: false,
            },
            Case {
                name: "streaming files only",
                batch: false,
                content: FixtureContent::File,
                output_file: false,
                silent: false,
                stdout_is_terminal: false,
            },
            Case {
                name: "batch directory",
                batch: true,
                content: FixtureContent::Directory,
                output_file: false,
                silent: false,
                stdout_is_terminal: false,
            },
            Case {
                name: "batch empty",
                batch: true,
                content: FixtureContent::Empty,
                output_file: false,
                silent: false,
                stdout_is_terminal: false,
            },
            Case {
                name: "stdout and file",
                batch: false,
                content: FixtureContent::Empty,
                output_file: true,
                silent: false,
                stdout_is_terminal: false,
            },
            Case {
                name: "file only",
                batch: true,
                content: FixtureContent::Empty,
                output_file: true,
                silent: true,
                stdout_is_terminal: false,
            },
            Case {
                name: "interactive stdout",
                batch: false,
                content: FixtureContent::Empty,
                output_file: false,
                silent: false,
                stdout_is_terminal: true,
            },
        ];

        for case in cases {
            let fixture = tempfile::tempdir().unwrap();
            let root = fixture.path().join("root");
            fs::create_dir(&root).unwrap();
            match case.content {
                FixtureContent::Empty => {}
                FixtureContent::Directory => fs::create_dir(root.join("visible-dir")).unwrap(),
                FixtureContent::File => fs::write(root.join("visible.txt"), b"visible").unwrap(),
            }
            let canonical_root = dunce::canonicalize(&root).unwrap();
            let output_path = fixture.path().join("tree.txt");
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let clock = FixedClock(Instant::now());
            let mut banner_provider = RecordingBanner::single_use();
            let mut environment = Environment {
                stdout: &mut stdout,
                stderr: &mut stderr,
                stdout_is_terminal: case.stdout_is_terminal,
                clock: &clock,
                banner_provider: &mut banner_provider,
            };
            let mut args = vec![root.as_os_str().to_os_string(), OsString::from("/F")];
            if case.batch {
                args.push(OsString::from("/B"));
            }
            if case.output_file {
                args.extend([OsString::from("/O"), output_path.as_os_str().to_os_string()]);
            }
            if case.silent {
                args.push(OsString::from("/SI"));
            }

            let exit = run(args, &mut environment);

            assert_eq!(exit, AppExit::SUCCESS, "{}", case.name);
            assert_eq!(banner_provider.roots, vec![canonical_root], "{}", case.name);
            let file_bytes = if case.output_file {
                fs::read(&output_path).unwrap()
            } else {
                Vec::new()
            };
            let content = if case.silent { &file_bytes } else { &stdout };
            let text = String::from_utf8(content.clone()).unwrap();
            assert_eq!(
                text.matches("TASK4 DISTINCT VOLUME").count(),
                1,
                "{}",
                case.name
            );
            assert_eq!(
                text.matches("TASK4 DISTINCT SERIAL").count(),
                1,
                "{}",
                case.name
            );
            assert_eq!(text.matches("DISTINCT VOLUME").count(), 1);
            assert_eq!(text.matches("DISTINCT SERIAL").count(), 1);
            let expected_empty_notice =
                usize::from(!matches!(case.content, FixtureContent::Directory));
            assert_eq!(
                text.matches("TASK4 DISTINCT NO SUBFOLDERS").count(),
                expected_empty_notice,
                "{}",
                case.name
            );
            assert!(!text.contains("Warning:"), "{}", case.name);
            assert!(!text.contains("Hint:"), "{}", case.name);

            if case.output_file && !case.silent {
                assert_eq!(stdout, file_bytes, "{}", case.name);
                assert_eq!(
                    stderr,
                    format!("output: {}\n", output_path.display()).into_bytes(),
                    "{}",
                    case.name
                );
            } else {
                assert!(stderr.is_empty(), "{}: {}", case.name, utf8(&stderr));
            }
            if case.silent {
                assert!(stdout.is_empty(), "{}", case.name);
            } else {
                assert!(!stdout.is_empty(), "{}", case.name);
            }
        }
    }

    #[test]
    fn banner_empty_text_reuses_header_banner_for_no_subfolder() {
        for batch in [false, true] {
            let fixture = tempfile::tempdir().unwrap();
            let root = dunce::canonicalize(fixture.path()).unwrap();
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let clock = FixedClock(Instant::now());
            let mut banner_provider = RecordingBanner::single_use();
            let mut environment = Environment {
                stdout: &mut stdout,
                stderr: &mut stderr,
                stdout_is_terminal: false,
                clock: &clock,
                banner_provider: &mut banner_provider,
            };
            let mut args = vec![root.as_os_str().to_os_string()];
            if batch {
                args.push(OsString::from("/B"));
            }

            let exit = run(args, &mut environment);

            assert_eq!(exit, AppExit::SUCCESS);
            assert_eq!(banner_provider.roots, vec![root.clone()]);
            assert_eq!(
                stdout,
                format!(
                    "TASK4 DISTINCT VOLUME\nTASK4 DISTINCT SERIAL\n{}\n\
                     TASK4 DISTINCT NO SUBFOLDERS   \n\n",
                    crate::render::format_root_path_display(&root, true).unwrap()
                )
                .as_bytes(),
                "batch={batch}"
            );
            assert!(stderr.is_empty());
        }
    }

    #[test]
    fn banner_no_banner_flag_skips_provider_for_streaming_and_batch() {
        for option in ["/NB", "--no-win-banner"] {
            for batch in [false, true] {
                for nonempty in [false, true] {
                    let fixture = tempfile::tempdir().unwrap();
                    if nonempty {
                        fs::create_dir(fixture.path().join("visible")).unwrap();
                    }
                    let mut stdout = Vec::new();
                    let mut stderr = Vec::new();
                    let clock = FixedClock(Instant::now());
                    let mut banner_provider = UnexpectedBanner;
                    let mut environment = Environment {
                        stdout: &mut stdout,
                        stderr: &mut stderr,
                        stdout_is_terminal: false,
                        clock: &clock,
                        banner_provider: &mut banner_provider,
                    };
                    let mut args = vec![
                        fixture.path().as_os_str().to_os_string(),
                        OsString::from(option),
                    ];
                    if batch {
                        args.push(OsString::from("/B"));
                    }

                    let exit = run(args, &mut environment);

                    assert_eq!(
                        exit,
                        AppExit::SUCCESS,
                        "option={option} batch={batch} nonempty={nonempty}"
                    );
                    assert!(!stdout.is_empty());
                    let text = String::from_utf8(stdout).unwrap();
                    assert!(!text.contains("TASK4 DISTINCT"));
                    assert!(!text.contains("NO SUBFOLDERS"));
                    assert!(!text.contains("Warning:"));
                    assert!(!text.contains("Hint:"));
                    assert!(stderr.is_empty());
                }
            }
        }
    }

    #[test]
    fn banner_empty_fields_are_not_treated_as_unavailable() {
        let fixture = tempfile::tempdir().unwrap();
        let clock = FixedClock(Instant::now());
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut empty_banner = EmptyBanner { calls: 0 };
        let mut environment = Environment {
            stdout: &mut stdout,
            stderr: &mut stderr,
            stdout_is_terminal: false,
            clock: &clock,
            banner_provider: &mut empty_banner,
        };

        let exit = run(
            [fixture.path().as_os_str().to_os_string()],
            &mut environment,
        );

        assert_eq!(exit, AppExit::SUCCESS);
        assert_eq!(empty_banner.calls, 1);
        assert!(stdout.starts_with(b"\n\n"));
        assert_eq!(stdout.iter().filter(|&&byte| byte == b'\n').count(), 4);
        assert!(stderr.is_empty());
    }

    #[test]
    fn banner_failure_matrix_is_fail_closed_before_scan_or_stdout() {
        let fixture = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(fixture.path()).unwrap();
        let policies = [
            ("warn", ErrorPolicy::Warn),
            ("strict", ErrorPolicy::Strict),
            ("ignore", ErrorPolicy::Ignore),
        ];
        let hint =
            "Hint: retry with `/NB` or `--no-win-banner` to disable the native Windows banner.\n";

        for (error_index, error) in banner_error_variants().into_iter().enumerate() {
            for (mode_index, batch) in [false, true].into_iter().enumerate() {
                let (policy_name, expected_policy) =
                    policies[(error_index + mode_index) % policies.len()];
                let reader = AppScriptedReader::single_file_fixture(&root, 7);
                let mut stdout = Vec::new();
                let mut stderr = Vec::new();
                let clock = FixedClock(Instant::now());
                let mut banner_provider = ErrorBanner {
                    calls: 0,
                    error: error.clone(),
                };
                let mut environment = Environment {
                    stdout: &mut stdout,
                    stderr: &mut stderr,
                    stdout_is_terminal: false,
                    clock: &clock,
                    banner_provider: &mut banner_provider,
                };
                let mut args = vec![
                    root.as_os_str().to_os_string(),
                    OsString::from("/F"),
                    OsString::from("--errors"),
                    OsString::from(policy_name),
                ];
                if batch {
                    args.push(OsString::from("/B"));
                }

                let exit = run_with_scanner(args, &mut environment, &reader, build_gitignore);

                assert_eq!(exit, AppExit::OUTPUT, "error={error:?} batch={batch}");
                assert_eq!(banner_provider.calls, 1, "error={error:?} batch={batch}");
                assert!(reader.reads().is_empty(), "error={error:?} batch={batch}");
                assert!(
                    reader.statuses.lock().expect("status log lock").is_empty(),
                    "error={error:?} batch={batch}"
                );
                assert!(stdout.is_empty(), "error={error:?} batch={batch}");
                assert_eq!(
                    stderr,
                    format!("tree++: Render error: {error}\n{hint}").into_bytes(),
                    "error={error:?} batch={batch}"
                );
                let diagnostic = utf8(&stderr);
                assert_eq!(diagnostic.matches(hint).count(), 1);
                assert!(!diagnostic.contains("Warning:"));
                assert!(!diagnostic.contains("tree++: warning:"));
                assert!(!diagnostic.contains("output: "));
                assert!(!diagnostic.contains("TASK4 DISTINCT"));
                assert_eq!(
                    error_exit(&TreeppError::Render(error.clone())),
                    AppExit::OUTPUT
                );
                assert_eq!(
                    Config::default().scan.error_policy,
                    ErrorPolicy::Warn,
                    "default contract remains independent of {expected_policy:?}"
                );
            }
        }
    }

    #[test]
    fn banner_error_hint_is_typed_and_exact() {
        const HINT: &str =
            "Hint: retry with `/NB` or `--no-win-banner` to disable the native Windows banner.\n";

        let timeout_error = RenderError::BannerProcessTimedOut {
            executable: PathBuf::from(r"C:\Windows\System32\tree.com"),
            candidate: PathBuf::from(
                r"C:\root\__TREEPP_PROBE_00001234_0000000000000007_ABABABABABABABABABABABABABABABAB__",
            ),
            timeout_ms: 5_000,
        };
        assert_eq!(
            timeout_error.to_string(),
            "Windows banner process 'C:\\Windows\\System32\\tree.com' timed out after 5000 ms for candidate 'C:\\root\\__TREEPP_PROBE_00001234_0000000000000007_ABABABABABABABABABABABABABABABAB__'"
        );
        let mut timeout_stderr = Vec::new();
        assert_eq!(
            report_error(
                &TreeppError::Render(timeout_error.clone()),
                &mut timeout_stderr
            ),
            AppExit::OUTPUT
        );
        let expected = format!(
            "tree++: Render error: {timeout_error}\n\
             Hint: retry with `/NB` or `--no-win-banner` to disable the native Windows banner.\n"
        );
        assert_eq!(timeout_stderr, expected.as_bytes());

        for error in banner_error_variants() {
            assert!(error.is_banner_error(), "{error:?}");
            let mut stderr = Vec::new();
            assert_eq!(
                report_error(&TreeppError::Render(error), &mut stderr),
                AppExit::OUTPUT
            );
            assert_eq!(utf8(&stderr).matches(HINT).count(), 1);
        }

        let non_banner_render_errors = [
            RenderError::FormatError {
                context: "task4".to_string(),
                detail: "injected format failure".to_string(),
            },
            RenderError::InvalidUtf8Path {
                path_lossy: "task4\u{fffd}".to_string(),
            },
            RenderError::InvalidPath {
                path: PathBuf::from("task4"),
                reason: "injected invalid render path".to_string(),
            },
        ];
        for error in non_banner_render_errors {
            assert!(!error.is_banner_error(), "{error:?}");
            let mut stderr = Vec::new();
            let _ = report_error(&TreeppError::Render(error), &mut stderr);
            assert!(!utf8(&stderr).contains(HINT));
        }

        for error in [
            TreeppError::Output(OutputError::SerializationFailed {
                format: "TASK4".to_string(),
                reason: "injected output failure".to_string(),
            }),
            TreeppError::Scan(ScanError::PathNotFound {
                path: PathBuf::from(r"C:\task4-missing"),
            }),
        ] {
            let mut stderr = Vec::new();
            let _ = report_error(&error, &mut stderr);
            assert!(!utf8(&stderr).contains(HINT));
        }
    }

    #[test]
    fn banner_cache_is_scoped_to_one_run() {
        let fixture = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(fixture.path()).unwrap();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let clock = FixedClock(Instant::now());
        let mut banner_provider = RecordingBanner {
            roots: Vec::new(),
            panic_on_second_call: false,
        };
        let mut environment = Environment {
            stdout: &mut stdout,
            stderr: &mut stderr,
            stdout_is_terminal: false,
            clock: &clock,
            banner_provider: &mut banner_provider,
        };

        for _ in 0..2 {
            assert_eq!(
                run([root.as_os_str().to_os_string()], &mut environment,),
                AppExit::SUCCESS
            );
        }

        assert_eq!(banner_provider.roots, vec![root.clone(), root]);
        let text = String::from_utf8(stdout).unwrap();
        assert_eq!(text.matches("TASK4 DISTINCT VOLUME").count(), 2);
        assert_eq!(text.matches("TASK4 DISTINCT SERIAL").count(), 2);
        assert_eq!(text.matches("TASK4 DISTINCT NO SUBFOLDERS").count(), 2);
        assert!(stderr.is_empty());
    }

    #[test]
    fn banner_fetch_happens_after_session_prepare_and_before_scan() {
        let fixture = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(fixture.path()).unwrap();
        let reader = AppScriptedReader::single_file_fixture(&root, 7);
        let blocked_parent = fixture.path().join("not-a-directory");
        fs::write(&blocked_parent, b"file").unwrap();
        let blocked_output = blocked_parent.join("tree.txt");
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let clock = FixedClock(Instant::now());
        let mut banner_provider = RecordingBanner::single_use();
        let mut environment = Environment {
            stdout: &mut stdout,
            stderr: &mut stderr,
            stdout_is_terminal: false,
            clock: &clock,
            banner_provider: &mut banner_provider,
        };

        let prepare_exit = run_with_scanner(
            [
                root.as_os_str().to_os_string(),
                OsString::from("/O"),
                blocked_output.as_os_str().to_os_string(),
            ],
            &mut environment,
            &reader,
            build_gitignore,
        );

        assert_eq!(prepare_exit, AppExit::OUTPUT);
        assert!(banner_provider.roots.is_empty());
        assert!(reader.reads().is_empty());
        assert!(stdout.is_empty());
        assert!(!utf8(&stderr).contains("/NB"));

        let prepared_parent = fixture.path().join("created-before-banner");
        let output_path = prepared_parent.join("tree.txt");
        let reader = AppScriptedReader::single_file_fixture(&root, 7);
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut banner_provider = ErrorBanner {
            calls: 0,
            error: RenderError::BannerProbeNonceFailed {
                reason: "ordering failure".to_string(),
            },
        };
        let mut environment = Environment {
            stdout: &mut stdout,
            stderr: &mut stderr,
            stdout_is_terminal: false,
            clock: &clock,
            banner_provider: &mut banner_provider,
        };

        let banner_exit = run_with_scanner(
            [
                root.as_os_str().to_os_string(),
                OsString::from("/O"),
                output_path.as_os_str().to_os_string(),
            ],
            &mut environment,
            &reader,
            build_gitignore,
        );

        assert_eq!(banner_exit, AppExit::OUTPUT);
        assert_eq!(banner_provider.calls, 1);
        assert!(prepared_parent.is_dir(), "session preparation did not run");
        assert!(!output_path.exists());
        assert!(artifact_names(&prepared_parent).is_empty());
        assert!(reader.reads().is_empty());
        assert!(stdout.is_empty());
        assert!(utf8(&stderr).contains("/NB"));
    }

    #[test]
    fn banner_default_and_explicit_nb_contract_is_exact() {
        assert!(!RenderOptions::default().no_win_banner);
        let fixture = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(fixture.path()).unwrap();

        for option in ["/NB", "--no-win-banner"] {
            let ParseResult::Config(config) =
                CliParser::from_args_os([root.as_os_str().to_os_string(), OsString::from(option)])
                    .parse()
                    .unwrap()
            else {
                panic!("expected parsed configuration");
            };
            assert!(config.render.no_win_banner, "{option}");
        }

        let mut total_provider_calls = 0;
        for option in [None, Some("/NB"), Some("--no-win-banner")] {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let clock = FixedClock(Instant::now());
            let mut banner_provider = ErrorBanner {
                calls: 0,
                error: RenderError::BannerProbeNonceFailed {
                    reason: "default contract failure".to_string(),
                },
            };
            let mut environment = Environment {
                stdout: &mut stdout,
                stderr: &mut stderr,
                stdout_is_terminal: false,
                clock: &clock,
                banner_provider: &mut banner_provider,
            };
            let mut args = vec![root.as_os_str().to_os_string()];
            if let Some(option) = option {
                args.push(OsString::from(option));
            }

            let exit = run(args, &mut environment);
            total_provider_calls += banner_provider.calls;

            if option.is_none() {
                assert_eq!(exit, AppExit::OUTPUT);
                assert_eq!(banner_provider.calls, 1);
                assert!(stdout.is_empty());
                assert!(utf8(&stderr).contains("/NB"));
            } else {
                assert_eq!(exit, AppExit::SUCCESS);
                assert_eq!(banner_provider.calls, 0);
                assert!(!stdout.is_empty());
                assert!(stderr.is_empty());
            }
        }
        assert_eq!(total_provider_calls, 1);
    }

    #[test]
    fn structured_builder_error_precedes_serializer_and_maps_to_exit_three() {
        let invalid_name = OsString::from_wide(&[
            b'i' as u16,
            b'n' as u16,
            b'v' as u16,
            b'a' as u16,
            b'l' as u16,
            b'i' as u16,
            b'd' as u16,
            b'-' as u16,
            0xD800,
            b'.' as u16,
            b't' as u16,
            b'x' as u16,
            b't' as u16,
        ]);
        let root_path = PathBuf::from(r"C:\fixture\root");
        let invalid_path = root_path.join(&invalid_name);
        let root = TreeNode::with_children(
            root_path.clone(),
            EntryKind::Directory,
            EntryMetadata::default(),
            vec![TreeNode::new(
                invalid_path.clone(),
                EntryKind::File,
                EntryMetadata::default(),
            )],
        );
        let outcome = ScanOutcome {
            value: root,
            visible_stats: VisibleStats {
                directories: 0,
                files: 1,
            },
            diagnostics: Vec::new(),
            complete: true,
            duration: Duration::ZERO,
        };
        let mut config = Config::with_root(root_path);
        config.batch_mode = true;
        config.scan.show_files = true;

        STRUCTURED_SERIALIZER_CALLS.store(0, Ordering::SeqCst);
        let mut session =
            OutputSession::prepare(&config, Vec::new(), false).expect("stdout session prepares");
        let treepp_error = write_structured_outcome(
            &config,
            &outcome,
            &mut session,
            counting_document_serializer,
        )
        .expect_err("non-Unicode builder path must fail");
        assert_eq!(STRUCTURED_SERIALIZER_CALLS.load(Ordering::SeqCst), 0);
        let TreeppError::Output(error) = &treepp_error else {
            panic!("builder failure was retyped: {treepp_error:?}");
        };
        match &error {
            OutputError::StructuredNonUnicodePath { path } => {
                assert_eq!(path, &invalid_path);
            }
            other => panic!("expected StructuredNonUnicodePath, got {other:?}"),
        }

        assert_eq!(error_exit(&treepp_error), AppExit::OUTPUT);
        let mut direct_stderr = Vec::new();
        assert_eq!(
            report_error(&treepp_error, &mut direct_stderr),
            AppExit::OUTPUT
        );
        let expected_diagnostic = format!("tree++: Output error: {treepp_error}\n").into_bytes();
        assert_eq!(direct_stderr, expected_diagnostic);

        let fixture = tempfile::tempdir().unwrap();
        let real_root = fixture.path().join("root");
        fs::create_dir(&real_root).unwrap();
        let application_root = dunce::canonicalize(&real_root).unwrap();
        let retained_raw_first = invalid_name;
        let retained_lossy_first = OsString::from_wide(&[
            b'z' as u16,
            b'-' as u16,
            0xD801,
            b'.' as u16,
            b't' as u16,
            b'x' as u16,
            b't' as u16,
        ]);
        let fault_name = OsString::from("fault.txt");
        let reader = AppScriptedReader::non_unicode_fixture(
            &application_root,
            &retained_raw_first,
            &retained_lossy_first,
            &fault_name,
        );
        let result = run_scripted_application(
            &reader,
            [
                application_root.as_os_str().to_os_string(),
                OsString::from("/B"),
                OsString::from("/F"),
                OsString::from("/NB"),
                OsString::from("--format"),
                OsString::from("json"),
            ],
        );
        let application_invalid_path = application_root.join(&retained_raw_first);
        let expected_application_error =
            TreeppError::Output(OutputError::non_unicode_path(&application_invalid_path));
        assert_eq!(result.exit, AppExit::OUTPUT);
        assert!(
            result.stdout.is_empty(),
            "structured stdout must remain byte-empty"
        );
        assert_eq!(
            result.stderr,
            format!("tree++: Output error: {expected_application_error}\n").into_bytes()
        );
        assert!(!utf8(&result.stderr).contains("serializer must not run after builder failure"));
    }

    #[test]
    fn output_session_structured_stdout_parses_and_never_fetches_a_banner() {
        for format in ["json", "yaml", "toml"] {
            let fixture = tempfile::tempdir().unwrap();
            fs::write(fixture.path().join("visible.txt"), b"fixture").unwrap();
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let clock = FixedClock(Instant::now());
            let mut banner_provider = SingleUseBanner { calls: 0 };
            let mut environment = Environment {
                stdout: &mut stdout,
                stderr: &mut stderr,
                stdout_is_terminal: false,
                clock: &clock,
                banner_provider: &mut banner_provider,
            };

            let exit = run(
                [
                    fixture.path().as_os_str().to_os_string(),
                    OsString::from("/B"),
                    OsString::from("/F"),
                    OsString::from("--format"),
                    OsString::from(format),
                ],
                &mut environment,
            );

            assert_eq!(exit, AppExit::SUCCESS, "format {format}");
            assert_structured_parses(format, &stdout);
            assert!(stderr.is_empty());
            assert_eq!(banner_provider.calls, 0, "format {format}");
        }
    }

    #[test]
    fn output_session_structured_stdout_matches_file_and_notice_is_stderr_only() {
        for format in ["json", "yaml", "toml"] {
            let fixture = tempfile::tempdir().unwrap();
            let root = fixture.path().join("root");
            fs::create_dir(&root).unwrap();
            fs::write(root.join("visible.txt"), b"fixture").unwrap();
            let output_path = fixture.path().join(format!("tree.{format}"));
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let clock = FixedClock(Instant::now());
            let mut banner_provider = SingleUseBanner { calls: 0 };
            let mut environment = Environment {
                stdout: &mut stdout,
                stderr: &mut stderr,
                stdout_is_terminal: false,
                clock: &clock,
                banner_provider: &mut banner_provider,
            };

            let exit = run(
                [
                    root.as_os_str().to_os_string(),
                    OsString::from("/B"),
                    OsString::from("/F"),
                    OsString::from("--format"),
                    OsString::from(format),
                    OsString::from("/O"),
                    output_path.as_os_str().to_os_string(),
                ],
                &mut environment,
            );

            assert_eq!(exit, AppExit::SUCCESS, "format {format}");
            let file_bytes = fs::read(&output_path).unwrap();
            assert_eq!(stdout, file_bytes, "format {format}");
            assert_structured_parses(format, &stdout);
            assert_eq!(
                stderr,
                format!("output: {}\n", output_path.display()).into_bytes(),
                "format {format}"
            );
            assert_eq!(banner_provider.calls, 0, "format {format}");
        }
    }

    fn structured_test_config(root: &Path, format: OutputFormat) -> Config {
        let mut config = Config::with_root(root.to_path_buf());
        config.batch_mode = true;
        config.scan.show_files = true;
        config.output.format = format;
        config
    }

    fn simple_structured_outcome(root: &Path) -> ScanOutcome<TreeNode> {
        ScanOutcome {
            value: TreeNode::with_children(
                root.to_path_buf(),
                EntryKind::Directory,
                EntryMetadata::default(),
                vec![TreeNode::new(
                    root.join("visible.txt"),
                    EntryKind::File,
                    EntryMetadata::default(),
                )],
            ),
            visible_stats: VisibleStats {
                directories: 0,
                files: 1,
            },
            diagnostics: Vec::new(),
            complete: true,
            duration: Duration::ZERO,
        }
    }

    fn artifact_names(path: &Path) -> Vec<OsString> {
        let mut names = fs::read_dir(path)
            .expect("artifact directory is readable")
            .map(|entry| entry.expect("artifact entry is readable").file_name())
            .collect::<Vec<_>>();
        names.sort();
        names
    }

    #[test]
    fn structured_pipeline_builds_serializes_and_writes_one_chunk() {
        STRUCTURED_SERIALIZER_CALLS.store(0, Ordering::SeqCst);
        let fixture = tempfile::tempdir().expect("structured pipeline fixture");
        let root = fixture.path().join("root");
        fs::create_dir(&root).expect("structured root");
        let output_path = fixture.path().join("document.json");
        let mut config = structured_test_config(&root, OutputFormat::Json);
        config.output.output_path = Some(output_path.clone());
        config.output.output_path_explicit = true;
        let outcome = simple_structured_outcome(&root);
        let expected_document =
            crate::output::build_document(&outcome, &config).expect("expected document");
        let expected =
            crate::output::serialize_json(&expected_document).expect("expected serialization");
        let stdout = RecordingWriter::default();
        let observer = stdout.clone();
        let mut session =
            OutputSession::prepare(&config, stdout, false).expect("output session prepares");

        assert_eq!(
            write_structured_outcome(
                &config,
                &outcome,
                &mut session,
                counting_document_serializer,
            )
            .expect("structured helper succeeds"),
            StreamControl::Continue
        );
        assert_eq!(STRUCTURED_SERIALIZER_CALLS.load(Ordering::SeqCst), 1);
        let finish = session.finish().expect("one session finish succeeds");
        assert_eq!(finish.control, StreamControl::Continue);
        assert_eq!(finish.committed_path, Some(output_path.clone()));
        assert_eq!(observer.snapshot(), expected.as_bytes());
        assert_eq!(fs::read(output_path).unwrap(), expected.as_bytes());
    }

    #[test]
    fn banner_structured_formats_never_fetch_or_render_text() {
        let fixture = tempfile::tempdir().expect("banner-isolation fixture");
        let root = dunce::canonicalize(fixture.path()).expect("fixture canonicalizes");
        let clock = FixedClock(Instant::now());

        for format in [OutputFormat::Json, OutputFormat::Yaml, OutputFormat::Toml] {
            STRUCTURED_BANNER_ACQUIRE_CALLS.store(0, Ordering::SeqCst);
            STRUCTURED_TEXT_RENDER_CALLS.store(0, Ordering::SeqCst);
            let reader = AppScriptedReader::single_file_fixture(&root, 7);
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let mut banner = UnexpectedBanner;
            let mut environment = Environment {
                stdout: &mut stdout,
                stderr: &mut stderr,
                stdout_is_terminal: false,
                clock: &clock,
                banner_provider: &mut banner,
            };

            execute_config_with_reader(
                structured_test_config(&root, format),
                &mut environment,
                &reader,
                build_gitignore,
                counting_banner_acquire,
                counting_text_render,
            )
            .expect("structured coordinator succeeds");

            assert_eq!(
                STRUCTURED_BANNER_ACQUIRE_CALLS.load(Ordering::SeqCst),
                0,
                "{format:?} must not call the banner acquisition boundary"
            );
            assert_eq!(
                STRUCTURED_TEXT_RENDER_CALLS.load(Ordering::SeqCst),
                0,
                "{format:?} must not call the text renderer"
            );
            let format_name = match format {
                OutputFormat::Json => "json",
                OutputFormat::Yaml => "yaml",
                OutputFormat::Toml => "toml",
                OutputFormat::Txt => unreachable!("structured matrix excludes text"),
            };
            assert_structured_parses(format_name, &stdout);
            assert!(!utf8(&stdout).contains("DISTINCT VOLUME"), "{format:?}");
            assert!(stderr.is_empty(), "{format:?}");
        }

        STRUCTURED_BANNER_ACQUIRE_CALLS.store(0, Ordering::SeqCst);
        STRUCTURED_TEXT_RENDER_CALLS.store(0, Ordering::SeqCst);
        let reader = AppScriptedReader::single_file_fixture(&root, 7);
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut banner = UnexpectedBanner;
        let mut environment = Environment {
            stdout: &mut stdout,
            stderr: &mut stderr,
            stdout_is_terminal: false,
            clock: &clock,
            banner_provider: &mut banner,
        };
        execute_config_with_reader(
            structured_test_config(&root, OutputFormat::Txt),
            &mut environment,
            &reader,
            build_gitignore,
            counting_banner_acquire,
            counting_text_render,
        )
        .expect("text control succeeds");
        assert_eq!(
            STRUCTURED_BANNER_ACQUIRE_CALLS.load(Ordering::SeqCst),
            1,
            "text control proves the acquisition seam is wired"
        );
        assert_eq!(
            STRUCTURED_TEXT_RENDER_CALLS.load(Ordering::SeqCst),
            1,
            "text control proves the renderer seam is wired"
        );
    }

    fn non_unicode_reader(root: &Path, invalid_name: &OsString) -> AppScriptedReader {
        AppScriptedReader {
            root: root.to_path_buf(),
            directories: HashMap::from([(
                root.to_path_buf(),
                vec![AppReadItem::entry(1, invalid_name.clone())],
            )]),
            directory_failures: HashMap::new(),
            status_failures: HashMap::new(),
            file_contents: HashMap::new(),
            file_failures: HashMap::new(),
            file_lengths: HashMap::new(),
            reads: Mutex::new(Vec::new()),
            statuses: Mutex::new(Vec::new()),
            file_reads: Mutex::new(Vec::new()),
            completions: Mutex::new(Vec::new()),
            block_second_read: false,
            gate: Arc::new(ReadGate::default()),
        }
    }

    #[test]
    fn structured_conversion_failure_is_exit_three_and_preserves_destination() {
        let fixture = tempfile::tempdir().expect("conversion fixture");
        let real_root = fixture.path().join("root");
        fs::create_dir(&real_root).expect("conversion root");
        let root = dunce::canonicalize(&real_root).expect("conversion root canonicalizes");
        let output_path = fixture.path().join("document.json");
        fs::write(&output_path, b"old destination").expect("seed destination");
        let before = artifact_names(fixture.path());
        let invalid_name = OsString::from_wide(&[
            b'i' as u16,
            b'n' as u16,
            b'v' as u16,
            b'a' as u16,
            b'l' as u16,
            b'i' as u16,
            b'd' as u16,
            b'-' as u16,
            0xD800,
            b'.' as u16,
            b't' as u16,
            b'x' as u16,
            b't' as u16,
        ]);
        let invalid_path = root.join(&invalid_name);
        let reader = non_unicode_reader(&root, &invalid_name);
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let clock = FixedClock(Instant::now());
        let mut banner = UnexpectedBanner;
        let mut environment = Environment {
            stdout: &mut stdout,
            stderr: &mut stderr,
            stdout_is_terminal: false,
            clock: &clock,
            banner_provider: &mut banner,
        };
        let mut config = structured_test_config(&root, OutputFormat::Json);
        config.output.output_path = Some(output_path.clone());
        config.output.output_path_explicit = true;
        let error = execute_config_with_reader(
            config,
            &mut environment,
            &reader,
            build_gitignore,
            acquire_text_banner,
            crate::render::render,
        )
        .expect_err("strict structured name conversion fails");
        match &error {
            TreeppError::Output(OutputError::StructuredNonUnicodePath { path }) => {
                assert_eq!(path, &invalid_path)
            }
            other => panic!("unexpected conversion error: {other:?}"),
        }
        assert_eq!(error_exit(&error), AppExit::OUTPUT);
        assert!(stdout.is_empty());
        assert!(stderr.is_empty());
        assert_eq!(fs::read(&output_path).unwrap(), b"old destination");
        assert_eq!(artifact_names(fixture.path()), before);

        let reader = non_unicode_reader(&root, &invalid_name);
        let result = run_scripted_application(
            &reader,
            [
                root.as_os_str().to_os_string(),
                OsString::from("/B"),
                OsString::from("/F"),
                OsString::from("/NB"),
                OsString::from("--format"),
                OsString::from("json"),
                OsString::from("/O"),
                output_path.as_os_str().to_os_string(),
            ],
        );
        assert_eq!(result.exit, AppExit::OUTPUT);
        assert!(result.stdout.is_empty());
        assert_eq!(
            result.stderr,
            format!("tree++: Output error: {error}\n").as_bytes()
        );
        assert_eq!(fs::read(&output_path).unwrap(), b"old destination");
        assert_eq!(artifact_names(fixture.path()), before);
    }

    #[test]
    fn structured_toml_boundary_failure_is_exit_three_and_preserves_destination() {
        let fixture = tempfile::tempdir().expect("TOML boundary fixture");
        let real_root = fixture.path().join("root");
        fs::create_dir(&real_root).expect("TOML boundary root");
        let root = dunce::canonicalize(&real_root).expect("TOML root canonicalizes");
        let overflow = i64::MAX as u64 + 1;

        for (format_name, format) in [("json", OutputFormat::Json), ("yaml", OutputFormat::Yaml)] {
            let reader = AppScriptedReader::single_file_fixture(&root, overflow);
            let result = run_scripted_application(
                &reader,
                [
                    root.as_os_str().to_os_string(),
                    OsString::from("/B"),
                    OsString::from("/F"),
                    OsString::from("/S"),
                    OsString::from("/NB"),
                    OsString::from("--format"),
                    OsString::from(format_name),
                ],
            );
            assert_eq!(result.exit, AppExit::SUCCESS, "{format:?}");
            assert!(result.stderr.is_empty(), "{format:?}");
            let document: StructuredDocument = if format == OutputFormat::Json {
                serde_json::from_slice(&result.stdout).unwrap()
            } else {
                serde_yaml::from_slice(&result.stdout).unwrap()
            };
            let crate::output::StructuredNode::Directory { children, .. } = document.root else {
                panic!("root must be a directory")
            };
            let crate::output::StructuredNode::File { size, .. } = &children[0] else {
                panic!("visible child must be a file")
            };
            assert_eq!(*size, Some(overflow));
        }

        let output_path = fixture.path().join("document.toml");
        fs::write(&output_path, b"old destination").expect("seed TOML destination");
        let before = artifact_names(fixture.path());
        let reader = AppScriptedReader::single_file_fixture(&root, overflow);
        let result = run_scripted_application(
            &reader,
            [
                root.as_os_str().to_os_string(),
                OsString::from("/B"),
                OsString::from("/F"),
                OsString::from("/S"),
                OsString::from("/NB"),
                OsString::from("--format"),
                OsString::from("toml"),
                OsString::from("/O"),
                output_path.as_os_str().to_os_string(),
            ],
        );
        let expected_reason = format!(
            "integer out of TOML range at root.children[0].size: {overflow} exceeds i64::MAX"
        );
        let expected_error = TreeppError::Output(OutputError::SerializationFailed {
            format: "TOML".to_owned(),
            reason: expected_reason,
        });
        assert_eq!(result.exit, AppExit::OUTPUT);
        assert!(result.stdout.is_empty());
        assert_eq!(
            result.stderr,
            format!("tree++: Output error: {expected_error}\n").as_bytes()
        );
        assert_eq!(fs::read(&output_path).unwrap(), b"old destination");
        assert_eq!(artifact_names(fixture.path()), before);
    }

    #[test]
    fn structured_broken_pipe_target_matrix_is_exact() {
        let fixture = tempfile::tempdir().expect("structured pipe fixture");
        let real_root = fixture.path().join("root");
        fs::create_dir(&real_root).expect("structured pipe root");
        let root = dunce::canonicalize(&real_root).expect("pipe root canonicalizes");
        let clock = FixedClock(Instant::now());

        let reader = AppScriptedReader::single_file_fixture(&root, 7);
        let mut stdout = BrokenPipeWriter::default();
        let stdout_calls = Arc::clone(&stdout.calls);
        let mut stderr = Vec::new();
        let mut banner = UnexpectedBanner;
        let mut environment = Environment {
            stdout: &mut stdout,
            stderr: &mut stderr,
            stdout_is_terminal: false,
            clock: &clock,
            banner_provider: &mut banner,
        };
        execute_config_with_reader(
            structured_test_config(&root, OutputFormat::Json),
            &mut environment,
            &reader,
            build_gitignore,
            acquire_text_banner,
            crate::render::render,
        )
        .expect("stdout-only Broken Pipe is successful");
        assert_eq!(stdout_calls.load(Ordering::SeqCst), 1);
        assert!(stderr.is_empty());

        let output_path = fixture.path().join("document.json");
        let reader = AppScriptedReader::single_file_fixture(&root, 7);
        let mut stdout = BrokenPipeWriter::default();
        let stdout_calls = Arc::clone(&stdout.calls);
        let mut stderr = Vec::new();
        let mut banner = UnexpectedBanner;
        let mut environment = Environment {
            stdout: &mut stdout,
            stderr: &mut stderr,
            stdout_is_terminal: false,
            clock: &clock,
            banner_provider: &mut banner,
        };
        let mut config = structured_test_config(&root, OutputFormat::Json);
        config.output.output_path = Some(output_path.clone());
        config.output.output_path_explicit = true;
        execute_config_with_reader(
            config,
            &mut environment,
            &reader,
            build_gitignore,
            acquire_text_banner,
            crate::render::render,
        )
        .expect("file survives stdout Broken Pipe");
        assert_eq!(stdout_calls.load(Ordering::SeqCst), 1);
        let bytes = fs::read(&output_path).expect("pipe file committed");
        let document: StructuredDocument = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(document.schema, crate::output::SCHEMA_VERSION);
        assert_eq!(
            stderr,
            format!("output: {}\n", output_path.display()).as_bytes()
        );
        assert_eq!(
            artifact_names(fixture.path()),
            vec![
                output_path.file_name().unwrap().to_os_string(),
                OsString::from("root")
            ]
        );
    }

    #[test]
    fn structured_non_broken_stdout_failure_is_exit_three_and_aborts_file() {
        let fixture = tempfile::tempdir().expect("structured stdout failure fixture");
        let real_root = fixture.path().join("root");
        fs::create_dir(&real_root).expect("structured stdout failure root");
        let root = dunce::canonicalize(&real_root).expect("failure root canonicalizes");
        let output_path = fixture.path().join("document.json");
        fs::write(&output_path, b"old destination").expect("seed old destination");
        let before = artifact_names(fixture.path());
        let reader = AppScriptedReader::single_file_fixture(&root, 7);
        let mut stdout = NonBrokenFailingStdout;
        let mut stderr = Vec::new();
        let clock = FixedClock(Instant::now());
        let mut banner = UnexpectedBanner;
        let mut environment = Environment {
            stdout: &mut stdout,
            stderr: &mut stderr,
            stdout_is_terminal: true,
            clock: &clock,
            banner_provider: &mut banner,
        };
        let exit = run_with_scanner(
            [
                root.as_os_str().to_os_string(),
                OsString::from("/B"),
                OsString::from("/F"),
                OsString::from("/NB"),
                OsString::from("--format"),
                OsString::from("json"),
                OsString::from("/O"),
                output_path.as_os_str().to_os_string(),
            ],
            &mut environment,
            &reader,
            build_gitignore,
        );
        assert_eq!(exit, AppExit::OUTPUT);
        assert!(
            utf8(&stderr).starts_with("tree++: Output error:"),
            "stderr={}",
            utf8(&stderr)
        );
        assert!(!utf8(&stderr).contains("output: "));
        assert_eq!(fs::read(&output_path).unwrap(), b"old destination");
        assert_eq!(artifact_names(fixture.path()), before);
    }

    #[test]
    fn structured_notice_failure_is_exit_three_after_commit() {
        let fixture = tempfile::tempdir().expect("structured notice fixture");
        let real_root = fixture.path().join("root");
        fs::create_dir(&real_root).expect("structured notice root");
        let root = dunce::canonicalize(&real_root).expect("notice root canonicalizes");
        let output_path = fixture.path().join("document.json");
        fs::write(&output_path, b"old destination").expect("seed old destination");
        let reader = AppScriptedReader::single_file_fixture(&root, 7);
        let mut stdout = Vec::new();
        let mut stderr = FailingStderr::default();
        let clock = FixedClock(Instant::now());
        let mut banner = UnexpectedBanner;
        let mut environment = Environment {
            stdout: &mut stdout,
            stderr: &mut stderr,
            stdout_is_terminal: false,
            clock: &clock,
            banner_provider: &mut banner,
        };
        let exit = run_with_scanner(
            [
                root.as_os_str().to_os_string(),
                OsString::from("/B"),
                OsString::from("/F"),
                OsString::from("/NB"),
                OsString::from("--format"),
                OsString::from("json"),
                OsString::from("/O"),
                output_path.as_os_str().to_os_string(),
            ],
            &mut environment,
            &reader,
            build_gitignore,
        );
        assert_eq!(exit, AppExit::OUTPUT);
        assert_eq!(
            stderr.calls, 2,
            "notice and final error each attempt stderr"
        );
        let committed = fs::read(&output_path).expect("notice failure keeps committed file");
        assert_eq!(stdout, committed);
        let document: StructuredDocument = serde_json::from_slice(&committed).unwrap();
        assert_eq!(document.schema, crate::output::SCHEMA_VERSION);
    }

    #[test]
    fn structured_warning_and_notice_order_is_exact() {
        for silent in [false, true] {
            let fixture = tempfile::tempdir().expect("warning-order fixture");
            let real_root = fixture.path().join("root");
            fs::create_dir(&real_root).expect("warning-order root");
            let root = dunce::canonicalize(&real_root).expect("warning root canonicalizes");
            let output_path = fixture.path().join("document.json");
            fs::write(&output_path, b"old destination").expect("seed old destination");
            let reader = AppScriptedReader::fault_fixture(&root, AppFault::NestedPermissionDenied);
            let mut stdout = Vec::new();
            let mut stderr = CommitTimelineStderr {
                target: output_path.clone(),
                target_snapshots: Vec::new(),
                writes: Vec::new(),
            };
            let clock = FixedClock(Instant::now());
            let mut banner = UnexpectedBanner;
            let mut environment = Environment {
                stdout: &mut stdout,
                stderr: &mut stderr,
                stdout_is_terminal: false,
                clock: &clock,
                banner_provider: &mut banner,
            };
            let mut args = vec![
                root.as_os_str().to_os_string(),
                OsString::from("/B"),
                OsString::from("/F"),
                OsString::from("/NB"),
                OsString::from("--errors"),
                OsString::from("warn"),
                OsString::from("--format"),
                OsString::from("json"),
                OsString::from("/O"),
                output_path.as_os_str().to_os_string(),
            ];
            if silent {
                args.push(OsString::from("/SI"));
            }
            let exit = run_with_scanner(args, &mut environment, &reader, build_gitignore);
            assert_eq!(exit, AppExit::SUCCESS);
            let warning = expected_warning(&root, AppFault::NestedPermissionDenied);
            let committed = fs::read(&output_path).expect("warning-order output committed");
            let document: StructuredDocument = serde_json::from_slice(&committed).unwrap();
            assert!(!document.complete);
            assert_eq!(document.diagnostics.len(), 1);
            if silent {
                assert!(stdout.is_empty());
                assert_eq!(stderr.writes, vec![warning.as_bytes().to_vec()]);
                assert_eq!(stderr.target_snapshots, vec![b"old destination".to_vec()]);
            } else {
                assert_eq!(stdout, committed);
                assert_eq!(
                    stderr.writes,
                    vec![
                        warning.as_bytes().to_vec(),
                        format!("output: {}\n", output_path.display()).into_bytes(),
                    ]
                );
                assert_eq!(
                    stderr.target_snapshots,
                    vec![b"old destination".to_vec(), committed]
                );
            }
        }
    }

    #[test]
    fn output_session_silent_commits_file_and_suppresses_only_success_channels() {
        let fixture = tempfile::tempdir().unwrap();
        fs::write(fixture.path().join("visible.txt"), b"fixture").unwrap();
        let output_path = fixture.path().join("tree.txt");
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let clock = FixedClock(Instant::now());
        let mut banner_provider = UnexpectedBanner;
        let mut environment = Environment {
            stdout: &mut stdout,
            stderr: &mut stderr,
            stdout_is_terminal: false,
            clock: &clock,
            banner_provider: &mut banner_provider,
        };

        let exit = run(
            [
                fixture.path().as_os_str().to_os_string(),
                OsString::from("/F"),
                OsString::from("/NB"),
                OsString::from("/O"),
                output_path.as_os_str().to_os_string(),
                OsString::from("/SI"),
            ],
            &mut environment,
        );

        assert_eq!(exit, AppExit::SUCCESS);
        assert!(stdout.is_empty());
        assert!(stderr.is_empty());
        assert!(!fs::read(&output_path).unwrap().is_empty());
    }

    #[test]
    fn banner_failure_preserves_old_target_and_removes_temp() {
        for target_exists in [false, true] {
            for silent in [false, true] {
                let fixture = tempfile::tempdir().unwrap();
                let root = fixture.path().join("root");
                fs::create_dir(&root).unwrap();
                let output_path = fixture.path().join("tree.txt");
                if target_exists {
                    fs::write(&output_path, b"old destination").unwrap();
                }
                let before = artifact_names(fixture.path());
                let mut stdout = Vec::new();
                let mut stderr = Vec::new();
                let clock = FixedClock(Instant::now());
                let mut banner_provider = FailingBanner { calls: 0 };
                let mut environment = Environment {
                    stdout: &mut stdout,
                    stderr: &mut stderr,
                    stdout_is_terminal: false,
                    clock: &clock,
                    banner_provider: &mut banner_provider,
                };
                let mut args = vec![
                    root.as_os_str().to_os_string(),
                    OsString::from("/O"),
                    output_path.as_os_str().to_os_string(),
                ];
                if silent {
                    args.push(OsString::from("/SI"));
                }

                let exit = run(args, &mut environment);

                assert_eq!(
                    exit,
                    AppExit::OUTPUT,
                    "target_exists={target_exists} silent={silent}"
                );
                assert_eq!(banner_provider.calls, 1);
                assert!(stdout.is_empty());
                if target_exists {
                    assert_eq!(fs::read(&output_path).unwrap(), b"old destination");
                } else {
                    assert!(!output_path.exists());
                }
                assert_eq!(
                    artifact_names(fixture.path()),
                    before,
                    "temporary output artifact leaked"
                );
                assert_eq!(
                    stderr,
                    concat!(
                        "tree++: Render error: Windows banner probe nonce generation failed: injected banner failure\n",
                        "Hint: retry with `/NB` or `--no-win-banner` to disable the native Windows banner.\n",
                    )
                    .as_bytes()
                );
                assert!(!utf8(&stderr).contains("output: "));
            }
        }
    }

    #[test]
    fn streaming_application_tty_exposes_header_and_first_record_before_second_read() {
        let root = PathBuf::from(r"C:\task3-app-tty");
        let config = app_streaming_config(&root);
        let reader = AppScriptedReader::blocking_fixture(&root);
        let recording = RecordingWriter::default();
        let mut session =
            OutputSession::prepare(&config, recording.clone(), true).expect("session should open");
        let clock = FixedClock(Instant::now());

        let (execution, blocked_snapshot) = std::thread::scope(|scope| {
            let gate = Arc::clone(&reader.gate);
            let observer_writer = recording.clone();
            let observer = scope.spawn(move || {
                gate.wait_until_blocked();
                let snapshot = observer_writer.snapshot();
                gate.release();
                snapshot
            });
            let execution = execute_streaming_with_reader(
                &config,
                None,
                &mut session,
                &clock,
                &reader,
                build_gitignore,
            );
            (
                execution.expect("terminal streaming should succeed"),
                observer.join().expect("observer should finish"),
            )
        });

        assert!(matches!(execution, StreamingExecution::Scanned(_)));
        assert_eq!(
            blocked_snapshot, b"C:\\TASK3-APP-TTY\nchild\n",
            "terminal output must expose complete lines before the child read completes"
        );
        let finish = session.finish().expect("terminal session should finish");
        assert_eq!(finish.control, StreamControl::Continue);
        assert_eq!(
            recording.snapshot(),
            b"C:\\TASK3-APP-TTY\nchild\n  nested.txt\n"
        );
        assert_eq!(reader.reads(), vec![root.clone(), root.join("child")]);
    }

    #[test]
    fn streaming_application_redirected_stdout_buffers_until_finish() {
        let root = PathBuf::from(r"C:\task3-app-redirected");
        let config = app_streaming_config(&root);
        let reader = AppScriptedReader::blocking_fixture(&root);
        let recording = RecordingWriter::default();
        let mut session =
            OutputSession::prepare(&config, recording.clone(), false).expect("session should open");
        let clock = FixedClock(Instant::now());

        let (execution, blocked_snapshot) = std::thread::scope(|scope| {
            let gate = Arc::clone(&reader.gate);
            let observer_writer = recording.clone();
            let observer = scope.spawn(move || {
                gate.wait_until_blocked();
                let snapshot = observer_writer.snapshot();
                gate.release();
                snapshot
            });
            let execution = execute_streaming_with_reader(
                &config,
                None,
                &mut session,
                &clock,
                &reader,
                build_gitignore,
            );
            (
                execution.expect("redirected streaming should succeed"),
                observer.join().expect("observer should finish"),
            )
        });

        assert!(matches!(execution, StreamingExecution::Scanned(_)));
        assert!(
            blocked_snapshot.is_empty(),
            "sub-capacity redirected output must remain block buffered"
        );
        let finish = session.finish().expect("redirected session should finish");
        assert_eq!(finish.control, StreamControl::Continue);
        assert_eq!(
            recording.snapshot(),
            b"C:\\TASK3-APP-REDIRECTED\nchild\n  nested.txt\n"
        );
    }

    #[test]
    fn streaming_application_non_broken_writer_error_is_exit_three() {
        let root = PathBuf::from(r"C:\task3-app-writer-error");
        let config = app_streaming_config(&root);
        let reader = AppScriptedReader::writer_error_fixture(&root);
        let mut stdout = FailAfterHeaderWriter::default();
        let mut stderr = Vec::new();
        let clock = FixedClock(Instant::now());
        let mut banner = UnexpectedBanner;
        let mut environment = Environment {
            stdout: &mut stdout,
            stderr: &mut stderr,
            stdout_is_terminal: true,
            clock: &clock,
            banner_provider: &mut banner,
        };

        let error = execute_config_with_reader(
            config,
            &mut environment,
            &reader,
            build_gitignore,
            acquire_text_banner,
            crate::render::render,
        )
        .expect_err("non-Broken-Pipe record failure should abort");
        let TreeppError::Output(OutputError::StdoutFailed { source }) = &error else {
            panic!("stdout callback error was retyped as {error:?}");
        };
        assert_eq!(source.kind(), io::ErrorKind::WriteZero);
        assert_eq!(source.raw_os_error(), None);
        assert_eq!(source.to_string(), "injected record write failure");
        assert_eq!(error_exit(&error), AppExit::OUTPUT);
        let mut rendered_error = Vec::new();
        assert_eq!(report_error(&error, &mut rendered_error), AppExit::OUTPUT);
        assert!(
            String::from_utf8(rendered_error)
                .expect("error text should be UTF-8")
                .starts_with("tree++: Output error:")
        );
        assert_eq!(reader.reads(), vec![root]);
    }

    #[test]
    fn disk_usage_overflow_maps_to_scan_exit_code() {
        let error = TreeppError::Scan(ScanError::DiskUsageOverflow {
            path: PathBuf::from(r"C:\task5-overflow"),
        });

        let exit = error_exit(&error);
        assert_eq!(exit, AppExit::SCAN);
        assert_eq!(exit.code(), 2);
    }

    #[test]
    fn streaming_application_header_broken_pipe_stops_before_scanner() {
        let root = PathBuf::from(r"C:\task3-app-header-pipe");
        let config = app_streaming_config(&root);
        let reader = AppScriptedReader::writer_error_fixture(&root);
        let stdout = BrokenPipeWriter::default();
        let calls = Arc::clone(&stdout.calls);
        let mut session =
            OutputSession::prepare(&config, stdout, true).expect("session should open");
        let clock = FixedClock(Instant::now());

        let execution = execute_streaming_with_reader(
            &config,
            None,
            &mut session,
            &clock,
            &reader,
            build_gitignore,
        )
        .expect("stdout-only Broken Pipe should be successful");
        assert!(matches!(execution, StreamingExecution::StoppedBeforeScan));
        assert!(reader.reads().is_empty());
        assert!(
            reader
                .statuses
                .lock()
                .expect("status log lock should remain available")
                .is_empty()
        );
        let finish = session.finish().expect("stopped session should finish");
        assert_eq!(finish.control, StreamControl::StopSuccess);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn streaming_application_header_broken_pipe_keeps_file_scan_alive() {
        let fixture = tempfile::tempdir().expect("temporary output directory should be created");
        let root = PathBuf::from(r"C:\task3-app-dual-pipe");
        let output_path = fixture.path().join("tree.txt");
        let mut config = app_streaming_config(&root);
        config.output.output_path = Some(output_path.clone());
        let mut reader = AppScriptedReader::blocking_fixture(&root);
        reader.block_second_read = false;
        let mut stdout = BrokenPipeWriter::default();
        let calls = Arc::clone(&stdout.calls);
        let mut stderr = Vec::new();
        let clock = FixedClock(Instant::now());
        let mut banner = UnexpectedBanner;
        let mut environment = Environment {
            stdout: &mut stdout,
            stderr: &mut stderr,
            stdout_is_terminal: true,
            clock: &clock,
            banner_provider: &mut banner,
        };

        execute_config_with_reader(
            config,
            &mut environment,
            &reader,
            build_gitignore,
            acquire_text_banner,
            crate::render::render,
        )
        .expect("file sink should survive the stdout Broken Pipe");

        assert_eq!(
            fs::read(&output_path).expect("atomic output should be committed"),
            b"C:\\TASK3-APP-DUAL-PIPE\nchild\n  nested.txt\n"
        );
        assert_eq!(
            stderr,
            format!("output: {}\n", output_path.display()).into_bytes()
        );
        assert_eq!(reader.reads(), vec![root.clone(), root.join("child")]);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn batch_application_uses_injected_reader_and_environment_clock() {
        let root = PathBuf::from(r"C:\task4-app-batch");
        let mut config = app_streaming_config(&root);
        config.batch_mode = true;
        config.render.show_report = true;
        let mut reader = AppScriptedReader::blocking_fixture(&root);
        reader.block_second_read = false;
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let clock = AppSequenceClock::new();
        let mut banner = UnexpectedBanner;
        let mut environment = Environment {
            stdout: &mut stdout,
            stderr: &mut stderr,
            stdout_is_terminal: false,
            clock: &clock,
            banner_provider: &mut banner,
        };

        execute_config_with_reader(
            config,
            &mut environment,
            &reader,
            build_gitignore,
            acquire_text_banner,
            crate::render::render,
        )
        .expect("injected batch application scan should succeed");

        assert_eq!(
            stdout,
            b"C:\\TASK4-APP-BATCH\nchild\n  nested.txt\n1 directory, 1 files in 0.012s\n"
        );
        assert!(stderr.is_empty());
        assert_eq!(reader.reads(), vec![root.clone(), root.join("child")]);
        assert_eq!(
            *reader
                .statuses
                .lock()
                .expect("status log lock should remain available"),
            vec![
                (root.clone(), 0),
                (root.join("child"), 1),
                (root.join("child").join("nested.txt"), 2),
            ]
        );
        assert_eq!(clock.calls(), 2);
    }
}
