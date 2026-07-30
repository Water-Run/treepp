use std::path::Path;

use crate::config::Config;
use crate::error::{TreeppError, TreeppResult};

use super::gitignore::GitignoreChain;
use super::model::{
    ActiveScanTimer, Diagnostic, EntryKind, StreamControl, StreamEntry, StreamEvent, VisibleStats,
};
use super::reader::{DirectoryKernel, ScannedEntry};

pub(super) struct StreamingState {
    pub(super) visible_stats: VisibleStats,
    pub(super) diagnostics: Vec<Diagnostic>,
    pub(super) complete: bool,
}

impl StreamingState {
    pub(super) fn new() -> Self {
        Self {
            visible_stats: VisibleStats::default(),
            diagnostics: Vec::new(),
            complete: true,
        }
    }
}

pub(super) fn walk<F>(
    config: &Config,
    kernel: &DirectoryKernel<'_>,
    timer: &mut ActiveScanTimer<'_>,
    callback: &mut F,
) -> TreeppResult<StreamingState>
where
    F: FnMut(StreamEvent) -> Result<StreamControl, TreeppError>,
{
    let mut state = StreamingState::new();
    let control = walk_directory(
        &config.root_path,
        0,
        config,
        kernel,
        &GitignoreChain::new(),
        timer,
        callback,
        &mut state,
    )?;
    if control == StreamControl::StopSuccess {
        state.complete = false;
    }
    Ok(state)
}

#[allow(clippy::too_many_arguments)]
fn walk_directory<F>(
    path: &Path,
    depth: usize,
    config: &Config,
    kernel: &DirectoryKernel<'_>,
    inherited: &GitignoreChain,
    timer: &mut ActiveScanTimer<'_>,
    callback: &mut F,
    state: &mut StreamingState,
) -> TreeppResult<StreamControl>
where
    F: FnMut(StreamEvent) -> Result<StreamControl, TreeppError>,
{
    if config
        .scan
        .max_depth
        .is_some_and(|maximum| depth >= maximum)
    {
        return Ok(StreamControl::Continue);
    }

    let batch = kernel.read_directory_batch(path, depth, inherited)?;
    state.complete &= batch.complete;
    state.diagnostics.extend(batch.diagnostics);
    let child_gitignore = batch.child_gitignore;
    let files = batch.files;
    let directories = batch.directories;

    if config.scan.show_files {
        let file_count = files.len();
        for (index, entry) in files.into_iter().enumerate() {
            let is_last = index + 1 == file_count && directories.is_empty();
            let has_more_dirs = !directories.is_empty();
            state.visible_stats.files += 1;
            if emit(
                StreamEvent::Entry(stream_entry(entry, depth, is_last, has_more_dirs)),
                timer,
                callback,
            )? == StreamControl::StopSuccess
            {
                return Ok(StreamControl::StopSuccess);
            }
        }
    }

    let directory_count = directories.len();
    for (index, entry) in directories.into_iter().enumerate() {
        let is_last = index + 1 == directory_count;
        let path = entry.path.clone();
        let can_recurse = entry.can_recurse;
        state.visible_stats.directories += 1;
        if emit(
            StreamEvent::Entry(stream_entry(entry, depth, is_last, !is_last)),
            timer,
            callback,
        )? == StreamControl::StopSuccess
        {
            return Ok(StreamControl::StopSuccess);
        }
        if emit(StreamEvent::EnterDir { is_last }, timer, callback)? == StreamControl::StopSuccess {
            return Ok(StreamControl::StopSuccess);
        }

        if can_recurse
            && walk_directory(
                &path,
                depth + 1,
                config,
                kernel,
                &child_gitignore,
                timer,
                callback,
                state,
            )? == StreamControl::StopSuccess
        {
            return Ok(StreamControl::StopSuccess);
        }

        if emit(StreamEvent::LeaveDir, timer, callback)? == StreamControl::StopSuccess {
            return Ok(StreamControl::StopSuccess);
        }
    }

    Ok(StreamControl::Continue)
}

fn stream_entry(
    entry: ScannedEntry,
    depth: usize,
    is_last: bool,
    has_more_dirs: bool,
) -> StreamEntry {
    let is_file = entry.kind == EntryKind::File;
    StreamEntry {
        path: entry.path,
        name: entry.name.to_string_lossy().into_owned(),
        kind: entry.kind,
        metadata: entry.metadata,
        depth,
        is_last,
        is_file,
        has_more_dirs,
    }
}

