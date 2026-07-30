//! Exact text-compatibility contracts shared by the native Windows matrix.
//!
//! Renderer Unicode and ASCII UTF-8 bytes are frozen in unit-test goldens.
//! The live process matrix uses native `/A`, whose connectors are independent
//! of the inherited console output code page; localized native process bytes
//! are decoded strictly by the OEM layer before entering the comparator below.
//! The only permitted text differences are CRLF versus LF and the precisely
//! anchored volatile serial token on the second logical line.

mod common;

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use common::ProcessResult;
use local_encoding_ng::{Encoder, Encoding};
use regex::Regex;
use tempfile::TempDir;

const COMPARATOR_FIXTURE: &str = concat!(
    "Folder PATH listing for volume FIXTURE  \n",
    "Volume serial number is 12345678 ABCD:EF01\n",
    "C:\\FIXTURE\n",
    "│   root.txt\n",
    "│   \n",
    "├───alpha\n",
    "│   │   nested.txt\n",
    "│   │   \n",
    "│   └───child\n",
    "└───omega\n",
);

fn process_result(text: &str) -> ProcessResult {
    ProcessResult {
        code: 0,
        stdout: text.as_bytes().to_vec(),
        stderr: Vec::new(),
    }
}

fn canonicalize_permitted_differences(text: &str) -> Result<String, String> {
    let normalized = text.replace("\r\n", "\n");
    let mut lines: Vec<String> = normalized.split('\n').map(str::to_owned).collect();
    let serial_pattern = Regex::new(r"^(.*?)([0-9A-F]{8})( [0-9A-F]{4}:[0-9A-F]{4})$")
        .map_err(|error| format!("failed to construct serial-line pattern: {error}"))?;

    if let Some(serial_line) = lines.get_mut(1) {
        let replacement = serial_pattern
            .captures(serial_line)
            .map(|captures| format!("{}<SERIAL>{}", &captures[1], &captures[3]));
        if let Some(replacement) = replacement {
            *serial_line = replacement;
        }
    }

    Ok(lines.join("\n"))
}

fn first_character_difference(left: &str, right: &str) -> usize {
    left.chars()
        .zip(right.chars())
        .position(|(left, right)| left != right)
        .unwrap_or_else(|| left.chars().count().min(right.chars().count()))
}

/// Both stdout buffers must contain strict UTF-8 for text that has already
/// been decoded to Unicode. The native OEM layer must establish this invariant
/// before invoking the comparator.
fn compare_native_stdout(
    native: &ProcessResult,
    candidate: &ProcessResult,
    context: &str,
) -> Result<(), String> {
    let native_text = std::str::from_utf8(&native.stdout)
        .map_err(|error| format!("{context}: native stdout is not strict UTF-8: {error}"))?;
    let candidate_text = std::str::from_utf8(&candidate.stdout)
        .map_err(|error| format!("{context}: candidate stdout is not strict UTF-8: {error}"))?;
    let native_canonical = canonicalize_permitted_differences(native_text)
        .map_err(|error| format!("{context}: native canonicalization failed: {error}"))?;
    let candidate_canonical = canonicalize_permitted_differences(candidate_text)
        .map_err(|error| format!("{context}: candidate canonicalization failed: {error}"))?;

    if native_canonical == candidate_canonical {
        return Ok(());
    }

    let difference = first_character_difference(&native_canonical, &candidate_canonical);
    Err(format!(
        "{context}: stdout differs at character {difference}; \
         native={native_canonical:?}; candidate={candidate_canonical:?}"
    ))
}

fn assert_native_compatible(native: &ProcessResult, candidate: &ProcessResult, context: &str) {
    compare_native_stdout(native, candidate, context)
        .unwrap_or_else(|diagnostic| panic!("{diagnostic}"));
}

fn native_tree_binary() -> Result<PathBuf, String> {
    let system_root =
        env::var_os("SystemRoot").ok_or_else(|| "SystemRoot is not defined".to_string())?;
    let binary = PathBuf::from(system_root).join("System32").join("tree.com");
    if !binary.is_file() {
        return Err(format!(
            "native tree binary is not a file: {}",
            binary.display()
        ));
    }
    Ok(binary)
}

