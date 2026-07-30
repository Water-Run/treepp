//! Output module: multi-format output and file writing.
//!
//! This module handles outputting render results to various destinations:
//!
//! - **Output strategies**: stdout, file writing, silent mode (file only)
//! - **Multiple formats**: txt/json/yml/toml with fixed serialization schema
//! - **File writing**: overwrite strategy with atomic semantics
//!
//! File: src/output.rs
//! Author: WaterRun
//! Date: 2026-01-26

#![forbid(unsafe_code)]

mod path_identity;
mod schema;
mod structured;

pub use path_identity::ScanExclusions;
pub use schema::{
    DiagnosticKind, DiagnosticOperation, DiagnosticRecord, SCHEMA_VERSION, StructuredDocument,
    StructuredNode, StructuredSummary, serialize_json, serialize_toml, serialize_yaml,
};
pub use structured::build_document;

use std::fs;
use std::io::{self, BufWriter, LineWriter, Write};
use std::path::{Path, PathBuf};

use tempfile::NamedTempFile;

use crate::config::{Config, OutputFormat};
use crate::error::OutputError;

// ============================================================================
// Output Functions
// ============================================================================

pub(crate) trait AtomicFileSink: Write {
    fn temp_path(&self) -> &Path;
    fn final_path(&self) -> &Path;
    fn commit(self: Box<Self>) -> Result<PathBuf, OutputError>;
}

pub(crate) trait AtomicFileFactory {
    fn prepare(&self, requested: &Path) -> Result<PreparedAtomicFile, OutputError>;
}

pub(crate) struct NamedTempFileFactory;

pub(crate) struct PreparedAtomicFile {
    sink: Box<dyn AtomicFileSink>,
    exclusions: ScanExclusions,
}

impl NamedTempFileFactory {
    fn prepare_resolved_target(
        target: path_identity::ResolvedOutputTarget,
    ) -> Result<PreparedAtomicFile, OutputError> {
        let parent =
            target
                .resolved_path
                .parent()
                .ok_or_else(|| OutputError::InvalidOutputPath {
                    path: target.resolved_path.clone(),
                    reason: "output path has no parent directory".to_string(),
                })?;
        fs::create_dir_all(parent).map_err(|source| OutputError::CreateParentFailed {
            path: parent.to_path_buf(),
            source,
        })?;
        let temporary =
            NamedTempFile::new_in(parent).map_err(|source| OutputError::TempCreateFailed {
                directory: parent.to_path_buf(),
                source,
            })?;
        let temporary_path = temporary.path().to_path_buf();
        let requested_path = target.requested_path.clone();
        let resolved_path = target.resolved_path.clone();
        let exclusions = ScanExclusions::new(target, &temporary_path).map_err(|source| {
            OutputError::InvalidOutputPath {
                path: requested_path.clone(),
                reason: format!("failed to prepare output scan exclusions: {source}"),
            }
        })?;

        Ok(PreparedAtomicFile {
            sink: Box::new(AtomicFile::new(
                BufWriter::new(temporary),
                requested_path,
                resolved_path,
                temporary_path,
            )),
            exclusions,
        })
    }
}

trait AtomicFileWriter: Write + Sized {
    type Temporary: AtomicTempFile;

    fn into_temporary(self) -> Result<Self::Temporary, WriterUnwrapError<Self>>;
}

struct WriterUnwrapError<W> {
    source: io::Error,
    writer: W,
}

trait AtomicTempFile: Sized {
    fn sync_all(&self) -> io::Result<()>;
    fn persist(self, final_path: &Path) -> Result<(), AtomicPersistError<Self>>;
}

struct AtomicPersistError<T> {
    source: io::Error,
    temporary: T,
}

impl AtomicFileWriter for BufWriter<NamedTempFile> {
    type Temporary = NamedTempFile;

    fn into_temporary(self) -> Result<Self::Temporary, WriterUnwrapError<Self>> {
        self.into_inner().map_err(|error| {
            let (source, writer) = error.into_parts();
            WriterUnwrapError { source, writer }
        })
    }
}

impl AtomicTempFile for NamedTempFile {
    fn sync_all(&self) -> io::Result<()> {
        self.as_file().sync_all()
    }

    fn persist(self, final_path: &Path) -> Result<(), AtomicPersistError<Self>> {
        NamedTempFile::persist(self, final_path)
            .map(drop)
            .map_err(|error| AtomicPersistError {
                source: error.error,
                temporary: error.file,
            })
    }
}

struct AtomicFile<W> {
    writer: Option<W>,
    requested_path: PathBuf,
    resolved_path: PathBuf,
    temporary_path: PathBuf,
}

impl<W> AtomicFile<W> {
    fn new(
        writer: W,
        requested_path: PathBuf,
        resolved_path: PathBuf,
        temporary_path: PathBuf,
    ) -> Self {
        Self {
            writer: Some(writer),
            requested_path,
            resolved_path,
            temporary_path,
        }
    }
}

impl AtomicFileFactory for NamedTempFileFactory {
    fn prepare(&self, requested: &Path) -> Result<PreparedAtomicFile, OutputError> {
        let target = path_identity::resolve_output_target(requested)?;
        Self::prepare_resolved_target(target)
    }
}

impl<W: Write> Write for AtomicFile<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.writer
            .as_mut()
            .expect("atomic file writer is present until commit")
            .write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer
            .as_mut()
            .expect("atomic file writer is present until commit")
            .flush()
    }
}

impl<W: AtomicFileWriter + 'static> AtomicFileSink for AtomicFile<W> {
    fn temp_path(&self) -> &Path {
        &self.temporary_path
    }

    fn final_path(&self) -> &Path {
        &self.requested_path
    }

    fn commit(mut self: Box<Self>) -> Result<PathBuf, OutputError> {
        let final_path = self.resolved_path.clone();
        let requested_path = self.requested_path.clone();
        let mut writer = self
            .writer
            .take()
            .expect("atomic file writer is present until commit");

        writer.flush().map_err(|source| OutputError::FlushFailed {
            path: requested_path.clone(),
            source,
        })?;
        let temporary = match writer.into_temporary() {
            Ok(temporary) => temporary,
            Err(error) => {
                drop(error.writer);
                return Err(OutputError::WriterUnwrapFailed {
                    path: requested_path,
                    source: error.source,
                });
            }
        };
        temporary
            .sync_all()
            .map_err(|source| OutputError::SyncFailed {
                path: requested_path.clone(),
                source,
            })?;
        if let Err(error) = temporary.persist(&final_path) {
            drop(error.temporary);
            return Err(OutputError::PersistFailed {
                temporary_path: self.temporary_path.clone(),
                final_path,
                source: error.source,
            });
        }

        Ok(final_path)
    }
}

/// Buffering strategy for standard output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BufferMode {
    /// Flush complete lines promptly for an interactive terminal.
    Line,
    /// Buffer blocks for redirected output throughput.
    Block,
}

/// Concrete output targets selected from a validated configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputPlan {
    /// Whether rendered bytes are written to stdout.
    pub write_stdout: bool,
    /// Optional atomic file destination.
    pub file_path: Option<PathBuf>,
    /// Buffering strategy used when stdout is enabled.
    pub stdout_buffer: BufferMode,
}

impl Default for OutputPlan {
    fn default() -> Self {
        Self {
            write_stdout: true,
            file_path: None,
            stdout_buffer: BufferMode::Block,
        }
    }
}

impl OutputPlan {
    fn from_config(config: &Config, stdout_is_terminal: bool) -> Self {
        Self {
            write_stdout: !config.output.silent,
            file_path: config.output.output_path.clone(),
            stdout_buffer: if stdout_is_terminal {
                BufferMode::Line
            } else {
                BufferMode::Block
            },
        }
    }
}