fn emit<F>(
    event: StreamEvent,
    timer: &mut ActiveScanTimer<'_>,
    callback: &mut F,
) -> TreeppResult<StreamControl>
where
    F: FnMut(StreamEvent) -> Result<StreamControl, TreeppError>,
{
    timer.without_timing(|| callback(event))
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};
    use std::ffi::OsString;
    use std::io;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant, SystemTime};

    use crate::config::{Config, ErrorPolicy};
    use crate::error::{OutputError, TreeppError};
    use crate::output::ScanExclusions;

    use super::super::{
        Clock, DiagnosticKind, DiagnosticOperation, DirectoryRead, DirectoryReader, EntryKind,
        MetadataSnapshot, RawDirEntry, ScanServices, StreamControl, StreamEntry, StreamEvent,
        VisibleStats, scan_streaming_with_services,
    };

    #[derive(Clone, Debug)]
    struct Failure {
        kind: io::ErrorKind,
        message: &'static str,
        raw_os_error: Option<i32>,
    }

    impl Failure {
        const fn new(kind: io::ErrorKind, message: &'static str) -> Self {
            Self {
                kind,
                message,
                raw_os_error: None,
            }
        }

        fn raw_os_error(code: i32) -> Self {
            let source = io::Error::from_raw_os_error(code);
            Self {
                kind: source.kind(),
                message: "raw operating-system failure",
                raw_os_error: Some(code),
            }
        }

        fn to_io(&self) -> io::Error {
            self.raw_os_error.map_or_else(
                || io::Error::new(self.kind, self.message),
                io::Error::from_raw_os_error,
            )
        }
    }

    #[derive(Clone, Debug)]
    enum ReadItem {
        Entry {
            original_index: usize,
            name: OsString,
        },
        Error(Failure),
    }

    impl ReadItem {
        fn entry(original_index: usize, name: impl Into<OsString>) -> Self {
            Self::Entry {
                original_index,
                name: name.into(),
            }
        }
    }

    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    struct CallLog {
        directory_reads: Vec<PathBuf>,
        statuses: Vec<(PathBuf, usize)>,
        file_reads: Vec<PathBuf>,
    }

    #[derive(Default)]
    struct ScriptedReader {
        directories: BTreeMap<PathBuf, Result<Vec<ReadItem>, Failure>>,
        statuses: HashMap<(PathBuf, usize), Result<MetadataSnapshot, Failure>>,
        status_by_path: HashMap<PathBuf, Result<MetadataSnapshot, Failure>>,
        files: HashMap<PathBuf, Result<Vec<u8>, Failure>>,
        calls: Mutex<CallLog>,
        clock: Option<Arc<ManualClock>>,
        status_work: HashMap<PathBuf, Duration>,
        read_work: HashMap<PathBuf, Duration>,
    }

    impl ScriptedReader {
        fn with_directory(
            mut self,
            path: impl Into<PathBuf>,
            entries: impl IntoIterator<Item = (usize, impl Into<OsString>)>,
        ) -> Self {
            self.directories.insert(
                path.into(),
                Ok(entries
                    .into_iter()
                    .map(|(index, name)| ReadItem::entry(index, name))
                    .collect()),
            );
            self
        }

        fn with_read_items(mut self, path: &Path, entries: Vec<ReadItem>) -> Self {
            self.directories.insert(path.to_path_buf(), Ok(entries));
            self
        }

        fn with_directory_error(mut self, path: &Path, failure: Failure) -> Self {
            self.directories.insert(path.to_path_buf(), Err(failure));
            self
        }

        fn with_status(mut self, path: &Path, status: Result<MetadataSnapshot, Failure>) -> Self {
            self.status_by_path.insert(path.to_path_buf(), status);
            self
        }

        fn with_indexed_status(
            mut self,
            path: &Path,
            original_index: usize,
            status: Result<MetadataSnapshot, Failure>,
        ) -> Self {
            self.statuses
                .insert((path.to_path_buf(), original_index), status);
            self
        }

        fn with_file(mut self, path: &Path, bytes: Result<Vec<u8>, Failure>) -> Self {
            self.files.insert(path.to_path_buf(), bytes);
            self
        }

        fn with_clock(mut self, clock: Arc<ManualClock>) -> Self {
            self.clock = Some(clock);
            self
        }

        fn with_status_work(mut self, path: &Path, duration: Duration) -> Self {
            self.status_work.insert(path.to_path_buf(), duration);
            self
        }

        fn with_read_work(mut self, path: &Path, duration: Duration) -> Self {
            self.read_work.insert(path.to_path_buf(), duration);
            self
        }

        fn calls(&self) -> CallLog {
            self.calls
                .lock()
                .expect("call log lock should remain available")
                .clone()
        }

        fn default_status(&self, entry: &RawDirEntry) -> MetadataSnapshot {
            let kind = if self.directories.contains_key(&entry.path) {
                EntryKind::Directory
            } else {
                EntryKind::File
            };
            metadata(
                kind,
                entry.original_index as u64,
                entry.original_index as u64,
                false,
            )
        }

        fn advance(&self, duration: Option<&Duration>) {
            if let (Some(clock), Some(duration)) = (&self.clock, duration) {
                clock.advance(*duration);
            }
        }
    }

    impl DirectoryReader for ScriptedReader {
        fn read_directory(&self, path: &Path) -> io::Result<DirectoryRead> {
            self.calls
                .lock()
                .expect("call log lock should remain available")
                .directory_reads
                .push(path.to_path_buf());
            self.advance(self.read_work.get(path));
            let entries = self
                .directories
                .get(path)
                .cloned()
                .unwrap_or_else(|| {
                    Err(Failure::new(
                        io::ErrorKind::NotFound,
                        "unscripted directory",
                    ))
                })
                .map_err(|failure| failure.to_io())?
                .iter()
                .map(|item| match item {
                    ReadItem::Entry {
                        original_index,
                        name,
                    } => Ok(RawDirEntry {
                        original_index: *original_index,
                        name: name.clone(),
                        path: path.join(name),
                        platform_entry: None,
                    }),
                    ReadItem::Error(failure) => Err(failure.to_io()),
                })
                .collect();
            Ok(DirectoryRead { entries })
        }

        fn entry_status(&self, entry: &RawDirEntry) -> io::Result<MetadataSnapshot> {
            self.calls
                .lock()
                .expect("call log lock should remain available")
                .statuses
                .push((entry.path.clone(), entry.original_index));
            self.advance(self.status_work.get(&entry.path));
            self.statuses
                .get(&(entry.path.clone(), entry.original_index))
                .or_else(|| self.status_by_path.get(&entry.path))
                .cloned()
                .unwrap_or_else(|| Ok(self.default_status(entry)))
                .map_err(|failure| failure.to_io())
        }

        fn read_file(&self, path: &Path) -> io::Result<Vec<u8>> {
            self.calls
                .lock()
                .expect("call log lock should remain available")
                .file_reads
                .push(path.to_path_buf());
            self.files
                .get(path)
                .cloned()
                .unwrap_or_else(|| Err(Failure::new(io::ErrorKind::NotFound, "unscripted file")))
                .map_err(|failure| failure.to_io())
        }
    }

    #[derive(Debug)]
    struct ManualClock {
        origin: Instant,
        elapsed: Mutex<Duration>,
        reads: Mutex<Vec<Duration>>,
    }

    impl ManualClock {
        fn new() -> Self {
            Self {
                origin: Instant::now(),
                elapsed: Mutex::new(Duration::ZERO),
                reads: Mutex::new(Vec::new()),
            }
        }

        fn advance(&self, duration: Duration) {
            let mut elapsed = self
                .elapsed
                .lock()
                .expect("clock lock should remain available");
            *elapsed += duration;
        }

        fn reads(&self) -> Vec<Duration> {
            self.reads
                .lock()
                .expect("clock trace lock should remain available")
                .clone()
        }
    }

    impl Clock for ManualClock {
        fn now(&self) -> Instant {
            let elapsed = *self
                .elapsed
                .lock()
                .expect("clock lock should remain available");
            self.reads
                .lock()
                .expect("clock trace lock should remain available")
                .push(elapsed);
            self.origin + elapsed
        }
    }

    fn metadata(kind: EntryKind, len: u64, seconds: u64, reparse: bool) -> MetadataSnapshot {
        MetadataSnapshot {
            kind,
            len,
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

    fn config(root: &Path) -> Config {
        let mut config = Config::with_root(root.to_path_buf());
        config.scan.show_files = true;
        config.render.show_size = true;
        config.render.show_date = true;
        config
    }

    fn services<'a>(
        reader: &'a dyn DirectoryReader,
        exclusions: &'a ScanExclusions,
        clock: &'a dyn Clock,
    ) -> ScanServices<'a> {
        ScanServices::with_scan_exclusions(reader, exclusions, clock)
    }

    fn raw_units(path: &Path) -> Vec<u16> {
        path.as_os_str().encode_wide().collect()
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum ProjectedEvent {
        Entry {
            raw_path: Vec<u16>,
            display_name: String,
            kind: EntryKind,
            size: u64,
            modified: Option<SystemTime>,
            created: Option<SystemTime>,
            depth: usize,
            is_last: bool,
            is_file: bool,
            has_more_dirs: bool,
        },
        Enter(bool),
        Leave,
    }

    fn project(event: StreamEvent) -> ProjectedEvent {
        match event {
            StreamEvent::Entry(entry) => ProjectedEvent::Entry {
                raw_path: raw_units(&entry.path),
                display_name: entry.name,
                kind: entry.kind,
                size: entry.metadata.size,
                modified: entry.metadata.modified,
                created: entry.metadata.created,
                depth: entry.depth,
                is_last: entry.is_last,
                is_file: entry.is_file,
                has_more_dirs: entry.has_more_dirs,
            },
            StreamEvent::EnterDir { is_last } => ProjectedEvent::Enter(is_last),
            StreamEvent::LeaveDir => ProjectedEvent::Leave,
        }
    }

    fn projected_entry(
        path: &Path,
        kind: EntryKind,
        size: u64,
        seconds: u64,
        depth: usize,
        is_last: bool,
        has_more_dirs: bool,
    ) -> ProjectedEvent {
        ProjectedEvent::Entry {
            raw_path: raw_units(path),
            display_name: path
                .file_name()
                .unwrap_or(path.as_os_str())
                .to_string_lossy()
                .into_owned(),
            kind,
            size,
            modified: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)),
            created: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds + 1)),
            depth,
            is_last,
            is_file: kind == EntryKind::File,
            has_more_dirs,
        }
    }

    fn unpaired_name() -> OsString {
        OsString::from_wide(&[0xD800, b'.' as u16, b't' as u16, b'x' as u16, b't' as u16])
    }

    fn primary_reader(root: &Path, reverse_enumeration: bool) -> ScriptedReader {
        let alpha_dir = root.join("alpha-dir");
        let inner_dir = alpha_dir.join("inner-dir");
        let middle_link = root.join("middle-link");
        let zulu_dir = root.join("zulu-dir");
        let same = root.join("same.txt");
        let unpaired = unpaired_name();
        let mut root_items = vec![
            ReadItem::entry(70, "Alpha.txt"),
            ReadItem::entry(71, "alpha.txt"),
            ReadItem::entry(7, "same.txt"),
            ReadItem::entry(12, "same.txt"),
            ReadItem::entry(1, "same.txt"),
            ReadItem::entry(60, "树.txt"),
            ReadItem::entry(61, unpaired.clone()),
            ReadItem::entry(40, "alpha-dir"),
            ReadItem::entry(41, "middle-link"),
            ReadItem::entry(42, "zulu-dir"),
        ];
        if reverse_enumeration {
            root_items.reverse();
        }

        ScriptedReader::default()
            .with_status(root, Ok(metadata(EntryKind::Directory, 0, 1_000, false)))
            .with_read_items(root, root_items)
            .with_status(
                &root.join("Alpha.txt"),
                Ok(metadata(EntryKind::File, 5, 105, false)),
            )
            .with_status(
                &root.join("alpha.txt"),
                Ok(metadata(EntryKind::File, 6, 106, false)),
            )
            .with_indexed_status(&same, 1, Ok(metadata(EntryKind::File, 10, 110, false)))
            .with_indexed_status(&same, 7, Ok(metadata(EntryKind::File, 70, 170, false)))
            .with_indexed_status(&same, 12, Ok(metadata(EntryKind::File, 120, 220, false)))
            .with_status(
                &root.join("树.txt"),
                Ok(metadata(EntryKind::File, 8, 108, false)),
            )
            .with_status(
                &root.join(&unpaired),
                Ok(metadata(EntryKind::File, 9, 109, false)),
            )
            .with_status(
                &alpha_dir,
                Ok(metadata(EntryKind::Directory, 0, 201, false)),
            )
            .with_status(
                &middle_link,
                Ok(metadata(EntryKind::Directory, 0, 202, true)),
            )
            .with_status(&zulu_dir, Ok(metadata(EntryKind::Directory, 0, 203, false)))
            .with_directory(&alpha_dir, [(5, "inner-dir"), (4, "inside-a.txt")])
            .with_status(
                &alpha_dir.join("inside-a.txt"),
                Ok(metadata(EntryKind::File, 21, 301, false)),
            )
            .with_status(
                &inner_dir,
                Ok(metadata(EntryKind::Directory, 0, 302, false)),
            )
            .with_directory(&inner_dir, [(1, "deep.txt")])
            .with_status(
                &inner_dir.join("deep.txt"),
                Ok(metadata(EntryKind::File, 31, 401, false)),
            )
            .with_directory(&zulu_dir, Vec::<(usize, OsString)>::new())
    }

    fn expected_primary_statuses(root: &Path, reverse_enumeration: bool) -> Vec<(PathBuf, usize)> {
        let mut root_entries = vec![
            (root.join("Alpha.txt"), 70),
            (root.join("alpha.txt"), 71),
            (root.join("same.txt"), 7),
            (root.join("same.txt"), 12),
            (root.join("same.txt"), 1),
            (root.join("树.txt"), 60),
            (root.join(unpaired_name()), 61),
            (root.join("alpha-dir"), 40),
            (root.join("middle-link"), 41),
            (root.join("zulu-dir"), 42),
        ];
        if reverse_enumeration {
            root_entries.reverse();
        }
        let mut statuses = vec![(root.to_path_buf(), 0)];
        statuses.extend(root_entries);
        statuses.extend([
            (root.join("alpha-dir").join("inner-dir"), 5),
            (root.join("alpha-dir").join("inside-a.txt"), 4),
            (root.join("alpha-dir").join("inner-dir").join("deep.txt"), 1),
        ]);
        statuses
    }

    fn expected_root_files(root: &Path, reverse: bool) -> Vec<ProjectedEvent> {
        let mut files = vec![
            (OsString::from("Alpha.txt"), 5, 105),
            (OsString::from("alpha.txt"), 6, 106),
            (OsString::from("same.txt"), 10, 110),
            (OsString::from("same.txt"), 70, 170),
            (OsString::from("same.txt"), 120, 220),
            (OsString::from("树.txt"), 8, 108),
            (unpaired_name(), 9, 109),
        ];
        if reverse {
            files.reverse();
        }
        files
            .into_iter()
            .map(|(name, size, seconds)| {
                projected_entry(
                    &root.join(name),
                    EntryKind::File,
                    size,
                    seconds,
                    0,
                    false,
                    true,
                )
            })
            .collect()
    }

    fn expected_primary_events(root: &Path, reverse: bool) -> Vec<ProjectedEvent> {
        let mut events = expected_root_files(root, reverse);
        let mut directories = vec![
            ("alpha-dir", 201, true),
            ("middle-link", 202, false),
            ("zulu-dir", 203, false),
        ];
        if reverse {
            directories.reverse();
        }
        let directory_count = directories.len();
        for (index, (name, seconds, has_children)) in directories.into_iter().enumerate() {
            let is_last = index + 1 == directory_count;
            let path = root.join(name);
            events.push(projected_entry(
                &path,
                EntryKind::Directory,
                0,
                seconds,
                0,
                is_last,
                !is_last,
            ));
            events.push(ProjectedEvent::Enter(is_last));
            if has_children {
                events.push(projected_entry(
                    &path.join("inside-a.txt"),
                    EntryKind::File,
                    21,
                    301,
                    1,
                    false,
                    true,
                ));
                events.push(projected_entry(
                    &path.join("inner-dir"),
                    EntryKind::Directory,
                    0,
                    302,
                    1,
                    true,
                    false,
                ));
                events.push(ProjectedEvent::Enter(true));
                events.push(projected_entry(
                    &path.join("inner-dir").join("deep.txt"),
                    EntryKind::File,
                    31,
                    401,
                    2,
                    true,
                    false,
                ));
                events.push(ProjectedEvent::Leave);
            }
            events.push(ProjectedEvent::Leave);
        }
        events
    }

    #[test]
    fn streaming_emits_exact_files_first_depth_first_events() {
        let root = PathBuf::from(r"C:\task3-primary");
        let exclusions = ScanExclusions::default();
        for reverse_enumeration in [false, true] {
            for reverse in [false, true] {
                let reader = primary_reader(&root, reverse_enumeration);
                let clock = ManualClock::new();
                let services = services(&reader, &exclusions, &clock);
                let mut config = config(&root);
                config.render.reverse_sort = reverse;
                let mut events = Vec::new();

                let outcome = scan_streaming_with_services(&config, &services, |event| {
                    events.push(project(event));
                    Ok(StreamControl::Continue)
                })
                .expect("scripted streaming scan should succeed");

                assert_eq!(events, expected_primary_events(&root, reverse));
                assert_eq!(
                    outcome.visible_stats,
                    VisibleStats {
                        directories: 4,
                        files: 9,
                    }
                );
                assert!(outcome.diagnostics.is_empty());
                assert!(outcome.complete);
                assert_eq!(
                    reader.calls(),
                    CallLog {
                        directory_reads: if reverse {
                            vec![
                                root.clone(),
                                root.join("zulu-dir"),
                                root.join("alpha-dir"),
                                root.join("alpha-dir").join("inner-dir"),
                            ]
                        } else {
                            vec![
                                root.clone(),
                                root.join("alpha-dir"),
                                root.join("alpha-dir").join("inner-dir"),
                                root.join("zulu-dir"),
                            ]
                        },
                        statuses: expected_primary_statuses(&root, reverse_enumeration),
                        file_reads: Vec::new(),
                    }
                );
            }
        }
    }

    #[test]
    fn streaming_reads_each_visited_directory_once() {
        let root = PathBuf::from(r"C:\task3-read-once");
        let exclusions = ScanExclusions::default();
        for reverse in [false, true] {
            let reader = primary_reader(&root, true);
            let clock = ManualClock::new();
            let mut config = config(&root);
            config.render.reverse_sort = reverse;
            let outcome = scan_streaming_with_services(
                &config,
                &services(&reader, &exclusions, &clock),
                |_| Ok(StreamControl::Continue),
            )
            .expect("complete fixture should scan");

            let calls = reader.calls();
            let mut unique_reads = calls.directory_reads.clone();
            unique_reads.sort();
            unique_reads.dedup();
            assert_eq!(calls.directory_reads.len(), 4);
            assert_eq!(unique_reads.len(), 4);
            assert_eq!(
                calls
                    .statuses
                    .iter()
                    .filter(|(path, _)| path == &root)
                    .count(),
                1
            );
            let mut unique_statuses = calls.statuses.clone();
            unique_statuses.sort_by(|left, right| {
                raw_units(&left.0)
                    .cmp(&raw_units(&right.0))
                    .then_with(|| left.1.cmp(&right.1))
            });
            unique_statuses.dedup();
            assert_eq!(unique_statuses.len(), calls.statuses.len());
            assert!(outcome.complete);
        }
    }

    #[test]
    fn streaming_depth_zero_statuses_root_but_reads_no_directory_and_depth_one_reads_only_root() {
        let root = PathBuf::from(r"C:\task3-depth");
        let child = root.join("child");
        let exclusions = ScanExclusions::default();

        let depth_zero_reader = ScriptedReader::default()
            .with_status(&root, Ok(metadata(EntryKind::Directory, 0, 10, false)))
            .with_directory(&root, [(1, "root.txt"), (2, "child")])
            .with_status(&child, Ok(metadata(EntryKind::Directory, 0, 20, false)))
            .with_directory(&child, [(3, "nested.txt")]);
        let depth_zero_clock = ManualClock::new();
        let mut depth_zero = config(&root);
        depth_zero.scan.max_depth = Some(0);
        let mut events = Vec::new();
        let outcome = scan_streaming_with_services(
            &depth_zero,
            &services(&depth_zero_reader, &exclusions, &depth_zero_clock),
            |event| {
                events.push(event);
                Ok(StreamControl::Continue)
            },
        )
        .expect("depth zero should validate the root");
        assert!(events.is_empty());
        assert_eq!(outcome.visible_stats, VisibleStats::default());
        assert_eq!(
            depth_zero_reader.calls().directory_reads,
            Vec::<PathBuf>::new()
        );
        assert_eq!(depth_zero_reader.calls().statuses, vec![(root.clone(), 0)]);

        let depth_one_reader = ScriptedReader::default()
            .with_status(&root, Ok(metadata(EntryKind::Directory, 0, 10, false)))
            .with_directory(&root, [(1, "root.txt"), (2, "child")])
            .with_status(
                &root.join("root.txt"),
                Ok(metadata(EntryKind::File, 1, 11, false)),
            )
            .with_status(&child, Ok(metadata(EntryKind::Directory, 0, 20, false)))
            .with_directory(&child, [(3, "nested.txt")]);
        let depth_one_clock = ManualClock::new();
        let mut depth_one = config(&root);
        depth_one.scan.max_depth = Some(1);
        let mut events = Vec::new();
        let outcome = scan_streaming_with_services(
            &depth_one,
            &services(&depth_one_reader, &exclusions, &depth_one_clock),
            |event| {
                events.push(project(event));
                Ok(StreamControl::Continue)
            },
        )
        .expect("depth one should read only the root");
        assert_eq!(depth_one_reader.calls().directory_reads, vec![root.clone()]);
        assert_eq!(
            outcome.visible_stats,
            VisibleStats {
                directories: 1,
                files: 1,
            }
        );
        assert_eq!(events.len(), 4);
        assert!(matches!(
            events[0],
            ProjectedEvent::Entry {
                kind: EntryKind::File,
                ..
            }
        ));
        assert!(matches!(
            events[1],
            ProjectedEvent::Entry {
                kind: EntryKind::Directory,
                ..
            }
        ));
        assert_eq!(events[2], ProjectedEvent::Enter(true));
        assert_eq!(events[3], ProjectedEvent::Leave);
    }

    #[derive(Clone, Copy)]
    enum RootFailureCase {
        StatusNotFound,
        StatusDenied,
        StatusOther,
        StatusRawOs,
        StatusFile,
        OpenNotFound,
        OpenDenied,
        OpenOther,
        OpenRawOs,
    }

    #[test]
    fn streaming_root_status_matrix_is_preserved() {
        use crate::error::ScanError;

        let root = PathBuf::from(r"C:\task3-root-matrix");
        let exclusions = ScanExclusions::default();
        let cases = [
            RootFailureCase::StatusNotFound,
            RootFailureCase::StatusDenied,
            RootFailureCase::StatusOther,
            RootFailureCase::StatusRawOs,
            RootFailureCase::StatusFile,
            RootFailureCase::OpenNotFound,
            RootFailureCase::OpenDenied,
            RootFailureCase::OpenOther,
            RootFailureCase::OpenRawOs,
        ];
        for policy in [ErrorPolicy::Strict, ErrorPolicy::Warn, ErrorPolicy::Ignore] {
            for case in cases {
                let reader = match case {
                    RootFailureCase::StatusNotFound => ScriptedReader::default().with_status(
                        &root,
                        Err(Failure::new(io::ErrorKind::NotFound, "root vanished")),
                    ),
                    RootFailureCase::StatusDenied => ScriptedReader::default().with_status(
                        &root,
                        Err(Failure::new(io::ErrorKind::PermissionDenied, "root denied")),
                    ),
                    RootFailureCase::StatusOther => ScriptedReader::default().with_status(
                        &root,
                        Err(Failure::new(io::ErrorKind::Other, "root metadata other")),
                    ),
                    RootFailureCase::StatusRawOs => ScriptedReader::default()
                        .with_status(&root, Err(Failure::raw_os_error(123))),
                    RootFailureCase::StatusFile => ScriptedReader::default()
                        .with_status(&root, Ok(metadata(EntryKind::File, 1, 1, false))),
                    RootFailureCase::OpenNotFound => ScriptedReader::default()
                        .with_status(&root, Ok(metadata(EntryKind::Directory, 0, 1, false)))
                        .with_directory_error(
                            &root,
                            Failure::new(io::ErrorKind::NotFound, "root open vanished"),
                        ),
                    RootFailureCase::OpenDenied => ScriptedReader::default()
                        .with_status(&root, Ok(metadata(EntryKind::Directory, 0, 1, false)))
                        .with_directory_error(
                            &root,
                            Failure::new(io::ErrorKind::PermissionDenied, "root open denied"),
                        ),
                    RootFailureCase::OpenOther => ScriptedReader::default()
                        .with_status(&root, Ok(metadata(EntryKind::Directory, 0, 1, false)))
                        .with_directory_error(
                            &root,
                            Failure::new(io::ErrorKind::Other, "root open other"),
                        ),
                    RootFailureCase::OpenRawOs => ScriptedReader::default()
                        .with_status(&root, Ok(metadata(EntryKind::Directory, 0, 1, false)))
                        .with_directory_error(&root, Failure::raw_os_error(123)),
                };
                let clock = ManualClock::new();
                let mut config = config(&root);
                config.scan.error_policy = policy;
                if matches!(
                    case,
                    RootFailureCase::StatusNotFound
                        | RootFailureCase::StatusDenied
                        | RootFailureCase::StatusOther
                        | RootFailureCase::StatusRawOs
                        | RootFailureCase::StatusFile
                ) {
                    config.scan.max_depth = Some(0);
                }
                let mut callbacks = 0;
                let error = scan_streaming_with_services(
                    &config,
                    &services(&reader, &exclusions, &clock),
                    |_| {
                        callbacks += 1;
                        Ok(StreamControl::Continue)
                    },
                )
                .expect_err("every root matrix row should be fatal");
                assert_eq!(callbacks, 0);
                let calls = reader.calls();
                assert_eq!(calls.statuses, vec![(root.clone(), 0)]);
                match (case, error) {
                    (
                        RootFailureCase::StatusNotFound | RootFailureCase::OpenNotFound,
                        TreeppError::Scan(ScanError::PathNotFound { path }),
                    ) => assert_eq!(path, root),
                    (
                        RootFailureCase::StatusDenied | RootFailureCase::OpenDenied,
                        TreeppError::Scan(ScanError::PermissionDenied { path }),
                    ) => assert_eq!(path, root),
                    (
                        RootFailureCase::StatusFile,
                        TreeppError::Scan(ScanError::NotADirectory { path }),
                    ) => assert_eq!(path, root),
                    (
                        RootFailureCase::StatusOther,
                        TreeppError::Scan(ScanError::MetadataFailed { path, source }),
                    ) => {
                        assert_eq!(path, root);
                        assert_eq!(source.kind(), io::ErrorKind::Other);
                        assert_eq!(source.to_string(), "root metadata other");
                    }
                    (
                        RootFailureCase::StatusRawOs,
                        TreeppError::Scan(ScanError::MetadataFailed { path, source }),
                    ) => {
                        let expected = io::Error::from_raw_os_error(123);
                        assert_eq!(path, root);
                        assert_eq!(source.kind(), expected.kind());
                        assert_eq!(source.raw_os_error(), Some(123));
                        assert_eq!(source.to_string(), expected.to_string());
                    }
                    (
                        RootFailureCase::OpenOther,
                        TreeppError::Scan(ScanError::ReadDirFailed { path, source }),
                    ) => {
                        assert_eq!(path, root);
                        assert_eq!(source.kind(), io::ErrorKind::Other);
                        assert_eq!(source.to_string(), "root open other");
                    }
                    (
                        RootFailureCase::OpenRawOs,
                        TreeppError::Scan(ScanError::ReadDirFailed { path, source }),
                    ) => {
                        let expected = io::Error::from_raw_os_error(123);
                        assert_eq!(path, root);
                        assert_eq!(source.kind(), expected.kind());
                        assert_eq!(source.raw_os_error(), Some(123));
                        assert_eq!(source.to_string(), expected.to_string());
                    }
                    (_, other) => panic!("unexpected root matrix result: {other:?}"),
                }
                let expected_reads = match case {
                    RootFailureCase::OpenNotFound
                    | RootFailureCase::OpenDenied
                    | RootFailureCase::OpenOther
                    | RootFailureCase::OpenRawOs => vec![root.clone()],
                    _ => Vec::new(),
                };
                assert_eq!(calls.directory_reads, expected_reads);
            }
        }
    }

    #[test]
    fn streaming_visible_stats_exclude_root_hidden_depth_and_files_without_f() {
        let root = PathBuf::from(r"C:\task3-visible-stats");
        let child = root.join("child");
        let hidden_at_root = root.join("hidden-dir");
        let hidden = child.join("hidden-by-depth");
        let mut hidden_directory = metadata(EntryKind::Directory, 0, 6, false);
        hidden_directory.windows_attributes |= 0x2;
        let reader = ScriptedReader::default()
            .with_status(&root, Ok(metadata(EntryKind::Directory, 0, 1, false)))
            .with_directory(&root, [(1, "root.txt"), (2, "child"), (5, "hidden-dir")])
            .with_status(
                &root.join("root.txt"),
                Ok(metadata(EntryKind::File, 10, 2, false)),
            )
            .with_status(&child, Ok(metadata(EntryKind::Directory, 0, 3, false)))
            .with_status(&hidden_at_root, Ok(hidden_directory))
            .with_directory(&child, [(3, "child.txt"), (4, "hidden-by-depth")])
            .with_status(
                &child.join("child.txt"),
                Ok(metadata(EntryKind::File, 11, 4, false)),
            )
            .with_status(&hidden, Ok(metadata(EntryKind::Directory, 0, 5, false)))
            .with_directory(&hidden, Vec::<(usize, OsString)>::new());
        let exclusions = ScanExclusions::default();
        let clock = ManualClock::new();
        let mut config = Config::with_root(root.clone());
        config.render.show_disk_usage = true;
        config.scan.max_depth = Some(1);
        let mut events = Vec::new();
        let outcome = scan_streaming_with_services(
            &config,
            &services(&reader, &exclusions, &clock),
            |event| {
                events.push(event);
                Ok(StreamControl::Continue)
            },
        )
        .expect("collect-only files should not become streaming events");

        assert_eq!(
            outcome.visible_stats,
            VisibleStats {
                directories: 1,
                files: 0,
            }
        );
        assert_eq!(events.len(), 3);
        assert!(matches!(
            events[0],
            StreamEvent::Entry(StreamEntry {
                kind: EntryKind::Directory,
                ..
            })
        ));
        assert_eq!(reader.calls().directory_reads, vec![root]);
        assert!(
            reader
                .calls()
                .statuses
                .contains(&(hidden_at_root.clone(), 5))
        );
        assert!(!reader.calls().directory_reads.contains(&hidden_at_root));
    }

    #[test]
    fn streaming_reparse_directory_is_visible_but_never_read() {
        let root = PathBuf::from(r"C:\task3-reparse");
        let link = root.join("junction");
        let reader = ScriptedReader::default()
            .with_status(&root, Ok(metadata(EntryKind::Directory, 0, 1, false)))
            .with_directory(&root, [(1, "junction")])
            .with_status(&link, Ok(metadata(EntryKind::Directory, 0, 2, true)));
        let exclusions = ScanExclusions::default();
        let clock = ManualClock::new();
        let mut events = Vec::new();
        let outcome = scan_streaming_with_services(
            &config(&root),
            &services(&reader, &exclusions, &clock),
            |event| {
                events.push(event);
                Ok(StreamControl::Continue)
            },
        )
        .expect("reparse point should be a visible leaf");
        assert_eq!(
            outcome.visible_stats,
            VisibleStats {
                directories: 1,
                files: 0,
            }
        );
        assert_eq!(events.len(), 3);
        assert!(matches!(events[1], StreamEvent::EnterDir { is_last: true }));
        assert!(matches!(events[2], StreamEvent::LeaveDir));
        assert_eq!(reader.calls().directory_reads, vec![root]);
    }

    fn policy_reader(root: &Path) -> ScriptedReader {
        let alpha = root.join("alpha-child");
        let zulu = root.join("zulu-child");
        ScriptedReader::default()
            .with_status(root, Ok(metadata(EntryKind::Directory, 0, 1, false)))
            .with_read_items(
                root,
                vec![
                    ReadItem::entry(3, "zulu-child"),
                    ReadItem::Error(Failure::new(io::ErrorKind::Other, "root iterator")),
                    ReadItem::entry(2, "alpha-child"),
                ],
            )
            .with_status(&alpha, Ok(metadata(EntryKind::Directory, 0, 2, false)))
            .with_status(&zulu, Ok(metadata(EntryKind::Directory, 0, 3, false)))
            .with_directory(&alpha, [(1, "bad.txt")])
            .with_status(
                &alpha.join("bad.txt"),
                Err(Failure::new(
                    io::ErrorKind::PermissionDenied,
                    "alpha metadata",
                )),
            )
            .with_directory_error(
                &zulu,
                Failure::new(io::ErrorKind::NotFound, "zulu vanished"),
            )
    }

    #[test]
    fn streaming_warn_sorts_diagnostics_and_marks_incomplete() {
        let root = PathBuf::from(r"C:\task3-warn");
        let exclusions = ScanExclusions::default();
        for reverse in [false, true] {
            let reader = policy_reader(&root);
            let clock = ManualClock::new();
            let mut config = config(&root);
            config.scan.error_policy = ErrorPolicy::Warn;
            config.render.reverse_sort = reverse;
            let mut events = Vec::new();
            let outcome = scan_streaming_with_services(
                &config,
                &services(&reader, &exclusions, &clock),
                |event| {
                    events.push(event_key(&event));
                    Ok(StreamControl::Continue)
                },
            )
            .expect("warn should return a best-effort outcome");
            assert!(!outcome.complete);
            assert_eq!(
                outcome.visible_stats,
                VisibleStats {
                    directories: 2,
                    files: 0,
                }
            );
            assert_eq!(
                events,
                if reverse {
                    vec![
                        "entry:zulu-child",
                        "enter:false",
                        "leave",
                        "entry:alpha-child",
                        "enter:true",
                        "leave",
                    ]
                } else {
                    vec![
                        "entry:alpha-child",
                        "enter:false",
                        "leave",
                        "entry:zulu-child",
                        "enter:true",
                        "leave",
                    ]
                }
            );
            assert_eq!(outcome.diagnostics.len(), 3);
            assert_eq!(
                outcome
                    .diagnostics
                    .iter()
                    .map(|diagnostic| (
                        diagnostic.path.clone(),
                        diagnostic.operation,
                        diagnostic.kind,
                        diagnostic.message.as_str(),
                    ))
                    .collect::<Vec<_>>(),
                vec![
                    (
                        root.clone(),
                        DiagnosticOperation::ReadEntry,
                        DiagnosticKind::Io,
                        "root iterator",
                    ),
                    (
                        root.join("alpha-child").join("bad.txt"),
                        DiagnosticOperation::Metadata,
                        DiagnosticKind::PermissionDenied,
                        "alpha metadata",
                    ),
                    (
                        root.join("zulu-child"),
                        DiagnosticOperation::ReadDirectory,
                        DiagnosticKind::NotFound,
                        "zulu vanished",
                    ),
                ]
            );
        }
    }

    #[test]
    fn streaming_ignore_discards_diagnostics_and_marks_incomplete() {
        let root = PathBuf::from(r"C:\task3-ignore");
        let exclusions = ScanExclusions::default();
        for reverse in [false, true] {
            let reader = policy_reader(&root);
            let clock = ManualClock::new();
            let mut config = config(&root);
            config.scan.error_policy = ErrorPolicy::Ignore;
            config.render.reverse_sort = reverse;
            let mut events = Vec::new();
            let outcome = scan_streaming_with_services(
                &config,
                &services(&reader, &exclusions, &clock),
                |event| {
                    events.push(event_key(&event));
                    Ok(StreamControl::Continue)
                },
            )
            .expect("ignore should return the same best-effort events");
            assert!(!outcome.complete);
            assert!(outcome.diagnostics.is_empty());
            assert_eq!(
                outcome.visible_stats,
                VisibleStats {
                    directories: 2,
                    files: 0,
                }
            );
            assert_eq!(
                events,
                if reverse {
                    vec![
                        "entry:zulu-child",
                        "enter:false",
                        "leave",
                        "entry:alpha-child",
                        "enter:true",
                        "leave",
                    ]
                } else {
                    vec![
                        "entry:alpha-child",
                        "enter:false",
                        "leave",
                        "entry:zulu-child",
                        "enter:true",
                        "leave",
                    ]
                }
            );
        }
    }

    #[test]
    fn streaming_strict_first_error_follows_local_then_dfs_order() {
        let root = PathBuf::from(r"C:\task3-strict");
        let alpha = root.join("a");
        let zulu = root.join("z");
        let bad_metadata = alpha.join("bad-metadata.txt");
        let gitignore = alpha.join(".gitignore");
        let exclusions = ScanExclusions::default();
        for reverse_local in [false, true] {
            let mut local = vec![
                ReadItem::Error(Failure::new(io::ErrorKind::Other, "z local")),
                ReadItem::entry(7, "bad-metadata.txt"),
                ReadItem::entry(3, ".gitignore"),
                ReadItem::Error(Failure::new(io::ErrorKind::Other, "a local")),
            ];
            if reverse_local {
                local.reverse();
            }
            let reader = ScriptedReader::default()
                .with_status(&root, Ok(metadata(EntryKind::Directory, 0, 1, false)))
                .with_directory(&root, [(2, "z"), (1, "a")])
                .with_status(&alpha, Ok(metadata(EntryKind::Directory, 0, 2, false)))
                .with_status(&zulu, Ok(metadata(EntryKind::Directory, 0, 3, false)))
                .with_read_items(&alpha, local)
                .with_status(
                    &bad_metadata,
                    Err(Failure::new(
                        io::ErrorKind::PermissionDenied,
                        "metadata denied",
                    )),
                )
                .with_status(&gitignore, Ok(metadata(EntryKind::File, 8, 4, false)))
                .with_file(&gitignore, Ok(vec![0xFF, 0xFE]))
                .with_directory_error(
                    &zulu,
                    Failure::new(io::ErrorKind::PermissionDenied, "later z"),
                );
            let clock = ManualClock::new();
            let mut config = config(&root);
            config.scan.error_policy = ErrorPolicy::Strict;
            config.scan.respect_gitignore = true;
            let mut events = Vec::new();
            let error = scan_streaming_with_services(
                &config,
                &services(&reader, &exclusions, &clock),
                |event| {
                    events.push(project(event));
                    Ok(StreamControl::Continue)
                },
            )
            .expect_err("strict should fail at the first sorted DFS child");
            let TreeppError::Scan(error) = error else {
                panic!("strict scanner error was retyped");
            };
            let diagnostic = error
                .diagnostic()
                .expect("strict local error should preserve its diagnostic");
            assert_eq!(diagnostic.path, alpha);
            assert_eq!(diagnostic.operation, DiagnosticOperation::ReadEntry);
            assert_eq!(diagnostic.kind, DiagnosticKind::Io);
            assert_eq!(diagnostic.message, "a local");
            assert_eq!(
                reader.calls().directory_reads,
                vec![root.clone(), alpha.clone()]
            );
            assert_eq!(reader.calls().file_reads, vec![gitignore.clone()]);
            assert!(reader.calls().statuses.contains(&(bad_metadata.clone(), 7)));
            assert_eq!(events.len(), 2);
            assert!(matches!(
                events[0],
                ProjectedEvent::Entry {
                    kind: EntryKind::Directory,
                    ..
                }
            ));
            assert_eq!(events[1], ProjectedEvent::Enter(false));
        }

        let root_local = ScriptedReader::default()
            .with_status(&root, Ok(metadata(EntryKind::Directory, 0, 1, false)))
            .with_read_items(
                &root,
                vec![ReadItem::Error(Failure::new(
                    io::ErrorKind::Other,
                    "root local",
                ))],
            );
        let clock = ManualClock::new();
        let mut config = config(&root);
        config.scan.error_policy = ErrorPolicy::Strict;
        let mut callbacks = 0;
        let error = scan_streaming_with_services(
            &config,
            &services(&root_local, &exclusions, &clock),
            |_| {
                callbacks += 1;
                Ok(StreamControl::Continue)
            },
        )
        .expect_err("root local strict error should precede callbacks");
        assert!(matches!(error, TreeppError::Scan(_)));
        assert_eq!(callbacks, 0);
    }

    fn stop_reader(root: &Path) -> ScriptedReader {
        let parent = root.join("parent");
        let later = root.join("z-later");
        ScriptedReader::default()
            .with_status(root, Ok(metadata(EntryKind::Directory, 0, 1, false)))
            .with_read_items(
                root,
                vec![
                    ReadItem::Error(Failure::new(io::ErrorKind::Other, "zeta root fault")),
                    ReadItem::entry(3, "z-later"),
                    ReadItem::entry(2, "parent"),
                    ReadItem::entry(1, "file.txt"),
                    ReadItem::Error(Failure::new(
                        io::ErrorKind::PermissionDenied,
                        "alpha root fault",
                    )),
                ],
            )
            .with_status(
                &root.join("file.txt"),
                Ok(metadata(EntryKind::File, 1, 2, false)),
            )
            .with_status(&parent, Ok(metadata(EntryKind::Directory, 0, 3, false)))
            .with_status(&later, Ok(metadata(EntryKind::Directory, 0, 4, false)))
            .with_directory(&parent, [(4, "nested.txt")])
            .with_status(
                &parent.join("nested.txt"),
                Ok(metadata(EntryKind::File, 2, 5, false)),
            )
            .with_directory(&later, Vec::<(usize, OsString)>::new())
    }

    fn expected_stop_diagnostics(root: &Path) -> Vec<super::Diagnostic> {
        vec![
            super::Diagnostic {
                path: root.to_path_buf(),
                operation: DiagnosticOperation::ReadEntry,
                kind: DiagnosticKind::PermissionDenied,
                message: "alpha root fault".to_string(),
                os_code: None,
            },
            super::Diagnostic {
                path: root.to_path_buf(),
                operation: DiagnosticOperation::ReadEntry,
                kind: DiagnosticKind::Io,
                message: "zeta root fault".to_string(),
                os_code: None,
            },
        ]
    }

    fn event_key(event: &StreamEvent) -> String {
        match event {
            StreamEvent::Entry(entry) => format!("entry:{}", entry.name),
            StreamEvent::EnterDir { is_last } => format!("enter:{is_last}"),
            StreamEvent::LeaveDir => "leave".to_string(),
        }
    }

    const STOP_PREFIXES: [&[&str]; 5] = [
        &["entry:file.txt"],
        &["entry:file.txt", "entry:parent"],
        &["entry:file.txt", "entry:parent", "enter:false"],
        &[
            "entry:file.txt",
            "entry:parent",
            "enter:false",
            "entry:nested.txt",
        ],
        &[
            "entry:file.txt",
            "entry:parent",
            "enter:false",
            "entry:nested.txt",
            "leave",
        ],
    ];

    #[test]
    fn streaming_stop_success_is_terminal_at_every_event_kind() {
        let root = PathBuf::from(r"C:\task3-stop");
        let exclusions = ScanExclusions::default();
        let expected_stats = [
            VisibleStats {
                directories: 0,
                files: 1,
            },
            VisibleStats {
                directories: 1,
                files: 1,
            },
            VisibleStats {
                directories: 1,
                files: 1,
            },
            VisibleStats {
                directories: 1,
                files: 2,
            },
            VisibleStats {
                directories: 1,
                files: 2,
            },
        ];
        for (stop_index, (expected_prefix, expected_stats)) in
            STOP_PREFIXES.iter().zip(expected_stats).enumerate()
        {
            let reader = stop_reader(&root);
            let clock = ManualClock::new();
            let mut events = Vec::new();
            let outcome = scan_streaming_with_services(
                &config(&root),
                &services(&reader, &exclusions, &clock),
                |event| {
                    events.push(event_key(&event));
                    Ok(if events.len() - 1 == stop_index {
                        StreamControl::StopSuccess
                    } else {
                        StreamControl::Continue
                    })
                },
            )
            .expect("consumer stop should be successful");
            assert_eq!(events, *expected_prefix);
            assert_eq!(outcome.visible_stats, expected_stats);
            assert!(!outcome.complete);
            assert_eq!(outcome.diagnostics, expected_stop_diagnostics(&root));
            assert_eq!(
                reader.calls().directory_reads,
                if stop_index < 3 {
                    vec![root.clone()]
                } else {
                    vec![root.clone(), root.join("parent")]
                }
            );
        }

        let sort_root = PathBuf::from(r"C:\task3-stop-sort");
        let alpha = sort_root.join("a-parent");
        let zulu = sort_root.join("z-fault");
        let nested = alpha.join("nested.txt");
        for stop_on_leave in [false, true] {
            let reader = ScriptedReader::default()
                .with_status(&sort_root, Ok(metadata(EntryKind::Directory, 0, 1, false)))
                .with_directory(&sort_root, [(1, "a-parent"), (2, "z-fault")])
                .with_status(&alpha, Ok(metadata(EntryKind::Directory, 0, 2, false)))
                .with_status(&zulu, Ok(metadata(EntryKind::Directory, 0, 3, false)))
                .with_read_items(
                    &zulu,
                    vec![ReadItem::Error(Failure::new(
                        io::ErrorKind::NotFound,
                        "z batch fault",
                    ))],
                )
                .with_read_items(
                    &alpha,
                    vec![
                        ReadItem::Error(Failure::new(
                            io::ErrorKind::PermissionDenied,
                            "a batch fault",
                        )),
                        ReadItem::entry(1, "nested.txt"),
                    ],
                )
                .with_status(&nested, Ok(metadata(EntryKind::File, 9, 4, false)));
            let clock = ManualClock::new();
            let mut config = config(&sort_root);
            config.render.reverse_sort = true;
            config.scan.error_policy = ErrorPolicy::Warn;
            let mut events = Vec::new();
            let mut saw_nested = false;
            let outcome = scan_streaming_with_services(
                &config,
                &services(&reader, &exclusions, &clock),
                |event| {
                    let is_nested = matches!(
                        &event,
                        StreamEvent::Entry(entry) if entry.path == nested
                    );
                    saw_nested |= is_nested;
                    let should_stop = if stop_on_leave {
                        saw_nested && matches!(&event, StreamEvent::LeaveDir)
                    } else {
                        is_nested
                    };
                    events.push(event_key(&event));
                    Ok(if should_stop {
                        StreamControl::StopSuccess
                    } else {
                        StreamControl::Continue
                    })
                },
            )
            .expect("cross-batch warn stop should remain successful");

            let mut expected_events = vec![
                "entry:z-fault",
                "enter:false",
                "leave",
                "entry:a-parent",
                "enter:true",
                "entry:nested.txt",
            ];
            if stop_on_leave {
                expected_events.push("leave");
            }
            assert_eq!(events, expected_events);
            assert_eq!(
                outcome.visible_stats,
                VisibleStats {
                    directories: 2,
                    files: 1,
                }
            );
            assert!(!outcome.complete);
            assert_eq!(
                outcome.diagnostics,
                vec![
                    super::Diagnostic {
                        path: alpha.clone(),
                        operation: DiagnosticOperation::ReadEntry,
                        kind: DiagnosticKind::PermissionDenied,
                        message: "a batch fault".to_string(),
                        os_code: None,
                    },
                    super::Diagnostic {
                        path: zulu.clone(),
                        operation: DiagnosticOperation::ReadEntry,
                        kind: DiagnosticKind::NotFound,
                        message: "z batch fault".to_string(),
                        os_code: None,
                    },
                ],
                "the coordinator must globally sort diagnostics acquired in /R DFS order"
            );
            assert_eq!(
                reader.calls().directory_reads,
                vec![sort_root.clone(), zulu.clone(), alpha.clone()]
            );
        }
    }

    #[test]
    fn streaming_callback_error_is_terminal_and_preserves_treepp_error() {
        let root = PathBuf::from(r"C:\task3-callback-error");
        let output_path = PathBuf::from(r"C:\task3-output\tree.txt");
        let exclusions = ScanExclusions::default();
        for (stop_index, expected_prefix) in STOP_PREFIXES.iter().enumerate() {
            let reader = stop_reader(&root);
            let clock = ManualClock::new();
            let mut events = Vec::new();
            let error = scan_streaming_with_services(
                &config(&root),
                &services(&reader, &exclusions, &clock),
                |event| {
                    events.push(event_key(&event));
                    if events.len() - 1 == stop_index {
                        Err(TreeppError::Output(OutputError::WriteFailed {
                            path: output_path.clone(),
                            source: io::Error::new(
                                io::ErrorKind::WriteZero,
                                "synthetic callback write failure",
                            ),
                        }))
                    } else {
                        Ok(StreamControl::Continue)
                    }
                },
            )
            .expect_err("callback output error must be returned exactly");
            assert_eq!(events, *expected_prefix);
            let TreeppError::Output(OutputError::WriteFailed { path, source }) = error else {
                panic!("callback error was retyped");
            };
            assert_eq!(path, output_path);
            assert_eq!(source.kind(), io::ErrorKind::WriteZero);
            assert_eq!(source.raw_os_error(), None);
            assert_eq!(source.to_string(), "synthetic callback write failure");
            assert_eq!(
                reader.calls().directory_reads,
                if stop_index < 3 {
                    vec![root.clone()]
                } else {
                    vec![root.clone(), root.join("parent")]
                }
            );
        }
    }

    #[test]
    fn streaming_callback_time_is_excluded_from_duration() {
        let root = PathBuf::from(r"C:\task3-clock");
        let parent = root.join("parent");
        let clock = Arc::new(ManualClock::new());
        let reader = ScriptedReader::default()
            .with_status(&root, Ok(metadata(EntryKind::Directory, 0, 1, false)))
            .with_directory(&root, [(2, "parent"), (1, "file.txt")])
            .with_status(
                &root.join("file.txt"),
                Ok(metadata(EntryKind::File, 1, 2, false)),
            )
            .with_status(&parent, Ok(metadata(EntryKind::Directory, 0, 3, false)))
            .with_directory(&parent, [(3, "nested.txt")])
            .with_status(
                &parent.join("nested.txt"),
                Ok(metadata(EntryKind::File, 2, 4, false)),
            )
            .with_clock(Arc::clone(&clock))
            .with_status_work(&root, Duration::from_millis(5))
            .with_read_work(&root, Duration::from_millis(3))
            .with_read_work(&parent, Duration::from_millis(4));
        let exclusions = ScanExclusions::default();
        let mut events = Vec::new();
        let outcome = scan_streaming_with_services(
            &config(&root),
            &services(&reader, &exclusions, clock.as_ref()),
            |event| {
                events.push(event_key(&event));
                clock.advance(Duration::from_millis(100));
                Ok(StreamControl::Continue)
            },
        )
        .expect("timed streaming fixture should succeed");
        assert_eq!(
            events,
            [
                "entry:file.txt",
                "entry:parent",
                "enter:true",
                "entry:nested.txt",
                "leave",
            ]
        );
        assert_eq!(outcome.duration, Duration::from_millis(12));
        assert_eq!(
            clock.reads(),
            vec![
                Duration::ZERO,
                Duration::from_millis(8),
                Duration::from_millis(108),
                Duration::from_millis(108),
                Duration::from_millis(208),
                Duration::from_millis(208),
                Duration::from_millis(308),
                Duration::from_millis(312),
                Duration::from_millis(412),
                Duration::from_millis(412),
                Duration::from_millis(512),
                Duration::from_millis(512),
            ]
        );

        let expected_stop_traces = [
            vec![
                Duration::ZERO,
                Duration::from_millis(8),
                Duration::from_millis(108),
                Duration::from_millis(108),
            ],
            vec![
                Duration::ZERO,
                Duration::from_millis(8),
                Duration::from_millis(108),
                Duration::from_millis(108),
                Duration::from_millis(208),
                Duration::from_millis(208),
            ],
            vec![
                Duration::ZERO,
                Duration::from_millis(8),
                Duration::from_millis(108),
                Duration::from_millis(108),
                Duration::from_millis(208),
                Duration::from_millis(208),
                Duration::from_millis(308),
                Duration::from_millis(308),
            ],
            vec![
                Duration::ZERO,
                Duration::from_millis(8),
                Duration::from_millis(108),
                Duration::from_millis(108),
                Duration::from_millis(208),
                Duration::from_millis(208),
                Duration::from_millis(308),
                Duration::from_millis(312),
                Duration::from_millis(412),
                Duration::from_millis(412),
            ],
            vec![
                Duration::ZERO,
                Duration::from_millis(8),
                Duration::from_millis(108),
                Duration::from_millis(108),
                Duration::from_millis(208),
                Duration::from_millis(208),
                Duration::from_millis(308),
                Duration::from_millis(312),
                Duration::from_millis(412),
                Duration::from_millis(412),
                Duration::from_millis(512),
                Duration::from_millis(512),
            ],
        ];
        for (case_index, (stop_index, expected_duration)) in [
            (0, Duration::from_millis(8)),
            (1, Duration::from_millis(8)),
            (2, Duration::from_millis(8)),
            (3, Duration::from_millis(12)),
            (4, Duration::from_millis(12)),
        ]
        .into_iter()
        .enumerate()
        {
            let stop_clock = Arc::new(ManualClock::new());
            let stop_reader = ScriptedReader::default()
                .with_status(&root, Ok(metadata(EntryKind::Directory, 0, 1, false)))
                .with_directory(&root, [(2, "parent"), (1, "file.txt")])
                .with_status(
                    &root.join("file.txt"),
                    Ok(metadata(EntryKind::File, 1, 2, false)),
                )
                .with_status(&parent, Ok(metadata(EntryKind::Directory, 0, 3, false)))
                .with_directory(&parent, [(3, "nested.txt")])
                .with_status(
                    &parent.join("nested.txt"),
                    Ok(metadata(EntryKind::File, 2, 4, false)),
                )
                .with_clock(Arc::clone(&stop_clock))
                .with_status_work(&root, Duration::from_millis(5))
                .with_read_work(&root, Duration::from_millis(3))
                .with_read_work(&parent, Duration::from_millis(4));
            let mut count = 0;
            let outcome = scan_streaming_with_services(
                &config(&root),
                &services(&stop_reader, &exclusions, stop_clock.as_ref()),
                |_| {
                    stop_clock.advance(Duration::from_millis(100));
                    let control = if count == stop_index {
                        StreamControl::StopSuccess
                    } else {
                        StreamControl::Continue
                    };
                    count += 1;
                    Ok(control)
                },
            )
            .expect("timed stop should remain successful");
            assert_eq!(outcome.duration, expected_duration);
            assert!(!outcome.complete);
            assert_eq!(count, stop_index + 1);
            assert_eq!(stop_clock.reads(), expected_stop_traces[case_index]);
        }
    }

    #[test]
    fn streaming_preserves_raw_unpaired_utf16_and_reader_reverse_order() {
        let root = PathBuf::from(r"C:\task3-utf16");
        let unpaired = unpaired_name();
        let exclusions = ScanExclusions::default();
        for reverse_enumeration in [false, true] {
            for reverse in [false, true] {
                let mut entries = vec![
                    (1, OsString::from("alpha.txt")),
                    (2, OsString::from("树.txt")),
                    (3, unpaired.clone()),
                ];
                if reverse_enumeration {
                    entries.reverse();
                }
                let reader = ScriptedReader::default()
                    .with_status(&root, Ok(metadata(EntryKind::Directory, 0, 1, false)))
                    .with_directory(&root, entries)
                    .with_status(
                        &root.join("alpha.txt"),
                        Ok(metadata(EntryKind::File, 1, 2, false)),
                    )
                    .with_status(
                        &root.join("树.txt"),
                        Ok(metadata(EntryKind::File, 2, 3, false)),
                    )
                    .with_status(
                        &root.join(&unpaired),
                        Ok(metadata(EntryKind::File, 3, 4, false)),
                    );
                let clock = ManualClock::new();
                let mut config = config(&root);
                config.render.reverse_sort = reverse;
                let mut entries = Vec::new();
                scan_streaming_with_services(
                    &config,
                    &services(&reader, &exclusions, &clock),
                    |event| {
                        if let StreamEvent::Entry(entry) = event {
                            entries.push(entry);
                        }
                        Ok(StreamControl::Continue)
                    },
                )
                .expect("raw UTF-16 fixture should scan");
                let mut expected_names = vec![
                    "alpha.txt".to_string(),
                    "树.txt".to_string(),
                    "\u{FFFD}.txt".to_string(),
                ];
                if reverse {
                    expected_names.reverse();
                }
                assert_eq!(
                    entries
                        .iter()
                        .map(|entry| entry.name.clone())
                        .collect::<Vec<_>>(),
                    expected_names
                );
                let unpaired_entry = entries
                    .iter()
                    .find(|entry| {
                        raw_units(&entry.path).ends_with(&[
                            0xD800,
                            b'.' as u16,
                            b't' as u16,
                            b'x' as u16,
                            b't' as u16,
                        ])
                    })
                    .expect("unpaired raw path must be preserved");
                assert_eq!(unpaired_entry.name, "\u{FFFD}.txt");
            }
        }
    }
}
