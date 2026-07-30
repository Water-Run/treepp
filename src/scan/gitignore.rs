use std::path::Path;
use std::str::Utf8Error;
use std::sync::Arc;

use ignore::gitignore::{Gitignore, GitignoreBuilder};

pub(crate) type GitignoreBuildFn = fn(&GitignoreBuilder) -> Result<Gitignore, ignore::Error>;

pub(crate) fn build_gitignore(builder: &GitignoreBuilder) -> Result<Gitignore, ignore::Error> {
    builder.build()
}

/// A chain of gitignore rules supporting inheritance.
///
/// Allows child directories to inherit and extend parent rules.
#[derive(Clone, Debug, Default)]
pub(super) struct GitignoreChain {
    pub(super) rules: Vec<Arc<Gitignore>>,
}

impl GitignoreChain {
    /// Creates an empty rule chain.
    pub(super) fn new() -> Self {
        Self { rules: Vec::new() }
    }

    /// Creates a new chain with an additional rule appended.
    pub(super) fn with_child(&self, gitignore: Arc<Gitignore>) -> Self {
        let mut new_chain = self.clone();
        new_chain.rules.push(gitignore);
        new_chain
    }

    /// Checks if a path is ignored by any rule in the chain.
    ///
    /// Checks from most specific (deepest) to least specific, respecting
    /// whitelist rules.
    pub(super) fn is_ignored(&self, path: &Path, is_dir: bool) -> bool {
        for gi in self.rules.iter().rev() {
            let matched = gi.matched(path, is_dir);
            if matched.is_ignore() {
                return true;
            }
            if matched.is_whitelist() {
                return false;
            }
        }
        false
    }
}

/// Result of parsing and finalizing one immutable local `.gitignore`.
pub(super) struct ParsedGitignore {
    pub(super) matcher: Option<Arc<Gitignore>>,
    pub(super) rule_errors: Vec<GitignoreRuleError>,
    pub(super) build_error: Option<String>,
}

/// One malformed source rule with its numeric source position.
pub(super) struct GitignoreRuleError {
    pub(super) line: u64,
    pub(super) message: String,
}

/// Strictly decodes and builds one local matcher without shared mutable state.
pub(super) fn build_gitignore_with<F>(
    root: &Path,
    gitignore_path: &Path,
    bytes: &[u8],
    finalize: F,
) -> Result<ParsedGitignore, Utf8Error>
where
    F: FnOnce(&GitignoreBuilder) -> Result<Gitignore, ignore::Error>,
{
    let source = std::str::from_utf8(bytes)?;
    let mut builder = GitignoreBuilder::new(root);
    let mut rule_errors = Vec::new();

    for (index, source_line) in source.lines().enumerate() {
        let line_number = (index + 1) as u64;
        let line = if index == 0 {
            source_line.strip_prefix('\u{feff}').unwrap_or(source_line)
        } else {
            source_line
        };
        if let Err(error) = builder.add_line(Some(gitignore_path.to_path_buf()), line) {
            rule_errors.push(GitignoreRuleError {
                line: line_number,
                message: error.to_string(),
            });
        }
    }

    let (matcher, build_error) = match finalize(&builder) {
        Ok(matcher) => (Some(Arc::new(matcher)), None),
        Err(error) => (None, Some(error.to_string())),
    };

    Ok(ParsedGitignore {
        matcher,
        rule_errors,
        build_error,
    })
}
