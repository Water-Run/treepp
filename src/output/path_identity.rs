use crate::error::OutputError;
use same_file::Handle;
use std::collections::HashMap;
use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct PathKey(Vec<u16>);

impl PathKey {
    fn from_path(path: &Path) -> io::Result<Self> {
        let absolute = absolute_lexical(path)?;
        Ok(Self::from_absolute_path(&absolute))
    }

    fn from_absolute_path(path: &Path) -> Self {
        use std::path::Prefix;

        const SEPARATOR: u16 = b'\\' as u16;

        fn push_folded(units: &mut Vec<u16>, value: &std::ffi::OsStr) {
            use std::os::windows::ffi::OsStrExt;

            units.extend(value.encode_wide().map(fold_ascii_unit));
        }

        fn push_separator(units: &mut Vec<u16>) {
            if units.last().copied() != Some(SEPARATOR) {
                units.push(SEPARATOR);
            }
        }

        let mut units = Vec::new();
        for component in path.components() {
            match component {
                Component::Prefix(prefix) => match prefix.kind() {
                    Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => {
                        units.push(fold_ascii_unit(u16::from(drive)));
                        units.push(u16::from(b':'));
                    }
                    Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => {
                        units.extend([SEPARATOR, SEPARATOR]);
                        push_folded(&mut units, server);
                        push_separator(&mut units);
                        push_folded(&mut units, share);
                    }
                    Prefix::Verbatim(value) => {
                        units.extend(r"\\?\".encode_utf16().map(fold_ascii_unit));
                        push_folded(&mut units, value);
                    }
                    Prefix::DeviceNS(value) => {
                        units.extend(r"\\.\".encode_utf16().map(fold_ascii_unit));
                        push_folded(&mut units, value);
                    }
                },
                Component::RootDir => push_separator(&mut units),
                Component::CurDir => {}
                Component::ParentDir => {
                    push_separator(&mut units);
                    units.extend([u16::from(b'.'), u16::from(b'.')]);
                }
                Component::Normal(value) => {
                    push_separator(&mut units);
                    push_folded(&mut units, value);
                }
            }
        }

        Self(units)
    }
}

fn fold_ascii_unit(unit: u16) -> u16 {
    if unit >= u16::from(b'A') && unit <= u16::from(b'Z') {
        unit + u16::from(b'a' - b'A')
    } else {
        unit
    }
}

/// Filesystem-safe identity for an output path.
///
/// Existing objects retain an operating-system handle. Future paths use
/// lexical and nearest-existing-ancestor keys until an object exists.
pub(crate) struct PathIdentity {
    lexical_key: PathKey,
    canonical_key: Option<PathKey>,
    handle: Option<Arc<Handle>>,
}

impl fmt::Debug for PathIdentity {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PathIdentity")
            .field("lexical_key", &self.lexical_key)
            .field("canonical_key", &self.canonical_key)
            .field("has_handle", &self.handle.is_some())
            .finish()
    }
}

impl PathIdentity {
    pub(crate) fn capture(path: &Path) -> io::Result<Self> {
        let lexical_path = absolute_lexical(path)?;
        let lexical_key = PathKey::from_absolute_path(&lexical_path);

        match fs::metadata(&lexical_path) {
            Ok(_) => {
                let canonical_path = fs::canonicalize(&lexical_path)?;
                let canonical_key = Some(PathKey::from_path(&canonical_path)?);
                let handle = Some(Arc::new(Handle::from_path(&lexical_path)?));
                Ok(Self {
                    lexical_key,
                    canonical_key,
                    handle,
                })
            }
            Err(error) if is_missing_path_error(&error) => {
                let canonical_key = nearest_existing_canonical_path(&lexical_path)?
                    .map(|path| PathKey::from_absolute_path(&path));
                Ok(Self {
                    lexical_key,
                    canonical_key,
                    handle: None,
                })
            }
            Err(error) => Err(error),
        }
    }

    pub(crate) fn matches(&self, candidate: &Path) -> io::Result<bool> {
        let candidate = Self::capture(candidate)?;

        Ok(self.matches_identity(&candidate))
    }

