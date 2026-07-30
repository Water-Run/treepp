//! High-value end-to-end contracts for interactions that cross module boundaries.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use regex::Regex;
use tempfile::TempDir;
use treepp::output::{SCHEMA_VERSION, StructuredDocument, StructuredNode};

const SENTINELS: [(&str, usize, bool); 8] = [
    ("root-sentinel.bin", 1, true),
    ("alpha-dir", 1, false),
    ("omega-empty", 1, false),
    ("alpha-sentinel.bin", 2, true),
    ("beta-dir", 2, false),
    ("beta-sentinel.bin", 3, true),
    ("gamma-dir", 3, false),
    ("gamma-sentinel.bin", 4, true),
];

struct DiskUsageFixture {
    temp: TempDir,
    root: PathBuf,
}

impl DiskUsageFixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("create disk-usage fixture");
        let root = temp.path().join("fixture-root");
        fs::create_dir_all(root.join("alpha-dir/beta-dir/gamma-dir"))
            .expect("create nested fixture");
        fs::create_dir(root.join("omega-empty")).expect("create empty directory");
        fs::write(root.join("root-sentinel.bin"), [1]).expect("write root sentinel");
        fs::write(root.join("alpha-dir/alpha-sentinel.bin"), [1, 2]).expect("write alpha sentinel");
        fs::write(
            root.join("alpha-dir/beta-dir/beta-sentinel.bin"),
            [1, 2, 3, 4],
        )
        .expect("write beta sentinel");
        fs::write(
            root.join("alpha-dir/beta-dir/gamma-dir/gamma-sentinel.bin"),
            [1, 2, 3, 4, 5, 6, 7, 8],
        )
        .expect("write gamma sentinel");
        Self { temp, root }
    }

    fn run(&self, arguments: &[String]) -> common::ProcessResult {
        let mut complete = vec![
            self.root.to_string_lossy().into_owned(),
            "/B".to_owned(),
            "/DU".to_owned(),
            "/NB".to_owned(),
        ];
        complete.extend_from_slice(arguments);
        let arguments = complete.iter().map(String::as_str).collect::<Vec<_>>();
        common::run_treepp(self.temp.path(), &arguments)
    }

    fn displayed_root(&self) -> String {
        dunce::canonicalize(&self.root)
            .expect("canonicalize disk-usage fixture")
            .to_string_lossy()
            .to_uppercase()
    }
}

fn normalize_report(
    fixture: &DiskUsageFixture,
    result: &common::ProcessResult,
    report: bool,
    case: &str,
) -> String {
    result.assert_success();
    assert_eq!(result.stderr, b"", "{case}");
    let root = fixture.displayed_root();
    let remainder = result
        .stdout_utf8()
        .strip_prefix(&root)
        .unwrap_or_else(|| panic!("{case}: output does not begin with the exact root"));
    let mut normalized = format!("<ROOT>{remainder}");
    let elapsed =
        Regex::new(r" in (?<value>[0-9]+\.[0-9]{3})s\n\z").expect("compile elapsed-time grammar");

    if report {
        let captures = elapsed
            .captures(&normalized)
            .unwrap_or_else(|| panic!("{case}: report elapsed token has the wrong grammar"));
        let value = captures
            .name("value")
            .expect("elapsed grammar captures the numeric token");
        normalized.replace_range(value.range(), "<ELAPSED>");
    } else {
        assert!(!elapsed.is_match(&normalized), "{case}: unexpected report");
    }
    normalized
}

fn text_oracle(depth: usize, files: bool, report: bool) -> String {
    let tree = match (depth, files) {
        (0, _) => "\n",
        (1, false) => concat!("├───alpha-dir        14\n", "└───omega-empty        0\n"),
        (1, true) => concat!(
            "│   root-sentinel.bin        1\n",
            "│   \n",
            "├───alpha-dir        14\n",
            "└───omega-empty        0\n",
        ),
        (2, false) => concat!(
            "├───alpha-dir        14\n",
            "│   └───beta-dir        12\n",
            "└───omega-empty        0\n",
        ),
        (2, true) => concat!(
            "│   root-sentinel.bin        1\n",
            "│   \n",
            "├───alpha-dir        14\n",
            "│   │   alpha-sentinel.bin        2\n",
            "│   │   \n",
            "│   └───beta-dir        12\n",
            "└───omega-empty        0\n",
        ),
        _ => panic!("oracle only defines depths zero through two"),
    };
    let report = if report {
        let directories = [0, 2, 3][depth];
        let file_count = if files { [0, 1, 2][depth] } else { 0 };
        if files {
            format!("{directories} directory, {file_count} files in <ELAPSED>s\n")
        } else {
            format!("{directories} directory in <ELAPSED>s\n")
        }
    } else {
        String::new()
    };
    format!("<ROOT>\n{tree}{report}")
}