fn run_native_tree(binary: &Path, cwd: &Path, args: &[&str], root: &Path) -> ProcessResult {
    let output = Command::new(binary)
        .current_dir(cwd)
        .args(args)
        .arg(root)
        .output()
        .unwrap_or_else(|error| panic!("failed to launch {}: {error}", binary.display()));
    let code = output
        .status
        .code()
        .expect("native tree must terminate with an exit code");
    let stdout = Encoding::OEM
        .to_string(&output.stdout)
        .unwrap_or_else(|error| panic!("native tree stdout is invalid system OEM text: {error}"))
        .into_bytes();
    let stderr = Encoding::OEM
        .to_string(&output.stderr)
        .unwrap_or_else(|error| panic!("native tree stderr is invalid system OEM text: {error}"))
        .into_bytes();
    ProcessResult {
        code,
        stdout,
        stderr,
    }
}

#[test]
fn comparator_accepts_only_documented_differences() {
    let identical = process_result(COMPARATOR_FIXTURE);
    assert_native_compatible(
        &identical,
        &process_result(COMPARATOR_FIXTURE),
        "identical-lf",
    );

    let native_crlf = process_result(&COMPARATOR_FIXTURE.replace('\n', "\r\n"));
    assert!(compare_native_stdout(&native_crlf, &identical, "native-crlf-candidate-lf").is_ok());

    let changed_serial = COMPARATOR_FIXTURE.replacen("12345678", "89ABCDEF", 1);
    assert!(
        compare_native_stdout(
            &identical,
            &process_result(&changed_serial),
            "anchored-uppercase-serial-token",
        )
        .is_ok()
    );

    let old_shape = COMPARATOR_FIXTURE.replacen(
        "Volume serial number is 12345678 ABCD:EF01",
        "Volume serial number is unavailable",
        1,
    );
    assert!(
        compare_native_stdout(
            &process_result(&old_shape),
            &process_result(&old_shape),
            "identical-older-serial-shape",
        )
        .is_ok()
    );
}

#[test]
fn comparator_rejects_every_unpermitted_mutation() {
    let native = process_result(COMPARATOR_FIXTURE);
    let without_first_banner = COMPARATOR_FIXTURE
        .strip_prefix("Folder PATH listing for volume FIXTURE  \n")
        .expect("fixture starts with first banner line")
        .to_string();
    let without_second_banner =
        COMPARATOR_FIXTURE.replacen("Volume serial number is 12345678 ABCD:EF01\n", "", 1);
    let swapped_siblings = COMPARATOR_FIXTURE.replace(
        "├───alpha\n│   │   nested.txt\n│   │   \n│   └───child\n└───omega\n",
        "└───omega\n├───alpha\n│   │   nested.txt\n│   │   \n│   └───child\n",
    );
    let banner_skipped = COMPARATOR_FIXTURE
        .split_once('\n')
        .and_then(|(_, rest)| rest.split_once('\n'))
        .map(|(_, rest)| rest.to_string())
        .expect("fixture has two banner lines");

    let cases = [
        (
            "volume-banner-character",
            COMPARATOR_FIXTURE.replacen("FIXTURE  ", "FIXTURX  ", 1),
        ),
        ("delete-first-banner-line", without_first_banner),
        ("delete-second-banner-line", without_second_banner),
        (
            "serial-prefix-character",
            COMPARATOR_FIXTURE.replacen("number is", "number ix", 1),
        ),
        (
            "serial-suffix-character",
            COMPARATOR_FIXTURE.replacen("ABCD:EF01", "ABCD:EF02", 1),
        ),
        (
            "lowercase-serial-token",
            COMPARATOR_FIXTURE.replacen("12345678", "1234abcd", 1),
        ),
        (
            "seven-character-serial-token",
            COMPARATOR_FIXTURE.replacen("12345678", "1234567", 1),
        ),
        (
            "nine-character-serial-token",
            COMPARATOR_FIXTURE.replacen("12345678", "123456789", 1),
        ),
        (
            "serial-shape-on-first-line",
            COMPARATOR_FIXTURE.replacen(
                "Folder PATH listing for volume FIXTURE  ",
                "Folder PATH listing for volume FIXTURE  89ABCDEF ABCD:EF01",
                1,
            ),
        ),
        (
            "serial-shape-on-third-line",
            COMPARATOR_FIXTURE.replacen("C:\\FIXTURE", "C:\\FIXTURE 89ABCDEF ABCD:EF01", 1),
        ),
        (
            "isolated-carriage-return",
            COMPARATOR_FIXTURE.replacen("C:\\FIXTURE\n", "C:\\FIXTURE\rROOT\n", 1),
        ),
        (
            "branch-connector",
            COMPARATOR_FIXTURE.replacen("├───alpha", "└───alpha", 1),
        ),
        (
            "last-branch-connector",
            COMPARATOR_FIXTURE.replacen("└───omega", "├───omega", 1),
        ),
        (
            "remove-horizontal-bar",
            COMPARATOR_FIXTURE.replacen("├───alpha", "├──alpha", 1),
        ),
        (
            "add-horizontal-bar",
            COMPARATOR_FIXTURE.replacen("├───alpha", "├────alpha", 1),
        ),
        (
            "remove-indent-space",
            COMPARATOR_FIXTURE.replacen("│   │   nested.txt", "│  │   nested.txt", 1),
        ),
        (
            "add-indent-space",
            COMPARATOR_FIXTURE.replacen("│   │   nested.txt", "│    │   nested.txt", 1),
        ),
        (
            "remove-trailing-whitespace",
            COMPARATOR_FIXTURE.replacen("│   \n", "│\n", 1),
        ),
        (
            "add-trailing-whitespace",
            COMPARATOR_FIXTURE.replacen("│   \n", "│    \n", 1),
        ),
        (
            "remove-file-separator-line",
            COMPARATOR_FIXTURE.replacen("│   root.txt\n│   \n", "│   root.txt\n", 1),
        ),
        (
            "add-empty-line",
            COMPARATOR_FIXTURE.replacen("└───omega\n", "\n└───omega\n", 1),
        ),
        ("swap-sibling-lines", swapped_siblings),
        (
            "remove-final-newline",
            COMPARATOR_FIXTURE
                .strip_suffix('\n')
                .expect("fixture has a final newline")
                .to_string(),
        ),
        (
            "add-second-final-newline",
            format!("{COMPARATOR_FIXTURE}\n"),
        ),
        ("banner-skipped-candidate", banner_skipped),
    ];

    for (case, mutation) in cases {
        let diagnostic = compare_native_stdout(&native, &process_result(&mutation), case)
            .expect_err("an undocumented mutation must be rejected");
        assert!(diagnostic.contains(case), "{diagnostic}");
    }
}

