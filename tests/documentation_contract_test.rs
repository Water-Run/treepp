//! Release-documentation contracts that prevent CLI and packaging drift.

use std::fs;
use std::path::{Path, PathBuf};

const VERSION: &str = "1.0.0";

fn repository_file(path: impl AsRef<Path>) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(path);
    fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display()))
}

fn performance_rows(document: &str) -> Vec<Vec<String>> {
    let start = document
        .find("*Performance comparison")
        .or_else(|| document.find("*性能对比"))
        .expect("performance comparison");
    let end = document[start..]
        .find("\n## ")
        .map(|offset| start + offset)
        .expect("installation section follows performance table");
    document[start..end]
        .lines()
        .filter(|line| line.starts_with("| `"))
        .map(|line| {
            line.split('|')
                .skip(1)
                .take(4)
                .map(|cell| cell.trim().to_owned())
                .collect()
        })
        .collect()
}

#[test]
fn package_and_release_documents_name_exact_version() {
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
            "treepp 0.6.0",
            "treepp-v0.6.0",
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
fn readmes_keep_the_original_user_facing_structure() {
    let readme = repository_file("README.md");
    let readme_zh = repository_file("README-zh.md");
    assert_eq!(
        readme
            .lines()
            .filter(|line| line.starts_with("## "))
            .collect::<Vec<_>>(),
        ["## Installation", "## Quick Reference"]
    );
    assert_eq!(
        readme_zh
            .lines()
            .filter(|line| line.starts_with("## "))
            .collect::<Vec<_>>(),
        ["## 安装", "## 速览"]
    );
    assert!(readme.lines().count() <= 100);
    assert!(readme_zh.lines().count() <= 100);
    for version_specific in [
        "Highlights in",
        "## Verified Release Evidence",
        "## Structured Output",
        "candidate",
        "release gate",
        "的主要能力",
        "## 已验证的发布证据",
        "## 结构化输出",
        "候选版本",
        "发布门禁",
    ] {
        assert!(!readme.contains(version_specific));
        assert!(!readme_zh.contains(version_specific));
    }
}

#[test]
fn readme_performance_tables_match_the_accepted_gate_report() {
    let report: serde_json::Value = serde_json::from_str(&repository_file(
        "docs/superpowers/evidence/1.0.0-performance/raw/gate-report.json",
    ))
    .expect("checked-in gate report must parse");
    assert_eq!(report["schema"], "treepp.benchmark.gates.v1");
    assert_eq!(report["passed"], true);

    let cases = report["cases"]
        .as_array()
        .expect("gate report cases must be an array");
    assert_eq!(cases.len(), 13);
    let labels = [
        "Streaming",
        "Batch /T 1",
        "Batch /T 2",
        "Batch /T 4",
        "Batch /T 8",
        "Batch /T 16",
        "Batch /T 32",
        "Disk usage",
        "Disk usage /L",
        ".gitignore",
        "Wide tree",
        "Deep tree",
        "Many small files",
    ];
    let expected = cases
        .iter()
        .zip(labels)
        .map(|(case, label)| {
            let baseline_ns = case["baseline_median_ns"]
                .as_u64()
                .expect("baseline median");
            let candidate_ns = case["candidate_median_ns"]
                .as_u64()
                .expect("candidate median");
            vec![
                format!("`{label}`"),
                format!("`{:.2}`", baseline_ns as f64 / 1_000_000.0),
                format!("`{:.2}`", candidate_ns as f64 / 1_000_000.0),
                format!("`{:.2}x`", baseline_ns as f64 / candidate_ns as f64),
            ]
        })
        .collect::<Vec<_>>();

    for document in [
        repository_file("README.md"),
        repository_file("README-zh.md"),
    ] {
        assert_eq!(performance_rows(&document), expected);
    }
}