fn parse_document(format: &str, bytes: &[u8]) -> StructuredDocument {
    match format {
        "json" => serde_json::from_slice(bytes).expect("parse JSON document"),
        "yaml" => serde_yaml::from_slice(bytes).expect("parse YAML document"),
        "toml" => {
            toml::from_str(std::str::from_utf8(bytes).expect("TOML output must be strict UTF-8"))
                .expect("parse TOML document")
        }
        _ => panic!("unsupported structured format: {format}"),
    }
}

fn sentinel_counts(document: &StructuredDocument) -> BTreeMap<&'static str, usize> {
    fn visit(node: &StructuredNode, counts: &mut BTreeMap<&'static str, usize>) {
        let (name, children) = match node {
            StructuredNode::Directory { name, children, .. } => {
                (name.as_str(), children.as_slice())
            }
            StructuredNode::File { name, .. } => (name.as_str(), &[][..]),
        };
        if let Some((sentinel, _, _)) = SENTINELS.iter().find(|(sentinel, _, _)| *sentinel == name)
        {
            *counts.get_mut(sentinel).expect("sentinel key exists") += 1;
        }
        for child in children {
            visit(child, counts);
        }
    }

    let mut counts = SENTINELS.iter().map(|(name, _, _)| (*name, 0)).collect();
    visit(&document.root, &mut counts);
    counts
}

fn directory_usage(node: &StructuredNode, target: &str) -> Option<u64> {
    match node {
        StructuredNode::Directory {
            name,
            disk_usage,
            children,
            ..
        } => {
            if name == target {
                return *disk_usage;
            }
            children
                .iter()
                .find_map(|child| directory_usage(child, target))
        }
        StructuredNode::File { .. } => None,
    }
}

fn basic_document(root: &Path) -> StructuredDocument {
    let canonical = dunce::canonicalize(root).expect("canonicalize basic fixture");
    StructuredDocument {
        schema: SCHEMA_VERSION.to_owned(),
        complete: true,
        diagnostics: Vec::new(),
        summary: None,
        root: StructuredNode::Directory {
            name: canonical
                .file_name()
                .expect("fixture root has a name")
                .to_string_lossy()
                .into_owned(),
            path: Some(canonical.to_string_lossy().into_owned()),
            modified: None,
            disk_usage: None,
            children: vec![StructuredNode::File {
                name: "visible.txt".to_owned(),
                path: None,
                modified: None,
                size: None,
            }],
        },
    }
}

fn banner_error() -> &'static str {
    concat!(
        "tree++: Render error: Windows banner probe environment variable 'SystemRoot' ",
        "has invalid value \"relative-system-root\": expected an absolute Windows disk path\n",
        "Hint: retry with `/NB` or `--no-win-banner` to disable the native Windows banner.\n",
    )
}

#[test]
fn disk_usage_depth_report_and_thread_matrix_is_exact() {
    let fixture = DiskUsageFixture::new();
    let mut cases = 0;

    for depth in [0, 1, 2] {
        for files in [false, true] {
            for report in [false, true] {
                for threads in [1, 8] {
                    let case =
                        format!("depth={depth};files={files};report={report};threads={threads}");
                    let mut arguments = vec![
                        "/L".to_owned(),
                        depth.to_string(),
                        "/T".to_owned(),
                        threads.to_string(),
                    ];
                    if files {
                        arguments.push("/F".to_owned());
                    }
                    if report {
                        arguments.push("/RP".to_owned());
                    }
                    let result = fixture.run(&arguments);
                    let actual = normalize_report(&fixture, &result, report, &case);
                    assert_eq!(actual, text_oracle(depth, files, report), "{case}");
                    cases += 1;
                }
            }
        }
    }
    assert_eq!(cases, 24);
}

#[test]
fn disk_usage_structured_visibility_and_parallelism_are_exact() {
    let fixture = DiskUsageFixture::new();
    let mut cases = 0;

    for format in ["json", "yaml", "toml"] {
        for depth in [0, 1, 2] {
            for files in [false, true] {
                let mut baseline = None;
                for threads in [1, 8] {
                    let case =
                        format!("format={format};depth={depth};files={files};threads={threads}");
                    let mut arguments = vec![
                        "/L".to_owned(),
                        depth.to_string(),
                        "/T".to_owned(),
                        threads.to_string(),
                        "--format".to_owned(),
                        format.to_owned(),
                    ];
                    if files {
                        arguments.push("/F".to_owned());
                    }
                    let result = fixture.run(&arguments);
                    result.assert_success();
                    assert_eq!(result.stderr, b"", "{case}");
                    let document = parse_document(format, &result.stdout);
                    assert_eq!(document.schema, SCHEMA_VERSION, "{case}");
                    assert!(document.complete, "{case}");
                    assert_eq!(document.diagnostics, Vec::new(), "{case}");
                    assert_eq!(document.summary, None, "{case}");

                    let expected = SENTINELS
                        .iter()
                        .map(|(name, visible_depth, is_file)| {
                            (
                                *name,
                                usize::from(*visible_depth <= depth && (!*is_file || files)),
                            )
                        })
                        .collect::<BTreeMap<_, _>>();
                    assert_eq!(sentinel_counts(&document), expected, "{case}");
                    assert_eq!(directory_usage(&document.root, "fixture-root"), Some(15));
                    if depth >= 1 {
                        assert_eq!(directory_usage(&document.root, "alpha-dir"), Some(14));
                    }
                    if let Some(reference) = &baseline {
                        assert_eq!(&document, reference, "{case}: thread-dependent document");
                    } else {
                        baseline = Some(document);
                    }
                    cases += 1;
                }
            }
        }
    }
    assert_eq!(cases, 36);
}

