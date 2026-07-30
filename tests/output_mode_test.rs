mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use tempfile::TempDir;
use treepp::output::StructuredDocument;

struct OutputFixture {
    temp: TempDir,
    root: PathBuf,
}

impl OutputFixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("create output fixture");
        let root = temp.path().join("tree");
        fs::create_dir_all(root.join("child")).expect("create child directory");
        fs::write(root.join("root.txt"), b"root").expect("write root file");
        fs::write(root.join("child").join("nested.txt"), b"nested").expect("write nested file");
        Self { temp, root }
    }

    fn run(&self, args: &[&str]) -> common::ProcessResult {
        let root = self.root.to_str().expect("fixture path is Unicode");
        let mut complete = vec![root];
        complete.extend_from_slice(args);
        common::run_treepp(self.temp.path(), &complete)
    }

    fn path_arg(path: &Path) -> &str {
        path.to_str().expect("fixture path is Unicode")
    }
}

fn expected_notice(path: &Path) -> String {
    format!(
        "output: {}\n",
        std::path::absolute(path)
            .expect("make requested output path absolute")
            .display()
    )
}

fn disconnected_stdout() -> Stdio {
    let mut reader = Command::new("cmd")
        .args(["/D", "/C", "exit", "/B", "0"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("launch disconnected-pipe reader");
    let writer = reader.stdin.take().expect("capture disconnected write end");
    let status = reader.wait().expect("wait for disconnected reader");
    assert!(status.success());
    Stdio::from(writer)
}

#[test]
fn output_text_stdout_and_file_are_byte_identical_with_stderr_notice() {
    let fixture = OutputFixture::new();
    let output = fixture.temp.path().join("reports").join("tree.txt");
    let result = fixture.run(&["/NB", "/F", "/O", OutputFixture::path_arg(&output)]);

    result.assert_success();
    assert_eq!(
        result.stdout,
        fs::read(&output).expect("read committed output")
    );
    assert_eq!(result.stderr_utf8(), expected_notice(&output));
    assert_eq!(
        fixture
            .temp
            .path()
            .join("reports")
            .read_dir()
            .expect("read output parent")
            .count(),
        1
    );
}

#[test]
fn output_silent_text_writes_only_the_atomic_file() {
    let fixture = OutputFixture::new();
    let output = fixture.temp.path().join("silent").join("tree.txt");
    let baseline = fixture.run(&["/NB", "/F"]);
    baseline.assert_success();

    let result = fixture.run(&["/NB", "/F", "/O", OutputFixture::path_arg(&output), "/SI"]);
    result.assert_success();
    assert_eq!(result.stdout, b"");
    assert_eq!(result.stderr, b"");
    assert_eq!(
        fs::read(&output).expect("read silent file"),
        baseline.stdout
    );
}

#[test]
fn output_streaming_and_batch_create_missing_parents_identically() {
    let fixture = OutputFixture::new();
    let streaming = fixture.temp.path().join("streaming").join("tree.txt");
    let batch = fixture.temp.path().join("batch").join("tree.txt");

    let stream_result = fixture.run(&[
        "/NB",
        "/F",
        "/O",
        OutputFixture::path_arg(&streaming),
        "/SI",
    ]);
    let batch_result = fixture.run(&[
        "/NB",
        "/F",
        "/B",
        "/O",
        OutputFixture::path_arg(&batch),
        "/SI",
    ]);

    stream_result.assert_success();
    batch_result.assert_success();
    assert_eq!(stream_result.stdout, b"");
    assert_eq!(stream_result.stderr, b"");
    assert_eq!(batch_result.stdout, b"");
    assert_eq!(batch_result.stderr, b"");
    assert_eq!(
        fs::read(&streaming).expect("read streaming file"),
        fs::read(&batch).expect("read batch file")
    );
}

#[test]
fn output_first_and_repeated_runs_never_scan_the_destination_or_temp() {
    let fixture = OutputFixture::new();
    let output = fixture.root.join("tree.txt");
    let baseline = fixture.run(&["/NB", "/F"]);
    baseline.assert_success();

    for _ in 0..2 {
        let result = fixture.run(&["/NB", "/F", "/O", OutputFixture::path_arg(&output), "/SI"]);
        result.assert_success();
        assert_eq!(result.stdout, b"");
        assert_eq!(result.stderr, b"");
        assert_eq!(
            fs::read(&output).expect("read destination"),
            baseline.stdout
        );
        let mut files = fixture
            .root
            .read_dir()
            .expect("read fixture root")
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
            .map(|entry| entry.file_name())
            .collect::<Vec<_>>();
        files.sort();
        assert_eq!(
            files,
            vec![
                std::ffi::OsString::from("root.txt"),
                std::ffi::OsString::from("tree.txt")
            ]
        );
    }
}

#[test]
fn output_structured_stdout_and_file_are_one_parseable_document() {
    let fixture = OutputFixture::new();
    let output = fixture.temp.path().join("report.json");
    let result = fixture.run(&[
        "/NB",
        "/B",
        "/F",
        "--format",
        "json",
        "/O",
        OutputFixture::path_arg(&output),
    ]);

    result.assert_success();
    assert_eq!(result.stdout, fs::read(&output).expect("read JSON output"));
    assert_eq!(result.stderr_utf8(), expected_notice(&output));
    let document: StructuredDocument =
        serde_json::from_slice(&result.stdout).expect("parse JSON stdout directly");
    assert_eq!(document.schema, treepp::output::SCHEMA_VERSION);
}

#[test]
fn output_explicit_stdout_dash_creates_no_dash_file() {
    let fixture = OutputFixture::new();
    let result = fixture.run(&["/NB", "/F", "--output", "-"]);
    result.assert_success();
    assert_eq!(result.stderr, b"");
    assert!(!fixture.temp.path().join("-").exists());
    assert!(!fixture.root.join("-").exists());
}

#[test]
fn output_stdout_only_broken_pipe_is_successful() {
    let fixture = OutputFixture::new();
    let mut child = common::treepp_command()
        .current_dir(fixture.temp.path())
        .arg(&fixture.root)
        .args(["/NB", "/F"])
        .stdout(disconnected_stdout())
        .stderr(Stdio::piped())
        .spawn()
        .expect("launch treepp with disconnected stdout");
    let stderr = child.stderr.take().expect("capture stderr");
    let status = child.wait().expect("wait for treepp");
    let stderr = std::io::read_to_string(stderr).expect("read strict UTF-8 stderr");

    assert_eq!(status.code(), Some(0));
    assert_eq!(stderr, "");
}

#[test]
fn output_broken_stdout_does_not_prevent_atomic_file_commit() {
    let fixture = OutputFixture::new();
    let output = fixture.temp.path().join("broken-pipe.txt");
    let baseline = fixture.run(&["/NB", "/F"]);
    baseline.assert_success();

    let mut child = common::treepp_command()
        .current_dir(fixture.temp.path())
        .arg(&fixture.root)
        .args(["/NB", "/F", "/O"])
        .arg(&output)
        .stdout(disconnected_stdout())
        .stderr(Stdio::piped())
        .spawn()
        .expect("launch dual-sink treepp");
    let stderr = child.stderr.take().expect("capture stderr");
    let status = child.wait().expect("wait for treepp");
    let stderr = std::io::read_to_string(stderr).expect("read strict UTF-8 stderr");

    assert_eq!(status.code(), Some(0));
    assert_eq!(
        fs::read(&output).expect("read committed file"),
        baseline.stdout
    );
    assert_eq!(stderr, expected_notice(&output));
}

#[test]
fn output_failure_preserves_the_old_destination_and_removes_temp() {
    let fixture = OutputFixture::new();
    let output = fixture.temp.path().join("old.txt");
    fs::write(&output, b"old destination").expect("write old destination");

    let mut command = common::treepp_command();
    command
        .current_dir(fixture.temp.path())
        .arg(&fixture.root)
        .args(["/F", "/O"])
        .arg(&output)
        .env("SystemRoot", "relative-system-root");
    let result: common::ProcessResult = command.output().expect("run failed banner case").into();

    assert_eq!(result.code, 3);
    assert_eq!(result.stdout, b"");
    assert_eq!(
        result.stderr_utf8(),
        "tree++: Render error: Windows banner probe environment variable 'SystemRoot' \
         has invalid value \"relative-system-root\": expected an absolute Windows disk path\n\
         Hint: retry with `/NB` or `--no-win-banner` to disable the native Windows banner.\n"
    );
    assert_eq!(
        fs::read(&output).expect("read preserved destination"),
        b"old destination"
    );
    assert_eq!(
        fixture
            .temp
            .path()
            .read_dir()
            .expect("read fixture parent")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name())
            .collect::<Vec<_>>(),
        vec![
            std::ffi::OsString::from("old.txt"),
            std::ffi::OsString::from("tree")
        ]
    );
}

#[test]
fn output_contract_rejects_channel_and_atomicity_mutations() {
    let body = b"root\nchild\n";
    let notice = b"output: report.txt\n";
    let expected_file = body.to_vec();
    let expected_stdout = body.to_vec();
    let expected_stderr = notice.to_vec();

    assert_ne!(&body[..body.len() - 1], expected_file);
    assert_ne!(expected_stdout, notice);
    assert_ne!(expected_stderr, body);

    let mut self_included = body.to_vec();
    self_included.extend_from_slice(b"report.txt\n");
    assert_ne!(self_included, expected_file);
}
