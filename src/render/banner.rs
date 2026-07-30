//! Strict Windows-native banner decoding and parsing.

#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::fs;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf, Prefix};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use local_encoding_ng::{Encoder, Encoding};
use wait_timeout::ChildExt;

use crate::error::{BannerProcessOperation, BannerProcessStream, RenderError};

const BANNER_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const BANNER_PROBE_ATTEMPTS: u8 = 3;
const MAX_PROBE_STDOUT_BYTES: usize = 256 * 1024;
const MAX_PROBE_STDERR_BYTES: usize = 64 * 1024;
const PROCESS_ERROR_PREVIEW_BYTES: usize = 64;
const SYSTEM_ROOT_VARIABLE: &str = "SystemRoot";

static NEXT_PROBE_ID: AtomicU64 = AtomicU64::new(0);

/// Windows `tree.com` banner information.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WinBanner {
    /// Volume-information line, preserved exactly after OEM decoding.
    pub volume_line: String,
    /// Volume-serial line, preserved exactly after OEM decoding.
    pub serial_line: String,
    /// Localized no-subfolder message, preserved exactly after OEM decoding.
    pub no_subfolder: String,
}

pub(crate) trait BannerProbeAdapter {
    fn candidate_exists(&mut self, path: &Path) -> io::Result<bool>;

