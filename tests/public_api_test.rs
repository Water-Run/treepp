use std::fs::{self, Metadata};

use tempfile::TempDir;
use treepp::config::Config;
use treepp::error::{
    BannerProcessOperation, BannerProcessStream, OutputError, RenderError, TreeppError,
    TreeppResult,
};
use treepp::output::{
    DiagnosticKind as StructuredDiagnosticKind,
    DiagnosticOperation as StructuredDiagnosticOperation, DiagnosticRecord, SCHEMA_VERSION,
    ScanExclusions, StructuredDocument, StructuredNode, StructuredSummary, build_document,
    serialize_json, serialize_toml, serialize_yaml,
};
use treepp::scan::{
    Diagnostic, DiagnosticKind, DiagnosticOperation, EntryKind, EntryMetadata, ScanOutcome,
    StreamControl, StreamEntry, StreamEvent, TreeNode, VisibleStats, compile_pattern, is_hidden,
    scan, scan_streaming, sort_tree,
};

type StreamingCallback = fn(StreamEvent) -> TreeppResult<StreamControl>;
type StreamingFacade =
    fn(&Config, &ScanExclusions, StreamingCallback) -> TreeppResult<ScanOutcome<()>>;
type TextRenderFacade = fn(
    &ScanOutcome<TreeNode>,
    &Config,
    Option<&treepp::render::WinBanner>,
) -> Result<String, RenderError>;
type HeaderRenderFacade = fn(
    &treepp::render::StreamRenderer,
    &std::path::Path,
    bool,
    Option<&treepp::render::WinBanner>,
) -> Result<String, RenderError>;

fn assert_scan_clock<T: treepp::scan::Clock>() {}

fn assert_legacy_app_clock<T: treepp::app::Clock>() {}

fn assert_public_type<T>() {}

fn continue_streaming(_: StreamEvent) -> Result<StreamControl, TreeppError> {
    Ok(StreamControl::Continue)
}

#[test]
fn windows_banner_model_remains_public_at_the_render_facade() {
    let banner = treepp::render::WinBanner {
        volume_line: "volume ".to_string(),
        serial_line: "serial".to_string(),
        no_subfolder: "no subfolders ".to_string(),
    };
    let treepp::render::WinBanner {
        volume_line,
        serial_line,
        no_subfolder,
    } = banner;

    assert_eq!(volume_line, "volume ");
    assert_eq!(serial_line, "serial");
    assert_eq!(no_subfolder, "no subfolders ");
}

#[test]
fn native_banner_process_support_types_are_public() {
    assert_public_type::<BannerProcessOperation>();
    assert_public_type::<BannerProcessStream>();
    assert_eq!(BannerProcessOperation::Spawn, BannerProcessOperation::Spawn);
    assert_eq!(BannerProcessStream::Stdout, BannerProcessStream::Stdout);
}

#[test]
fn structured_v2_serializer_signatures_are_public() {
    let _json: fn(&StructuredDocument) -> Result<String, OutputError> = serialize_json;
    let _yaml: fn(&StructuredDocument) -> Result<String, OutputError> = serialize_yaml;
    let _toml: fn(&StructuredDocument) -> Result<String, OutputError> = serialize_toml;
}

#[test]
fn structured_v2_schema_types_are_public() {
    let diagnostic = DiagnosticRecord {
        path: r"C:\root\entry".to_string(),
        operation: StructuredDiagnosticOperation::Metadata,
        kind: StructuredDiagnosticKind::NotFound,
        message: "gone".to_string(),
        os_code: None,
    };
    let summary = StructuredSummary {
        directories: 0,
        files: Some(0),
        elapsed_ms: 0,
    };
    let file = StructuredNode::File {
        name: "entry.txt".to_string(),
        path: Some(r"C:\root\entry.txt".to_string()),
        modified: Some("2026-01-02T03:04:05Z".to_string()),
        size: Some(5),
    };
    let root = StructuredNode::Directory {
        name: "root".to_string(),
        path: Some(r"C:\root".to_string()),
        modified: None,
        disk_usage: None,
        children: vec![file],
    };
    let document = StructuredDocument {
        schema: SCHEMA_VERSION.to_string(),
        complete: false,
        diagnostics: vec![diagnostic],
        summary: Some(summary),
        root,
    };

    assert_public_type::<StructuredDiagnosticKind>();
    assert_public_type::<StructuredDiagnosticOperation>();
    assert_public_type::<DiagnosticRecord>();
    assert_public_type::<StructuredDocument>();
    assert_public_type::<StructuredNode>();
    assert_public_type::<StructuredSummary>();
    let _: &str = SCHEMA_VERSION;
    assert_eq!(document.schema, "treepp.pretty.v2");

    let minimal = r#"{
        "schema": "treepp.pretty.v2",
        "complete": true,
        "diagnostics": [],
        "root": {
            "type": "directory",
            "name": "root",
            "children": []
        }
    }"#;
    let parsed: treepp::output::StructuredDocument = serde_json::from_str(minimal).unwrap();
    match parsed.root {
        treepp::output::StructuredNode::Directory { name, children, .. } => {
            assert_eq!(name, "root");
            assert!(children.is_empty());
            for child in children {
                match child {
                    treepp::output::StructuredNode::Directory { .. } => {}
                    treepp::output::StructuredNode::File { .. } => {}
                }
            }
        }
        treepp::output::StructuredNode::File { .. } => panic!("root must be a directory"),
    }
}