/// Result of flushing enabled outputs and committing the file transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinishOutcome {
    /// Final streaming control state.
    pub control: crate::scan::StreamControl,
    /// Resolved file path replaced by a successful commit.
    pub committed_path: Option<PathBuf>,
}

struct AbortableWriter<W> {
    writer: Option<W>,
}

impl<W> AbortableWriter<W> {
    fn new(writer: W) -> Self {
        Self {
            writer: Some(writer),
        }
    }

    fn abort(&mut self) {
        self.writer.take();
    }
}

impl<W: Write> Write for AbortableWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        match self.writer.as_mut() {
            Some(writer) => writer.write(bytes),
            None => Ok(bytes.len()),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self.writer.as_mut() {
            Some(writer) => writer.flush(),
            None => Ok(()),
        }
    }
}

enum BufferedStdout<W: Write> {
    Line(LineWriter<AbortableWriter<W>>),
    Block(BufWriter<AbortableWriter<W>>),
}

impl<W: Write> BufferedStdout<W> {
    fn new(writer: W, mode: BufferMode) -> Self {
        let writer = AbortableWriter::new(writer);
        match mode {
            BufferMode::Line => Self::Line(LineWriter::new(writer)),
            BufferMode::Block => Self::Block(BufWriter::new(writer)),
        }
    }

    fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        match self {
            Self::Line(writer) => writer.write_all(bytes),
            Self::Block(writer) => writer.write_all(bytes),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Line(writer) => writer.flush(),
            Self::Block(writer) => writer.flush(),
        }
    }

    fn abort(&mut self) {
        match self {
            Self::Line(writer) => writer.get_mut().abort(),
            Self::Block(writer) => writer.get_mut().abort(),
        }
    }
}

struct OutputState<W: Write> {
    stdout: Option<BufferedStdout<W>>,
    file: Option<Box<dyn AtomicFileSink>>,
    control: crate::scan::StreamControl,
}

impl<W: Write> OutputState<W> {
    fn abort_stdout(&mut self) {
        if let Some(mut stdout) = self.stdout.take() {
            stdout.abort();
        }
    }

    fn abort_file(&mut self) {
        self.file.take();
    }

    fn write_chunk(&mut self, bytes: &[u8]) -> Result<crate::scan::StreamControl, OutputError> {
        use crate::scan::StreamControl;

        if self.control == StreamControl::StopSuccess {
            return Ok(StreamControl::StopSuccess);
        }

        if let Some(file) = self.file.as_mut() {
            let path = file.final_path().to_path_buf();
            if let Err(source) = file.write_all(bytes) {
                self.abort_file();
                self.abort_stdout();
                return Err(OutputError::WriteFailed { path, source });
            }
        }

        let stdout_result = match self.stdout.as_mut() {
            Some(stdout) => stdout.write_all(bytes),
            None => return Ok(StreamControl::Continue),
        };
        if let Err(source) = stdout_result {
            let broken_pipe = source.kind() == io::ErrorKind::BrokenPipe;
            self.abort_stdout();
            if broken_pipe {
                if self.file.is_some() {
                    return Ok(StreamControl::Continue);
                }
                self.control = StreamControl::StopSuccess;
                return Ok(StreamControl::StopSuccess);
            }

            self.abort_file();
            return Err(OutputError::StdoutFailed { source });
        }

        Ok(StreamControl::Continue)
    }
}

/// Transactional owner of stdout, an optional atomic file, and scan exclusions.
pub struct OutputSession<W: Write> {
    state: OutputState<W>,
    exclusions: ScanExclusions,
}

/// Restricted writer borrowed alongside immutable scan exclusions.
pub struct OutputWriter<'a, W: Write> {
    state: &'a mut OutputState<W>,
}

impl<W: Write> OutputSession<W> {
    /// Prepares every selected output before scanning starts.
    ///
    /// `stdout_is_terminal` selects line buffering for terminals and block
    /// buffering for redirected output.
    ///
    /// # Errors
    ///
    /// Returns an output error if the file transaction cannot be prepared.
    pub fn prepare(
        config: &Config,
        stdout: W,
        stdout_is_terminal: bool,
    ) -> Result<Self, OutputError> {
        Self::prepare_with_factory(config, stdout, stdout_is_terminal, &NamedTempFileFactory)
    }

    fn prepare_with_factory(
        config: &Config,
        stdout: W,
        stdout_is_terminal: bool,
        factory: &dyn AtomicFileFactory,
    ) -> Result<Self, OutputError> {
        let plan = OutputPlan::from_config(config, stdout_is_terminal);
        let stdout = plan
            .write_stdout
            .then(|| BufferedStdout::new(stdout, plan.stdout_buffer));
        let (file, exclusions) = match plan.file_path {
            Some(path) => {
                let prepared = factory.prepare(&path)?;
                (Some(prepared.sink), prepared.exclusions)
            }
            None => (None, ScanExclusions::empty()),
        };

        Ok(Self {
            state: OutputState {
                stdout,
                file,
                control: crate::scan::StreamControl::Continue,
            },
            exclusions,
        })
    }

    /// Borrows the exact paths that the scanner must omit.
    #[must_use]
    pub fn scan_exclusions(&self) -> &ScanExclusions {
        &self.exclusions
    }

    /// Splits the session into disjoint scanner and output borrows.
    pub fn split_for_scan(&mut self) -> (&ScanExclusions, OutputWriter<'_, W>) {
        let Self { state, exclusions } = self;
        (exclusions, OutputWriter { state })
    }

    /// Writes one ordered rendered chunk to every active target.
    ///
    /// # Errors
    ///
    /// Returns an output error for any file error or non-Broken-Pipe stdout
    /// error.
    pub fn write_chunk(&mut self, bytes: &[u8]) -> Result<crate::scan::StreamControl, OutputError> {
        self.state.write_chunk(bytes)
    }

    /// Flushes stdout and atomically commits the complete file, if any.
    ///
    /// Scan exclusions are destroyed before the file replacement so their
    /// exact filesystem handles cannot block replacement on Windows.
    ///
    /// # Errors
    ///
    /// Returns an output error if stdout flushing or file commit fails.
    pub fn finish(self) -> Result<FinishOutcome, OutputError> {
        use crate::scan::StreamControl;

        let Self {
            mut state,
            exclusions,
        } = self;

        if state.control != StreamControl::StopSuccess {
            let stdout_result = state.stdout.as_mut().map(BufferedStdout::flush);
            if let Some(Err(source)) = stdout_result {
                let broken_pipe = source.kind() == io::ErrorKind::BrokenPipe;
                state.abort_stdout();
                if broken_pipe {
                    if state.file.is_none() {
                        state.control = StreamControl::StopSuccess;
                    }
                } else {
                    state.abort_file();
                    drop(exclusions);
                    return Err(OutputError::StdoutFailed { source });
                }
            }
        }

        drop(state.stdout.take());
        drop(exclusions);
        let committed_path = match state.file.take() {
            Some(file) => Some(file.commit()?),
            None => None,
        };

        Ok(FinishOutcome {
            control: state.control,
            committed_path,
        })
    }
}

impl<W: Write> OutputWriter<'_, W> {
    /// Writes one ordered rendered chunk to every active target.
    ///
    /// # Errors
    ///
    /// Returns an output error for any file error or non-Broken-Pipe stdout
    /// error.
    pub fn write_chunk(&mut self, bytes: &[u8]) -> Result<crate::scan::StreamControl, OutputError> {
        self.state.write_chunk(bytes)
    }
}

