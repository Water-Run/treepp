use std::fs::Metadata;
use std::io;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

use crate::config::ErrorPolicy;
use crate::error::ScanError;

/// Monotonic clock seam used to measure scanner work.
pub trait Clock {
    /// Returns the current monotonic instant.
    fn now(&self) -> Instant;
}

/// Monotonic clock backed by [`Instant::now`].
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// Accumulates only intervals during which scanner work is active.
pub(crate) struct ActiveScanTimer<'a> {
    clock: &'a dyn Clock,
    active_since: Option<Instant>,
    elapsed: Duration,
}

impl<'a> ActiveScanTimer<'a> {
    /// Starts an active timer at the clock's current instant.
    pub(crate) fn start(clock: &'a dyn Clock) -> Self {
        Self {
            clock,
            active_since: Some(clock.now()),
            elapsed: Duration::ZERO,
        }
    }

    /// Pauses accumulation. Repeated pauses are no-ops.
    pub(crate) fn pause(&mut self) {
        if let Some(started_at) = self.active_since.take() {
            self.elapsed = self
                .elapsed
                .saturating_add(self.clock.now().saturating_duration_since(started_at));
        }
    }

    /// Resumes accumulation. Repeated resumes are no-ops.
    pub(crate) fn resume(&mut self) {
        if self.active_since.is_none() {
            self.active_since = Some(self.clock.now());
        }
    }

    /// Runs an operation without charging its wall time to the scanner.
    pub(crate) fn without_timing<T>(&mut self, operation: impl FnOnce() -> T) -> T {
        let was_active = self.active_since.is_some();
        if was_active {
            self.pause();
        }

        let result = operation();

        if was_active {
            self.resume();
        }
        result
    }

    /// Finishes the timer and returns all accumulated active time.
    pub(crate) fn finish(mut self) -> Duration {
        self.pause();
        self.elapsed
    }
}

/// Control returned by a streaming output consumer.
///
/// A consumer can either continue receiving events or stop successfully, as
/// happens when a stdout-only pipeline closes early.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamControl {
    /// Continue scanning and rendering.
    Continue,
    /// Stop without treating the early termination as an error.
    StopSuccess,
}

/// Filesystem entry type distinguishing directories from files.
///
/// # Examples
///
/// ```
/// use treepp::scan::EntryKind;
///
/// let dir = EntryKind::Directory;
/// let file = EntryKind::File;
/// assert_ne!(dir, file);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EntryKind {
    /// A directory entry.
    Directory,
    /// A file entry.
    File,
}

impl EntryKind {
    /// Creates an `EntryKind` from filesystem metadata.
    ///
    /// # Arguments
    ///
    /// * `meta` - Filesystem metadata to examine.
    ///
    /// # Returns
    ///
    /// `EntryKind::Directory` if the metadata indicates a directory,
    /// `EntryKind::File` otherwise.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use std::fs;
    /// use treepp::scan::EntryKind;
    ///
    /// let meta = fs::metadata(".").unwrap();
    /// let kind = EntryKind::from_metadata(&meta);
    /// assert_eq!(kind, EntryKind::Directory);
    /// ```
    #[must_use]
    pub fn from_metadata(meta: &Metadata) -> Self {
        if meta.is_dir() {
            Self::Directory
        } else {
            Self::File
        }
    }
}

/// Metadata for a filesystem entry.
///
/// Stores additional information about files and directories for display and sorting.
///
/// # Examples
///
/// ```
/// use treepp::scan::EntryMetadata;
///
/// let meta = EntryMetadata::default();
/// assert_eq!(meta.size, 0);
/// assert!(meta.modified.is_none());
/// assert!(meta.created.is_none());
/// ```
#[derive(Debug, Clone, Default)]
pub struct EntryMetadata {
    /// File size in bytes. Always 0 for directories.
    pub size: u64,
    /// Last modification time, if available.
    pub modified: Option<SystemTime>,
    /// Creation time, if available.
    pub created: Option<SystemTime>,
}

impl EntryMetadata {
    /// Creates `EntryMetadata` from filesystem metadata.
    ///
    /// # Arguments
    ///
    /// * `meta` - Filesystem metadata to extract information from.
    ///
    /// # Returns
    ///
    /// A new `EntryMetadata` instance with size (for files only),
    /// modification time, and creation time populated from the metadata.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use std::fs;
    /// use treepp::scan::EntryMetadata;
    ///
    /// let meta = fs::metadata("Cargo.toml").unwrap();
    /// let entry_meta = EntryMetadata::from_fs_metadata(&meta);
    /// assert!(entry_meta.size > 0);
    /// ```
    #[must_use]
    pub fn from_fs_metadata(meta: &Metadata) -> Self {
        Self::from_fs_metadata_with_options(meta, true, true)
    }