    fn from_resolved_snapshot(requested_path: &Path, resolved_path: &Path) -> io::Result<Self> {
        let requested_path = absolute_lexical(requested_path)?;
        let resolved_path = absolute_lexical(resolved_path)?;
        Ok(Self {
            lexical_key: PathKey::from_absolute_path(&requested_path),
            canonical_key: Some(PathKey::from_absolute_path(&resolved_path)),
            handle: None,
        })
    }

    fn matches_identity(&self, candidate: &Self) -> bool {
        if let (Some(expected), Some(actual)) = (&self.handle, &candidate.handle) {
            return expected == actual;
        }

        self.lexical_key == candidate.lexical_key
            || keys_match(&self.canonical_key, &candidate.canonical_key)
            || candidate
                .canonical_key
                .as_ref()
                .is_some_and(|key| key == &self.lexical_key)
            || self
                .canonical_key
                .as_ref()
                .is_some_and(|key| key == &candidate.lexical_key)
    }

    fn parent_keys(&self) -> Vec<ParentKey> {
        let mut keys = Vec::with_capacity(3);

        if let Some(handle) = &self.handle {
            keys.push(ParentKey::Handle(Arc::clone(handle)));
        }

        keys.push(ParentKey::Path(self.lexical_key.clone()));

        if let Some(canonical_key) = &self.canonical_key {
            let key = ParentKey::Path(canonical_key.clone());
            if !keys.contains(&key) {
                keys.push(key);
            }
        }

        keys
    }
}

fn keys_match(left: &Option<PathKey>, right: &Option<PathKey>) -> bool {
    matches!((left, right), (Some(left), Some(right)) if left == right)
}

/// A requested output target and the concrete object that should be replaced.
#[derive(Debug)]
pub(crate) struct ResolvedOutputTarget {
    pub(crate) requested_path: PathBuf,
    pub(crate) requested_identity: PathIdentity,
    pub(crate) resolved_path: PathBuf,
    pub(crate) resolved_identity: PathIdentity,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
enum ParentKey {
    Path(PathKey),
    Handle(Arc<Handle>),
}

/// Exact output paths that a directory scan must omit.
///
/// Exclusions are grouped by the filesystem identity of their parent directory.
/// Entry identity work is therefore performed only while scanning a parent that
/// contains a requested, resolved, or temporary output path.
#[derive(Debug, Default)]
pub struct ScanExclusions {
    parent_index: HashMap<ParentKey, usize>,
    buckets: Vec<Vec<PathIdentity>>,
}

impl ScanExclusions {
    pub(crate) fn empty() -> Self {
        Self::default()
    }

    pub(crate) fn new(target: ResolvedOutputTarget, temporary_path: &Path) -> io::Result<Self> {
        let temporary_path = absolute_lexical(temporary_path)?;
        let temporary_identity = PathIdentity::capture(&temporary_path)?;
        let ResolvedOutputTarget {
            requested_path,
            requested_identity,
            resolved_path,
            resolved_identity,
        } = target;
        let mut exclusions = Self::empty();

        exclusions.insert(&requested_path, requested_identity)?;
        exclusions.insert(&resolved_path, resolved_identity)?;
        exclusions.insert(&temporary_path, temporary_identity)?;

        Ok(exclusions)
    }

    /// Returns whether `entry` is one of the exact output paths under `parent`.
    ///
    /// # Errors
    ///
    /// Returns an I/O error when the matching parent or entry identity cannot be
    /// inspected.
    pub fn contains(&self, parent: &Path, entry: &Path) -> io::Result<bool> {
        self.contains_with_entry_capture(parent, entry, PathIdentity::capture)
    }

    fn insert(&mut self, path: &Path, identity: PathIdentity) -> io::Result<()> {
        let parent = path.parent().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("output path has no parent: {}", path.display()),
            )
        })?;
        let parent_keys = PathIdentity::capture(parent)?.parent_keys();
        let bucket_index = parent_keys
            .iter()
            .find_map(|key| self.parent_index.get(key).copied())
            .unwrap_or_else(|| {
                self.buckets.push(Vec::new());
                self.buckets.len() - 1
            });

        for key in parent_keys {
            self.parent_index.insert(key, bucket_index);
        }
        self.buckets[bucket_index].push(identity);

