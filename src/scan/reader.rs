use std::cmp::Ordering;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::config::{Config, ErrorPolicy};
use crate::error::{MatchError, ScanError, TreeppResult};
use crate::output::ScanExclusions;

use super::filter::DirectoryFilter;
use super::gitignore::{GitignoreBuildFn, GitignoreChain, build_gitignore_with};
use super::model::{
    Clock, Diagnostic, DiagnosticOperation, EntryKind, EntryMetadata, record_or_fail,
};
use super::sort::{sort_diagnostics, sort_scanned_entries};

const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

#[derive(Debug)]
pub(crate) struct RawDirEntry {
    pub(crate) original_index: usize,
    pub(crate) name: OsString,
    pub(crate) path: PathBuf,
    pub(crate) platform_entry: Option<fs::DirEntry>,
}

impl Clone for RawDirEntry {
    fn clone(&self) -> Self {
        Self {
            original_index: self.original_index,
            name: self.name.clone(),
            path: self.path.clone(),
            // `DirEntry` is intentionally not reference counted. Synthetic
            // test entries remain cloneable, while production status checks
            // consume the original enumeration cache without one allocation
            // per filesystem entry.
            platform_entry: None,
        }
    }
}

pub(crate) struct DirectoryRead {
    pub(crate) entries: Vec<Result<RawDirEntry, io::Error>>,
}

#[derive(Debug, Clone)]
pub(crate) struct MetadataSnapshot {
    pub(crate) kind: EntryKind,
    pub(crate) len: u64,
    pub(crate) modified: Option<SystemTime>,
    pub(crate) created: Option<SystemTime>,
    pub(crate) is_symlink: bool,
    pub(crate) is_reparse_point: bool,
    pub(crate) windows_attributes: u32,
}

pub(crate) trait DirectoryReader: Send + Sync {
    fn read_directory(&self, path: &Path) -> io::Result<DirectoryRead>;
    fn entry_status(&self, entry: &RawDirEntry) -> io::Result<MetadataSnapshot>;
    fn read_file(&self, path: &Path) -> io::Result<Vec<u8>>;
}

pub(crate) struct StdDirectoryReader;

impl DirectoryReader for StdDirectoryReader {
    fn read_directory(&self, path: &Path) -> io::Result<DirectoryRead> {
        let entries = fs::read_dir(path)?
            .enumerate()
            .map(|(original_index, entry)| {
                entry.map(|entry| {
                    let name = entry.file_name();
                    let path = entry.path();
                    RawDirEntry {
                        original_index,
                        name,
                        path,
                        platform_entry: Some(entry),
                    }
                })
            })
            .collect();
        Ok(DirectoryRead { entries })
    }

    fn entry_status(&self, entry: &RawDirEntry) -> io::Result<MetadataSnapshot> {
        let metadata = match &entry.platform_entry {
            Some(platform_entry) => platform_entry.metadata()?,
            None => fs::symlink_metadata(&entry.path)?,
        };
        let windows_attributes = metadata.file_attributes();
        Ok(MetadataSnapshot {
            kind: if windows_attributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
                EntryKind::Directory
            } else {
                EntryKind::File
            },
            len: metadata.len(),
            modified: metadata.modified().ok(),
            created: metadata.created().ok(),
            is_symlink: metadata.file_type().is_symlink(),
            is_reparse_point: windows_attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0,
            windows_attributes,
        })
    }

    fn read_file(&self, path: &Path) -> io::Result<Vec<u8>> {
        fs::read(path)
    }
}

pub(super) trait ExclusionMatcher: Sync {
    fn contains(&self, parent: &Path, entry: &Path) -> io::Result<bool>;
}

impl ExclusionMatcher for ScanExclusions {
    fn contains(&self, parent: &Path, entry: &Path) -> io::Result<bool> {
        ScanExclusions::contains(self, parent, entry)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct ScanServices<'a> {
    pub(crate) directories: &'a dyn DirectoryReader,
    pub(super) exclusions: &'a dyn ExclusionMatcher,
    pub(crate) clock: &'a dyn Clock,
    pub(super) gitignore_build: GitignoreBuildFn,
}

#[derive(Debug)]
pub(crate) struct ScannedEntry {
    pub(crate) name: OsString,
    pub(crate) path: PathBuf,
    pub(crate) kind: EntryKind,
    pub(crate) metadata: EntryMetadata,
    pub(crate) can_recurse: bool,
    pub(super) original_index: usize,
}

#[derive(Debug)]
pub(crate) struct DirectoryBatch {
    pub(crate) files: Vec<ScannedEntry>,
    pub(crate) directories: Vec<ScannedEntry>,
    pub(crate) child_gitignore: GitignoreChain,
    pub(crate) diagnostics: Vec<Diagnostic>,
    pub(crate) complete: bool,
}

pub(crate) struct DirectoryKernel<'a> {
    directories: &'a dyn DirectoryReader,
    exclusions: &'a dyn ExclusionMatcher,
    filter: DirectoryFilter,
    error_policy: ErrorPolicy,
    respect_gitignore: bool,
    reverse: bool,
    include_size: bool,
    include_time: bool,
    build_gitignore: GitignoreBuildFn,
}

impl<'a> DirectoryKernel<'a> {
    pub(crate) fn new(config: &Config, services: &ScanServices<'a>) -> Result<Self, MatchError> {
        Ok(Self {
            directories: services.directories,
            exclusions: services.exclusions,
            filter: DirectoryFilter::compile(config)?,
            error_policy: config.scan.error_policy,
            respect_gitignore: config.scan.respect_gitignore,
            reverse: config.render.reverse_sort,
            include_size: config.needs_size_info(),
            include_time: config.needs_time_info(),
            build_gitignore: services.gitignore_build,
        })
    }

    pub(crate) fn read_directory_batch(
        &self,
        path: &Path,
        depth: usize,
        inherited: &GitignoreChain,
    ) -> TreeppResult<DirectoryBatch> {
        let directory_read = match self.directories.read_directory(path) {
            Ok(read) => read,
            Err(source) if depth == 0 => {
                return Err(ScanError::from_io_error(source, path.to_path_buf()).into());
            }
            Err(source) => {
                let diagnostic = Diagnostic::from_io(
                    path.to_path_buf(),
                    DiagnosticOperation::ReadDirectory,
                    &source,
                );
                return self.finish_batch(
                    Vec::new(),
                    Vec::new(),
                    inherited.clone(),
                    vec![LocalDiagnostic::new(diagnostic, path, 0)],
                );
            }
        };

        let mut local_diagnostics = Vec::new();
        let mut pending_entries = Vec::new();
        let mut gitignore_entry = None;
        for item in directory_read.entries {
            let entry = match item {
                Ok(entry) => entry,
                Err(source) => {
                    let diagnostic = Diagnostic::from_io(
                        path.to_path_buf(),
                        DiagnosticOperation::ReadEntry,
                        &source,
                    );
                    local_diagnostics.push(LocalDiagnostic::new(diagnostic, path, 0));
                    continue;
                }
            };

            if self
                .exclusions
                .contains(path, &entry.path)
                .map_err(|source| ScanError::ExclusionIdentityFailed {
                    path: entry.path.clone(),
                    source,
                })?
            {
                continue;
            }

            if gitignore_entry.is_none() && entry.name == OsStr::new(".gitignore") {
                gitignore_entry = Some(entry.clone());
            }

            match self.directories.entry_status(&entry) {
                Ok(status) => pending_entries.push(PendingEntry { entry, status }),
                Err(source) => {
                    let diagnostic = Diagnostic::from_io(
                        entry.path.clone(),
                        DiagnosticOperation::Metadata,
                        &source,
                    );
                    local_diagnostics.push(LocalDiagnostic::new(diagnostic, &entry.path, 0));
                }
            }
        }

        let child_gitignore = self.load_child_gitignore(
            path,
            inherited,
            gitignore_entry.as_ref(),
            &mut local_diagnostics,
        );
        let mut files = Vec::new();
        let mut directories = Vec::new();

        for pending in pending_entries {
            let PendingEntry { entry, status } = pending;
            if self.filter.hidden(status.windows_attributes)
                || self.filter.auto_excluded(&entry.name, status.kind)
                || self.filter.explicitly_excluded(&entry.name)
                || !self.filter.included_file(&entry.name, status.kind)
                || child_gitignore.is_ignored(&entry.path, status.kind == EntryKind::Directory)
                || !self.filter.file_visible(status.kind)
            {
                continue;
            }

            let metadata = EntryMetadata {
                size: if self.include_size && status.kind == EntryKind::File {
                    status.len
                } else {
                    0
                },
                modified: if self.include_time {
                    status.modified
                } else {
                    None
                },
                created: if self.include_time {
                    status.created
                } else {
                    None
                },
            };
            let scanned = ScannedEntry {
                name: entry.name,
                path: entry.path,
                kind: status.kind,
                metadata,
                can_recurse: status.kind == EntryKind::Directory
                    && !status.is_symlink
                    && !status.is_reparse_point,
                original_index: entry.original_index,
            };
            match status.kind {
                EntryKind::File => files.push(scanned),
                EntryKind::Directory => directories.push(scanned),
            }
        }

        sort_scanned_entries(&mut files, self.reverse);
        sort_scanned_entries(&mut directories, self.reverse);
        self.finish_batch(files, directories, child_gitignore, local_diagnostics)
    }

