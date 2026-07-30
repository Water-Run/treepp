//! Command-line argument parsing module.
//!
//! This module implements the argument parsing functionality for the `tree++` command-line tool,
//! supporting three argument styles that can be mixed freely:
//!
//! - Windows CMD style (`/F`), case-insensitive
//! - Short option style (`-f`), case-sensitive
//! - GNU long argument style (`--files`), case-sensitive
//!
//! After parsing, a [`Config`](crate::config::Config) struct is produced for use by subsequent
//! scan, match, render, and output modules.
//!
//! # Examples
//!
//! ```no_run
//! use treepp::cli::{CliParser, ParseResult};
//!
//! let args = vec!["D:\\project".to_string(), "/F".to_string(), "--ascii".to_string()];
//! let parser = CliParser::new(args);
//! match parser.parse() {
//!     Ok(ParseResult::Config(config)) => println!("{:?}", config),
//!     Ok(ParseResult::Help) => println!("Show help"),
//!     Ok(ParseResult::Version) => println!("Show version"),
//!     Err(e) => eprintln!("Error: {}", e),
//! }
//! ```
//!
//! File: src/cli.rs
//! Author: WaterRun
//! Date: 2026-06-03

#![forbid(unsafe_code)]

use std::collections::HashSet;
use std::env;
use std::ffi::{OsStr, OsString};
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::OnceLock;

use std::os::windows::ffi::{OsStrExt as WindowsOsStrExt, OsStringExt as WindowsOsStringExt};

use crate::config::{CharsetMode, Config, ErrorPolicy, OutputFormat, PathMode};
pub(crate) use crate::error::CliError;

// ============================================================================
// Parse Result
// ============================================================================

/// Result of command-line parsing.
///
/// Represents the three possible outcomes after parsing command-line arguments.
///
/// # Variants
///
/// * `Config` - Normal configuration, scanning should be executed
/// * `Help` - User requested help information display
/// * `Version` - User requested version information display
///
/// # Examples
///
/// ```no_run
/// use treepp::cli::{CliParser, ParseResult};
///
/// let parser = CliParser::new(vec!["--help".to_string()]);
/// match parser.parse() {
///     Ok(ParseResult::Help) => println!("Show help"),
///     Ok(ParseResult::Version) => println!("Show version"),
///     Ok(ParseResult::Config(c)) => println!("Config: {:?}", c),
///     Err(e) => eprintln!("Error: {}", e),
/// }
/// ```
#[derive(Debug)]
pub enum ParseResult {
    /// Normal configuration, scanning should be executed.
    Config(Config),
    /// User requested help information display.
    Help,
    /// User requested version information display.
    Version,
}

// ============================================================================
// Argument Definition Types
// ============================================================================

/// Argument type classification.
///
/// Determines whether an argument is a simple flag or requires a value.
///
/// # Variants
///
/// * `Flag` - Boolean flag that takes no value
/// * `Value` - Argument that requires a following value
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArgKind {
    /// Boolean flag that takes no value.
    Flag,
    /// Argument that requires a following value.
    Value,
}

/// Definition of a command-line argument.
///
/// Contains all patterns that can match this argument across the three supported styles.
///
/// # Fields
///
/// * `canonical` - Canonical name used for duplicate detection and error messages
/// * `kind` - Whether this argument is a flag or requires a value
/// * `aliases` - All accepted spellings; slash aliases are matched case-insensitively
/// * `value_syntax` - Help display text for value-taking arguments
/// * `description` - Help description
/// * `default_display` - Optional dynamic default rendered in help
struct ArgDef {
    canonical: &'static str,
    kind: ArgKind,
    aliases: &'static [&'static str],
    value_syntax: Option<&'static str>,
    description: &'static str,
    default_display: DefaultDisplay,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DefaultDisplay {
    None,
    ThreadCount,
    OutputFormat,
    ErrorPolicy,
    AutoExclude,
}

impl ArgDef {
    const fn flag(
        canonical: &'static str,
        aliases: &'static [&'static str],
        description: &'static str,
    ) -> Self {
        Self {
            canonical,
            kind: ArgKind::Flag,
            aliases,
            value_syntax: None,
            description,
            default_display: DefaultDisplay::None,
        }
    }

    const fn value(
        canonical: &'static str,
        aliases: &'static [&'static str],
        value_syntax: &'static str,
        description: &'static str,
    ) -> Self {
        Self {
            canonical,
            kind: ArgKind::Value,
            aliases,
            value_syntax: Some(value_syntax),
            description,
            default_display: DefaultDisplay::None,
        }
    }

    const fn with_default(mut self, default_display: DefaultDisplay) -> Self {
        self.default_display = default_display;
        self
    }
}

/// All supported argument definitions.
///
/// Arguments are organized by category for maintainability.
const ARG_DEFINITIONS: &[ArgDef] = &[
    // Information display
    ArgDef::flag("help", &["--help", "-h", "/?"], "Show help information"),
    ArgDef::flag(
        "version",
        &["--version", "-v", "/V"],
        "Show version information",
    ),
    // Display content
    ArgDef::flag("files", &["--files", "-f", "/F"], "Show files"),
    ArgDef::flag(
        "full-path",
        &["--full-path", "-p", "/FP"],
        "Show full paths",
    ),
    ArgDef::flag("size", &["--size", "-s", "/S"], "Show file size in bytes"),
    ArgDef::flag(
        "human-readable",
        &["--human-readable", "-H", "/HR"],
        "Show human-readable file sizes",
    ),
    ArgDef::flag("date", &["--date", "-d", "/DT"], "Show last modified date"),
    ArgDef::flag(
        "disk-usage",
        &["--disk-usage", "-u", "/DU"],
        "Show cumulative directory sizes (batch mode required)",
    ),
    // Rendering style
    ArgDef::flag(
        "ascii",
        &["--ascii", "-a", "/A"],
        "Draw the tree using ASCII characters",
    ),
    ArgDef::flag(
        "no-indent",
        &["--no-indent", "-i", "/NI"],
        "Do not display tree connector lines",
    ),
    ArgDef::flag(
        "reverse",
        &["--reverse", "-r", "/R"],
        "Sort in reverse order",
    ),
    // Filtering
    ArgDef::value(
        "level",
        &["--level", "-L", "/L"],
        "<N>",
        "Limit recursion depth",
    ),
    ArgDef::value(
        "include",
        &["--include", "-m", "/M"],
        "<PATTERN>",
        "Show only files matching the pattern",
    ),
    ArgDef::value(
        "exclude",
        &["--exclude", "-I", "/X"],
        "<PATTERN>",
        "Exclude files matching the pattern",
    ),
    ArgDef::flag(
        "gitignore",
        &["--gitignore", "-g", "/G"],
        "Respect .gitignore",
    ),
    ArgDef::flag(
        "auto-exclude",
        &["--auto-exclude", "/AE"],
        "Enable developer-directory exclusions",
    )
    .with_default(DefaultDisplay::AutoExclude),
    ArgDef::flag(
        "no-auto-exclude",
        &["--no-auto-exclude", "/NAE"],
        "Disable developer-directory exclusions",
    ),
    ArgDef::flag(
        "all",
        &["--all", "-k", "/AL"],
        "Show hidden files (Windows hidden attribute)",
    ),
    // Output control
    ArgDef::flag(
        "report",
        &["--report", "-e", "/RP"],
        "Show summary statistics at the end",
    ),
    ArgDef::flag(
        "no-win-banner",
        &["--no-win-banner", "-N", "/NB"],
        "Do not show the Windows native tree banner/header",
    ),
    ArgDef::flag(
        "silent",
        &["--silent", "-l", "/SI"],
        "Suppress stdout (a real output file is required)",
    ),
    ArgDef::value(
        "output",
        &["--output", "-o", "/O"],
        "<FILE|->",
        "Write to a file, or '-' for stdout",
    ),
    ArgDef::value(
        "format",
        &["--format", "/FMT"],
        "<text|json|yaml|toml>",
        "Select output format",
    )
    .with_default(DefaultDisplay::OutputFormat),
    ArgDef::value(
        "errors",
        &["--errors", "-E", "/ERR"],
        "<warn|strict|ignore>",
        "Select scan error policy",
    )
    .with_default(DefaultDisplay::ErrorPolicy),
    // Mode
    ArgDef::flag(
        "batch",
        &["--batch", "-b", "/B"],
        "Use batch processing mode",
    ),
    // Performance
    ArgDef::value(
        "thread",
        &["--thread", "-t", "/T"],
        "<N>",
        "Number of scanning threads (batch mode required)",
    )
    .with_default(DefaultDisplay::ThreadCount),
];

/// Arguments that can be specified multiple times.
const ACCUMULATIVE_OPTIONS: &[&str] = &["include", "exclude"];

// ============================================================================
// Matched Argument
// ============================================================================

/// Result of matching an argument to a definition.
///
/// Contains the matched definition and optionally the parsed value.
struct MatchedArg {
    definition: &'static ArgDef,
    value: Option<OsString>,
}

// ============================================================================
// CLI Parser
// ============================================================================

/// Command-line argument parser.
///
/// Supports three argument styles that can be mixed freely:
/// - Windows CMD style (`/F`), case-insensitive
/// - Short option style (`-f`), case-sensitive
/// - GNU long argument style (`--files`), case-sensitive
///
/// # Path Position Rules
///
/// Path arguments can appear at any position, including before, after, or between options.
///
/// # Examples
///
/// ```no_run
/// use treepp::cli::CliParser;
///
/// // Create from environment arguments
/// let parser = CliParser::from_env();
///
/// // Or specify arguments manually
/// let parser = CliParser::new(vec!["/F".to_string(), "--ascii".to_string()]);
/// ```
pub struct CliParser {
    args: Vec<OsString>,
    position: usize,
    seen_canonical_names: HashSet<String>,
    thread_explicitly_set: bool,
}

impl CliParser {
    /// Creates a new parser from an argument list.
    ///
    /// # Arguments
    ///
    /// * `args` - Command-line arguments (excluding the program name)
    ///
    /// # Returns
    ///
    /// A new `CliParser` instance ready for parsing.
    ///
    /// # Examples
    ///
    /// ```
    /// use treepp::cli::CliParser;
    ///
    /// let parser = CliParser::new(vec!["/F".to_string(), "--level".to_string(), "3".to_string()]);
    /// ```
    #[must_use]
    pub fn new(args: Vec<String>) -> Self {
        Self::from_args_os(args.into_iter().map(OsString::from))
    }

    /// Creates a parser from raw operating-system argument strings.
    ///
    /// Paths and output destinations are retained losslessly as [`OsString`]
    /// values. The program name must not be included.
    #[must_use]
    pub fn from_args_os(args: impl IntoIterator<Item = OsString>) -> Self {
        Self {
            args: args.into_iter().collect(),
            position: 0,
            seen_canonical_names: HashSet::new(),
            thread_explicitly_set: false,
        }
    }

    /// Creates a parser from environment arguments.
    ///
    /// Automatically skips the program name (first argument).
    ///
    /// # Returns
    ///
    /// A new `CliParser` instance initialized with environment arguments.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use treepp::cli::CliParser;
    ///
    /// let parser = CliParser::from_env();
    /// let result = parser.parse();
    /// ```
    #[must_use]
    pub fn from_env() -> Self {
        Self::from_args_os(env::args_os().skip(1))
    }