        Ok(())
    }

    fn contains_with_entry_capture<F>(
        &self,
        parent: &Path,
        entry: &Path,
        capture_entry: F,
    ) -> io::Result<bool>
    where
        F: FnOnce(&Path) -> io::Result<PathIdentity>,
    {
        if self.parent_index.is_empty() {
            return Ok(false);
        }

        let parent = PathIdentity::capture(parent)?;
        let Some(bucket_index) = parent
            .parent_keys()
            .iter()
            .find_map(|key| self.parent_index.get(key).copied())
        else {
            return Ok(false);
        };

        let entry = capture_entry(entry)?;
        Ok(self.buckets[bucket_index]
            .iter()
            .any(|identity| identity.matches_identity(&entry)))
    }
}

pub(crate) fn resolve_output_target(path: &Path) -> Result<ResolvedOutputTarget, OutputError> {
    resolve_output_target_with_canonicalizer(path, |path| fs::canonicalize(path))
}

pub(crate) fn resolve_output_target_with_canonicalizer<F>(
    path: &Path,
    canonicalize_symlink: F,
) -> Result<ResolvedOutputTarget, OutputError>
where
    F: FnOnce(&Path) -> io::Result<PathBuf>,
{
    let requested_path = absolute_lexical(path).map_err(|error| {
        invalid_output_path(
            path.to_path_buf(),
            format!("failed to make path absolute: {error}"),
        )
    })?;

    let (resolved_path, requested_is_symlink) = match fs::symlink_metadata(&requested_path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            match canonicalize_symlink(&requested_path) {
                Ok(path) => (
                    absolute_lexical(&path).map_err(|error| {
                        invalid_output_path(
                            requested_path.clone(),
                            format!("failed to normalize symbolic link target: {error}"),
                        )
                    })?,
                    true,
                ),
                Err(error) if is_missing_path_error(&error) => {
                    return Err(invalid_output_path(
                        requested_path,
                        "dangling symbolic link has no output target".to_string(),
                    ));
                }
                Err(error) => {
                    return Err(invalid_output_path(
                        requested_path,
                        format!("failed to resolve symbolic link target: {error}"),
                    ));
                }
            }
        }
        Ok(_) => (requested_path.clone(), false),
        Err(error) if is_missing_path_error(&error) => (requested_path.clone(), false),
        Err(error) => {
            return Err(invalid_output_path(
                requested_path,
                format!("failed to inspect output target: {error}"),
            ));
        }
    };

    let resolved_identity = PathIdentity::capture(&resolved_path).map_err(|error| {
        invalid_output_path(
            resolved_path.clone(),
            format!("failed to capture resolved path identity: {error}"),
        )
    })?;
    let requested_identity = if requested_is_symlink {
        PathIdentity::from_resolved_snapshot(&requested_path, &resolved_path)
    } else {
        PathIdentity::capture(&requested_path)
    }
    .map_err(|error| {
        invalid_output_path(
            requested_path.clone(),
            format!("failed to capture requested path identity: {error}"),
        )
    })?;

    Ok(ResolvedOutputTarget {
        requested_path,
        requested_identity,
        resolved_path,
        resolved_identity,
    })
}

fn invalid_output_path(path: PathBuf, reason: String) -> OutputError {
    OutputError::InvalidOutputPath { path, reason }
}

fn nearest_existing_canonical_path(path: &Path) -> io::Result<Option<PathBuf>> {
    let mut ancestor = path.to_path_buf();
    let mut remainder: Vec<OsString> = Vec::new();

    loop {
        match fs::canonicalize(&ancestor) {
            Ok(mut canonical) => {
                for component in remainder.iter().rev() {
                    canonical.push(component);
                }
                return Ok(Some(absolute_lexical(&canonical)?));
            }
            Err(error) if is_missing_path_error(&error) => {
                let Some(component) = ancestor.file_name().map(ToOwned::to_owned) else {
                    return Ok(None);
                };
                remainder.push(component);
                if !ancestor.pop() {
                    return Ok(None);
                }
            }
            Err(error) => return Err(error),
        }
    }
}

fn is_missing_path_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

fn absolute_lexical(path: &Path) -> io::Result<PathBuf> {
    let absolute = std::path::absolute(path)?;
    Ok(fold_lexically(&absolute))
}