// ============================================================================
// Helper Functions
// ============================================================================

/// Infers the output format from a file path extension.
///
/// Recognizes the following extensions (case-insensitive):
/// - `.json` → JSON
/// - `.yaml`, `.yml` → YAML
/// - `.toml` → TOML
/// - `.txt` → TXT
///
/// # Arguments
///
/// * `path` - The file path to examine.
///
/// # Returns
///
/// `Some(OutputFormat)` if the extension is recognized, `None` otherwise.
///
/// # Examples
///
/// ```
/// use std::path::Path;
/// use treepp::config::OutputFormat;
/// use treepp::output::infer_format;
///
/// assert_eq!(infer_format(Path::new("tree.json")), Some(OutputFormat::Json));
/// assert_eq!(infer_format(Path::new("tree.yml")), Some(OutputFormat::Yaml));
/// assert_eq!(infer_format(Path::new("tree.yaml")), Some(OutputFormat::Yaml));
/// assert_eq!(infer_format(Path::new("tree.toml")), Some(OutputFormat::Toml));
/// assert_eq!(infer_format(Path::new("tree.txt")), Some(OutputFormat::Txt));
/// assert_eq!(infer_format(Path::new("tree.unknown")), None);
/// assert_eq!(infer_format(Path::new("no_extension")), None);
/// ```
#[must_use]
pub fn infer_format(path: &Path) -> Option<OutputFormat> {
    OutputFormat::from_extension(path)
}

/// Validates that an output path is writable.
///
/// Checks that the path does not point to an existing directory and
/// that the parent path (if it exists) is a directory.
///
/// # Arguments
///
/// * `path` - The output file path to validate.
///
/// # Returns
///
/// `Ok(())` if the path is valid for writing.
///
/// # Errors
///
/// Returns `OutputError::InvalidOutputPath` if:
/// - The path points to an existing directory
/// - The parent path exists but is not a directory
///
/// # Examples
///
/// ```
/// use std::path::Path;
/// use treepp::output::validate_output_path;
///
/// assert!(validate_output_path(Path::new("output.txt")).is_ok());
/// assert!(validate_output_path(Path::new("subdir/output.txt")).is_ok());
/// ```
pub fn validate_output_path(path: &Path) -> Result<(), OutputError> {
    if path.exists() && path.is_dir() {
        return Err(OutputError::InvalidOutputPath {
            path: path.to_path_buf(),
            reason: "Path points to an existing directory; please specify a file name.".to_string(),
        });
    }

    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() && parent.exists() && !parent.is_dir() {
            return Err(OutputError::InvalidOutputPath {
                path: path.to_path_buf(),
                reason: "Parent path is not a directory.".to_string(),
            });
        }
    }

    Ok(())
}