    /// Parses command-line arguments.
    ///
    /// After parsing, calls `Config::validate()` to verify configuration validity.
    ///
    /// # Path Position Rules
    ///
    /// Path arguments can appear at any position. For example:
    /// - `treepp C:\dir /F` ✓
    /// - `treepp /F C:\dir` ✓
    /// - `treepp /F C:\dir --ascii` ✓
    ///
    /// # Returns
    ///
    /// * `Ok(ParseResult)` - Successfully parsed result
    /// * `Err(CliError)` - Parsing error
    ///
    /// # Errors
    ///
    /// * `CliError::UnknownOption` - Encountered unknown argument
    /// * `CliError::MissingValue` - Value-requiring argument missing its value
    /// * `CliError::InvalidValue` - Invalid argument value
    /// * `CliError::DuplicateOption` - Duplicate argument
    /// * `CliError::MultiplePaths` - Multiple paths specified
    /// * `CliError::ConflictingOptions` - Conflicting arguments (e.g., `--thread` without `--batch`)
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use treepp::cli::{CliParser, ParseResult};
    ///
    /// let parser = CliParser::new(vec!["/F".to_string()]);
    /// match parser.parse() {
    ///     Ok(ParseResult::Config(config)) => {
    ///         assert!(config.scan.show_files);
    ///     }
    ///     _ => panic!("Parse failed"),
    /// }
    /// ```
    pub fn parse(mut self) -> Result<ParseResult, CliError> {
        let mut config = Config::default();
        let mut collected_paths: Vec<OsString> = Vec::new();
        let mut options_ended = false;

        while self.position < self.args.len() {
            let current_arg = self.args[self.position].clone();

            if !options_ended && current_arg == OsStr::new("--") {
                options_ended = true;
                self.position += 1;
                continue;
            }

            if options_ended {
                collected_paths.push(current_arg);
            } else if Self::is_option_like_os(&current_arg) {
                let matched = self.try_match_os_argument(&current_arg)?;

                if !ACCUMULATIVE_OPTIONS.contains(&matched.definition.canonical) {
                    self.register_canonical_name(matched.definition.canonical)?;
                }

                self.check_auto_exclude_conflict()?;

                self.apply_to_config(&mut config, &matched)?;

                if matched.definition.canonical == "help" {
                    return Ok(ParseResult::Help);
                }
                if matched.definition.canonical == "version" {
                    return Ok(ParseResult::Version);
                }
            } else {
                collected_paths.push(current_arg);
            }

            self.position += 1;
        }

        self.validate_paths(&collected_paths, &mut config)?;

        if self.thread_explicitly_set && !config.batch_mode {
            return Err(CliError::ConflictingOptions {
                opt_a: "--thread".to_string(),
                opt_b: "(no --batch)".to_string(),
            });
        }

        let validated_config = config.validate().map_err(|e| CliError::ParseError {
            message: e.to_string(),
        })?;

        Ok(ParseResult::Config(validated_config))
    }

    /// Determines if a string looks like an option argument.
    ///
    /// # Arguments
    ///
    /// * `arg` - The argument string to check
    ///
    /// # Returns
    ///
    /// `true` if the argument starts with `-` or `/`, indicating it's likely an option.
    ///
    /// # Examples
    ///
    /// ```
    /// use treepp::cli::CliParser;
    ///
    /// // These are not accessible directly, but the logic is:
    /// // "-f" -> true (starts with -)
    /// // "/F" -> true (starts with /)
    /// // "path" -> false (regular path)
    /// ```
    fn is_option_like(arg: &str) -> bool {
        arg.starts_with('-') || arg.starts_with('/')
    }

    fn is_option_like_os(arg: &OsStr) -> bool {
        arg.to_str().map_or_else(
            || matches!(arg.as_encoded_bytes().first(), Some(b'-' | b'/')),
            Self::is_option_like,
        )
    }

    fn try_match_os_argument(&mut self, arg: &OsStr) -> Result<MatchedArg, CliError> {
        if let Some((option, value)) = Self::split_gnu_long_value(arg) {
            for definition in ARG_DEFINITIONS {
                if definition.kind == ArgKind::Value
                    && definition
                        .aliases
                        .iter()
                        .any(|alias| alias.starts_with("--") && *alias == option)
                {
                    return Ok(MatchedArg {
                        definition,
                        value: Some(value),
                    });
                }
            }

            return Err(CliError::UnknownOption {
                option: arg
                    .to_str()
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| format!("{arg:?}")),
            });
        }

        let arg = arg.to_str().ok_or_else(|| CliError::UnknownOption {
            option: format!("{arg:?}"),
        })?;
        self.try_match_argument(arg)
    }

    fn split_gnu_long_value(arg: &OsStr) -> Option<(String, OsString)> {
        let wide: Vec<u16> = WindowsOsStrExt::encode_wide(arg).collect();
        if !wide.starts_with(&[u16::from(b'-'), u16::from(b'-')]) {
            return None;
        }

        let equals = wide.iter().position(|unit| *unit == u16::from(b'='))?;
        let option = wide.get(..equals)?;
        if !option.iter().all(|unit| *unit <= 0x7f) {
            return None;
        }

        let option = String::from_utf16(option).ok()?;
        let value = <OsString as WindowsOsStringExt>::from_wide(&wide[equals + 1..]);
        Some((option, value))
    }

    /// Attempts to match an argument to a known definition.
    ///
    /// Iterates through all argument definitions and attempts to match.
    ///
    /// # Arguments
    ///
    /// * `arg` - The argument string to match
    ///
    /// # Returns
    ///
    /// * `Ok(MatchedArg)` - Successfully matched argument
    /// * `Err(CliError::UnknownOption)` - No matching definition found
    fn try_match_argument(&mut self, arg: &str) -> Result<MatchedArg, CliError> {
        for def in ARG_DEFINITIONS {
            if let Some(matched) = self.try_match_definition(arg, def)? {
                return Ok(matched);
            }
        }
        Err(CliError::UnknownOption {
            option: arg.to_string(),
        })
    }

    /// Attempts to match an argument against a specific definition.
    ///
    /// Checks all three styles: CMD (case-insensitive), short options, and GNU long (both case-sensitive).
    ///
    /// # Arguments
    ///
    /// * `arg` - The argument string to match
    /// * `def` - The definition to match against
    ///
    /// # Returns
    ///
    /// * `Ok(Some(MatchedArg))` - Successfully matched
    /// * `Ok(None)` - No match for this definition
    /// * `Err(CliError)` - Error during matching (e.g., missing value)
    fn try_match_definition(
        &mut self,
        arg: &str,
        def: &'static ArgDef,
    ) -> Result<Option<MatchedArg>, CliError> {
        for alias in def.aliases {
            let matches = if alias.starts_with('/') {
                arg.eq_ignore_ascii_case(alias)
            } else {
                arg == *alias
            };

            if matches {
                let value = self.consume_value_if_required(def, arg)?;
                return Ok(Some(MatchedArg {
                    definition: def,
                    value,
                }));
            }
        }

        Ok(None)
    }

    /// Consumes the next argument as a value if required.
    ///
    /// For value-type arguments, reads the next argument as the value.
    /// For flag-type arguments, returns `None`.
    ///
    /// # Arguments
    ///
    /// * `def` - The argument definition
    /// * `arg` - The original argument string (for error messages)
    ///
    /// # Returns
    ///
    /// * `Ok(Some(String))` - Value for value-type arguments
    /// * `Ok(None)` - No value for flag-type arguments
    /// * `Err(CliError::MissingValue)` - Value required but not provided
    fn consume_value_if_required(
        &mut self,
        def: &ArgDef,
        arg: &str,
    ) -> Result<Option<OsString>, CliError> {
        if def.kind == ArgKind::Flag {
            return Ok(None);
        }

        let next_position = self.position + 1;
        if next_position >= self.args.len() {
            return Err(CliError::MissingValue {
                option: arg.to_string(),
            });
        }

        self.position += 1;
        Ok(Some(self.args[next_position].clone()))
    }

    /// Registers a canonical name and checks for duplicates.
    ///
    /// # Arguments
    ///
    /// * `canonical` - The canonical name to register
    ///
    /// # Returns
    ///
    /// * `Ok(())` - Successfully registered
    /// * `Err(CliError::DuplicateOption)` - Name already registered
    fn register_canonical_name(&mut self, canonical: &str) -> Result<(), CliError> {
        if !self.seen_canonical_names.insert(canonical.to_string()) {
            return Err(CliError::DuplicateOption {
                option: canonical.to_string(),
            });
        }
        Ok(())
    }

    fn check_auto_exclude_conflict(&self) -> Result<(), CliError> {
        if self.seen_canonical_names.contains("auto-exclude")
            && self.seen_canonical_names.contains("no-auto-exclude")
        {
            return Err(CliError::ConflictingOptions {
                opt_a: "--auto-exclude".to_string(),
                opt_b: "--no-auto-exclude".to_string(),
            });
        }
        Ok(())
    }

    /// Applies a matched argument to the configuration.
    ///
    /// Updates the appropriate field in the config based on the matched argument.
    ///
    /// # Arguments
    ///
    /// * `config` - The configuration to update
    /// * `matched` - The matched argument with its value
    ///
    /// # Returns
    ///
    /// * `Ok(())` - Successfully applied
    /// * `Err(CliError::InvalidValue)` - Invalid value for the argument
    fn apply_to_config(
        &mut self,
        config: &mut Config,
        matched: &MatchedArg,
    ) -> Result<(), CliError> {
        let canonical = matched.definition.canonical;

        match canonical {
            "help" => config.show_help = true,
            "version" => config.show_version = true,
            "batch" => config.batch_mode = true,
            "files" => config.scan.show_files = true,
            "gitignore" => config.scan.respect_gitignore = true,
            "auto-exclude" => config.scan.auto_exclude = true,
            "no-auto-exclude" => config.scan.auto_exclude = false,
            "all" => config.scan.show_hidden = true,
            "level" => {
                let value = Self::text_value(matched)?;
                let depth: usize = value.parse().map_err(|_| CliError::InvalidValue {
                    option: canonical.to_string(),
                    value: value.to_string(),
                    reason: "must be a non-negative integer".to_string(),
                })?;
                config.scan.max_depth = Some(depth);
            }
            "thread" => {
                let value = Self::text_value(matched)?;
                let count: usize = value.parse().map_err(|_| CliError::InvalidValue {
                    option: canonical.to_string(),
                    value: value.to_string(),
                    reason: "must be a positive integer".to_string(),
                })?;
                config.scan.thread_count =
                    NonZeroUsize::new(count).ok_or_else(|| CliError::InvalidValue {
                        option: canonical.to_string(),
                        value: value.to_string(),
                        reason: "thread count must be greater than 0".to_string(),
                    })?;
                self.thread_explicitly_set = true;
            }
            "include" => {
                config
                    .matching
                    .include_patterns
                    .push(Self::text_value(matched)?.to_string());
            }
            "exclude" => {
                config
                    .matching
                    .exclude_patterns
                    .push(Self::text_value(matched)?.to_string());
            }
            "ascii" => config.render.charset = CharsetMode::Ascii,
            "full-path" => config.render.path_mode = PathMode::Full,
            "size" => config.render.show_size = true,
            "human-readable" => config.render.human_readable = true,
            "date" => config.render.show_date = true,
            "disk-usage" => config.render.show_disk_usage = true,
            "no-indent" => config.render.no_indent = true,
            "reverse" => config.render.reverse_sort = true,
            "report" => config.render.show_report = true,
            "no-win-banner" => config.render.no_win_banner = true,
            "output" => {
                let value = matched.value.as_ref().expect("output requires a value");
                config.output.output_path_explicit = true;
                if value == OsStr::new("-") {
                    config.output.output_path = None;
                } else {
                    config.output.output_path = Some(PathBuf::from(value));
                }
            }
            "format" => {
                config.output.format = OutputFormat::parse_cli(Self::text_value(matched)?)?;
                config.output.format_explicit = true;
            }
            "errors" => {
                config.scan.error_policy = ErrorPolicy::parse_cli(Self::text_value(matched)?)?;
            }
            "silent" => config.output.silent = true,
            _ => {}
        }

        Ok(())
    }

    fn text_value(matched: &MatchedArg) -> Result<&str, CliError> {
        let value = matched
            .value
            .as_deref()
            .expect("value-taking definitions always have a value");
        value.to_str().ok_or_else(|| CliError::InvalidValue {
            option: matched.definition.canonical.to_string(),
            value: format!("{value:?}"),
            reason: "must be valid Unicode text".to_string(),
        })
    }

    /// Validates path arguments.
    ///
    /// Ensures at most one path is specified and updates the config accordingly.
    ///
    /// # Arguments
    ///
    /// * `paths` - Collected path arguments
    /// * `config` - The configuration to update
    ///
    /// # Returns
    ///
    /// * `Ok(())` - Valid paths
    /// * `Err(CliError::MultiplePaths)` - More than one path specified
    fn validate_paths(&self, paths: &[OsString], config: &mut Config) -> Result<(), CliError> {
        match paths.len() {
            0 => {
                config.path_explicitly_set = false;
                Ok(())
            }
            1 => {
                config.root_path = PathBuf::from(&paths[0]);
                config.path_explicitly_set = true;
                Ok(())
            }
            _ => Err(CliError::MultiplePaths {
                paths: paths
                    .iter()
                    .map(|path| {
                        path.to_str()
                            .map(ToOwned::to_owned)
                            .unwrap_or_else(|| format!("{path:?}"))
                    })
                    .collect(),
            }),
        }
    }
}

