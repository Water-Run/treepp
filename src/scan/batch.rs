use std::path::{Path, PathBuf};

use rayon::prelude::*;

use crate::config::Config;
use crate::error::{ScanError, TreeppError};

use super::gitignore::GitignoreChain;
use super::reader::{DirectoryKernel, ScannedEntry};
use super::{Diagnostic, EntryKind, EntryMetadata, TreeNode, VisibleStats};

#[derive(Debug)]
pub(super) struct BatchSubtree {
    pub(super) node: TreeNode,
    pub(super) visible_stats: VisibleStats,
    pub(super) diagnostics: Vec<Diagnostic>,
    pub(super) complete: bool,
    pub(super) bytes: u64,
}

struct IndexedChildResult {
    sorted_index: usize,
    result: Result<BatchSubtree, ScanError>,
}

struct MeasureOutcome {
    bytes: u64,
    diagnostics: Vec<Diagnostic>,
    complete: bool,
}

struct MeasureChildContext {
    sorted_index: usize,
    path: PathBuf,
    depth: usize,
    inherited: GitignoreChain,
}

struct IndexedMeasureResult {
    sorted_index: usize,
    result: Result<MeasureOutcome, ScanError>,
}

struct ChildContext {
    sorted_index: usize,
    entry: ScannedEntry,
    depth: usize,
    child_gitignore: GitignoreChain,
    options: BatchOptions,
}

#[derive(Clone, Copy)]
pub(super) struct BatchOptions {
    max_depth: Option<usize>,
    show_files: bool,
    show_disk_usage: bool,
}

impl BatchOptions {
    pub(super) fn from_config(config: &Config) -> Self {
        Self {
            max_depth: config.scan.max_depth,
            show_files: config.scan.show_files,
            show_disk_usage: config.render.show_disk_usage,
        }
    }
}

pub(super) trait NodeFactory: Sync {
    fn record(&self, visible_depth: usize, kind: EntryKind, path: &Path);
}

#[derive(Clone, Copy, Default)]
pub(super) struct ProductionNodeFactory;

impl NodeFactory for ProductionNodeFactory {
    #[inline]
    fn record(&self, _visible_depth: usize, _kind: EntryKind, _path: &Path) {}
}

fn make_file_node<N: NodeFactory>(
    factory: &N,
    visible_depth: usize,
    path: PathBuf,
    metadata: EntryMetadata,
) -> TreeNode {
    factory.record(visible_depth, EntryKind::File, &path);
    TreeNode::new(path, EntryKind::File, metadata)
}

pub(super) fn make_directory_node<N: NodeFactory>(
    factory: &N,
    visible_depth: usize,
    path: PathBuf,
    metadata: EntryMetadata,
    children: Vec<TreeNode>,
    disk_usage: Option<u64>,
) -> TreeNode {
    factory.record(visible_depth, EntryKind::Directory, &path);
    let mut node = TreeNode::with_children(path, EntryKind::Directory, metadata, children);
    node.disk_usage = disk_usage;
    node
}

fn add_visible_stats(
    destination: &mut VisibleStats,
    source: VisibleStats,
    path: &Path,
) -> Result<(), ScanError> {
    destination.directories = u64::checked_add(destination.directories, source.directories)
        .ok_or_else(|| ScanError::WalkError {
            message: "visible directory count overflow".to_string(),
            path: Some(path.to_path_buf()),
        })?;
    destination.files =
        u64::checked_add(destination.files, source.files).ok_or_else(|| ScanError::WalkError {
            message: "visible file count overflow".to_string(),
            path: Some(path.to_path_buf()),
        })?;
    Ok(())
}

fn checked_add_usage(total: u64, addend: u64, directory: &Path) -> Result<u64, ScanError> {
    total
        .checked_add(addend)
        .ok_or_else(|| ScanError::DiskUsageOverflow {
            path: directory.to_path_buf(),
        })
}

fn recursive_batch_error(error: TreeppError, path: &Path) -> ScanError {
    match error {
        TreeppError::Scan(error) => error,
        error => ScanError::WalkError {
            message: format!("unexpected recursive batch error: {error}"),
            path: Some(path.to_path_buf()),
        },
    }
}

fn visible_len(count: usize, field: &str, path: &Path) -> Result<u64, ScanError> {
    u64::try_from(count).map_err(|source| ScanError::WalkError {
        message: format!("visible {field} count conversion failed: {source}"),
        path: Some(path.to_path_buf()),
    })
}

trait IndexedSlot {
    type Output;

    fn into_slot(self) -> (usize, Self::Output);
}

impl IndexedSlot for IndexedChildResult {
    type Output = Result<BatchSubtree, ScanError>;

    fn into_slot(self) -> (usize, Self::Output) {
        (self.sorted_index, self.result)
    }
}

impl IndexedSlot for IndexedMeasureResult {
    type Output = Result<MeasureOutcome, ScanError>;

    fn into_slot(self) -> (usize, Self::Output) {
        (self.sorted_index, self.result)
    }
}

fn restore_sorted_slots<I: IndexedSlot>(
    path: &Path,
    slot_count: usize,
    results: Vec<I>,
) -> Result<Vec<I::Output>, ScanError> {
    let mut slots: Vec<Option<I::Output>> =
        std::iter::repeat_with(|| None).take(slot_count).collect();

    for indexed in results {
        let (index, result) = indexed.into_slot();
        if index >= slot_count {
            return Err(ScanError::WalkError {
                message: format!(
                    "batch slot index out of range: index {index}, slot count {slot_count}"
                ),
                path: Some(path.to_path_buf()),
            });
        }
        if slots[index].is_some() {
            return Err(ScanError::WalkError {
                message: format!("duplicate batch slot index: {index}"),
                path: Some(path.to_path_buf()),
            });
        }
        slots[index] = Some(result);
    }

    slots
        .into_iter()
        .enumerate()
        .map(|(index, result)| {
            result.ok_or_else(|| ScanError::WalkError {
                message: format!("missing batch slot index: {index}"),
                path: Some(path.to_path_buf()),
            })
        })
        .collect()
}

fn leaf_subtree<N: NodeFactory>(
    entry: ScannedEntry,
    depth: usize,
    disk_usage: bool,
    factory: &N,
) -> BatchSubtree {
    let ScannedEntry {
        name: _,
        path,
        kind: _,
        metadata,
        can_recurse: _,
        original_index: _,
    } = entry;
    BatchSubtree {
        node: make_directory_node(
            factory,
            depth,
            path,
            metadata,
            Vec::new(),
            disk_usage.then_some(0),
        ),
        visible_stats: VisibleStats::default(),
        diagnostics: Vec::new(),
        complete: true,
        bytes: 0,
    }
}

fn walk_child_directory<N: NodeFactory>(
    path: PathBuf,
    depth: usize,
    metadata: EntryMetadata,
    kernel: &DirectoryKernel<'_>,
    options: BatchOptions,
    parent_chain: &GitignoreChain,
    factory: &N,
) -> Result<BatchSubtree, ScanError> {
    let directory = walk_directory(path.clone(), depth, kernel, options, parent_chain, factory)?;
    let disk_usage = options.show_disk_usage.then_some(directory.bytes);
    Ok(BatchSubtree {
        node: make_directory_node(
            factory,
            depth,
            path,
            metadata,
            directory.children,
            disk_usage,
        ),
        visible_stats: directory.visible_stats,
        diagnostics: directory.diagnostics,
        complete: directory.complete,
        bytes: directory.bytes,
    })
}

pub(super) struct BatchDirectory {
    pub(super) children: Vec<TreeNode>,
    pub(super) visible_stats: VisibleStats,
    pub(super) diagnostics: Vec<Diagnostic>,
    pub(super) complete: bool,
    pub(super) bytes: u64,
}

pub(super) fn walk_directory<N: NodeFactory>(
    path: PathBuf,
    depth: usize,
    kernel: &DirectoryKernel<'_>,
    options: BatchOptions,
    parent_chain: &GitignoreChain,
    factory: &N,
) -> Result<BatchDirectory, ScanError> {
    if options.max_depth.is_some_and(|maximum| depth >= maximum) {
        if options.show_disk_usage {
            let measured = measure_directory(kernel, &path, depth, parent_chain)?;
            return Ok(BatchDirectory {
                children: Vec::new(),
                visible_stats: VisibleStats::default(),
                diagnostics: measured.diagnostics,
                complete: measured.complete,
                bytes: measured.bytes,
            });
        }
        return Ok(BatchDirectory {
            children: Vec::new(),
            visible_stats: VisibleStats::default(),
            diagnostics: Vec::new(),
            complete: true,
            bytes: 0,
        });
    }

    let batch = kernel
        .read_directory_batch(&path, depth, parent_chain)
        .map_err(|error| recursive_batch_error(error, &path))?;
    let mut total = 0;
    if options.show_disk_usage {
        for file in &batch.files {
            total = checked_add_usage(total, file.metadata.size, &path)?;
        }
    }

    let mut visible_stats = VisibleStats {
        directories: visible_len(batch.directories.len(), "directory", &path)?,
        files: if options.show_files {
            visible_len(batch.files.len(), "file", &path)?
        } else {
            0
        },
    };
    let mut children = Vec::with_capacity(
        usize::from(options.show_files) * batch.files.len() + batch.directories.len(),
    );
    if options.show_files {
        children.extend(batch.files.into_iter().map(|entry| {
            let ScannedEntry {
                name: _,
                path,
                kind: _,
                metadata,
                can_recurse: _,
                original_index: _,
            } = entry;
            make_file_node(factory, depth + 1, path, metadata)
        }));
    }

    let child_gitignore = batch.child_gitignore;
    let jobs: Vec<_> = batch
        .directories
        .into_iter()
        .enumerate()
        .map(|(sorted_index, entry)| ChildContext {
            sorted_index,
            entry,
            depth: depth + 1,
            child_gitignore: child_gitignore.clone(),
            options,
        })
        .collect();
    let slot_count = jobs.len();
    let indexed_results: Vec<_> = jobs
        .into_par_iter()
        .map(|job| {
            let sorted_index = job.sorted_index;
            let result = if job.entry.can_recurse {
                walk_child_directory(
                    job.entry.path,
                    job.depth,
                    job.entry.metadata,
                    kernel,
                    job.options,
                    &job.child_gitignore,
                    factory,
                )
            } else {
                Ok(leaf_subtree(
                    job.entry,
                    job.depth,
                    job.options.show_disk_usage,
                    factory,
                ))
            };
            IndexedChildResult {
                sorted_index,
                result,
            }
        })
        .collect();
    let restored = restore_sorted_slots(&path, slot_count, indexed_results)?;

    let mut diagnostics = batch.diagnostics;
    let mut complete = batch.complete;
    for result in restored {
        let subtree = result?;
        if options.show_disk_usage {
            total = checked_add_usage(total, subtree.bytes, &path)?;
        }
        add_visible_stats(&mut visible_stats, subtree.visible_stats, &path)?;
        diagnostics.extend(subtree.diagnostics);
        complete &= subtree.complete;
        children.push(subtree.node);
    }

    Ok(BatchDirectory {
        children,
        visible_stats,
        diagnostics,
        complete,
        bytes: total,
    })
}