#[test]
fn structured_document_builder_is_public() {
    let _build: fn(
        &treepp::scan::ScanOutcome<treepp::scan::TreeNode>,
        &treepp::config::Config,
    ) -> Result<treepp::output::StructuredDocument, treepp::error::OutputError> =
        treepp::output::build_document;
}

#[test]
fn scanner_clock_is_public_and_legacy_app_path_is_preserved() {
    let _scan: fn(
        &treepp::config::Config,
        &treepp::output::ScanExclusions,
    ) -> treepp::error::TreeppResult<
        treepp::scan::ScanOutcome<treepp::scan::TreeNode>,
    > = treepp::scan::scan;

    assert_scan_clock::<treepp::scan::SystemClock>();
    assert_legacy_app_clock::<treepp::app::SystemClock>();
    assert_public_type::<Diagnostic>();
    assert_public_type::<DiagnosticKind>();
    assert_public_type::<DiagnosticOperation>();
    assert_public_type::<EntryKind>();
    assert_public_type::<EntryMetadata>();
    assert_public_type::<ScanOutcome<TreeNode>>();
    assert_public_type::<StreamControl>();
    assert_public_type::<StreamEntry>();
    assert_public_type::<StreamEvent>();
    assert_public_type::<TreeNode>();
    assert_public_type::<VisibleStats>();

    let _: fn(&Metadata) -> bool = is_hidden;
    let _: fn(&mut TreeNode, bool) = sort_tree;
    let _ = compile_pattern("*.rs");
}

#[test]
fn public_scan_exclusions_default_is_accepted_by_both_scanners() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("entry.txt"), b"entry").unwrap();
    let mut config = Config::with_root(dir.path().to_path_buf());
    config.scan.show_files = true;
    let exclusions = ScanExclusions::default();

    let batch = scan(&config, &exclusions).unwrap();
    let streaming_result: TreeppResult<ScanOutcome<()>> =
        scan_streaming(&config, &exclusions, continue_streaming);
    let streaming = streaming_result.unwrap();
    let mut streamed_paths = Vec::new();
    let _ = scan_streaming(&config, &exclusions, |event| {
        if let StreamEvent::Entry(entry) = event {
            streamed_paths.push(entry.path);
        }
        Ok(StreamControl::Continue)
    })
    .unwrap();

    assert_eq!(batch.value.path, dir.path());
    assert_eq!(batch.value.children.len(), 1);
    assert_eq!(batch.value.children[0].path, dir.path().join("entry.txt"));
    assert_eq!(
        batch.visible_stats,
        VisibleStats {
            directories: 0,
            files: 1,
        }
    );
    assert!(batch.complete);
    assert!(batch.diagnostics.is_empty());
    assert_eq!(
        streaming.visible_stats,
        VisibleStats {
            directories: 0,
            files: 1,
        }
    );
    assert!(streaming.complete);
    assert!(streaming.diagnostics.is_empty());
    assert_eq!(streamed_paths, vec![dir.path().join("entry.txt")]);
}