    /// Creates `EntryMetadata` from filesystem metadata with explicit field selection.
    ///
    /// # Arguments
    ///
    /// * `meta` - Filesystem metadata to extract information from.
    /// * `include_size` - Whether to populate the file size field.
    /// * `include_time` - Whether to populate timestamp fields.
    ///
    /// # Returns
    ///
    /// A new `EntryMetadata` instance with only the requested fields populated.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use std::fs;
    /// use treepp::scan::EntryMetadata;
    ///
    /// let meta = fs::metadata("Cargo.toml").unwrap();
    /// let entry_meta = EntryMetadata::from_fs_metadata_with_options(&meta, true, false);
    /// assert!(entry_meta.modified.is_none());
    /// ```
    #[must_use]
    pub fn from_fs_metadata_with_options(
        meta: &Metadata,
        include_size: bool,
        include_time: bool,
    ) -> Self {
        Self {
            size: if include_size && meta.is_file() {
                meta.len()
            } else {
                0
            },
            modified: if include_time {
                meta.modified().ok()
            } else {
                None
            },
            created: if include_time {
                meta.created().ok()
            } else {
                None
            },
        }
    }
}

/// Filesystem operation associated with a scanner diagnostic.
///
/// Variant order is stable and is used when diagnostics need deterministic
/// ordering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DiagnosticOperation {
    /// Reading the contents of a directory.
    ReadDirectory,
    /// Advancing or inspecting an entry returned by a directory iterator.
    ReadEntry,
    /// Reading metadata for a filesystem entry.
    Metadata,
    /// Reading a `.gitignore` file.
    GitignoreRead,
    /// Parsing an individual `.gitignore` rule.
    GitignoreParse,
    /// Building a `.gitignore` matcher.
    GitignoreBuild,
}

/// Stable category for a recoverable scanner diagnostic.
///
/// Variant order is stable and is used when diagnostics need deterministic
/// ordering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DiagnosticKind {
    /// The operating system denied access.
    PermissionDenied,
    /// The inspected path no longer exists.
    NotFound,
    /// Scanner input or parsed data is invalid.
    InvalidData,
    /// Another input/output failure occurred.
    Io,
}

/// Cloneable snapshot of a recoverable scanner failure.
///
/// Diagnostics intentionally own their path and message so they can be moved
/// across worker boundaries without retaining an error source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    /// Full path associated with the failure.
    pub path: PathBuf,
    /// Scanner operation that failed.
    pub operation: DiagnosticOperation,
    /// Stable failure category.
    pub kind: DiagnosticKind,
    /// Nonempty human-readable failure detail.
    pub message: String,
    /// Raw operating-system error code, when one was supplied.
    pub os_code: Option<i32>,
}

impl Diagnostic {
    const INVALID_DATA_FALLBACK: &'static str = "Invalid scanner data";
    const IO_FALLBACK: &'static str = "I/O operation failed";

    /// Captures an I/O error without retaining it as an error source.
    ///
    /// A blank source message is stored as the stable fallback
    /// `"I/O operation failed"`.
    pub(crate) fn from_io(
        path: PathBuf,
        operation: DiagnosticOperation,
        source: &io::Error,
    ) -> Self {
        let kind = match source.kind() {
            io::ErrorKind::PermissionDenied => DiagnosticKind::PermissionDenied,
            io::ErrorKind::NotFound => DiagnosticKind::NotFound,
            io::ErrorKind::InvalidData => DiagnosticKind::InvalidData,
            _ => DiagnosticKind::Io,
        };

        Self {
            path,
            operation,
            kind,
            message: Self::nonempty_message(source.to_string(), Self::IO_FALLBACK),
            os_code: source.raw_os_error(),
        }
    }

    /// Creates an invalid-data diagnostic from scanner-generated detail.
    ///
    /// A blank detail is stored as the stable fallback
    /// `"Invalid scanner data"`.
    pub(crate) fn invalid_data(
        path: PathBuf,
        operation: DiagnosticOperation,
        message: impl Into<String>,
    ) -> Self {
        Self {
            path,
            operation,
            kind: DiagnosticKind::InvalidData,
            message: Self::nonempty_message(message.into(), Self::INVALID_DATA_FALLBACK),
            os_code: None,
        }
    }

    fn nonempty_message(message: String, fallback: &'static str) -> String {
        if message.trim().is_empty() {
            fallback.to_string()
        } else {
            message
        }
    }
}