fn measure_directory(
    kernel: &DirectoryKernel<'_>,
    path: &Path,
    depth: usize,
    inherited: &GitignoreChain,
) -> Result<MeasureOutcome, ScanError> {
    let batch = kernel
        .read_directory_batch(path, depth, inherited)
        .map_err(|error| recursive_batch_error(error, path))?;
    let mut total = 0;
    for file in &batch.files {
        total = checked_add_usage(total, file.metadata.size, path)?;
    }

    let child_gitignore = batch.child_gitignore;
    let slot_count = batch.directories.len();
    let mut immediate = Vec::new();
    let mut jobs = Vec::new();
    for (sorted_index, entry) in batch.directories.into_iter().enumerate() {
        if entry.can_recurse {
            jobs.push(MeasureChildContext {
                sorted_index,
                path: entry.path,
                depth: depth + 1,
                inherited: child_gitignore.clone(),
            });
        } else {
            immediate.push(IndexedMeasureResult {
                sorted_index,
                result: Ok(MeasureOutcome {
                    bytes: 0,
                    diagnostics: Vec::new(),
                    complete: true,
                }),
            });
        }
    }

    let mut indexed_results: Vec<_> = jobs
        .into_par_iter()
        .map(|job| IndexedMeasureResult {
            sorted_index: job.sorted_index,
            result: measure_directory(kernel, &job.path, job.depth, &job.inherited),
        })
        .collect();
    indexed_results.extend(immediate);
    let restored = restore_sorted_slots(path, slot_count, indexed_results)?;

    let mut diagnostics = batch.diagnostics;
    let mut complete = batch.complete;
    for result in restored {
        let outcome = result?;
        total = checked_add_usage(total, outcome.bytes, path)?;
        diagnostics.extend(outcome.diagnostics);
        complete &= outcome.complete;
    }

    Ok(MeasureOutcome {
        bytes: total,
        diagnostics,
        complete,
    })
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::collections::{HashMap, HashSet, VecDeque};
    use std::ffi::OsString;
    use std::io;
    use std::num::NonZeroUsize;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::{Path, PathBuf};
    use std::rc::Rc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex, mpsc};
    use std::time::{Duration, Instant, SystemTime};

    use ignore::gitignore::{Gitignore, GitignoreBuilder};

    use crate::config::{Config, ErrorPolicy};
    use crate::error::{MatchError, ScanError, TreeppError};

    use super::super::{
        Clock, Diagnostic, DiagnosticKind, DiagnosticOperation, DirectoryKernel, DirectoryRead,
        DirectoryReader, EntryKind, ExclusionMatcher, GitignoreChain, MetadataSnapshot,
        RawDirEntry, ScanServices, TreeNode, VisibleStats, build_gitignore, scan_with_services,
        scan_with_services_and_factory,
    };

    #[derive(Clone, Debug)]
    enum Failure {
        Kind(io::ErrorKind, &'static str),
        Raw(i32),
    }

    impl Failure {
        const fn kind(kind: io::ErrorKind, message: &'static str) -> Self {
            Self::Kind(kind, message)
        }

        const fn raw(code: i32) -> Self {
            Self::Raw(code)
        }

        fn into_io(self) -> io::Error {
            match self {
                Self::Kind(kind, message) => io::Error::new(kind, message),
                Self::Raw(code) => io::Error::from_raw_os_error(code),
            }
        }
    }

    #[derive(Clone, Debug)]
    enum ReadItem {
        Entry {
            original_index: usize,
            name: OsString,
            path: PathBuf,
        },
        Error(Failure),
    }

    impl ReadItem {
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
    struct Calls {
        reads: Vec<PathBuf>,
        statuses: Vec<(PathBuf, usize)>,
        file_reads: Vec<PathBuf>,
        pool_widths: Vec<usize>,
        completions: Vec<PathBuf>,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct FactoryRecord {
        visible_depth: usize,
        kind: EntryKind,
        raw_path: Vec<u16>,
    }

    #[derive(Default)]
    struct RecordingNodeFactory {
        calls: AtomicUsize,
        records: Mutex<Vec<FactoryRecord>>,
        trace: Option<TraceLog>,
    }

    impl super::NodeFactory for RecordingNodeFactory {
        fn record(&self, visible_depth: usize, kind: EntryKind, path: &Path) {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let Some(trace) = &self.trace {
                trace
                    .lock()
                    .expect("trace log should be available")
                    .push(TraceEvent::Factory(path.to_path_buf()));
            }
            self.records
                .lock()
                .expect("factory records should be available")
                .push(FactoryRecord {
                    visible_depth,
                    kind,
                    raw_path: path.as_os_str().encode_wide().collect(),
                });
        }
    }

    impl RecordingNodeFactory {
        fn with_trace(trace: TraceLog) -> Self {
            Self {
                trace: Some(trace),
                ..Self::default()
            }
        }

        fn records(&self) -> Vec<FactoryRecord> {
            self.records
                .lock()
                .expect("factory records should be available")
                .clone()
        }

        fn canonical_records(&self) -> Vec<FactoryRecord> {
            let mut records = self.records();
            records.sort_by(|left, right| {
                left.visible_depth
                    .cmp(&right.visible_depth)
                    .then_with(|| {
                        let left_kind = usize::from(left.kind == EntryKind::File);
                        let right_kind = usize::from(right.kind == EntryKind::File);
                        left_kind.cmp(&right_kind)
                    })
                    .then_with(|| left.raw_path.cmp(&right.raw_path))
            });
            records
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum TraceEvent {
        ClockSample(usize),
        Status(PathBuf),
        ReadStarted(PathBuf),
        ReadCompleted(PathBuf),
        Factory(PathBuf),
    }

    type TraceLog = Arc<Mutex<Vec<TraceEvent>>>;

    #[derive(Default)]
    struct GateState {
        started: Vec<PathBuf>,
        released: HashSet<PathBuf>,
        completed: Vec<PathBuf>,
    }

    #[derive(Default)]
    struct ReadGates {
        paths: HashSet<PathBuf>,
        state: Mutex<GateState>,
        changed: Condvar,
    }

    impl ReadGates {
        fn for_paths(paths: impl IntoIterator<Item = PathBuf>) -> Self {
            Self {
                paths: paths.into_iter().collect(),
                ..Self::default()
            }
        }

        fn block(&self, path: &Path) -> io::Result<()> {
            if !self.paths.contains(path) {
                return Ok(());
            }
            let mut state = self.state.lock().expect("gate lock should be available");
            state.started.push(path.to_path_buf());
            self.changed.notify_all();
            let (state, timeout) = self
                .changed
                .wait_timeout_while(state, Duration::from_secs(10), |state| {
                    !state.released.contains(path)
                })
                .expect("gate lock should remain available");
            if timeout.timed_out() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "scripted child gate timed out",
                ));
            }
            drop(state);
            Ok(())
        }

        fn complete(&self, path: &Path) {
            if self.paths.contains(path) {
                let mut state = self.state.lock().expect("gate lock should be available");
                state.completed.push(path.to_path_buf());
                self.changed.notify_all();
            }
        }

        fn wait_started(&self, count: usize) {
            let state = self.state.lock().expect("gate lock should be available");
            let (state, timeout) = self
                .changed
                .wait_timeout_while(state, Duration::from_secs(10), |state| {
                    state.started.len() < count
                })
                .expect("gate lock should remain available");
            assert!(
                !timeout.timed_out(),
                "only {:?} children started",
                state.started
            );
        }

        fn release(&self, path: &Path) {
            let mut state = self.state.lock().expect("gate lock should be available");
            state.released.insert(path.to_path_buf());
            self.changed.notify_all();
        }

        fn wait_completed(&self, count: usize) {
            let state = self.state.lock().expect("gate lock should be available");
            let (state, timeout) = self
                .changed
                .wait_timeout_while(state, Duration::from_secs(10), |state| {
                    state.completed.len() < count
                })
                .expect("gate lock should remain available");
            assert!(
                !timeout.timed_out(),
                "only {:?} children completed",
                state.completed
            );
        }

        fn completion_order(&self) -> Vec<PathBuf> {
            self.state
                .lock()
                .expect("gate lock should be available")
                .completed
                .clone()
        }
    }

    #[derive(Default)]
    struct ScriptedReader {
        directories: HashMap<PathBuf, Result<Vec<ReadItem>, Failure>>,
        statuses: HashMap<PathBuf, Result<MetadataSnapshot, Failure>>,
        indexed_statuses: HashMap<(PathBuf, usize), Result<MetadataSnapshot, Failure>>,
        files: HashMap<PathBuf, Result<Vec<u8>, Failure>>,
        delays: HashMap<PathBuf, Duration>,
        gates: Option<Arc<ReadGates>>,
        trace: Option<TraceLog>,
        calls: Mutex<Calls>,
        active: AtomicUsize,
        max_active: AtomicUsize,
    }

    impl ScriptedReader {
        fn with_directory(mut self, path: &Path, entries: Vec<ReadItem>) -> Self {
            self.directories.insert(path.to_path_buf(), Ok(entries));
            self
        }

        fn with_directory_error(mut self, path: &Path, failure: Failure) -> Self {
            self.directories.insert(path.to_path_buf(), Err(failure));
            self
        }

        fn with_status(mut self, path: &Path, status: Result<MetadataSnapshot, Failure>) -> Self {
            self.statuses.insert(path.to_path_buf(), status);
            self
        }

        fn with_indexed_status(
            mut self,
            path: &Path,
            original_index: usize,
            status: Result<MetadataSnapshot, Failure>,
        ) -> Self {
            self.indexed_statuses
                .insert((path.to_path_buf(), original_index), status);
            self
        }

        fn with_file(mut self, path: &Path, bytes: Result<Vec<u8>, Failure>) -> Self {
            self.files.insert(path.to_path_buf(), bytes);
            self
        }

        fn with_delay(mut self, path: &Path, delay: Duration) -> Self {
            self.delays.insert(path.to_path_buf(), delay);
            self
        }

        fn with_gates(mut self, gates: Arc<ReadGates>) -> Self {
            self.gates = Some(gates);
            self
        }

        fn with_trace(mut self, trace: TraceLog) -> Self {
            self.trace = Some(trace);
            self
        }

        fn record_trace(&self, event: TraceEvent) {
            if let Some(trace) = &self.trace {
                trace
                    .lock()
                    .expect("trace log should be available")
                    .push(event);
            }
        }

        fn calls(&self) -> Calls {
            self.calls
                .lock()
                .expect("call log should be available")
                .clone()
        }

        fn max_active(&self) -> usize {
            self.max_active.load(Ordering::SeqCst)
        }
    }

    struct ActiveRead<'a>(&'a AtomicUsize);

    impl Drop for ActiveRead<'_> {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    impl DirectoryReader for ScriptedReader {
        fn read_directory(&self, path: &Path) -> io::Result<DirectoryRead> {
            let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_active.fetch_max(active, Ordering::SeqCst);
            let _active = ActiveRead(&self.active);
            self.record_trace(TraceEvent::ReadStarted(path.to_path_buf()));
            {
                let mut calls = self.calls.lock().expect("call log should be available");
                calls.reads.push(path.to_path_buf());
                calls.pool_widths.push(rayon::current_num_threads());
            }
            if let Some(gates) = &self.gates {
                gates.block(path)?;
            }
            if let Some(delay) = self.delays.get(path) {
                std::thread::sleep(*delay);
            }
            let result = self
                .directories
                .get(path)
                .cloned()
                .unwrap_or_else(|| {
                    Err(Failure::kind(
                        io::ErrorKind::NotFound,
                        "unscripted directory",
                    ))
                })
                .map_err(Failure::into_io)
                .map(|entries| DirectoryRead {
                    entries: entries
                        .into_iter()
                        .map(|item| match item {
                            ReadItem::Entry {
                                original_index,
                                name,
                                path,
                            } => Ok(RawDirEntry {
                                original_index,
                                name,
                                path,
                                platform_entry: None,
                            }),
                            ReadItem::Error(failure) => Err(failure.into_io()),
                        })
                        .collect(),
                });
            self.calls
                .lock()
                .expect("call log should be available")
                .completions
                .push(path.to_path_buf());
            self.record_trace(TraceEvent::ReadCompleted(path.to_path_buf()));
            if let Some(gates) = &self.gates {
                gates.complete(path);
            }
            result
        }

        fn entry_status(&self, entry: &RawDirEntry) -> io::Result<MetadataSnapshot> {
            self.record_trace(TraceEvent::Status(entry.path.clone()));
            self.calls
                .lock()
                .expect("call log should be available")
                .statuses
                .push((entry.path.clone(), entry.original_index));
            self.indexed_statuses
                .get(&(entry.path.clone(), entry.original_index))
                .or_else(|| self.statuses.get(&entry.path))
                .cloned()
                .unwrap_or_else(|| {
                    Err(Failure::kind(
                        io::ErrorKind::NotFound,
                        "unscripted metadata",
                    ))
                })
                .map_err(Failure::into_io)
        }

        fn read_file(&self, path: &Path) -> io::Result<Vec<u8>> {
            self.calls
                .lock()
                .expect("call log should be available")
                .file_reads
                .push(path.to_path_buf());
            self.files
                .get(path)
                .cloned()
                .unwrap_or_else(|| Err(Failure::kind(io::ErrorKind::NotFound, "unscripted file")))
                .map_err(Failure::into_io)
        }
    }

    #[derive(Default)]
    struct NoExclusions;

    impl ExclusionMatcher for NoExclusions {
        fn contains(&self, _parent: &Path, _entry: &Path) -> io::Result<bool> {
            Ok(false)
        }
    }

    #[derive(Default)]
    struct ScriptedExclusions {
        excluded: HashSet<PathBuf>,
        failures: HashMap<PathBuf, Failure>,
        calls: Mutex<Vec<(PathBuf, PathBuf)>>,
    }

    impl ScriptedExclusions {
        fn excluding(paths: impl IntoIterator<Item = PathBuf>) -> Self {
            Self {
                excluded: paths.into_iter().collect(),
                ..Self::default()
            }
        }

        fn with_failure(mut self, path: PathBuf, failure: Failure) -> Self {
            self.failures.insert(path, failure);
            self
        }

        fn calls(&self) -> Vec<(PathBuf, PathBuf)> {
            self.calls
                .lock()
                .expect("exclusion calls should be available")
                .clone()
        }
    }

    impl ExclusionMatcher for ScriptedExclusions {
        fn contains(&self, parent: &Path, entry: &Path) -> io::Result<bool> {
            self.calls
                .lock()
                .expect("exclusion calls should be available")
                .push((parent.to_path_buf(), entry.to_path_buf()));
            if let Some(failure) = self.failures.get(entry) {
                return Err(failure.clone().into_io());
            }
            Ok(self.excluded.contains(entry))
        }
    }

    struct CellClock {
        values: Vec<Instant>,
        next: Cell<usize>,
        _local_only: Rc<()>,
    }

    impl CellClock {
        fn with_duration(duration: Duration) -> Self {
            let start = Instant::now();
            Self {
                values: vec![start, start + duration],
                next: Cell::new(0),
                _local_only: Rc::new(()),
            }
        }

        fn calls(&self) -> usize {
            self.next.get()
        }
    }

    impl Clock for CellClock {
        fn now(&self) -> Instant {
            let next = self.next.get();
            self.next.set(next + 1);
            self.values[next]
        }
    }

    struct MutexClock {
        values: Mutex<VecDeque<Instant>>,
        calls: AtomicUsize,
        trace: Option<TraceLog>,
    }

    impl MutexClock {
        fn with_duration(duration: Duration) -> Self {
            Self::with_optional_trace(duration, None)
        }

        fn with_trace(duration: Duration, trace: TraceLog) -> Self {
            Self::with_optional_trace(duration, Some(trace))
        }

        fn with_optional_trace(duration: Duration, trace: Option<TraceLog>) -> Self {
            let start = Instant::now();
            Self {
                values: Mutex::new(VecDeque::from([start, start + duration])),
                calls: AtomicUsize::new(0),
                trace,
            }
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl Clock for MutexClock {
        fn now(&self) -> Instant {
            let sample = self.calls.fetch_add(1, Ordering::SeqCst);
            if let Some(trace) = &self.trace {
                trace
                    .lock()
                    .expect("trace log should be available")
                    .push(TraceEvent::ClockSample(sample));
            }
            self.values
                .lock()
                .expect("clock queue should be available")
                .pop_front()
                .expect("scripted clock should contain two samples")
        }
    }

    #[derive(Debug)]
    struct TestOutcome {
        tree: TreeNode,
        visible_stats: VisibleStats,
        diagnostics: Vec<Diagnostic>,
        complete: bool,
        duration: Duration,
    }

    fn test_services<'a>(
        reader: &'a dyn DirectoryReader,
        exclusions: &'a dyn ExclusionMatcher,
        clock: &'a dyn Clock,
        gitignore_build: super::super::GitignoreBuildFn,
    ) -> ScanServices<'a> {
        ScanServices {
            directories: reader,
            exclusions,
            clock,
            gitignore_build,
        }
    }

    fn run_batch(
        config: &Config,
        reader: &dyn DirectoryReader,
        clock: &dyn Clock,
    ) -> Result<TestOutcome, TreeppError> {
        let exclusions = NoExclusions;
        let services = test_services(reader, &exclusions, clock, build_gitignore);
        let outcome = scan_with_services(config, &services)?;
        Ok(TestOutcome {
            visible_stats: outcome.visible_stats,
            tree: outcome.value,
            diagnostics: outcome.diagnostics,
            complete: outcome.complete,
            duration: outcome.duration,
        })
    }

    fn run_batch_with_factory(
        config: &Config,
        reader: &dyn DirectoryReader,
        clock: &dyn Clock,
        factory: &RecordingNodeFactory,
    ) -> Result<TestOutcome, TreeppError> {
        let exclusions = NoExclusions;
        let services = test_services(reader, &exclusions, clock, build_gitignore);
        let outcome = scan_with_services_and_factory(config, &services, factory)?;
        Ok(TestOutcome {
            visible_stats: outcome.visible_stats,
            tree: outcome.value,
            diagnostics: outcome.diagnostics,
            complete: outcome.complete,
            duration: outcome.duration,
        })
    }

    fn run_batch_with_factory_and_exclusions(
        config: &Config,
        reader: &dyn DirectoryReader,
        exclusions: &dyn ExclusionMatcher,
        clock: &dyn Clock,
        factory: &RecordingNodeFactory,
    ) -> Result<TestOutcome, TreeppError> {
        let services = test_services(reader, exclusions, clock, build_gitignore);
        let outcome = scan_with_services_and_factory(config, &services, factory)?;
        Ok(TestOutcome {
            visible_stats: outcome.visible_stats,
            tree: outcome.value,
            diagnostics: outcome.diagnostics,
            complete: outcome.complete,
            duration: outcome.duration,
        })
    }

    fn status(kind: EntryKind, size: u64, seconds: u64, reparse: bool) -> MetadataSnapshot {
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

    fn hidden_status(kind: EntryKind, size: u64, seconds: u64) -> MetadataSnapshot {
        let mut status = status(kind, size, seconds, false);
        status.windows_attributes |= 0x2;
        status
    }

    fn failed_gitignore_build(_builder: &GitignoreBuilder) -> Result<Gitignore, ignore::Error> {
        Err(ignore::Error::InvalidDefinition)
    }

    fn inherited_gitignore(root: &Path, lines: &[&str]) -> GitignoreChain {
        let mut builder = GitignoreBuilder::new(root);
        for line in lines {
            builder
                .add_line(None, line)
                .expect("test gitignore rule should parse");
        }
        GitignoreChain::new().with_child(Arc::new(
            builder
                .build()
                .expect("test inherited gitignore should build"),
        ))
    }

    fn config(root: &Path, threads: usize) -> Config {
        let mut config = Config::with_root(root.to_path_buf());
        config.batch_mode = true;
        config.scan.show_files = true;
        config.scan.thread_count =
            NonZeroUsize::new(threads).expect("test thread count is non-zero");
        config.render.show_size = true;
        config.render.show_date = true;
        config.scan.error_policy = ErrorPolicy::Warn;
        config
    }

    fn unpaired_file() -> OsString {
        OsString::from_wide(&[0xD800, b'.' as u16, b't' as u16, b'x' as u16, b't' as u16])
    }

    fn unpaired_directory() -> OsString {
        OsString::from_wide(&[0xD801, b'-' as u16, b'd' as u16, b'i' as u16, b'r' as u16])
    }

    fn permute<T>(values: &mut [T], seed: usize) {
        if !values.is_empty() {
            values.rotate_left(seed % values.len());
            if seed % 2 == 1 {
                values.reverse();
            }
        }
    }

    fn structural_reader(root: &Path, seed: usize) -> ScriptedReader {
        let same = root.join("same.txt");
        let alpha = root.join("alpha-dir");
        let inner = alpha.join("inner-dir");
        let link = root.join("middle-link");
        let zulu = root.join("zulu-dir");
        let unicode = root.join("树-dir");
        let unpaired_dir = root.join(unpaired_directory());
        let unpaired_file = unpaired_file();
        let mut root_entries = vec![
            ReadItem::entry(root, 70, "Alpha.txt"),
            ReadItem::entry(root, 71, "alpha.txt"),
            ReadItem::entry(root, 7, "same.txt"),
            ReadItem::entry(root, 12, "same.txt"),
            ReadItem::entry(root, 1, "same.txt"),
            ReadItem::entry(root, 60, "树.txt"),
            ReadItem::entry(root, 61, unpaired_file.clone()),
            ReadItem::entry(root, 40, "alpha-dir"),
            ReadItem::entry(root, 41, "middle-link"),
            ReadItem::entry(root, 42, "zulu-dir"),
            ReadItem::entry(root, 43, "树-dir"),
            ReadItem::entry(root, 44, unpaired_directory()),
            ReadItem::Error(Failure::kind(io::ErrorKind::Other, "root iterator")),
        ];
        permute(&mut root_entries, seed);

        let mut alpha_entries = vec![
            ReadItem::entry(&alpha, 5, "inner-dir"),
            ReadItem::entry(&alpha, 4, "inside-a.txt"),
            ReadItem::entry(&alpha, 6, "bad.txt"),
        ];
        permute(&mut alpha_entries, seed * 3 + 1);

        ScriptedReader::default()
            .with_status(root, Ok(status(EntryKind::Directory, 999, 1_000, false)))
            .with_directory(root, root_entries)
            .with_status(
                &root.join("Alpha.txt"),
                Ok(status(EntryKind::File, 5, 105, false)),
            )
            .with_status(
                &root.join("alpha.txt"),
                Ok(status(EntryKind::File, 6, 106, false)),
            )
            .with_indexed_status(&same, 1, Ok(status(EntryKind::File, 10, 110, false)))
            .with_indexed_status(&same, 7, Ok(status(EntryKind::File, 70, 170, false)))
            .with_indexed_status(&same, 12, Ok(status(EntryKind::File, 120, 220, false)))
            .with_status(
                &root.join("树.txt"),
                Ok(status(EntryKind::File, 8, 108, false)),
            )
            .with_status(
                &root.join(unpaired_file),
                Ok(status(EntryKind::File, 9, 109, false)),
            )
            .with_status(&alpha, Ok(status(EntryKind::Directory, 0, 201, false)))
            .with_status(&link, Ok(status(EntryKind::Directory, 0, 202, true)))
            .with_status(&zulu, Ok(status(EntryKind::Directory, 0, 203, false)))
            .with_status(&unicode, Ok(status(EntryKind::Directory, 0, 204, false)))
            .with_status(
                &unpaired_dir,
                Ok(status(EntryKind::Directory, 0, 205, false)),
            )
            .with_directory(&alpha, alpha_entries)
            .with_status(
                &alpha.join("inside-a.txt"),
                Ok(status(EntryKind::File, 21, 301, false)),
            )
            .with_status(
                &alpha.join("bad.txt"),
                Err(Failure::kind(
                    io::ErrorKind::PermissionDenied,
                    "alpha metadata",
                )),
            )
            .with_status(&inner, Ok(status(EntryKind::Directory, 0, 302, false)))
            .with_directory(&inner, vec![ReadItem::entry(&inner, 1, "deep.txt")])
            .with_status(
                &inner.join("deep.txt"),
                Ok(status(EntryKind::File, 31, 401, false)),
            )
            .with_directory_error(
                &zulu,
                Failure::kind(io::ErrorKind::NotFound, "zulu vanished"),
            )
            .with_directory(&unicode, Vec::new())
            .with_directory(&unpaired_dir, Vec::new())
            .with_delay(
                &alpha,
                Duration::from_micros(
                    u64::try_from((seed.wrapping_mul(11) + 1) % 5).unwrap() * 150,
                ),
            )
            .with_delay(
                &zulu,
                Duration::from_micros(u64::try_from((seed.wrapping_mul(7) + 2) % 5).unwrap() * 150),
            )
            .with_delay(
                &unicode,
                Duration::from_micros(u64::try_from((seed.wrapping_mul(5) + 3) % 5).unwrap() * 150),
            )
            .with_delay(
                &unpaired_dir,
                Duration::from_micros(u64::try_from((seed.wrapping_mul(3) + 4) % 5).unwrap() * 150),
            )
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct NodeProjection {
        raw_path: Vec<u16>,
        display: String,
        kind: EntryKind,
        size: u64,
        modified: Option<SystemTime>,
        created: Option<SystemTime>,
        disk_usage: Option<u64>,
        children: Vec<NodeProjection>,
    }

    impl NodeProjection {
        fn from_tree(node: &TreeNode) -> Self {
            Self {
                raw_path: node.path.as_os_str().encode_wide().collect(),
                display: node.name.clone(),
                kind: node.kind,
                size: node.metadata.size,
                modified: node.metadata.modified,
                created: node.metadata.created,
                disk_usage: node.disk_usage,
                children: node.children.iter().map(Self::from_tree).collect(),
            }
        }
    }

    fn expected_node(
        path: PathBuf,
        display: String,
        kind: EntryKind,
        size: u64,
        seconds: u64,
        children: Vec<NodeProjection>,
    ) -> NodeProjection {
        NodeProjection {
            raw_path: path.as_os_str().encode_wide().collect(),
            display,
            kind,
            size,
            modified: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)),
            created: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds + 1)),
            disk_usage: None,
            children,
        }
    }

    fn expected_structural_projection(root: &Path, reverse: bool) -> NodeProjection {
        let mut files = vec![
            expected_node(
                root.join("Alpha.txt"),
                "Alpha.txt".to_string(),
                EntryKind::File,
                5,
                105,
                Vec::new(),
            ),
            expected_node(
                root.join("alpha.txt"),
                "alpha.txt".to_string(),
                EntryKind::File,
                6,
                106,
                Vec::new(),
            ),
            expected_node(
                root.join("same.txt"),
                "same.txt".to_string(),
                EntryKind::File,
                10,
                110,
                Vec::new(),
            ),
            expected_node(
                root.join("same.txt"),
                "same.txt".to_string(),
                EntryKind::File,
                70,
                170,
                Vec::new(),
            ),
            expected_node(
                root.join("same.txt"),
                "same.txt".to_string(),
                EntryKind::File,
                120,
                220,
                Vec::new(),
            ),
            expected_node(
                root.join("树.txt"),
                "树.txt".to_string(),
                EntryKind::File,
                8,
                108,
                Vec::new(),
            ),
            expected_node(
                root.join(unpaired_file()),
                "�.txt".to_string(),
                EntryKind::File,
                9,
                109,
                Vec::new(),
            ),
        ];
        let alpha = root.join("alpha-dir");
        let inner = alpha.join("inner-dir");
        let mut alpha_children = vec![
            expected_node(
                alpha.join("inside-a.txt"),
                "inside-a.txt".to_string(),
                EntryKind::File,
                21,
                301,
                Vec::new(),
            ),
            expected_node(
                inner.clone(),
                "inner-dir".to_string(),
                EntryKind::Directory,
                0,
                302,
                vec![expected_node(
                    inner.join("deep.txt"),
                    "deep.txt".to_string(),
                    EntryKind::File,
                    31,
                    401,
                    Vec::new(),
                )],
            ),
        ];
        alpha_children[1].disk_usage = Some(31);
        let mut directories = vec![
            expected_node(
                alpha,
                "alpha-dir".to_string(),
                EntryKind::Directory,
                0,
                201,
                alpha_children,
            ),
            expected_node(
                root.join("middle-link"),
                "middle-link".to_string(),
                EntryKind::Directory,
                0,
                202,
                Vec::new(),
            ),
            expected_node(
                root.join("zulu-dir"),
                "zulu-dir".to_string(),
                EntryKind::Directory,
                0,
                203,
                Vec::new(),
            ),
            expected_node(
                root.join("树-dir"),
                "树-dir".to_string(),
                EntryKind::Directory,
                0,
                204,
                Vec::new(),
            ),
            expected_node(
                root.join(unpaired_directory()),
                "�-dir".to_string(),
                EntryKind::Directory,
                0,
                205,
                Vec::new(),
            ),
        ];
        if reverse {
            files.reverse();
            directories.reverse();
        }
        for directory in &mut directories {
            directory.disk_usage = Some(match directory.display.as_str() {
                "alpha-dir" => 52,
                _ => 0,
            });
        }
        files.extend(directories);
        let mut root_node = expected_node(
            root.to_path_buf(),
            root.file_name()
                .unwrap_or(root.as_os_str())
                .to_string_lossy()
                .into_owned(),
            EntryKind::Directory,
            0,
            1_000,
            files,
        );
        root_node.disk_usage = Some(280);
        root_node
    }

    fn depth_reader(root: &Path) -> ScriptedReader {
        let alpha = root.join("alpha");
        let beta = alpha.join("beta");
        let gamma = beta.join("gamma");
        let empty = root.join("empty");
        let link = root.join("link");
        ScriptedReader::default()
            .with_status(root, Ok(status(EntryKind::Directory, 0, 10, false)))
            .with_directory(
                root,
                vec![
                    ReadItem::entry(root, 4, "link"),
                    ReadItem::entry(root, 3, "empty"),
                    ReadItem::entry(root, 2, "alpha"),
                    ReadItem::entry(root, 1, "root.bin"),
                ],
            )
            .with_status(
                &root.join("root.bin"),
                Ok(status(EntryKind::File, 1, 11, false)),
            )
            .with_status(&alpha, Ok(status(EntryKind::Directory, 0, 20, false)))
            .with_status(&empty, Ok(status(EntryKind::Directory, 0, 21, false)))
            .with_status(&link, Ok(status(EntryKind::Directory, 0, 22, true)))
            .with_directory(
                &alpha,
                vec![
                    ReadItem::entry(&alpha, 2, "beta"),
                    ReadItem::entry(&alpha, 1, "alpha.bin"),
                ],
            )
            .with_status(
                &alpha.join("alpha.bin"),
                Ok(status(EntryKind::File, 10, 23, false)),
            )
            .with_status(&beta, Ok(status(EntryKind::Directory, 0, 30, false)))
            .with_directory(
                &beta,
                vec![
                    ReadItem::entry(&beta, 2, "gamma"),
                    ReadItem::entry(&beta, 1, "beta.bin"),
                ],
            )
            .with_status(
                &beta.join("beta.bin"),
                Ok(status(EntryKind::File, 100, 31, false)),
            )
            .with_status(&gamma, Ok(status(EntryKind::Directory, 0, 40, false)))
            .with_directory(&gamma, vec![ReadItem::entry(&gamma, 1, "gamma.bin")])
            .with_status(
                &gamma.join("gamma.bin"),
                Ok(status(EntryKind::File, 1_000, 41, false)),
            )
            .with_directory(&empty, Vec::new())
    }

    fn expected_depth_projection(root: &Path) -> NodeProjection {
        let alpha = root.join("alpha");
        let beta = alpha.join("beta");
        let gamma = beta.join("gamma");
        let mut gamma_node = expected_node(
            gamma.clone(),
            "gamma".to_string(),
            EntryKind::Directory,
            0,
            40,
            vec![expected_node(
                gamma.join("gamma.bin"),
                "gamma.bin".to_string(),
                EntryKind::File,
                1_000,
                41,
                Vec::new(),
            )],
        );
        gamma_node.disk_usage = Some(1_000);
        let mut beta_node = expected_node(
            beta.clone(),
            "beta".to_string(),
            EntryKind::Directory,
            0,
            30,
            vec![
                expected_node(
                    beta.join("beta.bin"),
                    "beta.bin".to_string(),
                    EntryKind::File,
                    100,
                    31,
                    Vec::new(),
                ),
                gamma_node,
            ],
        );
        beta_node.disk_usage = Some(1_100);
        let mut alpha_node = expected_node(
            alpha.clone(),
            "alpha".to_string(),
            EntryKind::Directory,
            0,
            20,
            vec![
                expected_node(
                    alpha.join("alpha.bin"),
                    "alpha.bin".to_string(),
                    EntryKind::File,
                    10,
                    23,
                    Vec::new(),
                ),
                beta_node,
            ],
        );
        alpha_node.disk_usage = Some(1_110);
        let mut empty = expected_node(
            root.join("empty"),
            "empty".to_string(),
            EntryKind::Directory,
            0,
            21,
            Vec::new(),
        );
        empty.disk_usage = Some(0);
        let mut link = expected_node(
            root.join("link"),
            "link".to_string(),
            EntryKind::Directory,
            0,
            22,
            Vec::new(),
        );
        link.disk_usage = Some(0);
        let mut root_node = expected_node(
            root.to_path_buf(),
            root.file_name()
                .unwrap_or(root.as_os_str())
                .to_string_lossy()
                .into_owned(),
            EntryKind::Directory,
            0,
            10,
            vec![
                expected_node(
                    root.join("root.bin"),
                    "root.bin".to_string(),
                    EntryKind::File,
                    1,
                    11,
                    Vec::new(),
                ),
                alpha_node,
                empty,
                link,
            ],
        );
        root_node.disk_usage = Some(1_111);
        root_node
    }

    fn prune_projection(
        node: &mut NodeProjection,
        depth: usize,
        max_depth: Option<usize>,
        show_files: bool,
    ) {
        if max_depth.is_some_and(|maximum| depth >= maximum) {
            node.children.clear();
            return;
        }
        if !show_files {
            node.children
                .retain(|child| child.kind == EntryKind::Directory);
        }
        for child in &mut node.children {
            prune_projection(child, depth + 1, max_depth, show_files);
        }
    }

    fn clear_directory_usage(node: &mut NodeProjection) {
        if node.kind == EntryKind::Directory {
            node.disk_usage = None;
        }
        for child in &mut node.children {
            clear_directory_usage(child);
        }
    }

    fn projection_stats(node: &NodeProjection) -> VisibleStats {
        fn visit(node: &NodeProjection, stats: &mut VisibleStats) {
            for child in &node.children {
                match child.kind {
                    EntryKind::Directory => stats.directories += 1,
                    EntryKind::File => stats.files += 1,
                }
                visit(child, stats);
            }
        }

        let mut stats = VisibleStats::default();
        visit(node, &mut stats);
        stats
    }

    fn projection_factory_records(node: &NodeProjection) -> Vec<FactoryRecord> {
        fn visit(node: &NodeProjection, depth: usize, records: &mut Vec<FactoryRecord>) {
            records.push(FactoryRecord {
                visible_depth: depth,
                kind: node.kind,
                raw_path: node.raw_path.clone(),
            });
            for child in &node.children {
                visit(child, depth + 1, records);
            }
        }

        let mut records = Vec::new();
        visit(node, 0, &mut records);
        records.sort_by(|left, right| {
            left.visible_depth
                .cmp(&right.visible_depth)
                .then_with(|| {
                    usize::from(left.kind == EntryKind::File)
                        .cmp(&usize::from(right.kind == EntryKind::File))
                })
                .then_with(|| left.raw_path.cmp(&right.raw_path))
        });
        records
    }

    fn expected_depth_reads(root: &Path) -> Vec<Vec<u16>> {
        let alpha = root.join("alpha");
        let beta = alpha.join("beta");
        sorted_paths(&[
            root.to_path_buf(),
            alpha.clone(),
            beta.clone(),
            beta.join("gamma"),
            root.join("empty"),
        ])
    }

    fn append_u64(bytes: &mut Vec<u8>, value: u64) {
        bytes.extend_from_slice(&value.to_le_bytes());
    }

    fn encode_projection(node: &NodeProjection, bytes: &mut Vec<u8>) {
        append_u64(bytes, u64::try_from(node.raw_path.len()).unwrap());
        for unit in &node.raw_path {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        append_u64(bytes, u64::try_from(node.display.len()).unwrap());
        bytes.extend_from_slice(node.display.as_bytes());
        bytes.push(match node.kind {
            EntryKind::Directory => 0,
            EntryKind::File => 1,
        });
        append_u64(bytes, node.size);
        for value in [node.modified, node.created] {
            let seconds = value.map(|time| {
                time.duration_since(SystemTime::UNIX_EPOCH)
                    .expect("test timestamps follow the epoch")
                    .as_secs()
            });
            append_u64(bytes, seconds.unwrap_or(u64::MAX));
        }
        append_u64(bytes, node.disk_usage.unwrap_or(u64::MAX));
        append_u64(bytes, u64::try_from(node.children.len()).unwrap());
        for child in &node.children {
            encode_projection(child, bytes);
        }
    }

    fn projection_bytes(node: &NodeProjection) -> Vec<u8> {
        let mut bytes = Vec::new();
        encode_projection(node, &mut bytes);
        bytes
    }

    fn raw_path(path: &Path) -> Vec<u16> {
        path.as_os_str().encode_wide().collect()
    }

    fn root_child_index(node: &NodeProjection, path: &Path) -> usize {
        let expected_path = raw_path(path);
        node.children
            .iter()
            .position(|child| child.raw_path == expected_path)
            .unwrap_or_else(|| panic!("projection is missing {}", path.display()))
    }

    fn sorted_paths(paths: &[PathBuf]) -> Vec<Vec<u16>> {
        let mut paths: Vec<_> = paths.iter().map(|path| raw_path(path)).collect();
        paths.sort();
        paths
    }

    fn sorted_statuses(statuses: &[(PathBuf, usize)]) -> Vec<(Vec<u16>, usize)> {
        let mut statuses: Vec<_> = statuses
            .iter()
            .map(|(path, original_index)| (raw_path(path), *original_index))
            .collect();
        statuses.sort();
        statuses
    }

    fn expected_structural_statuses(root: &Path) -> Vec<(Vec<u16>, usize)> {
        let alpha = root.join("alpha-dir");
        let inner = alpha.join("inner-dir");
        let paths_and_indices = [
            (root.to_path_buf(), 0),
            (root.join("Alpha.txt"), 70),
            (root.join("alpha.txt"), 71),
            (root.join("same.txt"), 7),
            (root.join("same.txt"), 12),
            (root.join("same.txt"), 1),
            (root.join("树.txt"), 60),
            (root.join(unpaired_file()), 61),
            (alpha.clone(), 40),
            (root.join("middle-link"), 41),
            (root.join("zulu-dir"), 42),
            (root.join("树-dir"), 43),
            (root.join(unpaired_directory()), 44),
            (inner.clone(), 5),
            (alpha.join("inside-a.txt"), 4),
            (alpha.join("bad.txt"), 6),
            (inner.join("deep.txt"), 1),
        ];
        let mut statuses: Vec<_> = paths_and_indices
            .into_iter()
            .map(|(path, original_index)| (raw_path(&path), original_index))
            .collect();
        statuses.sort();
        statuses
    }

    fn expected_structural_reads(root: &Path) -> Vec<Vec<u16>> {
        let alpha = root.join("alpha-dir");
        sorted_paths(&[
            root.to_path_buf(),
            alpha.clone(),
            alpha.join("inner-dir"),
            root.join("zulu-dir"),
            root.join("树-dir"),
            root.join(unpaired_directory()),
        ])
    }

    fn expected_structural_diagnostics(root: &Path) -> Vec<Diagnostic> {
        vec![
            Diagnostic {
                path: root.to_path_buf(),
                operation: DiagnosticOperation::ReadEntry,
                kind: DiagnosticKind::Io,
                message: "root iterator".to_string(),
                os_code: None,
            },
            Diagnostic {
                path: root.join("alpha-dir").join("bad.txt"),
                operation: DiagnosticOperation::Metadata,
                kind: DiagnosticKind::PermissionDenied,
                message: "alpha metadata".to_string(),
                os_code: None,
            },
            Diagnostic {
                path: root.join("zulu-dir"),
                operation: DiagnosticOperation::ReadDirectory,
                kind: DiagnosticKind::NotFound,
                message: "zulu vanished".to_string(),
                os_code: None,
            },
        ]
    }

    fn batch_production_source() -> &'static str {
        include_str!("batch.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("batch source has a test boundary")
    }

    fn scan_production_source() -> &'static str {
        let source = include_str!("../scan.rs");
        let marker = "#[cfg(test)]\nmod tests {";
        let index = source
            .find(marker)
            .expect("scan source has a top-level test boundary");
        &source[..index]
    }

    #[test]
    fn batch_scan_is_byte_stable_across_threads_delays_and_raw_orders() {
        let root = PathBuf::from(r"C:\task4-stability");
        let mut completion_orders = HashSet::new();
        for reverse in [false, true] {
            let expected = expected_structural_projection(&root, reverse);
            let expected_bytes = projection_bytes(&expected);
            for threads in [1, 2, 4, 8] {
                for repetition in 0..25 {
                    let seed = repetition + threads * 31 + usize::from(reverse) * 131;
                    let reader = structural_reader(&root, seed);
                    let clock = CellClock::with_duration(Duration::from_millis(17));
                    let mut config = config(&root, threads);
                    config.render.reverse_sort = reverse;
                    config.render.show_disk_usage = true;
                    let outcome = run_batch(&config, &reader, &clock).unwrap();
                    assert_eq!(
                        projection_bytes(&NodeProjection::from_tree(&outcome.tree)),
                        expected_bytes,
                        "reverse={reverse} threads={threads} repetition={repetition}"
                    );
                    assert_eq!(
                        outcome.visible_stats,
                        VisibleStats {
                            directories: 6,
                            files: 9,
                        }
                    );
                    assert_eq!(outcome.diagnostics, expected_structural_diagnostics(&root));
                    assert!(!outcome.complete);
                    assert_eq!(clock.calls(), 2);
                    assert!(
                        !reader.calls().reads.contains(&root.join("middle-link")),
                        "reparse directory was read"
                    );
                    let child_completions: Vec<_> = reader
                        .calls()
                        .completions
                        .into_iter()
                        .filter(|path| path != &root)
                        .collect();
                    completion_orders.insert(child_completions);
                }
            }
        }
        assert!(
            completion_orders.len() >= 2,
            "worker schedules did not produce distinct completion orders"
        );
        assert!(
            batch_production_source().contains("struct IndexedChildResult"),
            "RED: stable output still relies on the legacy implicit Rayon collection order"
        );
    }

    fn strict_reader(root: &Path, seed: usize) -> ScriptedReader {
        let alpha = root.join("alpha");
        let deep = alpha.join("deep");
        let zulu = root.join("zulu");
        let mut root_entries = vec![
            ReadItem::entry(root, 9, "zulu"),
            ReadItem::entry(root, 1, "alpha"),
        ];
        permute(&mut root_entries, seed);
        ScriptedReader::default()
            .with_status(root, Ok(status(EntryKind::Directory, 0, 10, false)))
            .with_directory(root, root_entries)
            .with_status(&alpha, Ok(status(EntryKind::Directory, 0, 20, false)))
            .with_status(&zulu, Ok(status(EntryKind::Directory, 0, 30, false)))
            .with_directory(&alpha, vec![ReadItem::entry(&alpha, 0, "deep")])
            .with_status(&deep, Ok(status(EntryKind::Directory, 0, 21, false)))
            .with_directory_error(
                &deep,
                Failure::kind(io::ErrorKind::PermissionDenied, "alpha deep denied"),
            )
            .with_directory_error(
                &zulu,
                Failure::kind(io::ErrorKind::NotFound, "zulu vanished"),
            )
            .with_delay(
                &alpha,
                if seed % 2 == 0 {
                    Duration::from_millis(2)
                } else {
                    Duration::ZERO
                },
            )
            .with_delay(
                &zulu,
                if seed % 2 == 0 {
                    Duration::ZERO
                } else {
                    Duration::from_millis(2)
                },
            )
    }

    fn strict_diagnostic(error: TreeppError) -> Diagnostic {
        match error {
            TreeppError::Scan(ScanError::DiagnosticFailure { diagnostic }) => diagnostic,
            other => panic!("expected DiagnosticFailure, got {other:?}"),
        }
    }

    #[test]
    fn batch_strict_first_error_is_sorted_dfs_at_every_thread_count() {
        let root = PathBuf::from(r"C:\task4-strict");
        for reverse in [false, true] {
            for threads in [1, 2, 4, 8] {
                for repetition in 0..25 {
                    let reader = strict_reader(&root, repetition + threads);
                    let clock = CellClock::with_duration(Duration::from_millis(1));
                    let mut config = config(&root, threads);
                    config.scan.error_policy = ErrorPolicy::Strict;
                    config.render.reverse_sort = reverse;
                    let diagnostic =
                        strict_diagnostic(run_batch(&config, &reader, &clock).unwrap_err());
                    let expected_path = if reverse {
                        root.join("zulu")
                    } else {
                        root.join("alpha").join("deep")
                    };
                    assert_eq!(diagnostic.path, expected_path);
                    assert_eq!(diagnostic.operation, DiagnosticOperation::ReadDirectory);
                    assert_eq!(diagnostic.os_code, None);
                    if reverse {
                        assert_eq!(diagnostic.kind, DiagnosticKind::NotFound);
                        assert_eq!(diagnostic.message, "zulu vanished");
                    } else {
                        assert_eq!(diagnostic.kind, DiagnosticKind::PermissionDenied);
                        assert_eq!(diagnostic.message, "alpha deep denied");
                    }
                }
            }
        }

        let local_root = PathBuf::from(r"C:\task4-strict-local");
        let child = local_root.join("child");
        let reader = ScriptedReader::default()
            .with_status(&local_root, Ok(status(EntryKind::Directory, 0, 10, false)))
            .with_directory(
                &local_root,
                vec![
                    ReadItem::entry(&local_root, 1, "child"),
                    ReadItem::Error(Failure::kind(io::ErrorKind::Other, "root local")),
                ],
            )
            .with_status(&child, Ok(status(EntryKind::Directory, 0, 20, false)))
            .with_directory_error(
                &child,
                Failure::kind(io::ErrorKind::PermissionDenied, "child denied"),
            );
        let clock = CellClock::with_duration(Duration::from_millis(1));
        let mut local_config = config(&local_root, 4);
        local_config.scan.error_policy = ErrorPolicy::Strict;
        let diagnostic = strict_diagnostic(run_batch(&local_config, &reader, &clock).unwrap_err());
        assert_eq!(diagnostic.path, local_root);
        assert_eq!(diagnostic.operation, DiagnosticOperation::ReadEntry);
        assert_eq!(diagnostic.kind, DiagnosticKind::Io);
        assert_eq!(diagnostic.message, "root local");
        assert_eq!(diagnostic.os_code, None);
        assert_eq!(
            reader.calls().reads,
            vec![PathBuf::from(r"C:\task4-strict-local")]
        );

        let raw_root = PathBuf::from(r"C:\task4-strict-raw");
        let raw_source = Failure::raw(123);
        let expected_source = raw_source.clone().into_io();
        let reader = ScriptedReader::default()
            .with_status(&raw_root, Ok(status(EntryKind::Directory, 0, 10, false)))
            .with_directory(&raw_root, vec![ReadItem::Error(raw_source)]);
        let clock = CellClock::with_duration(Duration::from_millis(1));
        let mut raw_config = config(&raw_root, 4);
        raw_config.scan.error_policy = ErrorPolicy::Strict;
        let diagnostic = strict_diagnostic(run_batch(&raw_config, &reader, &clock).unwrap_err());
        assert_eq!(diagnostic.path, raw_root);
        assert_eq!(diagnostic.operation, DiagnosticOperation::ReadEntry);
        assert_eq!(
            diagnostic.kind,
            match expected_source.kind() {
                io::ErrorKind::PermissionDenied => DiagnosticKind::PermissionDenied,
                io::ErrorKind::NotFound => DiagnosticKind::NotFound,
                io::ErrorKind::InvalidData => DiagnosticKind::InvalidData,
                _ => DiagnosticKind::Io,
            }
        );
        assert_eq!(diagnostic.message, expected_source.to_string());
        assert_eq!(diagnostic.os_code, Some(123));

        assert!(
            batch_production_source().contains("struct IndexedChildResult"),
            "RED: strict selection still lacks explicit sorted-index restoration"
        );
    }

    #[test]
    fn batch_restores_sorted_slots_after_reverse_completion() {
        let root = PathBuf::from(r"C:\task4-slots");
        let recursive: Vec<_> = ["a", "b", "d", "e"]
            .into_iter()
            .map(|name| root.join(name))
            .collect();
        let link = root.join("c-link");
        let gates = Arc::new(ReadGates::for_paths(recursive.clone()));
        let mut reader = ScriptedReader::default()
            .with_status(&root, Ok(status(EntryKind::Directory, 0, 10, false)))
            .with_directory(
                &root,
                vec![
                    ReadItem::entry(&root, 5, "e"),
                    ReadItem::entry(&root, 2, "b"),
                    ReadItem::entry(&root, 3, "c-link"),
                    ReadItem::entry(&root, 1, "a"),
                    ReadItem::entry(&root, 4, "d"),
                ],
            )
            .with_status(&link, Ok(status(EntryKind::Directory, 0, 15, true)))
            .with_gates(Arc::clone(&gates));
        for (index, path) in recursive.iter().enumerate() {
            reader = reader
                .with_status(
                    path,
                    Ok(status(
                        EntryKind::Directory,
                        0,
                        20 + u64::try_from(index).unwrap(),
                        false,
                    )),
                )
                .with_directory(path, Vec::new());
        }
        let clock = MutexClock::with_duration(Duration::from_millis(9));
        let config = config(&root, 4);
        let (sender, receiver) = mpsc::sync_channel(1);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                sender
                    .send(run_batch(&config, &reader, &clock))
                    .expect("result receiver should stay connected");
            });
            gates.wait_started(4);
            for (completed, path) in recursive.iter().rev().enumerate() {
                gates.release(path);
                gates.wait_completed(completed + 1);
            }
            let outcome = receiver
                .recv_timeout(Duration::from_secs(10))
                .expect("gated scan did not finish")
                .expect("gated scan should succeed");
            let paths: Vec<_> = outcome
                .tree
                .children
                .iter()
                .map(|child| child.path.clone())
                .collect();
            assert_eq!(
                paths,
                vec![
                    root.join("a"),
                    root.join("b"),
                    link.clone(),
                    root.join("d"),
                    root.join("e"),
                ]
            );
        });
        assert_eq!(
            gates.completion_order(),
            recursive.iter().rev().cloned().collect::<Vec<_>>()
        );
        assert!(!reader.calls().reads.contains(&link));

        let source = batch_production_source();
        for message in [
            "batch slot index out of range: index {index}, slot count {slot_count}",
            "duplicate batch slot index: {index}",
            "missing batch slot index: {index}",
        ] {
            assert!(
                source.contains(message),
                "RED: indexed slot invariant is not implemented: {message}"
            );
        }
        assert_eq!(
            source
                .matches("let restored = restore_sorted_slots(")
                .count(),
            2,
            "visible and measure-only recursion must use the shared slot restorer"
        );
        assert_eq!(
            source.matches("for result in restored {").count(),
            2,
            "both recursive folds must consume only restored slots"
        );
        assert_eq!(
            source.matches("indexed_results").count(),
            5,
            "visible and measure-only indexed results must flow into restoration"
        );
        assert_eq!(
            source.matches("restored").count(),
            4,
            "both restored vectors must flow directly into deterministic folds"
        );

        fn indexed_leaf(index: usize, path: &Path) -> super::IndexedChildResult {
            super::IndexedChildResult {
                sorted_index: index,
                result: Ok(super::BatchSubtree {
                    node: TreeNode::new(
                        path.to_path_buf(),
                        EntryKind::Directory,
                        Default::default(),
                    ),
                    visible_stats: VisibleStats::default(),
                    diagnostics: Vec::new(),
                    complete: true,
                    bytes: 0,
                }),
            }
        }

        fn assert_slot_error(error: ScanError, path: &Path, message: &str) {
            match error {
                ScanError::WalkError {
                    message: actual,
                    path: actual_path,
                } => {
                    assert_eq!(actual, message);
                    assert_eq!(actual_path.as_deref(), Some(path));
                }
                other => panic!("unexpected slot invariant error: {other:?}"),
            }
        }

        assert_slot_error(
            super::restore_sorted_slots(
                &root,
                2,
                vec![
                    indexed_leaf(0, &root.join("a")),
                    indexed_leaf(2, &root.join("c")),
                ],
            )
            .expect_err("out-of-range slot must be rejected"),
            &root,
            "batch slot index out of range: index 2, slot count 2",
        );
        assert_slot_error(
            super::restore_sorted_slots(
                &root,
                2,
                vec![
                    indexed_leaf(0, &root.join("a")),
                    indexed_leaf(0, &root.join("b")),
                ],
            )
            .expect_err("duplicate slot must be rejected"),
            &root,
            "duplicate batch slot index: 0",
        );
        assert_slot_error(
            super::restore_sorted_slots(&root, 2, vec![indexed_leaf(0, &root.join("a"))])
                .expect_err("missing slot must be rejected"),
            &root,
            "missing batch slot index: 1",
        );
    }

    fn assert_root_scan_error(error: TreeppError, root: &Path, expected: &io::Error) {
        match (expected.kind(), error) {
            (io::ErrorKind::NotFound, TreeppError::Scan(ScanError::PathNotFound { path }))
            | (
                io::ErrorKind::PermissionDenied,
                TreeppError::Scan(ScanError::PermissionDenied { path }),
            ) => assert_eq!(path, root),
            (_, TreeppError::Scan(ScanError::MetadataFailed { path, source })) => {
                assert_eq!(path, root);
                assert_eq!(source.kind(), expected.kind());
                assert_eq!(source.raw_os_error(), expected.raw_os_error());
                assert_eq!(source.to_string(), expected.to_string());
            }
            (_, other) => panic!("unexpected root error: {other:?}"),
        }
    }

    #[test]
    fn batch_root_status_metadata_and_setup_precedence_are_exact() {
        let root = PathBuf::from(r"C:\task4-root");
        for policy in [ErrorPolicy::Strict, ErrorPolicy::Warn, ErrorPolicy::Ignore] {
            for failure in [
                Failure::kind(io::ErrorKind::NotFound, "root missing"),
                Failure::kind(io::ErrorKind::PermissionDenied, "root denied"),
                Failure::kind(io::ErrorKind::Other, "root metadata other"),
                Failure::raw(123),
            ] {
                let expected = failure.clone().into_io();
                let reader = ScriptedReader::default().with_status(&root, Err(failure.clone()));
                let clock = CellClock::with_duration(Duration::from_millis(1));
                let mut config = config(&root, 4);
                config.scan.error_policy = policy;
                config.matching.include_patterns = vec!["[".to_string()];
                let error = run_batch(&config, &reader, &clock).unwrap_err();
                assert_root_scan_error(error, &root, &expected);
                let calls = reader.calls();
                assert_eq!(calls.statuses, vec![(root.clone(), 0)]);
                assert!(calls.reads.is_empty());
                assert_eq!(clock.calls(), 1);
            }

            let reader = ScriptedReader::default()
                .with_status(&root, Ok(status(EntryKind::File, 7, 10, false)));
            let clock = CellClock::with_duration(Duration::from_millis(1));
            let mut scan_config = config(&root, 4);
            scan_config.scan.error_policy = policy;
            let error = run_batch(&scan_config, &reader, &clock).unwrap_err();
            assert!(matches!(
                error,
                TreeppError::Scan(ScanError::NotADirectory { path }) if path == root
            ));
            assert!(reader.calls().reads.is_empty());

            for failure in [
                Failure::kind(io::ErrorKind::NotFound, "open missing"),
                Failure::kind(io::ErrorKind::PermissionDenied, "open denied"),
                Failure::kind(io::ErrorKind::Other, "open other"),
                Failure::raw(123),
            ] {
                let expected = failure.clone().into_io();
                let reader = ScriptedReader::default()
                    .with_status(&root, Ok(status(EntryKind::Directory, 0, 10, false)))
                    .with_directory_error(&root, failure);
                let clock = CellClock::with_duration(Duration::from_millis(1));
                let mut scan_config = config(&root, 4);
                scan_config.scan.error_policy = policy;
                let error = run_batch(&scan_config, &reader, &clock).unwrap_err();
                match expected.kind() {
                    io::ErrorKind::NotFound => assert!(matches!(
                        error,
                        TreeppError::Scan(ScanError::PathNotFound { path }) if path == root
                    )),
                    io::ErrorKind::PermissionDenied => assert!(matches!(
                        error,
                        TreeppError::Scan(ScanError::PermissionDenied { path }) if path == root
                    )),
                    _ => match error {
                        TreeppError::Scan(ScanError::ReadDirFailed { path, source }) => {
                            assert_eq!(path, root);
                            assert_eq!(source.kind(), expected.kind());
                            assert_eq!(source.raw_os_error(), expected.raw_os_error());
                            assert_eq!(source.to_string(), expected.to_string());
                        }
                        other => panic!("unexpected root-open error: {other:?}"),
                    },
                }
                assert_eq!(reader.calls().reads, vec![root.clone()]);
                assert_eq!(clock.calls(), 1);
            }
        }

        let reader = ScriptedReader::default()
            .with_status(&root, Ok(status(EntryKind::Directory, 999, 800, false)))
            .with_directory(&root, Vec::new());
        let clock = CellClock::with_duration(Duration::from_millis(6));
        let mut config = config(&root, 4);
        config.scan.max_depth = Some(0);
        let outcome = run_batch(&config, &reader, &clock).unwrap();
        assert_eq!(outcome.tree.path, root);
        assert_eq!(outcome.tree.kind, EntryKind::Directory);
        assert_eq!(outcome.tree.metadata.size, 0);
        assert_eq!(
            outcome.tree.metadata.modified,
            Some(SystemTime::UNIX_EPOCH + Duration::from_secs(800))
        );
        assert_eq!(
            outcome.tree.metadata.created,
            Some(SystemTime::UNIX_EPOCH + Duration::from_secs(801))
        );
        assert!(outcome.tree.children.is_empty());
        assert_eq!(outcome.visible_stats, VisibleStats::default());
        assert!(reader.calls().reads.is_empty());

        assert!(
            !scan_production_source().contains("LegacyWalkerOutcome"),
            "RED: root/setup ownership still flows through LegacyWalkerOutcome"
        );
    }

    #[test]
    fn batch_invalid_pattern_remains_match_error_after_valid_root() {
        let root = PathBuf::from(r"C:\task4-invalid-pattern");
        let reader = ScriptedReader::default()
            .with_status(&root, Ok(status(EntryKind::Directory, 0, 10, false)));
        let clock = CellClock::with_duration(Duration::from_millis(1));
        let mut config = config(&root, 4);
        config.matching.include_patterns = vec!["[".to_string()];
        let reason = glob::Pattern::new("[")
            .expect_err("the fixture pattern must remain invalid")
            .msg
            .to_string();
        let expected = MatchError::InvalidPattern {
            pattern: "[".to_string(),
            reason,
        };
        let error = run_batch(&config, &reader, &clock).unwrap_err();
        match error {
            TreeppError::Match(actual) => assert_eq!(actual, expected),
            other => panic!("invalid pattern was retyped: {other:?}"),
        }
        assert_eq!(reader.calls().statuses, vec![(root.clone(), 0)]);
        assert!(reader.calls().reads.is_empty());
        assert_eq!(clock.calls(), 1);
        assert!(
            scan_production_source().contains("TreeppResult<ScanOutcome<TreeNode>>"),
            "RED: the injected batch facade still exposes transitional batch stats"
        );
    }

    fn policy_reader(root: &Path, seed: usize) -> ScriptedReader {
        let alpha = root.join("alpha-child");
        let zulu = root.join("zulu-child");
        let bad = alpha.join("bad.txt");
        let gitignore = alpha.join(".gitignore");
        let mut entries = vec![
            ReadItem::entry(root, 8, "zulu-child"),
            ReadItem::Error(Failure::kind(io::ErrorKind::Other, "root iterator")),
            ReadItem::entry(root, 2, "alpha-child"),
        ];
        permute(&mut entries, seed);
        ScriptedReader::default()
            .with_status(root, Ok(status(EntryKind::Directory, 0, 10, false)))
            .with_directory(root, entries)
            .with_status(&alpha, Ok(status(EntryKind::Directory, 0, 20, false)))
            .with_status(&zulu, Ok(status(EntryKind::Directory, 0, 30, false)))
            .with_directory(
                &alpha,
                vec![
                    ReadItem::entry(&alpha, 0, "bad.txt"),
                    ReadItem::entry(&alpha, 1, ".gitignore"),
                ],
            )
            .with_status(&gitignore, Ok(status(EntryKind::File, 1, 21, false)))
            .with_file(
                &gitignore,
                Err(Failure::kind(
                    io::ErrorKind::PermissionDenied,
                    "gitignore denied",
                )),
            )
            .with_status(
                &bad,
                Err(Failure::kind(
                    io::ErrorKind::PermissionDenied,
                    "alpha metadata",
                )),
            )
            .with_directory_error(
                &zulu,
                Failure::kind(io::ErrorKind::NotFound, "zulu vanished"),
            )
            .with_delay(
                &alpha,
                if seed % 2 == 0 {
                    Duration::from_millis(1)
                } else {
                    Duration::ZERO
                },
            )
            .with_delay(
                &zulu,
                if seed % 2 == 0 {
                    Duration::ZERO
                } else {
                    Duration::from_millis(1)
                },
            )
    }

    #[test]
    fn batch_warn_diagnostics_are_globally_sorted_once() {
        let root = PathBuf::from(r"C:\task4-policy");
        let expected = vec![
            Diagnostic {
                path: root.clone(),
                operation: DiagnosticOperation::ReadEntry,
                kind: DiagnosticKind::Io,
                message: "root iterator".to_string(),
                os_code: None,
            },
            Diagnostic {
                path: root.join("alpha-child").join(".gitignore"),
                operation: DiagnosticOperation::GitignoreRead,
                kind: DiagnosticKind::PermissionDenied,
                message: "gitignore denied".to_string(),
                os_code: None,
            },
            Diagnostic {
                path: root.join("alpha-child").join("bad.txt"),
                operation: DiagnosticOperation::Metadata,
                kind: DiagnosticKind::PermissionDenied,
                message: "alpha metadata".to_string(),
                os_code: None,
            },
            Diagnostic {
                path: root.join("zulu-child"),
                operation: DiagnosticOperation::ReadDirectory,
                kind: DiagnosticKind::NotFound,
                message: "zulu vanished".to_string(),
                os_code: None,
            },
        ];
        for reverse in [false, true] {
            for threads in [1, 2, 4, 8] {
                for seed in 0..8 {
                    let reader = policy_reader(&root, seed);
                    let clock = CellClock::with_duration(Duration::from_millis(4));
                    let mut config = config(&root, threads);
                    config.scan.error_policy = ErrorPolicy::Warn;
                    config.scan.show_files = false;
                    config.scan.respect_gitignore = true;
                    config.render.reverse_sort = reverse;
                    let warn = run_batch(&config, &reader, &clock).unwrap();
                    assert_eq!(warn.diagnostics, expected);
                    assert!(!warn.complete);
                    assert_eq!(
                        warn.visible_stats,
                        VisibleStats {
                            directories: 2,
                            files: 0,
                        }
                    );

                    let reader = policy_reader(&root, seed);
                    let clock = CellClock::with_duration(Duration::from_millis(4));
                    config.scan.error_policy = ErrorPolicy::Ignore;
                    let ignore = run_batch(&config, &reader, &clock).unwrap();
                    assert!(ignore.diagnostics.is_empty());
                    assert!(!ignore.complete);
                    assert_eq!(ignore.visible_stats, warn.visible_stats);
                    assert_eq!(
                        NodeProjection::from_tree(&ignore.tree),
                        NodeProjection::from_tree(&warn.tree)
                    );
                }
            }
        }
        assert!(
            batch_production_source().contains("struct BatchSubtree"),
            "RED: policy sidecars still use the legacy batch outcome"
        );
    }

    fn visibility_reader(root: &Path) -> ScriptedReader {
        let child = root.join("child");
        let grand = child.join("grand");
        let link = root.join("middle-link");
        let broken = root.join("z-broken");
        ScriptedReader::default()
            .with_status(root, Ok(status(EntryKind::Directory, 0, 10, false)))
            .with_directory(
                root,
                vec![
                    ReadItem::entry(root, 1, "root.txt"),
                    ReadItem::entry(root, 2, "child"),
                    ReadItem::entry(root, 3, "middle-link"),
                    ReadItem::entry(root, 4, "z-broken"),
                ],
            )
            .with_status(
                &root.join("root.txt"),
                Ok(status(EntryKind::File, 10, 11, false)),
            )
            .with_status(&child, Ok(status(EntryKind::Directory, 0, 20, false)))
            .with_status(&link, Ok(status(EntryKind::Directory, 0, 21, true)))
            .with_status(&broken, Ok(status(EntryKind::Directory, 0, 22, false)))
            .with_directory(
                &child,
                vec![
                    ReadItem::entry(&child, 1, "child.txt"),
                    ReadItem::entry(&child, 2, "grand"),
                ],
            )
            .with_status(
                &child.join("child.txt"),
                Ok(status(EntryKind::File, 20, 23, false)),
            )
            .with_status(&grand, Ok(status(EntryKind::Directory, 0, 30, false)))
            .with_directory(&grand, vec![ReadItem::entry(&grand, 1, "deep.txt")])
            .with_status(
                &grand.join("deep.txt"),
                Ok(status(EntryKind::File, 30, 31, false)),
            )
            .with_directory_error(
                &broken,
                Failure::kind(io::ErrorKind::PermissionDenied, "broken denied"),
            )
    }

    #[test]
    fn batch_counts_visible_nodes_during_ordered_construction() {
        let root = PathBuf::from(r"C:\task4-visible");

        let reader = visibility_reader(&root);
        let clock = CellClock::with_duration(Duration::from_millis(1));
        let mut depth_zero = config(&root, 4);
        depth_zero.scan.max_depth = Some(0);
        let outcome = run_batch(&depth_zero, &reader, &clock).unwrap();
        assert_eq!(outcome.visible_stats, VisibleStats::default());
        assert!(reader.calls().reads.is_empty());

        let reader = visibility_reader(&root);
        let clock = CellClock::with_duration(Duration::from_millis(1));
        let mut depth_one = config(&root, 4);
        depth_one.scan.max_depth = Some(1);
        depth_one.render.show_size = false;
        let outcome = run_batch(&depth_one, &reader, &clock).unwrap();
        assert_eq!(
            outcome.visible_stats,
            VisibleStats {
                directories: 3,
                files: 1,
            }
        );
        assert_eq!(outcome.tree.disk_usage, None);
        assert_eq!(
            outcome
                .tree
                .children
                .iter()
                .map(|child| child.path.clone())
                .collect::<Vec<_>>(),
            vec![
                root.join("root.txt"),
                root.join("child"),
                root.join("middle-link"),
                root.join("z-broken"),
            ]
        );
        assert!(
            outcome
                .tree
                .children
                .iter()
                .all(|child| child.children.is_empty() && child.disk_usage.is_none())
        );
        assert!(outcome.diagnostics.is_empty());
        assert!(outcome.complete);
        assert_eq!(reader.calls().reads, vec![root.clone()]);

        for (max_depth, expected_stats) in [
            (
                Some(0),
                VisibleStats {
                    directories: 0,
                    files: 0,
                },
            ),
            (
                Some(1),
                VisibleStats {
                    directories: 3,
                    files: 1,
                },
            ),
            (
                None,
                VisibleStats {
                    directories: 4,
                    files: 3,
                },
            ),
        ] {
            let reader = visibility_reader(&root);
            let clock = CellClock::with_duration(Duration::from_millis(2));
            let mut config = config(&root, 4);
            config.scan.max_depth = max_depth;
            config.render.show_disk_usage = true;
            let outcome = run_batch(&config, &reader, &clock).unwrap();
            assert_eq!(
                outcome.visible_stats, expected_stats,
                "DU visible stats at depth {max_depth:?}"
            );
            assert_eq!(outcome.tree.disk_usage, Some(60));
            assert!(!outcome.complete);
        }

        let reader = visibility_reader(&root);
        let clock = CellClock::with_duration(Duration::from_millis(2));
        let mut hidden_files = config(&root, 4);
        hidden_files.scan.show_files = false;
        hidden_files.render.show_disk_usage = true;
        let outcome = run_batch(&hidden_files, &reader, &clock).unwrap();
        assert_eq!(
            outcome.visible_stats,
            VisibleStats {
                directories: 4,
                files: 0,
            }
        );
        assert_eq!(outcome.tree.disk_usage, Some(60));

        let source = batch_production_source();
        for forbidden in ["count_directories(", "count_files(", "sort_tree("] {
            assert!(
                !source.contains(forbidden),
                "batch performs forbidden second pass: {forbidden}"
            );
        }
    }

    #[test]
    fn batch_duration_is_coordinator_wall_time_not_worker_sum() {
        let root = PathBuf::from(r"C:\task4-duration");
        let trace = Arc::new(Mutex::new(Vec::new()));
        let mut reader = ScriptedReader::default()
            .with_status(&root, Ok(status(EntryKind::Directory, 0, 10, false)));
        let mut entries = Vec::new();
        let mut children = Vec::new();
        for index in 0..4 {
            let name = format!("child-{index}");
            let path = root.join(&name);
            children.push(path.clone());
            entries.push(ReadItem::entry(&root, index, name));
            reader = reader
                .with_status(&path, Ok(status(EntryKind::Directory, 0, 20, false)))
                .with_directory(&path, Vec::new())
                .with_delay(&path, Duration::from_millis(5));
        }
        reader = reader
            .with_directory(&root, entries)
            .with_trace(Arc::clone(&trace));
        let clock = MutexClock::with_trace(Duration::from_millis(13), Arc::clone(&trace));
        let outcome = run_batch(&config(&root, 4), &reader, &clock).unwrap();
        assert_eq!(outcome.duration, Duration::from_millis(13));
        assert_eq!(clock.calls(), 2);
        assert!(reader.max_active() > 1, "worker reads were not concurrent");

        let trace = trace.lock().expect("trace log should be available").clone();
        assert_eq!(trace.first(), Some(&TraceEvent::ClockSample(0)));
        assert_eq!(trace.last(), Some(&TraceEvent::ClockSample(1)));
        let root_status = trace
            .iter()
            .position(|event| event == &TraceEvent::Status(root.clone()))
            .expect("root status should be traced");
        let root_read = trace
            .iter()
            .position(|event| event == &TraceEvent::ReadStarted(root.clone()))
            .expect("root read should be traced");
        let finish = trace.len() - 1;
        assert!(root_status > 0);
        assert!(root_read > root_status);
        for child in children {
            let completed = trace
                .iter()
                .position(|event| event == &TraceEvent::ReadCompleted(child.clone()))
                .expect("every worker read should complete");
            assert!(completed < finish);
        }

        let source = scan_production_source();
        let start = source
            .find("pub(crate) fn scan_with_services(")
            .expect("batch coordinator should exist");
        let remainder = &source[start..];
        let end = remainder
            .find("\n}\n\n/// Performs streaming scan")
            .expect("batch coordinator should end before streaming docs");
        let coordinator = &remainder[..end];
        let mut previous = 0;
        for needle in [
            "ActiveScanTimer::start",
            "root_status(",
            "root_metadata(",
            "DirectoryKernel::new(",
            "ThreadPoolBuilder::new(",
            "pool.install(",
            "sort_diagnostics(",
            "timer.finish(",
        ] {
            let current = coordinator
                .find(needle)
                .unwrap_or_else(|| panic!("coordinator operation is missing: {needle}"));
            assert!(
                current >= previous,
                "coordinator operation is out of order: {needle}"
            );
            previous = current + needle.len();
        }
    }

    #[test]
    fn batch_accepts_non_sync_coordinator_clock() {
        let root = PathBuf::from(r"C:\task4-non-sync-clock");
        let children: Vec<_> = (0..4)
            .map(|index| root.join(format!("child-{index}")))
            .collect();
        let gates = Arc::new(ReadGates::for_paths(children.clone()));
        let mut reader = ScriptedReader::default()
            .with_status(&root, Ok(status(EntryKind::Directory, 0, 10, false)));
        let entries = children
            .iter()
            .enumerate()
            .map(|(index, path)| {
                reader = std::mem::take(&mut reader)
                    .with_status(path, Ok(status(EntryKind::Directory, 0, 20, false)))
                    .with_directory(path, Vec::new());
                ReadItem::entry(
                    &root,
                    index,
                    path.file_name()
                        .expect("scripted child path should have a name")
                        .to_os_string(),
                )
            })
            .collect();
        reader = reader
            .with_directory(&root, entries)
            .with_gates(Arc::clone(&gates));
        let clock = CellClock::with_duration(Duration::from_millis(23));
        assert_eq!(Rc::strong_count(&clock._local_only), 1);

        let release_gates = Arc::clone(&gates);
        let release_order: Vec<_> = children.iter().rev().cloned().collect();
        let releaser = std::thread::spawn(move || {
            release_gates.wait_started(release_order.len());
            for (completed, path) in release_order.iter().enumerate() {
                release_gates.release(path);
                release_gates.wait_completed(completed + 1);
            }
        });
        let outcome = run_batch(&config(&root, 4), &reader, &clock).unwrap();
        releaser.join().expect("gate releaser should finish");

        assert_eq!(outcome.duration, Duration::from_millis(23));
        assert_eq!(outcome.visible_stats.directories, 4);
        assert_eq!(clock.calls(), 2);
        assert!(reader.max_active() > 1);
        assert_eq!(
            gates.completion_order(),
            children.into_iter().rev().collect::<Vec<_>>()
        );
    }

    #[test]
    fn batch_uses_validated_local_rayon_pool() {
        let root = PathBuf::from(r"C:\task4-local-pool");
        for threads in [1, 2, 4, 8] {
            let mut reader = ScriptedReader::default()
                .with_status(&root, Ok(status(EntryKind::Directory, 0, 10, false)));
            let mut entries = Vec::new();
            for index in 0..8 {
                let name = format!("child-{index}");
                let path = root.join(&name);
                entries.push(ReadItem::entry(&root, index, name));
                reader = reader
                    .with_status(&path, Ok(status(EntryKind::Directory, 0, 20, false)))
                    .with_directory(&path, Vec::new())
                    .with_delay(&path, Duration::from_millis(2));
            }
            reader = reader.with_directory(&root, entries);
            let clock = CellClock::with_duration(Duration::from_millis(5));
            run_batch(&config(&root, threads), &reader, &clock).unwrap();
            assert!(
                reader
                    .calls()
                    .pool_widths
                    .iter()
                    .all(|observed| *observed == threads),
                "reader escaped configured /T{threads} pool"
            );
            if threads == 1 {
                assert_eq!(reader.max_active(), 1);
            } else {
                assert!(reader.max_active() > 1);
            }
        }
        let scan_source = scan_production_source();
        let forbidden_global_builder = ["build", "_global"].concat();
        assert!(!scan_source.contains(&forbidden_global_builder));
        let install_closure = scan_source
            .split_once("pool.install(||")
            .expect("generic coordinator must install one local-pool closure")
            .1
            .split_once("})?;")
            .expect("local-pool closure must have a stable lexical end")
            .0;
        assert!(
            !install_closure.contains("config."),
            "worker closure captured the coordinator Config"
        );
        for worker_input in [
            "walk_root_path",
            "&kernel",
            "options",
            "&root_chain",
            "factory",
        ] {
            assert!(
                install_closure.contains(worker_input),
                "worker closure is missing projected input {worker_input}"
            );
        }
        assert!(
            batch_production_source().contains("par_iter"),
            "RED: no Task 4 local-pool recursive implementation exists"
        );
    }

    #[test]
    fn batch_preserves_reader_order_paths_and_metadata_without_refetch() {
        let root = PathBuf::from(r"C:\task4-fidelity");
        for reverse in [false, true] {
            let reader = structural_reader(&root, 19);
            let clock = CellClock::with_duration(Duration::from_millis(3));
            let mut config = config(&root, 4);
            config.render.reverse_sort = reverse;
            config.render.show_disk_usage = true;
            let outcome = run_batch(&config, &reader, &clock).unwrap();
            let actual = NodeProjection::from_tree(&outcome.tree);
            let expected = expected_structural_projection(&root, reverse);
            assert_eq!(actual, expected);

            let opposite_direction = expected_structural_projection(&root, !reverse);
            assert_ne!(
                actual, opposite_direction,
                "direction mutation escaped the projection assertion"
            );

            let mut same_name_order = expected.clone();
            let same_path = raw_path(&root.join("same.txt"));
            let same_indices: Vec<_> = same_name_order
                .children
                .iter()
                .enumerate()
                .filter_map(|(index, child)| (child.raw_path == same_path).then_some(index))
                .collect();
            assert_eq!(same_indices.len(), 3);
            same_name_order
                .children
                .swap(same_indices[0], same_indices[2]);
            assert_ne!(
                actual, same_name_order,
                "same-name original-index mutation escaped the projection assertion"
            );

            let mut raw_unit = expected.clone();
            let unpaired_path = root.join(unpaired_file());
            let unpaired_index = root_child_index(&raw_unit, &unpaired_path);
            raw_unit.children[unpaired_index].raw_path[unpaired_path
                .as_os_str()
                .encode_wide()
                .position(|unit| unit == 0xD800)
                .expect("fixture path contains an unpaired surrogate")] = 0xD802;
            assert_ne!(
                actual, raw_unit,
                "unpaired UTF-16 mutation escaped the projection assertion"
            );

            let mut lossy_display = expected.clone();
            let unpaired_index = root_child_index(&lossy_display, &unpaired_path);
            assert!(lossy_display.children[unpaired_index].display.contains('�'));
            lossy_display.children[unpaired_index].display = "mutated-display.txt".to_string();
            assert_ne!(
                actual, lossy_display,
                "lossy display mutation escaped the projection assertion"
            );

            let mut reparse_slot = expected.clone();
            let link_index = root_child_index(&reparse_slot, &root.join("middle-link"));
            let link = reparse_slot.children.remove(link_index);
            reparse_slot.children.push(link);
            assert_ne!(
                actual, reparse_slot,
                "reparse slot mutation escaped the projection assertion"
            );

            let mut metadata = expected.clone();
            let alpha_index = root_child_index(&metadata, &root.join("Alpha.txt"));
            metadata.children[alpha_index].modified = None;
            assert_ne!(
                actual, metadata,
                "metadata mutation escaped the projection assertion"
            );

            let calls = reader.calls();
            let actual_statuses = sorted_statuses(&calls.statuses);
            let expected_statuses = expected_structural_statuses(&root);
            assert_eq!(
                actual_statuses, expected_statuses,
                "metadata was fetched more or less than once per source entry"
            );
            let mut extra_status = expected_statuses.clone();
            extra_status.push((raw_path(&root.join("Alpha.txt")), 70));
            extra_status.sort();
            assert_ne!(
                actual_statuses, extra_status,
                "metadata-refetch mutation escaped the exact call assertion"
            );

            let actual_reads = sorted_paths(&calls.reads);
            let expected_reads = expected_structural_reads(&root);
            assert_eq!(
                actual_reads, expected_reads,
                "directory reads were not reused exactly once"
            );
            let mut reparse_read = expected_reads.clone();
            reparse_read.push(raw_path(&root.join("middle-link")));
            reparse_read.sort();
            assert_ne!(
                actual_reads, reparse_read,
                "reparse-read mutation escaped the exact call assertion"
            );

            assert!(
                calls.file_reads.is_empty(),
                "node construction unexpectedly read file contents"
            );
            let file_read_mutation = vec![root.join("Alpha.txt")];
            assert_ne!(
                calls.file_reads, file_read_mutation,
                "file-read mutation escaped the exact call assertion"
            );
        }

        let source = batch_production_source();
        assert_eq!(
            source.matches("read_directory_batch(").count(),
            2,
            "batch must have one visible and one numeric-only shared-kernel call"
        );
    }

    #[test]
    fn disk_usage_depth_boundary_uses_no_hidden_nodes() {
        let root = PathBuf::from(r"C:\task5-depth-boundary-red");
        let reader = structural_reader(&root, 17);
        let clock = CellClock::with_duration(Duration::from_millis(19));
        let factory = RecordingNodeFactory::default();
        let mut config = config(&root, 4);
        config.render.show_disk_usage = true;
        config.scan.max_depth = Some(1);

        let outcome = run_batch_with_factory(&config, &reader, &clock, &factory).unwrap();
        let mut expected = expected_structural_projection(&root, false);
        for child in &mut expected.children {
            if child.kind == EntryKind::Directory {
                child.children.clear();
            }
        }

        assert_eq!(
            NodeProjection::from_tree(&outcome.tree),
            expected,
            "/DU /L 1 must retain only root and depth-one nodes"
        );
        assert_eq!(
            outcome.visible_stats,
            VisibleStats {
                directories: 5,
                files: 7,
            }
        );
        assert_eq!(outcome.diagnostics, expected_structural_diagnostics(&root));
        assert!(!outcome.complete);
        assert_eq!(clock.calls(), 2);

        assert_eq!(std::mem::size_of::<super::ProductionNodeFactory>(), 0);
        let file_paths = [
            root.join("Alpha.txt"),
            root.join("alpha.txt"),
            root.join("same.txt"),
            root.join("same.txt"),
            root.join("same.txt"),
            root.join("树.txt"),
            root.join(unpaired_file()),
        ];
        let directory_paths = [
            root.join("alpha-dir"),
            root.join("middle-link"),
            root.join("zulu-dir"),
            root.join("树-dir"),
            root.join(unpaired_directory()),
        ];
        let mut expected_records = vec![FactoryRecord {
            visible_depth: 0,
            kind: EntryKind::Directory,
            raw_path: raw_path(&root),
        }];
        expected_records.extend(file_paths.iter().map(|path| FactoryRecord {
            visible_depth: 1,
            kind: EntryKind::File,
            raw_path: raw_path(path),
        }));
        expected_records.extend(directory_paths.iter().map(|path| FactoryRecord {
            visible_depth: 1,
            kind: EntryKind::Directory,
            raw_path: raw_path(path),
        }));
        expected_records.sort_by(|left, right| {
            left.visible_depth
                .cmp(&right.visible_depth)
                .then_with(|| {
                    usize::from(left.kind == EntryKind::File)
                        .cmp(&usize::from(right.kind == EntryKind::File))
                })
                .then_with(|| left.raw_path.cmp(&right.raw_path))
        });

        let actual_records = factory.canonical_records();
        assert_eq!(factory.calls(), 13);
        assert_eq!(actual_records, expected_records);
        assert!(
            actual_records
                .iter()
                .all(|record| record.visible_depth <= 1)
        );

        let mut hidden_depth = expected_records.clone();
        hidden_depth.push(FactoryRecord {
            visible_depth: 2,
            kind: EntryKind::File,
            raw_path: raw_path(&root.join("alpha-dir").join("inside-a.txt")),
        });
        assert_ne!(actual_records, hidden_depth);

        let mut missing_root = expected_records.clone();
        missing_root.remove(0);
        assert_ne!(actual_records, missing_root);

        let mut wrong_depth = expected_records.clone();
        wrong_depth[1].visible_depth = 2;
        assert_ne!(actual_records, wrong_depth);

        let mut wrong_kind = expected_records.clone();
        wrong_kind[1].kind = EntryKind::File;
        assert_ne!(actual_records, wrong_kind);

        let mut wrong_path = expected_records.clone();
        wrong_path[1].raw_path = raw_path(&root.join("mutated"));
        assert_ne!(actual_records, wrong_path);

        let calls = reader.calls();
        assert_eq!(
            sorted_paths(&calls.reads),
            expected_structural_reads(&root),
            "visible and measure-only directories must each be read once"
        );
        assert_eq!(calls.reads.iter().filter(|path| *path == &root).count(), 1);
        assert!(!calls.reads.contains(&root.join("middle-link")));
        assert_eq!(
            sorted_statuses(&calls.statuses),
            expected_structural_statuses(&root)
        );
    }

    #[test]
    fn disk_usage_depth_zero_measures_root_without_child_nodes() {
        let root = PathBuf::from(r"C:\task5-depth-zero");
        let reader = depth_reader(&root);
        let clock = CellClock::with_duration(Duration::from_millis(23));
        let factory = RecordingNodeFactory::default();
        let mut config = config(&root, 4);
        config.render.show_disk_usage = true;
        config.scan.max_depth = Some(0);

        let outcome = run_batch_with_factory(&config, &reader, &clock, &factory).unwrap();
        let mut expected = expected_depth_projection(&root);
        prune_projection(&mut expected, 0, Some(0), true);
        assert_eq!(NodeProjection::from_tree(&outcome.tree), expected);
        assert_eq!(outcome.visible_stats, VisibleStats::default());
        assert!(outcome.diagnostics.is_empty());
        assert!(outcome.complete);
        assert_eq!(outcome.duration, Duration::from_millis(23));
        assert_eq!(
            factory.canonical_records(),
            projection_factory_records(&expected)
        );
        assert_eq!(factory.calls(), 1);

        let calls = reader.calls();
        assert_eq!(sorted_paths(&calls.reads), expected_depth_reads(&root));
        assert_eq!(calls.reads.iter().filter(|path| *path == &root).count(), 1);
        assert_eq!(
            calls
                .statuses
                .iter()
                .filter(|(path, index)| path == &root && *index == 0)
                .count(),
            1
        );

        let mut wrong_bytes = expected.clone();
        wrong_bytes.disk_usage = Some(1_110);
        assert_ne!(NodeProjection::from_tree(&outcome.tree), wrong_bytes);
        let mut child_record = projection_factory_records(&expected);
        child_record.push(FactoryRecord {
            visible_depth: 1,
            kind: EntryKind::Directory,
            raw_path: raw_path(&root.join("alpha")),
        });
        assert_ne!(factory.canonical_records(), child_record);
        assert_ne!(
            outcome.visible_stats,
            VisibleStats {
                directories: 1,
                files: 0,
            }
        );
        assert_ne!(
            outcome.visible_stats,
            VisibleStats {
                directories: 0,
                files: 1,
            }
        );
    }

    #[test]
    fn disk_usage_disabled_stops_at_boundary_without_measurement() {
        let root = PathBuf::from(r"C:\task5-du-disabled");
        for max_depth in [0, 1, 2] {
            for show_files in [false, true] {
                let row = format!("L{max_depth}-F{}", usize::from(show_files));
                let reader = depth_reader(&root);
                let clock = CellClock::with_duration(Duration::from_millis(5));
                let factory = RecordingNodeFactory::default();
                let mut config = config(&root, 4);
                config.scan.max_depth = Some(max_depth);
                config.scan.show_files = show_files;
                config.render.show_disk_usage = false;

                let outcome = run_batch_with_factory(&config, &reader, &clock, &factory).unwrap();
                let mut expected = expected_depth_projection(&root);
                prune_projection(&mut expected, 0, Some(max_depth), show_files);
                clear_directory_usage(&mut expected);
                assert_eq!(NodeProjection::from_tree(&outcome.tree), expected, "{row}");
                assert_eq!(outcome.visible_stats, projection_stats(&expected), "{row}");
                assert_eq!(
                    factory.canonical_records(),
                    projection_factory_records(&expected),
                    "{row}"
                );
                assert!(outcome.diagnostics.is_empty(), "{row}");
                assert!(outcome.complete, "{row}");

                let alpha = root.join("alpha");
                let expected_reads = match max_depth {
                    0 => Vec::new(),
                    1 => sorted_paths(std::slice::from_ref(&root)),
                    2 => sorted_paths(&[root.clone(), alpha, root.join("empty")]),
                    _ => unreachable!(),
                };
                let actual_reads = sorted_paths(&reader.calls().reads);
                assert_eq!(actual_reads, expected_reads, "{row}");
                let mut forbidden_measurement = expected_reads.clone();
                forbidden_measurement.push(raw_path(&root.join("alpha").join("beta")));
                forbidden_measurement.sort();
                assert_ne!(actual_reads, forbidden_measurement, "{row}");
            }
        }

        let max_root = PathBuf::from(r"C:\task5-du-disabled-max");
        let reader = ScriptedReader::default()
            .with_status(&max_root, Ok(status(EntryKind::Directory, 0, 1, false)))
            .with_directory(
                &max_root,
                vec![
                    ReadItem::entry(&max_root, 1, "max.bin"),
                    ReadItem::entry(&max_root, 2, "positive.bin"),
                ],
            )
            .with_status(
                &max_root.join("max.bin"),
                Ok(status(EntryKind::File, u64::MAX, 2, false)),
            )
            .with_status(
                &max_root.join("positive.bin"),
                Ok(status(EntryKind::File, 1, 3, false)),
            );
        let clock = CellClock::with_duration(Duration::from_millis(1));
        let mut config = config(&max_root, 4);
        config.scan.max_depth = Some(1);
        config.render.show_disk_usage = false;
        let outcome = run_batch(&config, &reader, &clock).unwrap();
        assert_eq!(outcome.tree.disk_usage, None);
        assert_eq!(outcome.tree.children[0].metadata.size, u64::MAX);
        assert_eq!(outcome.tree.children[1].metadata.size, 1);
    }

    #[test]
    fn disk_usage_unlimited_depth_is_single_pass_without_measurement() {
        let root = PathBuf::from(r"C:\task5-du-unlimited");
        for show_files in [false, true] {
            let reader = depth_reader(&root);
            let clock = CellClock::with_duration(Duration::from_millis(7));
            let factory = RecordingNodeFactory::default();
            let mut config = config(&root, 8);
            config.scan.show_files = show_files;
            config.render.show_disk_usage = true;
            config.scan.max_depth = None;

            let outcome = run_batch_with_factory(&config, &reader, &clock, &factory).unwrap();
            let mut expected = expected_depth_projection(&root);
            prune_projection(&mut expected, 0, None, show_files);
            assert_eq!(NodeProjection::from_tree(&outcome.tree), expected);
            assert_eq!(outcome.visible_stats, projection_stats(&expected));
            assert_eq!(
                factory.canonical_records(),
                projection_factory_records(&expected)
            );
            assert!(outcome.diagnostics.is_empty());
            assert!(outcome.complete);

            let calls = reader.calls();
            assert_eq!(sorted_paths(&calls.reads), expected_depth_reads(&root));
            for expected_path in [
                root.clone(),
                root.join("alpha"),
                root.join("alpha").join("beta"),
                root.join("alpha").join("beta").join("gamma"),
                root.join("empty"),
            ] {
                assert_eq!(
                    calls
                        .reads
                        .iter()
                        .filter(|actual| *actual == &expected_path)
                        .count(),
                    1,
                    "duplicate visible/measure read for {}",
                    expected_path.display()
                );
            }
            assert!(calls.file_reads.is_empty());
        }
    }

    #[test]
    fn disk_usage_without_files_measures_without_file_nodes_or_stats() {
        let root = PathBuf::from(r"C:\task5-du-files");
        for max_depth in [Some(0), Some(1), Some(2), None] {
            let mut projections = Vec::new();
            for show_files in [false, true] {
                let reader = depth_reader(&root);
                let clock = CellClock::with_duration(Duration::from_millis(11));
                let factory = RecordingNodeFactory::default();
                let mut config = config(&root, 4);
                config.scan.max_depth = max_depth;
                config.scan.show_files = show_files;
                config.render.show_disk_usage = true;

                let outcome = run_batch_with_factory(&config, &reader, &clock, &factory).unwrap();
                let mut expected = expected_depth_projection(&root);
                prune_projection(&mut expected, 0, max_depth, show_files);
                assert_eq!(NodeProjection::from_tree(&outcome.tree), expected);
                assert_eq!(outcome.visible_stats, projection_stats(&expected));
                assert_eq!(
                    factory.canonical_records(),
                    projection_factory_records(&expected)
                );
                if show_files {
                    assert!(
                        factory.records().iter().any(|record| {
                            record.kind == EntryKind::File
                                && max_depth.is_none_or(|maximum| record.visible_depth <= maximum)
                        }) || max_depth == Some(0)
                    );
                } else {
                    assert_eq!(outcome.visible_stats.files, 0);
                    assert!(
                        factory
                            .records()
                            .iter()
                            .all(|record| record.kind == EntryKind::Directory)
                    );
                }
                projections.push(NodeProjection::from_tree(&outcome.tree));
            }

            fn directory_usage(node: &NodeProjection, values: &mut Vec<(Vec<u16>, Option<u64>)>) {
                if node.kind == EntryKind::Directory {
                    values.push((node.raw_path.clone(), node.disk_usage));
                }
                for child in &node.children {
                    directory_usage(child, values);
                }
            }
            let mut without_files = Vec::new();
            directory_usage(&projections[0], &mut without_files);
            let mut with_files = Vec::new();
            directory_usage(&projections[1], &mut with_files);
            assert_eq!(without_files, with_files, "depth {max_depth:?}");
        }
    }

    #[test]
    fn disk_usage_depth_files_report_matrix_is_exact() {
        let root = PathBuf::from(r"C:\task5-du-matrix");
        let mut rows = 0;
        for max_depth in [0, 1, 2] {
            for show_files in [false, true] {
                for show_report in [false, true] {
                    for threads in [1, 2, 4, 8] {
                        rows += 1;
                        let row = format!(
                            "L{max_depth}-F{}-RP{}-T{threads}",
                            usize::from(show_files),
                            usize::from(show_report)
                        );
                        let reader = depth_reader(&root);
                        let clock = CellClock::with_duration(Duration::from_millis(13));
                        let factory = RecordingNodeFactory::default();
                        let mut config = config(&root, threads);
                        config.scan.max_depth = Some(max_depth);
                        config.scan.show_files = show_files;
                        config.render.show_disk_usage = true;
                        config.render.show_report = show_report;

                        let outcome =
                            run_batch_with_factory(&config, &reader, &clock, &factory).unwrap();
                        let mut expected = expected_depth_projection(&root);
                        prune_projection(&mut expected, 0, Some(max_depth), show_files);
                        assert_eq!(NodeProjection::from_tree(&outcome.tree), expected, "{row}");
                        assert_eq!(outcome.visible_stats, projection_stats(&expected), "{row}");
                        assert_eq!(
                            factory.canonical_records(),
                            projection_factory_records(&expected),
                            "{row}"
                        );
                        assert_eq!(
                            sorted_paths(&reader.calls().reads),
                            expected_depth_reads(&root),
                            "{row}"
                        );
                        assert!(outcome.diagnostics.is_empty(), "{row}");
                        assert!(outcome.complete, "{row}");
                        assert_eq!(outcome.duration, Duration::from_millis(13), "{row}");

                        let mut hidden = expected.clone();
                        hidden.children.push(expected_node(
                            root.join("hidden-depth"),
                            "hidden-depth".to_string(),
                            EntryKind::Directory,
                            0,
                            99,
                            Vec::new(),
                        ));
                        assert_ne!(NodeProjection::from_tree(&outcome.tree), hidden, "{row}");
                    }
                }
            }
        }
        assert_eq!(rows, 48);
    }

    #[test]
    fn measure_only_reuses_reader_filters_and_skips_reparse_targets() {
        let root = PathBuf::from(r"C:\task5-filter-ledger");
        let auto_parent = root.join("auto-parent");
        let keep_dir = root.join("keep-dir");
        let link_dir = root.join("link-dir");
        let root_gitignore = root.join(".gitignore");
        let child_gitignore = keep_dir.join(".gitignore");
        let retained_unpaired = unpaired_file();
        let excluded_unpaired =
            OsString::from_wide(&[0xD802, b'.' as u16, b't' as u16, b'x' as u16, b't' as u16]);
        let output = root.join("output.bin");
        let temporary = root.join("temporary.bin");
        let excluded_raw = root.join(&excluded_unpaired);

        let reader = ScriptedReader::default()
            .with_status(
                root.as_path(),
                Ok(status(EntryKind::Directory, 0, 1, false)),
            )
            .with_directory(
                &root,
                vec![
                    ReadItem::entry(&root, 19, "link-dir"),
                    ReadItem::entry(&root, 18, "keep-dir"),
                    ReadItem::entry(&root, 17, "ignored-root"),
                    ReadItem::entry(&root, 16, "drop-dir"),
                    ReadItem::entry(&root, 15, "hidden-dir"),
                    ReadItem::entry(&root, 14, "auto-parent"),
                    ReadItem::entry(&root, 13, excluded_unpaired.clone()),
                    ReadItem::entry(&root, 12, retained_unpaired.clone()),
                    ReadItem::entry(&root, 11, "temporary.bin"),
                    ReadItem::entry(&root, 10, "output.bin"),
                    ReadItem::entry(&root, 9, "miss.txt"),
                    ReadItem::entry(&root, 8, "drop.bin"),
                    ReadItem::entry(&root, 7, "hidden.bin"),
                    ReadItem::entry(&root, 6, "file-link"),
                    ReadItem::entry(&root, 5, "keep.ignored"),
                    ReadItem::entry(&root, 4, "keep.bin"),
                    ReadItem::entry(&root, 3, "target"),
                    ReadItem::entry(&root, 2, "build"),
                    ReadItem::entry(&root, 1, ".gitignore"),
                ],
            )
            .with_status(&root_gitignore, Ok(status(EntryKind::File, 5, 2, false)))
            .with_file(
                &root_gitignore,
                Ok(b"ignored-root/\n*.ignored\n!keep.ignored\n".to_vec()),
            )
            .with_status(
                &root.join("build"),
                Ok(status(EntryKind::File, 2, 3, false)),
            )
            .with_status(
                &root.join("target"),
                Ok(status(EntryKind::File, 3, 4, false)),
            )
            .with_status(
                &root.join("keep.bin"),
                Ok(status(EntryKind::File, 1, 5, false)),
            )
            .with_status(
                &root.join("keep.ignored"),
                Ok(status(EntryKind::File, 4, 6, false)),
            )
            .with_status(
                &root.join("file-link"),
                Ok(status(EntryKind::File, 7, 7, true)),
            )
            .with_status(
                &root.join("hidden.bin"),
                Ok(hidden_status(EntryKind::File, 101, 8)),
            )
            .with_status(
                &root.join("drop.bin"),
                Ok(status(EntryKind::File, 103, 9, false)),
            )
            .with_status(
                &root.join("miss.txt"),
                Ok(status(EntryKind::File, 107, 10, false)),
            )
            .with_status(
                &root.join(&retained_unpaired),
                Ok(status(EntryKind::File, 11, 11, false)),
            )
            .with_status(&auto_parent, Ok(status(EntryKind::Directory, 0, 20, false)))
            .with_status(
                &root.join("hidden-dir"),
                Ok(hidden_status(EntryKind::Directory, 0, 21)),
            )
            .with_status(
                &root.join("drop-dir"),
                Ok(status(EntryKind::Directory, 0, 22, false)),
            )
            .with_status(
                &root.join("ignored-root"),
                Ok(status(EntryKind::Directory, 0, 23, false)),
            )
            .with_status(&keep_dir, Ok(status(EntryKind::Directory, 0, 24, false)))
            .with_status(&link_dir, Ok(status(EntryKind::Directory, 0, 25, true)))
            .with_directory(
                &auto_parent,
                vec![
                    ReadItem::entry(&auto_parent, 2, "nested.bin"),
                    ReadItem::entry(&auto_parent, 1, "build"),
                ],
            )
            .with_status(
                &auto_parent.join("build"),
                Ok(status(EntryKind::Directory, 0, 30, false)),
            )
            .with_status(
                &auto_parent.join("nested.bin"),
                Ok(status(EntryKind::File, 23, 31, false)),
            )
            .with_directory(
                &keep_dir,
                vec![
                    ReadItem::entry(&keep_dir, 6, "local-keep.bin"),
                    ReadItem::entry(&keep_dir, 5, "local-drop.bin"),
                    ReadItem::entry(&keep_dir, 4, "keep.ignored"),
                    ReadItem::entry(&keep_dir, 3, "drop.ignored"),
                    ReadItem::entry(&keep_dir, 2, "child.bin"),
                    ReadItem::entry(&keep_dir, 1, ".gitignore"),
                ],
            )
            .with_status(&child_gitignore, Ok(status(EntryKind::File, 6, 40, false)))
            .with_file(
                &child_gitignore,
                Ok(b"local-*.bin\n!local-keep.bin\n".to_vec()),
            )
            .with_status(
                &keep_dir.join("child.bin"),
                Ok(status(EntryKind::File, 13, 41, false)),
            )
            .with_status(
                &keep_dir.join("drop.ignored"),
                Ok(status(EntryKind::File, 97, 42, false)),
            )
            .with_status(
                &keep_dir.join("keep.ignored"),
                Ok(status(EntryKind::File, 17, 43, false)),
            )
            .with_status(
                &keep_dir.join("local-drop.bin"),
                Ok(status(EntryKind::File, 101, 44, false)),
            )
            .with_status(
                &keep_dir.join("local-keep.bin"),
                Ok(status(EntryKind::File, 19, 45, false)),
            )
            .with_directory(&link_dir, vec![ReadItem::entry(&link_dir, 1, "target.bin")])
            .with_status(
                &link_dir.join("target.bin"),
                Ok(status(EntryKind::File, 10_000, 50, false)),
            );
        let exclusions =
            ScriptedExclusions::excluding([output.clone(), temporary.clone(), excluded_raw]);
        let clock = CellClock::with_duration(Duration::from_millis(17));
        let factory = RecordingNodeFactory::default();
        let mut config = config(&root, 4);
        config.scan.max_depth = Some(1);
        config.render.show_disk_usage = true;
        config.scan.auto_exclude = true;
        config.scan.respect_gitignore = true;
        config.matching.exclude_patterns = vec!["drop*".to_string()];
        config.matching.include_patterns = vec![
            "*.bin".to_string(),
            "build".to_string(),
            "target".to_string(),
            ".gitignore".to_string(),
            "*.ignored".to_string(),
            "file-link".to_string(),
            "�.txt".to_string(),
        ];

        let outcome =
            run_batch_with_factory_and_exclusions(&config, &reader, &exclusions, &clock, &factory)
                .unwrap();

        let file = |path: PathBuf, name: &str, size: u64, seconds: u64| {
            expected_node(
                path,
                name.to_string(),
                EntryKind::File,
                size,
                seconds,
                Vec::new(),
            )
        };
        let mut auto_parent_node = expected_node(
            auto_parent.clone(),
            "auto-parent".to_string(),
            EntryKind::Directory,
            0,
            20,
            Vec::new(),
        );
        auto_parent_node.disk_usage = Some(23);
        let mut keep_node = expected_node(
            keep_dir.clone(),
            "keep-dir".to_string(),
            EntryKind::Directory,
            0,
            24,
            Vec::new(),
        );
        keep_node.disk_usage = Some(55);
        let mut link_node = expected_node(
            link_dir.clone(),
            "link-dir".to_string(),
            EntryKind::Directory,
            0,
            25,
            Vec::new(),
        );
        link_node.disk_usage = Some(0);
        let mut expected = expected_node(
            root.clone(),
            "task5-filter-ledger".to_string(),
            EntryKind::Directory,
            0,
            1,
            vec![
                file(root_gitignore.clone(), ".gitignore", 5, 2),
                file(root.join("build"), "build", 2, 3),
                file(root.join("file-link"), "file-link", 7, 7),
                file(root.join("keep.bin"), "keep.bin", 1, 5),
                file(root.join("keep.ignored"), "keep.ignored", 4, 6),
                file(root.join("target"), "target", 3, 4),
                file(root.join(&retained_unpaired), "�.txt", 11, 11),
                auto_parent_node,
                keep_node,
                link_node,
            ],
        );
        expected.disk_usage = Some(111);

        assert_eq!(NodeProjection::from_tree(&outcome.tree), expected);
        assert_eq!(
            outcome.visible_stats,
            VisibleStats {
                directories: 3,
                files: 7,
            }
        );
        assert!(outcome.diagnostics.is_empty());
        assert!(outcome.complete);
        assert_eq!(
            factory.canonical_records(),
            projection_factory_records(&expected)
        );

        let calls = reader.calls();
        assert_eq!(
            sorted_paths(&calls.reads),
            sorted_paths(&[root.clone(), auto_parent.clone(), keep_dir.clone()])
        );
        assert!(!calls.reads.contains(&link_dir));
        assert!(!calls.reads.contains(&auto_parent.join("build")));
        assert!(!calls.reads.contains(&root.join("ignored-root")));
        assert_eq!(
            sorted_paths(&calls.file_reads),
            sorted_paths(&[root_gitignore, child_gitignore])
        );
        assert!(calls.statuses.iter().all(|(path, _)| {
            path != &output && path != &temporary && path != &link_dir.join("target.bin")
        }));
        assert!(exclusions.calls().iter().any(|(_, path)| path == &output));
    }

    #[test]
    fn measure_only_counts_hard_links_per_path_and_reparse_is_zero() {
        let root = PathBuf::from(r"C:\task5-path-counting");
        let alias_a = root.join("alias-a.bin");
        let alias_b = root.join("alias-b.bin");
        let link = root.join("link-dir");
        let make_reader = || {
            ScriptedReader::default()
                .with_status(&root, Ok(status(EntryKind::Directory, 0, 1, false)))
                .with_directory(
                    &root,
                    vec![
                        ReadItem::entry(&root, 3, "link-dir"),
                        ReadItem::entry(&root, 2, "alias-b.bin"),
                        ReadItem::entry(&root, 1, "alias-a.bin"),
                    ],
                )
                .with_status(&alias_a, Ok(status(EntryKind::File, 9, 2, false)))
                .with_status(&alias_b, Ok(status(EntryKind::File, 9, 2, false)))
                .with_status(&link, Ok(status(EntryKind::Directory, 0, 3, true)))
                .with_directory(&link, vec![ReadItem::entry(&link, 1, "target.bin")])
                .with_status(
                    &link.join("target.bin"),
                    Ok(status(EntryKind::File, 1_000, 4, false)),
                )
        };

        let reader = make_reader();
        let clock = CellClock::with_duration(Duration::from_millis(3));
        let factory = RecordingNodeFactory::default();
        let mut config = config(&root, 4);
        config.scan.max_depth = Some(1);
        config.render.show_disk_usage = true;
        let outcome = run_batch_with_factory(&config, &reader, &clock, &factory).unwrap();
        assert_eq!(outcome.tree.disk_usage, Some(18));
        assert_eq!(outcome.tree.children[0].path, alias_a);
        assert_eq!(outcome.tree.children[1].path, alias_b);
        assert_eq!(outcome.tree.children[2].path, link);
        assert_eq!(outcome.tree.children[2].disk_usage, Some(0));
        assert!(!reader.calls().reads.contains(&root.join("link-dir")));
        assert_eq!(
            outcome.visible_stats,
            VisibleStats {
                directories: 1,
                files: 2,
            }
        );

        let reader = make_reader();
        let clock = CellClock::with_duration(Duration::from_millis(3));
        config.render.show_disk_usage = false;
        let without_du = run_batch(&config, &reader, &clock).unwrap();
        assert_eq!(without_du.tree.disk_usage, None);
        assert_eq!(without_du.tree.children[2].disk_usage, None);
        assert!(!reader.calls().reads.contains(&root.join("link-dir")));
        assert_ne!(
            outcome.tree.disk_usage,
            Some(9),
            "distinct paths were deduplicated"
        );
        assert_ne!(outcome.tree.children[2].disk_usage, None);
        assert_ne!(outcome.tree.children[2].disk_usage, Some(1_000));
    }

    #[test]
    fn measure_only_gitignore_failures_follow_error_policy() {
        let root = PathBuf::from(r"C:\task5-gitignore-policy");
        let child = root.join("child");
        let gitignore = child.join(".gitignore");
        let read_fixture = || {
            ScriptedReader::default()
                .with_status(&root, Ok(status(EntryKind::Directory, 0, 1, false)))
                .with_directory(&root, vec![ReadItem::entry(&root, 1, "child")])
                .with_status(&child, Ok(status(EntryKind::Directory, 0, 2, false)))
                .with_directory(
                    &child,
                    vec![
                        ReadItem::entry(&child, 2, "keep.bin"),
                        ReadItem::entry(&child, 1, ".gitignore"),
                    ],
                )
                .with_status(&gitignore, Ok(status(EntryKind::File, 2, 3, false)))
                .with_status(
                    &child.join("keep.bin"),
                    Ok(status(EntryKind::File, 5, 4, false)),
                )
                .with_file(
                    &gitignore,
                    Err(Failure::kind(
                        io::ErrorKind::PermissionDenied,
                        "gitignore denied",
                    )),
                )
        };

        for policy in [ErrorPolicy::Strict, ErrorPolicy::Warn, ErrorPolicy::Ignore] {
            let reader = read_fixture();
            let clock = CellClock::with_duration(Duration::from_millis(3));
            let mut config = config(&root, 4);
            config.scan.max_depth = Some(1);
            config.scan.show_files = false;
            config.scan.respect_gitignore = true;
            config.scan.error_policy = policy;
            config.render.show_disk_usage = true;
            let result = run_batch(&config, &reader, &clock);
            if policy == ErrorPolicy::Strict {
                let diagnostic = strict_diagnostic(result.unwrap_err());
                assert_eq!(diagnostic.path, gitignore);
                assert_eq!(diagnostic.operation, DiagnosticOperation::GitignoreRead);
                assert_eq!(diagnostic.kind, DiagnosticKind::PermissionDenied);
                assert_eq!(diagnostic.message, "gitignore denied");
                continue;
            }
            let outcome = result.unwrap();
            assert_eq!(outcome.tree.disk_usage, Some(7));
            assert_eq!(outcome.tree.children[0].disk_usage, Some(7));
            assert!(!outcome.complete);
            if policy == ErrorPolicy::Warn {
                assert_eq!(outcome.diagnostics.len(), 1);
                assert_eq!(
                    outcome.diagnostics[0].operation,
                    DiagnosticOperation::GitignoreRead
                );
            } else {
                assert!(outcome.diagnostics.is_empty());
            }
        }

        let parse_fixture = || {
            ScriptedReader::default()
                .with_status(&root, Ok(status(EntryKind::Directory, 0, 1, false)))
                .with_directory(&root, vec![ReadItem::entry(&root, 1, "child")])
                .with_status(&child, Ok(status(EntryKind::Directory, 0, 2, false)))
                .with_directory(
                    &child,
                    vec![
                        ReadItem::entry(&child, 3, "drop.tmp"),
                        ReadItem::entry(&child, 2, "keep.bin"),
                        ReadItem::entry(&child, 1, ".gitignore"),
                    ],
                )
                .with_status(&gitignore, Ok(status(EntryKind::File, 3, 3, false)))
                .with_status(
                    &child.join("keep.bin"),
                    Ok(status(EntryKind::File, 5, 4, false)),
                )
                .with_status(
                    &child.join("drop.tmp"),
                    Ok(status(EntryKind::File, 100, 5, false)),
                )
                .with_file(&gitignore, Ok(b"[z-a]first\n*.tmp\n[z-a]third\n".to_vec()))
        };
        for policy in [ErrorPolicy::Strict, ErrorPolicy::Warn, ErrorPolicy::Ignore] {
            let reader = parse_fixture();
            let clock = CellClock::with_duration(Duration::from_millis(3));
            let mut config = config(&root, 4);
            config.scan.max_depth = Some(1);
            config.scan.show_files = false;
            config.scan.respect_gitignore = true;
            config.scan.error_policy = policy;
            config.render.show_disk_usage = true;
            let result = run_batch(&config, &reader, &clock);
            if policy == ErrorPolicy::Strict {
                let diagnostic = strict_diagnostic(result.unwrap_err());
                assert_eq!(diagnostic.operation, DiagnosticOperation::GitignoreParse);
                assert!(diagnostic.message.starts_with("line 1:"));
                continue;
            }
            let outcome = result.unwrap();
            assert_eq!(outcome.tree.disk_usage, Some(8));
            assert!(!outcome.complete);
            if policy == ErrorPolicy::Warn {
                assert_eq!(outcome.diagnostics.len(), 2);
                assert!(outcome.diagnostics[0].message.starts_with("line 1:"));
                assert!(outcome.diagnostics[1].message.starts_with("line 3:"));
            } else {
                assert!(outcome.diagnostics.is_empty());
            }
        }

        let build_root = PathBuf::from(r"C:\task5-gitignore-build");
        let build_gitignore = build_root.join(".gitignore");
        for policy in [ErrorPolicy::Strict, ErrorPolicy::Warn, ErrorPolicy::Ignore] {
            let reader = ScriptedReader::default()
                .with_directory(
                    &build_root,
                    vec![
                        ReadItem::entry(&build_root, 3, "drop.tmp"),
                        ReadItem::entry(&build_root, 2, "inherited.log"),
                        ReadItem::entry(&build_root, 1, ".gitignore"),
                    ],
                )
                .with_status(&build_gitignore, Ok(status(EntryKind::File, 2, 2, false)))
                .with_status(
                    &build_root.join("inherited.log"),
                    Ok(status(EntryKind::File, 100, 3, false)),
                )
                .with_status(
                    &build_root.join("drop.tmp"),
                    Ok(status(EntryKind::File, 11, 4, false)),
                )
                .with_file(&build_gitignore, Ok(b"*.tmp\n".to_vec()));
            let exclusions = NoExclusions;
            let clock = CellClock::with_duration(Duration::from_millis(1));
            let mut config = config(&build_root, 1);
            config.scan.max_depth = Some(0);
            config.scan.show_files = false;
            config.scan.respect_gitignore = true;
            config.scan.error_policy = policy;
            config.render.show_disk_usage = true;
            let services = test_services(&reader, &exclusions, &clock, failed_gitignore_build);
            let kernel = DirectoryKernel::new(&config, &services).unwrap();
            let factory = RecordingNodeFactory::default();
            let result = super::walk_directory(
                build_root.clone(),
                0,
                &kernel,
                super::BatchOptions::from_config(&config),
                &inherited_gitignore(&build_root, &["*.log"]),
                &factory,
            );
            if policy == ErrorPolicy::Strict {
                match result {
                    Err(ScanError::DiagnosticFailure { diagnostic }) => {
                        assert_eq!(diagnostic.operation, DiagnosticOperation::GitignoreBuild);
                        assert_eq!(diagnostic.path, build_gitignore);
                    }
                    Err(other) => panic!("unexpected strict build error: {other:?}"),
                    Ok(_) => panic!("strict build failure unexpectedly succeeded"),
                }
                continue;
            }
            let directory = result.unwrap();
            assert_eq!(directory.bytes, 13);
            assert!(!directory.complete);
            assert_eq!(factory.calls(), 0, "measure-only work constructed a node");
            if policy == ErrorPolicy::Warn {
                assert_eq!(directory.diagnostics.len(), 1);
                assert_eq!(
                    directory.diagnostics[0].operation,
                    DiagnosticOperation::GitignoreBuild
                );
            } else {
                assert!(directory.diagnostics.is_empty());
            }
        }
    }

    fn reader_fault_failure(case: usize) -> Failure {
        match case {
            0 => Failure::kind(io::ErrorKind::NotFound, "nested open missing"),
            1 => Failure::kind(io::ErrorKind::PermissionDenied, "nested open denied"),
            2 => Failure::kind(io::ErrorKind::Other, "nested open other"),
            3 => Failure::raw(123),
            4 => Failure::kind(io::ErrorKind::NotFound, "metadata missing"),
            5 => Failure::kind(io::ErrorKind::PermissionDenied, "metadata denied"),
            6 => Failure::kind(io::ErrorKind::Other, "metadata other"),
            _ => panic!("unknown reader-fault case {case}"),
        }
    }

    fn reader_fault_fixture(
        root: &Path,
        case: usize,
        reverse_raw: bool,
        failure: Failure,
    ) -> ScriptedReader {
        let boundary = root.join("boundary");
        let mut root_entries = vec![
            ReadItem::entry(root, 2, "boundary"),
            ReadItem::entry(root, 1, "root.bin"),
        ];
        if reverse_raw {
            root_entries.reverse();
        }
        let reader = ScriptedReader::default()
            .with_status(root, Ok(status(EntryKind::Directory, 0, 10, false)))
            .with_directory(root, root_entries)
            .with_status(
                &root.join("root.bin"),
                Ok(status(EntryKind::File, 2, 11, false)),
            )
            .with_status(&boundary, Ok(status(EntryKind::Directory, 0, 20, false)));
        if case < 3 {
            return reader.with_directory_error(&boundary, failure);
        }

        let mut entries = vec![
            ReadItem::entry(&boundary, 1, "before.bin"),
            if case == 3 {
                ReadItem::Error(failure.clone())
            } else {
                ReadItem::entry(&boundary, 2, "bad.bin")
            },
            ReadItem::entry(&boundary, 3, "after.bin"),
        ];
        if reverse_raw {
            entries.reverse();
        }
        let reader = reader
            .with_directory(&boundary, entries)
            .with_status(
                &boundary.join("before.bin"),
                Ok(status(EntryKind::File, 3, 21, false)),
            )
            .with_status(
                &boundary.join("after.bin"),
                Ok(status(EntryKind::File, 5, 23, false)),
            );
        if case == 3 {
            reader
        } else {
            reader.with_status(&boundary.join("bad.bin"), Err(failure))
        }
    }

    fn expected_reader_fault_tree(root: &Path, boundary_bytes: u64) -> NodeProjection {
        let boundary_path = root.join("boundary");
        let mut boundary = expected_node(
            boundary_path,
            "boundary".to_string(),
            EntryKind::Directory,
            0,
            20,
            Vec::new(),
        );
        boundary.disk_usage = Some(boundary_bytes);
        let mut root_node = expected_node(
            root.to_path_buf(),
            root.file_name()
                .expect("scripted root should have a name")
                .to_string_lossy()
                .into_owned(),
            EntryKind::Directory,
            0,
            10,
            vec![
                expected_node(
                    root.join("root.bin"),
                    "root.bin".to_string(),
                    EntryKind::File,
                    2,
                    11,
                    Vec::new(),
                ),
                boundary,
            ],
        );
        root_node.disk_usage = Some(2 + boundary_bytes);
        root_node
    }

    #[test]
    fn measure_only_reader_failures_follow_error_policy() {
        let root = PathBuf::from(r"C:\task5-reader-faults");
        for case in 0..7 {
            let failure = reader_fault_failure(case);
            let (diagnostic_path, operation, boundary_bytes) = match case {
                0..=2 => (root.join("boundary"), DiagnosticOperation::ReadDirectory, 0),
                3 => (root.join("boundary"), DiagnosticOperation::ReadEntry, 8),
                4..=6 => (
                    root.join("boundary").join("bad.bin"),
                    DiagnosticOperation::Metadata,
                    8,
                ),
                _ => unreachable!(),
            };
            let expected_source = failure.clone().into_io();
            let expected_diagnostic =
                Diagnostic::from_io(diagnostic_path, operation, &expected_source);
            let expected_tree = expected_reader_fault_tree(&root, boundary_bytes);
            let expected_records = projection_factory_records(&expected_tree);

            for policy in [ErrorPolicy::Strict, ErrorPolicy::Warn, ErrorPolicy::Ignore] {
                for reverse_raw in [false, true] {
                    for threads in [1, 2, 4, 8] {
                        let reader =
                            reader_fault_fixture(&root, case, reverse_raw, failure.clone());
                        let clock = CellClock::with_duration(Duration::from_millis(7));
                        let factory = RecordingNodeFactory::default();
                        let mut config = config(&root, threads);
                        config.scan.max_depth = Some(1);
                        config.scan.error_policy = policy;
                        config.render.show_disk_usage = true;
                        let result = run_batch_with_factory(&config, &reader, &clock, &factory);

                        if policy == ErrorPolicy::Strict {
                            assert_eq!(
                                strict_diagnostic(result.unwrap_err()),
                                expected_diagnostic,
                                "case={case} raw_reverse={reverse_raw} threads={threads}"
                            );
                            assert_eq!(clock.calls(), 1);
                        } else {
                            let outcome = result.unwrap();
                            assert_eq!(
                                NodeProjection::from_tree(&outcome.tree),
                                expected_tree,
                                "case={case} policy={policy:?} raw_reverse={reverse_raw} threads={threads}"
                            );
                            assert_eq!(
                                outcome.visible_stats,
                                VisibleStats {
                                    directories: 1,
                                    files: 1,
                                }
                            );
                            assert!(!outcome.complete);
                            if policy == ErrorPolicy::Warn {
                                assert_eq!(outcome.diagnostics, vec![expected_diagnostic.clone()]);
                            } else {
                                assert!(outcome.diagnostics.is_empty());
                            }
                            assert_eq!(factory.canonical_records(), expected_records);
                            assert_eq!(clock.calls(), 2);
                        }

                        let calls = reader.calls();
                        assert_eq!(
                            sorted_paths(&calls.reads),
                            sorted_paths(&[root.clone(), root.join("boundary")]),
                            "nested open must use non-root depth and remain recoverable"
                        );
                        assert!(
                            calls.pool_widths.iter().all(|width| *width == threads),
                            "reader escaped /T{threads}"
                        );
                        let mut expected_statuses = vec![
                            (raw_path(&root), 0),
                            (raw_path(&root.join("root.bin")), 1),
                            (raw_path(&root.join("boundary")), 2),
                        ];
                        if case >= 3 {
                            expected_statuses.extend([
                                (raw_path(&root.join("boundary").join("before.bin")), 1),
                                (raw_path(&root.join("boundary").join("after.bin")), 3),
                            ]);
                        }
                        if case >= 4 {
                            expected_statuses
                                .push((raw_path(&root.join("boundary").join("bad.bin")), 2));
                        }
                        expected_statuses.sort();
                        assert_eq!(sorted_statuses(&calls.statuses), expected_statuses);
                    }
                }
            }
        }
    }

    fn assert_root_open_error(error: TreeppError, root: &Path, expected: &io::Error) {
        match (expected.kind(), error) {
            (io::ErrorKind::NotFound, TreeppError::Scan(ScanError::PathNotFound { path }))
            | (
                io::ErrorKind::PermissionDenied,
                TreeppError::Scan(ScanError::PermissionDenied { path }),
            ) => assert_eq!(path, root),
            (_, TreeppError::Scan(ScanError::ReadDirFailed { path, source })) => {
                assert_eq!(path, root);
                assert_eq!(source.kind(), expected.kind());
                assert_eq!(source.raw_os_error(), expected.raw_os_error());
                assert_eq!(source.to_string(), expected.to_string());
            }
            (_, other) => panic!("unexpected root-open error: {other:?}"),
        }
    }

    #[test]
    fn disk_usage_depth_zero_preserves_root_failure_matrix() {
        let root = PathBuf::from(r"C:\task5-root-failure");
        for policy in [ErrorPolicy::Strict, ErrorPolicy::Warn, ErrorPolicy::Ignore] {
            for failure in [
                Failure::kind(io::ErrorKind::NotFound, "root missing"),
                Failure::kind(io::ErrorKind::PermissionDenied, "root denied"),
                Failure::kind(io::ErrorKind::Other, "root status other"),
                Failure::raw(123),
            ] {
                let expected = failure.clone().into_io();
                let reader = ScriptedReader::default().with_status(&root, Err(failure));
                let clock = CellClock::with_duration(Duration::from_millis(1));
                let factory = RecordingNodeFactory::default();
                let mut config = config(&root, 4);
                config.scan.max_depth = Some(0);
                config.scan.error_policy = policy;
                config.render.show_disk_usage = true;
                config.matching.include_patterns = vec!["[".to_string()];
                assert_root_scan_error(
                    run_batch_with_factory(&config, &reader, &clock, &factory).unwrap_err(),
                    &root,
                    &expected,
                );
                let calls = reader.calls();
                assert_eq!(calls.statuses, vec![(root.clone(), 0)]);
                assert!(calls.reads.is_empty());
                assert_eq!(factory.calls(), 0);
                assert_eq!(clock.calls(), 1);
            }

            for failure in [
                Failure::kind(io::ErrorKind::NotFound, "root open missing"),
                Failure::kind(io::ErrorKind::PermissionDenied, "root open denied"),
                Failure::kind(io::ErrorKind::Other, "root open other"),
                Failure::raw(123),
            ] {
                let expected = failure.clone().into_io();
                let reader = ScriptedReader::default()
                    .with_status(&root, Ok(status(EntryKind::Directory, 0, 10, false)))
                    .with_directory_error(&root, failure);
                let clock = CellClock::with_duration(Duration::from_millis(1));
                let factory = RecordingNodeFactory::default();
                let mut config = config(&root, 4);
                config.scan.max_depth = Some(0);
                config.scan.error_policy = policy;
                config.render.show_disk_usage = true;
                assert_root_open_error(
                    run_batch_with_factory(&config, &reader, &clock, &factory).unwrap_err(),
                    &root,
                    &expected,
                );
                let calls = reader.calls();
                assert_eq!(calls.statuses, vec![(root.clone(), 0)]);
                assert_eq!(calls.reads, vec![root.clone()]);
                assert_eq!(factory.calls(), 0);
                assert_eq!(clock.calls(), 1);
            }
        }

        let reader = ScriptedReader::default()
            .with_status(&root, Ok(status(EntryKind::Directory, 0, 10, false)));
        let clock = CellClock::with_duration(Duration::from_millis(1));
        let factory = RecordingNodeFactory::default();
        let mut invalid = config(&root, 4);
        invalid.scan.max_depth = Some(0);
        invalid.render.show_disk_usage = true;
        invalid.matching.include_patterns = vec!["[".to_string()];
        let reason = glob::Pattern::new("[")
            .expect_err("fixture pattern must remain invalid")
            .msg
            .to_string();
        match run_batch_with_factory(&invalid, &reader, &clock, &factory).unwrap_err() {
            TreeppError::Match(MatchError::InvalidPattern {
                pattern,
                reason: actual,
            }) => {
                assert_eq!(pattern, "[");
                assert_eq!(actual, reason);
            }
            other => panic!("valid-root invalid-pattern error was retyped: {other:?}"),
        }
        assert_eq!(reader.calls().statuses, vec![(root.clone(), 0)]);
        assert!(reader.calls().reads.is_empty());
        assert_eq!(factory.calls(), 0);
        assert_eq!(clock.calls(), 1);
    }

    fn exclusion_failure_reader(root: &Path, reverse_raw: bool) -> ScriptedReader {
        let alpha = root.join("alpha");
        let middle = root.join("middle");
        let zulu = root.join("zulu");
        let mut entries = vec![
            ReadItem::entry(root, 3, "zulu"),
            ReadItem::entry(root, 2, "middle"),
            ReadItem::entry(root, 1, "alpha"),
        ];
        if reverse_raw {
            entries.reverse();
        }
        ScriptedReader::default()
            .with_status(root, Ok(status(EntryKind::Directory, 0, 10, false)))
            .with_directory(root, entries)
            .with_status(&alpha, Ok(status(EntryKind::Directory, 0, 20, false)))
            .with_status(&middle, Ok(status(EntryKind::Directory, 0, 21, false)))
            .with_status(&zulu, Ok(status(EntryKind::Directory, 0, 22, false)))
            .with_directory(&alpha, vec![ReadItem::entry(&alpha, 1, "bad-alpha.bin")])
            .with_directory(&middle, vec![ReadItem::entry(&middle, 1, "good.bin")])
            .with_status(
                &middle.join("good.bin"),
                Ok(status(EntryKind::File, 7, 23, false)),
            )
            .with_directory(&zulu, vec![ReadItem::entry(&zulu, 1, "bad-zulu.bin")])
    }

    fn assert_exclusion_failure(
        error: TreeppError,
        expected_path: &Path,
        expected_source: &io::Error,
    ) {
        match error {
            TreeppError::Scan(ScanError::ExclusionIdentityFailed { path, source }) => {
                assert_eq!(path, expected_path);
                assert_eq!(source.kind(), expected_source.kind());
                assert_eq!(source.raw_os_error(), expected_source.raw_os_error());
                assert_eq!(source.to_string(), expected_source.to_string());
            }
            other => panic!("exclusion identity error was wrapped or retyped: {other:?}"),
        }
    }

    #[test]
    fn measure_only_exclusion_identity_failure_is_fatal() {
        let root = PathBuf::from(r"C:\task5-exclusion-failure");
        let alpha_bad = root.join("alpha").join("bad-alpha.bin");
        let zulu_bad = root.join("zulu").join("bad-zulu.bin");
        let alpha_failure = Failure::raw(123);
        let zulu_failure = Failure::kind(io::ErrorKind::PermissionDenied, "zulu exclusion denied");

        for policy in [ErrorPolicy::Strict, ErrorPolicy::Warn, ErrorPolicy::Ignore] {
            for reverse in [false, true] {
                for reverse_raw in [false, true] {
                    for threads in [1, 2, 4, 8] {
                        let reader = exclusion_failure_reader(&root, reverse_raw);
                        let exclusions = ScriptedExclusions::default()
                            .with_failure(alpha_bad.clone(), alpha_failure.clone())
                            .with_failure(zulu_bad.clone(), zulu_failure.clone());
                        let clock = CellClock::with_duration(Duration::from_millis(5));
                        let factory = RecordingNodeFactory::default();
                        let mut config = config(&root, threads);
                        config.scan.max_depth = Some(1);
                        config.scan.error_policy = policy;
                        config.render.reverse_sort = reverse;
                        config.render.show_disk_usage = true;
                        let error = run_batch_with_factory_and_exclusions(
                            &config,
                            &reader,
                            &exclusions,
                            &clock,
                            &factory,
                        )
                        .unwrap_err();
                        let (expected_path, expected_failure) = if reverse {
                            (&zulu_bad, &zulu_failure)
                        } else {
                            (&alpha_bad, &alpha_failure)
                        };
                        let expected_source = expected_failure.clone().into_io();
                        assert_exclusion_failure(error, expected_path, &expected_source);
                        assert_eq!(clock.calls(), 1);
                        assert_eq!(
                            sorted_paths(&reader.calls().reads),
                            sorted_paths(&[
                                root.clone(),
                                root.join("alpha"),
                                root.join("middle"),
                                root.join("zulu"),
                            ]),
                            "all indexed measure jobs must complete before stable error selection"
                        );
                        assert_eq!(
                            factory.calls(),
                            1,
                            "the independent successful sibling must complete"
                        );

                        let mut actual_exclusions: Vec<_> = exclusions
                            .calls()
                            .into_iter()
                            .map(|(parent, entry)| (raw_path(&parent), raw_path(&entry)))
                            .collect();
                        actual_exclusions.sort();
                        let mut expected_exclusions = vec![
                            (raw_path(&root), raw_path(&root.join("alpha"))),
                            (raw_path(&root), raw_path(&root.join("middle"))),
                            (raw_path(&root), raw_path(&root.join("zulu"))),
                            (raw_path(&root.join("alpha")), raw_path(&alpha_bad)),
                            (
                                raw_path(&root.join("middle")),
                                raw_path(&root.join("middle").join("good.bin")),
                            ),
                            (raw_path(&root.join("zulu")), raw_path(&zulu_bad)),
                        ];
                        expected_exclusions.sort();
                        assert_eq!(actual_exclusions, expected_exclusions);
                    }
                }
            }
        }
    }

    fn overflowing_children_reader(
        root: &Path,
        reverse_raw: bool,
        gates: Option<Arc<ReadGates>>,
    ) -> ScriptedReader {
        let alpha = root.join("alpha");
        let zulu = root.join("zulu");
        let mut root_entries = vec![
            ReadItem::entry(root, 2, "zulu"),
            ReadItem::entry(root, 1, "alpha"),
        ];
        let mut child_entries = vec![("a-max.bin", u64::MAX, 1_usize), ("z-one.bin", 1, 2_usize)];
        if reverse_raw {
            root_entries.reverse();
            child_entries.reverse();
        }
        let mut reader = ScriptedReader::default()
            .with_status(root, Ok(status(EntryKind::Directory, 0, 10, false)))
            .with_directory(root, root_entries)
            .with_status(&alpha, Ok(status(EntryKind::Directory, 0, 20, false)))
            .with_status(&zulu, Ok(status(EntryKind::Directory, 0, 30, false)));
        for (directory, seconds) in [(&alpha, 40_u64), (&zulu, 50_u64)] {
            reader = reader.with_directory(
                directory,
                child_entries
                    .iter()
                    .map(|(name, _, index)| ReadItem::entry(directory, *index, *name))
                    .collect(),
            );
            for (name, size, index) in &child_entries {
                reader = reader.with_indexed_status(
                    &directory.join(name),
                    *index,
                    Ok(status(
                        EntryKind::File,
                        *size,
                        seconds + *index as u64,
                        false,
                    )),
                );
            }
        }
        if let Some(gates) = gates {
            reader.with_gates(gates)
        } else {
            reader
        }
    }

    fn parent_child_overflow_reader(root: &Path) -> ScriptedReader {
        let alpha = root.join("alpha");
        let zulu = root.join("zulu");
        ScriptedReader::default()
            .with_status(root, Ok(status(EntryKind::Directory, 0, 10, false)))
            .with_directory(
                root,
                vec![
                    ReadItem::entry(root, 1, "alpha"),
                    ReadItem::entry(root, 2, "zulu"),
                ],
            )
            .with_status(&alpha, Ok(status(EntryKind::Directory, 0, 20, false)))
            .with_status(&zulu, Ok(status(EntryKind::Directory, 0, 30, false)))
            .with_directory(&alpha, vec![ReadItem::entry(&alpha, 1, "max.bin")])
            .with_status(
                &alpha.join("max.bin"),
                Ok(status(EntryKind::File, u64::MAX, 21, false)),
            )
            .with_directory(&zulu, vec![ReadItem::entry(&zulu, 1, "one.bin")])
            .with_status(
                &zulu.join("one.bin"),
                Ok(status(EntryKind::File, 1, 31, false)),
            )
    }

    fn assert_disk_usage_overflow(error: TreeppError, expected_path: &Path) {
        match error {
            TreeppError::Scan(ScanError::DiskUsageOverflow { path }) => {
                assert_eq!(path, expected_path);
            }
            other => panic!("disk-usage overflow was wrapped or retyped: {other:?}"),
        }
    }

    #[test]
    fn disk_usage_overflow_is_fatal_for_every_error_policy() {
        let root = PathBuf::from(r"C:\task5-overflow-policy");
        for policy in [ErrorPolicy::Strict, ErrorPolicy::Warn, ErrorPolicy::Ignore] {
            for reverse in [false, true] {
                for reverse_raw in [false, true] {
                    for threads in [1, 2, 4, 8] {
                        let reader = overflowing_children_reader(&root, reverse_raw, None);
                        let clock = CellClock::with_duration(Duration::from_millis(1));
                        let mut config = config(&root, threads);
                        config.scan.max_depth = Some(0);
                        config.scan.error_policy = policy;
                        config.render.reverse_sort = reverse;
                        config.render.show_disk_usage = true;
                        let expected = if reverse {
                            root.join("zulu")
                        } else {
                            root.join("alpha")
                        };
                        assert_disk_usage_overflow(
                            run_batch(&config, &reader, &clock).unwrap_err(),
                            &expected,
                        );
                        assert_eq!(clock.calls(), 1);
                        assert_eq!(
                            sorted_paths(&reader.calls().reads),
                            sorted_paths(&[root.clone(), root.join("alpha"), root.join("zulu"),])
                        );
                    }
                }
            }

            for threads in [1, 2, 4, 8] {
                let reader = parent_child_overflow_reader(&root);
                let clock = CellClock::with_duration(Duration::from_millis(1));
                let mut config = config(&root, threads);
                config.scan.max_depth = Some(0);
                config.scan.error_policy = policy;
                config.render.show_disk_usage = true;
                assert_disk_usage_overflow(run_batch(&config, &reader, &clock).unwrap_err(), &root);
            }
        }

        for reverse in [false, true] {
            let alpha = root.join("alpha");
            let zulu = root.join("zulu");
            let release_order = if reverse {
                vec![alpha.clone(), zulu.clone()]
            } else {
                vec![zulu.clone(), alpha.clone()]
            };
            let gates = Arc::new(ReadGates::for_paths([alpha.clone(), zulu.clone()]));
            let reader = overflowing_children_reader(&root, true, Some(Arc::clone(&gates)));
            let clock = MutexClock::with_duration(Duration::from_millis(3));
            let mut config = config(&root, 4);
            config.scan.max_depth = Some(0);
            config.render.reverse_sort = reverse;
            config.render.show_disk_usage = true;
            let (sender, receiver) = mpsc::sync_channel(1);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    sender
                        .send(run_batch(&config, &reader, &clock))
                        .expect("overflow result receiver should stay connected");
                });
                gates.wait_started(2);
                for (completed, path) in release_order.iter().enumerate() {
                    gates.release(path);
                    gates.wait_completed(completed + 1);
                }
                let error = receiver
                    .recv_timeout(Duration::from_secs(10))
                    .expect("gated overflow scan did not finish")
                    .unwrap_err();
                let expected = if reverse { &zulu } else { &alpha };
                assert_disk_usage_overflow(error, expected);
            });
            assert_eq!(gates.completion_order(), release_order);
        }
    }

    fn checked_merge_reader(root: &Path, class: usize) -> ScriptedReader {
        let alpha = root.join("alpha");
        let left = alpha.join("left");
        let right = alpha.join("right");
        let mut reader = ScriptedReader::default()
            .with_status(root, Ok(status(EntryKind::Directory, 0, 10, false)))
            .with_directory(root, vec![ReadItem::entry(root, 1, "alpha")])
            .with_status(&alpha, Ok(status(EntryKind::Directory, 0, 20, false)));
        if class == 0 || class == 2 {
            return reader
                .with_directory(
                    &alpha,
                    vec![
                        ReadItem::entry(&alpha, 1, "a-max.bin"),
                        ReadItem::entry(&alpha, 2, "z-one.bin"),
                    ],
                )
                .with_status(
                    &alpha.join("a-max.bin"),
                    Ok(status(EntryKind::File, u64::MAX, 21, false)),
                )
                .with_status(
                    &alpha.join("z-one.bin"),
                    Ok(status(EntryKind::File, 1, 22, false)),
                );
        }
        reader = reader
            .with_directory(
                &alpha,
                vec![
                    ReadItem::entry(&alpha, 1, "left"),
                    ReadItem::entry(&alpha, 2, "right"),
                ],
            )
            .with_status(&left, Ok(status(EntryKind::Directory, 0, 30, false)))
            .with_status(&right, Ok(status(EntryKind::Directory, 0, 40, false)))
            .with_directory(&left, vec![ReadItem::entry(&left, 1, "max.bin")])
            .with_status(
                &left.join("max.bin"),
                Ok(status(EntryKind::File, u64::MAX, 31, false)),
            )
            .with_directory(&right, vec![ReadItem::entry(&right, 1, "one.bin")])
            .with_status(
                &right.join("one.bin"),
                Ok(status(EntryKind::File, 1, 41, false)),
            );
        reader
    }

    fn max_boundary_reader(root: &Path, include_zero: bool, include_one: bool) -> ScriptedReader {
        let alpha = root.join("alpha");
        let zero = alpha.join("zero");
        let one = alpha.join("one");
        let mut entries = vec![ReadItem::entry(&alpha, 1, "max.bin")];
        if include_zero {
            entries.push(ReadItem::entry(&alpha, 2, "zero"));
        }
        if include_one {
            entries.push(ReadItem::entry(&alpha, 3, "one"));
        }
        let mut reader = ScriptedReader::default()
            .with_status(root, Ok(status(EntryKind::Directory, 0, 10, false)))
            .with_directory(root, vec![ReadItem::entry(root, 1, "alpha")])
            .with_status(&alpha, Ok(status(EntryKind::Directory, 0, 20, false)))
            .with_directory(&alpha, entries)
            .with_status(
                &alpha.join("max.bin"),
                Ok(status(EntryKind::File, u64::MAX, 21, false)),
            );
        if include_zero {
            reader = reader
                .with_status(&zero, Ok(status(EntryKind::Directory, 0, 30, false)))
                .with_directory(&zero, Vec::new());
        }
        if include_one {
            reader = reader
                .with_status(&one, Ok(status(EntryKind::Directory, 0, 40, false)))
                .with_directory(&one, vec![ReadItem::entry(&one, 1, "one.bin")])
                .with_status(
                    &one.join("one.bin"),
                    Ok(status(EntryKind::File, 1, 41, false)),
                );
        }
        reader
    }

    #[test]
    fn disk_usage_checked_merge_sites_and_max_boundary_are_exact() {
        let root = PathBuf::from(r"C:\task5-checked-merges");
        for class in 0..4 {
            for policy in [ErrorPolicy::Strict, ErrorPolicy::Warn, ErrorPolicy::Ignore] {
                for threads in [1, 2, 4, 8] {
                    let reader = checked_merge_reader(&root, class);
                    let clock = CellClock::with_duration(Duration::from_millis(1));
                    let mut config = config(&root, threads);
                    config.scan.max_depth = (class >= 2).then_some(1);
                    config.scan.error_policy = policy;
                    config.render.show_disk_usage = true;
                    assert_disk_usage_overflow(
                        run_batch(&config, &reader, &clock).unwrap_err(),
                        &root.join("alpha"),
                    );
                    assert_eq!(clock.calls(), 1);
                }
            }
        }

        for include_zero in [false, true] {
            let reader = max_boundary_reader(&root, include_zero, false);
            let clock = CellClock::with_duration(Duration::from_millis(2));
            let mut config = config(&root, 4);
            config.scan.max_depth = Some(1);
            config.render.show_disk_usage = true;
            let outcome = run_batch(&config, &reader, &clock).unwrap();
            assert_eq!(outcome.tree.disk_usage, Some(u64::MAX));
            assert_eq!(outcome.tree.children.len(), 1);
            assert_eq!(outcome.tree.children[0].path, root.join("alpha"));
            assert_eq!(outcome.tree.children[0].disk_usage, Some(u64::MAX));
            if include_zero {
                assert!(
                    reader
                        .calls()
                        .reads
                        .contains(&root.join("alpha").join("zero"))
                );
            }
        }

        let reader = max_boundary_reader(&root, true, true);
        let clock = CellClock::with_duration(Duration::from_millis(1));
        let mut positive_config = config(&root, 4);
        positive_config.scan.max_depth = Some(1);
        positive_config.render.show_disk_usage = true;
        assert_disk_usage_overflow(
            run_batch(&positive_config, &reader, &clock).unwrap_err(),
            &root.join("alpha"),
        );

        let alpha = root.join("alpha");
        let unread = alpha.join("unread");
        let reader = ScriptedReader::default()
            .with_status(&root, Ok(status(EntryKind::Directory, 0, 10, false)))
            .with_directory(&root, vec![ReadItem::entry(&root, 1, "alpha")])
            .with_status(&alpha, Ok(status(EntryKind::Directory, 0, 20, false)))
            .with_directory(
                &alpha,
                vec![
                    ReadItem::entry(&alpha, 1, "a-max.bin"),
                    ReadItem::entry(&alpha, 2, "b-one.bin"),
                    ReadItem::entry(&alpha, 3, "unread"),
                ],
            )
            .with_status(
                &alpha.join("a-max.bin"),
                Ok(status(EntryKind::File, u64::MAX, 21, false)),
            )
            .with_status(
                &alpha.join("b-one.bin"),
                Ok(status(EntryKind::File, 1, 22, false)),
            )
            .with_status(&unread, Ok(status(EntryKind::Directory, 0, 30, false)))
            .with_directory(&unread, Vec::new());
        let clock = CellClock::with_duration(Duration::from_millis(1));
        assert_disk_usage_overflow(
            run_batch(
                &{
                    let mut config = config(&root, 4);
                    config.scan.max_depth = Some(1);
                    config.render.show_disk_usage = true;
                    config
                },
                &reader,
                &clock,
            )
            .unwrap_err(),
            &alpha,
        );
        assert!(
            !reader.calls().reads.contains(&unread),
            "local-file overflow started a child measure job"
        );

        for policy in [ErrorPolicy::Strict, ErrorPolicy::Warn, ErrorPolicy::Ignore] {
            let one = alpha.join("a-one");
            let fault = alpha.join("z-fault");
            let reader = ScriptedReader::default()
                .with_status(&root, Ok(status(EntryKind::Directory, 0, 10, false)))
                .with_directory(&root, vec![ReadItem::entry(&root, 1, "alpha")])
                .with_status(&alpha, Ok(status(EntryKind::Directory, 0, 20, false)))
                .with_directory(
                    &alpha,
                    vec![
                        ReadItem::entry(&alpha, 1, "max.bin"),
                        ReadItem::entry(&alpha, 2, "a-one"),
                        ReadItem::entry(&alpha, 3, "z-fault"),
                    ],
                )
                .with_status(
                    &alpha.join("max.bin"),
                    Ok(status(EntryKind::File, u64::MAX, 21, false)),
                )
                .with_status(&one, Ok(status(EntryKind::Directory, 0, 30, false)))
                .with_status(&fault, Ok(status(EntryKind::Directory, 0, 40, false)))
                .with_directory(&one, vec![ReadItem::entry(&one, 1, "one.bin")])
                .with_status(
                    &one.join("one.bin"),
                    Ok(status(EntryKind::File, 1, 31, false)),
                )
                .with_directory_error(
                    &fault,
                    Failure::kind(io::ErrorKind::PermissionDenied, "later sibling denied"),
                );
            let clock = CellClock::with_duration(Duration::from_millis(1));
            let mut config = config(&root, 4);
            config.scan.max_depth = Some(1);
            config.scan.error_policy = policy;
            config.render.show_disk_usage = true;
            assert_disk_usage_overflow(run_batch(&config, &reader, &clock).unwrap_err(), &alpha);
            assert!(reader.calls().reads.contains(&fault));
        }

        let source = batch_production_source();
        assert_eq!(source.matches(".checked_add(").count(), 1);
        assert_eq!(source.matches("checked_add_usage(").count(), 5);
        for merge in [
            "checked_add_usage(total, file.metadata.size, &path)?",
            "checked_add_usage(total, subtree.bytes, &path)?",
            "checked_add_usage(total, file.metadata.size, path)?",
            "checked_add_usage(total, outcome.bytes, path)?",
        ] {
            assert_eq!(
                source.matches(merge).count(),
                1,
                "checked merge class is missing or duplicated: {merge}"
            );
        }
    }

    fn measure_pool_reader(root: &Path, gates: Option<Arc<ReadGates>>) -> ScriptedReader {
        let boundary = root.join("boundary");
        let a = boundary.join("a");
        let b = boundary.join("b");
        let link = boundary.join("c-link");
        let d = boundary.join("d");
        let e = boundary.join("e");
        let mut reader = ScriptedReader::default()
            .with_status(root, Ok(status(EntryKind::Directory, 0, 10, false)))
            .with_directory(root, vec![ReadItem::entry(root, 1, "boundary")])
            .with_status(&boundary, Ok(status(EntryKind::Directory, 0, 20, false)))
            .with_directory(
                &boundary,
                vec![
                    ReadItem::entry(&boundary, 5, "e"),
                    ReadItem::entry(&boundary, 3, "c-link"),
                    ReadItem::entry(&boundary, 1, "a"),
                    ReadItem::entry(&boundary, 4, "d"),
                    ReadItem::entry(&boundary, 2, "b"),
                ],
            )
            .with_status(&a, Ok(status(EntryKind::Directory, 0, 30, false)))
            .with_status(&b, Ok(status(EntryKind::Directory, 0, 31, false)))
            .with_status(&link, Ok(status(EntryKind::Directory, 0, 32, true)))
            .with_status(&d, Ok(status(EntryKind::Directory, 0, 33, false)))
            .with_status(&e, Ok(status(EntryKind::Directory, 0, 34, false)));
        for (path, size, seconds) in [
            (&a, 1_u64, 40_u64),
            (&b, 2_u64, 41_u64),
            (&d, 4_u64, 42_u64),
            (&e, 8_u64, 43_u64),
        ] {
            reader = reader
                .with_directory(path, vec![ReadItem::entry(path, 1, "value.bin")])
                .with_status(
                    &path.join("value.bin"),
                    Ok(status(EntryKind::File, size, seconds, false)),
                );
        }
        if let Some(gates) = gates {
            reader.with_gates(gates)
        } else {
            reader
        }
    }

    fn assert_measure_pool_tree(outcome: &TestOutcome, root: &Path) {
        assert_eq!(outcome.tree.path, root);
        assert_eq!(outcome.tree.disk_usage, Some(15));
        assert_eq!(outcome.tree.children.len(), 1);
        assert_eq!(outcome.tree.children[0].path, root.join("boundary"));
        assert_eq!(outcome.tree.children[0].disk_usage, Some(15));
        assert!(outcome.tree.children[0].children.is_empty());
        assert_eq!(
            outcome.visible_stats,
            VisibleStats {
                directories: 1,
                files: 0,
            }
        );
        assert!(outcome.diagnostics.is_empty());
        assert!(outcome.complete);
    }

    #[test]
    fn measure_only_uses_existing_local_pool_and_index_slots() {
        let root = PathBuf::from(r"C:\task5-measure-pool");
        let boundary = root.join("boundary");
        let recursive = ["a", "b", "d", "e"]
            .map(|name| boundary.join(name))
            .to_vec();
        for threads in [1, 2, 4, 8] {
            let gates = (threads > 1).then(|| Arc::new(ReadGates::for_paths(recursive.clone())));
            let reader = measure_pool_reader(&root, gates.clone());
            let clock = CellClock::with_duration(Duration::from_millis(11));
            let factory = RecordingNodeFactory::default();
            let mut config = config(&root, threads);
            config.scan.max_depth = Some(1);
            config.render.show_disk_usage = true;
            let releaser = gates.as_ref().map(|gates| {
                let gates = Arc::clone(gates);
                let paths = recursive.clone();
                std::thread::spawn(move || {
                    gates.wait_started(2);
                    for path in paths {
                        gates.release(&path);
                    }
                })
            });
            let outcome = run_batch_with_factory(&config, &reader, &clock, &factory).unwrap();
            if let Some(releaser) = releaser {
                releaser
                    .join()
                    .expect("pool concurrency releaser should finish");
                assert!(reader.max_active() > 1);
            } else {
                assert_eq!(reader.max_active(), 1);
            }
            assert_measure_pool_tree(&outcome, &root);
            assert_eq!(
                clock.calls(),
                2,
                "DU scan must sample coordinator clock twice"
            );
            assert_eq!(factory.calls(), 2);
            assert!(
                reader
                    .calls()
                    .pool_widths
                    .iter()
                    .all(|observed| *observed == threads),
                "measure-only reader escaped configured /T{threads} pool"
            );
            assert!(!reader.calls().reads.contains(&boundary.join("c-link")));
        }

        let gates = Arc::new(ReadGates::for_paths(recursive.clone()));
        let reader = measure_pool_reader(&root, Some(Arc::clone(&gates)));
        let clock = CellClock::with_duration(Duration::from_millis(13));
        let factory = RecordingNodeFactory::default();
        let mut config = config(&root, 4);
        config.scan.max_depth = Some(1);
        config.render.show_disk_usage = true;
        let release_order: Vec<_> = recursive.iter().rev().cloned().collect();
        let release_gates = Arc::clone(&gates);
        let released = release_order.clone();
        let releaser = std::thread::spawn(move || {
            release_gates.wait_started(released.len());
            for (completed, path) in released.iter().enumerate() {
                release_gates.release(path);
                release_gates.wait_completed(completed + 1);
            }
        });
        let outcome = run_batch_with_factory(&config, &reader, &clock, &factory).unwrap();
        releaser
            .join()
            .expect("reverse gate releaser should finish");
        assert_measure_pool_tree(&outcome, &root);
        assert_eq!(gates.completion_order(), release_order);

        let trace = Arc::new(Mutex::new(Vec::new()));
        let reader = measure_pool_reader(&root, None).with_trace(Arc::clone(&trace));
        let clock = MutexClock::with_trace(Duration::from_millis(17), Arc::clone(&trace));
        let factory = RecordingNodeFactory::with_trace(Arc::clone(&trace));
        let outcome = run_batch_with_factory(&config, &reader, &clock, &factory).unwrap();
        assert_measure_pool_tree(&outcome, &root);
        assert_eq!(clock.calls(), 2);
        let trace = trace.lock().expect("trace log should be available").clone();
        assert_eq!(trace.first(), Some(&TraceEvent::ClockSample(0)));
        assert_eq!(trace.last(), Some(&TraceEvent::ClockSample(1)));
        let root_factory = trace
            .iter()
            .position(|event| event == &TraceEvent::Factory(root.clone()))
            .expect("root factory event should exist");
        assert_eq!(root_factory + 1, trace.len() - 1);
        for path in &recursive {
            let completion = trace
                .iter()
                .position(|event| event == &TraceEvent::ReadCompleted(path.clone()))
                .expect("every measure child must complete");
            assert!(completion < root_factory);
        }

        let batch_source = batch_production_source();
        let scan_source = scan_production_source();
        assert_eq!(scan_source.matches("ThreadPoolBuilder::new(").count(), 1);
        assert_eq!(scan_source.matches("pool.install(").count(), 1);
        assert!(!batch_source.contains("ThreadPoolBuilder"));
        assert_eq!(batch_source.matches("fn restore_sorted_slots<").count(), 1);
        assert_eq!(
            batch_source
                .matches("let restored = restore_sorted_slots(")
                .count(),
            2
        );
        assert!(
            batch_source
                .contains("immediate.push(IndexedMeasureResult {\n                sorted_index,")
        );
    }

    fn measure_stability_reader(root: &Path, seed: usize) -> ScriptedReader {
        let alpha = root.join("alpha");
        let beta = root.join("beta");
        let link = root.join("middle-link");
        let zulu = root.join("zulu");
        let deep = alpha.join("deep");
        let mut root_entries = vec![
            ReadItem::entry(root, 5, "zulu"),
            ReadItem::entry(root, 1, "root.bin"),
            ReadItem::entry(root, 3, "beta"),
            ReadItem::entry(root, 4, "middle-link"),
            ReadItem::entry(root, 2, "alpha"),
        ];
        let mut alpha_entries = vec![
            ReadItem::entry(&alpha, 3, "deep"),
            ReadItem::entry(&alpha, 2, "bad.bin"),
            ReadItem::entry(&alpha, 1, "a.bin"),
        ];
        permute(&mut root_entries, seed);
        permute(&mut alpha_entries, seed * 5 + 1);
        ScriptedReader::default()
            .with_status(root, Ok(status(EntryKind::Directory, 0, 10, false)))
            .with_directory(root, root_entries)
            .with_status(
                &root.join("root.bin"),
                Ok(status(EntryKind::File, 2, 11, false)),
            )
            .with_status(&alpha, Ok(status(EntryKind::Directory, 0, 20, false)))
            .with_status(&beta, Ok(status(EntryKind::Directory, 0, 21, false)))
            .with_status(&link, Ok(status(EntryKind::Directory, 0, 22, true)))
            .with_status(&zulu, Ok(status(EntryKind::Directory, 0, 23, false)))
            .with_directory(&alpha, alpha_entries)
            .with_status(
                &alpha.join("a.bin"),
                Ok(status(EntryKind::File, 3, 30, false)),
            )
            .with_status(
                &alpha.join("bad.bin"),
                Err(Failure::kind(
                    io::ErrorKind::PermissionDenied,
                    "alpha metadata denied",
                )),
            )
            .with_status(&deep, Ok(status(EntryKind::Directory, 0, 31, false)))
            .with_directory(&deep, vec![ReadItem::entry(&deep, 1, "deep.bin")])
            .with_status(
                &deep.join("deep.bin"),
                Ok(status(EntryKind::File, 5, 32, false)),
            )
            .with_directory(&beta, vec![ReadItem::entry(&beta, 1, "beta.bin")])
            .with_status(
                &beta.join("beta.bin"),
                Ok(status(EntryKind::File, 7, 33, false)),
            )
            .with_directory_error(
                &zulu,
                Failure::kind(io::ErrorKind::NotFound, "zulu vanished"),
            )
            .with_delay(
                &alpha,
                Duration::from_micros(u64::try_from((seed * 3 + 1) % 5).unwrap() * 100),
            )
            .with_delay(
                &beta,
                Duration::from_micros(u64::try_from((seed * 7 + 2) % 5).unwrap() * 100),
            )
            .with_delay(
                &zulu,
                Duration::from_micros(u64::try_from((seed * 11 + 3) % 5).unwrap() * 100),
            )
    }

    fn expected_measure_stability_tree(root: &Path, reverse: bool) -> NodeProjection {
        let mut directories = vec![
            {
                let mut node = expected_node(
                    root.join("alpha"),
                    "alpha".to_string(),
                    EntryKind::Directory,
                    0,
                    20,
                    Vec::new(),
                );
                node.disk_usage = Some(8);
                node
            },
            {
                let mut node = expected_node(
                    root.join("beta"),
                    "beta".to_string(),
                    EntryKind::Directory,
                    0,
                    21,
                    Vec::new(),
                );
                node.disk_usage = Some(7);
                node
            },
            {
                let mut node = expected_node(
                    root.join("middle-link"),
                    "middle-link".to_string(),
                    EntryKind::Directory,
                    0,
                    22,
                    Vec::new(),
                );
                node.disk_usage = Some(0);
                node
            },
            {
                let mut node = expected_node(
                    root.join("zulu"),
                    "zulu".to_string(),
                    EntryKind::Directory,
                    0,
                    23,
                    Vec::new(),
                );
                node.disk_usage = Some(0);
                node
            },
        ];
        if reverse {
            directories.reverse();
        }
        let mut children = vec![expected_node(
            root.join("root.bin"),
            "root.bin".to_string(),
            EntryKind::File,
            2,
            11,
            Vec::new(),
        )];
        children.extend(directories);
        let mut root_node = expected_node(
            root.to_path_buf(),
            root.file_name()
                .expect("scripted root should have a name")
                .to_string_lossy()
                .into_owned(),
            EntryKind::Directory,
            0,
            10,
            children,
        );
        root_node.disk_usage = Some(17);
        root_node
    }

    fn expected_measure_stability_diagnostics(root: &Path) -> Vec<Diagnostic> {
        vec![
            Diagnostic {
                path: root.join("alpha").join("bad.bin"),
                operation: DiagnosticOperation::Metadata,
                kind: DiagnosticKind::PermissionDenied,
                message: "alpha metadata denied".to_string(),
                os_code: None,
            },
            Diagnostic {
                path: root.join("zulu"),
                operation: DiagnosticOperation::ReadDirectory,
                kind: DiagnosticKind::NotFound,
                message: "zulu vanished".to_string(),
                os_code: None,
            },
        ]
    }

    #[test]
    fn disk_usage_is_stable_across_threads_and_completion_orders() {
        let root = PathBuf::from(r"C:\task5-measure-stability");
        let expected_diagnostics = expected_measure_stability_diagnostics(&root);
        let mut observed_completion_orders = HashSet::new();
        for reverse in [false, true] {
            let expected_tree = expected_measure_stability_tree(&root, reverse);
            let expected_records = projection_factory_records(&expected_tree);
            for threads in [1, 2, 4, 8] {
                for repetition in 0..25 {
                    let seed = repetition + threads * 31 + usize::from(reverse) * 173;
                    let reader = measure_stability_reader(&root, seed);
                    let clock = CellClock::with_duration(Duration::from_millis(19));
                    let factory = RecordingNodeFactory::default();
                    let mut config = config(&root, threads);
                    config.scan.max_depth = Some(1);
                    config.scan.error_policy = ErrorPolicy::Warn;
                    config.render.reverse_sort = reverse;
                    config.render.show_disk_usage = true;
                    let outcome =
                        run_batch_with_factory(&config, &reader, &clock, &factory).unwrap();
                    assert_eq!(
                        NodeProjection::from_tree(&outcome.tree),
                        expected_tree,
                        "reverse={reverse} threads={threads} repetition={repetition}"
                    );
                    assert_eq!(
                        outcome.visible_stats,
                        VisibleStats {
                            directories: 4,
                            files: 1,
                        }
                    );
                    assert_eq!(outcome.diagnostics, expected_diagnostics);
                    assert!(!outcome.complete);
                    assert_eq!(outcome.duration, Duration::from_millis(19));
                    assert_eq!(factory.canonical_records(), expected_records);
                    assert_eq!(clock.calls(), 2);
                    let calls = reader.calls();
                    assert_eq!(
                        sorted_paths(&calls.reads),
                        sorted_paths(&[
                            root.clone(),
                            root.join("alpha"),
                            root.join("alpha").join("deep"),
                            root.join("beta"),
                            root.join("zulu"),
                        ])
                    );
                    assert!(!calls.reads.contains(&root.join("middle-link")));
                    assert!(calls.file_reads.is_empty());
                    observed_completion_orders.insert(calls.completions);
                }
            }
        }
        assert!(observed_completion_orders.len() >= 2);

        let gated_root = PathBuf::from(r"C:\task5-stable-gates");
        let boundary = gated_root.join("boundary");
        let recursive = ["a", "b", "d", "e"]
            .map(|name| boundary.join(name))
            .to_vec();
        let mut gated_orders = HashSet::new();
        let mut gated_projection = None;
        for release_order in [
            recursive.clone(),
            recursive.iter().rev().cloned().collect::<Vec<_>>(),
        ] {
            let gates = Arc::new(ReadGates::for_paths(recursive.clone()));
            let reader = measure_pool_reader(&gated_root, Some(Arc::clone(&gates)));
            let clock = CellClock::with_duration(Duration::from_millis(7));
            let factory = RecordingNodeFactory::default();
            let mut config = config(&gated_root, 4);
            config.scan.max_depth = Some(1);
            config.render.show_disk_usage = true;
            let release_gates = Arc::clone(&gates);
            let released = release_order.clone();
            let releaser = std::thread::spawn(move || {
                release_gates.wait_started(released.len());
                for (completed, path) in released.iter().enumerate() {
                    release_gates.release(path);
                    release_gates.wait_completed(completed + 1);
                }
            });
            let outcome = run_batch_with_factory(&config, &reader, &clock, &factory).unwrap();
            releaser
                .join()
                .expect("stability gate releaser should finish");
            let projection = NodeProjection::from_tree(&outcome.tree);
            if let Some(expected) = &gated_projection {
                assert_eq!(&projection, expected);
            } else {
                gated_projection = Some(projection);
            }
            assert_measure_pool_tree(&outcome, &gated_root);
            assert_eq!(
                factory.canonical_records(),
                projection_factory_records(&NodeProjection::from_tree(&outcome.tree))
            );
            gated_orders.insert(gates.completion_order());
        }
        assert_eq!(gated_orders.len(), 2);

        for reverse in [false, true] {
            for threads in [1, 2, 4, 8] {
                let alpha = root.join("alpha");
                let zulu = root.join("zulu");
                let reader = ScriptedReader::default()
                    .with_status(&root, Ok(status(EntryKind::Directory, 0, 10, false)))
                    .with_directory(
                        &root,
                        vec![
                            ReadItem::entry(&root, 2, "zulu"),
                            ReadItem::entry(&root, 1, "alpha"),
                        ],
                    )
                    .with_status(&alpha, Ok(status(EntryKind::Directory, 0, 20, false)))
                    .with_status(&zulu, Ok(status(EntryKind::Directory, 0, 30, false)))
                    .with_directory_error(
                        &alpha,
                        Failure::kind(io::ErrorKind::PermissionDenied, "alpha denied"),
                    )
                    .with_directory_error(
                        &zulu,
                        Failure::kind(io::ErrorKind::NotFound, "zulu vanished"),
                    );
                let clock = CellClock::with_duration(Duration::from_millis(1));
                let mut config = config(&root, threads);
                config.scan.max_depth = Some(1);
                config.scan.error_policy = ErrorPolicy::Strict;
                config.render.reverse_sort = reverse;
                config.render.show_disk_usage = true;
                let diagnostic =
                    strict_diagnostic(run_batch(&config, &reader, &clock).unwrap_err());
                let expected_path = if reverse { &zulu } else { &alpha };
                assert_eq!(&diagnostic.path, expected_path);
            }
        }
    }
}
