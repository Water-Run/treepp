//! Process-level scanner error-policy contracts.

mod common;

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use tempfile::TempDir;

const MALFORMED_GITIGNORE: &[u8] = b"local-ignored.txt\n\xff";
const REPORT_PREFIX: &str = "3 directory, 3 files in ";

struct MalformedFixture {
    _temp: TempDir,
    root_argument: String,
    expected_header: String,
    expected_tree: String,
    expected_warning: String,
    expected_strict: String,
}

fn malformed_fixture() -> MalformedFixture {
    let temp = TempDir::new().expect("scanner-error fixture root should be created");
    let root = temp.path().join("fixture-root");
    fs::create_dir_all(root.join("b-visible/z-boundary"))
        .expect("nested scanner-error fixture should be created");
    fs::create_dir(root.join("a-empty")).expect("empty fixture directory should be created");
    fs::write(root.join(".gitignore"), MALFORMED_GITIGNORE)
        .expect("malformed .gitignore should be written");
    fs::write(root.join("keep-root.txt"), b"root").expect("root file should be written");
    fs::write(root.join("local-ignored.txt"), b"fallback")
        .expect("local-rule fallback sentinel should be written");
    fs::write(root.join("omit.log"), b"excluded").expect("excluded file should be written");
    fs::write(root.join("b-visible/keep-child.txt"), b"child")
        .expect("visible child file should be written");
    fs::write(root.join("b-visible/z-boundary/deep-hidden.txt"), b"deep")
        .expect("depth-hidden file should be written");

    let canonical_root = dunce::canonicalize(&root).expect("fixture root should canonicalize");
    let root_argument = canonical_root
        .to_str()
        .expect("temporary fixture path should be Unicode")
        .to_owned();
    let expected_header = format!("{}\n", root_argument.to_uppercase());
    let expected_tree = format!(
        "{}keep-root.txt\nlocal-ignored.txt\na-empty\nb-visible\n  keep-child.txt\n  z-boundary\n",
        expected_header
    );
    let gitignore_path = canonical_root.join(".gitignore");
    let gitignore_text = gitignore_path
        .to_str()
        .expect("temporary .gitignore path should be Unicode");
    let expected_warning = format!(
        "tree++: warning: scan operation=gitignore_parse kind=invalid_data \
         os_code=none path={gitignore_text}: invalid UTF-8: \
         invalid utf-8 sequence of 1 bytes from index 18\n"
    );
    let expected_strict = format!(
        "tree++: Scan error: Scan failed during GitignoreParse at {gitignore_text}: \
         invalid UTF-8: invalid utf-8 sequence of 1 bytes from index 18\n"
    );

    MalformedFixture {
        _temp: temp,
        root_argument,
        expected_header,
        expected_tree,
        expected_warning,
        expected_strict,
    }
}

fn candidate_cwd() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn text_arguments<'a>(
    fixture: &'a MalformedFixture,
    policy: &'a str,
    batch: bool,
    report: bool,
) -> Vec<&'a str> {
    let mut arguments = vec![
        fixture.root_argument.as_str(),
        "/F",
        "/G",
        "/NB",
        "/NI",
        "/L",
        "2",
        "/X",
        ".gitignore",
        "/X",
        "*.log",
        "--errors",
        policy,
    ];
    if batch {
        arguments.extend(["/B", "/T", "4"]);
    }
    if report {
        arguments.push("/RP");
    }
    arguments
}

fn run_text(
    fixture: &MalformedFixture,
    policy: &str,
    batch: bool,
    report: bool,
) -> common::ProcessResult {
    let arguments = text_arguments(fixture, policy, batch, report);
    common::run_treepp(candidate_cwd(), &arguments)
}

fn strict_utf8<'a>(bytes: &'a [u8], channel: &str) -> &'a str {
    std::str::from_utf8(bytes)
        .unwrap_or_else(|error| panic!("candidate {channel} must be strict UTF-8: {error}"))
}

fn assert_process(
    result: &common::ProcessResult,
    expected_code: i32,
    expected_stdout: &str,
    expected_stderr: &str,
) {
    assert_eq!(result.code, expected_code);
    assert_eq!(strict_utf8(&result.stdout, "stdout"), expected_stdout);
    assert_eq!(strict_utf8(&result.stderr, "stderr"), expected_stderr);
}

fn json_atom_names(candidate: &str, expected: &str) -> bool {
    candidate == expected || Path::new(candidate).file_name() == Some(OsStr::new(expected))
}

fn json_mentions_name(value: &serde_json::Value, expected: &str) -> bool {
    match value {
        serde_json::Value::Object(object) => object.iter().any(|(key, child)| {
            json_atom_names(key, expected) || json_mentions_name(child, expected)
        }),
        serde_json::Value::Array(values) => values
            .iter()
            .any(|child| json_mentions_name(child, expected)),
        serde_json::Value::String(value) => json_atom_names(value, expected),
        serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {
            false
        }
    }
}