/// Applies the configured recovery policy to one scanner diagnostic.
pub(crate) fn record_or_fail(
    policy: ErrorPolicy,
    diagnostics: &mut Vec<Diagnostic>,
    complete: &mut bool,
    diagnostic: Diagnostic,
) -> Result<(), ScanError> {
    *complete = false;
    match policy {
        ErrorPolicy::Strict => Err(ScanError::from_diagnostic(diagnostic)),
        ErrorPolicy::Warn => {
            diagnostics.push(diagnostic);
            Ok(())
        }
        ErrorPolicy::Ignore => Ok(()),
    }
}

/// A node in the directory tree structure.
///
/// Represents a single entry in the directory tree, which can recursively
/// contain child nodes. This is the unified intermediate representation (IR)
/// produced by scanning.
///
/// # Examples
///
/// ```
/// use std::path::PathBuf;
/// use treepp::scan::{TreeNode, EntryKind, EntryMetadata};
///
/// let node = TreeNode::new(
///     PathBuf::from("src"),
///     EntryKind::Directory,
///     EntryMetadata::default(),
/// );
/// assert_eq!(node.name, "src");
/// assert!(node.children.is_empty());
/// ```
#[derive(Debug, Clone)]
pub struct TreeNode {
    /// Entry name without path components.
    pub name: String,
    /// Full path to the entry.
    pub path: PathBuf,
    /// Type of the entry (directory or file).
    pub kind: EntryKind,
    /// Entry metadata (size, timestamps).
    pub metadata: EntryMetadata,
    /// Child nodes (only populated for directories).
    pub children: Vec<TreeNode>,
    /// Cumulative size for disk usage display.
    pub disk_usage: Option<u64>,
}

impl TreeNode {
    /// Creates a new leaf node without children.
    ///
    /// # Arguments
    ///
    /// * `path` - Full path to the entry.
    /// * `kind` - Type of the entry.
    /// * `metadata` - Entry metadata.
    ///
    /// # Returns
    ///
    /// A new `TreeNode` with an empty children vector.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::path::PathBuf;
    /// use treepp::scan::{TreeNode, EntryKind, EntryMetadata};
    ///
    /// let node = TreeNode::new(
    ///     PathBuf::from("main.rs"),
    ///     EntryKind::File,
    ///     EntryMetadata { size: 1024, ..Default::default() },
    /// );
    /// assert_eq!(node.name, "main.rs");
    /// assert_eq!(node.metadata.size, 1024);
    /// assert!(node.children.is_empty());
    /// ```
    #[must_use]
    pub fn new(path: PathBuf, kind: EntryKind, metadata: EntryMetadata) -> Self {
        let name = path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.to_string_lossy().into_owned());

        Self {
            name,
            path,
            kind,
            metadata,
            children: Vec::new(),
            disk_usage: None,
        }
    }

    /// Creates a directory node with pre-existing children.
    ///
    /// # Arguments
    ///
    /// * `path` - Full path to the directory.
    /// * `kind` - Type of the entry (typically `EntryKind::Directory`).
    /// * `metadata` - Entry metadata.
    /// * `children` - Vector of child nodes.
    ///
    /// # Returns
    ///
    /// A new `TreeNode` with the specified children.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::path::PathBuf;
    /// use treepp::scan::{TreeNode, EntryKind, EntryMetadata};
    ///
    /// let child = TreeNode::new(
    ///     PathBuf::from("file.txt"),
    ///     EntryKind::File,
    ///     EntryMetadata::default(),
    /// );
    /// let parent = TreeNode::with_children(
    ///     PathBuf::from("dir"),
    ///     EntryKind::Directory,
    ///     EntryMetadata::default(),
    ///     vec![child],
    /// );
    /// assert_eq!(parent.children.len(), 1);
    /// ```
    #[must_use]
    pub fn with_children(
        path: PathBuf,
        kind: EntryKind,
        metadata: EntryMetadata,
        children: Vec<Self>,
    ) -> Self {
        let name = path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.to_string_lossy().into_owned());

        Self {
            name,
            path,
            kind,
            metadata,
            children,
            disk_usage: None,
        }
    }

    /// Recursively counts the number of directories (excluding root).
    ///
    /// # Returns
    ///
    /// The total number of directory nodes in the subtree, not counting the
    /// current node.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::path::PathBuf;
    /// use treepp::scan::{TreeNode, EntryKind, EntryMetadata};
    ///
    /// let mut root = TreeNode::new(
    ///     PathBuf::from("."),
    ///     EntryKind::Directory,
    ///     EntryMetadata::default(),
    /// );
    /// root.children.push(TreeNode::new(
    ///     PathBuf::from("src"),
    ///     EntryKind::Directory,
    ///     EntryMetadata::default(),
    /// ));
    /// assert_eq!(root.count_directories(), 1);
    /// ```
    #[must_use]
    pub fn count_directories(&self) -> usize {
        self.children
            .iter()
            .map(|c| {
                if c.kind == EntryKind::Directory {
                    1 + c.count_directories()
                } else {
                    0
                }
            })
            .sum()
    }

    /// Recursively counts the number of files.
    ///
    /// # Returns
    ///
    /// The total number of file nodes in the subtree, including the current
    /// node if it is a file.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::path::PathBuf;
    /// use treepp::scan::{TreeNode, EntryKind, EntryMetadata};
    ///
    /// let mut root = TreeNode::new(
    ///     PathBuf::from("."),
    ///     EntryKind::Directory,
    ///     EntryMetadata::default(),
    /// );
    /// root.children.push(TreeNode::new(
    ///     PathBuf::from("main.rs"),
    ///     EntryKind::File,
    ///     EntryMetadata::default(),
    /// ));
    /// assert_eq!(root.count_files(), 1);
    /// ```
    #[must_use]
    pub fn count_files(&self) -> usize {
        let self_count = if self.kind == EntryKind::File { 1 } else { 0 };
        self_count + self.children.iter().map(Self::count_files).sum::<usize>()
    }
}