fn fold_lexically(path: &Path) -> PathBuf {
    let mut folded = PathBuf::new();

    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                folded.push(component.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(folded.components().next_back(), Some(Component::Normal(_))) {
                    folded.pop();
                }
            }
        }
    }

    folded
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::OutputError;
    use std::cell::Cell;
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};

    fn exclusions_for(final_path: &Path, temporary_path: &Path) -> ScanExclusions {
        let target = resolve_output_target(final_path).unwrap();
        ScanExclusions::new(target, temporary_path).unwrap()
    }

    #[test]
    fn empty_exclusions_do_not_touch_the_filesystem() {
        let exclusions = ScanExclusions::default();

        assert!(
            !exclusions
                .contains(Path::new("\0invalid-parent"), Path::new("\0invalid-entry"))
                .unwrap()
        );
    }

    #[test]
    fn existing_path_matches_itself() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("report.txt");
        fs::write(&file, b"report").unwrap();

        let identity = PathIdentity::capture(&file).unwrap();

        assert!(identity.matches(&file).unwrap());
    }

    #[test]
    fn existing_identity_does_not_match_a_replacement_at_the_same_path() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("report.txt");
        fs::write(&file, b"first object").unwrap();
        let identity = PathIdentity::capture(&file).unwrap();

        fs::remove_file(&file).unwrap();
        fs::write(&file, b"replacement object").unwrap();

        assert!(!identity.matches(&file).unwrap());
    }

    #[test]
    fn dot_and_dot_dot_segments_share_a_lexical_identity() {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("data");
        fs::create_dir(&data).unwrap();
        let file = data.join("report.txt");
        fs::write(&file, b"report").unwrap();
        let alias = data.join(".").join("nested").join("..").join("report.txt");

        let identity = PathIdentity::capture(&alias).unwrap();

        assert!(identity.matches(&file).unwrap());
    }

    #[test]
    fn lexical_helpers_fold_relative_dot_segments_without_filesystem_handles() {
        let input = Path::new("path-key-review")
            .join("child")
            .join("..")
            .join(".")
            .join("result.txt");
        let relative_expected = PathBuf::from("path-key-review").join("result.txt");
        let absolute_expected = std::path::absolute(&relative_expected).unwrap();

        assert_eq!(fold_lexically(&input), relative_expected);
        assert_eq!(absolute_lexical(&input).unwrap(), absolute_expected);
        assert_eq!(
            PathKey::from_path(&input).unwrap(),
            PathKey::from_absolute_path(&absolute_expected)
        );
    }

    #[test]
    fn future_target_does_not_match_siblings_or_same_prefix_names() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("future.json");
        let identity = PathIdentity::capture(&target).unwrap();

        assert!(identity.matches(&target).unwrap());
        assert!(!identity.matches(&temp.path().join("sibling.json")).unwrap());
        assert!(
            !identity
                .matches(&temp.path().join("future.json.tmp"))
                .unwrap()
        );
    }

    #[test]
    fn nonexistent_path_uses_the_nearest_existing_ancestor() {
        let temp = tempfile::tempdir().unwrap();
        let existing = temp.path().join("existing");
        fs::create_dir(&existing).unwrap();
        let target = existing.join("future").join("nested").join("tree.json");
        let expected = fs::canonicalize(&existing)
            .unwrap()
            .join("future")
            .join("nested")
            .join("tree.json");

        let identity = PathIdentity::capture(&target).unwrap();

        assert_eq!(
            identity.canonical_key,
            Some(PathKey::from_path(&expected).unwrap())
        );
        assert!(identity.handle.is_none());
    }

    #[test]
    fn existing_hard_link_aliases_share_identity() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("report.txt");
        let alias = temp.path().join("alias.txt");
        fs::write(&file, b"report").unwrap();
        fs::hard_link(&file, &alias).unwrap();

        let identity = PathIdentity::capture(&file).unwrap();

        assert!(identity.matches(&alias).unwrap());
    }

    #[test]
    fn resolver_preserves_an_existing_ordinary_target() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("report.txt");
        fs::write(&file, b"report").unwrap();

        let target = resolve_output_target(&file).unwrap();

        assert_eq!(target.requested_path, absolute_lexical(&file).unwrap());
        assert_eq!(target.resolved_path, target.requested_path);
        assert!(target.requested_identity.matches(&file).unwrap());
        assert!(target.resolved_identity.matches(&file).unwrap());
    }

    #[test]
    fn resolver_preserves_an_ordinary_nonexistent_target() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("future.txt");

        let target = resolve_output_target(&file).unwrap();

        assert_eq!(target.requested_path, absolute_lexical(&file).unwrap());
        assert_eq!(target.resolved_path, target.requested_path);
        assert!(target.requested_identity.matches(&file).unwrap());
        assert!(target.resolved_identity.matches(&file).unwrap());
    }

    #[test]
    fn resolver_follows_an_existing_file_symlink() {
        let temp = tempfile::tempdir().unwrap();
        let real = temp.path().join("real.txt");
        let link = temp.path().join("output.txt");
        fs::write(&real, b"report").unwrap();
        if !create_file_symlink_or_skip(&real, &link) {
            return;
        }

        let identity = PathIdentity::capture(&link).unwrap();
        let canonical_target = absolute_lexical(&fs::canonicalize(&real).unwrap()).unwrap();

        assert_eq!(
            identity.canonical_key,
            Some(PathKey::from_absolute_path(&canonical_target))
        );

        let target = resolve_output_target(&link).unwrap();

        assert_eq!(target.requested_path, absolute_lexical(&link).unwrap());
        assert_eq!(target.resolved_path, canonical_target);
        assert!(target.requested_identity.matches(&real).unwrap());
        assert!(target.resolved_identity.matches(&link).unwrap());
    }

    #[test]
    fn resolver_rejects_a_dangling_file_symlink_as_an_output_path_error() {
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("missing.txt");
        let link = temp.path().join("output.txt");
        if !create_file_symlink_or_skip(&missing, &link) {
            return;
        }

        let error = resolve_output_target(&link).unwrap_err();

        match error {
            OutputError::InvalidOutputPath { path, reason } => {
                assert_eq!(path, absolute_lexical(&link).unwrap());
                assert!(reason.contains("dangling symbolic link"), "{reason}");
            }
            other => panic!("expected InvalidOutputPath, got {other:?}"),
        }
    }

    #[test]
    fn scan_exclusions_match_requested_resolved_and_temporary_paths_exactly() {
        let temp = tempfile::tempdir().unwrap();
        let requested_parent = temp.path().join("requested");
        let resolved_parent = temp.path().join("resolved");
        fs::create_dir(&requested_parent).unwrap();
        fs::create_dir(&resolved_parent).unwrap();
        let resolved = resolved_parent.join("report.json");
        let requested = requested_parent.join("report.json");
        let temporary = resolved_parent.join(".report.json.temporary");
        fs::write(&resolved, b"old report").unwrap();
        fs::write(&temporary, b"new report").unwrap();
        if !create_file_symlink_or_skip(&resolved, &requested) {
            return;
        }

        let exclusions = exclusions_for(&requested, &temporary);

        assert!(exclusions.contains(&requested_parent, &requested).unwrap());
        assert!(exclusions.contains(&resolved_parent, &resolved).unwrap());
        assert!(exclusions.contains(&resolved_parent, &temporary).unwrap());
        assert!(
            !exclusions
                .contains(
                    &resolved_parent,
                    &resolved_parent.join(".report.json.temporary-user")
                )
                .unwrap()
        );
    }

    #[test]
    fn scan_exclusions_treat_first_and_repeated_output_runs_identically() {
        let temp = tempfile::tempdir().unwrap();
        let final_path = temp.path().join("report.json");
        let temporary = temp.path().join(".report.json.temporary");
        fs::write(&temporary, b"new report").unwrap();

        let first_run = exclusions_for(&final_path, &temporary);
        assert!(first_run.contains(temp.path(), &final_path).unwrap());
        assert!(first_run.contains(temp.path(), &temporary).unwrap());

        fs::write(&final_path, b"old report").unwrap();
        let repeated_run = exclusions_for(&final_path, &temporary);
        assert!(repeated_run.contains(temp.path(), &final_path).unwrap());
        assert!(repeated_run.contains(temp.path(), &temporary).unwrap());
    }

    #[test]
    fn scan_exclusions_match_an_existing_hard_link_alias() {
        let temp = tempfile::tempdir().unwrap();
        let final_path = temp.path().join("report.json");
        let alias = temp.path().join("report-alias.json");
        let temporary = temp.path().join(".report.json.temporary");
        fs::write(&final_path, b"old report").unwrap();
        fs::hard_link(&final_path, &alias).unwrap();
        fs::write(&temporary, b"new report").unwrap();
        let exclusions = exclusions_for(&final_path, &temporary);

        assert!(exclusions.contains(temp.path(), &alias).unwrap());
        assert!(
            !exclusions
                .contains(temp.path(), &temp.path().join("report.json.user"))
                .unwrap()
        );
    }

    #[test]
    fn unrelated_parent_performs_zero_entry_identity_work() {
        let temp = tempfile::tempdir().unwrap();
        let output_parent = temp.path().join("output");
        let unrelated_parent = temp.path().join("unrelated");
        fs::create_dir(&output_parent).unwrap();
        fs::create_dir(&unrelated_parent).unwrap();
        let final_path = output_parent.join("report.json");
        let temporary = output_parent.join(".report.json.temporary");
        fs::write(&temporary, b"new report").unwrap();
        let exclusions = exclusions_for(&final_path, &temporary);
        let entry_identity_work = Cell::new(0);

        let excluded = exclusions
            .contains_with_entry_capture(
                &unrelated_parent,
                &unrelated_parent.join("report.json"),
                |entry| {
                    entry_identity_work.set(entry_identity_work.get() + 1);
                    PathIdentity::capture(entry)
                },
            )
            .unwrap();

        assert!(!excluded);
        assert_eq!(entry_identity_work.get(), 0);
    }

    #[test]
    fn matching_parent_captures_entry_identity_once() {
        let temp = tempfile::tempdir().unwrap();
        let final_path = temp.path().join("report.json");
        let temporary = temp.path().join(".report.json.temporary");
        fs::write(&temporary, b"new report").unwrap();
        let exclusions = exclusions_for(&final_path, &temporary);
        let entry_identity_work = Cell::new(0);

        let excluded = exclusions
            .contains_with_entry_capture(temp.path(), &temporary, |entry| {
                entry_identity_work.set(entry_identity_work.get() + 1);
                PathIdentity::capture(entry)
            })
            .unwrap();

        assert!(excluded);
        assert_eq!(entry_identity_work.get(), 1);
    }

    fn create_file_symlink_or_skip(target: &Path, link: &Path) -> bool {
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

    mod windows {
        use super::*;
        use std::process::Command;

        #[test]
        fn path_key_ascii_folds_names_but_preserves_unicode_code_units() {
            let mixed = PathKey::from_path(Path::new(r"C:\Reports\SUMMARY.Txt")).unwrap();
            let folded = PathKey::from_path(Path::new(r"c:\reports\summary.txt")).unwrap();
            let unicode = PathKey::from_path(Path::new(r"C:\Résumé\报告.txt")).unwrap();
            let changed_unicode = PathKey::from_path(Path::new(r"C:\RÉsumé\报告.txt")).unwrap();

            assert_eq!(mixed, folded);
            assert_ne!(unicode, changed_unicode);
        }

        #[test]
        fn path_key_normalizes_unc_syntax_and_ascii_case() {
            let backslashes =
                PathKey::from_path(Path::new(r"\\SERVER\Share\Folder\Report.txt")).unwrap();
            let slashes =
                PathKey::from_path(Path::new(r"//server/share/folder/report.txt")).unwrap();

            assert_eq!(backslashes, slashes);
            assert_ne!(
                backslashes,
                PathKey::from_path(Path::new(r"\\server\share-two\folder\report.txt")).unwrap()
            );
        }

        #[test]
        fn path_key_handles_mapped_drive_syntax() {
            assert_eq!(
                PathKey::from_path(Path::new(r"Z:\Folder\Report.txt")).unwrap(),
                PathKey::from_path(Path::new(r"z:/folder/report.TXT")).unwrap()
            );
        }

        #[test]
        fn path_key_normalizes_verbatim_drive_prefixes() {
            assert_eq!(
                PathKey::from_path(Path::new(r"\\?\C:\Folder\Report.txt")).unwrap(),
                PathKey::from_path(Path::new(r"c:\folder\report.txt")).unwrap()
            );
        }

        #[test]
        fn path_key_normalizes_verbatim_unc_prefixes() {
            assert_eq!(
                PathKey::from_path(Path::new(r"\\?\UNC\Server\Share\Folder\Report.txt")).unwrap(),
                PathKey::from_path(Path::new(r"\\server\share\folder\report.txt")).unwrap()
            );
        }

        #[test]
        fn lexical_helpers_clamp_parent_segments_at_a_drive_root() {
            let input = Path::new(r"C:\..\x");
            let expected = Path::new(r"C:\x");

            assert_eq!(fold_lexically(input), expected);
            assert_eq!(absolute_lexical(input).unwrap(), expected);
            assert_eq!(
                PathKey::from_path(input).unwrap(),
                PathKey::from_absolute_path(expected)
            );
        }

        #[test]
        fn lexical_helpers_clamp_parent_segments_at_an_unc_share_root() {
            let input = Path::new(r"\\server\share\..\x");
            let expected = Path::new(r"\\server\share\x");

            assert_eq!(fold_lexically(input), expected);
            assert_eq!(absolute_lexical(input).unwrap(), expected);
            assert_eq!(
                PathKey::from_path(input).unwrap(),
                PathKey::from_absolute_path(expected)
            );
        }

        #[test]
        fn existing_windows_path_matches_mixed_ascii_case() {
            let temp = tempfile::tempdir().unwrap();
            let file = temp.path().join("Report.TXT");
            fs::write(&file, b"report").unwrap();
            let lower = temp.path().join("report.txt");

            let identity = PathIdentity::capture(&file).unwrap();

            assert!(identity.matches(&lower).unwrap());
        }

        #[test]
        fn scan_exclusions_match_existing_paths_through_mixed_ascii_case() {
            let temp = tempfile::tempdir().unwrap();
            let final_path = temp.path().join("Report.JSON");
            let temporary = temp.path().join(".Report.JSON.temporary");
            fs::write(&final_path, b"old report").unwrap();
            fs::write(&temporary, b"new report").unwrap();
            let exclusions = exclusions_for(&final_path, &temporary);

            assert!(
                exclusions
                    .contains(temp.path(), &temp.path().join("report.json"))
                    .unwrap()
            );
            assert!(
                exclusions
                    .contains(temp.path(), &temp.path().join(".report.json.TEMPORARY"))
                    .unwrap()
            );
        }

        #[test]
        fn existing_windows_path_matches_through_a_subst_drive() {
            let temp = tempfile::tempdir().unwrap();
            let file = temp.path().join("Report.txt");
            fs::write(&file, b"report").unwrap();
            let subst = SubstGuard::create(temp.path()).unwrap();
            let mapped_file = subst.root().join("report.TXT");

            let identity = PathIdentity::capture(&file).unwrap();

            assert!(identity.matches(&mapped_file).unwrap());
        }

        struct SubstGuard {
            drive: String,
        }

        impl SubstGuard {
            fn create(target: &Path) -> io::Result<Self> {
                let mut failures = Vec::new();
                for letter in (b'D'..=b'Z').rev() {
                    let drive = format!("{}:", char::from(letter));
                    if Path::new(&format!(r"{drive}\")).exists() {
                        continue;
                    }
                    let output = Command::new("subst").arg(&drive).arg(target).output()?;
                    if output.status.success() {
                        return Ok(Self { drive });
                    }
                    failures.push(format!(
                        "{drive}: {}",
                        String::from_utf8_lossy(&output.stderr).trim()
                    ));
                }

                Err(io::Error::other(format!(
                    "unable to allocate a temporary subst drive: {}",
                    failures.join("; ")
                )))
            }

            fn root(&self) -> PathBuf {
                PathBuf::from(format!(r"{}\", self.drive))
            }
        }

        impl Drop for SubstGuard {
            fn drop(&mut self) {
                let _ = Command::new("subst").arg(&self.drive).arg("/D").status();
            }
        }
    }
}