fn assert_json_visibility(value: &serde_json::Value) {
    for visible in [
        "keep-root.txt",
        "local-ignored.txt",
        "a-empty",
        "b-visible",
        "keep-child.txt",
        "z-boundary",
    ] {
        assert!(
            json_mentions_name(value, visible),
            "structured document omitted visible sentinel {visible}"
        );
    }
    for hidden in [".gitignore", "omit.log", "deep-hidden.txt"] {
        assert!(
            !json_mentions_name(value, hidden),
            "structured document leaked hidden sentinel {hidden}"
        );
    }
}

fn assert_pure_json(
    result: &common::ProcessResult,
    expected_stderr: &str,
    expected_diagnostic_path: Option<&Path>,
) {
    assert_eq!(result.code, 0);
    let stdout = strict_utf8(&result.stdout, "stdout");
    assert!(!stdout.contains("tree++: warning:"));
    assert!(!stdout.contains("output:"));
    assert_eq!(strict_utf8(&result.stderr, "stderr"), expected_stderr);
    let value: serde_json::Value = serde_json::from_slice(&result.stdout)
        .expect("stdout should contain exactly one parseable JSON value");
    assert_json_visibility(
        value
            .get("root")
            .expect("structured document must have a root"),
    );
    assert_eq!(
        value.get("complete").and_then(serde_json::Value::as_bool),
        Some(false),
        "a malformed .gitignore must mark structured output incomplete"
    );

    let diagnostics = value
        .get("diagnostics")
        .and_then(serde_json::Value::as_array)
        .expect("structured diagnostics must be an array");
    if let Some(expected_path) = expected_diagnostic_path {
        assert!(
            !expected_stderr.is_empty(),
            "retained diagnostics must have a warning on stderr"
        );
        assert_eq!(
            diagnostics.len(),
            1,
            "warn policy must retain exactly one structured diagnostic"
        );
        let diagnostic = diagnostics[0]
            .as_object()
            .expect("structured diagnostic must be an object");
        assert_eq!(
            diagnostic.get("path").and_then(serde_json::Value::as_str),
            expected_path.to_str(),
            "structured diagnostic must preserve the complete canonical path"
        );
        assert_eq!(
            diagnostic
                .get("operation")
                .and_then(serde_json::Value::as_str),
            Some("gitignore_parse")
        );
        assert_eq!(
            diagnostic.get("kind").and_then(serde_json::Value::as_str),
            Some("invalid_data")
        );
        assert_eq!(
            diagnostic
                .get("message")
                .and_then(serde_json::Value::as_str),
            Some("invalid UTF-8: invalid utf-8 sequence of 1 bytes from index 18")
        );
        assert!(
            !diagnostic.contains_key("os_code"),
            "absent OS code must be omitted rather than serialized as null"
        );
    } else {
        assert!(
            expected_stderr.is_empty(),
            "suppressed diagnostics must not emit a warning"
        );
        assert!(
            diagnostics.is_empty(),
            "ignore policy must suppress structured diagnostics"
        );
    }
}

fn normalize_report(
    result: &common::ProcessResult,
    expected_tree: &str,
    expected_stderr: &str,
) -> String {
    assert_eq!(result.code, 0);
    assert_eq!(strict_utf8(&result.stderr, "stderr"), expected_stderr);
    let stdout = strict_utf8(&result.stdout, "stdout");
    let report = stdout
        .strip_prefix(expected_tree)
        .expect("report output must start with the complete hand-written tree");
    let elapsed = report
        .strip_prefix(REPORT_PREFIX)
        .and_then(|remainder| remainder.strip_suffix("s\n"))
        .expect("report must have the exact hand-written count prefix and line ending");
    let mut components = elapsed.split('.');
    let seconds = components
        .next()
        .expect("elapsed token should have an integer component");
    let milliseconds = components
        .next()
        .expect("elapsed token should have a fractional component");
    assert!(components.next().is_none());
    assert!(!seconds.is_empty() && seconds.chars().all(|character| character.is_ascii_digit()));
    assert_eq!(milliseconds.len(), 3);
    assert!(
        milliseconds
            .chars()
            .all(|character| character.is_ascii_digit())
    );

    format!("{expected_tree}{REPORT_PREFIX}<ELAPSED>s\n")
}

#[test]
fn real_malformed_gitignore_warn_and_ignore_have_streaming_batch_parity() {
    let fixture = malformed_fixture();
    let warn_streaming = run_text(&fixture, "warn", false, false);
    let warn_batch = run_text(&fixture, "warn", true, false);
    let ignore_streaming = run_text(&fixture, "ignore", false, false);
    let ignore_batch = run_text(&fixture, "ignore", true, false);

    assert_process(
        &warn_streaming,
        0,
        &fixture.expected_tree,
        &fixture.expected_warning,
    );
    assert_process(
        &warn_batch,
        0,
        &fixture.expected_tree,
        &fixture.expected_warning,
    );
    assert_process(&ignore_streaming, 0, &fixture.expected_tree, "");
    assert_process(&ignore_batch, 0, &fixture.expected_tree, "");

    assert_eq!(warn_streaming.stdout, warn_batch.stdout);
    assert_eq!(ignore_streaming.stdout, ignore_batch.stdout);
    assert_eq!(warn_streaming.stdout, ignore_streaming.stdout);
    assert_eq!(warn_streaming.stderr, warn_batch.stderr);
}