    fn execute_tree(
        &mut self,
        executable: &Path,
        candidate: &Path,
        timeout: Duration,
    ) -> Result<ProbeOutput, RenderError>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProbeOutput {
    pub success: bool,
    pub exit_code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProbeCandidate {
    token: String,
    existence_path: PathBuf,
    invocation_path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProbeRoot {
    existence_root: PathBuf,
    invocation_root: PathBuf,
}

pub(crate) struct NativeBannerProbe<A, D> {
    adapter: A,
    decoder: D,
    system_root: Option<OsString>,
    timeout: Duration,
}

impl<A, D> NativeBannerProbe<A, D>
where
    A: BannerProbeAdapter,
    D: BannerDecoder,
{
    fn new(adapter: A, decoder: D, system_root: Option<OsString>, timeout: Duration) -> Self {
        Self {
            adapter,
            decoder,
            system_root,
            timeout,
        }
    }

    fn fetch(&mut self, root: &Path) -> Result<WinBanner, RenderError> {
        self.fetch_with_entropy(root, std::process::id(), fill_system_entropy)
    }

    fn fetch_with_entropy<F>(
        &mut self,
        root: &Path,
        pid: u32,
        mut fill_entropy: F,
    ) -> Result<WinBanner, RenderError>
    where
        F: FnMut(&mut [u8; 16]) -> Result<(), String>,
    {
        let executable = resolve_tree_executable(self.system_root.as_ref())?;
        let probe_root = prepare_probe_root(root)?;

        for _ in 0..BANNER_PROBE_ATTEMPTS {
            let mut nonce = [0_u8; 16];
            fill_entropy(&mut nonce)
                .map_err(|reason| RenderError::BannerProbeNonceFailed { reason })?;
            let counter = NEXT_PROBE_ID.fetch_add(1, Ordering::Relaxed);
            let token = format_probe_token(pid, counter, nonce);
            let candidate = ProbeCandidate {
                existence_path: probe_root.existence_root.join(&token),
                invocation_path: probe_root.invocation_root.join(&token),
                token,
            };

            let exists = self
                .adapter
                .candidate_exists(&candidate.existence_path)
                .map_err(|error| RenderError::BannerProbeCandidateCheckFailed {
                    candidate: candidate.existence_path.clone(),
                    reason: error.to_string(),
                    os_code: error.raw_os_error(),
                })?;
            if exists {
                continue;
            }

            let output =
                self.adapter
                    .execute_tree(&executable, &candidate.invocation_path, self.timeout)?;
            return validate_probe_output(output, &executable, &candidate.token, &self.decoder);
        }

        Err(RenderError::BannerProbeCollisionsExhausted {
            root: root.to_path_buf(),
            attempts: BANNER_PROBE_ATTEMPTS,
        })
    }
}

pub(crate) fn fetch_system_banner(root: &Path) -> Result<WinBanner, RenderError> {
    let system_root = std::env::var_os("SystemRoot");
    NativeBannerProbe::new(
        SystemBannerProbeAdapter,
        SystemOemDecoder,
        system_root,
        BANNER_PROBE_TIMEOUT,
    )
    .fetch(root)
}

struct SystemBannerProbeAdapter;

impl BannerProbeAdapter for SystemBannerProbeAdapter {
    fn candidate_exists(&mut self, path: &Path) -> io::Result<bool> {
        match fs::symlink_metadata(path) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    fn execute_tree(
        &mut self,
        executable: &Path,
        candidate: &Path,
        timeout: Duration,
    ) -> Result<ProbeOutput, RenderError> {
        let mut command = Command::new(executable);
        command
            .arg(candidate)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        run_command(command, executable, candidate, timeout)
    }
}

pub(crate) trait BannerDecoder: Send + Sync {
    fn encoding_name(&self) -> &str;
    fn decode(&self, bytes: &[u8]) -> io::Result<String>;
}

pub(crate) struct SystemOemDecoder;

const SYSTEM_OEM_ENCODING: &str = "Windows OEM (CP_OEMCP)";

impl BannerDecoder for SystemOemDecoder {
    fn encoding_name(&self) -> &str {
        SYSTEM_OEM_ENCODING
    }

    fn decode(&self, bytes: &[u8]) -> io::Result<String> {
        Encoding::OEM.to_string(bytes)
    }
}

pub(crate) fn decode_system_oem(bytes: &[u8]) -> Result<String, RenderError> {
    decode_with(&SystemOemDecoder, bytes)
}

pub(crate) fn decode_with(
    decoder: &dyn BannerDecoder,
    bytes: &[u8],
) -> Result<String, RenderError> {
    decoder
        .decode(bytes)
        .map_err(|error| RenderError::BannerDecodeFailed {
            encoding: decoder.encoding_name().to_string(),
            reason: error.to_string(),
            os_code: error.raw_os_error(),
        })
}

pub(crate) fn parse_tree_probe_output(
    decoded: &str,
    probe_token: &str,
) -> Result<WinBanner, RenderError> {
    validate_probe_token(probe_token)?;
    let lines = split_probe_lines(decoded)?;

    if lines.len() != 5 {
        let line = (lines.len() > 5).then_some(6);
        return Err(parse_error(
            "output",
            line,
            format!("expected five semantic lines, found {}", lines.len()),
        ));
    }

    for (index, field) in [
        "volume_line",
        "serial_line",
        "probe_path",
        "invalid_path",
        "no_subfolder",
    ]
    .into_iter()
    .enumerate()
    {
        if lines[index].trim().is_empty() {
            return Err(parse_error(
                field,
                Some(index + 1),
                "required field is empty or whitespace-only",
            ));
        }
    }

    for (index, field) in [(0, "volume_line"), (1, "serial_line"), (4, "no_subfolder")] {
        if count_ascii_case_insensitive(lines[index], probe_token) != 0 {
            return Err(parse_error(
                field,
                Some(index + 1),
                "probe token appears outside the two expected middle lines",
            ));
        }
    }

    let path_count = count_ascii_case_insensitive(lines[2], probe_token);
    if path_count != 1 {
        return Err(parse_error(
            "probe_path",
            Some(3),
            format!("expected the probe token exactly once, found {path_count}"),
        ));
    }
    if !is_absolute_probe_path(lines[2], probe_token) {
        return Err(parse_error(
            "probe_path",
            Some(3),
            "candidate echo is not an absolute Windows path ending in the probe component",
        ));
    }

    let invalid_count = count_ascii_case_insensitive(lines[3], probe_token);
    if invalid_count != 1 {
        return Err(parse_error(
            "invalid_path",
            Some(4),
            format!("expected the probe token exactly once, found {invalid_count}"),
        ));
    }
    if is_absolute_probe_path(lines[3], probe_token) {
        return Err(parse_error(
            "invalid_path",
            Some(4),
            "localized invalid-path line cannot be only the echoed candidate path",
        ));
    }

    Ok(WinBanner {
        volume_line: lines[0].to_string(),
        serial_line: lines[1].to_string(),
        no_subfolder: lines[4].to_string(),
    })
}

fn parse_error(field: &str, line: Option<usize>, reason: impl Into<String>) -> RenderError {
    RenderError::BannerParseFailed {
        field: field.to_string(),
        line,
        reason: reason.into(),
    }
}

fn validate_probe_token(probe_token: &str) -> Result<(), RenderError> {
    let bytes = probe_token.as_bytes();
    let valid = (24..=160).contains(&bytes.len())
        && probe_token.starts_with("__TREEPP_PROBE_")
        && probe_token.ends_with("__")
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'));
    if valid {
        Ok(())
    } else {
        Err(parse_error(
            "probe_path",
            None,
            "probe token is not one valid generated filename component",
        ))
    }
}

fn split_probe_lines(decoded: &str) -> Result<Vec<&str>, RenderError> {
    if let Some(index) = decoded.as_bytes().iter().position(|byte| *byte == 0) {
        return Err(parse_error(
            "output",
            Some(
                decoded.as_bytes()[..index]
                    .iter()
                    .filter(|byte| **byte == b'\n')
                    .count()
                    + 1,
            ),
            "decoded output contains NUL",
        ));
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Delimiter {
        Lf,
        CrLf,
    }

    let bytes = decoded.as_bytes();
    let mut lines = Vec::new();
    let mut delimiter = None;
    let mut start = 0;
    let mut index = 0;
    let mut physical_line = 1;

    while index < bytes.len() {
        let (found, width) = match bytes[index] {
            b'\n' => (Delimiter::Lf, 1),
            b'\r' if bytes.get(index + 1) == Some(&b'\n') => (Delimiter::CrLf, 2),
            b'\r' => {
                return Err(parse_error(
                    "output",
                    Some(physical_line),
                    "isolated carriage return is not a line delimiter",
                ));
            }
            _ => {
                index += 1;
                continue;
            }
        };

        if delimiter.is_some_and(|expected| expected != found) {
            return Err(parse_error(
                "output",
                None,
                "mixed LF and CRLF line endings",
            ));
        }
        delimiter = Some(found);
        lines.push(&decoded[start..index]);
        index += width;
        start = index;
        physical_line += 1;
    }
    lines.push(&decoded[start..]);

    let trailing_empty = lines
        .iter()
        .rev()
        .take_while(|line| line.is_empty())
        .count();
    let removable_delimiters = trailing_empty.min(lines.len().saturating_sub(5));
    if removable_delimiters > 2 {
        return Err(parse_error(
            "output",
            Some(6),
            "more than two trailing line delimiters",
        ));
    }
    lines.truncate(lines.len() - removable_delimiters);
    Ok(lines)
}

fn count_ascii_case_insensitive(haystack: &str, needle: &str) -> usize {
    haystack
        .as_bytes()
        .windows(needle.len())
        .filter(|window| window.eq_ignore_ascii_case(needle.as_bytes()))
        .count()
}

fn ascii_case_insensitive_position(haystack: &str, needle: &str) -> Option<usize> {
    haystack
        .as_bytes()
        .windows(needle.len())
        .position(|window| window.eq_ignore_ascii_case(needle.as_bytes()))
}

fn is_absolute_probe_path(candidate: &str, probe_token: &str) -> bool {
    let Some(token_index) = ascii_case_insensitive_position(candidate, probe_token) else {
        return false;
    };
    if token_index + probe_token.len() != candidate.len() || token_index == 0 {
        return false;
    }

    let prefix = &candidate[..token_index];
    if !prefix.ends_with(['\\', '/']) {
        return false;
    }
    let bytes = prefix.as_bytes();
    let drive_absolute = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/');
    let unc_absolute = if prefix.starts_with(r"\\") || prefix.starts_with("//") {
        let without_leading = &prefix[2..];
        let without_trailing = without_leading
            .strip_suffix(['\\', '/'])
            .unwrap_or(without_leading);
        let mut components = without_trailing
            .split(['\\', '/'])
            .filter(|component| !component.is_empty());
        matches!(
            (components.next(), components.next()),
            (Some(server), Some(share)) if server != "?" && !share.is_empty()
        )
    } else {
        false
    };
    drive_absolute || unc_absolute
}

fn decode_and_parse_with(
    decoder: &dyn BannerDecoder,
    bytes: &[u8],
    probe_token: &str,
) -> Result<WinBanner, RenderError> {
    let decoded = decode_with(decoder, bytes)?;
    parse_tree_probe_output(&decoded, probe_token)
}

fn fill_system_entropy(nonce: &mut [u8; 16]) -> Result<(), String> {
    getrandom::fill(nonce).map_err(|error| error.to_string())
}

fn format_probe_token(pid: u32, counter: u64, nonce: [u8; 16]) -> String {
    use std::fmt::Write;

    let mut token = format!("__TREEPP_PROBE_{pid:08X}_{counter:016X}_");
    for byte in nonce {
        write!(&mut token, "{byte:02X}").expect("writing to String cannot fail");
    }
    token.push_str("__");
    token
}

fn resolve_tree_executable(system_root: Option<&OsString>) -> Result<PathBuf, RenderError> {
    let value = system_root
        .cloned()
        .ok_or_else(|| RenderError::BannerProbeEnvironmentMissing {
            variable: SYSTEM_ROOT_VARIABLE.to_string(),
        })?;
    let path = PathBuf::from(&value);
    let mut components = path.components();
    let valid_prefix = matches!(
        components.next(),
        Some(Component::Prefix(prefix))
            if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
    );
    let has_root = matches!(components.next(), Some(Component::RootDir));
    let valid_tail = components.all(|component| matches!(component, Component::Normal(_)));
    if !path.is_absolute() || !valid_prefix || !has_root || !valid_tail {
        return Err(RenderError::BannerProbeEnvironmentInvalid {
            variable: SYSTEM_ROOT_VARIABLE.to_string(),
            value,
            reason: "expected an absolute Windows disk path".to_string(),
        });
    }
    Ok(path.join("System32").join("tree.com"))
}

fn prepare_probe_root(root: &Path) -> Result<ProbeRoot, RenderError> {
    let mut components = root.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return Err(unsupported_root(root));
    };
    let prefix_kind = prefix.kind();
    if !matches!(components.next(), Some(Component::RootDir)) {
        return Err(unsupported_root(root));
    }
    let tail: Vec<OsString> = components
        .map(|component| match component {
            Component::Normal(value) => Ok(value.to_os_string()),
            _ => Err(unsupported_root(root)),
        })
        .collect::<Result<_, _>>()?;

    let invocation_root = match prefix_kind {
        Prefix::Disk(_) | Prefix::UNC(_, _) => root.to_path_buf(),
        Prefix::VerbatimDisk(letter) => {
            let mut path = PathBuf::from(format!("{}:\\", char::from(letter)));
            for component in &tail {
                path.push(component);
            }
            path
        }
        Prefix::VerbatimUNC(server, share) => {
            let mut path = PathBuf::from(r"\\");
            path.push(server);
            path.push(share);
            for component in &tail {
                path.push(component);
            }
            path
        }
        _ => return Err(unsupported_root(root)),
    };

    Ok(ProbeRoot {
        existence_root: root.to_path_buf(),
        invocation_root,
    })
}

fn unsupported_root(root: &Path) -> RenderError {
    RenderError::BannerProbeRootUnsupported {
        root: root.to_path_buf(),
        reason: "root identity is not an absolute disk or UNC path".to_string(),
    }
}

fn validate_probe_output(
    output: ProbeOutput,
    executable: &Path,
    token: &str,
    decoder: &dyn BannerDecoder,
) -> Result<WinBanner, RenderError> {
    if output.stdout.len() > MAX_PROBE_STDOUT_BYTES {
        return Err(RenderError::BannerProcessOutputTooLarge {
            stream: BannerProcessStream::Stdout,
            limit_bytes: MAX_PROBE_STDOUT_BYTES,
        });
    }
    if output.stderr.len() > MAX_PROBE_STDERR_BYTES {
        return Err(RenderError::BannerProcessOutputTooLarge {
            stream: BannerProcessStream::Stderr,
            limit_bytes: MAX_PROBE_STDERR_BYTES,
        });
    }
    if !output.success {
        return Err(RenderError::BannerProcessExited {
            executable: executable.to_path_buf(),
            exit_code: output.exit_code,
            stderr_len: output.stderr.len(),
            stderr_prefix_hex: raw_hex_preview(&output.stderr),
        });
    }
    if !output.stderr.is_empty() {
        return Err(RenderError::BannerProcessUnexpectedStderr {
            executable: executable.to_path_buf(),
            stderr_len: output.stderr.len(),
            stderr_prefix_hex: raw_hex_preview(&output.stderr),
        });
    }
    decode_and_parse_with(decoder, &output.stdout, token)
}

fn raw_hex_preview(bytes: &[u8]) -> String {
    use std::fmt::Write;

    let mut preview = String::new();
    for (index, byte) in bytes
        .iter()
        .copied()
        .take(PROCESS_ERROR_PREVIEW_BYTES)
        .enumerate()
    {
        if index != 0 {
            preview.push(' ');
        }
        write!(&mut preview, "{byte:02X}").expect("writing to String cannot fail");
    }
    preview
}

#[derive(Debug)]
struct BoundedCapture {
    bytes: Vec<u8>,
    overflow: bool,
}

fn read_bounded<R: Read>(mut reader: R, limit: usize) -> io::Result<BoundedCapture> {
    let mut bytes = Vec::with_capacity(limit.min(8 * 1024));
    let mut overflow = false;
    let mut chunk = [0_u8; 8 * 1024];
    loop {
        let read = reader.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        let remaining = limit.saturating_sub(bytes.len());
        let retained = remaining.min(read);
        bytes.extend_from_slice(&chunk[..retained]);
        overflow |= retained < read;
    }
    Ok(BoundedCapture { bytes, overflow })
}

fn run_command(
    mut command: Command,
    executable: &Path,
    candidate: &Path,
    timeout: Duration,
) -> Result<ProbeOutput, RenderError> {
    let mut child = command
        .spawn()
        .map_err(|error| process_io_error(BannerProcessOperation::Spawn, executable, error))?;
    let stdout = child.stdout.take().ok_or_else(|| {
        process_stage_error(
            BannerProcessOperation::StartStdoutReader,
            executable,
            "spawned process did not expose a stdout pipe",
        )
    });
    let stderr = child.stderr.take().ok_or_else(|| {
        process_stage_error(
            BannerProcessOperation::StartStderrReader,
            executable,
            "spawned process did not expose a stderr pipe",
        )
    });

    let stdout = match stdout {
        Ok(stdout) => stdout,
        Err(error) => {
            return Err(cleanup_child(&mut child, executable).unwrap_or(error));
        }
    };
    let stderr = match stderr {
        Ok(stderr) => stderr,
        Err(error) => {
            drop(stdout);
            return Err(cleanup_child(&mut child, executable).unwrap_or(error));
        }
    };

    thread::scope(|scope| {
        let stdout_reader = match thread::Builder::new()
            .name("treepp-banner-stdout".to_string())
            .spawn_scoped(scope, move || {
                read_bounded(stdout, MAX_PROBE_STDOUT_BYTES).map_err(|error| {
                    process_io_error(BannerProcessOperation::ReadStdout, executable, error)
                })
            }) {
            Ok(handle) => handle,
            Err(error) => {
                drop(stderr);
                let cleanup = cleanup_child(&mut child, executable);
                return Err(cleanup.unwrap_or_else(|| {
                    process_io_error(BannerProcessOperation::StartStdoutReader, executable, error)
                }));
            }
        };

        let stderr_reader = match thread::Builder::new()
            .name("treepp-banner-stderr".to_string())
            .spawn_scoped(scope, move || {
                read_bounded(stderr, MAX_PROBE_STDERR_BYTES).map_err(|error| {
                    process_io_error(BannerProcessOperation::ReadStderr, executable, error)
                })
            }) {
            Ok(handle) => handle,
            Err(error) => {
                let cleanup = cleanup_child(&mut child, executable);
                let stdout_result = join_reader(
                    stdout_reader,
                    BannerProcessOperation::JoinStdout,
                    executable,
                );
                return Err(cleanup.or_else(|| stdout_result.err()).unwrap_or_else(|| {
                    process_io_error(BannerProcessOperation::StartStderrReader, executable, error)
                }));
            }
        };

        let (status, cleanup_error, wait_error, timed_out) = match child.wait_timeout(timeout) {
            Ok(Some(completed)) => (Some(completed), None, None, false),
            Ok(None) => {
                let cleanup = cleanup_child_with_status(&mut child, executable);
                (cleanup.status, cleanup.error, None, true)
            }
            Err(error) => {
                let wait_error = process_io_error(BannerProcessOperation::Wait, executable, error);
                let cleanup = cleanup_child_with_status(&mut child, executable);
                (cleanup.status, cleanup.error, Some(wait_error), false)
            }
        };

        let stdout_result = join_reader(
            stdout_reader,
            BannerProcessOperation::JoinStdout,
            executable,
        );
        let stderr_result = join_reader(
            stderr_reader,
            BannerProcessOperation::JoinStderr,
            executable,
        );

        if let Some(error) = cleanup_error {
            return Err(error);
        }
        if let Some(error) = wait_error {
            return Err(error);
        }
        let stdout = stdout_result?;
        let stderr = stderr_result?;
        if stdout.overflow {
            return Err(RenderError::BannerProcessOutputTooLarge {
                stream: BannerProcessStream::Stdout,
                limit_bytes: MAX_PROBE_STDOUT_BYTES,
            });
        }
        if stderr.overflow {
            return Err(RenderError::BannerProcessOutputTooLarge {
                stream: BannerProcessStream::Stderr,
                limit_bytes: MAX_PROBE_STDERR_BYTES,
            });
        }
        if timed_out {
            return Err(RenderError::BannerProcessTimedOut {
                executable: executable.to_path_buf(),
                candidate: candidate.to_path_buf(),
                timeout_ms: duration_millis(timeout),
            });
        }

        let status = status.expect("a completed process has an exit status");
        Ok(ProbeOutput {
            success: status.success(),
            exit_code: status.code(),
            stdout: stdout.bytes,
            stderr: stderr.bytes,
        })
    })
}

fn join_reader(
    reader: thread::ScopedJoinHandle<'_, Result<BoundedCapture, RenderError>>,
    operation: BannerProcessOperation,
    executable: &Path,
) -> Result<BoundedCapture, RenderError> {
    match reader.join() {
        Ok(result) => result,
        Err(_) => Err(process_stage_error(
            operation,
            executable,
            "reader thread panicked",
        )),
    }
}

struct CleanupResult {
    status: Option<ExitStatus>,
    error: Option<RenderError>,
}

fn cleanup_child_with_status(child: &mut Child, executable: &Path) -> CleanupResult {
    let kill_error = child
        .kill()
        .err()
        .map(|error| process_io_error(BannerProcessOperation::Kill, executable, error));
    let wait_result = child.wait();
    let status = wait_result.as_ref().ok().copied();
    let reap_error = wait_result
        .err()
        .map(|error| process_io_error(BannerProcessOperation::Reap, executable, error));
    CleanupResult {
        status,
        error: kill_error.or(reap_error),
    }
}

fn cleanup_child(child: &mut Child, executable: &Path) -> Option<RenderError> {
    cleanup_child_with_status(child, executable).error
}

fn process_io_error(
    operation: BannerProcessOperation,
    executable: &Path,
    error: io::Error,
) -> RenderError {
    RenderError::BannerProcessFailed {
        operation,
        executable: executable.to_path_buf(),
        reason: error.to_string(),
        os_code: error.raw_os_error(),
    }
}

fn process_stage_error(
    operation: BannerProcessOperation,
    executable: &Path,
    reason: impl Into<String>,
) -> RenderError {
    RenderError::BannerProcessFailed {
        operation,
        executable: executable.to_path_buf(),
        reason: reason.into(),
        os_code: None,
    }
}

fn duration_millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::ffi::OsString;
    use std::io::{self, Write};
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    use local_encoding_ng::Encoder;
    use local_encoding_ng::windows::EncoderCodePage;

    use super::*;

    const PROBE_TOKEN: &str = "__TREEPP_PROBE_4242_deadbeef__";
    const FIXED_NONCE: [u8; 16] = [0xAB; 16];

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum ProbeCall {
        Exists(PathBuf),
        Execute {
            executable: PathBuf,
            candidate: PathBuf,
            timeout: Duration,
        },
    }

    struct FakeAdapter {
        existence: VecDeque<io::Result<bool>>,
        output: Option<Result<ProbeOutput, RenderError>>,
        dynamic_success: bool,
        calls: Vec<ProbeCall>,
    }

    impl FakeAdapter {
        fn with_existence(values: impl IntoIterator<Item = bool>) -> Self {
            Self {
                existence: values.into_iter().map(Ok).collect(),
                output: None,
                dynamic_success: true,
                calls: Vec::new(),
            }
        }

        fn with_output(output: ProbeOutput) -> Self {
            Self {
                existence: VecDeque::from([Ok(false)]),
                output: Some(Ok(output)),
                dynamic_success: false,
                calls: Vec::new(),
            }
        }
    }

    impl BannerProbeAdapter for FakeAdapter {
        fn candidate_exists(&mut self, path: &Path) -> io::Result<bool> {
            self.calls.push(ProbeCall::Exists(path.to_path_buf()));
            self.existence
                .pop_front()
                .expect("fake existence queue exhausted")
        }

        fn execute_tree(
            &mut self,
            executable: &Path,
            candidate: &Path,
            timeout: Duration,
        ) -> Result<ProbeOutput, RenderError> {
            self.calls.push(ProbeCall::Execute {
                executable: executable.to_path_buf(),
                candidate: candidate.to_path_buf(),
                timeout,
            });
            if self.dynamic_success {
                Ok(valid_probe_output(candidate))
            } else {
                self.output
                    .take()
                    .expect("fake process output was already consumed")
            }
        }
    }

    fn valid_probe_output(candidate: &Path) -> ProbeOutput {
        let candidate = candidate
            .to_str()
            .expect("ASCII fixture candidate must be Unicode");
        let decoded = [
            "VOLUME  ".to_string(),
            "SERIAL".to_string(),
            candidate.to_string(),
            format!("localized failure: {candidate}"),
            "NO SUBFOLDERS ".to_string(),
        ]
        .join("\r\n")
            + "\r\n\r\n";
        ProbeOutput {
            success: true,
            exit_code: Some(0),
            stdout: decoded.into_bytes(),
            stderr: Vec::new(),
        }
    }

    fn fixed_entropy(nonce: &mut [u8; 16]) -> Result<(), String> {
        *nonce = FIXED_NONCE;
        Ok(())
    }

    fn test_probe<A: BannerProbeAdapter, D: BannerDecoder>(
        adapter: A,
        decoder: D,
    ) -> NativeBannerProbe<A, D> {
        NativeBannerProbe::new(
            adapter,
            decoder,
            Some(OsString::from(r"C:\Windows")),
            BANNER_PROBE_TIMEOUT,
        )
    }

    enum DecoderResult {
        Text(String),
        RawOsError(i32),
    }

    struct CountingDecoder {
        name: String,
        result: DecoderResult,
        calls: AtomicUsize,
        received: Mutex<Vec<Vec<u8>>>,
    }

    impl CountingDecoder {
        fn succeeds(name: &str, text: &str) -> Self {
            Self {
                name: name.to_string(),
                result: DecoderResult::Text(text.to_string()),
                calls: AtomicUsize::new(0),
                received: Mutex::new(Vec::new()),
            }
        }

        fn fails(name: &str, os_code: i32) -> Self {
            Self {
                name: name.to_string(),
                result: DecoderResult::RawOsError(os_code),
                calls: AtomicUsize::new(0),
                received: Mutex::new(Vec::new()),
            }
        }

        fn call_count(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }

        fn received(&self) -> Vec<Vec<u8>> {
            self.received.lock().expect("decoder record lock").clone()
        }
    }

    impl BannerDecoder for CountingDecoder {
        fn encoding_name(&self) -> &str {
            &self.name
        }

        fn decode(&self, bytes: &[u8]) -> io::Result<String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.received
                .lock()
                .expect("decoder record lock")
                .push(bytes.to_vec());
            match &self.result {
                DecoderResult::Text(text) => Ok(text.clone()),
                DecoderResult::RawOsError(code) => Err(io::Error::from_raw_os_error(*code)),
            }
        }
    }

    struct Utf8CountingDecoder {
        calls: AtomicUsize,
    }

    impl Utf8CountingDecoder {
        fn new() -> Self {
            Self {
                calls: AtomicUsize::new(0),
            }
        }

        fn call_count(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl BannerDecoder for Utf8CountingDecoder {
        fn encoding_name(&self) -> &str {
            "strict UTF-8 fixture"
        }

        fn decode(&self, bytes: &[u8]) -> io::Result<String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            String::from_utf8(bytes.to_vec())
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
        }
    }

    struct FixedCodePageDecoder {
        code_page: u32,
        label: String,
        calls: AtomicUsize,
    }

    impl FixedCodePageDecoder {
        fn new(code_page: u32) -> Self {
            Self {
                code_page,
                label: format!("Windows code page {code_page}"),
                calls: AtomicUsize::new(0),
            }
        }

        fn call_count(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl BannerDecoder for FixedCodePageDecoder {
        fn encoding_name(&self) -> &str {
            &self.label
        }

        fn decode(&self, bytes: &[u8]) -> io::Result<String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            EncoderCodePage(self.code_page).to_string(bytes)
        }
    }

    fn base_lines(token: &str) -> Vec<String> {
        vec![
            "Folder PATH listing for volume FIXTURE  ".to_string(),
            "Volume serial number is 12345678 ABCD:EF01".to_string(),
            format!(r"C:\fixtures\{token}"),
            format!(r"Invalid path - C:\fixtures\{token}"),
            "No subfolders exist ".to_string(),
        ]
    }

    fn fixture(lines: &[String], eol: &str, final_delimiters: usize) -> String {
        let mut output = lines.join(eol);
        for _ in 0..final_delimiters {
            output.push_str(eol);
        }
        output
    }

    fn assert_parse_error(
        result: Result<WinBanner, RenderError>,
        expected_field: &str,
        expected_line: Option<usize>,
    ) {
        match result {
            Err(RenderError::BannerParseFailed { field, line, .. }) => {
                assert_eq!(field, expected_field);
                assert_eq!(line, expected_line);
            }
            other => panic!("expected BannerParseFailed, got {other:?}"),
        }
    }

    #[test]
    fn banner_decoder_uses_system_oem_once_without_fallback() {
        assert_eq!(SystemOemDecoder.encoding_name(), "Windows OEM (CP_OEMCP)");
        assert_eq!(decode_system_oem(b"ASCII").unwrap(), "ASCII");

        let bytes = [0x93, 0xfa, 0x96, 0x7b];
        let success = CountingDecoder::succeeds("fixture CP932", "日本");
        assert_eq!(decode_with(&success, &bytes).unwrap(), "日本");
        assert_eq!(success.call_count(), 1);
        assert_eq!(success.received(), vec![bytes.to_vec()]);

        let failure = CountingDecoder::fails("fixture failing OEM", 1113);
        let error = decode_with(&failure, &bytes).unwrap_err();
        assert_eq!(failure.call_count(), 1);
        assert_eq!(failure.received(), vec![bytes.to_vec()]);
        match error {
            RenderError::BannerDecodeFailed {
                encoding,
                reason,
                os_code,
            } => {
                assert_eq!(encoding, "fixture failing OEM");
                assert_eq!(os_code, Some(1113));
                assert!(!reason.contains('\u{fffd}'));
            }
            other => panic!("expected BannerDecodeFailed, got {other:?}"),
        }
    }

    #[test]
    fn banner_decoder_fixed_code_pages_are_exact() {
        for (code_page, bytes, expected) in [
            (437, &[0x80, 0x81, 0x82][..], "Çüé"),
            (850, &[0x9b, 0x9d][..], "øØ"),
            (866, &[0x92, 0xa5, 0xe1, 0xe2][..], "Тест"),
            (932, &[0x93, 0xfa, 0x96, 0x7b][..], "日本"),
            (936, &[0xd6, 0xd0, 0xce, 0xc4][..], "中文"),
            (949, &[0xc7, 0xd1, 0xb1, 0xdb][..], "한글"),
            (950, &[0xa4, 0xa4, 0xa4, 0xe5][..], "中文"),
        ] {
            let decoder = FixedCodePageDecoder::new(code_page);
            assert_eq!(
                decode_with(&decoder, bytes).unwrap(),
                expected,
                "code page {code_page}"
            );
        }
    }

    #[test]
    fn banner_decoder_rejects_invalid_dbcs_without_replacement() {
        for (code_page, bytes) in [
            (932, &[0x82][..]),
            (932, &[0x82, 0x20][..]),
            (936, &[0x81][..]),
            (936, &[0x81, 0x20][..]),
            (949, &[0x81][..]),
            (949, &[0x81, 0x20][..]),
            (950, &[0x81][..]),
            (950, &[0x81, 0x20][..]),
        ] {
            let decoder = FixedCodePageDecoder::new(code_page);
            let error = decode_with(&decoder, bytes).expect_err("invalid DBCS must fail");
            assert_eq!(decoder.call_count(), 1, "code page {code_page}");
            match error {
                RenderError::BannerDecodeFailed {
                    encoding, reason, ..
                } => {
                    assert_eq!(encoding, format!("Windows code page {code_page}"));
                    assert!(!reason.contains('\u{fffd}'));
                }
                other => panic!("expected BannerDecodeFailed, got {other:?}"),
            }
        }
    }

    #[test]
    fn banner_parser_extracts_localized_dynamic_probe_exactly() {
        let uppercase_token = PROBE_TOKEN.to_ascii_uppercase();
        let english = vec![
            "Folder PATH listing for volume FIXTURE".to_string(),
            "Volume serial number is 12345678 ABCD:EF01".to_string(),
            format!(r"C:\fixtures\{uppercase_token}"),
            format!(r"Invalid path - C:\fixtures\{PROBE_TOKEN}"),
            "No subfolders exist".to_string(),
        ];
        assert_eq!(
            parse_tree_probe_output(&fixture(&english, "\r\n", 1), PROBE_TOKEN).unwrap(),
            WinBanner {
                volume_line: english[0].clone(),
                serial_line: english[1].clone(),
                no_subfolder: english[4].clone(),
            }
        );

        let localized = vec![
            "卷 工作目录清单".to_string(),
            "卷序列值为 89ABCDEF 0123:4567".to_string(),
            format!(r"\\server\share\本地 路径\{PROBE_TOKEN}"),
            format!(r"找不到指定路径：\\server\share\本地 路径\{uppercase_token}"),
            "没有子文件夹 ".to_string(),
        ];
        assert_eq!(
            parse_tree_probe_output(&fixture(&localized, "\n", 0), PROBE_TOKEN).unwrap(),
            WinBanner {
                volume_line: localized[0].clone(),
                serial_line: localized[1].clone(),
                no_subfolder: localized[4].clone(),
            }
        );
    }

    #[test]
    fn banner_parser_preserves_leading_and_trailing_whitespace() {
        let lines = vec![
            "  VOLUME  ".to_string(),
            "\tSERIAL\t ".to_string(),
            format!(r"C:\fixtures\{PROBE_TOKEN}"),
            format!(r" failure C:\fixtures\{PROBE_TOKEN} "),
            "  NO SUBFOLDERS  ".to_string(),
        ];
        let banner = parse_tree_probe_output(&fixture(&lines, "\r\n", 1), PROBE_TOKEN).unwrap();
        assert_eq!(banner.volume_line, "  VOLUME  ");
        assert_eq!(banner.serial_line, "\tSERIAL\t ");
        assert_eq!(banner.no_subfolder, "  NO SUBFOLDERS  ");

        for replacement in ["", " \t "] {
            for (index, field) in [
                (0, "volume_line"),
                (1, "serial_line"),
                (2, "probe_path"),
                (3, "invalid_path"),
                (4, "no_subfolder"),
            ] {
                let mut malformed = base_lines(PROBE_TOKEN);
                malformed[index] = replacement.to_string();
                assert_parse_error(
                    parse_tree_probe_output(&fixture(&malformed, "\n", 0), PROBE_TOKEN),
                    field,
                    Some(index + 1),
                );
            }
        }
    }

    #[test]
    fn banner_parser_accepts_crlf_and_lf_without_mutating_fields() {
        let lines = base_lines(PROBE_TOKEN);
        let expected = WinBanner {
            volume_line: lines[0].clone(),
            serial_line: lines[1].clone(),
            no_subfolder: lines[4].clone(),
        };
        for eol in ["\n", "\r\n"] {
            for final_delimiters in [0, 1, 2] {
                assert_eq!(
                    parse_tree_probe_output(&fixture(&lines, eol, final_delimiters), PROBE_TOKEN)
                        .unwrap(),
                    expected
                );
            }
        }

        let isolated = fixture(&lines, "\n", 0).replacen("serial", "ser\rial", 1);
        assert_parse_error(
            parse_tree_probe_output(&isolated, PROBE_TOKEN),
            "output",
            Some(2),
        );
        let mixed = fixture(&lines, "\r\n", 1).replacen("\r\n", "\n", 1);
        assert_parse_error(parse_tree_probe_output(&mixed, PROBE_TOKEN), "output", None);
        for eol in ["\n", "\r\n"] {
            assert_parse_error(
                parse_tree_probe_output(&fixture(&lines, eol, 3), PROBE_TOKEN),
                "output",
                Some(6),
            );
        }
    }

    #[test]
    fn banner_parser_accepts_native_blank_postlude_and_preserves_trailing_space() {
        let lines = base_lines(PROBE_TOKEN);
        let banner = parse_tree_probe_output(&fixture(&lines, "\r\n", 2), PROBE_TOKEN).unwrap();

        assert_eq!(banner.no_subfolder, "No subfolders exist ");
    }

    #[test]
    fn probe_token_with_fixed_entropy_is_exact() {
        let token = format_probe_token(0x1234, 7, [0xAB; 16]);

        assert_eq!(
            token,
            "__TREEPP_PROBE_00001234_0000000000000007_ABABABABABABABABABABABABABABABAB__"
        );
        assert_eq!(token.len(), 75);
        assert!(token.is_ascii());
        assert_eq!(Path::new(&token).components().count(), 1);
        validate_probe_token(&token).unwrap();
    }

    #[test]
    fn probe_entropy_failure_is_typed_without_fallback() {
        let mut probe = test_probe(FakeAdapter::with_existence([]), Utf8CountingDecoder::new());

        let error = probe
            .fetch_with_entropy(Path::new(r"C:\root"), 0x1234, |_| {
                Err("fixture entropy failure".to_string())
            })
            .unwrap_err();

        assert_eq!(
            error,
            RenderError::BannerProbeNonceFailed {
                reason: "fixture entropy failure".to_string(),
            }
        );
        assert!(probe.adapter.calls.is_empty());
        assert_eq!(probe.decoder.call_count(), 0);
    }

    #[test]
    fn probe_candidates_preserve_drive_mapped_unc_and_verbatim_identity() {
        let token = format_probe_token(0x1234, 7, FIXED_NONCE);
        for (root, existence, invocation) in [
            (r"C:\", format!(r"C:\{token}"), format!(r"C:\{token}")),
            (
                r"D:\project",
                format!(r"D:\project\{token}"),
                format!(r"D:\project\{token}"),
            ),
            (
                r"Z:\mapped\project",
                format!(r"Z:\mapped\project\{token}"),
                format!(r"Z:\mapped\project\{token}"),
            ),
            (
                r"\\server\share",
                format!(r"\\server\share\{token}"),
                format!(r"\\server\share\{token}"),
            ),
            (
                r"\\server\share\project",
                format!(r"\\server\share\project\{token}"),
                format!(r"\\server\share\project\{token}"),
            ),
            (
                r"\\?\C:\long\root",
                format!(r"\\?\C:\long\root\{token}"),
                format!(r"C:\long\root\{token}"),
            ),
            (
                r"\\?\UNC\server\share\long\root",
                format!(r"\\?\UNC\server\share\long\root\{token}"),
                format!(r"\\server\share\long\root\{token}"),
            ),
        ] {
            let prepared = prepare_probe_root(Path::new(root)).unwrap();
            let candidate = ProbeCandidate {
                token: token.clone(),
                existence_path: prepared.existence_root.join(&token),
                invocation_path: prepared.invocation_root.join(&token),
            };
            assert_eq!(candidate.existence_path, PathBuf::from(existence), "{root}");
            assert_eq!(
                candidate.invocation_path,
                PathBuf::from(invocation),
                "{root}"
            );
            assert_eq!(
                candidate.existence_path.file_name(),
                candidate.invocation_path.file_name(),
                "{root}"
            );
        }
    }

    #[test]
    fn probe_rejects_unsupported_roots_without_fallback() {
        for root in [
            r"relative\root",
            r"C:drive-relative",
            r"\rooted-without-drive",
            r"\\.\C:\device",
            r"\\?\GLOBALROOT\Device\HarddiskVolume1",
        ] {
            let mut probe = test_probe(FakeAdapter::with_existence([]), Utf8CountingDecoder::new());
            let error = probe
                .fetch_with_entropy(Path::new(root), 0x1234, fixed_entropy)
                .unwrap_err();
            assert!(matches!(
                error,
                RenderError::BannerProbeRootUnsupported {
                    root: ref rejected,
                    ..
                } if rejected == Path::new(root)
            ));
            assert!(probe.adapter.calls.is_empty(), "{root}");
        }
    }

    #[test]
    fn probe_first_absent_candidate_executes_exactly_once() {
        let mut probe = test_probe(
            FakeAdapter::with_existence([false]),
            Utf8CountingDecoder::new(),
        );

        let banner = probe
            .fetch_with_entropy(Path::new(r"D:\fixture root"), 0x1234, fixed_entropy)
            .unwrap();

        assert_eq!(
            banner,
            WinBanner {
                volume_line: "VOLUME  ".to_string(),
                serial_line: "SERIAL".to_string(),
                no_subfolder: "NO SUBFOLDERS ".to_string(),
            }
        );
        assert_eq!(probe.adapter.calls.len(), 2);
        let ProbeCall::Exists(existence) = &probe.adapter.calls[0] else {
            panic!("first call must check candidate");
        };
        let ProbeCall::Execute {
            executable,
            candidate,
            timeout,
        } = &probe.adapter.calls[1]
        else {
            panic!("second call must execute native process");
        };
        assert_eq!(executable, Path::new(r"C:\Windows\System32\tree.com"));
        assert_eq!(candidate, existence);
        assert_eq!(*timeout, Duration::from_secs(5));
        assert_eq!(probe.decoder.call_count(), 1);
    }

    #[test]
    fn probe_two_collisions_then_executes_third_candidate() {
        let mut probe = test_probe(
            FakeAdapter::with_existence([true, true, false]),
            Utf8CountingDecoder::new(),
        );

        probe
            .fetch_with_entropy(Path::new(r"C:\root"), 0x1234, fixed_entropy)
            .unwrap();

        assert_eq!(probe.adapter.calls.len(), 4);
        let checked: Vec<_> = probe.adapter.calls[..3]
            .iter()
            .map(|call| match call {
                ProbeCall::Exists(path) => path.clone(),
                ProbeCall::Execute { .. } => panic!("first three calls must be checks"),
            })
            .collect();
        assert_ne!(checked[0], checked[1]);
        assert_ne!(checked[1], checked[2]);
        assert_ne!(checked[0], checked[2]);
        assert!(matches!(
            &probe.adapter.calls[3],
            ProbeCall::Execute { candidate, .. } if candidate == &checked[2]
        ));
    }

    #[test]
    fn probe_three_collisions_fail_without_process_execution() {
        let mut probe = test_probe(
            FakeAdapter::with_existence([true, true, true]),
            Utf8CountingDecoder::new(),
        );

        let error = probe
            .fetch_with_entropy(Path::new(r"C:\root"), 0x1234, fixed_entropy)
            .unwrap_err();

        assert_eq!(
            error,
            RenderError::BannerProbeCollisionsExhausted {
                root: PathBuf::from(r"C:\root"),
                attempts: 3,
            }
        );
        assert_eq!(probe.adapter.calls.len(), 3);
        assert!(
            probe
                .adapter
                .calls
                .iter()
                .all(|call| matches!(call, ProbeCall::Exists(_)))
        );
        assert_eq!(probe.decoder.call_count(), 0);
    }

    #[test]
    fn probe_existence_error_is_typed_and_does_not_execute() {
        let mut adapter = FakeAdapter::with_existence([]);
        adapter
            .existence
            .push_back(Err(io::Error::from_raw_os_error(5)));
        let mut probe = test_probe(adapter, Utf8CountingDecoder::new());

        let error = probe
            .fetch_with_entropy(Path::new(r"C:\root"), 0x1234, fixed_entropy)
            .unwrap_err();

        match error {
            RenderError::BannerProbeCandidateCheckFailed {
                candidate,
                os_code,
                reason,
            } => {
                assert_eq!(candidate.parent(), Some(Path::new(r"C:\root")));
                assert_eq!(os_code, Some(5));
                assert!(!reason.is_empty());
            }
            other => panic!("expected candidate check failure, got {other:?}"),
        }
        assert_eq!(probe.adapter.calls.len(), 1);
        assert!(matches!(probe.adapter.calls[0], ProbeCall::Exists(_)));
    }

    #[test]
    fn probe_missing_or_invalid_system_root_never_executes() {
        let mut missing = NativeBannerProbe::new(
            FakeAdapter::with_existence([]),
            Utf8CountingDecoder::new(),
            None,
            BANNER_PROBE_TIMEOUT,
        );
        assert_eq!(
            missing
                .fetch_with_entropy(Path::new(r"C:\root"), 0x1234, fixed_entropy)
                .unwrap_err(),
            RenderError::BannerProbeEnvironmentMissing {
                variable: "SystemRoot".to_string(),
            }
        );
        assert!(missing.adapter.calls.is_empty());

        for value in [
            OsString::from("relative"),
            OsString::from(r"\Windows"),
            OsString::from(r"\\server\share\Windows"),
        ] {
            let mut invalid = NativeBannerProbe::new(
                FakeAdapter::with_existence([]),
                Utf8CountingDecoder::new(),
                Some(value.clone()),
                BANNER_PROBE_TIMEOUT,
            );
            let error = invalid
                .fetch_with_entropy(Path::new(r"C:\root"), 0x1234, fixed_entropy)
                .unwrap_err();
            assert!(matches!(
                error,
                RenderError::BannerProbeEnvironmentInvalid {
                    variable,
                    value: rejected,
                    ..
                } if variable == "SystemRoot" && rejected == value
            ));
            assert!(invalid.adapter.calls.is_empty());
        }
    }

    #[test]
    fn probe_expected_invalid_path_success_decodes_and_parses_once() {
        let mut probe = test_probe(
            FakeAdapter::with_existence([false]),
            Utf8CountingDecoder::new(),
        );

        let banner = probe
            .fetch_with_entropy(Path::new(r"C:\root"), 0x1234, fixed_entropy)
            .unwrap();

        assert_eq!(probe.decoder.call_count(), 1);
        assert_eq!(banner.volume_line, "VOLUME  ");
        assert_eq!(banner.serial_line, "SERIAL");
        assert_eq!(banner.no_subfolder, "NO SUBFOLDERS ");
        assert_eq!(
            probe
                .adapter
                .calls
                .iter()
                .filter(|call| matches!(call, ProbeCall::Execute { .. }))
                .count(),
            1
        );
    }

    #[test]
    fn probe_nonzero_exit_is_typed_before_decode() {
        let output = ProbeOutput {
            success: false,
            exit_code: Some(7),
            stdout: b"ignored".to_vec(),
            stderr: vec![0x00, 0x7F, 0x80, 0xFF],
        };
        let mut probe = test_probe(FakeAdapter::with_output(output), Utf8CountingDecoder::new());

        let error = probe
            .fetch_with_entropy(Path::new(r"C:\root"), 0x1234, fixed_entropy)
            .unwrap_err();

        assert_eq!(
            error,
            RenderError::BannerProcessExited {
                executable: PathBuf::from(r"C:\Windows\System32\tree.com"),
                exit_code: Some(7),
                stderr_len: 4,
                stderr_prefix_hex: "00 7F 80 FF".to_string(),
            }
        );
        assert_eq!(probe.decoder.call_count(), 0);
    }

    #[test]
    fn probe_unexpected_stderr_is_typed_before_decode() {
        let output = ProbeOutput {
            success: true,
            exit_code: Some(0),
            stdout: b"ignored".to_vec(),
            stderr: vec![0xE9],
        };
        let mut probe = test_probe(FakeAdapter::with_output(output), Utf8CountingDecoder::new());

        let error = probe
            .fetch_with_entropy(Path::new(r"C:\root"), 0x1234, fixed_entropy)
            .unwrap_err();

        assert_eq!(
            error,
            RenderError::BannerProcessUnexpectedStderr {
                executable: PathBuf::from(r"C:\Windows\System32\tree.com"),
                stderr_len: 1,
                stderr_prefix_hex: "E9".to_string(),
            }
        );
        assert_eq!(probe.decoder.call_count(), 0);
    }

    #[test]
    fn probe_invalid_oem_and_malformed_text_preserve_task_two_errors() {
        let output = ProbeOutput {
            success: true,
            exit_code: Some(0),
            stdout: vec![0x81],
            stderr: Vec::new(),
        };
        let mut decode_failure = test_probe(
            FakeAdapter::with_output(output.clone()),
            CountingDecoder::fails("fixture OEM", 1113),
        );
        let error = decode_failure
            .fetch_with_entropy(Path::new(r"C:\root"), 0x1234, fixed_entropy)
            .unwrap_err();
        assert!(matches!(error, RenderError::BannerDecodeFailed { .. }));
        assert_eq!(decode_failure.decoder.call_count(), 1);

        let mut parse_failure = test_probe(
            FakeAdapter::with_output(output),
            CountingDecoder::succeeds("fixture OEM", "malformed"),
        );
        let error = parse_failure
            .fetch_with_entropy(Path::new(r"C:\root"), 0x1234, fixed_entropy)
            .unwrap_err();
        assert!(matches!(error, RenderError::BannerParseFailed { .. }));
        assert_eq!(parse_failure.decoder.call_count(), 1);
    }

    #[test]
    fn probe_defensively_rejects_oversized_fake_output() {
        let exact_stdout = ProbeOutput {
            success: true,
            exit_code: Some(0),
            stdout: vec![b'A'; MAX_PROBE_STDOUT_BYTES],
            stderr: Vec::new(),
        };
        let mut exact = test_probe(
            FakeAdapter::with_output(exact_stdout),
            Utf8CountingDecoder::new(),
        );
        assert!(matches!(
            exact
                .fetch_with_entropy(Path::new(r"C:\root"), 0x1234, fixed_entropy)
                .unwrap_err(),
            RenderError::BannerParseFailed { .. }
        ));
        assert_eq!(exact.decoder.call_count(), 1);

        for (stdout_len, stderr_len, stream, limit) in [
            (
                MAX_PROBE_STDOUT_BYTES + 1,
                0,
                BannerProcessStream::Stdout,
                MAX_PROBE_STDOUT_BYTES,
            ),
            (
                0,
                MAX_PROBE_STDERR_BYTES + 1,
                BannerProcessStream::Stderr,
                MAX_PROBE_STDERR_BYTES,
            ),
        ] {
            let output = ProbeOutput {
                success: true,
                exit_code: Some(0),
                stdout: vec![0; stdout_len],
                stderr: vec![0; stderr_len],
            };
            let mut probe =
                test_probe(FakeAdapter::with_output(output), Utf8CountingDecoder::new());
            assert_eq!(
                probe
                    .fetch_with_entropy(Path::new(r"C:\root"), 0x1234, fixed_entropy)
                    .unwrap_err(),
                RenderError::BannerProcessOutputTooLarge {
                    stream,
                    limit_bytes: limit,
                }
            );
            assert_eq!(probe.decoder.call_count(), 0);
        }
    }

    #[test]
    fn banner_parser_rejects_malformed_probe_shapes() {
        assert_parse_error(parse_tree_probe_output("", PROBE_TOKEN), "output", None);

        let valid = base_lines(PROBE_TOKEN);
        for missing in 0..valid.len() {
            let mut malformed = valid.clone();
            malformed.remove(missing);
            assert_parse_error(
                parse_tree_probe_output(&fixture(&malformed, "\n", 0), PROBE_TOKEN),
                "output",
                None,
            );
        }

        let mut absent_path_token = valid.clone();
        absent_path_token[2] = r"C:\fixtures\other".to_string();
        assert_parse_error(
            parse_tree_probe_output(&fixture(&absent_path_token, "\n", 0), PROBE_TOKEN),
            "probe_path",
            Some(3),
        );

        let mut absent_error_token = valid.clone();
        absent_error_token[3] = "localized failure".to_string();
        assert_parse_error(
            parse_tree_probe_output(&fixture(&absent_error_token, "\n", 0), PROBE_TOKEN),
            "invalid_path",
            Some(4),
        );

        for invalid_echo in [
            PROBE_TOKEN.to_string(),
            format!(r"C:{PROBE_TOKEN}"),
            format!(r"\\server\{PROBE_TOKEN}"),
            format!(r"localized C:\fixtures\{PROBE_TOKEN}"),
        ] {
            let mut malformed = valid.clone();
            malformed[2] = invalid_echo;
            assert_parse_error(
                parse_tree_probe_output(&fixture(&malformed, "\n", 0), PROBE_TOKEN),
                "probe_path",
                Some(3),
            );
        }

        for (index, field) in [(0, "volume_line"), (1, "serial_line"), (4, "no_subfolder")] {
            let mut outside = valid.clone();
            outside[index].push_str(PROBE_TOKEN);
            assert_parse_error(
                parse_tree_probe_output(&fixture(&outside, "\n", 0), PROBE_TOKEN),
                field,
                Some(index + 1),
            );
        }

        for extra in [
            "arbitrary extra output".to_string(),
            format!("extra {PROBE_TOKEN}"),
        ] {
            let mut malformed = valid.clone();
            malformed.push(extra);
            assert_parse_error(
                parse_tree_probe_output(&fixture(&malformed, "\n", 0), PROBE_TOKEN),
                "output",
                Some(6),
            );
        }

        for (index, field) in [(2, "probe_path"), (3, "invalid_path")] {
            let mut duplicate = valid.clone();
            duplicate[index].push_str(PROBE_TOKEN);
            assert_parse_error(
                parse_tree_probe_output(&fixture(&duplicate, "\n", 0), PROBE_TOKEN),
                field,
                Some(index + 1),
            );
        }

        let mut reversed = valid.clone();
        reversed.swap(2, 3);
        assert_parse_error(
            parse_tree_probe_output(&fixture(&reversed, "\n", 0), PROBE_TOKEN),
            "probe_path",
            Some(3),
        );

        let mut duplicate_middle = valid.clone();
        duplicate_middle[3] = duplicate_middle[2].clone();
        assert_parse_error(
            parse_tree_probe_output(&fixture(&duplicate_middle, "\n", 0), PROBE_TOKEN),
            "invalid_path",
            Some(4),
        );

        let mut nul = valid.clone();
        nul[1].push('\0');
        assert_parse_error(
            parse_tree_probe_output(&fixture(&nul, "\n", 0), PROBE_TOKEN),
            "output",
            Some(2),
        );

        for token in [
            "",
            "__TREEPP_PROBE__",
            "__TREEPP_PROBE_bad/slash__",
            "__treepp_probe_4242_deadbeef__",
        ] {
            assert_parse_error(
                parse_tree_probe_output(&fixture(&valid, "\n", 0), token),
                "probe_path",
                None,
            );
        }
        let too_long = format!("__TREEPP_PROBE_{}__", "A".repeat(150));
        assert_parse_error(
            parse_tree_probe_output(&fixture(&valid, "\n", 0), &too_long),
            "probe_path",
            None,
        );

        for token in [
            format!("__TREEPP_PROBE_{}__", "A".repeat(7)),
            format!("__TREEPP_PROBE_{}__", "A".repeat(143)),
        ] {
            let lines = base_lines(&token);
            parse_tree_probe_output(&fixture(&lines, "\n", 0), &token)
                .expect("boundary-length token must be valid");
        }

        assert_parse_error(
            parse_tree_probe_output(
                &format!("{}\nunexpected", fixture(&valid, "\n", 1)),
                PROBE_TOKEN,
            ),
            "output",
            Some(6),
        );
    }

    #[test]
    fn banner_decode_and_parse_errors_are_typed() {
        let failure = CountingDecoder::fails("fixture decoder", 1113);
        let error = decode_and_parse_with(&failure, b"ignored", PROBE_TOKEN).unwrap_err();
        assert!(matches!(error, RenderError::BannerDecodeFailed { .. }));
        assert_eq!(failure.call_count(), 1);

        let malformed = CountingDecoder::succeeds("fixture decoder", "not a probe");
        let error = decode_and_parse_with(&malformed, b"malformed", PROBE_TOKEN).unwrap_err();
        assert!(matches!(error, RenderError::BannerParseFailed { .. }));
        assert_eq!(malformed.call_count(), 1);

        let empty = CountingDecoder::succeeds("fixture decoder", "");
        let error = decode_and_parse_with(&empty, b"", PROBE_TOKEN).unwrap_err();
        assert!(matches!(error, RenderError::BannerParseFailed { .. }));
        assert_eq!(empty.call_count(), 1);

        let lines = base_lines(PROBE_TOKEN);
        let decoded = fixture(&lines, "\r\n", 1);
        let valid = CountingDecoder::succeeds("fixture decoder", &decoded);
        let banner = decode_and_parse_with(&valid, b"valid", PROBE_TOKEN).unwrap();
        assert_eq!(valid.call_count(), 1);
        assert_eq!(
            banner,
            WinBanner {
                volume_line: lines[0].clone(),
                serial_line: lines[1].clone(),
                no_subfolder: lines[4].clone(),
            }
        );
    }

    const CHILD_SENTINEL: &str = "__TREEPP_PROBE_CHILD_SENTINEL__";
    const CAPTURE_STDOUT: &[u8] = b"\0TREEPP-STDOUT-\x7F\x80\xFF";
    const CAPTURE_STDERR: &[u8] = b"\0TREEPP-STDERR-\x7F\x80\xFF";

    fn helper_command(test_name: &str) -> Command {
        let executable = std::env::current_exe().expect("current test executable");
        let mut command = Command::new(executable);
        command
            .arg(test_name)
            .arg("--exact")
            .arg("--ignored")
            .arg("--nocapture")
            .arg("--test-threads=1")
            .arg("--skip")
            .arg(CHILD_SENTINEL)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn helper_has_sentinel() -> bool {
        let arguments: Vec<_> = std::env::args_os().collect();
        arguments
            .windows(2)
            .any(|pair| pair[0] == "--skip" && pair[1] == CHILD_SENTINEL)
    }

    fn run_helper(test_name: &str, timeout: Duration) -> Result<ProbeOutput, RenderError> {
        let executable = std::env::current_exe().expect("current test executable");
        run_command(
            helper_command(test_name),
            &executable,
            Path::new(test_name),
            timeout,
        )
    }

    #[test]
    fn probe_process_captures_exact_stdout_and_stderr_bytes() {
        let output = run_helper(
            "render::banner::tests::probe_helper_capture_bytes",
            BANNER_PROBE_TIMEOUT,
        )
        .unwrap();

        assert!(output.success);
        assert_eq!(output.exit_code, Some(0));
        assert!(output.stdout.ends_with(CAPTURE_STDOUT));
        let prefix = &output.stdout[..output.stdout.len() - CAPTURE_STDOUT.len()];
        let prefix = std::str::from_utf8(prefix).expect("test harness prefix is UTF-8");
        assert!(prefix.contains("running 1 test"));
        assert!(prefix.contains("probe_helper_capture_bytes"));
        assert_eq!(output.stderr, CAPTURE_STDERR);
    }

    #[test]
    fn probe_process_drains_both_pipes_concurrently() {
        let output = run_helper(
            "render::banner::tests::probe_helper_pressure_both_pipes",
            BANNER_PROBE_TIMEOUT,
        )
        .unwrap();

        assert!(output.success);
        assert!(output.stdout.len() >= 96 * 1024);
        assert!(output.stdout.ends_with(&vec![b'O'; 96 * 1024]));
        assert_eq!(output.stderr, vec![b'E'; 48 * 1024]);
    }

    #[test]
    fn probe_process_caps_stdout_and_stderr_without_deadlock() {
        for (helper, stream, limit) in [
            (
                "render::banner::tests::probe_helper_overflow_stdout",
                BannerProcessStream::Stdout,
                MAX_PROBE_STDOUT_BYTES,
            ),
            (
                "render::banner::tests::probe_helper_overflow_stderr",
                BannerProcessStream::Stderr,
                MAX_PROBE_STDERR_BYTES,
            ),
        ] {
            assert_eq!(
                run_helper(helper, BANNER_PROBE_TIMEOUT).unwrap_err(),
                RenderError::BannerProcessOutputTooLarge {
                    stream,
                    limit_bytes: limit,
                }
            );
        }
    }

    #[test]
    fn probe_timeout_kills_and_reaps_child() {
        let started = Instant::now();
        let error = run_helper(
            "render::banner::tests::probe_helper_sleep_thirty_seconds",
            Duration::from_millis(250),
        )
        .unwrap_err();
        let elapsed = started.elapsed();

        match error {
            RenderError::BannerProcessTimedOut {
                candidate,
                timeout_ms,
                ..
            } => {
                assert_eq!(
                    candidate,
                    PathBuf::from("render::banner::tests::probe_helper_sleep_thirty_seconds")
                );
                assert_eq!(timeout_ms, 250);
            }
            other => panic!("expected reaped timeout, got {other:?}"),
        }
        assert!(elapsed < Duration::from_secs(5), "elapsed={elapsed:?}");
    }

    #[test]
    fn probe_spawn_failure_is_typed() {
        let executable = PathBuf::from(format!(
            r"C:\__TREEPP_PROBE_MISSING_{:08X}\never.exe",
            std::process::id()
        ));
        let mut command = Command::new(&executable);
        command
            .arg(r"C:\candidate")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let error = run_command(
            command,
            &executable,
            Path::new(r"C:\candidate"),
            BANNER_PROBE_TIMEOUT,
        )
        .unwrap_err();

        match error {
            RenderError::BannerProcessFailed {
                operation,
                executable: rejected,
                os_code,
                ..
            } => {
                assert_eq!(operation, BannerProcessOperation::Spawn);
                assert_eq!(rejected, executable);
                assert!(os_code.is_some());
            }
            other => panic!("expected typed spawn failure, got {other:?}"),
        }
    }

    #[test]
    fn probe_process_error_mapping_preserves_every_stage() {
        let executable = Path::new(r"C:\Windows\System32\tree.com");
        for operation in [
            BannerProcessOperation::StartStdoutReader,
            BannerProcessOperation::StartStderrReader,
            BannerProcessOperation::Wait,
            BannerProcessOperation::Kill,
            BannerProcessOperation::Reap,
            BannerProcessOperation::ReadStdout,
            BannerProcessOperation::ReadStderr,
        ] {
            assert_eq!(
                process_io_error(operation, executable, io::Error::from_raw_os_error(5)),
                RenderError::BannerProcessFailed {
                    operation,
                    executable: executable.to_path_buf(),
                    reason: io::Error::from_raw_os_error(5).to_string(),
                    os_code: Some(5),
                }
            );
        }
        for operation in [
            BannerProcessOperation::JoinStdout,
            BannerProcessOperation::JoinStderr,
        ] {
            assert_eq!(
                process_stage_error(operation, executable, "reader thread panicked"),
                RenderError::BannerProcessFailed {
                    operation,
                    executable: executable.to_path_buf(),
                    reason: "reader thread panicked".to_string(),
                    os_code: None,
                }
            );
        }
    }

    struct LoggingSystemAdapter {
        inner: SystemBannerProbeAdapter,
        calls: Vec<ProbeCall>,
        last_output: Option<ProbeOutput>,
    }

    impl BannerProbeAdapter for LoggingSystemAdapter {
        fn candidate_exists(&mut self, path: &Path) -> io::Result<bool> {
            self.calls.push(ProbeCall::Exists(path.to_path_buf()));
            self.inner.candidate_exists(path)
        }

        fn execute_tree(
            &mut self,
            executable: &Path,
            candidate: &Path,
            timeout: Duration,
        ) -> Result<ProbeOutput, RenderError> {
            self.calls.push(ProbeCall::Execute {
                executable: executable.to_path_buf(),
                candidate: candidate.to_path_buf(),
                timeout,
            });
            let output = self.inner.execute_tree(executable, candidate, timeout)?;
            self.last_output = Some(output.clone());
            Ok(output)
        }
    }

    fn direct_entry_snapshot(root: &Path) -> Vec<OsString> {
        let mut entries: Vec<_> = fs::read_dir(root)
            .expect("fixture root remains readable")
            .map(|entry| entry.expect("fixture entry remains readable").file_name())
            .collect();
        entries.sort();
        entries
    }

    #[test]
    fn probe_system_tree_com_is_read_only() {
        let fixture = tempfile::tempdir().expect("live probe fixture");
        fs::write(fixture.path().join("sentinel.txt"), b"unchanged").expect("live probe sentinel");
        let root = dunce::canonicalize(fixture.path()).expect("canonical live probe fixture");
        let before = direct_entry_snapshot(&root);
        let system_root = std::env::var_os(SYSTEM_ROOT_VARIABLE).expect("SystemRoot is required");
        let adapter = LoggingSystemAdapter {
            inner: SystemBannerProbeAdapter,
            calls: Vec::new(),
            last_output: None,
        };
        let mut probe = NativeBannerProbe::new(
            adapter,
            SystemOemDecoder,
            Some(system_root),
            BANNER_PROBE_TIMEOUT,
        );

        let banner = probe.fetch(&root).unwrap();

        assert!(!banner.volume_line.is_empty());
        assert!(!banner.serial_line.is_empty());
        assert!(!banner.no_subfolder.is_empty());
        assert_eq!(probe.adapter.calls.len(), 2);
        let ProbeCall::Exists(existence) = &probe.adapter.calls[0] else {
            panic!("live probe must start with one existence query");
        };
        let ProbeCall::Execute {
            executable,
            candidate,
            timeout,
        } = &probe.adapter.calls[1]
        else {
            panic!("live probe must execute once");
        };
        let expected_executable =
            resolve_tree_executable(std::env::var_os(SYSTEM_ROOT_VARIABLE).as_ref()).unwrap();
        assert_eq!(executable, &expected_executable);
        assert_eq!(candidate, existence);
        assert_eq!(*timeout, BANNER_PROBE_TIMEOUT);
        assert!(!existence.exists());
        let output = probe.adapter.last_output.as_ref().unwrap();
        assert!(output.success);
        assert!(output.stderr.is_empty());
        assert_eq!(before, direct_entry_snapshot(&root));
        let forbidden_directory = ["__tree", "++__"].concat();
        let forbidden_file = ["tree++", ".txt"].concat();
        assert!(!root.join(forbidden_directory).exists());
        assert!(!root.join(forbidden_file).exists());
        assert!(
            direct_entry_snapshot(&root)
                .iter()
                .all(|entry| !entry.to_string_lossy().starts_with("__TREEPP_PROBE_"))
        );
    }

    #[test]
    #[ignore = "subprocess helper; exercised by probe process component tests"]
    fn probe_helper_capture_bytes() {
        if !helper_has_sentinel() {
            return;
        }
        io::stdout().lock().write_all(CAPTURE_STDOUT).unwrap();
        io::stderr().lock().write_all(CAPTURE_STDERR).unwrap();
        std::process::exit(0);
    }

    #[test]
    #[ignore = "subprocess helper; exercised by probe process component tests"]
    fn probe_helper_pressure_both_pipes() {
        if !helper_has_sentinel() {
            return;
        }
        io::stdout()
            .lock()
            .write_all(&vec![b'O'; 96 * 1024])
            .unwrap();
        io::stderr()
            .lock()
            .write_all(&vec![b'E'; 48 * 1024])
            .unwrap();
        std::process::exit(0);
    }

    #[test]
    #[ignore = "subprocess helper; exercised by probe process component tests"]
    fn probe_helper_overflow_stdout() {
        if !helper_has_sentinel() {
            return;
        }
        io::stdout()
            .lock()
            .write_all(&vec![b'O'; MAX_PROBE_STDOUT_BYTES + 1])
            .unwrap();
        std::process::exit(0);
    }

    #[test]
    #[ignore = "subprocess helper; exercised by probe process component tests"]
    fn probe_helper_overflow_stderr() {
        if !helper_has_sentinel() {
            return;
        }
        io::stderr()
            .lock()
            .write_all(&vec![b'E'; MAX_PROBE_STDERR_BYTES + 1])
            .unwrap();
        std::process::exit(0);
    }

    #[test]
    #[ignore = "subprocess helper; exercised by probe process component tests"]
    fn probe_helper_sleep_thirty_seconds() {
        if !helper_has_sentinel() {
            return;
        }
        thread::sleep(Duration::from_secs(30));
        std::process::exit(0);
    }
}