    fn load_child_gitignore(
        &self,
        path: &Path,
        inherited: &GitignoreChain,
        gitignore_entry: Option<&RawDirEntry>,
        diagnostics: &mut Vec<LocalDiagnostic>,
    ) -> GitignoreChain {
        if !self.respect_gitignore {
            return inherited.clone();
        }
        let Some(gitignore_entry) = gitignore_entry else {
            return inherited.clone();
        };
        let gitignore_path = &gitignore_entry.path;
        let bytes = match self.directories.read_file(gitignore_path) {
            Ok(bytes) => bytes,
            Err(source) => {
                let diagnostic = Diagnostic::from_io(
                    gitignore_path.clone(),
                    DiagnosticOperation::GitignoreRead,
                    &source,
                );
                diagnostics.push(LocalDiagnostic::new(diagnostic, gitignore_path, 0));
                return inherited.clone();
            }
        };

        let parsed = match build_gitignore_with(path, gitignore_path, &bytes, self.build_gitignore)
        {
            Ok(parsed) => parsed,
            Err(error) => {
                let diagnostic = Diagnostic::invalid_data(
                    gitignore_path.clone(),
                    DiagnosticOperation::GitignoreParse,
                    format!("invalid UTF-8: {error}"),
                );
                diagnostics.push(LocalDiagnostic::new(diagnostic, gitignore_path, 0));
                return inherited.clone();
            }
        };

        for error in parsed.rule_errors {
            let diagnostic = Diagnostic::invalid_data(
                gitignore_path.clone(),
                DiagnosticOperation::GitignoreParse,
                format!("line {}: {}", error.line, error.message),
            );
            diagnostics.push(LocalDiagnostic::new(diagnostic, gitignore_path, error.line));
        }
        if let Some(message) = parsed.build_error {
            let diagnostic = Diagnostic::invalid_data(
                gitignore_path.clone(),
                DiagnosticOperation::GitignoreBuild,
                message,
            );
            diagnostics.push(LocalDiagnostic::new(diagnostic, gitignore_path, u64::MAX));
        }

        parsed.matcher.map_or_else(
            || inherited.clone(),
            |matcher| inherited.with_child(matcher),
        )
    }

    fn finish_batch(
        &self,
        files: Vec<ScannedEntry>,
        directories: Vec<ScannedEntry>,
        child_gitignore: GitignoreChain,
        mut local_diagnostics: Vec<LocalDiagnostic>,
    ) -> TreeppResult<DirectoryBatch> {
        local_diagnostics.sort_by(LocalDiagnostic::compare);
        let mut diagnostics = Vec::new();
        let mut complete = true;
        for local in local_diagnostics {
            record_or_fail(
                self.error_policy,
                &mut diagnostics,
                &mut complete,
                local.diagnostic,
            )?;
        }
        if self.error_policy == ErrorPolicy::Warn {
            sort_diagnostics(&mut diagnostics);
        }
        Ok(DirectoryBatch {
            files,
            directories,
            child_gitignore,
            diagnostics,
            complete,
        })
    }
}

struct PendingEntry {
    entry: RawDirEntry,
    status: MetadataSnapshot,
}

struct LocalDiagnostic {
    diagnostic: Diagnostic,
    entry_key: Vec<u16>,
    source_order: u64,
}

impl LocalDiagnostic {
    fn new(diagnostic: Diagnostic, entry: &Path, source_order: u64) -> Self {
        Self {
            diagnostic,
            entry_key: entry.as_os_str().encode_wide().collect(),
            source_order,
        }
    }

    fn compare(a: &Self, b: &Self) -> Ordering {
        normalized_windows_units(&a.entry_key)
            .cmp(&normalized_windows_units(&b.entry_key))
            .then_with(|| a.diagnostic.operation.cmp(&b.diagnostic.operation))
            .then_with(|| a.diagnostic.kind.cmp(&b.diagnostic.kind))
            .then_with(|| a.source_order.cmp(&b.source_order))
            .then_with(|| a.diagnostic.message.cmp(&b.diagnostic.message))
            .then_with(|| a.diagnostic.os_code.cmp(&b.diagnostic.os_code))
            .then_with(|| a.entry_key.cmp(&b.entry_key))
    }
}