// ============================================================================
// Help and Version Text
// ============================================================================

/// Returns the help information string.
///
/// # Returns
///
/// A static string containing the complete help text.
///
/// # Examples
///
/// ```
/// use treepp::cli::help_text;
///
/// let help = help_text();
/// assert!(help.contains("tree++"));
/// assert!(help.contains("--help"));
/// ```
#[must_use]
pub fn help_text() -> &'static str {
    static HELP_TEXT: OnceLock<String> = OnceLock::new();
    HELP_TEXT.get_or_init(build_help_text).as_str()
}

fn build_help_text() -> String {
    const PROLOGUE: &str = "tree++: A much better Windows tree command.\n\nUsage:\n  treepp [<PATH>] [<OPTIONS>...]\n\nOptions:\n";
    const EPILOGUE: &str = "\nStructured JSON/YAML/TOML output requires --batch.\nUse -- to end option parsing; the following token is treated as the path.\n\nMore info: https://github.com/Water-Run/treepp";

    let defaults = Config::default();
    let labels: Vec<String> = ARG_DEFINITIONS
        .iter()
        .map(|definition| {
            let mut label = definition.aliases.join(", ");
            if let Some(value_syntax) = definition.value_syntax {
                label.push(' ');
                label.push_str(value_syntax);
            }
            label
        })
        .collect();
    let label_width = labels.iter().map(String::len).max().unwrap_or(0);
    let mut help = String::from(PROLOGUE);

    for (definition, label) in ARG_DEFINITIONS.iter().zip(labels) {
        let default = match definition.default_display {
            DefaultDisplay::None => None,
            DefaultDisplay::ThreadCount => Some(defaults.scan.thread_count.to_string()),
            DefaultDisplay::OutputFormat => Some(
                match defaults.output.format {
                    OutputFormat::Txt => "text",
                    OutputFormat::Json => "json",
                    OutputFormat::Yaml => "yaml",
                    OutputFormat::Toml => "toml",
                }
                .to_string(),
            ),
            DefaultDisplay::ErrorPolicy => Some(
                match defaults.scan.error_policy {
                    ErrorPolicy::Strict => "strict",
                    ErrorPolicy::Warn => "warn",
                    ErrorPolicy::Ignore => "ignore",
                }
                .to_string(),
            ),
            DefaultDisplay::AutoExclude => Some(
                if defaults.scan.auto_exclude {
                    "enabled"
                } else {
                    "disabled"
                }
                .to_string(),
            ),
        };

        help.push_str(&format!(
            "  {label:label_width$} {}",
            definition.description
        ));
        if let Some(default) = default {
            help.push_str(&format!(" (default: {default})"));
        }
        help.push('\n');
    }

    help.push_str(EPILOGUE);
    help
}

/// Returns the version information string.
///
/// # Returns
///
/// A static string containing the package-derived version information.
///
/// # Examples
///
/// ```
/// use treepp::cli::version_text;
///
/// let version = version_text();
/// assert_eq!(version, concat!("treepp ", env!("CARGO_PKG_VERSION")));
/// ```
#[must_use]
pub fn version_text() -> &'static str {
    concat!("treepp ", env!("CARGO_PKG_VERSION"))
}