#[test]
fn comparator_preserves_empty_lines_trailing_spaces_and_final_newline() {
    let native = process_result(COMPARATOR_FIXTURE);
    for (case, mutation) in [
        (
            "separator-line-is-data",
            COMPARATOR_FIXTURE.replacen("│   root.txt\n│   \n", "│   root.txt\n", 1),
        ),
        (
            "banner-trailing-spaces-are-data",
            COMPARATOR_FIXTURE.replacen("FIXTURE  \n", "FIXTURE \n", 1),
        ),
        (
            "required-final-newline-is-data",
            COMPARATOR_FIXTURE
                .strip_suffix('\n')
                .expect("fixture has a final newline")
                .to_string(),
        ),
        (
            "extra-final-newline-is-data",
            format!("{COMPARATOR_FIXTURE}\n"),
        ),
    ] {
        let diagnostic = compare_native_stdout(&native, &process_result(&mutation), case)
            .expect_err("complete text evidence must be preserved");
        assert!(diagnostic.contains(case), "{diagnostic}");
    }
}

#[test]
fn comparator_rejects_invalid_utf8_on_either_side() {
    let valid = process_result(COMPARATOR_FIXTURE);
    let invalid_native = ProcessResult {
        code: 0,
        stdout: vec![0xff],
        stderr: Vec::new(),
    };
    let native_diagnostic =
        compare_native_stdout(&invalid_native, &valid, "invalid-native").unwrap_err();
    assert!(native_diagnostic.contains("invalid-native"));
    assert!(native_diagnostic.contains("native stdout"));

    let invalid_candidate = ProcessResult {
        code: 0,
        stdout: vec![0xff],
        stderr: Vec::new(),
    };
    let candidate_diagnostic =
        compare_native_stdout(&valid, &invalid_candidate, "invalid-candidate").unwrap_err();
    assert!(candidate_diagnostic.contains("invalid-candidate"));
    assert!(candidate_diagnostic.contains("candidate stdout"));
}

