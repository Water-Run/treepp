use std::ffi::OsStr;
use std::fs::Metadata;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::MetadataExt;

use glob::{MatchOptions, Pattern};

use crate::config::Config;
use crate::error::MatchError;

use super::model::EntryKind;

/// Common generated or cache directory names excluded by the opt-in preset.
const AUTO_EXCLUDE_NAMES: &[&str] = &[
    ".git",
    ".hg",
    ".idea",
    ".mypy_cache",
    ".next",
    ".node",
    ".nuxt",
    ".pytest_cache",
    ".ruff_cache",
    ".svn",
    ".venv",
    ".vscode",
    "__pycache__",
    "build",
    "dist",
    "node_modules",
    "target",
    "venv",
];

/// Checks if a file or directory has the Windows hidden attribute.
///
/// This checks the FILE_ATTRIBUTE_HIDDEN flag.
///
/// # Arguments
///
/// * `metadata` - The filesystem metadata to check.
///
/// # Returns
///
/// `true` if the entry has the hidden attribute set, `false` otherwise.
///
/// # Examples
///
/// ```no_run
/// use std::fs;
/// use treepp::scan::is_hidden;
///
/// let meta = fs::metadata("some_file.txt").unwrap();
/// let hidden = is_hidden(&meta);
/// ```
#[must_use]
pub fn is_hidden(metadata: &Metadata) -> bool {
    (metadata.file_attributes() & 0x2) != 0
}

/// Compiles a glob pattern string into a `Pattern`.
///
/// # Arguments
///
/// * `pattern` - The glob pattern string to compile.
///
/// # Returns
///
/// A compiled `Pattern` on success, or a `MatchError` if the pattern is invalid.
///
/// # Errors
///
/// Returns `MatchError::InvalidPattern` if the pattern syntax is invalid.
///
/// # Examples
///
/// ```
/// use treepp::scan::compile_pattern;
///
/// let pattern = compile_pattern("*.rs").unwrap();
/// assert!(pattern.matches("main.rs"));
/// assert!(!pattern.matches("main.txt"));
/// ```
pub fn compile_pattern(pattern: &str) -> Result<Pattern, MatchError> {
    Pattern::new(pattern).map_err(|e| MatchError::InvalidPattern {
        pattern: pattern.to_string(),
        reason: e.msg.to_string(),
    })
}

/// Compiled include and exclude pattern sets.
pub(super) struct CompiledRules {
    include_patterns: Vec<Pattern>,
    exclude_patterns: Vec<Pattern>,
    match_options: MatchOptions,
}

impl CompiledRules {
    /// Compiles matching rules from configuration.
    ///
    /// # Arguments
    ///
    /// * `config` - Configuration containing pattern strings.
    ///
    /// # Returns
    ///
    /// Compiled rules on success, or a `MatchError` if any pattern is invalid.
    pub(super) fn compile(config: &Config) -> Result<Self, MatchError> {
        let include_patterns = config
            .matching
            .include_patterns
            .iter()
            .map(|p| compile_pattern(p))
            .collect::<Result<Vec<_>, _>>()?;

        let exclude_patterns = config
            .matching
            .exclude_patterns
            .iter()
            .map(|p| compile_pattern(p))
            .collect::<Result<Vec<_>, _>>()?;

        // On Windows, file matching should be case-insensitive to match
        // the behavior of the native filesystem and tree command.
        let match_options = MatchOptions {
            case_sensitive: false,
            require_literal_separator: false,
            require_literal_leading_dot: false,
        };

        Ok(Self {
            include_patterns,
            exclude_patterns,
            match_options,
        })
    }

    /// Checks if a name should be included based on include patterns.
    ///
    /// Directories are always included. Files are included if no include
    /// patterns are specified, or if they match at least one pattern.
    pub(super) fn should_include(&self, name: &str, is_dir: bool) -> bool {
        if is_dir {
            return true;
        }
        if self.include_patterns.is_empty() {
            return true;
        }
        self.include_patterns
            .iter()
            .any(|p| p.matches_with(name, self.match_options))
    }

    /// Checks if a name should be excluded based on exclude patterns.
    pub(super) fn should_exclude(&self, name: &str) -> bool {
        if self.exclude_patterns.is_empty() {
            return false;
        }
        self.exclude_patterns
            .iter()
            .any(|p| p.matches_with(name, self.match_options))
    }
}

/// Immutable, granular filtering rules used by the shared directory kernel.
pub(super) struct DirectoryFilter {
    show_files: bool,
    collect_files_for_size: bool,
    show_hidden: bool,
    auto_exclude: bool,
    rules: CompiledRules,
}

impl DirectoryFilter {
    /// Compiles all glob rules once and copies the filtering switches.
    pub(super) fn compile(config: &Config) -> Result<Self, MatchError> {
        Ok(Self {
            show_files: config.scan.show_files,
            collect_files_for_size: config.render.show_disk_usage,
            show_hidden: config.scan.show_hidden,
            auto_exclude: config.scan.auto_exclude,
            rules: CompiledRules::compile(config)?,
        })
    }

    /// Returns whether a Windows hidden attribute excludes this entry.
    pub(super) const fn hidden(&self, windows_attributes: u32) -> bool {
        !self.show_hidden && windows_attributes & 0x2 != 0
    }

    /// Returns whether the built-in directory-only exclusion applies.
    pub(super) fn auto_excluded(&self, name: &OsStr, kind: EntryKind) -> bool {
        self.auto_exclude
            && kind == EntryKind::Directory
            && AUTO_EXCLUDE_NAMES
                .iter()
                .any(|excluded| os_str_eq_ascii_case_insensitive(name, excluded))
    }

    /// Returns whether an explicit exclude glob matches this name.
    pub(super) fn explicitly_excluded(&self, name: &OsStr) -> bool {
        !self.rules.exclude_patterns.is_empty()
            && self.rules.should_exclude(&name.to_string_lossy())
    }

    /// Returns whether a file passes the include-glob set.
    pub(super) fn included_file(&self, name: &OsStr, kind: EntryKind) -> bool {
        kind == EntryKind::Directory
            || self.rules.include_patterns.is_empty()
            || self.rules.should_include(&name.to_string_lossy(), false)
    }

    /// Returns whether an ordinary file participates in this scan.
    pub(super) fn file_visible(&self, kind: EntryKind) -> bool {
        kind == EntryKind::Directory || self.show_files || self.collect_files_for_size
    }
}

fn os_str_eq_ascii_case_insensitive(name: &OsStr, expected: &str) -> bool {
    let mut units = name.encode_wide();
    for expected_byte in expected.bytes() {
        let Some(actual) = units.next() else {
            return false;
        };
        if actual > 0x7f || !(actual as u8).eq_ignore_ascii_case(&expected_byte) {
            return false;
        }
    }
    units.next().is_none()
}
