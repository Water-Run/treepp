use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use super::model::{Diagnostic, EntryKind, TreeNode};
use super::reader::ScannedEntry;

fn raw_windows_path_units(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().collect()
}

fn normalized_windows_path_units(raw: &[u16]) -> Vec<u16> {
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

fn windows_unit_priority(unit: u16) -> (u8, u16) {
    match unit {
        value if value == u16::from(b'_') => (4, value),
        value if (u16::from(b'A')..=u16::from(b'Z')).contains(&value) => {
            (3, value + u16::from(b'a' - b'A'))
        }
        value if (u16::from(b'a')..=u16::from(b'z')).contains(&value) => (3, value),
        value if (u16::from(b'0')..=u16::from(b'9')).contains(&value) => (2, value),
        value if value <= 0x7f => (1, value),
        value => (5, value),
    }
}

fn compare_windows_os_names(a: &OsStr, b: &OsStr) -> std::cmp::Ordering {
    let raw_a: Vec<u16> = a.encode_wide().collect();
    let raw_b: Vec<u16> = b.encode_wide().collect();
    let folded = raw_a
        .iter()
        .copied()
        .map(windows_unit_priority)
        .cmp(raw_b.iter().copied().map(windows_unit_priority));
    folded.then_with(|| raw_a.cmp(&raw_b))
}

/// Sorts one already-classified entry group using lossless Windows names.
pub(super) fn sort_scanned_entries(entries: &mut [ScannedEntry], reverse: bool) {
    entries.sort_by(|a, b| {
        let order = compare_windows_os_names(&a.name, &b.name)
            .then_with(|| a.original_index.cmp(&b.original_index));
        if reverse { order.reverse() } else { order }
    });
}

/// Sorts diagnostics using the scanner's complete Windows path total order.
pub(super) fn sort_diagnostics(diagnostics: &mut [Diagnostic]) {
    diagnostics.sort_by_cached_key(|diagnostic| {
        let raw_path = raw_windows_path_units(&diagnostic.path);
        (
            normalized_windows_path_units(&raw_path),
            diagnostic.operation,
            diagnostic.kind,
            diagnostic.message.clone(),
            diagnostic.os_code,
            raw_path,
        )
    });
}

/// Returns the Windows-style sort priority for a character.
///
/// Priority groups (lower = earlier in sort order):
/// 1. ASCII punctuation (`.`, `-`, etc.)
/// 2. Digits (`0-9`)
/// 3. Letters (`A-Za-z`, case-insensitive)
/// 4. Underscore (`_`)
/// 5. Non-ASCII characters
#[inline]
pub(super) fn windows_char_priority(c: char) -> (u8, char) {
    match c {
        '_' => (4, '_'),
        'A'..='Z' => (3, c.to_ascii_lowercase()),
        'a'..='z' => (3, c),
        '0'..='9' => (2, c),
        _ if c.is_ascii() => (1, c),
        _ => (5, c),
    }
}

/// Compares two strings using Windows tree command sort order.
///
/// # Arguments
///
/// * `a` - First string to compare.
/// * `b` - Second string to compare.
///
/// # Returns
///
/// Ordering result following Windows tree command conventions.
pub(super) fn windows_compare_names(a: &str, b: &str) -> std::cmp::Ordering {
    let mut a_chars = a.chars();
    let mut b_chars = b.chars();

    loop {
        match (a_chars.next(), b_chars.next()) {
            (Some(ca), Some(cb)) => {
                let (pri_a, char_a) = windows_char_priority(ca);
                let (pri_b, char_b) = windows_char_priority(cb);

                match pri_a.cmp(&pri_b) {
                    std::cmp::Ordering::Equal => match char_a.cmp(&char_b) {
                        std::cmp::Ordering::Equal => continue,
                        other => return other,
                    },
                    other => return other,
                }
            }
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (None, None) => return std::cmp::Ordering::Equal,
        }
    }
}

/// Sorts tree nodes using Windows-style ordering.
///
/// Sorts recursively with files before directories, then by name using
/// Windows tree command conventions.
///
/// # Arguments
///
/// * `node` - Root node to sort (modified in place).
/// * `reverse` - Whether to reverse the sort order.
///
/// # Examples
///
/// ```
/// use std::path::PathBuf;
/// use treepp::scan::{TreeNode, EntryKind, EntryMetadata, sort_tree};
///
/// let mut root = TreeNode::new(
///     PathBuf::from("."),
///     EntryKind::Directory,
///     EntryMetadata::default(),
/// );
/// root.children.push(TreeNode::new(
///     PathBuf::from("zebra.txt"),
///     EntryKind::File,
///     EntryMetadata::default(),
/// ));
/// root.children.push(TreeNode::new(
///     PathBuf::from("alpha.txt"),
///     EntryKind::File,
///     EntryMetadata::default(),
/// ));
///
/// sort_tree(&mut root, false);
/// assert_eq!(root.children[0].name, "alpha.txt");
/// assert_eq!(root.children[1].name, "zebra.txt");
/// ```
pub fn sort_tree(node: &mut TreeNode, reverse: bool) {
    node.children.sort_by(|a, b| {
        let kind_order = match (a.kind, b.kind) {
            (EntryKind::Directory, EntryKind::File) => std::cmp::Ordering::Greater,
            (EntryKind::File, EntryKind::Directory) => std::cmp::Ordering::Less,
            _ => std::cmp::Ordering::Equal,
        };

        if kind_order != std::cmp::Ordering::Equal {
            return kind_order;
        }

        let cmp = windows_compare_names(&a.name, &b.name);

        if reverse { cmp.reverse() } else { cmp }
    });

    for child in &mut node.children {
        sort_tree(child, reverse);
    }
}
