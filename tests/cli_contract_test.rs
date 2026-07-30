mod common;

use std::fs;
use std::path::Path;

use tempfile::TempDir;

fn fixture() -> TempDir {
    let temp = tempfile::tempdir().expect("create CLI fixture");
    fs::create_dir(temp.path().join("build")).expect("create build directory");
    fs::create_dir(temp.path().join("keep")).expect("create keep directory");
    fs::write(temp.path().join("root.txt"), b"root").expect("write root file");
    fs::write(
        temp.path().join("build").join("generated.txt"),
        b"generated",
    )
    .expect("write generated file");
    fs::write(temp.path().join("keep").join("kept.txt"), b"kept").expect("write kept file");
    temp
}

fn run(root: &Path, args: &[&str]) -> common::ProcessResult {
    common::run_treepp(root, args)
}

#[test]
fn cli_version_and_help_are_exact_package_contracts() {
    let temp = tempfile::tempdir().expect("create process cwd");

    for option in ["/V", "-v", "--version"] {
        let result = run(temp.path(), &[option]);
        assert_eq!(result.code, 0);
        assert_eq!(
            result.stdout,
            format!("treepp {}\n", env!("CARGO_PKG_VERSION")).into_bytes()
        );
        assert_eq!(result.stderr, b"");
    }

    for option in ["/?", "-h", "--help"] {
        let result = run(temp.path(), &[option]);
        assert_eq!(result.code, 0);
        assert_eq!(
            result.stdout,
            format!("{}\n", treepp::cli::help_text()).into_bytes()
        );
        assert_eq!(result.stderr, b"");
    }
}

#[test]
fn cli_aliases_and_parameter_order_produce_identical_commands() {
    let temp = fixture();
    let root = temp.path().to_str().expect("fixture path is Unicode");

    let cases = [
        vec![root, "/NB", "/F", "/L", "1"],
        vec!["-f", "--no-win-banner", "--level", "1", root],
        vec!["--files", root, "/L", "1", "/NB"],
    ];

    let mut outputs = Vec::new();
    for args in cases {
        let result = run(temp.path(), &args);
        result.assert_success();
        assert_eq!(result.stderr, b"");
        outputs.push(result.stdout);
    }

    assert_eq!(outputs[0], outputs[1]);
    assert_eq!(outputs[0], outputs[2]);
}

#[test]
fn cli_option_terminator_accepts_an_option_shaped_windows_path() {
    let temp = tempfile::tempdir().expect("create terminator fixture");
    let option_path = temp.path().join("-fixture");
    fs::create_dir(&option_path).expect("create option-shaped path");

    let result = run(temp.path(), &["/NB", "--", "-fixture"]);
    result.assert_success();
    assert_eq!(result.stderr, b"");

    let expected_root = dunce::canonicalize(&option_path)
        .expect("canonicalize option-shaped path")
        .to_string_lossy()
        .to_uppercase();
    assert_eq!(result.stdout_utf8(), format!("{expected_root}\n\n"));
}

#[test]
fn cli_required_values_consume_option_shaped_tokens() {
    let temp = fixture();
    let root = temp.path().to_str().expect("fixture path is Unicode");

    let result = run(temp.path(), &[root, "/NB", "/F", "--exclude", "-generated"]);
    result.assert_success();
    assert_eq!(result.stderr, b"");

    let inline = run(temp.path(), &[root, "/NB", "/F", "--exclude=-generated"]);
    inline.assert_success();
    assert_eq!(inline.stderr, b"");
    assert_eq!(inline.stdout, result.stdout);
}

#[test]
fn cli_new_surface_maps_to_structured_stdout_and_explicit_auto_exclude() {
    let temp = fixture();
    let root = temp.path().to_str().expect("fixture path is Unicode");

    let document = run(
        temp.path(),
        &[
            root, "/B", "/F", "/NB", "/FMT", "JSON", "/ERR", "Strict", "--output", "-",
        ],
    );
    document.assert_success();
    assert_eq!(document.stderr, b"");
    let parsed: treepp::output::StructuredDocument =
        serde_json::from_slice(&document.stdout).expect("parse structured stdout");
    assert_eq!(parsed.schema, treepp::output::SCHEMA_VERSION);

    let native_contents = run(temp.path(), &[root, "/NB", "/F"]);
    native_contents.assert_success();
    let smart_exclude = run(temp.path(), &[root, "/NB", "/F", "/AE"]);
    smart_exclude.assert_success();

    assert!(
        native_contents
            .stdout_utf8()
            .lines()
            .any(|line| line == "├───build")
    );
    assert!(
        smart_exclude
            .stdout_utf8()
            .lines()
            .all(|line| line != "├───build")
    );
}

#[test]
fn cli_errors_have_exact_exit_channel_and_text() {
    let temp = tempfile::tempdir().expect("create error cwd");
    let cases: &[(&[&str], &str)] = &[
        (
            &["--definitely-unknown"],
            "tree++: CLI error: Unknown option: --definitely-unknown\n\
             Hint: run `treepp --help` to list available options\n",
        ),
        (
            &["/L", "nope"],
            "tree++: CLI error: Invalid value 'nope' for option level: \
             must be a non-negative integer\n",
        ),
        (
            &["/B", "/T", "0"],
            "tree++: CLI error: Invalid value '0' for option thread: \
             thread count must be greater than 0\n",
        ),
        (
            &["/SI"],
            "tree++: CLI error: Argument parsing failed: Option conflict: \
             --silent and (no --output) cannot be used together \
             (Silent mode requires an output file; otherwise no output will be produced.)\n",
        ),
    ];

    for (args, expected_stderr) in cases {
        let result = run(temp.path(), args);
        assert_eq!(result.code, 1, "args={args:?}");
        assert_eq!(result.stdout, b"", "args={args:?}");
        assert_eq!(result.stderr_utf8(), *expected_stderr, "args={args:?}");
    }
}

#[test]
fn cli_rejects_conflicting_auto_exclude_flags_before_scanning() {
    let temp = fixture();
    let root = temp.path().to_str().expect("fixture path is Unicode");
    let result = run(temp.path(), &[root, "/AE", "/NAE"]);

    assert_eq!(result.code, 1);
    assert_eq!(result.stdout, b"");
    assert_eq!(
        result.stderr_utf8(),
        "tree++: CLI error: Option conflict: --auto-exclude and \
         --no-auto-exclude cannot be used together.\n"
    );
}