/// Counts of nodes visible in the rendered scan result.
///
/// The root directory is not included in `directories`, and files are counted
/// only when file display is enabled.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VisibleStats {
    /// Number of visible directories, excluding the scan root.
    pub directories: u64,
    /// Number of visible files.
    pub files: u64,
}

/// Result value and scanner-domain metadata produced by a scan attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanOutcome<T> {
    /// Value produced by the selected scanner mode.
    pub value: T,
    /// Counts for nodes visible in the result.
    pub visible_stats: VisibleStats,
    /// Recoverable diagnostics retained by the active error policy.
    pub diagnostics: Vec<Diagnostic>,
    /// Whether every eligible entry was scanned.
    ///
    /// This is `false` after either a recoverable scanner fault or a
    /// consumer-directed [`StreamControl::StopSuccess`] termination.
    pub complete: bool,
    /// Time spent performing scanner work.
    pub duration: Duration,
}

/// An entry discovered during streaming scan.
///
/// Contains complete entry information plus position data for tree rendering.
///
/// # Examples
///
/// ```
/// use std::path::PathBuf;
/// use treepp::scan::{StreamEntry, EntryKind, EntryMetadata};
///
/// let entry = StreamEntry {
///     path: PathBuf::from("src/main.rs"),
///     name: "main.rs".to_string(),
///     kind: EntryKind::File,
///     metadata: EntryMetadata { size: 1024, ..Default::default() },
///     depth: 1,
///     is_last: true,
///     is_file: true,
///     has_more_dirs: false,
/// };
/// assert_eq!(entry.name, "main.rs");
/// assert!(entry.is_last);
/// ```
#[derive(Debug, Clone)]
pub struct StreamEntry {
    /// Full path to the entry.
    pub path: PathBuf,
    /// Entry name without path components.
    pub name: String,
    /// Type of the entry.
    pub kind: EntryKind,
    /// Entry metadata.
    pub metadata: EntryMetadata,
    /// Depth from root (root children have depth 0).
    pub depth: usize,
    /// Whether this is the last entry at its level.
    pub is_last: bool,
    /// Whether this entry is a file.
    pub is_file: bool,
    /// Whether more directories follow at this level.
    pub has_more_dirs: bool,
}

/// Events emitted during streaming scan.
///
/// Used to notify callbacks about scan progress and discovered entries.
///
/// # Examples
///
/// ```
/// use std::path::PathBuf;
/// use treepp::scan::{StreamEvent, StreamEntry, EntryKind, EntryMetadata};
///
/// let entry = StreamEntry {
///     path: PathBuf::from("test.txt"),
///     name: "test.txt".to_string(),
///     kind: EntryKind::File,
///     metadata: EntryMetadata::default(),
///     depth: 0,
///     is_last: true,
///     is_file: true,
///     has_more_dirs: false,
/// };
/// let event = StreamEvent::Entry(entry);
/// ```
#[derive(Debug, Clone)]
pub enum StreamEvent {
    /// Entering a directory (after processing the directory entry, before its children).
    EnterDir {
        /// Whether this is the last directory at its level.
        is_last: bool,
    },
    /// Leaving a directory (after processing all children).
    LeaveDir,
    /// A discovered entry.
    Entry(StreamEntry),
}