#[test]
fn public_scanner_api_uses_outcomes_without_transitional_stats() {
    let _: fn(&Config, &ScanExclusions) -> TreeppResult<ScanOutcome<TreeNode>> = scan;
    let _: StreamingFacade = scan_streaming::<StreamingCallback>;
    let _: TextRenderFacade = treepp::render::render;
    let _: HeaderRenderFacade = treepp::render::StreamRenderer::render_header;
    let _: fn(&treepp::render::StreamRenderer, VisibleStats, std::time::Duration) -> String =
        treepp::render::StreamRenderer::render_report;

    assert_public_type::<ScanOutcome<TreeNode>>();
    assert_public_type::<ScanOutcome<()>>();
    assert_public_type::<VisibleStats>();
    assert_public_type::<TreeNode>();
    assert_public_type::<StreamControl>();
    assert_public_type::<StreamEntry>();
    assert_public_type::<StreamEvent>();
    assert_public_type::<Diagnostic>();
    assert_public_type::<DiagnosticKind>();
    assert_public_type::<DiagnosticOperation>();

    let renderer = treepp::render::StreamRenderer::new(
        treepp::render::StreamRenderConfig::from_config(&Config::default()),
    );
    let report = renderer.render_report(
        VisibleStats {
            directories: u64::from(u32::MAX) + 1,
            files: u64::from(u32::MAX) + 2,
        },
        std::time::Duration::ZERO,
    );
    assert_eq!(report, "");
}

#[test]
fn structured_v2_schema_and_serializers_are_public_and_frozen() {
    let _build: fn(&ScanOutcome<TreeNode>, &Config) -> Result<StructuredDocument, OutputError> =
        build_document;
    let _json: fn(&StructuredDocument) -> Result<String, OutputError> = serialize_json;
    let _yaml: fn(&StructuredDocument) -> Result<String, OutputError> = serialize_yaml;
    let _toml: fn(&StructuredDocument) -> Result<String, OutputError> = serialize_toml;

    assert_eq!(SCHEMA_VERSION, "treepp.pretty.v2");
    let operations = [
        StructuredDiagnosticOperation::ReadDirectory,
        StructuredDiagnosticOperation::ReadEntry,
        StructuredDiagnosticOperation::Metadata,
        StructuredDiagnosticOperation::GitignoreRead,
        StructuredDiagnosticOperation::GitignoreParse,
        StructuredDiagnosticOperation::GitignoreBuild,
    ];
    let kinds = [
        StructuredDiagnosticKind::PermissionDenied,
        StructuredDiagnosticKind::NotFound,
        StructuredDiagnosticKind::InvalidData,
        StructuredDiagnosticKind::Io,
    ];
    let diagnostics: Vec<_> = operations
        .into_iter()
        .enumerate()
        .map(|(index, operation)| DiagnosticRecord {
            path: format!(r"C:\root\fault-{index}"),
            operation,
            kind: kinds[index % kinds.len()].clone(),
            message: format!("fault {index}"),
            os_code: (index == 0).then_some(5),
        })
        .collect();
    let nested_file = StructuredNode::File {
        name: "nested.txt".to_owned(),
        path: Some(r"C:\root\child\nested.txt".to_owned()),
        modified: Some("2026-07-30T00:00:00.000Z".to_owned()),
        size: Some(7),
    };
    let child = StructuredNode::Directory {
        name: "child".to_owned(),
        path: Some(r"C:\root\child".to_owned()),
        modified: None,
        disk_usage: Some(7),
        children: vec![nested_file],
    };
    let document = StructuredDocument {
        schema: SCHEMA_VERSION.to_owned(),
        complete: false,
        diagnostics,
        summary: Some(StructuredSummary {
            directories: 1,
            files: Some(1),
            elapsed_ms: 9,
        }),
        root: StructuredNode::Directory {
            name: "root".to_owned(),
            path: Some(r"C:\root".to_owned()),
            modified: None,
            disk_usage: Some(7),
            children: vec![child],
        },
    };
    let StructuredNode::Directory { children, .. } = &document.root else {
        panic!("publicly constructed root must be a directory")
    };
    let StructuredNode::Directory {
        children: nested, ..
    } = &children[0]
    else {
        panic!("publicly constructed child must be a directory")
    };
    assert!(matches!(nested[0], StructuredNode::File { .. }));

    let json: StructuredDocument =
        serde_json::from_str(include_str!("golden/structured-v2.json")).unwrap();
    let yaml: StructuredDocument =
        serde_yaml::from_str(include_str!("golden/structured-v2.yaml")).unwrap();
    let toml: StructuredDocument =
        toml::from_str(include_str!("golden/structured-v2.toml")).unwrap();
    assert_eq!(json, yaml);
    assert_eq!(yaml, toml);
    assert_eq!(json.schema, SCHEMA_VERSION);
    let StructuredNode::Directory { children, .. } = json.root else {
        panic!("golden root must be a directory")
    };
    let StructuredNode::Directory {
        children: alpha_children,
        ..
    } = &children[2]
    else {
        panic!("golden alpha must be a directory")
    };
    assert!(matches!(
        alpha_children[0],
        StructuredNode::File { ref name, .. } if name == "nested.rs"
    ));
}