fn normalized_windows_units(raw: &[u16]) -> Vec<u16> {
    raw.iter()
        .map(|unit| match *unit {
            value if value == u16::from(b'/') => u16::from(b'\\'),
            value if (u16::from(b'A')..=u16::from(b'Z')).contains(&value) => {
                value + u16::from(b'a' - b'A')
            }
            value => value,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap, HashSet};
    use std::ffi::{OsStr, OsString};
    use std::fs;
    use std::io;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    use std::time::{Duration, SystemTime};

    use ignore::gitignore::{Gitignore, GitignoreBuilder};

    use crate::config::{Config, ErrorPolicy};
    use crate::error::{ScanError, TreeppError};

    use super::*;
    use crate::scan::gitignore::GitignoreChain;
    use crate::scan::{DiagnosticKind, DiagnosticOperation, EntryKind, SystemClock};

    const HIDDEN_ATTRIBUTE: u32 = 0x2;
    const DIRECTORY_ATTRIBUTE: u32 = 0x10;
    const REPARSE_ATTRIBUTE: u32 = 0x400;
    static TEST_CLOCK: SystemClock = SystemClock;

    #[derive(Clone)]
    struct ScriptedFailure {
        kind: io::ErrorKind,
        message: &'static str,
    }

    impl ScriptedFailure {
        const fn new(kind: io::ErrorKind, message: &'static str) -> Self {
            Self { kind, message }
        }

        fn into_io(self) -> io::Error {
            io::Error::new(self.kind, self.message)
        }
    }

    #[derive(Clone)]
    struct ScriptedEntry {
        original_index: usize,
        name: OsString,
        path: PathBuf,
    }

    impl ScriptedEntry {
        fn named(parent: &Path, original_index: usize, name: impl Into<OsString>) -> Self {
            let name = name.into();
            Self {
                original_index,
                path: parent.join(&name),
                name,
            }
        }
    }

    #[derive(Clone)]
    enum ScriptedReadItem {
        Entry(ScriptedEntry),
        Error(ScriptedFailure),
    }

    #[derive(Default)]
    struct CallCounts {
        read_directory: HashMap<PathBuf, usize>,
        entry_status: HashMap<PathBuf, usize>,
        read_file: HashMap<PathBuf, usize>,
    }

    #[derive(Default)]
    struct ScriptedReader {
        directories: HashMap<PathBuf, Result<Vec<ScriptedReadItem>, ScriptedFailure>>,
        statuses: HashMap<PathBuf, Result<MetadataSnapshot, ScriptedFailure>>,
        indexed_statuses: HashMap<(PathBuf, usize), Result<MetadataSnapshot, ScriptedFailure>>,
        files: HashMap<PathBuf, Result<Vec<u8>, ScriptedFailure>>,
        calls: Mutex<CallCounts>,
    }

    impl ScriptedReader {
        fn with_directory(mut self, path: &Path, items: Vec<ScriptedReadItem>) -> Self {
            self.directories.insert(path.to_path_buf(), Ok(items));
            self
        }

        fn with_directory_error(mut self, path: &Path, error: ScriptedFailure) -> Self {
            self.directories.insert(path.to_path_buf(), Err(error));
            self
        }

        fn with_status(
            mut self,
            path: &Path,
            status: Result<MetadataSnapshot, ScriptedFailure>,
        ) -> Self {
            self.statuses.insert(path.to_path_buf(), status);
            self
        }

        fn with_indexed_status(
            mut self,
            path: &Path,
            original_index: usize,
            status: Result<MetadataSnapshot, ScriptedFailure>,
        ) -> Self {
            self.indexed_statuses
                .insert((path.to_path_buf(), original_index), status);
            self
        }

        fn with_file(mut self, path: &Path, contents: Result<Vec<u8>, ScriptedFailure>) -> Self {
            self.files.insert(path.to_path_buf(), contents);
            self
        }

        fn read_directory_count(&self, path: &Path) -> usize {
            self.calls
                .lock()
                .unwrap()
                .read_directory
                .get(path)
                .copied()
                .unwrap_or(0)
        }

        fn status_count(&self, path: &Path) -> usize {
            self.calls
                .lock()
                .unwrap()
                .entry_status
                .get(path)
                .copied()
                .unwrap_or(0)
        }

        fn read_file_count(&self, path: &Path) -> usize {
            self.calls
                .lock()
                .unwrap()
                .read_file
                .get(path)
                .copied()
                .unwrap_or(0)
        }
    }

    impl DirectoryReader for ScriptedReader {
        fn read_directory(&self, path: &Path) -> io::Result<DirectoryRead> {
            *self
                .calls
                .lock()
                .unwrap()
                .read_directory
                .entry(path.to_path_buf())
                .or_default() += 1;
            let items = self
                .directories
                .get(path)
                .cloned()
                .unwrap_or_else(|| {
                    Err(ScriptedFailure::new(
                        io::ErrorKind::NotFound,
                        "unscripted directory",
                    ))
                })
                .map_err(ScriptedFailure::into_io)?;
            Ok(DirectoryRead {
                entries: items
                    .into_iter()
                    .map(|item| match item {
                        ScriptedReadItem::Entry(entry) => Ok(RawDirEntry {
                            original_index: entry.original_index,
                            name: entry.name,
                            path: entry.path,
                            platform_entry: None,
                        }),
                        ScriptedReadItem::Error(error) => Err(error.into_io()),
                    })
                    .collect(),
            })
        }

        fn entry_status(&self, entry: &RawDirEntry) -> io::Result<MetadataSnapshot> {
            *self
                .calls
                .lock()
                .unwrap()
                .entry_status
                .entry(entry.path.clone())
                .or_default() += 1;
            self.indexed_statuses
                .get(&(entry.path.clone(), entry.original_index))
                .or_else(|| self.statuses.get(&entry.path))
                .cloned()
                .unwrap_or_else(|| {
                    Err(ScriptedFailure::new(
                        io::ErrorKind::NotFound,
                        "unscripted metadata",
                    ))
                })
                .map_err(ScriptedFailure::into_io)
        }

        fn read_file(&self, path: &Path) -> io::Result<Vec<u8>> {
            *self
                .calls
                .lock()
                .unwrap()
                .read_file
                .entry(path.to_path_buf())
                .or_default() += 1;
            self.files
                .get(path)
                .cloned()
                .unwrap_or_else(|| {
                    Err(ScriptedFailure::new(
                        io::ErrorKind::NotFound,
                        "unscripted file",
                    ))
                })
                .map_err(ScriptedFailure::into_io)
        }
    }

    #[derive(Default)]
    struct ScriptedExclusions {
        excluded: HashSet<PathBuf>,
        failures: HashMap<PathBuf, ScriptedFailure>,
        calls: Mutex<BTreeMap<PathBuf, usize>>,
    }

    impl ScriptedExclusions {
        fn excluding(paths: impl IntoIterator<Item = PathBuf>) -> Self {
            Self {
                excluded: paths.into_iter().collect(),
                ..Self::default()
            }
        }

        fn with_failure(mut self, path: PathBuf, error: ScriptedFailure) -> Self {
            self.failures.insert(path, error);
            self
        }

        fn count(&self, path: &Path) -> usize {
            self.calls.lock().unwrap().get(path).copied().unwrap_or(0)
        }
    }

    impl ExclusionMatcher for ScriptedExclusions {
        fn contains(&self, _parent: &Path, entry: &Path) -> io::Result<bool> {
            *self
                .calls
                .lock()
                .unwrap()
                .entry(entry.to_path_buf())
                .or_default() += 1;
            if let Some(error) = self.failures.get(entry) {
                return Err(error.clone().into_io());
            }
            Ok(self.excluded.contains(entry))
        }
    }

    fn file_status(len: u64) -> MetadataSnapshot {
        MetadataSnapshot {
            kind: EntryKind::File,
            len,
            modified: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(len)),
            created: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(len + 1)),
            is_symlink: false,
            is_reparse_point: false,
            windows_attributes: 0,
        }
    }

    fn directory_status() -> MetadataSnapshot {
        MetadataSnapshot {
            kind: EntryKind::Directory,
            len: 0,
            modified: Some(SystemTime::UNIX_EPOCH),
            created: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1)),
            is_symlink: false,
            is_reparse_point: false,
            windows_attributes: DIRECTORY_ATTRIBUTE,
        }
    }

    fn config_for(root: &Path) -> Config {
        let mut config = Config::with_root(root.to_path_buf());
        config.scan.show_files = true;
        config
    }

    fn services<'a>(
        directories: &'a dyn DirectoryReader,
        exclusions: &'a dyn ExclusionMatcher,
    ) -> ScanServices<'a> {
        ScanServices {
            directories,
            exclusions,
            clock: &TEST_CLOCK,
            gitignore_build: crate::scan::build_gitignore,
        }
    }

    fn entry_names(entries: &[ScannedEntry]) -> Vec<OsString> {
        entries.iter().map(|entry| entry.name.clone()).collect()
    }

    fn scripted_entries(parent: &Path, names: &[OsString]) -> Vec<ScriptedReadItem> {
        names
            .iter()
            .enumerate()
            .map(|(index, name)| {
                ScriptedReadItem::Entry(ScriptedEntry::named(parent, index, name.clone()))
            })
            .collect()
    }

    fn inherited_chain(root: &Path, lines: &[&str]) -> GitignoreChain {
        let mut builder = GitignoreBuilder::new(root);
        for line in lines {
            builder.add_line(None, line).unwrap();
        }
        GitignoreChain::new().with_child(std::sync::Arc::new(builder.build().unwrap()))
    }

    fn diagnostic(error: TreeppError) -> crate::scan::Diagnostic {
        match error {
            TreeppError::Scan(ScanError::DiagnosticFailure { diagnostic }) => diagnostic,
            other => panic!("expected strict diagnostic failure, got {other:?}"),
        }
    }

    fn failed_build(_builder: &GitignoreBuilder) -> Result<Gitignore, ignore::Error> {
        Err(ignore::Error::InvalidDefinition)
    }

    #[test]
    fn directory_reader_filters_and_sorts_one_directory() {
        let root = PathBuf::from(r"C:\fixture");
        let gitignore = root.join(".gitignore");
        let final_output = root.join("tree.json");
        let temp_output = root.join(".tree.tmp");
        let unpaired = OsString::from_wide(&[0xD800, b'.' as u16, b'r' as u16, b's' as u16]);
        let names: Vec<OsString> = vec![
            "hidden.rs".into(),
            "target".into(),
            "build".into(),
            "Alpha.rs".into(),
            "alpha.rs".into(),
            "keep.tmp".into(),
            "drop.tmp".into(),
            "excluded.bak".into(),
            "file-link.rs".into(),
            "docs".into(),
            "junction".into(),
            "树.rs".into(),
            unpaired.clone(),
            ".gitignore".into(),
            "tree.json".into(),
            ".tree.tmp".into(),
        ];
        let mut reader =
            ScriptedReader::default().with_directory(&root, scripted_entries(&root, &names));
        for (index, name) in names.iter().enumerate() {
            let path = root.join(name);
            if path == final_output || path == temp_output {
                continue;
            }
            let mut status = match name.to_string_lossy().as_ref() {
                "target" | "docs" | "junction" => directory_status(),
                _ => file_status((index + 1) as u64),
            };
            if name == OsStr::new("hidden.rs") {
                status.windows_attributes |= HIDDEN_ATTRIBUTE;
            }
            if name == OsStr::new("file-link.rs") {
                status.is_symlink = true;
                status.is_reparse_point = true;
                status.windows_attributes |= REPARSE_ATTRIBUTE;
            }
            if name == OsStr::new("junction") {
                status.is_reparse_point = true;
                status.windows_attributes |= REPARSE_ATTRIBUTE;
            }
            reader = reader.with_status(&path, Ok(status));
        }
        reader = reader.with_file(
            &gitignore,
            Ok("\u{feff}!keep.tmp\n*.log\n".as_bytes().to_vec()),
        );
        let exclusions = ScriptedExclusions::excluding([final_output.clone(), temp_output.clone()]);
        let mut config = config_for(&root);
        config.scan.auto_exclude = true;
        config.scan.respect_gitignore = true;
        config.matching.include_patterns =
            vec!["*.rs".to_string(), "*.tmp".to_string(), "build".to_string()];
        config.matching.exclude_patterns = vec!["*.bak".to_string()];
        config.render.show_size = true;
        config.render.show_date = true;
        let kernel = DirectoryKernel::new(&config, &services(&reader, &exclusions)).unwrap();
        let inherited = inherited_chain(&root, &["*.tmp"]);

        let batch = kernel.read_directory_batch(&root, 0, &inherited).unwrap();

        assert_eq!(
            entry_names(&batch.files),
            vec![
                OsString::from("Alpha.rs"),
                OsString::from("alpha.rs"),
                OsString::from("build"),
                OsString::from("file-link.rs"),
                OsString::from("keep.tmp"),
                OsString::from("树.rs"),
                unpaired,
            ]
        );
        assert_eq!(
            entry_names(&batch.directories),
            vec![OsString::from("docs"), OsString::from("junction")]
        );
        assert!(batch.complete);
        assert!(batch.diagnostics.is_empty());
        assert_eq!(reader.read_directory_count(&root), 1);
        assert_eq!(reader.read_file_count(&gitignore), 1);
        assert_eq!(reader.status_count(&final_output), 0);
        assert_eq!(reader.status_count(&temp_output), 0);
        assert_eq!(exclusions.count(&final_output), 1);
        assert_eq!(exclusions.count(&temp_output), 1);
        for name in &names {
            let path = root.join(name);
            assert_eq!(exclusions.count(&path), 1, "exclusion count for {name:?}");
            if path != final_output && path != temp_output {
                assert_eq!(reader.status_count(&path), 1, "status count for {name:?}");
            }
        }
        let alpha = batch
            .files
            .iter()
            .find(|entry| entry.name == OsStr::new("Alpha.rs"))
            .unwrap();
        assert_eq!(alpha.metadata.size, 4);
        assert_eq!(
            alpha.metadata.modified,
            Some(SystemTime::UNIX_EPOCH + Duration::from_secs(4))
        );
        assert_eq!(
            alpha.metadata.created,
            Some(SystemTime::UNIX_EPOCH + Duration::from_secs(5))
        );
        assert!(
            !batch
                .files
                .iter()
                .find(|entry| entry.name == OsStr::new("file-link.rs"))
                .unwrap()
                .can_recurse
        );
        assert!(
            !batch
                .directories
                .iter()
                .find(|entry| entry.name == OsStr::new("junction"))
                .unwrap()
                .can_recurse
        );
        assert!(
            batch
                .directories
                .iter()
                .find(|entry| entry.name == OsStr::new("docs"))
                .unwrap()
                .can_recurse
        );
        assert!(
            batch
                .child_gitignore
                .is_ignored(&root.join("later.log"), false)
        );
        assert!(
            !batch
                .child_gitignore
                .is_ignored(&root.join("keep.tmp"), false)
        );
    }

    #[test]
    fn directory_reader_reads_once_and_statuses_each_retained_entry_once() {
        let root = PathBuf::from(r"C:\fixture");
        let names = vec![OsString::from("a.txt"), OsString::from("hidden.txt")];
        let hidden = root.join("hidden.txt");
        let reader = ScriptedReader::default()
            .with_directory(&root, scripted_entries(&root, &names))
            .with_status(&root.join("a.txt"), Ok(file_status(1)))
            .with_status(
                &hidden,
                Ok(MetadataSnapshot {
                    windows_attributes: HIDDEN_ATTRIBUTE,
                    ..file_status(2)
                }),
            );
        let exclusions = ScriptedExclusions::default();
        let kernel =
            DirectoryKernel::new(&config_for(&root), &services(&reader, &exclusions)).unwrap();

        let batch = kernel
            .read_directory_batch(&root, 0, &GitignoreChain::new())
            .unwrap();

        assert_eq!(entry_names(&batch.files), vec![OsString::from("a.txt")]);
        assert_eq!(reader.read_directory_count(&root), 1);
        assert_eq!(reader.status_count(&root.join("a.txt")), 1);
        assert_eq!(reader.status_count(&hidden), 1);
        assert_eq!(reader.read_file_count(&root.join(".gitignore")), 0);
    }

    #[test]
    fn directory_reader_excludes_outputs_before_metadata() {
        let root = PathBuf::from(r"C:\fixture");
        let final_output = root.join("tree.txt");
        let temp_output = root.join(".tree.tmp");
        let names = vec![OsString::from("tree.txt"), OsString::from(".tree.tmp")];
        let reader =
            ScriptedReader::default().with_directory(&root, scripted_entries(&root, &names));
        let exclusions = ScriptedExclusions::excluding([final_output.clone(), temp_output.clone()]);
        let kernel =
            DirectoryKernel::new(&config_for(&root), &services(&reader, &exclusions)).unwrap();

        let batch = kernel
            .read_directory_batch(&root, 0, &GitignoreChain::new())
            .unwrap();

        assert!(batch.files.is_empty());
        assert_eq!(reader.status_count(&final_output), 0);
        assert_eq!(reader.status_count(&temp_output), 0);

        let bad = root.join("bad.txt");
        let bad_reader = ScriptedReader::default()
            .with_directory(
                &root,
                vec![ScriptedReadItem::Entry(ScriptedEntry::named(
                    &root, 0, "bad.txt",
                ))],
            )
            .with_status(&bad, Ok(file_status(1)));
        let bad_exclusions = ScriptedExclusions::default().with_failure(
            bad.clone(),
            ScriptedFailure::new(io::ErrorKind::PermissionDenied, "identity denied"),
        );
        let bad_kernel =
            DirectoryKernel::new(&config_for(&root), &services(&bad_reader, &bad_exclusions))
                .unwrap();
        let error = bad_kernel
            .read_directory_batch(&root, 0, &GitignoreChain::new())
            .unwrap_err();
        assert!(matches!(
            error,
            TreeppError::Scan(ScanError::ExclusionIdentityFailed { path, .. }) if path == bad
        ));
        assert_eq!(bad_reader.status_count(&bad), 0);
    }

    #[test]
    fn directory_reader_auto_excludes_directories_not_same_named_files() {
        let root = PathBuf::from(r"C:\fixture");
        let file_target = root.join("file-target");
        let dir_target = root.join("dir-target");
        let file_build = root.join("file-build");
        let dir_build = root.join("dir-build");
        let items = vec![
            ScriptedReadItem::Entry(ScriptedEntry {
                original_index: 0,
                name: "target".into(),
                path: file_target.clone(),
            }),
            ScriptedReadItem::Entry(ScriptedEntry {
                original_index: 1,
                name: "target".into(),
                path: dir_target.clone(),
            }),
            ScriptedReadItem::Entry(ScriptedEntry {
                original_index: 2,
                name: "build".into(),
                path: file_build.clone(),
            }),
            ScriptedReadItem::Entry(ScriptedEntry {
                original_index: 3,
                name: "build".into(),
                path: dir_build.clone(),
            }),
        ];
        let reader = ScriptedReader::default()
            .with_directory(&root, items)
            .with_status(&file_target, Ok(file_status(1)))
            .with_status(&dir_target, Ok(directory_status()))
            .with_status(&file_build, Ok(file_status(2)))
            .with_status(&dir_build, Ok(directory_status()));
        let exclusions = ScriptedExclusions::default();
        let mut config = config_for(&root);
        config.scan.auto_exclude = true;
        let kernel = DirectoryKernel::new(&config, &services(&reader, &exclusions)).unwrap();

        let batch = kernel
            .read_directory_batch(&root, 0, &GitignoreChain::new())
            .unwrap();

        assert_eq!(
            entry_names(&batch.files),
            vec![OsString::from("build"), OsString::from("target")]
        );
        assert!(batch.directories.is_empty());
        assert_eq!(reader.status_count(&file_target), 1);
        assert_eq!(reader.status_count(&dir_target), 1);
        assert_eq!(reader.status_count(&file_build), 1);
        assert_eq!(reader.status_count(&dir_build), 1);
    }

    #[test]
    fn directory_reader_inherited_ignore_and_local_negation_compose() {
        let root = PathBuf::from(r"C:\fixture");
        let gitignore = root.join(".gitignore");
        let names = vec![
            OsString::from(".gitignore"),
            OsString::from("keep.tmp"),
            OsString::from("drop.tmp"),
            OsString::from("local.log"),
        ];
        let reader = ScriptedReader::default()
            .with_directory(&root, scripted_entries(&root, &names))
            .with_status(&gitignore, Ok(file_status(1)))
            .with_status(&root.join("keep.tmp"), Ok(file_status(2)))
            .with_status(&root.join("drop.tmp"), Ok(file_status(3)))
            .with_status(&root.join("local.log"), Ok(file_status(4)))
            .with_file(&gitignore, Ok(b"!keep.tmp\n*.log\n".to_vec()));
        let exclusions = ScriptedExclusions::default();
        let mut config = config_for(&root);
        config.scan.respect_gitignore = true;
        config.matching.exclude_patterns = vec![".gitignore".to_string()];
        let kernel = DirectoryKernel::new(&config, &services(&reader, &exclusions)).unwrap();

        let batch = kernel
            .read_directory_batch(&root, 0, &inherited_chain(&root, &["*.tmp"]))
            .unwrap();

        assert_eq!(entry_names(&batch.files), vec![OsString::from("keep.tmp")]);
        assert_eq!(reader.read_file_count(&gitignore), 1);
        assert!(
            !batch
                .child_gitignore
                .is_ignored(&root.join("keep.tmp"), false)
        );
        assert!(
            batch
                .child_gitignore
                .is_ignored(&root.join("drop.tmp"), false)
        );
        assert!(
            batch
                .child_gitignore
                .is_ignored(&root.join("local.log"), false)
        );
    }

    #[test]
    fn directory_reader_uses_only_exact_gitignore_name_independent_of_raw_order() {
        let root = PathBuf::from(r"C:\fixture");
        let exact_gitignore = root.join(".gitignore");
        let case_variant = root.join(".GITIGNORE");
        let keep = root.join("keep.tmp");
        let drop = root.join("drop.tmp");
        let exact_entry =
            ScriptedReadItem::Entry(ScriptedEntry::named(&root, 9, OsString::from(".gitignore")));
        let variant_entry =
            ScriptedReadItem::Entry(ScriptedEntry::named(&root, 2, OsString::from(".GITIGNORE")));
        let run = |items: Vec<ScriptedReadItem>| {
            let reader = ScriptedReader::default()
                .with_directory(&root, items)
                .with_status(&exact_gitignore, Ok(file_status(1)))
                .with_status(&case_variant, Ok(file_status(2)))
                .with_status(&keep, Ok(file_status(3)))
                .with_status(&drop, Ok(file_status(4)))
                .with_file(&exact_gitignore, Ok(b"!keep.tmp\n".to_vec()))
                .with_file(&case_variant, Ok(b"!drop.tmp\n".to_vec()));
            let exclusions = ScriptedExclusions::default();
            let mut config = config_for(&root);
            config.scan.respect_gitignore = true;
            let batch = DirectoryKernel::new(&config, &services(&reader, &exclusions))
                .unwrap()
                .read_directory_batch(&root, 0, &inherited_chain(&root, &["*.tmp"]))
                .unwrap();

            assert_eq!(reader.read_file_count(&exact_gitignore), 1);
            assert_eq!(reader.read_file_count(&case_variant), 0);
            assert!(
                !batch
                    .child_gitignore
                    .is_ignored(&root.join("keep.tmp"), false)
            );
            assert!(
                batch
                    .child_gitignore
                    .is_ignored(&root.join("drop.tmp"), false)
            );
            entry_names(&batch.files)
        };

        let keep_entry =
            ScriptedReadItem::Entry(ScriptedEntry::named(&root, 5, OsString::from("keep.tmp")));
        let drop_entry =
            ScriptedReadItem::Entry(ScriptedEntry::named(&root, 6, OsString::from("drop.tmp")));
        let forward = run(vec![
            exact_entry.clone(),
            variant_entry.clone(),
            keep_entry.clone(),
            drop_entry.clone(),
        ]);
        let reversed = run(vec![drop_entry, keep_entry, variant_entry, exact_entry]);

        assert_eq!(forward, reversed);
        assert_eq!(
            forward,
            vec![
                OsString::from(".GITIGNORE"),
                OsString::from(".gitignore"),
                OsString::from("keep.tmp"),
            ]
        );
    }

    #[test]
    fn directory_reader_reports_gitignore_read_parse_and_build_separately() {
        let root = PathBuf::from(r"C:\fixture");
        let gitignore = root.join(".gitignore");
        let fixture = |contents: Result<Vec<u8>, ScriptedFailure>| {
            ScriptedReader::default()
                .with_directory(
                    &root,
                    vec![ScriptedReadItem::Entry(ScriptedEntry::named(
                        &root,
                        0,
                        ".gitignore",
                    ))],
                )
                .with_status(&gitignore, Ok(file_status(1)))
                .with_file(&gitignore, contents)
        };
        let exclusions = ScriptedExclusions::default();
        let mut config = config_for(&root);
        config.scan.respect_gitignore = true;
        config.scan.error_policy = ErrorPolicy::Warn;

        let read_reader = fixture(Err(ScriptedFailure::new(
            io::ErrorKind::PermissionDenied,
            "gitignore denied",
        )));
        let read_batch = DirectoryKernel::new(&config, &services(&read_reader, &exclusions))
            .unwrap()
            .read_directory_batch(&root, 0, &GitignoreChain::new())
            .unwrap();
        assert_eq!(read_batch.diagnostics.len(), 1);
        assert_eq!(
            read_batch.diagnostics[0].operation,
            DiagnosticOperation::GitignoreRead
        );
        assert_eq!(
            read_batch.diagnostics[0].kind,
            DiagnosticKind::PermissionDenied
        );

        let parse_reader = fixture(Ok(vec![0xFF, 0xFE]));
        let parse_batch = DirectoryKernel::new(&config, &services(&parse_reader, &exclusions))
            .unwrap()
            .read_directory_batch(&root, 0, &GitignoreChain::new())
            .unwrap();
        assert_eq!(parse_batch.diagnostics.len(), 1);
        assert_eq!(
            parse_batch.diagnostics[0].operation,
            DiagnosticOperation::GitignoreParse
        );
        assert_eq!(parse_batch.diagnostics[0].kind, DiagnosticKind::InvalidData);

        let drop_tmp = root.join("drop.tmp");
        let partial_reader = ScriptedReader::default()
            .with_directory(
                &root,
                vec![
                    ScriptedReadItem::Entry(ScriptedEntry::named(&root, 0, ".gitignore")),
                    ScriptedReadItem::Entry(ScriptedEntry::named(&root, 1, "drop.tmp")),
                ],
            )
            .with_status(
                &gitignore,
                Err(ScriptedFailure::new(
                    io::ErrorKind::NotFound,
                    "gitignore metadata raced",
                )),
            )
            .with_status(&drop_tmp, Ok(file_status(2)))
            .with_file(&gitignore, Ok(b"*.tmp\n[z-a]\n".to_vec()));
        let partial_batch = DirectoryKernel::new(&config, &services(&partial_reader, &exclusions))
            .unwrap()
            .read_directory_batch(&root, 0, &GitignoreChain::new())
            .unwrap();
        assert_eq!(
            partial_batch
                .diagnostics
                .iter()
                .map(|diagnostic| diagnostic.operation)
                .collect::<Vec<_>>(),
            vec![
                DiagnosticOperation::Metadata,
                DiagnosticOperation::GitignoreParse,
            ]
        );
        assert!(partial_batch.child_gitignore.is_ignored(&drop_tmp, false));
        assert!(partial_batch.files.is_empty());
        assert_eq!(partial_reader.status_count(&gitignore), 1);
        assert_eq!(partial_reader.read_file_count(&gitignore), 1);

        let build_reader = fixture(Ok(b"*.tmp\n".to_vec()));
        let inherited = inherited_chain(&root, &["*.log"]);
        let build_services = ScanServices {
            directories: &build_reader,
            exclusions: &exclusions,
            clock: &TEST_CLOCK,
            gitignore_build: failed_build,
        };
        let build_batch = DirectoryKernel::new(&config, &build_services)
            .unwrap()
            .read_directory_batch(&root, 0, &inherited)
            .unwrap();
        assert_eq!(build_batch.diagnostics.len(), 1);
        assert_eq!(
            build_batch.diagnostics[0].operation,
            DiagnosticOperation::GitignoreBuild
        );
        assert!(
            build_batch
                .child_gitignore
                .is_ignored(&root.join("inherited.log"), false)
        );
        assert!(
            !build_batch
                .child_gitignore
                .is_ignored(&root.join("discarded.tmp"), false)
        );
        assert!(!read_batch.complete);
        assert!(!parse_batch.complete);
        assert!(!partial_batch.complete);
        assert!(!build_batch.complete);
        assert_eq!(read_reader.read_file_count(&gitignore), 1);
        assert_eq!(parse_reader.read_file_count(&gitignore), 1);
        assert_eq!(build_reader.read_file_count(&gitignore), 1);
    }

    #[test]
    fn directory_reader_gitignore_strict_uses_numeric_source_line_order() {
        let root = PathBuf::from(r"C:\fixture");
        let gitignore = root.join(".gitignore");
        let lines = [
            "*.tmp", "[z-a]two", "# 3", "# 4", "# 5", "# 6", "# 7", "# 8", "# 9", "[z-a]ten",
        ];
        let reader = ScriptedReader::default()
            .with_directory(
                &root,
                vec![ScriptedReadItem::Entry(ScriptedEntry::named(
                    &root,
                    0,
                    ".gitignore",
                ))],
            )
            .with_status(&gitignore, Ok(file_status(1)))
            .with_file(&gitignore, Ok(lines.join("\n").into_bytes()));
        let exclusions = ScriptedExclusions::default();
        let mut config = config_for(&root);
        config.scan.respect_gitignore = true;
        config.scan.error_policy = ErrorPolicy::Strict;
        let kernel = DirectoryKernel::new(&config, &services(&reader, &exclusions)).unwrap();

        let first = diagnostic(
            kernel
                .read_directory_batch(&root, 0, &GitignoreChain::new())
                .unwrap_err(),
        );

        assert_eq!(first.path, gitignore);
        assert_eq!(first.operation, DiagnosticOperation::GitignoreParse);
        assert!(
            first.message.starts_with("line 2:"),
            "numeric source order selected the wrong rule: {}",
            first.message
        );
    }

    #[test]
    fn directory_reader_error_policy_matrix_is_exact() {
        let root = PathBuf::from(r"C:\fixture");
        let bad_meta = root.join("z.txt");
        let items = vec![
            ScriptedReadItem::Entry(ScriptedEntry::named(&root, 0, "z.txt")),
            ScriptedReadItem::Error(ScriptedFailure::new(
                io::ErrorKind::PermissionDenied,
                "iterator denied",
            )),
        ];
        for (policy, expected_diagnostics) in
            [(ErrorPolicy::Warn, 2usize), (ErrorPolicy::Ignore, 0usize)]
        {
            let reader = ScriptedReader::default()
                .with_directory(&root, items.clone())
                .with_status(
                    &bad_meta,
                    Err(ScriptedFailure::new(
                        io::ErrorKind::NotFound,
                        "metadata vanished",
                    )),
                );
            let exclusions = ScriptedExclusions::default();
            let mut config = config_for(&root);
            config.scan.error_policy = policy;
            let batch = DirectoryKernel::new(&config, &services(&reader, &exclusions))
                .unwrap()
                .read_directory_batch(&root, 1, &GitignoreChain::new())
                .unwrap();
            assert!(!batch.complete);
            assert_eq!(batch.diagnostics.len(), expected_diagnostics);
            if policy == ErrorPolicy::Warn {
                assert_eq!(
                    batch
                        .diagnostics
                        .iter()
                        .map(|diagnostic| diagnostic.operation)
                        .collect::<Vec<_>>(),
                    vec![
                        DiagnosticOperation::ReadEntry,
                        DiagnosticOperation::Metadata,
                    ]
                );
            }
        }

        let strict_reader = ScriptedReader::default()
            .with_directory(&root, items)
            .with_status(
                &bad_meta,
                Err(ScriptedFailure::new(
                    io::ErrorKind::NotFound,
                    "metadata vanished",
                )),
            );
        let exclusions = ScriptedExclusions::default();
        let mut strict_config = config_for(&root);
        strict_config.scan.error_policy = ErrorPolicy::Strict;
        let strict = diagnostic(
            DirectoryKernel::new(&strict_config, &services(&strict_reader, &exclusions))
                .unwrap()
                .read_directory_batch(&root, 1, &GitignoreChain::new())
                .unwrap_err(),
        );
        assert_eq!(strict.operation, DiagnosticOperation::ReadEntry);

        for policy in [ErrorPolicy::Strict, ErrorPolicy::Warn, ErrorPolicy::Ignore] {
            let open_reader = ScriptedReader::default().with_directory_error(
                &root,
                ScriptedFailure::new(io::ErrorKind::PermissionDenied, "root denied"),
            );
            let mut config = config_for(&root);
            config.scan.error_policy = policy;
            let error = DirectoryKernel::new(&config, &services(&open_reader, &exclusions))
                .unwrap()
                .read_directory_batch(&root, 0, &GitignoreChain::new())
                .unwrap_err();
            assert!(matches!(
                error,
                TreeppError::Scan(ScanError::PermissionDenied { path }) if path == root
            ));
        }

        let missing_reader = ScriptedReader::default().with_directory_error(
            &root,
            ScriptedFailure::new(io::ErrorKind::NotFound, "root vanished"),
        );
        let missing =
            DirectoryKernel::new(&config_for(&root), &services(&missing_reader, &exclusions))
                .unwrap()
                .read_directory_batch(&root, 0, &GitignoreChain::new())
                .unwrap_err();
        assert!(matches!(
            missing,
            TreeppError::Scan(ScanError::PathNotFound { path }) if path == root
        ));

        for policy in [ErrorPolicy::Strict, ErrorPolicy::Warn, ErrorPolicy::Ignore] {
            let nested_reader = ScriptedReader::default().with_directory_error(
                &root,
                ScriptedFailure::new(io::ErrorKind::PermissionDenied, "nested denied"),
            );
            let mut nested_config = config_for(&root);
            nested_config.scan.error_policy = policy;
            let nested_result =
                DirectoryKernel::new(&nested_config, &services(&nested_reader, &exclusions))
                    .unwrap()
                    .read_directory_batch(&root, 1, &GitignoreChain::new());
            if policy == ErrorPolicy::Strict {
                let nested = diagnostic(nested_result.unwrap_err());
                assert_eq!(nested.operation, DiagnosticOperation::ReadDirectory);
                assert_eq!(nested.kind, DiagnosticKind::PermissionDenied);
                continue;
            }
            let nested = nested_result.unwrap();
            assert!(nested.files.is_empty());
            assert!(nested.directories.is_empty());
            assert!(!nested.complete);
            let expected = usize::from(policy == ErrorPolicy::Warn);
            assert_eq!(nested.diagnostics.len(), expected);
            if policy == ErrorPolicy::Warn {
                assert_eq!(
                    nested.diagnostics[0].operation,
                    DiagnosticOperation::ReadDirectory
                );
            }
        }
    }

    #[test]
    fn directory_reader_strict_error_is_independent_of_raw_entry_order() {
        let root = PathBuf::from(r"C:\fixture");
        let alpha = ScriptedEntry::named(&root, 7, "alpha.txt");
        let beta = ScriptedEntry::named(&root, 2, "beta.txt");
        let run = |items: Vec<ScriptedReadItem>| {
            let reader = ScriptedReader::default()
                .with_directory(&root, items)
                .with_status(
                    &alpha.path,
                    Err(ScriptedFailure::new(
                        io::ErrorKind::PermissionDenied,
                        "alpha denied",
                    )),
                )
                .with_status(
                    &beta.path,
                    Err(ScriptedFailure::new(
                        io::ErrorKind::NotFound,
                        "beta vanished",
                    )),
                );
            let exclusions = ScriptedExclusions::default();
            let mut config = config_for(&root);
            config.scan.error_policy = ErrorPolicy::Strict;
            diagnostic(
                DirectoryKernel::new(&config, &services(&reader, &exclusions))
                    .unwrap()
                    .read_directory_batch(&root, 1, &GitignoreChain::new())
                    .unwrap_err(),
            )
        };

        let forward = run(vec![
            ScriptedReadItem::Entry(beta.clone()),
            ScriptedReadItem::Entry(alpha.clone()),
        ]);
        let reverse = run(vec![
            ScriptedReadItem::Entry(alpha.clone()),
            ScriptedReadItem::Entry(beta.clone()),
        ]);

        assert_eq!(forward, reverse);
        assert_eq!(forward.path, alpha.path);
        assert_eq!(forward.operation, DiagnosticOperation::Metadata);

        let duplicate_path = root.join("duplicate.txt");
        let duplicate_run = |items: Vec<ScriptedReadItem>| {
            let reader = ScriptedReader::default()
                .with_directory(&root, items)
                .with_indexed_status(
                    &duplicate_path,
                    90,
                    Err(ScriptedFailure::new(
                        io::ErrorKind::InvalidData,
                        "alpha message",
                    )),
                )
                .with_indexed_status(
                    &duplicate_path,
                    1,
                    Err(ScriptedFailure::new(
                        io::ErrorKind::InvalidData,
                        "zeta message",
                    )),
                );
            let exclusions = ScriptedExclusions::default();
            let mut config = config_for(&root);
            config.scan.error_policy = ErrorPolicy::Strict;
            diagnostic(
                DirectoryKernel::new(&config, &services(&reader, &exclusions))
                    .unwrap()
                    .read_directory_batch(&root, 1, &GitignoreChain::new())
                    .unwrap_err(),
            )
        };
        let late_alpha = ScriptedReadItem::Entry(ScriptedEntry {
            original_index: 90,
            name: "duplicate.txt".into(),
            path: duplicate_path.clone(),
        });
        let early_zeta = ScriptedReadItem::Entry(ScriptedEntry {
            original_index: 1,
            name: "duplicate.txt".into(),
            path: duplicate_path.clone(),
        });
        let duplicate_forward = duplicate_run(vec![early_zeta.clone(), late_alpha.clone()]);
        let duplicate_reverse = duplicate_run(vec![late_alpha, early_zeta]);
        assert_eq!(duplicate_forward, duplicate_reverse);
        assert_eq!(duplicate_forward.path, duplicate_path);
        assert_eq!(duplicate_forward.message, "alpha message");
    }

    #[test]
    fn directory_reader_preserves_and_orders_unpaired_utf16_names() {
        let root = PathBuf::from(r"C:\fixture");
        let high = OsString::from_wide(&[0xD801]);
        let low = OsString::from_wide(&[0xD800]);
        let names = vec![high.clone(), OsString::from("z"), low.clone()];
        let mut reader =
            ScriptedReader::default().with_directory(&root, scripted_entries(&root, &names));
        for (index, name) in names.iter().enumerate() {
            reader = reader.with_status(&root.join(name), Ok(file_status(index as u64)));
        }
        let exclusions = ScriptedExclusions::default();
        let kernel =
            DirectoryKernel::new(&config_for(&root), &services(&reader, &exclusions)).unwrap();

        let batch = kernel
            .read_directory_batch(&root, 0, &GitignoreChain::new())
            .unwrap();

        assert_eq!(
            entry_names(&batch.files),
            vec![OsString::from("z"), low.clone(), high.clone()]
        );
        assert_eq!(
            batch.files[1].name.encode_wide().collect::<Vec<_>>(),
            vec![0xD800]
        );
        assert_eq!(
            batch.files[2].name.encode_wide().collect::<Vec<_>>(),
            vec![0xD801]
        );
        assert!(batch.files[1].name.to_str().is_none());

        let mut reverse_config = config_for(&root);
        reverse_config.render.reverse_sort = true;
        let reverse_kernel =
            DirectoryKernel::new(&reverse_config, &services(&reader, &exclusions)).unwrap();
        let reverse = reverse_kernel
            .read_directory_batch(&root, 0, &GitignoreChain::new())
            .unwrap();
        assert_eq!(
            entry_names(&reverse.files),
            vec![high, low, OsString::from("z")]
        );
    }

    #[test]
    fn directory_reader_reverse_reverses_identical_raw_name_index_order() {
        let root = PathBuf::from(r"C:\fixture");
        let repeated_name = OsString::from_wide(&[
            b'S' as u16,
            b'a' as u16,
            b'm' as u16,
            b'e' as u16,
            b'.' as u16,
            b't' as u16,
            b'x' as u16,
            b't' as u16,
        ]);
        let repeated_path = root.join(&repeated_name);
        let items = vec![
            ScriptedReadItem::Entry(ScriptedEntry::named(&root, 7, repeated_name.clone())),
            ScriptedReadItem::Entry(ScriptedEntry::named(&root, 12, repeated_name.clone())),
            ScriptedReadItem::Entry(ScriptedEntry::named(&root, 1, repeated_name.clone())),
        ];
        let reader = ScriptedReader::default()
            .with_directory(&root, items)
            .with_status(&repeated_path, Ok(file_status(1)));
        let exclusions = ScriptedExclusions::default();
        let indices = |reverse| {
            let mut config = config_for(&root);
            config.render.reverse_sort = reverse;
            DirectoryKernel::new(&config, &services(&reader, &exclusions))
                .unwrap()
                .read_directory_batch(&root, 0, &GitignoreChain::new())
                .unwrap()
                .files
                .into_iter()
                .map(|entry| {
                    assert_eq!(
                        entry.name.encode_wide().collect::<Vec<_>>(),
                        [
                            b'S' as u16,
                            b'a' as u16,
                            b'm' as u16,
                            b'e' as u16,
                            b'.' as u16,
                            b't' as u16,
                            b'x' as u16,
                            b't' as u16,
                        ]
                    );
                    entry.original_index
                })
                .collect::<Vec<_>>()
        };

        assert_eq!(indices(false), vec![1, 7, 12]);
        assert_eq!(indices(true), vec![12, 7, 1]);
    }

    #[test]
    fn directory_reader_marks_directory_reparse_points_non_recursive() {
        let root = PathBuf::from(r"C:\fixture");
        let file_link = root.join("file-link.txt");
        let directory_link = root.join("directory-link");
        let reader = ScriptedReader::default()
            .with_directory(
                &root,
                vec![
                    ScriptedReadItem::Entry(ScriptedEntry::named(&root, 0, "file-link.txt")),
                    ScriptedReadItem::Entry(ScriptedEntry::named(&root, 1, "directory-link")),
                ],
            )
            .with_status(
                &file_link,
                Ok(MetadataSnapshot {
                    is_symlink: true,
                    is_reparse_point: true,
                    windows_attributes: REPARSE_ATTRIBUTE,
                    ..file_status(11)
                }),
            )
            .with_status(
                &directory_link,
                Ok(MetadataSnapshot {
                    is_symlink: true,
                    is_reparse_point: true,
                    windows_attributes: DIRECTORY_ATTRIBUTE | REPARSE_ATTRIBUTE,
                    ..directory_status()
                }),
            );
        let exclusions = ScriptedExclusions::default();
        let kernel =
            DirectoryKernel::new(&config_for(&root), &services(&reader, &exclusions)).unwrap();

        let batch = kernel
            .read_directory_batch(&root, 0, &GitignoreChain::new())
            .unwrap();

        assert_eq!(
            entry_names(&batch.files),
            vec![OsString::from("file-link.txt")]
        );
        assert_eq!(
            entry_names(&batch.directories),
            vec![OsString::from("directory-link")]
        );
        assert!(!batch.files[0].can_recurse);
        assert!(!batch.directories[0].can_recurse);
    }

    #[test]
    fn directory_reader_std_adapter_preserves_entries_metadata_and_bytes() {
        let root = tempfile::tempdir().unwrap();
        let file_path = root.path().join("payload.bin");
        let directory_path = root.path().join("child");
        let payload = b"\x00treepp\xff";
        fs::write(&file_path, payload).unwrap();
        fs::create_dir(&directory_path).unwrap();
        let adapter = StdDirectoryReader;

        let read = adapter.read_directory(root.path()).unwrap();
        let entries = read
            .entries
            .into_iter()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();

        assert_eq!(entries.len(), 2);
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.original_index)
                .collect::<HashSet<_>>(),
            HashSet::from([0, 1])
        );
        let file = entries
            .iter()
            .find(|entry| entry.name == OsStr::new("payload.bin"))
            .unwrap();
        let directory = entries
            .iter()
            .find(|entry| entry.name == OsStr::new("child"))
            .unwrap();
        assert_eq!(file.path, file_path);
        assert_eq!(directory.path, directory_path);
        assert!(entries.iter().all(|entry| entry.platform_entry.is_some()));
        assert!(file.clone().platform_entry.is_none());

        let file_status = adapter.entry_status(file).unwrap();
        assert_eq!(file_status.kind, EntryKind::File);
        assert_eq!(file_status.len, payload.len() as u64);
        assert!(file_status.modified.is_some());
        assert!(file_status.created.is_some());
        assert!(!file_status.is_symlink);
        assert!(!file_status.is_reparse_point);
        assert_eq!(file_status.windows_attributes & DIRECTORY_ATTRIBUTE, 0);

        let directory_status = adapter.entry_status(directory).unwrap();
        assert_eq!(directory_status.kind, EntryKind::Directory);
        assert!(directory_status.modified.is_some());
        assert!(directory_status.created.is_some());
        assert!(!directory_status.is_symlink);
        assert!(!directory_status.is_reparse_point);
        assert_ne!(directory_status.windows_attributes & DIRECTORY_ATTRIBUTE, 0);
        assert_eq!(adapter.read_file(&file_path).unwrap(), payload);
    }

    #[test]
    fn directory_reader_compiles_patterns_once_per_kernel() {
        let root = PathBuf::from(r"C:\fixture");
        let child = root.join("child");
        let root_names = vec![OsString::from("one.rs"), OsString::from("one.txt")];
        let child_names = vec![OsString::from("two.rs"), OsString::from("two.txt")];
        let mut reader = ScriptedReader::default()
            .with_directory(&root, scripted_entries(&root, &root_names))
            .with_directory(&child, scripted_entries(&child, &child_names));
        for path in [
            root.join("one.rs"),
            root.join("one.txt"),
            child.join("two.rs"),
            child.join("two.txt"),
        ] {
            reader = reader.with_status(&path, Ok(file_status(1)));
        }
        let exclusions = ScriptedExclusions::default();
        let mut config = config_for(&root);
        config.matching.include_patterns = vec!["*.rs".to_string()];
        let kernel = DirectoryKernel::new(&config, &services(&reader, &exclusions)).unwrap();
        config.matching.include_patterns = vec!["[".to_string()];
        drop(config);

        let first = kernel
            .read_directory_batch(&root, 0, &GitignoreChain::new())
            .unwrap();
        let second = kernel
            .read_directory_batch(&child, 1, &GitignoreChain::new())
            .unwrap();

        assert_eq!(entry_names(&first.files), vec![OsString::from("one.rs")]);
        assert_eq!(entry_names(&second.files), vec![OsString::from("two.rs")]);
        assert_eq!(reader.read_directory_count(&root), 1);
        assert_eq!(reader.read_directory_count(&child), 1);
    }
}