// ============================================================================
// Unit Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ErrorPolicy, OutputFormat, ScanOptions};
    use tempfile::TempDir;

    fn create_temp_dir() -> TempDir {
        TempDir::new().expect("创建临时目录失败")
    }

    fn parser_with_temp_dir(temp_dir: &TempDir, extra_args: Vec<&str>) -> CliParser {
        let path_str = temp_dir.path().to_string_lossy().to_string();
        let mut args = vec![path_str];
        args.extend(extra_args.into_iter().map(String::from));
        CliParser::new(args)
    }

    #[test]
    fn option_terminator_allows_option_shaped_paths() {
        let fixture = tempfile::Builder::new()
            .prefix("-fixture")
            .tempdir_in(".")
            .expect("create option-shaped fixture directory");
        let token = fixture
            .path()
            .file_name()
            .expect("fixture has a final component")
            .to_str()
            .expect("fixture name is Unicode")
            .to_string();
        assert!(token.starts_with('-'));
        let expected = dunce::canonicalize(fixture.path()).expect("canonicalize fixture");

        let result = CliParser::new(vec!["--".to_string(), token]).parse();

        match result {
            Ok(ParseResult::Config(config)) => assert_eq!(config.root_path, expected),
            other => panic!("expected an option-shaped path after --, got {other:?}"),
        }
    }

    #[test]
    fn raw_os_output_path_is_preserved() {
        let output = OsString::from("结果.txt");
        let result = CliParser::from_args_os([OsString::from("--output"), output.clone()]).parse();

        assert!(matches!(
            result,
            Ok(ParseResult::Config(config))
                if config.output.output_path == Some(PathBuf::from(output))
                    && config.output.output_path_explicit
        ));
    }

    #[test]
    fn inline_gnu_output_preserves_non_unicode_path() {
        use std::os::windows::ffi::OsStringExt;

        let output = OsString::from_wide(&[
            b'r' as u16,
            b'e' as u16,
            b'p' as u16,
            b'o' as u16,
            b'r' as u16,
            b't' as u16,
            0xd800,
            b'.' as u16,
            b't' as u16,
            b'x' as u16,
            b't' as u16,
        ]);
        let mut argument = OsString::from("--output=");
        argument.push(&output);

        let result = CliParser::from_args_os([argument]).parse();

        assert!(matches!(
            result,
            Ok(ParseResult::Config(config))
                if config.output.output_path == Some(PathBuf::from(output))
                    && config.output.output_path_explicit
        ));
    }

    #[test]
    fn inline_gnu_text_value_non_unicode_is_invalid_value() {
        use std::os::windows::ffi::OsStringExt;

        let mut argument = OsString::from("--format=");
        argument.push(OsString::from_wide(&[b'j' as u16, b's' as u16, 0xd800]));

        let result = CliParser::from_args_os([argument]).parse();

        assert!(matches!(
            result,
            Err(CliError::InvalidValue { option, .. }) if option == "format"
        ));
    }

    #[test]
    fn lone_option_terminator_retains_default_root() {
        let expected =
            dunce::canonicalize(std::env::current_dir().expect("read current directory"))
                .expect("canonicalize current directory");

        let result = CliParser::new(vec!["--".to_string()]).parse();

        match result {
            Ok(ParseResult::Config(config)) => {
                assert_eq!(config.root_path, expected);
                assert!(!config.path_explicitly_set);
            }
            other => panic!("expected the default config after a lone --, got {other:?}"),
        }
    }

    #[test]
    fn second_path_after_option_terminator_is_a_multiple_path_error() {
        let first = tempfile::Builder::new()
            .prefix("-fixture-one")
            .tempdir_in(".")
            .expect("create first fixture");
        let second = tempfile::Builder::new()
            .prefix("-fixture-two")
            .tempdir_in(".")
            .expect("create second fixture");
        let tokens = [first.path(), second.path()].map(|path| {
            path.file_name()
                .expect("fixture has a final component")
                .to_str()
                .expect("fixture name is Unicode")
                .to_string()
        });

        let result =
            CliParser::new(vec!["--".to_string(), tokens[0].clone(), tokens[1].clone()]).parse();

        assert!(matches!(result, Err(CliError::MultiplePaths { .. })));
    }

    #[test]
    fn value_options_consume_option_shaped_raw_tokens() {
        for args in [
            vec!["--level", "-1"],
            vec!["--batch", "--thread", "/nope"],
            vec!["--format", "-json"],
            vec!["--errors", "/strict"],
        ] {
            let result = CliParser::new(args.iter().map(ToString::to_string).collect()).parse();
            assert!(
                matches!(result, Err(CliError::InvalidValue { .. })),
                "{args:?} must consume its raw value and report InvalidValue, got {result:?}"
            );
        }

        let patterns = CliParser::new(vec![
            "--include".to_string(),
            "-*.rs".to_string(),
            "--exclude".to_string(),
            "/target".to_string(),
        ])
        .parse();
        match patterns {
            Ok(ParseResult::Config(config)) => {
                assert_eq!(config.matching.include_patterns, ["-*.rs"]);
                assert_eq!(config.matching.exclude_patterns, ["/target"]);
            }
            other => panic!("option-shaped patterns must be consumed as values: {other:?}"),
        }

        let output =
            CliParser::new(vec!["--output".to_string(), "-report.txt".to_string()]).parse();
        match output {
            Ok(ParseResult::Config(config)) => {
                assert_eq!(
                    config.output.output_path,
                    Some(PathBuf::from("-report.txt"))
                );
            }
            other => panic!("option-shaped output path must be consumed as a value: {other:?}"),
        }
    }

    #[test]
    fn level_values_are_non_negative_integers() {
        let zero = CliParser::new(vec!["/L".to_string(), "0".to_string()]).parse();
        match zero {
            Ok(ParseResult::Config(config)) => assert_eq!(config.scan.max_depth, Some(0)),
            other => panic!("/L 0 must be valid, got {other:?}"),
        }

        for value in ["nope", "-1"] {
            let result = CliParser::new(vec!["/L".to_string(), value.to_string()]).parse();
            match result {
                Err(CliError::InvalidValue { reason, .. }) => {
                    assert!(
                        reason.contains("non-negative integer"),
                        "reason was {reason:?}"
                    );
                }
                other => panic!("/L {value} must be an invalid value, got {other:?}"),
            }
        }
    }

    #[test]
    fn format_options_accept_all_supported_values() {
        for alias in ["--format", "/FMT", "/fmt"] {
            for (value, expected) in [
                ("text", OutputFormat::Txt),
                ("json", OutputFormat::Json),
                ("yaml", OutputFormat::Yaml),
                ("toml", OutputFormat::Toml),
            ] {
                let result = CliParser::new(vec![
                    "--batch".to_string(),
                    alias.to_string(),
                    value.to_string(),
                ])
                .parse();
                match result {
                    Ok(ParseResult::Config(config)) => {
                        assert_eq!(config.output.format, expected, "{alias} {value}");
                        assert!(config.output.format_explicit, "{alias} {value}");
                    }
                    other => panic!("{alias} {value} must parse, got {other:?}"),
                }
            }
        }

        let result =
            CliParser::new(vec!["--batch".to_string(), "--format=json".to_string()]).parse();
        assert!(matches!(
            result,
            Ok(ParseResult::Config(config))
                if config.output.format == OutputFormat::Json && config.output.format_explicit
        ));
    }

    #[test]
    fn error_policy_options_accept_all_supported_values() {
        for alias in ["--errors", "-E", "/ERR", "/err"] {
            for (value, expected) in [
                ("warn", ErrorPolicy::Warn),
                ("strict", ErrorPolicy::Strict),
                ("ignore", ErrorPolicy::Ignore),
            ] {
                let result = CliParser::new(vec![alias.to_string(), value.to_string()]).parse();
                match result {
                    Ok(ParseResult::Config(config)) => {
                        assert_eq!(config.scan.error_policy, expected, "{alias} {value}");
                    }
                    other => panic!("{alias} {value} must parse, got {other:?}"),
                }
            }
        }

        let result = CliParser::new(vec!["--errors=ignore".to_string()]).parse();
        assert!(matches!(
            result,
            Ok(ParseResult::Config(config)) if config.scan.error_policy == ErrorPolicy::Ignore
        ));
    }

    #[test]
    fn auto_exclude_enable_and_disable_are_explicit_and_conflicting() {
        for alias in ["--auto-exclude", "/AE", "/ae"] {
            let result = CliParser::new(vec![alias.to_string()]).parse();
            assert!(matches!(
                result,
                Ok(ParseResult::Config(config)) if config.scan.auto_exclude
            ));
        }

        for aliases in [["/AE", "/NAE"], ["/NAE", "/AE"]] {
            let result = CliParser::new(aliases.map(ToString::to_string).to_vec()).parse();
            assert!(
                matches!(result, Err(CliError::ConflictingOptions { .. })),
                "{aliases:?} must conflict, got {result:?}"
            );
        }
    }

    #[test]
    fn output_dash_selects_explicit_stdout() {
        for alias in ["--output", "/O", "/o"] {
            let result = CliParser::new(vec![alias.to_string(), "-".to_string()]).parse();
            match result {
                Ok(ParseResult::Config(config)) => {
                    assert_eq!(config.output.output_path, None, "{alias}");
                    assert!(config.output.output_path_explicit, "{alias}");
                }
                other => panic!("{alias} - must select stdout, got {other:?}"),
            }
        }
    }

    #[test]
    fn new_value_options_return_typed_errors() {
        for alias in ["--format", "/FMT", "--errors", "-E", "/ERR"] {
            let result = CliParser::new(vec![alias.to_string()]).parse();
            assert!(
                matches!(result, Err(CliError::MissingValue { .. })),
                "missing {alias} value returned {result:?}"
            );
        }

        for args in [
            vec!["--format", "xml"],
            vec!["/FMT", "xml"],
            vec!["--errors", "quiet"],
            vec!["-E", "quiet"],
            vec!["/ERR", "quiet"],
        ] {
            let result = CliParser::new(args.iter().map(ToString::to_string).collect()).parse();
            assert!(
                matches!(result, Err(CliError::InvalidValue { .. })),
                "invalid value for {args:?} returned {result:?}"
            );
        }
    }

    // ========================================================================
    // Basic Parsing Tests
    // ========================================================================

    #[test]
    fn parse_empty_args_returns_default_config() {
        let parser = CliParser::new(vec![]);
        let result = parser.parse();

        assert!(result.is_ok(), "解析应成功: {:?}", result);
        if let Ok(ParseResult::Config(config)) = result {
            assert!(config.root_path.is_absolute());
            assert!(!config.scan.show_files);
            assert!((1..=8).contains(&config.scan.thread_count.get()));
            assert_eq!(config.scan.max_depth, None);
            assert!(!config.scan.respect_gitignore);
            assert!(config.matching.include_patterns.is_empty());
            assert!(config.matching.exclude_patterns.is_empty());
            assert_eq!(config.render.charset, CharsetMode::Unicode);
            assert_eq!(config.render.path_mode, PathMode::Relative);
            assert!(!config.render.show_size);
            assert!(!config.render.human_readable);
            assert!(!config.render.show_date);
            assert!(!config.render.show_disk_usage);
            assert!(!config.render.no_indent);
            assert!(!config.render.reverse_sort);
            assert!(!config.render.show_report);
            assert!(!config.render.no_win_banner);
            assert!(config.output.output_path.is_none());
            assert!(!config.output.silent);
        } else {
            panic!("期望 ParseResult::Config");
        }
    }

    #[test]
    fn parse_path_only_sets_root_path() {
        let temp_dir = create_temp_dir();
        let path_str = temp_dir.path().to_string_lossy().to_string();

        let parser = CliParser::new(vec![path_str]);
        let result = parser.parse();

        assert!(result.is_ok(), "解析应成功: {:?}", result);
        if let Ok(ParseResult::Config(config)) = result {
            assert!(config.root_path.is_absolute());
            let expected = dunce::canonicalize(temp_dir.path()).expect("规范化失败");
            assert_eq!(config.root_path, expected);
        } else {
            panic!("期望 ParseResult::Config");
        }
    }

    #[test]
    fn parse_path_with_spaces_succeeds() {
        let temp_dir = create_temp_dir();
        let sub_dir = temp_dir.path().join("path with spaces");
        std::fs::create_dir(&sub_dir).expect("创建子目录失败");

        let parser = CliParser::new(vec![sub_dir.to_string_lossy().to_string()]);
        let result = parser.parse();

        assert!(result.is_ok(), "带空格路径解析应成功: {:?}", result);
    }

    #[test]
    fn parse_relative_path_normalizes_to_absolute() {
        let parser = CliParser::new(vec![".".to_string()]);
        let result = parser.parse();

        assert!(result.is_ok(), "相对路径解析应成功: {:?}", result);
        if let Ok(ParseResult::Config(config)) = result {
            assert!(config.root_path.is_absolute());
        }
    }

    #[test]
    fn parse_current_dir_double_dot_normalizes() {
        let parser = CliParser::new(vec!["..".to_string()]);
        let result = parser.parse();

        assert!(result.is_ok(), "父目录路径解析应成功: {:?}", result);
        if let Ok(ParseResult::Config(config)) = result {
            assert!(config.root_path.is_absolute());
        }
    }

    // ========================================================================
    // Help and Version Tests
    // ========================================================================

    #[test]
    fn parse_help_flags_returns_help() {
        for flag in &["--help", "-h", "/?"] {
            let parser = CliParser::new(vec![flag.to_string()]);
            let result = parser.parse();
            assert!(matches!(result, Ok(ParseResult::Help)), "测试 {flag}");
        }
    }

    #[test]
    fn parse_version_flags_returns_version() {
        for flag in &["--version", "-v", "/V", "/v"] {
            let parser = CliParser::new(vec![flag.to_string()]);
            let result = parser.parse();
            assert!(matches!(result, Ok(ParseResult::Version)), "测试 {flag}");
        }
    }

    #[test]
    fn parse_help_with_other_options_returns_help() {
        let parser = CliParser::new(vec!["/F".to_string(), "--help".to_string()]);
        let result = parser.parse();
        assert!(matches!(result, Ok(ParseResult::Help)));
    }

    #[test]
    fn parse_version_with_other_options_returns_version() {
        let parser = CliParser::new(vec!["/F".to_string(), "--version".to_string()]);
        let result = parser.parse();
        assert!(matches!(result, Ok(ParseResult::Version)));
    }

    #[test]
    fn parse_help_before_other_options_returns_help() {
        let parser = CliParser::new(vec!["--help".to_string(), "/F".to_string()]);
        let result = parser.parse();
        assert!(matches!(result, Ok(ParseResult::Help)));
    }

    // ========================================================================
    // Three-Style Mixing Tests
    // ========================================================================

    #[test]
    fn parse_cmd_style_case_insensitive() {
        let parser1 = CliParser::new(vec!["/F".to_string()]);
        let parser2 = CliParser::new(vec!["/f".to_string()]);

        if let (Ok(ParseResult::Config(c1)), Ok(ParseResult::Config(c2))) =
            (parser1.parse(), parser2.parse())
        {
            assert!(c1.scan.show_files);
            assert!(c2.scan.show_files);
        } else {
            panic!("解析失败");
        }
    }

    #[test]
    fn parse_cmd_style_various_cases() {
        for flag in &["/A", "/a", "/HR", "/hr", "/Hr", "/hR", "/NI", "/ni", "/Ni"] {
            let parser = CliParser::new(vec![flag.to_string()]);
            let result = parser.parse();
            assert!(
                matches!(result, Ok(ParseResult::Config(_))),
                "测试 {flag} 失败"
            );
        }
    }

    #[test]
    fn parse_short_option_style_case_sensitive() {
        let parser1 = CliParser::new(vec!["-f".to_string()]);
        let result1 = parser1.parse();
        assert!(matches!(result1, Ok(ParseResult::Config(_))));

        let parser2 = CliParser::new(vec!["-F".to_string()]);
        let result2 = parser2.parse();
        assert!(matches!(result2, Err(CliError::UnknownOption { .. })));
    }

    #[test]
    fn parse_gnu_long_style_files() {
        let parser = CliParser::new(vec!["--files".to_string()]);
        if let Ok(ParseResult::Config(config)) = parser.parse() {
            assert!(config.scan.show_files);
        } else {
            panic!("解析失败");
        }
    }

    #[test]
    fn parse_gnu_long_style_wrong_case_fails() {
        let parser = CliParser::new(vec!["--FILES".to_string()]);
        let result = parser.parse();
        assert!(matches!(result, Err(CliError::UnknownOption { .. })));
    }

    #[test]
    fn parse_mixed_styles_combined() {
        let parser = CliParser::new(vec![
            "/F".to_string(),
            "-a".to_string(),
            "--level".to_string(),
            "3".to_string(),
        ]);

        if let Ok(ParseResult::Config(config)) = parser.parse() {
            assert!(config.scan.show_files);
            assert_eq!(config.render.charset, CharsetMode::Ascii);
            assert_eq!(config.scan.max_depth, Some(3));
        } else {
            panic!("解析失败");
        }
    }

    #[test]
    fn parse_all_three_styles_together() {
        let temp_dir = create_temp_dir();
        let parser = parser_with_temp_dir(
            &temp_dir,
            vec!["/F", "-a", "--size", "/HR", "-d", "--reverse"],
        );

        if let Ok(ParseResult::Config(config)) = parser.parse() {
            assert!(config.scan.show_files);
            assert_eq!(config.render.charset, CharsetMode::Ascii);
            assert!(config.render.show_size);
            assert!(config.render.human_readable);
            assert!(config.render.show_date);
            assert!(config.render.reverse_sort);
        } else {
            panic!("解析失败");
        }
    }

    // ========================================================================
    // Equivalent Mapping Tests
    // ========================================================================

    #[test]
    fn map_equivalent_files_options() {
        let cases = vec!["/F", "-f", "--files"];

        for flag in cases {
            let parser = CliParser::new(vec![flag.to_string()]);
            if let Ok(ParseResult::Config(config)) = parser.parse() {
                assert!(config.scan.show_files, "测试 {flag}");
            } else {
                panic!("解析 {flag} 失败");
            }
        }
    }

    #[test]
    fn map_equivalent_ascii_options() {
        for flag in &["/A", "/a", "-a", "--ascii"] {
            let parser = CliParser::new(vec![flag.to_string()]);
            if let Ok(ParseResult::Config(config)) = parser.parse() {
                assert_eq!(
                    config.render.charset,
                    CharsetMode::Ascii,
                    "测试 {flag} 失败"
                );
            } else {
                panic!("解析 {flag} 失败");
            }
        }
    }

    #[test]
    fn map_equivalent_level_options() {
        for (flag, value) in &[("/L", "5"), ("-L", "5"), ("--level", "5")] {
            let parser = CliParser::new(vec![flag.to_string(), value.to_string()]);
            if let Ok(ParseResult::Config(config)) = parser.parse() {
                assert_eq!(config.scan.max_depth, Some(5), "测试 {flag} 失败");
            } else {
                panic!("解析 {flag} {value} 失败");
            }
        }
    }

    // ========================================================================
    // Value Argument Tests
    // ========================================================================

    #[test]
    fn parse_value_argument_with_space() {
        let parser = CliParser::new(vec!["--level".to_string(), "5".to_string()]);

        if let Ok(ParseResult::Config(config)) = parser.parse() {
            assert_eq!(config.scan.max_depth, Some(5));
        } else {
            panic!("解析失败");
        }
    }

    #[test]
    fn parse_value_argument_with_equals_syntax() {
        let parser = CliParser::new(vec!["--level=10".to_string()]);

        if let Ok(ParseResult::Config(config)) = parser.parse() {
            assert_eq!(config.scan.max_depth, Some(10));
        } else {
            panic!("解析失败");
        }
    }

    #[test]
    fn parse_equals_syntax_various_values() {
        let cases = vec![
            ("--level=1", 1usize),
            ("--level=100", 100),
            ("--level=999", 999),
        ];

        for (arg, expected) in cases {
            let parser = CliParser::new(vec![arg.to_string()]);
            if let Ok(ParseResult::Config(config)) = parser.parse() {
                assert_eq!(config.scan.max_depth, Some(expected), "测试 {arg}");
            } else {
                panic!("解析 {arg} 失败");
            }
        }
    }

    #[test]
    fn parse_equals_syntax_for_output() {
        let parser = CliParser::new(vec!["--output=tree.txt".to_string()]);

        if let Ok(ParseResult::Config(config)) = parser.parse() {
            assert_eq!(config.output.output_path, Some(PathBuf::from("tree.txt")));
        } else {
            panic!("解析失败");
        }
    }

    #[test]
    fn parse_missing_value_fails() {
        let parser = CliParser::new(vec!["--level".to_string()]);
        let result = parser.parse();
        assert!(matches!(result, Err(CliError::MissingValue { .. })));
    }

    #[test]
    fn parse_value_followed_by_option_is_an_invalid_value() {
        let parser = CliParser::new(vec!["--level".to_string(), "--files".to_string()]);
        let result = parser.parse();
        assert!(matches!(result, Err(CliError::InvalidValue { .. })));
    }

    #[test]
    fn parse_invalid_value_fails() {
        let parser = CliParser::new(vec!["--level".to_string(), "abc".to_string()]);
        let result = parser.parse();
        assert!(matches!(result, Err(CliError::InvalidValue { .. })));
    }

    #[test]
    fn parse_negative_level_is_an_invalid_value() {
        let parser = CliParser::new(vec!["--level".to_string(), "-5".to_string()]);
        let result = parser.parse();
        assert!(matches!(result, Err(CliError::InvalidValue { .. })));
    }

    #[test]
    fn parse_level_zero_succeeds() {
        let parser = CliParser::new(vec!["--level".to_string(), "0".to_string()]);

        if let Ok(ParseResult::Config(config)) = parser.parse() {
            assert_eq!(config.scan.max_depth, Some(0));
        } else {
            panic!("解析失败");
        }
    }

    #[test]
    fn parse_large_level_succeeds() {
        let parser = CliParser::new(vec!["--level".to_string(), "1000000".to_string()]);

        if let Ok(ParseResult::Config(config)) = parser.parse() {
            assert_eq!(config.scan.max_depth, Some(1_000_000));
        } else {
            panic!("解析失败");
        }
    }

    // ========================================================================
    // Duplicate Option Tests
    // ========================================================================

    #[test]
    fn parse_duplicate_option_different_styles_fails() {
        let parser = CliParser::new(vec!["/F".to_string(), "--files".to_string()]);
        let result = parser.parse();
        assert!(matches!(result, Err(CliError::DuplicateOption { .. })));
    }

    #[test]
    fn parse_duplicate_option_same_style_fails() {
        let parser = CliParser::new(vec!["/F".to_string(), "/F".to_string()]);
        let result = parser.parse();
        assert!(matches!(result, Err(CliError::DuplicateOption { .. })));
    }

    #[test]
    fn parse_duplicate_option_different_case_cmd_fails() {
        let parser = CliParser::new(vec!["/F".to_string(), "/f".to_string()]);
        let result = parser.parse();
        assert!(matches!(result, Err(CliError::DuplicateOption { .. })));
    }

    #[test]
    fn parse_duplicate_level_fails() {
        let parser = CliParser::new(vec![
            "--level".to_string(),
            "3".to_string(),
            "-L".to_string(),
            "5".to_string(),
        ]);
        let result = parser.parse();
        assert!(matches!(result, Err(CliError::DuplicateOption { .. })));
    }

    // ========================================================================
    // Unknown Option Tests
    // ========================================================================

    #[test]
    fn parse_unknown_cmd_option_fails() {
        let parser = CliParser::new(vec!["/UNKNOWN".to_string()]);
        let result = parser.parse();
        assert!(matches!(result, Err(CliError::UnknownOption { .. })));
    }

    #[test]
    fn parse_unknown_short_option_fails() {
        let parser = CliParser::new(vec!["-z".to_string()]);
        let result = parser.parse();
        assert!(matches!(result, Err(CliError::UnknownOption { .. })));
    }

    #[test]
    fn parse_unknown_long_option_fails() {
        let parser = CliParser::new(vec!["--unknown-option".to_string()]);
        let result = parser.parse();
        assert!(matches!(result, Err(CliError::UnknownOption { .. })));
    }

    #[test]
    fn parse_typo_option_fails() {
        let parser = CliParser::new(vec!["--fies".to_string()]);
        let result = parser.parse();
        assert!(matches!(result, Err(CliError::UnknownOption { .. })));
    }

    #[test]
    fn parse_partial_option_fails() {
        let parser = CliParser::new(vec!["--fil".to_string()]);
        let result = parser.parse();
        assert!(matches!(result, Err(CliError::UnknownOption { .. })));
    }

    // ========================================================================
    // Thread Count Tests
    // ========================================================================

    #[test]
    fn parse_thread_count_with_batch() {
        let parser = CliParser::new(vec![
            "--batch".to_string(),
            "--thread".to_string(),
            "16".to_string(),
        ]);

        if let Ok(ParseResult::Config(config)) = parser.parse() {
            assert_eq!(config.scan.thread_count.get(), 16);
        } else {
            panic!("解析失败");
        }
    }

    #[test]
    fn parse_thread_count_one() {
        let parser = CliParser::new(vec![
            "--batch".to_string(),
            "--thread".to_string(),
            "1".to_string(),
        ]);

        if let Ok(ParseResult::Config(config)) = parser.parse() {
            assert_eq!(config.scan.thread_count.get(), 1);
        } else {
            panic!("解析失败");
        }
    }

    #[test]
    fn parse_zero_thread_count_fails() {
        let parser = CliParser::new(vec![
            "--batch".to_string(),
            "--thread".to_string(),
            "0".to_string(),
        ]);
        let result = parser.parse();
        assert!(matches!(result, Err(CliError::InvalidValue { .. })));
    }

    #[test]
    fn parse_invalid_thread_count_fails() {
        let parser = CliParser::new(vec![
            "--batch".to_string(),
            "--thread".to_string(),
            "abc".to_string(),
        ]);
        let result = parser.parse();
        assert!(matches!(result, Err(CliError::InvalidValue { .. })));
    }

    #[test]
    fn parse_thread_with_cmd_style() {
        let parser = CliParser::new(vec!["/B".to_string(), "/T".to_string(), "4".to_string()]);

        if let Ok(ParseResult::Config(config)) = parser.parse() {
            assert_eq!(config.scan.thread_count.get(), 4);
        } else {
            panic!("解析失败");
        }
    }

    #[test]
    fn parse_thread_large_value() {
        let parser = CliParser::new(vec![
            "--batch".to_string(),
            "--thread".to_string(),
            "128".to_string(),
        ]);

        if let Ok(ParseResult::Config(config)) = parser.parse() {
            assert_eq!(config.scan.thread_count.get(), 128);
        } else {
            panic!("解析失败");
        }
    }

    // ========================================================================
    // Output Option Tests
    // ========================================================================

    #[test]
    fn parse_output_path_txt() {
        let parser = CliParser::new(vec!["--output".to_string(), "tree.txt".to_string()]);

        if let Ok(ParseResult::Config(config)) = parser.parse() {
            assert_eq!(config.output.output_path, Some(PathBuf::from("tree.txt")));
        } else {
            panic!("解析失败");
        }
    }

    #[test]
    fn parse_output_format_inference() {
        let txt_parser = CliParser::new(vec!["--output".to_string(), "tree.txt".to_string()]);
        if let Ok(ParseResult::Config(config)) = txt_parser.parse() {
            assert_eq!(
                config.output.format,
                OutputFormat::Txt,
                "测试 tree.txt 格式推断"
            );
        } else {
            panic!("解析 --output tree.txt 失败");
        }

        let structured_cases = vec![
            ("tree.json", OutputFormat::Json),
            ("tree.yml", OutputFormat::Yaml),
            ("tree.yaml", OutputFormat::Yaml),
            ("tree.toml", OutputFormat::Toml),
        ];

        for (filename, expected_format) in structured_cases {
            let parser = CliParser::new(vec![
                "--batch".to_string(),
                "--output".to_string(),
                filename.to_string(),
            ]);
            if let Ok(ParseResult::Config(config)) = parser.parse() {
                assert_eq!(
                    config.output.format, expected_format,
                    "测试 {filename} 格式推断"
                );
            } else {
                panic!("解析 --batch --output {filename} 失败");
            }
        }
    }

    #[test]
    fn parse_output_with_full_path() {
        let parser = CliParser::new(vec![
            "--output".to_string(),
            "C:\\output\\tree.txt".to_string(),
        ]);

        if let Ok(ParseResult::Config(config)) = parser.parse() {
            assert_eq!(
                config.output.output_path,
                Some(PathBuf::from("C:\\output\\tree.txt"))
            );
        } else {
            panic!("解析失败");
        }
    }

    #[test]
    fn parse_silent_with_output() {
        let parser = CliParser::new(vec![
            "--silent".to_string(),
            "--output".to_string(),
            "tree.txt".to_string(),
        ]);

        if let Ok(ParseResult::Config(config)) = parser.parse() {
            assert!(config.output.silent);
            assert!(config.output.output_path.is_some());
        } else {
            panic!("解析失败");
        }
    }

    #[test]
    fn parse_output_with_relative_path() {
        let parser = CliParser::new(vec![
            "--output".to_string(),
            "./output/tree.txt".to_string(),
        ]);

        if let Ok(ParseResult::Config(config)) = parser.parse() {
            assert!(config.output.output_path.is_some());
        } else {
            panic!("解析失败");
        }
    }

    // ========================================================================
    // Pattern Matching Tests
    // ========================================================================

    #[test]
    fn parse_include_pattern() {
        let parser = CliParser::new(vec!["--include".to_string(), "*.rs".to_string()]);

        if let Ok(ParseResult::Config(config)) = parser.parse() {
            assert_eq!(config.matching.include_patterns, vec!["*.rs".to_string()]);
        } else {
            panic!("解析失败");
        }
    }

    #[test]
    fn parse_exclude_pattern() {
        let parser = CliParser::new(vec!["--exclude".to_string(), "node_modules".to_string()]);

        if let Ok(ParseResult::Config(config)) = parser.parse() {
            assert_eq!(
                config.matching.exclude_patterns,
                vec!["node_modules".to_string()]
            );
        } else {
            panic!("解析失败");
        }
    }

    #[test]
    fn parse_multiple_include_patterns() {
        let parser = CliParser::new(vec![
            "--include".to_string(),
            "*.rs".to_string(),
            "-m".to_string(),
            "*.toml".to_string(),
        ]);

        if let Ok(ParseResult::Config(config)) = parser.parse() {
            assert_eq!(
                config.matching.include_patterns,
                vec!["*.rs".to_string(), "*.toml".to_string()]
            );
        } else {
            panic!("解析失败");
        }
    }

    #[test]
    fn parse_multiple_exclude_patterns() {
        let parser = CliParser::new(vec![
            "--exclude".to_string(),
            "target".to_string(),
            "/X".to_string(),
            "node_modules".to_string(),
        ]);

        if let Ok(ParseResult::Config(config)) = parser.parse() {
            assert_eq!(
                config.matching.exclude_patterns,
                vec!["target".to_string(), "node_modules".to_string()]
            );
        } else {
            panic!("解析失败");
        }
    }

    #[test]
    fn parse_gitignore_all_styles() {
        for flag in &["--gitignore", "-g", "/G", "/g"] {
            let parser = CliParser::new(vec![flag.to_string()]);
            if let Ok(ParseResult::Config(config)) = parser.parse() {
                assert!(config.scan.respect_gitignore, "测试 {flag}");
            } else {
                panic!("解析 {flag} 失败");
            }
        }
    }

    #[test]
    fn parse_auto_exclude_is_disabled_by_default() {
        let parser = CliParser::new(vec![]);

        if let Ok(ParseResult::Config(config)) = parser.parse() {
            assert!(!config.scan.auto_exclude);
        } else {
            panic!("解析失败");
        }
    }

    #[test]
    fn parse_no_auto_exclude_all_styles() {
        for flag in &["--no-auto-exclude", "/NAE", "/nae"] {
            let parser = CliParser::new(vec![flag.to_string()]);
            if let Ok(ParseResult::Config(config)) = parser.parse() {
                assert!(!config.scan.auto_exclude, "测试 {flag}");
            } else {
                panic!("解析 {flag} 失败");
            }
        }
    }

    #[test]
    fn parse_include_with_complex_pattern() {
        let parser = CliParser::new(vec!["--include".to_string(), "src/**/*.rs".to_string()]);

        if let Ok(ParseResult::Config(config)) = parser.parse() {
            assert_eq!(
                config.matching.include_patterns,
                vec!["src/**/*.rs".to_string()]
            );
        } else {
            panic!("解析失败");
        }
    }

    // ========================================================================
    // Configuration Validation Integration Tests
    // ========================================================================

    #[test]
    fn parse_silent_without_output_fails() {
        let parser = CliParser::new(vec!["--silent".to_string()]);
        let result = parser.parse();
        assert!(result.is_err());
    }

    #[test]
    fn parse_nonexistent_path_fails() {
        let parser = CliParser::new(vec!["C:\\nonexistent\\path\\12345".to_string()]);
        let result = parser.parse();
        assert!(result.is_err(), "不存在的路径应该失败");
    }

    // ========================================================================
    // Rendering Option Tests
    // ========================================================================

    #[test]
    fn parse_full_path_all_styles() {
        for flag in &["--full-path", "-p", "/FP", "/fp"] {
            let parser = CliParser::new(vec![flag.to_string()]);
            if let Ok(ParseResult::Config(config)) = parser.parse() {
                assert_eq!(config.render.path_mode, PathMode::Full, "测试 {flag}");
            } else {
                panic!("解析 {flag} 失败");
            }
        }
    }

    #[test]
    fn parse_size_all_styles() {
        for flag in &["--size", "-s", "/S"] {
            let parser = CliParser::new(vec![flag.to_string()]);
            if let Ok(ParseResult::Config(config)) = parser.parse() {
                assert!(config.render.show_size, "测试 {flag}");
            } else {
                panic!("解析 {flag} 失败");
            }
        }
    }

    #[test]
    fn parse_human_readable_all_styles() {
        for flag in &["--human-readable", "-H", "/HR", "/hr"] {
            let parser = CliParser::new(vec![flag.to_string()]);
            if let Ok(ParseResult::Config(config)) = parser.parse() {
                assert!(config.render.human_readable, "测试 {flag}");
            } else {
                panic!("解析 {flag} 失败");
            }
        }
    }

    #[test]
    fn parse_date_all_styles() {
        for flag in &["--date", "-d", "/DT", "/dt"] {
            let parser = CliParser::new(vec![flag.to_string()]);
            if let Ok(ParseResult::Config(config)) = parser.parse() {
                assert!(config.render.show_date, "测试 {flag}");
            } else {
                panic!("解析 {flag} 失败");
            }
        }
    }

    #[test]
    fn parse_disk_usage_with_batch() {
        for flag in &["--disk-usage", "-u", "/DU", "/du"] {
            let parser = CliParser::new(vec!["--batch".to_string(), flag.to_string()]);
            if let Ok(ParseResult::Config(config)) = parser.parse() {
                assert!(config.render.show_disk_usage, "测试 {flag}");
                assert!(config.batch_mode, "测试 {flag} 应启用 batch 模式");
            } else {
                panic!("解析 --batch {flag} 失败");
            }
        }
    }

    #[test]
    fn parse_no_indent_all_styles() {
        for flag in &["--no-indent", "-i", "/NI", "/ni"] {
            let parser = CliParser::new(vec![flag.to_string()]);
            if let Ok(ParseResult::Config(config)) = parser.parse() {
                assert!(config.render.no_indent, "测试 {flag}");
            } else {
                panic!("解析 {flag} 失败");
            }
        }
    }

    #[test]
    fn parse_reverse_all_styles() {
        for flag in &["--reverse", "-r", "/R", "/r"] {
            let parser = CliParser::new(vec![flag.to_string()]);
            if let Ok(ParseResult::Config(config)) = parser.parse() {
                assert!(config.render.reverse_sort, "测试 {flag}");
            } else {
                panic!("解析 {flag} 失败");
            }
        }
    }

    #[test]
    fn parse_report_all_styles() {
        for flag in &["--report", "-e", "/RP", "/rp"] {
            let parser = CliParser::new(vec![flag.to_string()]);
            if let Ok(ParseResult::Config(config)) = parser.parse() {
                assert!(config.render.show_report, "测试 {flag}");
            } else {
                panic!("解析 {flag} 失败");
            }
        }
    }

    #[test]
    fn parse_no_win_banner_all_styles() {
        for flag in &["--no-win-banner", "-N", "/NB", "/nb"] {
            let parser = CliParser::new(vec![flag.to_string()]);
            if let Ok(ParseResult::Config(config)) = parser.parse() {
                assert!(config.render.no_win_banner, "测试 {flag}");
            } else {
                panic!("解析 {flag} 失败");
            }
        }
    }

    // ========================================================================
    // Help Text Tests
    // ========================================================================

    #[test]
    fn help_text_contains_all_options() {
        let help = help_text();
        assert!(help.contains("--help"));
        assert!(help.contains("--batch"));
        assert!(help.contains("--files"));
        assert!(help.contains("--ascii"));
        assert!(help.contains("--level"));
        assert!(help.contains("--output"));
        assert!(help.contains("--thread"));
        assert!(help.contains("--gitignore"));
        assert!(help.contains("--no-auto-exclude"));
        assert!(help.contains("--include"));
        assert!(help.contains("--exclude"));
        assert!(help.contains("--silent"));
        assert!(help.contains("--reverse"));
        assert!(help.contains("--all"));
        assert!(help.contains("--no-win-banner"));
        assert!(help.contains("--disk-usage"));
        assert!(help.contains("--human-readable"));
        assert!(help.contains("--date"));
        assert!(help.contains("--size"));
        assert!(help.contains("--full-path"));
        assert!(help.contains("--no-indent"));
        assert!(help.contains("--report"));
        assert!(help.contains("requires --batch"));
    }

    #[test]
    fn help_text_matches_independent_alias_snapshot_and_current_defaults() {
        const EXPECTED_ALIASES: &[&str] = &[
            "--help",
            "-h",
            "/?",
            "--version",
            "-v",
            "/V",
            "--files",
            "-f",
            "/F",
            "--full-path",
            "-p",
            "/FP",
            "--size",
            "-s",
            "/S",
            "--human-readable",
            "-H",
            "/HR",
            "--date",
            "-d",
            "/DT",
            "--disk-usage",
            "-u",
            "/DU",
            "--ascii",
            "-a",
            "/A",
            "--no-indent",
            "-i",
            "/NI",
            "--reverse",
            "-r",
            "/R",
            "--level",
            "-L",
            "/L",
            "--include",
            "-m",
            "/M",
            "--exclude",
            "-I",
            "/X",
            "--gitignore",
            "-g",
            "/G",
            "--auto-exclude",
            "/AE",
            "--no-auto-exclude",
            "/NAE",
            "--all",
            "-k",
            "/AL",
            "--report",
            "-e",
            "/RP",
            "--no-win-banner",
            "-N",
            "/NB",
            "--silent",
            "-l",
            "/SI",
            "--output",
            "-o",
            "/O",
            "--format",
            "/FMT",
            "--errors",
            "-E",
            "/ERR",
            "--batch",
            "-b",
            "/B",
            "--thread",
            "-t",
            "/T",
        ];

        let help = help_text();
        let option_lines: Vec<&str> = help
            .lines()
            .skip_while(|line| *line != "Options:")
            .skip(1)
            .take_while(|line| !line.is_empty())
            .collect();
        let actual_aliases: Vec<&str> = option_lines
            .iter()
            .flat_map(|line| {
                line.split_whitespace()
                    .take_while(|token| {
                        token.starts_with('-') || token.starts_with('/') || token.starts_with('<')
                    })
                    .filter(|token| !token.starts_with('<'))
                    .map(|token| token.trim_end_matches(','))
            })
            .collect();

        assert_eq!(actual_aliases, EXPECTED_ALIASES);

        let thread_line = option_lines
            .iter()
            .find(|line| line.split_whitespace().any(|token| token == "--thread,"))
            .expect("thread option line");
        assert!(thread_line.contains(&format!("default: {}", ScanOptions::default().thread_count)));
        assert!(
            help.lines()
                .any(|line| { line.contains("--format") && line.contains("default: text") })
        );
        assert!(
            help.lines()
                .any(|line| { line.contains("--errors") && line.contains("default: warn") })
        );
        assert!(
            help.lines().any(|line| {
                line.contains("--auto-exclude") && line.contains("default: disabled")
            })
        );
    }

    #[test]
    fn help_text_contains_usage() {
        let help = help_text();
        assert!(help.contains("Usage"));
        assert!(help.contains("treepp"));
        assert!(help.contains("PATH"));
        assert!(help.contains("OPTIONS"));
    }

    #[test]
    fn version_text_matches_current_package_version() {
        assert_eq!(
            version_text(),
            concat!("treepp ", env!("CARGO_PKG_VERSION"))
        );
    }

    // ========================================================================
    // Path Position Tests
    // ========================================================================

    #[test]
    fn parse_multiple_paths_fails() {
        let parser = CliParser::new(vec!["path1".to_string(), "path2".to_string()]);
        let result = parser.parse();

        assert!(matches!(result, Err(CliError::MultiplePaths { .. })));

        if let Err(CliError::MultiplePaths { paths }) = result {
            assert_eq!(paths.len(), 2);
            assert_eq!(paths[0], "path1");
            assert_eq!(paths[1], "path2");
        }
    }

    #[test]
    fn parse_three_paths_fails() {
        let parser = CliParser::new(vec![
            "path1".to_string(),
            "path2".to_string(),
            "path3".to_string(),
        ]);
        let result = parser.parse();

        assert!(matches!(result, Err(CliError::MultiplePaths { .. })));

        if let Err(CliError::MultiplePaths { paths }) = result {
            assert_eq!(paths.len(), 3);
        }
    }

    #[test]
    fn parse_only_options_uses_default_path() {
        let parser = CliParser::new(vec!["/F".to_string()]);
        let result = parser.parse();

        assert!(result.is_ok(), "只有选项无路径应该成功（使用当前目录）");
    }

    #[test]
    fn parse_path_between_options() {
        let temp_dir = create_temp_dir();
        let parser = CliParser::new(vec![
            "/F".to_string(),
            temp_dir.path().to_string_lossy().to_string(),
            "--ascii".to_string(),
        ]);

        let result = parser.parse();
        assert!(result.is_ok(), "路径在选项之间应该成功");
    }

    // ========================================================================
    // Edge Case Tests
    // ========================================================================

    #[test]
    fn parse_empty_string_arg_fails() {
        let parser = CliParser::new(vec!["".to_string()]);
        let result = parser.parse();
        assert!(result.is_err());
    }

    #[test]
    fn parse_whitespace_only_arg_fails() {
        let parser = CliParser::new(vec!["   ".to_string()]);
        let result = parser.parse();
        assert!(result.is_err());
    }

    #[test]
    fn parse_dash_only_fails() {
        let parser = CliParser::new(vec!["-".to_string()]);
        let result = parser.parse();
        assert!(matches!(result, Err(CliError::UnknownOption { .. })));
    }

    #[test]
    fn parse_double_dash_only_uses_default_path() {
        let parser = CliParser::new(vec!["--".to_string()]);
        let result = parser.parse();
        assert!(matches!(result, Ok(ParseResult::Config(_))));
    }

    #[test]
    fn parse_slash_only_fails() {
        let parser = CliParser::new(vec!["/".to_string()]);
        let result = parser.parse();
        assert!(matches!(result, Err(CliError::UnknownOption { .. })));
    }

    #[test]
    fn parse_unicode_path() {
        let temp_dir = create_temp_dir();
        let unicode_dir = temp_dir.path().join("测试目录");
        std::fs::create_dir(&unicode_dir).expect("创建目录失败");

        let parser = CliParser::new(vec![
            unicode_dir.to_string_lossy().to_string(),
            "/F".to_string(),
        ]);
        let result = parser.parse();

        assert!(result.is_ok(), "Unicode 路径应该成功: {:?}", result);
    }

    #[test]
    fn parse_unicode_path_with_special_chars() {
        let temp_dir = create_temp_dir();
        let special_dir = temp_dir.path().join("テスト_フォルダ");
        std::fs::create_dir(&special_dir).expect("创建目录失败");

        let parser = CliParser::new(vec![special_dir.to_string_lossy().to_string()]);
        let result = parser.parse();

        assert!(result.is_ok(), "特殊 Unicode 路径应该成功: {:?}", result);
    }

    // ========================================================================
    // Complex Scenario Tests
    // ========================================================================

    #[test]
    fn parse_complex_command_line() {
        let temp_dir = create_temp_dir();
        let parser = parser_with_temp_dir(
            &temp_dir,
            vec![
                "/B",
                "/F",
                "-a",
                "--level",
                "5",
                "-s",
                "-H",
                "-r",
                "--include",
                "*.rs",
                "--exclude",
                "target",
                "-g",
                "--report",
                "-N",
                "--thread",
                "4",
                "--disk-usage",
            ],
        );

        if let Ok(ParseResult::Config(config)) = parser.parse() {
            assert!(config.batch_mode);
            assert!(config.scan.show_files);
            assert_eq!(config.render.charset, CharsetMode::Ascii);
            assert_eq!(config.scan.max_depth, Some(5));
            assert!(config.render.show_size);
            assert!(config.render.human_readable);
            assert!(config.render.reverse_sort);
            assert_eq!(config.matching.include_patterns, vec!["*.rs"]);
            assert_eq!(config.matching.exclude_patterns, vec!["target"]);
            assert!(config.scan.respect_gitignore);
            assert!(config.render.show_report);
            assert!(config.render.no_win_banner);
            assert_eq!(config.scan.thread_count.get(), 4);
            assert!(config.render.show_disk_usage);
        } else {
            panic!("复杂命令行解析失败");
        }
    }

    #[test]
    fn parse_minimal_output_scenario() {
        let temp_dir = create_temp_dir();
        let output_file = temp_dir.path().join("output.json");

        let parser = parser_with_temp_dir(
            &temp_dir,
            vec![
                "--batch",
                "--output",
                output_file.to_str().unwrap(),
                "--silent",
                "/F",
            ],
        );

        if let Ok(ParseResult::Config(config)) = parser.parse() {
            assert!(config.batch_mode);
            assert!(config.output.silent);
            assert!(config.output.output_path.is_some());
            assert_eq!(config.output.format, OutputFormat::Json);
        } else {
            panic!("解析失败");
        }
    }

    #[test]
    fn parse_all_rendering_options_combined() {
        let parser = CliParser::new(vec![
            "--ascii".to_string(),
            "--size".to_string(),
            "--human-readable".to_string(),
            "--date".to_string(),
            "--no-indent".to_string(),
            "--reverse".to_string(),
            "--report".to_string(),
            "--no-win-banner".to_string(),
            "--full-path".to_string(),
        ]);

        if let Ok(ParseResult::Config(config)) = parser.parse() {
            assert_eq!(config.render.charset, CharsetMode::Ascii);
            assert!(config.render.show_size);
            assert!(config.render.human_readable);
            assert!(config.render.show_date);
            assert!(config.render.no_indent);
            assert!(config.render.reverse_sort);
            assert!(config.render.show_report);
            assert!(config.render.no_win_banner);
            assert_eq!(config.render.path_mode, PathMode::Full);
        } else {
            panic!("解析失败");
        }
    }

    // ========================================================================
    // is_option_like Tests
    // ========================================================================

    #[test]
    fn is_option_like_identifies_options() {
        assert!(CliParser::is_option_like("-f"));
        assert!(CliParser::is_option_like("--files"));
        assert!(CliParser::is_option_like("/F"));
        assert!(CliParser::is_option_like("/?"));
        assert!(CliParser::is_option_like("-"));
        assert!(CliParser::is_option_like("--"));
        assert!(CliParser::is_option_like("/"));
    }

    #[test]
    fn is_option_like_identifies_non_options() {
        assert!(!CliParser::is_option_like("path"));
        assert!(!CliParser::is_option_like("C:\\dir"));
        assert!(!CliParser::is_option_like("file.txt"));
        assert!(!CliParser::is_option_like(""));
        assert!(!CliParser::is_option_like("123"));
        assert!(!CliParser::is_option_like("src/main.rs"));
    }

    // ========================================================================
    // from_env Tests
    // ========================================================================

    #[test]
    fn from_env_creates_parser() {
        let _parser = CliParser::from_env();
    }

    // ========================================================================
    // Path Explicit Set Tests
    // ========================================================================

    #[test]
    fn path_explicitly_set_when_specified() {
        let temp_dir = create_temp_dir();
        let path_str = temp_dir.path().to_string_lossy().to_string();

        let parser = CliParser::new(vec![path_str]);
        let result = parser.parse();

        if let Ok(ParseResult::Config(config)) = result {
            assert!(config.path_explicitly_set);
        } else {
            panic!("解析应成功");
        }
    }

    #[test]
    fn path_not_explicitly_set_when_omitted() {
        let parser = CliParser::new(vec![]);
        let result = parser.parse();

        if let Ok(ParseResult::Config(config)) = result {
            assert!(!config.path_explicitly_set);
        } else {
            panic!("解析应成功");
        }
    }

    #[test]
    fn path_explicitly_set_with_dot() {
        let parser = CliParser::new(vec![".".to_string()]);
        let result = parser.parse();

        if let Ok(ParseResult::Config(config)) = result {
            assert!(config.path_explicitly_set);
        } else {
            panic!("解析应成功");
        }
    }

    // ========================================================================
    // Batch Mode Tests
    // ========================================================================

    #[test]
    fn parse_batch_flag_cmd_style() {
        let parser = CliParser::new(vec!["/B".to_string()]);
        if let Ok(ParseResult::Config(config)) = parser.parse() {
            assert!(config.batch_mode);
        } else {
            panic!("解析失败");
        }
    }

    #[test]
    fn parse_batch_flag_cmd_style_lowercase() {
        let parser = CliParser::new(vec!["/b".to_string()]);
        if let Ok(ParseResult::Config(config)) = parser.parse() {
            assert!(config.batch_mode);
        } else {
            panic!("解析失败");
        }
    }

    #[test]
    fn parse_batch_flag_short_style() {
        let parser = CliParser::new(vec!["-b".to_string()]);
        if let Ok(ParseResult::Config(config)) = parser.parse() {
            assert!(config.batch_mode);
        } else {
            panic!("解析失败");
        }
    }

    #[test]
    fn parse_batch_flag_long_style() {
        let parser = CliParser::new(vec!["--batch".to_string()]);
        if let Ok(ParseResult::Config(config)) = parser.parse() {
            assert!(config.batch_mode);
        } else {
            panic!("解析失败");
        }
    }

    #[test]
    fn parse_thread_without_batch_fails() {
        let parser = CliParser::new(vec!["--thread".to_string(), "4".to_string()]);
        let result = parser.parse();
        assert!(result.is_err());

        if let Err(CliError::ConflictingOptions { opt_a, opt_b }) = result {
            assert!(opt_a.contains("thread"));
            assert!(opt_b.contains("batch"));
        } else {
            panic!("期望 ConflictingOptions 错误");
        }
    }

    #[test]
    fn parse_thread_with_batch_succeeds() {
        let parser = CliParser::new(vec![
            "--batch".to_string(),
            "--thread".to_string(),
            "4".to_string(),
        ]);
        let result = parser.parse();
        assert!(result.is_ok());

        if let Ok(ParseResult::Config(config)) = result {
            assert!(config.batch_mode);
            assert_eq!(config.scan.thread_count.get(), 4);
        }
    }

    #[test]
    fn parse_disk_usage_without_batch_fails() {
        let parser = CliParser::new(vec!["--disk-usage".to_string()]);
        let result = parser.parse();
        assert!(result.is_err());
    }

    #[test]
    fn parse_disk_usage_with_batch_succeeds() {
        let parser = CliParser::new(vec!["--batch".to_string(), "--disk-usage".to_string()]);
        let result = parser.parse();
        assert!(result.is_ok());

        if let Ok(ParseResult::Config(config)) = result {
            assert!(config.batch_mode);
            assert!(config.render.show_disk_usage);
        }
    }

    #[test]
    fn parse_json_output_without_batch_fails() {
        let parser = CliParser::new(vec!["--output".to_string(), "tree.json".to_string()]);
        let result = parser.parse();
        assert!(result.is_err());
    }

    #[test]
    fn parse_json_output_with_batch_succeeds() {
        let parser = CliParser::new(vec![
            "--batch".to_string(),
            "--output".to_string(),
            "tree.json".to_string(),
        ]);
        let result = parser.parse();
        assert!(result.is_ok());

        if let Ok(ParseResult::Config(config)) = result {
            assert!(config.batch_mode);
            assert_eq!(config.output.format, OutputFormat::Json);
        }
    }

    #[test]
    fn parse_txt_output_without_batch_succeeds() {
        let parser = CliParser::new(vec!["--output".to_string(), "tree.txt".to_string()]);
        let result = parser.parse();
        assert!(result.is_ok());

        if let Ok(ParseResult::Config(config)) = result {
            assert!(!config.batch_mode);
            assert_eq!(config.output.format, OutputFormat::Txt);
        }
    }

    #[test]
    fn parse_batch_with_multiple_options() {
        let temp_dir = create_temp_dir();
        let parser = parser_with_temp_dir(
            &temp_dir,
            vec!["/B", "/F", "/DU", "-t", "16", "-o", "tree.json"],
        );

        if let Ok(ParseResult::Config(config)) = parser.parse() {
            assert!(config.batch_mode);
            assert!(config.scan.show_files);
            assert!(config.render.show_disk_usage);
            assert_eq!(config.scan.thread_count.get(), 16);
            assert_eq!(config.output.format, OutputFormat::Json);
        } else {
            panic!("解析失败");
        }
    }

    #[test]
    fn parse_defaults_to_stream_mode() {
        let parser = CliParser::new(vec!["/F".to_string()]);
        if let Ok(ParseResult::Config(config)) = parser.parse() {
            assert!(!config.batch_mode);
        } else {
            panic!("解析失败");
        }
    }

    // ========================================================================
    // Additional Coverage Tests
    // ========================================================================

    #[test]
    fn parse_yaml_output_with_batch() {
        let parser = CliParser::new(vec![
            "--batch".to_string(),
            "--output".to_string(),
            "tree.yaml".to_string(),
        ]);
        let result = parser.parse();
        assert!(result.is_ok());

        if let Ok(ParseResult::Config(config)) = result {
            assert_eq!(config.output.format, OutputFormat::Yaml);
        }
    }

    #[test]
    fn parse_toml_output_with_batch() {
        let parser = CliParser::new(vec![
            "--batch".to_string(),
            "--output".to_string(),
            "tree.toml".to_string(),
        ]);
        let result = parser.parse();
        assert!(result.is_ok());

        if let Ok(ParseResult::Config(config)) = result {
            assert_eq!(config.output.format, OutputFormat::Toml);
        }
    }

    #[test]
    fn parse_mixed_include_exclude_patterns() {
        let parser = CliParser::new(vec![
            "--include".to_string(),
            "*.rs".to_string(),
            "--exclude".to_string(),
            "target".to_string(),
            "-m".to_string(),
            "*.toml".to_string(),
            "/X".to_string(),
            ".git".to_string(),
        ]);

        if let Ok(ParseResult::Config(config)) = parser.parse() {
            assert_eq!(config.matching.include_patterns.len(), 2);
            assert_eq!(config.matching.exclude_patterns.len(), 2);
            assert!(
                config
                    .matching
                    .include_patterns
                    .contains(&"*.rs".to_string())
            );
            assert!(
                config
                    .matching
                    .include_patterns
                    .contains(&"*.toml".to_string())
            );
            assert!(
                config
                    .matching
                    .exclude_patterns
                    .contains(&"target".to_string())
            );
            assert!(
                config
                    .matching
                    .exclude_patterns
                    .contains(&".git".to_string())
            );
        } else {
            panic!("解析失败");
        }
    }

    #[test]
    fn parse_equals_syntax_empty_value() {
        let parser = CliParser::new(vec!["--level=".to_string()]);
        let result = parser.parse();
        assert!(matches!(result, Err(CliError::InvalidValue { .. })));
    }

    #[test]
    fn parse_float_level_fails() {
        let parser = CliParser::new(vec!["--level".to_string(), "3.14".to_string()]);
        let result = parser.parse();
        assert!(matches!(result, Err(CliError::InvalidValue { .. })));
    }

    #[test]
    fn parse_overflow_level() {
        let parser = CliParser::new(vec![
            "--level".to_string(),
            "99999999999999999999999999999".to_string(),
        ]);
        let result = parser.parse();
        assert!(matches!(result, Err(CliError::InvalidValue { .. })));
    }

    #[test]
    fn parse_batch_order_independent() {
        let parser1 = CliParser::new(vec![
            "--batch".to_string(),
            "--thread".to_string(),
            "4".to_string(),
        ]);
        let parser2 = CliParser::new(vec![
            "--thread".to_string(),
            "4".to_string(),
            "--batch".to_string(),
        ]);

        let result1 = parser1.parse();
        let result2 = parser2.parse();

        assert!(result1.is_ok());
        assert!(result2.is_ok());
    }

    #[test]
    fn parse_size_and_human_readable_combined() {
        let parser = CliParser::new(vec!["--size".to_string(), "--human-readable".to_string()]);

        if let Ok(ParseResult::Config(config)) = parser.parse() {
            assert!(config.render.show_size);
            assert!(config.render.human_readable);
        } else {
            panic!("解析失败");
        }
    }

    #[test]
    fn parse_cmd_style_thread_lowercase() {
        let parser = CliParser::new(vec!["/b".to_string(), "/t".to_string(), "8".to_string()]);

        if let Ok(ParseResult::Config(config)) = parser.parse() {
            assert!(config.batch_mode);
            assert_eq!(config.scan.thread_count.get(), 8);
        } else {
            panic!("解析失败");
        }
    }

    #[test]
    fn parse_with_path_at_end() {
        let temp_dir = create_temp_dir();
        let path_str = temp_dir.path().to_string_lossy().to_string();

        let parser = CliParser::new(vec!["/F".to_string(), "--ascii".to_string(), path_str]);

        if let Ok(ParseResult::Config(config)) = parser.parse() {
            assert!(config.scan.show_files);
            assert_eq!(config.render.charset, CharsetMode::Ascii);
            assert!(config.path_explicitly_set);
        } else {
            panic!("解析失败");
        }
    }

    #[test]
    fn parse_with_path_at_beginning() {
        let temp_dir = create_temp_dir();
        let path_str = temp_dir.path().to_string_lossy().to_string();

        let parser = CliParser::new(vec![path_str, "/F".to_string(), "--ascii".to_string()]);

        if let Ok(ParseResult::Config(config)) = parser.parse() {
            assert!(config.scan.show_files);
            assert_eq!(config.render.charset, CharsetMode::Ascii);
            assert!(config.path_explicitly_set);
        } else {
            panic!("解析失败");
        }
    }

    #[test]
    fn parse_multiple_different_flags() {
        let parser = CliParser::new(vec![
            "/F".to_string(),
            "/A".to_string(),
            "/S".to_string(),
            "/HR".to_string(),
            "/R".to_string(),
        ]);

        if let Ok(ParseResult::Config(config)) = parser.parse() {
            assert!(config.scan.show_files);
            assert_eq!(config.render.charset, CharsetMode::Ascii);
            assert!(config.render.show_size);
            assert!(config.render.human_readable);
            assert!(config.render.reverse_sort);
        } else {
            panic!("解析失败");
        }
    }

    #[test]
    fn parse_all_flag_cmd_style() {
        let parser = CliParser::new(vec!["/AL".to_string()]);
        if let Ok(ParseResult::Config(config)) = parser.parse() {
            assert!(config.scan.show_hidden);
        } else {
            panic!("解析失败");
        }
    }

    #[test]
    fn parse_all_flag_cmd_style_lowercase() {
        let parser = CliParser::new(vec!["/al".to_string()]);
        if let Ok(ParseResult::Config(config)) = parser.parse() {
            assert!(config.scan.show_hidden);
        } else {
            panic!("解析失败");
        }
    }

    #[test]
    fn parse_all_flag_short_style() {
        let parser = CliParser::new(vec!["-k".to_string()]);
        if let Ok(ParseResult::Config(config)) = parser.parse() {
            assert!(config.scan.show_hidden);
        } else {
            panic!("解析失败");
        }
    }

    #[test]
    fn parse_all_flag_long_style() {
        let parser = CliParser::new(vec!["--all".to_string()]);
        if let Ok(ParseResult::Config(config)) = parser.parse() {
            assert!(config.scan.show_hidden);
        } else {
            panic!("解析失败");
        }
    }
}
