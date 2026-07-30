//! Release-documentation contracts that prevent CLI and packaging drift.

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::json;

const VERSION: &str = "0.6.0";
const RELEASE_ASSET: &str = "treepp-v0.6.0-windows-x64.zip";

fn repository_file(path: impl AsRef<Path>) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(path);
    fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display()))
}

#[test]
fn package_and_release_documents_name_exact_version_and_asset() {
    let manifest: toml::Value =
        toml::from_str(&repository_file("Cargo.toml")).expect("Cargo.toml must parse");
    assert_eq!(manifest["package"]["version"].as_str(), Some(VERSION));
    assert_eq!(manifest["package"]["rust-version"].as_str(), Some("1.85"));

    let readme = repository_file("README.md");
    let readme_zh = repository_file("README-zh.md");
    let changelog = repository_file("CHANGELOG.md");
    for (name, document) in [
        ("README.md", readme.as_str()),
        ("README-zh.md", readme_zh.as_str()),
        ("CHANGELOG.md", changelog.as_str()),
    ] {
        assert!(
            document.contains(VERSION),
            "{name} must identify version {VERSION}"
        );
    }
    assert_eq!(readme.matches(RELEASE_ASSET).count(), 1);
    assert_eq!(readme_zh.matches(RELEASE_ASSET).count(), 1);
}

#[test]
fn option_references_cover_every_public_option_and_release_default() {
    let english = repository_file("OPTIONS.md");
    let chinese = repository_file("OPTIONS-zh.md");
    for option in [
        "--help",
        "--version",
        "--files",
        "--full-path",
        "--size",
        "--human-readable",
        "--date",
        "--disk-usage",
        "--ascii",
        "--no-indent",
        "--reverse",
        "--level",
        "--include",
        "--exclude",
        "--gitignore",
        "--auto-exclude",
        "--no-auto-exclude",
        "--all",
        "--report",
        "--no-win-banner",
        "--silent",
        "--output",
        "--format",
        "--errors",
        "--batch",
        "--thread",
    ] {
        assert!(english.contains(option), "OPTIONS.md omits {option}");
        assert!(chinese.contains(option), "OPTIONS-zh.md omits {option}");
    }

    for document in [&english, &chinese] {
        assert!(document.contains("treepp.pretty.v2"));
        assert!(document.contains("min("));
        assert!(document.contains("--output -"));
        assert!(document.contains("warn"));
        assert!(document.contains("strict"));
        assert!(document.contains("ignore"));
    }
}

#[test]
fn public_documents_do_not_restore_superseded_claims_or_side_effects() {
    let documents = [
        ("README.md", repository_file("README.md")),
        ("README-zh.md", repository_file("README-zh.md")),
        ("OPTIONS.md", repository_file("OPTIONS.md")),
        ("OPTIONS-zh.md", repository_file("OPTIONS-zh.md")),
        ("CHANGELOG.md", repository_file("CHANGELOG.md")),
    ];
    for (name, document) in &documents {
        for stale in [
            "tree++ version 0.5.0",
            "tree++ version 0.1.0",
            "tree++.zip",
            "bit-for-bit",
            r"X:\__tree++__",
            "treepp.pretty.v1",
        ] {
            assert!(
                !document.contains(stale),
                "{name} contains superseded text {stale:?}"
            );
        }
    }

    assert!(documents[0].1.contains("Windows-only"));
    assert!(
        documents[0]
            .1
            .contains("portable process-level compatibility matrix covers `/A` and `/A /F`")
    );
    assert!(documents[1].1.contains("仅支持 Windows"));
    assert!(
        documents[1]
            .1
            .contains("可跨环境复现的进程级兼容矩阵覆盖 `/A` 和 `/A /F`")
    );
}

#[test]
fn binary_entrypoint_and_test_harness_use_one_library_candidate() {
    let main = repository_file("src/main.rs");
    assert_eq!(main.matches("use treepp::app::{").count(), 1);
    assert_eq!(main.matches("treepp::app::run(").count(), 1);
    for duplicate in [
        "mod app;",
        "mod cli;",
        "mod config;",
        "mod error;",
        "mod output;",
        "mod render;",
        "mod scan;",
    ] {
        assert!(
            !main.contains(duplicate),
            "src/main.rs contains {duplicate}"
        );
    }

    let harness = repository_file("tests/common/mod.rs");
    assert_eq!(
        harness.matches(r#"env!("CARGO_BIN_EXE_treepp")"#).count(),
        1
    );
    for stale in ["current_exe()", "target/debug", "target\\debug"] {
        assert!(
            !harness.contains(stale),
            "tests/common/mod.rs contains stale candidate lookup {stale:?}"
        );
    }
}

#[test]
fn marked_readme_examples_execute_against_the_cargo_candidate() {
    const START: &str = "<!-- treepp-tested-examples:start -->\n```powershell\n";
    const END: &str = "```\n<!-- treepp-tested-examples:end -->";

    let readme = repository_file("README.md");
    assert_eq!(readme.matches(START).count(), 1);
    assert_eq!(readme.matches(END).count(), 1);
    let start = readme.find(START).expect("tested-example start marker") + START.len();
    let end = readme[start..]
        .find(END)
        .map(|offset| start + offset)
        .expect("tested-example end marker");
    let commands: Vec<&str> = readme[start..end].lines().collect();
    assert_eq!(
        commands,
        [
            "treepp <PATH> /F /NB",
            "treepp <PATH> /B /F /NB --format json",
        ]
    );

    let fixture = tempfile::tempdir().expect("create documentation example fixture");
    let root = fixture.path().join("tree");
    fs::create_dir_all(root.join("child")).expect("create documentation child directory");
    fs::write(root.join("example.txt"), b"example").expect("write documentation example file");
    let canonical_root = dunce::canonicalize(&root).expect("canonicalize documentation fixture");
    let root_argument = root
        .to_str()
        .expect("documentation fixture path is Unicode");

    let text = common::run_treepp(fixture.path(), &[root_argument, "/F", "/NB"]);
    text.assert_success();
    assert_eq!(text.stderr, b"");
    assert_eq!(
        text.stdout_utf8(),
        format!(
            "{}\n│   example.txt\n│   \n└───child\n",
            canonical_root.to_string_lossy().to_uppercase()
        )
    );

    let structured = common::run_treepp(
        fixture.path(),
        &[root_argument, "/B", "/F", "/NB", "--format", "json"],
    );
    structured.assert_success();
    assert_eq!(structured.stderr, b"");
    let actual: serde_json::Value =
        serde_json::from_slice(&structured.stdout).expect("README JSON example is valid");
    assert_eq!(
        actual,
        json!({
            "schema": "treepp.pretty.v2",
            "complete": true,
            "diagnostics": [],
            "root": {
                "type": "directory",
                "name": "tree",
                "path": canonical_root.to_string_lossy(),
                "children": [
                    {
                        "type": "file",
                        "name": "example.txt"
                    },
                    {
                        "type": "directory",
                        "name": "child",
                        "children": []
                    }
                ]
            }
        })
    );
}