#[test]
fn real_malformed_gitignore_strict_selects_same_diagnostic_in_both_modes() {
    let fixture = malformed_fixture();
    let streaming = run_text(&fixture, "strict", false, false);
    let batch = run_text(&fixture, "strict", true, false);

    assert_process(
        &streaming,
        2,
        &fixture.expected_header,
        &fixture.expected_strict,
    );
    assert_process(&batch, 2, "", &fixture.expected_strict);
    assert_eq!(streaming.stderr, batch.stderr);
}

#[test]
fn real_warn_json_stdout_is_parseable_and_unpolluted() {
    let fixture = malformed_fixture();
    let mut warn_arguments = text_arguments(&fixture, "warn", true, false);
    warn_arguments.extend(["--format", "json", "--output", "-"]);
    let warn = common::run_treepp(candidate_cwd(), &warn_arguments);
    let diagnostic_path = Path::new(&fixture.root_argument).join(".gitignore");
    assert_pure_json(&warn, &fixture.expected_warning, Some(&diagnostic_path));

    let mut ignore_arguments = text_arguments(&fixture, "ignore", true, false);
    ignore_arguments.extend(["--format", "json", "--output", "-"]);
    let ignore = common::run_treepp(candidate_cwd(), &ignore_arguments);
    assert_pure_json(&ignore, "", None);
}

#[test]
fn real_partial_report_counts_only_visible_nodes() {
    let fixture = malformed_fixture();
    let expected = format!("{}{REPORT_PREFIX}<ELAPSED>s\n", fixture.expected_tree);
    let warn_streaming = normalize_report(
        &run_text(&fixture, "warn", false, true),
        &fixture.expected_tree,
        &fixture.expected_warning,
    );
    let warn_batch = normalize_report(
        &run_text(&fixture, "warn", true, true),
        &fixture.expected_tree,
        &fixture.expected_warning,
    );
    let ignore_streaming = normalize_report(
        &run_text(&fixture, "ignore", false, true),
        &fixture.expected_tree,
        "",
    );
    let ignore_batch = normalize_report(
        &run_text(&fixture, "ignore", true, true),
        &fixture.expected_tree,
        "",
    );

    assert_eq!(warn_streaming, expected);
    assert_eq!(warn_batch, expected);
    assert_eq!(ignore_streaming, expected);
    assert_eq!(ignore_batch, expected);
    assert_eq!(warn_streaming, warn_batch);
    assert_eq!(ignore_streaming, ignore_batch);
}

#[test]
#[ignore = "manual: requires TREEPP_TEST_UNREADABLE_ROOT to name a pre-existing unreadable Windows directory"]
fn real_windows_unreadable_root_matches_injected_contract() {
    let supplied = std::env::var_os("TREEPP_TEST_UNREADABLE_ROOT")
        .map(PathBuf::from)
        .expect("TREEPP_TEST_UNREADABLE_ROOT must name a pre-existing unreadable directory");
    assert!(
        supplied.is_dir(),
        "TREEPP_TEST_UNREADABLE_ROOT must name an existing directory: {}",
        supplied.display()
    );
    let canonical =
        dunce::canonicalize(&supplied).expect("manual unreadable root must canonicalize");
    let read_error = match fs::read_dir(&canonical) {
        Err(error) => error,
        Ok(_) => panic!(
            "TREEPP_TEST_UNREADABLE_ROOT is readable; prepare an unreadable directory first: {}",
            canonical.display()
        ),
    };
    assert_eq!(
        read_error.kind(),
        io::ErrorKind::PermissionDenied,
        "manual unreadable root failed for the wrong reason: {read_error}"
    );

    let root_argument = canonical
        .to_str()
        .expect("manual unreadable root must be Unicode");
    let expected_header = format!("{}\n", root_argument.to_uppercase());
    let expected_stderr = format!(
        "tree++: Scan error: Permission denied: {}\n",
        canonical.display()
    );

    for policy in ["strict", "warn", "ignore"] {
        for batch in [false, true] {
            let mut arguments = vec![root_argument, "/NB", "/NI", "--errors", policy];
            if batch {
                arguments.extend(["/B", "/T", "4"]);
            }
            let result = common::run_treepp(candidate_cwd(), &arguments);
            let expected_stdout = if batch { "" } else { expected_header.as_str() };
            assert_process(&result, 2, expected_stdout, &expected_stderr);
        }
    }
}