// ============================================================================
// Unit Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::StreamControl;
    use std::cell::RefCell;
    use std::path::PathBuf;
    use std::rc::Rc;
    use std::sync::{Arc, Mutex};
    use tempfile::tempdir;

    #[derive(Clone, Debug, Eq, PartialEq)]
    enum StdoutOperation {
        Write(Vec<u8>),
        Flush,
    }

    #[derive(Clone, Copy)]
    enum StdoutFailure {
        Write(io::ErrorKind),
        Flush(io::ErrorKind),
    }

    #[derive(Default)]
    struct StdoutRecording {
        bytes: Vec<u8>,
        operations: Vec<StdoutOperation>,
    }

    struct ScriptedStdout {
        recording: Arc<Mutex<StdoutRecording>>,
        failure: Option<StdoutFailure>,
        max_write: usize,
    }

    impl ScriptedStdout {
        fn new(failure: Option<StdoutFailure>, max_write: usize) -> Self {
            Self {
                recording: Arc::new(Mutex::new(StdoutRecording::default())),
                failure,
                max_write,
            }
        }

        fn recording(&self) -> Arc<Mutex<StdoutRecording>> {
            Arc::clone(&self.recording)
        }
    }

    impl Write for ScriptedStdout {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let mut recording = self.recording.lock().unwrap();
            recording
                .operations
                .push(StdoutOperation::Write(bytes.to_vec()));
            if let Some(StdoutFailure::Write(kind)) = self.failure {
                return Err(io::Error::new(kind, "scripted stdout write failure"));
            }

            let amount = bytes.len().min(self.max_write);
            recording.bytes.extend_from_slice(&bytes[..amount]);
            Ok(amount)
        }

        fn flush(&mut self) -> io::Result<()> {
            let mut recording = self.recording.lock().unwrap();
            recording.operations.push(StdoutOperation::Flush);
            if let Some(StdoutFailure::Flush(kind)) = self.failure {
                return Err(io::Error::new(kind, "scripted stdout flush failure"));
            }
            Ok(())
        }
    }

    fn file_output_config(path: &Path, silent: bool) -> Config {
        let mut config = Config::default();
        config.output.output_path = Some(path.to_path_buf());
        config.output.output_path_explicit = true;
        config.output.silent = silent;
        config
    }

    #[test]
    fn stdout_only_broken_pipe_stops_successfully() {
        let config = Config::default();
        let stdout = ScriptedStdout::new(
            Some(StdoutFailure::Write(io::ErrorKind::BrokenPipe)),
            usize::MAX,
        );
        let recording = stdout.recording();
        let mut session = OutputSession::prepare(&config, stdout, true).unwrap();

        let control = session.write_chunk(b"first line\n").unwrap();

        assert_eq!(control, StreamControl::StopSuccess);
        assert_eq!(
            session.finish().unwrap().control,
            StreamControl::StopSuccess
        );
        let recording = recording.lock().unwrap();
        assert!(recording.bytes.is_empty());
        assert_eq!(
            recording.operations,
            vec![StdoutOperation::Write(b"first line\n".to_vec())]
        );
    }

    #[test]
    fn broken_stdout_does_not_stop_the_file_sink() {
        let root = tempdir().unwrap();
        let destination = root.path().join("report.txt");
        let config = file_output_config(&destination, false);
        let stdout = ScriptedStdout::new(
            Some(StdoutFailure::Write(io::ErrorKind::BrokenPipe)),
            usize::MAX,
        );
        let recording = stdout.recording();
        let mut session = OutputSession::prepare(&config, stdout, true).unwrap();

        assert_eq!(
            session.write_chunk(b"first line\n").unwrap(),
            StreamControl::Continue
        );
        assert_eq!(
            session.write_chunk(b"second line\n").unwrap(),
            StreamControl::Continue
        );
        let outcome = session.finish().unwrap();

        assert_eq!(outcome.control, StreamControl::Continue);
        assert_eq!(
            outcome.committed_path,
            Some(std::path::absolute(&destination).unwrap())
        );
        assert_eq!(
            fs::read(&destination).unwrap(),
            b"first line\nsecond line\n"
        );
        let recording = recording.lock().unwrap();
        assert!(recording.bytes.is_empty());
        assert_eq!(
            recording.operations,
            vec![StdoutOperation::Write(b"first line\n".to_vec())]
        );
        assert_eq!(directory_artifacts(root.path()), vec!["report.txt"]);
    }

    #[test]
    fn file_failure_is_output_error_even_when_stdout_succeeds() {
        let root = tempdir().unwrap();
        let destination = root.path().join("report.txt");
        fs::write(&destination, b"old report").unwrap();
        let config = file_output_config(&destination, false);
        let stdout = ScriptedStdout::new(None, usize::MAX);
        let stdout_recording = stdout.recording();
        let factory = ScriptedAtomicFileFactory::new(Some(ScriptedFailure::Write), 3);
        let mut session =
            OutputSession::prepare_with_factory(&config, stdout, true, &factory).unwrap();

        let error = session.write_chunk(b"new report\n").unwrap_err();

        match error {
            OutputError::WriteFailed { path, .. } => {
                assert_eq!(path, std::path::absolute(&destination).unwrap())
            }
            other => panic!("expected WriteFailed, got {other:?}"),
        }
        assert!(stdout_recording.lock().unwrap().operations.is_empty());
        assert_eq!(fs::read(&destination).unwrap(), b"old report");
        let temporary_path = factory.recording.borrow().temporary_path.clone().unwrap();
        assert!(!temporary_path.exists());
        assert_eq!(directory_artifacts(root.path()), vec!["report.txt"]);
    }

    #[test]
    fn failed_session_preserves_the_old_destination() {
        let root = tempdir().unwrap();
        let destination = root.path().join("report.txt");
        fs::write(&destination, b"old report").unwrap();
        let config = file_output_config(&destination, false);
        let stdout =
            ScriptedStdout::new(Some(StdoutFailure::Write(io::ErrorKind::Other)), usize::MAX);
        let recording = stdout.recording();
        let mut session = OutputSession::prepare(&config, stdout, true).unwrap();
        assert_eq!(directory_artifacts(root.path()).len(), 2);

        let error = session.write_chunk(b"new report\n").unwrap_err();

        assert!(matches!(error, OutputError::StdoutFailed { .. }));
        assert_eq!(fs::read(&destination).unwrap(), b"old report");
        assert_eq!(directory_artifacts(root.path()), vec!["report.txt"]);
        assert_eq!(
            recording.lock().unwrap().operations,
            vec![StdoutOperation::Write(b"new report\n".to_vec())]
        );
    }

    #[test]
    fn successful_session_replaces_the_destination_and_cleans_temp() {
        let root = tempdir().unwrap();
        let destination = root.path().join("nested").join("report.txt");
        let config = file_output_config(&destination, false);
        let stdout = ScriptedStdout::new(None, 2);
        let recording = stdout.recording();
        let mut session = OutputSession::prepare(&config, stdout, true).unwrap();

        assert_eq!(
            session.write_chunk(b"abc").unwrap(),
            StreamControl::Continue
        );
        assert_eq!(
            session.write_chunk(b"def\n").unwrap(),
            StreamControl::Continue
        );
        let outcome = session.finish().unwrap();

        assert_eq!(outcome.control, StreamControl::Continue);
        assert_eq!(
            outcome.committed_path,
            Some(std::path::absolute(&destination).unwrap())
        );
        assert_eq!(fs::read(&destination).unwrap(), b"abcdef\n");
        assert_eq!(recording.lock().unwrap().bytes, b"abcdef\n");
        assert_eq!(
            directory_artifacts(destination.parent().unwrap()),
            vec!["report.txt"]
        );
    }

    #[test]
    fn session_excludes_requested_resolved_and_temporary_files() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<ScanExclusions>();

        let root = tempdir().unwrap();
        let destination = root.path().join("report.txt");
        fs::write(&destination, b"old report").unwrap();
        let config = file_output_config(&destination, true);
        let mut session = OutputSession::prepare(&config, io::sink(), false).unwrap();
        let artifacts = fs::read_dir(root.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>();
        let temporary = artifacts
            .iter()
            .find(|path| path.as_path() != destination)
            .unwrap()
            .clone();

        assert!(
            session
                .scan_exclusions()
                .contains(root.path(), &destination)
                .unwrap()
        );
        assert!(
            session
                .scan_exclusions()
                .contains(root.path(), &temporary)
                .unwrap()
        );
        assert!(
            !session
                .scan_exclusions()
                .contains(root.path(), &root.path().join("report.txt.user"))
                .unwrap()
        );

        {
            let (exclusions, mut writer) = session.split_for_scan();
            assert!(exclusions.contains(root.path(), &destination).unwrap());
            assert_eq!(
                writer.write_chunk(b"complete report").unwrap(),
                StreamControl::Continue
            );
        }
        let outcome = session.finish().unwrap();

        assert_eq!(outcome.control, StreamControl::Continue);
        assert_eq!(
            outcome.committed_path,
            Some(std::path::absolute(&destination).unwrap())
        );
        assert_eq!(fs::read(&destination).unwrap(), b"complete report");
        assert!(!temporary.exists());
        assert_eq!(directory_artifacts(root.path()), vec!["report.txt"]);
    }

    #[test]
    fn session_exclusions_distinguish_requested_symlink_and_resolved_target() {
        let root = tempdir().unwrap();
        let requested_parent = root.path().join("requested");
        let resolved_parent = root.path().join("resolved");
        fs::create_dir(&requested_parent).unwrap();
        fs::create_dir(&resolved_parent).unwrap();
        let requested = requested_parent.join("output.txt");
        let resolved = resolved_parent.join("real.txt");
        fs::write(&resolved, b"old report").unwrap();
        if !create_output_symlink_or_skip(&resolved, &requested) {
            return;
        }
        let config = file_output_config(&requested, true);
        let mut session = OutputSession::prepare(&config, io::sink(), false).unwrap();
        let temporary = fs::read_dir(&resolved_parent)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path != &resolved)
            .unwrap();

        assert!(
            session
                .scan_exclusions()
                .contains(&requested_parent, &requested)
                .unwrap()
        );
        assert!(
            session
                .scan_exclusions()
                .contains(&resolved_parent, &resolved)
                .unwrap()
        );
        assert!(
            session
                .scan_exclusions()
                .contains(&resolved_parent, &temporary)
                .unwrap()
        );

        session.write_chunk(b"new report").unwrap();
        let outcome = session.finish().unwrap();

        assert_eq!(outcome.control, StreamControl::Continue);
        assert_eq!(
            outcome.committed_path,
            Some(fs::canonicalize(&resolved).unwrap())
        );
        assert!(
            fs::symlink_metadata(&requested)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read(&resolved).unwrap(), b"new report");
        assert_eq!(fs::read(&requested).unwrap(), b"new report");
        assert!(!temporary.exists());
        assert_eq!(directory_artifacts(&requested_parent), vec!["output.txt"]);
        assert_eq!(directory_artifacts(&resolved_parent), vec!["real.txt"]);
    }

    #[test]
    fn output_symlink_resolution_is_one_snapshot_during_retarget_race() {
        use std::cell::Cell;

        let root = tempdir().unwrap();
        let requested_parent = root.path().join("requested");
        let resolved_parent = root.path().join("resolved");
        fs::create_dir(&requested_parent).unwrap();
        fs::create_dir(&resolved_parent).unwrap();
        let requested = requested_parent.join("output.txt");
        let first_target = resolved_parent.join("first.txt");
        let second_target = resolved_parent.join("second.txt");
        fs::write(&first_target, b"first old").unwrap();
        fs::write(&second_target, b"second old").unwrap();
        if !create_output_symlink_or_skip(&first_target, &requested) {
            return;
        }
        let follow_count = Cell::new(0);

        let target = path_identity::resolve_output_target_with_canonicalizer(&requested, |path| {
            follow_count.set(follow_count.get() + 1);
            let snapshot = fs::canonicalize(path)?;
            fs::remove_file(&requested)?;
            std::os::windows::fs::symlink_file(&second_target, &requested)?;
            Ok(snapshot)
        })
        .unwrap();

        assert_eq!(follow_count.get(), 1);
        assert_eq!(
            target.resolved_path,
            fs::canonicalize(&first_target).unwrap()
        );
        assert!(target.requested_identity.matches(&requested).unwrap());
        assert!(target.requested_identity.matches(&first_target).unwrap());
        assert!(!target.requested_identity.matches(&second_target).unwrap());
        assert!(target.resolved_identity.matches(&first_target).unwrap());
        assert!(!target.resolved_identity.matches(&second_target).unwrap());

        let PreparedAtomicFile {
            mut sink,
            exclusions,
        } = NamedTempFileFactory::prepare_resolved_target(target).unwrap();
        let temporary = sink.temp_path().to_path_buf();
        assert!(exclusions.contains(&requested_parent, &requested).unwrap());
        assert!(
            exclusions
                .contains(&resolved_parent, &first_target)
                .unwrap()
        );
        assert!(
            !exclusions
                .contains(&resolved_parent, &second_target)
                .unwrap()
        );
        assert!(exclusions.contains(&resolved_parent, &temporary).unwrap());

        sink.write_all(b"complete first").unwrap();
        drop(exclusions);
        let committed = sink.commit().unwrap();

        assert_eq!(committed, fs::canonicalize(&first_target).unwrap());
        assert_eq!(fs::read(&first_target).unwrap(), b"complete first");
        assert_eq!(fs::read(&second_target).unwrap(), b"second old");
        assert_eq!(fs::read(&requested).unwrap(), b"second old");
        assert!(
            fs::symlink_metadata(&requested)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(!temporary.exists());
        assert_eq!(directory_artifacts(&requested_parent), vec!["output.txt"]);
        assert_eq!(
            directory_artifacts(&resolved_parent),
            vec!["first.txt", "second.txt"]
        );
    }

    #[test]
    fn tty_is_line_buffered_and_redirected_stdout_is_block_buffered() {
        let tty_stdout = ScriptedStdout::new(None, usize::MAX);
        let tty_recording = tty_stdout.recording();
        let mut tty = OutputSession::prepare(&Config::default(), tty_stdout, true).unwrap();
        tty.write_chunk(b"ready\n").unwrap();
        assert_eq!(tty_recording.lock().unwrap().bytes, b"ready\n");
        tty.finish().unwrap();

        let redirected_stdout = ScriptedStdout::new(None, usize::MAX);
        let redirected_recording = redirected_stdout.recording();
        let mut redirected =
            OutputSession::prepare(&Config::default(), redirected_stdout, false).unwrap();
        redirected.write_chunk(b"held").unwrap();
        assert!(redirected_recording.lock().unwrap().bytes.is_empty());
        redirected.finish().unwrap();
        assert_eq!(redirected_recording.lock().unwrap().bytes, b"held");
    }

    #[test]
    fn final_stdout_broken_pipe_uses_the_same_target_rules() {
        let stdout = ScriptedStdout::new(
            Some(StdoutFailure::Flush(io::ErrorKind::BrokenPipe)),
            usize::MAX,
        );
        let recording = stdout.recording();
        let mut stdout_only = OutputSession::prepare(&Config::default(), stdout, false).unwrap();
        stdout_only.write_chunk(b"buffered").unwrap();
        let outcome = stdout_only.finish().unwrap();
        assert_eq!(outcome.control, StreamControl::StopSuccess);
        assert_eq!(
            recording.lock().unwrap().operations,
            vec![
                StdoutOperation::Write(b"buffered".to_vec()),
                StdoutOperation::Flush,
            ]
        );

        let root = tempdir().unwrap();
        let destination = root.path().join("report.txt");
        let config = file_output_config(&destination, false);
        let stdout = ScriptedStdout::new(
            Some(StdoutFailure::Flush(io::ErrorKind::BrokenPipe)),
            usize::MAX,
        );
        let mut dual = OutputSession::prepare(&config, stdout, false).unwrap();
        dual.write_chunk(b"complete").unwrap();
        let outcome = dual.finish().unwrap();
        assert_eq!(outcome.control, StreamControl::Continue);
        assert_eq!(fs::read(&destination).unwrap(), b"complete");
    }

    #[test]
    fn output_plan_selects_stdout_file_silent_and_buffering_modes() {
        assert_eq!(
            OutputPlan::default(),
            OutputPlan {
                write_stdout: true,
                file_path: None,
                stdout_buffer: BufferMode::Block,
            }
        );
        assert_eq!(
            OutputPlan::from_config(&Config::default(), true),
            OutputPlan {
                write_stdout: true,
                file_path: None,
                stdout_buffer: BufferMode::Line,
            }
        );

        let path = PathBuf::from("report.txt");
        let dual = file_output_config(&path, false);
        assert_eq!(
            OutputPlan::from_config(&dual, false),
            OutputPlan {
                write_stdout: true,
                file_path: Some(path.clone()),
                stdout_buffer: BufferMode::Block,
            }
        );

        let file_only = file_output_config(&path, true);
        assert_eq!(
            OutputPlan::from_config(&file_only, true),
            OutputPlan {
                write_stdout: false,
                file_path: Some(path),
                stdout_buffer: BufferMode::Line,
            }
        );

        let mut explicit_stdout = Config::default();
        explicit_stdout.output.output_path_explicit = true;
        assert_eq!(
            OutputPlan::from_config(&explicit_stdout, false),
            OutputPlan {
                write_stdout: true,
                file_path: None,
                stdout_buffer: BufferMode::Block,
            }
        );
    }

    #[test]
    fn file_only_session_never_touches_disabled_stdout() {
        let root = tempdir().unwrap();
        let destination = root.path().join("report.txt");
        let config = file_output_config(&destination, true);
        let stdout =
            ScriptedStdout::new(Some(StdoutFailure::Write(io::ErrorKind::Other)), usize::MAX);
        let recording = stdout.recording();
        let mut session = OutputSession::prepare(&config, stdout, true).unwrap();

        session.write_chunk(b"file only").unwrap();
        session.finish().unwrap();

        assert_eq!(fs::read(&destination).unwrap(), b"file only");
        assert!(recording.lock().unwrap().operations.is_empty());
    }

    #[test]
    fn normal_stdout_flush_error_discards_the_uncommitted_file() {
        let root = tempdir().unwrap();
        let destination = root.path().join("report.txt");
        fs::write(&destination, b"old report").unwrap();
        let config = file_output_config(&destination, false);
        let stdout =
            ScriptedStdout::new(Some(StdoutFailure::Flush(io::ErrorKind::Other)), usize::MAX);
        let recording = stdout.recording();
        let mut session = OutputSession::prepare(&config, stdout, false).unwrap();
        session.write_chunk(b"new report").unwrap();

        let error = session.finish().unwrap_err();

        assert!(matches!(error, OutputError::StdoutFailed { .. }));
        assert_eq!(fs::read(&destination).unwrap(), b"old report");
        assert_eq!(directory_artifacts(root.path()), vec!["report.txt"]);
        assert_eq!(
            recording.lock().unwrap().operations,
            vec![
                StdoutOperation::Write(b"new report".to_vec()),
                StdoutOperation::Flush,
            ]
        );
    }

    #[test]
    fn session_commit_faults_preserve_old_destination_and_clean_temp() {
        for failure in [
            ScriptedFailure::Flush,
            ScriptedFailure::UnwrapWriter,
            ScriptedFailure::SyncAll,
            ScriptedFailure::Persist,
        ] {
            let root = tempdir().unwrap();
            let destination = root.path().join("report.txt");
            fs::write(&destination, b"old report").unwrap();
            let config = file_output_config(&destination, true);
            let factory = ScriptedAtomicFileFactory::new(Some(failure), 3);
            let mut session =
                OutputSession::prepare_with_factory(&config, io::sink(), false, &factory).unwrap();
            session.write_chunk(b"new report").unwrap();

            let error = session.finish().unwrap_err();

            let temporary_path = factory.recording.borrow().temporary_path.clone().unwrap();
            assert_scripted_error_stage(error, failure, &destination, &temporary_path);
            assert_eq!(fs::read(&destination).unwrap(), b"old report");
            assert!(!temporary_path.exists());
            assert_eq!(directory_artifacts(root.path()), vec!["report.txt"]);
        }
    }

    #[test]
    fn file_commit_error_is_not_masked_by_broken_stdout() {
        let root = tempdir().unwrap();
        let destination = root.path().join("report.txt");
        fs::write(&destination, b"old report").unwrap();
        let config = file_output_config(&destination, false);
        let stdout = ScriptedStdout::new(
            Some(StdoutFailure::Flush(io::ErrorKind::BrokenPipe)),
            usize::MAX,
        );
        let recording = stdout.recording();
        let factory = ScriptedAtomicFileFactory::new(Some(ScriptedFailure::Persist), 3);
        let mut session =
            OutputSession::prepare_with_factory(&config, stdout, false, &factory).unwrap();

        assert_eq!(
            session.write_chunk(b"new report\n").unwrap(),
            StreamControl::Continue
        );
        let error = session.finish().unwrap_err();

        assert!(matches!(error, OutputError::PersistFailed { .. }));
        assert_eq!(fs::read(&destination).unwrap(), b"old report");
        assert_eq!(directory_artifacts(root.path()), vec!["report.txt"]);
        assert_eq!(
            recording.lock().unwrap().operations,
            vec![
                StdoutOperation::Write(b"new report\n".to_vec()),
                StdoutOperation::Flush,
            ]
        );
    }

    #[test]
    fn fanout_preserves_chunk_order_and_handles_partial_writes() {
        let root = tempdir().unwrap();
        let destination = root.path().join("report.txt");
        let config = file_output_config(&destination, false);
        let stdout = ScriptedStdout::new(None, 2);
        let stdout_recording = stdout.recording();
        let factory = ScriptedAtomicFileFactory::new(None, 2);
        let mut session =
            OutputSession::prepare_with_factory(&config, stdout, true, &factory).unwrap();

        for chunk in [b"one\n".as_slice(), b"two\n", b"three\n"] {
            assert_eq!(session.write_chunk(chunk).unwrap(), StreamControl::Continue);
        }
        session.finish().unwrap();

        let expected = b"one\ntwo\nthree\n";
        assert_eq!(stdout_recording.lock().unwrap().bytes, expected);
        assert_eq!(factory.recording.borrow().bytes, expected);
        assert_eq!(fs::read(&destination).unwrap(), expected);
        assert_eq!(directory_artifacts(root.path()), vec!["report.txt"]);
    }

    // ========================================================================
    // Format Inference Tests
    // ========================================================================

    #[test]
    fn should_infer_json_format_from_extension() {
        assert_eq!(
            infer_format(Path::new("output.json")),
            Some(OutputFormat::Json)
        );
        assert_eq!(
            infer_format(Path::new("OUTPUT.JSON")),
            Some(OutputFormat::Json)
        );
        assert_eq!(
            infer_format(Path::new("path/to/file.json")),
            Some(OutputFormat::Json)
        );
    }

    #[test]
    fn should_infer_yaml_format_from_extension() {
        assert_eq!(
            infer_format(Path::new("output.yaml")),
            Some(OutputFormat::Yaml)
        );
        assert_eq!(
            infer_format(Path::new("output.yml")),
            Some(OutputFormat::Yaml)
        );
        assert_eq!(
            infer_format(Path::new("OUTPUT.YML")),
            Some(OutputFormat::Yaml)
        );
    }

    #[test]
    fn should_infer_toml_format_from_extension() {
        assert_eq!(
            infer_format(Path::new("output.toml")),
            Some(OutputFormat::Toml)
        );
        assert_eq!(
            infer_format(Path::new("config.TOML")),
            Some(OutputFormat::Toml)
        );
    }

    #[test]
    fn should_infer_txt_format_from_extension() {
        assert_eq!(
            infer_format(Path::new("output.txt")),
            Some(OutputFormat::Txt)
        );
        assert_eq!(
            infer_format(Path::new("README.TXT")),
            Some(OutputFormat::Txt)
        );
    }

    #[test]
    fn should_return_none_for_unknown_extension() {
        assert_eq!(infer_format(Path::new("output.xyz")), None);
        assert_eq!(infer_format(Path::new("output")), None);
        assert_eq!(infer_format(Path::new(".hidden")), None);
        assert_eq!(infer_format(Path::new("file.doc")), None);
    }

    // ========================================================================
    // File Writing Tests
    // ========================================================================

    fn directory_artifacts(path: &Path) -> Vec<String> {
        let mut artifacts = fs::read_dir(path)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        artifacts.sort();
        artifacts
    }

    fn create_test_atomic_sink(
        factory: &dyn AtomicFileFactory,
        path: &Path,
    ) -> Result<Box<dyn AtomicFileSink>, OutputError> {
        let PreparedAtomicFile { sink, exclusions } = factory.prepare(path)?;
        drop(exclusions);
        Ok(sink)
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum AtomicStage {
        Write,
        Flush,
        UnwrapWriter,
        SyncAll,
        Persist,
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum ScriptedFailure {
        CreateTemp,
        Write,
        Flush,
        UnwrapWriter,
        SyncAll,
        Persist,
    }

    #[derive(Debug, Default)]
    struct AtomicRecording {
        stages: Vec<AtomicStage>,
        bytes: Vec<u8>,
        temporary_path: Option<PathBuf>,
    }

    struct ScriptedAtomicFileFactory {
        failure: Option<ScriptedFailure>,
        max_write: usize,
        recording: Rc<RefCell<AtomicRecording>>,
    }

    impl ScriptedAtomicFileFactory {
        fn new(failure: Option<ScriptedFailure>, max_write: usize) -> Self {
            Self {
                failure,
                max_write,
                recording: Rc::new(RefCell::new(AtomicRecording::default())),
            }
        }
    }

    impl AtomicFileFactory for ScriptedAtomicFileFactory {
        fn prepare(&self, requested: &Path) -> Result<PreparedAtomicFile, OutputError> {
            let target = path_identity::resolve_output_target(requested)?;
            let requested_path = target.requested_path.clone();
            let resolved_path = target.resolved_path.clone();
            let parent = resolved_path.parent().unwrap();
            if self.failure == Some(ScriptedFailure::CreateTemp) {
                return Err(OutputError::TempCreateFailed {
                    directory: parent.to_path_buf(),
                    source: io::Error::other("scripted temp creation failure"),
                });
            }

            fs::create_dir_all(parent).unwrap();
            let temporary = NamedTempFile::new_in(parent).unwrap();
            let temporary_path = temporary.path().to_path_buf();
            self.recording.borrow_mut().temporary_path = Some(temporary_path.clone());
            let temporary = ScriptedAtomicTemp {
                failure: self.failure,
                recording: Rc::clone(&self.recording),
                temporary,
            };
            let writer = ScriptedAtomicWriter {
                max_write: self.max_write,
                recording: Rc::clone(&self.recording),
                temporary,
            };

            let exclusions = ScanExclusions::new(target, &temporary_path).unwrap();
            Ok(PreparedAtomicFile {
                sink: Box::new(AtomicFile::new(
                    writer,
                    requested_path,
                    resolved_path,
                    temporary_path,
                )),
                exclusions,
            })
        }
    }

    struct ScriptedAtomicWriter {
        max_write: usize,
        recording: Rc<RefCell<AtomicRecording>>,
        temporary: ScriptedAtomicTemp,
    }

    fn scripted_stage_error(stage: ScriptedFailure) -> io::Error {
        io::Error::other(format!("scripted {stage:?} failure"))
    }

    impl Write for ScriptedAtomicWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.recording.borrow_mut().stages.push(AtomicStage::Write);
            if self.temporary.failure == Some(ScriptedFailure::Write)
                && !self.recording.borrow().bytes.is_empty()
            {
                return Err(scripted_stage_error(ScriptedFailure::Write));
            }

            let amount = bytes.len().min(self.max_write);
            self.temporary.temporary.write_all(&bytes[..amount])?;
            self.recording
                .borrow_mut()
                .bytes
                .extend_from_slice(&bytes[..amount]);
            Ok(amount)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.recording.borrow_mut().stages.push(AtomicStage::Flush);
            if self.temporary.failure == Some(ScriptedFailure::Flush) {
                return Err(scripted_stage_error(ScriptedFailure::Flush));
            }
            self.temporary.temporary.flush()
        }
    }

    impl AtomicFileWriter for ScriptedAtomicWriter {
        type Temporary = ScriptedAtomicTemp;

        fn into_temporary(self) -> Result<Self::Temporary, WriterUnwrapError<Self>> {
            self.recording
                .borrow_mut()
                .stages
                .push(AtomicStage::UnwrapWriter);
            if self.temporary.failure == Some(ScriptedFailure::UnwrapWriter) {
                return Err(WriterUnwrapError {
                    source: scripted_stage_error(ScriptedFailure::UnwrapWriter),
                    writer: self,
                });
            }
            Ok(self.temporary)
        }
    }

    struct ScriptedAtomicTemp {
        failure: Option<ScriptedFailure>,
        recording: Rc<RefCell<AtomicRecording>>,
        temporary: NamedTempFile,
    }

    impl AtomicTempFile for ScriptedAtomicTemp {
        fn sync_all(&self) -> io::Result<()> {
            self.recording
                .borrow_mut()
                .stages
                .push(AtomicStage::SyncAll);
            if self.failure == Some(ScriptedFailure::SyncAll) {
                return Err(scripted_stage_error(ScriptedFailure::SyncAll));
            }
            self.temporary.as_file().sync_all()
        }

        fn persist(self, final_path: &Path) -> Result<(), AtomicPersistError<Self>> {
            self.recording
                .borrow_mut()
                .stages
                .push(AtomicStage::Persist);
            if self.failure == Some(ScriptedFailure::Persist) {
                return Err(AtomicPersistError {
                    source: scripted_stage_error(ScriptedFailure::Persist),
                    temporary: self,
                });
            }

            let Self {
                failure,
                recording,
                temporary,
            } = self;
            NamedTempFile::persist(temporary, final_path)
                .map(drop)
                .map_err(|error| AtomicPersistError {
                    source: error.error,
                    temporary: Self {
                        failure,
                        recording,
                        temporary: error.file,
                    },
                })
        }
    }

    fn expected_stages(write_count: usize, failure: Option<ScriptedFailure>) -> Vec<AtomicStage> {
        let mut stages = vec![AtomicStage::Write; write_count];
        if failure == Some(ScriptedFailure::Write) {
            return stages;
        }
        for (commit_failure, stage) in [
            (ScriptedFailure::Flush, AtomicStage::Flush),
            (ScriptedFailure::UnwrapWriter, AtomicStage::UnwrapWriter),
            (ScriptedFailure::SyncAll, AtomicStage::SyncAll),
            (ScriptedFailure::Persist, AtomicStage::Persist),
        ] {
            stages.push(stage);
            if failure == Some(commit_failure) {
                break;
            }
        }
        stages
    }

    fn assert_scripted_error_stage(
        error: OutputError,
        failure: ScriptedFailure,
        final_path: &Path,
        temporary_path: &Path,
    ) {
        match (failure, error) {
            (ScriptedFailure::Write, OutputError::WriteFailed { path, .. })
            | (ScriptedFailure::Flush, OutputError::FlushFailed { path, .. })
            | (ScriptedFailure::UnwrapWriter, OutputError::WriterUnwrapFailed { path, .. })
            | (ScriptedFailure::SyncAll, OutputError::SyncFailed { path, .. }) => {
                assert_eq!(path, final_path)
            }
            (
                ScriptedFailure::Persist,
                OutputError::PersistFailed {
                    temporary_path: actual_temp,
                    final_path: actual_final,
                    ..
                },
            ) => {
                assert_eq!(actual_temp, temporary_path);
                assert_eq!(actual_final, final_path);
            }
            (expected, actual) => panic!("expected {expected:?} error, got {actual:?}"),
        }
    }

    #[test]
    fn output_session_uses_write_all_for_partial_file_writes() {
        let root = tempdir().unwrap();
        let final_path = root.path().join("report.txt");
        fs::write(&final_path, b"old report").unwrap();
        let config = file_output_config(&final_path, true);
        let factory = ScriptedAtomicFileFactory::new(None, 2);
        let mut session =
            OutputSession::prepare_with_factory(&config, io::sink(), false, &factory).unwrap();

        session.write_chunk(b"abcdef").unwrap();
        let committed = session.finish().unwrap().committed_path.unwrap();

        let recording = factory.recording.borrow();
        let temporary_path = recording.temporary_path.as_ref().unwrap();
        assert_eq!(committed, final_path);
        assert_eq!(recording.bytes, b"abcdef");
        assert_eq!(recording.stages, expected_stages(3, None));
        assert_eq!(fs::read(&final_path).unwrap(), b"abcdef");
        assert!(!temporary_path.exists());
        assert_eq!(directory_artifacts(root.path()), vec!["report.txt"]);
    }

    #[test]
    fn output_session_preserves_old_target_on_each_sink_failure() {
        for failure in [
            ScriptedFailure::Write,
            ScriptedFailure::Flush,
            ScriptedFailure::UnwrapWriter,
            ScriptedFailure::SyncAll,
            ScriptedFailure::Persist,
        ] {
            let root = tempdir().unwrap();
            let final_path = root.path().join("report.txt");
            fs::write(&final_path, b"old report").unwrap();
            let config = file_output_config(&final_path, true);
            let factory = ScriptedAtomicFileFactory::new(Some(failure), 3);
            let prepared =
                OutputSession::prepare_with_factory(&config, io::sink(), false, &factory).unwrap();

            let error = if failure == ScriptedFailure::Write {
                let mut session = prepared;
                session.write_chunk(b"new report").unwrap_err()
            } else {
                let mut session = prepared;
                session.write_chunk(b"new report").unwrap();
                session.finish().unwrap_err()
            };

            let recording = factory.recording.borrow();
            let temporary_path = recording.temporary_path.as_ref().unwrap();
            let write_count = if failure == ScriptedFailure::Write {
                2
            } else {
                4
            };
            assert_scripted_error_stage(error, failure, &final_path, temporary_path);
            assert_eq!(
                recording.stages,
                expected_stages(write_count, Some(failure)),
                "stage order for {failure:?}"
            );
            if failure == ScriptedFailure::Write {
                assert_eq!(recording.bytes, b"new");
            } else {
                assert_eq!(recording.bytes, b"new report");
            }
            assert_eq!(fs::read(&final_path).unwrap(), b"old report");
            assert!(!temporary_path.exists());
            assert_eq!(directory_artifacts(root.path()), vec!["report.txt"]);
        }
    }

    #[test]
    fn output_session_reports_temp_creation_without_touching_old_target() {
        let root = tempdir().unwrap();
        let final_path = root.path().join("report.txt");
        fs::write(&final_path, b"old report").unwrap();
        let config = file_output_config(&final_path, true);
        let factory = ScriptedAtomicFileFactory::new(Some(ScriptedFailure::CreateTemp), usize::MAX);

        let error = match OutputSession::prepare_with_factory(&config, io::sink(), false, &factory)
        {
            Ok(_) => panic!("temporary creation unexpectedly succeeded"),
            Err(error) => error,
        };

        match error {
            OutputError::TempCreateFailed { directory, .. } => {
                assert_eq!(directory, root.path())
            }
            other => panic!("expected TempCreateFailed, got {other:?}"),
        }
        assert!(factory.recording.borrow().temporary_path.is_none());
        assert_eq!(fs::read(&final_path).unwrap(), b"old report");
        assert_eq!(directory_artifacts(root.path()), vec!["report.txt"]);
    }

    #[test]
    fn atomic_factory_reports_parent_creation_failure_without_artifacts() {
        let root = tempdir().unwrap();
        let blocking_file = root.path().join("blocked");
        fs::write(&blocking_file, b"user data").unwrap();
        let final_path = blocking_file.join("report.txt");
        let factory = NamedTempFileFactory;

        let error = match create_test_atomic_sink(&factory, &final_path) {
            Ok(_) => panic!("parent creation unexpectedly succeeded"),
            Err(error) => error,
        };

        match error {
            OutputError::CreateParentFailed { path, .. } => assert_eq!(path, blocking_file),
            other => panic!("expected CreateParentFailed, got {other:?}"),
        }
        assert_eq!(fs::read(&blocking_file).unwrap(), b"user data");
        assert_eq!(directory_artifacts(root.path()), vec!["blocked"]);
    }

    #[test]
    fn atomic_sink_drop_without_commit_preserves_old_target() {
        let root = tempdir().unwrap();
        let final_path = root.path().join("report.txt");
        fs::write(&final_path, b"old report").unwrap();
        let factory = NamedTempFileFactory;
        let mut sink = create_test_atomic_sink(&factory, &final_path).unwrap();
        let temporary_path = sink.temp_path().to_path_buf();
        sink.write_all(b"uncommitted report").unwrap();
        assert!(temporary_path.exists());

        drop(sink);

        assert_eq!(fs::read(&final_path).unwrap(), b"old report");
        assert!(!temporary_path.exists());
        assert_eq!(directory_artifacts(root.path()), vec!["report.txt"]);
    }

    #[test]
    fn atomic_sink_recovers_temp_after_real_persist_failure() {
        let root = tempdir().unwrap();
        let final_path = root.path().join("existing-directory");
        fs::create_dir(&final_path).unwrap();
        fs::write(final_path.join("user.txt"), b"user data").unwrap();
        let factory = NamedTempFileFactory;
        let mut sink = create_test_atomic_sink(&factory, &final_path).unwrap();
        let temporary_path = sink.temp_path().to_path_buf();
        sink.write_all(b"new report").unwrap();

        let error = sink.commit().unwrap_err();

        match error {
            OutputError::PersistFailed {
                temporary_path: actual_temp,
                final_path: actual_final,
                ..
            } => {
                assert_eq!(actual_temp, temporary_path);
                assert_eq!(actual_final, final_path);
            }
            other => panic!("expected PersistFailed, got {other:?}"),
        }
        assert_eq!(fs::read(final_path.join("user.txt")).unwrap(), b"user data");
        assert!(!temporary_path.exists());
        assert_eq!(directory_artifacts(root.path()), vec!["existing-directory"]);
        assert_eq!(directory_artifacts(&final_path), vec!["user.txt"]);
    }

    #[test]
    fn atomic_sink_commits_through_an_existing_symlink() {
        let root = tempdir().unwrap();
        let requested_parent = root.path().join("requested");
        let resolved_parent = root.path().join("resolved");
        fs::create_dir(&requested_parent).unwrap();
        fs::create_dir(&resolved_parent).unwrap();
        let resolved_path = resolved_parent.join("real.txt");
        let requested_path = requested_parent.join("output.txt");
        fs::write(&resolved_path, b"old report").unwrap();
        if !create_output_symlink_or_skip(&resolved_path, &requested_path) {
            return;
        }
        let factory = NamedTempFileFactory;
        let mut sink = create_test_atomic_sink(&factory, &requested_path).unwrap();
        let temporary_path = sink.temp_path().to_path_buf();
        assert_eq!(
            sink.final_path(),
            std::path::absolute(&requested_path).unwrap()
        );
        assert_eq!(
            fs::canonicalize(temporary_path.parent().unwrap()).unwrap(),
            fs::canonicalize(&resolved_parent).unwrap()
        );
        sink.write_all(b"new report").unwrap();

        let committed_path = sink.commit().unwrap();

        assert_eq!(committed_path, fs::canonicalize(&resolved_path).unwrap());
        assert!(
            fs::symlink_metadata(&requested_path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read(&resolved_path).unwrap(), b"new report");
        assert_eq!(fs::read(&requested_path).unwrap(), b"new report");
        assert!(!temporary_path.exists());
        assert_eq!(directory_artifacts(&requested_parent), vec!["output.txt"]);
        assert_eq!(directory_artifacts(&resolved_parent), vec!["real.txt"]);
    }

    fn create_output_symlink_or_skip(target: &Path, link: &Path) -> bool {
        match std::os::windows::fs::symlink_file(target, link) {
            Ok(()) => true,
            Err(error)
                if error.kind() == io::ErrorKind::PermissionDenied
                    || error.raw_os_error() == Some(1314) =>
            {
                eprintln!(
                    "SKIP: creating a real file symlink requires a Windows privilege: {error}"
                );
                false
            }
            Err(error) => panic!("failed to create test file symlink: {error}"),
        }
    }

    #[test]
    fn atomic_sink_creates_a_missing_parent() {
        let root = tempdir().unwrap();
        let parent = root.path().join("missing").join("nested");
        let final_path = parent.join("report.txt");
        let factory = NamedTempFileFactory;

        let sink = create_test_atomic_sink(&factory, &final_path).unwrap();

        assert!(parent.is_dir());
        assert_eq!(sink.temp_path().parent(), Some(parent.as_path()));
        drop(sink);
        assert_eq!(directory_artifacts(&parent), Vec::<String>::new());
    }

    #[test]
    fn atomic_sink_commits_through_a_same_directory_temp() {
        let root = tempdir().unwrap();
        let final_path = root.path().join("report.txt");
        fs::write(&final_path, b"old report").unwrap();
        let factory = NamedTempFileFactory;
        let mut sink = create_test_atomic_sink(&factory, &final_path).unwrap();
        let temporary_path = sink.temp_path().to_path_buf();

        sink.write_all(b"new report").unwrap();
        let committed_path = sink.commit().unwrap();

        assert_eq!(temporary_path.parent(), committed_path.parent());
        assert_eq!(fs::read(&final_path).unwrap(), b"new report");
        assert!(!temporary_path.exists());
        assert_eq!(directory_artifacts(root.path()), vec!["report.txt"]);
    }

    // ========================================================================
    // Path Validation Tests
    // ========================================================================

    #[test]
    fn should_validate_normal_output_path() {
        assert!(validate_output_path(Path::new("output.txt")).is_ok());
        assert!(validate_output_path(Path::new("subdir/output.txt")).is_ok());
        assert!(validate_output_path(Path::new("a/b/c/d/output.json")).is_ok());
    }

    #[test]
    fn should_reject_existing_directory_as_output_path() {
        let dir = tempdir().expect("创建临时目录失败");

        let result = validate_output_path(dir.path());
        assert!(result.is_err());

        if let Err(OutputError::InvalidOutputPath { reason, .. }) = result {
            assert!(reason.contains("directory"));
        }
    }
}