#[test]
fn banner_invalid_environment_fails_before_any_stdout_in_both_modes() {
    let fixture = tempfile::tempdir().expect("create banner failure fixture");
    let root = fixture.path().join("root");
    fs::create_dir(&root).expect("create banner root");

    for batch in [false, true] {
        let mut command = common::treepp_command();
        command
            .current_dir(fixture.path())
            .env("SystemRoot", "relative-system-root")
            .arg(&root);
        if batch {
            command.arg("/B");
        }
        let result: common::ProcessResult = command.output().expect("launch treepp").into();
        assert_eq!(result.code, 3, "batch={batch}");
        assert_eq!(result.stdout, b"", "batch={batch}");
        assert_eq!(result.stderr_utf8(), banner_error(), "batch={batch}");
    }
}

#[test]
fn banner_disable_aliases_are_exact_escape_hatches() {
    let fixture = tempfile::tempdir().expect("create banner escape fixture");
    let root = fixture.path().join("root");
    fs::create_dir(&root).expect("create banner root");
    fs::create_dir(root.join("visible")).expect("create visible directory");
    let displayed_root = dunce::canonicalize(&root)
        .expect("canonicalize banner root")
        .to_string_lossy()
        .to_uppercase();
    let expected = format!("{displayed_root}\n└───visible\n");

    for (option, batch) in [("/NB", false), ("--no-win-banner", true)] {
        let mut command = common::treepp_command();
        command
            .current_dir(fixture.path())
            .env("SystemRoot", "relative-system-root")
            .arg(&root)
            .arg(option);
        if batch {
            command.arg("/B");
        }
        let result: common::ProcessResult = command.output().expect("launch treepp").into();
        result.assert_success();
        assert_eq!(result.stdout_utf8(), expected, "option={option}");
        assert_eq!(result.stderr, b"", "option={option}");
    }
}

#[test]
fn structured_formats_never_acquire_the_native_banner() {
    let fixture = tempfile::tempdir().expect("create structured banner fixture");
    let root = fixture.path().join("root");
    fs::create_dir(&root).expect("create structured root");
    fs::write(root.join("visible.txt"), b"visible").expect("write visible file");
    let expected = basic_document(&root);

    for format in ["json", "yaml", "toml"] {
        let result: common::ProcessResult = common::treepp_command()
            .current_dir(fixture.path())
            .env("SystemRoot", "relative-system-root")
            .arg(&root)
            .args(["/B", "/F", "--format", format])
            .output()
            .expect("launch treepp")
            .into();
        result.assert_success();
        assert_eq!(result.stderr, b"", "format={format}");
        assert_eq!(
            parse_document(format, &result.stdout),
            expected,
            "format={format}"
        );
    }
}

#[test]
fn banner_failure_preserves_destination_and_leaves_no_temp_artifact() {
    let fixture = tempfile::tempdir().expect("create banner transaction fixture");
    let root = fixture.path().join("root");
    let output = fixture.path().join("tree.txt");
    fs::create_dir(&root).expect("create banner root");
    fs::write(&output, b"old destination").expect("seed old destination");
    let mut before = fs::read_dir(fixture.path())
        .expect("read fixture")
        .map(|entry| entry.expect("read fixture entry").file_name())
        .collect::<Vec<_>>();
    before.sort();

    let result: common::ProcessResult = common::treepp_command()
        .current_dir(fixture.path())
        .env("SystemRoot", "relative-system-root")
        .arg(&root)
        .args(["/O"])
        .arg(&output)
        .arg("/SI")
        .output()
        .expect("launch treepp")
        .into();
    let mut after = fs::read_dir(fixture.path())
        .expect("read fixture after failure")
        .map(|entry| entry.expect("read fixture entry").file_name())
        .collect::<Vec<_>>();
    after.sort();

    assert_eq!(result.code, 3);
    assert_eq!(result.stdout, b"");
    assert_eq!(result.stderr_utf8(), banner_error());
    assert_eq!(
        fs::read(&output).expect("read preserved destination"),
        b"old destination"
    );
    assert_eq!(after, before);
}