#[test]
fn native_tree_precondition_is_available() {
    let binary = native_tree_binary().unwrap_or_else(|diagnostic| panic!("{diagnostic}"));
    let fixture = TempDir::new().expect("create native precondition fixture");
    let status = Command::new(&binary)
        .arg(fixture.path())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap_or_else(|error| panic!("failed to launch {}: {error}", binary.display()));
    assert!(
        status.success(),
        "{} exited unsuccessfully with {:?}",
        binary.display(),
        status.code()
    );
}

#[test]
fn windows_native_matrix() {
    let native_binary = native_tree_binary().unwrap_or_else(|diagnostic| panic!("{diagnostic}"));
    let fixture = TempDir::new().expect("create native compatibility fixture");
    let populated = fixture.path().join("populated");
    let empty = fixture.path().join("empty");
    fs::create_dir_all(populated.join("alpha").join("child"))
        .expect("create nested native fixture");
    fs::create_dir(populated.join("omega")).expect("create sibling native fixture");
    fs::create_dir(&empty).expect("create empty native fixture");
    fs::write(populated.join("root.txt"), b"root").expect("write root fixture file");
    fs::write(populated.join("alpha").join("nested.txt"), b"nested")
        .expect("write nested fixture file");
    let cwd = Path::new(env!("CARGO_MANIFEST_DIR"));

    let mut executed_cases = 0;
    for (fixture_name, root) in [
        ("populated", populated.as_path()),
        ("empty", empty.as_path()),
    ] {
        let root = dunce::canonicalize(root)
            .unwrap_or_else(|error| panic!("canonicalize {fixture_name} fixture: {error}"));
        let root_argument = root
            .to_str()
            .expect("native compatibility fixture path is Unicode");
        // tree.com encodes its default extended connectors according to the
        // inherited console output code page. A redirected UTF-8 console can
        // therefore substitute or corrupt those bytes before an OEM decoder
        // sees them. `/A` is the portable process-level contract; treepp's
        // Unicode connector widths remain covered by exact renderer goldens.
        for (case, native_args, candidate_options) in [
            ("ascii-directories", &["/A"][..], &["/A"][..]),
            ("ascii-files", &["/A", "/F"][..], &["/A", "/F"][..]),
        ] {
            executed_cases += 1;
            let native = run_native_tree(&native_binary, cwd, native_args, &root);
            assert_eq!(
                native.code,
                0,
                "native tree failed for {fixture_name}/{case}: {}",
                String::from_utf8_lossy(&native.stderr)
            );
            assert!(
                native.stderr.is_empty(),
                "native tree wrote stderr for {fixture_name}/{case}: {:?}",
                String::from_utf8_lossy(&native.stderr)
            );

            let mut candidate_args = candidate_options.to_vec();
            candidate_args.push(root_argument);
            let candidate = common::run_treepp(cwd, &candidate_args);
            assert_eq!(
                candidate.code,
                0,
                "treepp failed for {fixture_name}/{case}: {}",
                candidate.stderr_utf8()
            );
            assert!(
                candidate.stderr.is_empty(),
                "treepp wrote stderr for {fixture_name}/{case}: {:?}",
                candidate.stderr_utf8()
            );
            assert_native_compatible(&native, &candidate, &format!("{fixture_name}/{case}"));
        }
    }
    assert_eq!(
        executed_cases, 4,
        "the portable native matrix must execute every declared case"
    );
}

#[test]
fn default_auto_exclude_and_explicit_nae_are_identical() {
    let fixture = TempDir::new().expect("create exclusion fixture");
    for directory in ["build", "node_modules", "target", "visible"] {
        fs::create_dir(fixture.path().join(directory))
            .unwrap_or_else(|error| panic!("create {directory}: {error}"));
    }
    let fixture_path = fixture
        .path()
        .to_str()
        .expect("temporary fixture path is Unicode");
    let cwd = Path::new(env!("CARGO_MANIFEST_DIR"));

    let default = common::run_treepp(cwd, &["/NB", fixture_path]);
    let explicit = common::run_treepp(cwd, &["/NB", "/NAE", fixture_path]);

    assert_eq!(default.code, 0);
    assert_eq!(explicit.code, 0);
    assert_eq!(default.stderr, b"");
    assert_eq!(explicit.stderr, b"");
    assert_eq!(default.stdout, explicit.stdout);

    let stdout = std::str::from_utf8(&default.stdout).expect("candidate stdout is strict UTF-8");
    for directory in ["build", "node_modules", "target", "visible"] {
        assert!(
            stdout.contains(directory),
            "default output omitted {directory}: {stdout:?}"
        );
    }
}
