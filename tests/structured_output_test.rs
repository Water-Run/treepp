//! End-to-end contracts for the recursive structured-output v2 document.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs::{self, File, FileTimes};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Map, Value};
use tempfile::TempDir;
use treepp::config::{Config, PathMode};
use treepp::error::OutputError;
use treepp::output::{
    DiagnosticKind, DiagnosticOperation, DiagnosticRecord, SCHEMA_VERSION, ScanExclusions,
    StructuredDocument, StructuredNode, StructuredSummary, build_document, serialize_json,
    serialize_toml, serialize_yaml,
};
use treepp::scan::{
    Diagnostic as ScanDiagnostic, DiagnosticKind as ScanDiagnosticKind,
    DiagnosticOperation as ScanDiagnosticOperation, EntryKind, EntryMetadata, ScanOutcome,
    StreamControl, StreamEvent, TreeNode, VisibleStats, scan, scan_streaming,
};

const ROOT: &str = r"D:\fixture\root";
const ROOT_TIME: &str = "2026-07-18T10:20:30.123Z";
const ROOT_FILE_TIME: &str = "2026-07-18T10:20:30.124Z";
const ALPHA_TIME: &str = "2026-07-18T10:20:30.125Z";
const NESTED_TIME: &str = "2026-07-18T10:20:30.126Z";
const GRAND_TIME: &str = "2026-07-18T10:20:30.127Z";
const DEEP_TIME: &str = "2026-07-18T10:20:30.128Z";
const OMEGA_TIME: &str = "2026-07-18T10:20:30.129Z";
const ONLY_TIME: &str = "2026-07-18T10:20:30.130Z";

#[derive(Clone, Copy, Debug)]
enum Format {
    Json,
    Yaml,
    Toml,
}

impl Format {
    const ALL: [Self; 3] = [Self::Json, Self::Yaml, Self::Toml];

    fn name(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::Yaml => "yaml",
            Self::Toml => "toml",
        }
    }

    fn serialize(self, document: &StructuredDocument) -> Result<String, OutputError> {
        match self {
            Self::Json => serialize_json(document),
            Self::Yaml => serialize_yaml(document),
            Self::Toml => serialize_toml(document),
        }
    }

    fn normalized_value(self, text: &str) -> Result<Value, String> {
        match self {
            Self::Json => serde_json::from_str(text).map_err(|error| error.to_string()),
            Self::Yaml => {
                let value: serde_yaml::Value =
                    serde_yaml::from_str(text).map_err(|error| error.to_string())?;
                serde_json::to_value(value).map_err(|error| error.to_string())
            }
            Self::Toml => {
                let value: toml::Value = toml::from_str(text).map_err(|error| error.to_string())?;
                serde_json::to_value(value).map_err(|error| error.to_string())
            }
        }
    }

    fn encode_value(self, value: &Value) -> Result<String, String> {
        match self {
            Self::Json => serde_json::to_string_pretty(value).map_err(|error| error.to_string()),
            Self::Yaml => serde_yaml::to_string(value).map_err(|error| error.to_string()),
            Self::Toml => toml::to_string(value).map_err(|error| error.to_string()),
        }
    }
}

fn fixed_time(milliseconds: u32) -> SystemTime {
    let timestamp = format!("2026-07-18T10:20:30.{milliseconds:03}Z");
    let parsed = DateTime::parse_from_rfc3339(&timestamp)
        .expect("fixed timestamp must parse")
        .with_timezone(&Utc);
    SystemTime::from(parsed)
}

fn metadata(size: u64, modified_ms: Option<u32>) -> EntryMetadata {
    EntryMetadata {
        size,
        modified: modified_ms.map(fixed_time),
        created: None,
    }
}

fn file(path: &str, size: u64, modified_ms: Option<u32>) -> TreeNode {
    TreeNode::new(
        PathBuf::from(path),
        EntryKind::File,
        metadata(size, modified_ms),
    )
}

fn directory(
    path: &str,
    modified_ms: Option<u32>,
    disk_usage: u64,
    children: Vec<TreeNode>,
) -> TreeNode {
    let mut node = TreeNode::with_children(
        PathBuf::from(path),
        EntryKind::Directory,
        metadata(0, modified_ms),
        children,
    );
    node.disk_usage = Some(disk_usage);
    node
}

fn fixed_tree() -> TreeNode {
    directory(
        ROOT,
        Some(123),
        1_500,
        vec![
            file(r"D:\fixture\root\root.txt", 100, Some(124)),
            file(r"D:\fixture\root\z.bin", 200, None),
            directory(
                r"D:\fixture\root\alpha",
                Some(125),
                700,
                vec![
                    file(r"D:\fixture\root\alpha\nested.rs", 300, Some(126)),
                    directory(r"D:\fixture\root\alpha\empty", None, 0, Vec::new()),
                    directory(
                        r"D:\fixture\root\alpha\grand",
                        Some(127),
                        400,
                        vec![file(
                            r"D:\fixture\root\alpha\grand\deep.log",
                            400,
                            Some(128),
                        )],
                    ),
                ],
            ),
            directory(
                r"D:\fixture\root\omega",
                Some(129),
                500,
                vec![file(r"D:\fixture\root\omega\only.dat", 500, Some(130))],
            ),
        ],
    )
}

fn scan_diagnostic(
    path: &str,
    operation: ScanDiagnosticOperation,
    kind: ScanDiagnosticKind,
    message: &str,
    os_code: Option<i32>,
) -> ScanDiagnostic {
    ScanDiagnostic {
        path: PathBuf::from(path),
        operation,
        kind,
        message: message.to_owned(),
        os_code,
    }
}

fn fixed_outcome() -> ScanOutcome<TreeNode> {
    ScanOutcome {
        value: fixed_tree(),
        visible_stats: VisibleStats {
            directories: 4,
            files: 5,
        },
        diagnostics: vec![
            scan_diagnostic(
                r"D:\fixture\root\alpha\gone.txt",
                ScanDiagnosticOperation::Metadata,
                ScanDiagnosticKind::NotFound,
                "entry vanished",
                Some(2),
            ),
            scan_diagnostic(
                r"D:\fixture\root\omega\.gitignore",
                ScanDiagnosticOperation::GitignoreParse,
                ScanDiagnosticKind::InvalidData,
                "bad rule",
                None,
            ),
        ],
        complete: false,
        duration: Duration::from_micros(7_999),
    }
}

fn fixed_config() -> Config {
    let mut config = Config::with_root(PathBuf::from(ROOT));
    config.batch_mode = true;
    config.scan.show_files = true;
    config.render.show_size = true;
    config.render.show_date = true;
    config.render.show_disk_usage = true;
    config.render.path_mode = PathMode::Full;
    config.render.show_report = true;
    config
}

fn node_file(
    name: &str,
    path: Option<&str>,
    modified: Option<&str>,
    size: Option<u64>,
) -> StructuredNode {
    StructuredNode::File {
        name: name.to_owned(),
        path: path.map(str::to_owned),
        modified: modified.map(str::to_owned),
        size,
    }
}

fn node_directory(
    name: &str,
    path: Option<&str>,
    modified: Option<&str>,
    disk_usage: Option<u64>,
    children: Vec<StructuredNode>,
) -> StructuredNode {
    StructuredNode::Directory {
        name: name.to_owned(),
        path: path.map(str::to_owned),
        modified: modified.map(str::to_owned),
        disk_usage,
        children,
    }
}

fn fixed_document() -> StructuredDocument {
    StructuredDocument {
        schema: SCHEMA_VERSION.to_owned(),
        complete: false,
        diagnostics: vec![
            DiagnosticRecord {
                path: r"D:\fixture\root\alpha\gone.txt".to_owned(),
                operation: DiagnosticOperation::Metadata,
                kind: DiagnosticKind::NotFound,
                message: "entry vanished".to_owned(),
                os_code: Some(2),
            },
            DiagnosticRecord {
                path: r"D:\fixture\root\omega\.gitignore".to_owned(),
                operation: DiagnosticOperation::GitignoreParse,
                kind: DiagnosticKind::InvalidData,
                message: "bad rule".to_owned(),
                os_code: None,
            },
        ],
        summary: Some(StructuredSummary {
            directories: 4,
            files: Some(5),
            elapsed_ms: 7,
        }),
        root: node_directory(
            "root",
            Some(ROOT),
            Some(ROOT_TIME),
            Some(1_500),
            vec![
                node_file(
                    "root.txt",
                    Some(r"D:\fixture\root\root.txt"),
                    Some(ROOT_FILE_TIME),
                    Some(100),
                ),
                node_file("z.bin", Some(r"D:\fixture\root\z.bin"), None, Some(200)),
                node_directory(
                    "alpha",
                    Some(r"D:\fixture\root\alpha"),
                    Some(ALPHA_TIME),
                    Some(700),
                    vec![
                        node_file(
                            "nested.rs",
                            Some(r"D:\fixture\root\alpha\nested.rs"),
                            Some(NESTED_TIME),
                            Some(300),
                        ),
                        node_directory(
                            "empty",
                            Some(r"D:\fixture\root\alpha\empty"),
                            None,
                            Some(0),
                            Vec::new(),
                        ),
                        node_directory(
                            "grand",
                            Some(r"D:\fixture\root\alpha\grand"),
                            Some(GRAND_TIME),
                            Some(400),
                            vec![node_file(
                                "deep.log",
                                Some(r"D:\fixture\root\alpha\grand\deep.log"),
                                Some(DEEP_TIME),
                                Some(400),
                            )],
                        ),
                    ],
                ),
                node_directory(
                    "omega",
                    Some(r"D:\fixture\root\omega"),
                    Some(OMEGA_TIME),
                    Some(500),
                    vec![node_file(
                        "only.dat",
                        Some(r"D:\fixture\root\omega\only.dat"),
                        Some(ONLY_TIME),
                        Some(500),
                    )],
                ),
            ],
        ),
    }
}

fn omission_document() -> StructuredDocument {
    StructuredDocument {
        schema: SCHEMA_VERSION.to_owned(),
        complete: true,
        diagnostics: Vec::new(),
        summary: None,
        root: node_directory(
            "root",
            Some(ROOT),
            None,
            None,
            vec![
                node_directory("empty", None, None, None, Vec::new()),
                node_file("plain.txt", None, None, None),
            ],
        ),
    }
}

fn collect_names(node: &StructuredNode, names: &mut Vec<String>) {
    match node {
        StructuredNode::Directory { name, children, .. } => {
            names.push(name.clone());
            for child in children {
                collect_names(child, names);
            }
        }
        StructuredNode::File { name, .. } => names.push(name.clone()),
    }
}

fn assert_one_terminal_lf(text: &str, format: Format) {
    assert!(
        text.ends_with('\n'),
        "{} output lacks a terminal LF",
        format.name()
    );
    assert!(
        !text.ends_with("\n\n"),
        "{} output has a double terminal LF",
        format.name()
    );
}

fn keys(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|item| (*item).to_owned()).collect()
}

fn object<'a>(value: &'a Value, path: &str) -> Result<&'a Map<String, Value>, String> {
    value
        .as_object()
        .ok_or_else(|| format!("{path}: expected object"))
}

fn object_mut<'a>(value: &'a mut Value, path: &str) -> &'a mut Map<String, Value> {
    value
        .as_object_mut()
        .unwrap_or_else(|| panic!("{path}: expected mutable object"))
}

fn array<'a>(value: &'a Value, path: &str) -> Result<&'a [Value], String> {
    value
        .as_array()
        .map(Vec::as_slice)
        .ok_or_else(|| format!("{path}: expected array"))
}

fn array_mut<'a>(value: &'a mut Value, path: &str) -> &'a mut Vec<Value> {
    value
        .as_array_mut()
        .unwrap_or_else(|| panic!("{path}: expected mutable array"))
}

fn exact_keys(
    map: &Map<String, Value>,
    required: &[&str],
    optional: &[&str],
    path: &str,
) -> Result<(), String> {
    let actual: BTreeSet<_> = map.keys().cloned().collect();
    let allowed: BTreeSet<_> = required
        .iter()
        .chain(optional)
        .map(|key| (*key).to_owned())
        .collect();
    for key in required {
        if !map.contains_key(*key) {
            return Err(format!("{path}.{key}: required field is absent"));
        }
    }
    let unknown: Vec<_> = actual.difference(&allowed).cloned().collect();
    if !unknown.is_empty() {
        return Err(format!("{path}: unknown fields {unknown:?}"));
    }
    Ok(())
}

fn string_field<'a>(map: &'a Map<String, Value>, key: &str, path: &str) -> Result<&'a str, String> {
    map.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{path}.{key}: expected string"))
}

fn optional_string(map: &Map<String, Value>, key: &str, path: &str) -> Result<(), String> {
    if map.contains_key(key) {
        let _ = string_field(map, key, path)?;
    }
    Ok(())
}

fn unsigned_field(map: &Map<String, Value>, key: &str, path: &str) -> Result<u64, String> {
    map.get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("{path}.{key}: expected nonnegative integral number"))
}

fn optional_unsigned(map: &Map<String, Value>, key: &str, path: &str) -> Result<(), String> {
    if map.contains_key(key) {
        let _ = unsigned_field(map, key, path)?;
    }
    Ok(())
}

fn validate_diagnostic(value: &Value, path: &str) -> Result<(), String> {
    let map = object(value, path)?;
    exact_keys(
        map,
        &["path", "operation", "kind", "message"],
        &["os_code"],
        path,
    )?;
    let _ = string_field(map, "path", path)?;
    let operation = string_field(map, "operation", path)?;
    if ![
        "read_directory",
        "read_entry",
        "metadata",
        "gitignore_read",
        "gitignore_parse",
        "gitignore_build",
    ]
    .contains(&operation)
    {
        return Err(format!("{path}.operation: unknown operation {operation:?}"));
    }
    let kind = string_field(map, "kind", path)?;
    if !["permission_denied", "not_found", "invalid_data", "io"].contains(&kind) {
        return Err(format!("{path}.kind: unknown kind {kind:?}"));
    }
    let _ = string_field(map, "message", path)?;
    if let Some(os_code) = map.get("os_code") {
        let code = os_code
            .as_i64()
            .ok_or_else(|| format!("{path}.os_code: expected signed integral number"))?;
        i32::try_from(code).map_err(|_| format!("{path}.os_code: outside i32 range"))?;
    }
    Ok(())
}

fn validate_summary(value: &Value, path: &str) -> Result<(), String> {
    let map = object(value, path)?;
    exact_keys(map, &["directories", "elapsed_ms"], &["files"], path)?;
    let _ = unsigned_field(map, "directories", path)?;
    let _ = unsigned_field(map, "elapsed_ms", path)?;
    optional_unsigned(map, "files", path)
}

fn validate_node(value: &Value, path: &str) -> Result<(), String> {
    let map = object(value, path)?;
    let node_type = string_field(map, "type", path)?;
    match node_type {
        "directory" => {
            exact_keys(
                map,
                &["type", "name", "children"],
                &["path", "modified", "disk_usage"],
                path,
            )?;
            let _ = string_field(map, "name", path)?;
            optional_string(map, "path", path)?;
            optional_string(map, "modified", path)?;
            optional_unsigned(map, "disk_usage", path)?;
            for (index, child) in array(
                map.get("children")
                    .expect("required children checked immediately above"),
                &format!("{path}.children"),
            )?
            .iter()
            .enumerate()
            {
                validate_node(child, &format!("{path}.children[{index}]"))?;
            }
            Ok(())
        }
        "file" => {
            exact_keys(map, &["type", "name"], &["path", "modified", "size"], path)?;
            let _ = string_field(map, "name", path)?;
            optional_string(map, "path", path)?;
            optional_string(map, "modified", path)?;
            optional_unsigned(map, "size", path)
        }
        _ => Err(format!("{path}.type: unknown node tag {node_type:?}")),
    }
}

fn validate_normalized_document(value: &Value) -> Result<(), String> {
    let map = object(value, "document")?;
    exact_keys(
        map,
        &["schema", "complete", "diagnostics", "root"],
        &["summary"],
        "document",
    )?;
    if string_field(map, "schema", "document")? != SCHEMA_VERSION {
        return Err("document.schema: unsupported schema".to_owned());
    }
    map.get("complete")
        .and_then(Value::as_bool)
        .ok_or_else(|| "document.complete: expected boolean".to_owned())?;
    for (index, diagnostic) in array(
        map.get("diagnostics")
            .expect("required diagnostics checked immediately above"),
        "document.diagnostics",
    )?
    .iter()
    .enumerate()
    {
        validate_diagnostic(diagnostic, &format!("document.diagnostics[{index}]"))?;
    }
    if let Some(summary) = map.get("summary") {
        validate_summary(summary, "document.summary")?;
    }
    validate_node(
        map.get("root")
            .expect("required root checked immediately above"),
        "document.root",
    )
}

fn semantic_projection(format: Format, text: &str) -> Result<StructuredDocument, String> {
    let normalized = format.normalized_value(text)?;
    validate_normalized_document(&normalized)?;
    match format {
        Format::Json => serde_json::from_str(text).map_err(|error| error.to_string()),
        Format::Yaml => serde_yaml::from_str(text).map_err(|error| error.to_string()),
        Format::Toml => toml::from_str(text).map_err(|error| error.to_string()),
    }
}

fn decode_candidate_v2(format: Format, bytes: &[u8]) -> Result<StructuredDocument, String> {
    let text = std::str::from_utf8(bytes).map_err(|error| error.to_string())?;
    let document: StructuredDocument = match format {
        Format::Json => serde_json::from_str(text).map_err(|error| error.to_string())?,
        Format::Yaml => serde_yaml::from_str(text).map_err(|error| error.to_string())?,
        Format::Toml => toml::from_str(text).map_err(|error| error.to_string())?,
    };
    if document.schema != SCHEMA_VERSION {
        return Err(format!(
            "schema version mismatch: expected {SCHEMA_VERSION}, actual {}",
            document.schema
        ));
    }
    Ok(document)
}

fn contains_null(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Array(values) => values.iter().any(contains_null),
        Value::Object(map) => map.values().any(contains_null),
        _ => false,
    }
}

fn all_round_trip(document: &StructuredDocument) -> Vec<(Format, String, StructuredDocument)> {
    Format::ALL
        .into_iter()
        .map(|format| {
            let text = format
                .serialize(document)
                .unwrap_or_else(|error| panic!("{} serialization failed: {error}", format.name()));
            let parsed = semantic_projection(format, &text)
                .unwrap_or_else(|error| panic!("{} projection failed: {error}", format.name()));
            (format, text, parsed)
        })
        .collect()
}

#[test]
fn structured_v2_formats_retain_exact_semantic_parity() {
    let built =
        build_document(&fixed_outcome(), &fixed_config()).expect("builder fixture succeeds");
    let expected = fixed_document();
    assert_eq!(built, expected, "Task-2 builder fixture is exact");

    let decoded_goldens: Vec<_> = Format::ALL
        .into_iter()
        .map(|format| {
            let bytes = fs::read(golden_path(format))
                .unwrap_or_else(|error| panic!("{} golden read failed: {error}", format.name()));
            let typed = decode_candidate_v2(format, &bytes)
                .unwrap_or_else(|error| panic!("{} golden decode failed: {error}", format.name()));
            let generic = format
                .normalized_value(std::str::from_utf8(&bytes).expect("golden is UTF-8"))
                .expect("golden generic projection");
            validate_normalized_document(&generic).expect("golden strict projection");
            assert!(!contains_null(&generic), "{} has no null", format.name());
            typed
        })
        .collect();
    assert_eq!(decoded_goldens, vec![expected.clone(); 3]);

    for (format, text, parsed) in all_round_trip(&built) {
        assert_one_terminal_lf(&text, format);
        assert_eq!(parsed, expected, "{} typed round trip", format.name());
    }

    let hundred_files = StructuredDocument {
        schema: SCHEMA_VERSION.to_owned(),
        complete: true,
        diagnostics: Vec::new(),
        summary: None,
        root: node_directory(
            "root",
            Some(ROOT),
            None,
            None,
            (0..100)
                .rev()
                .map(|index| node_file(&format!("file-{index:03}.txt"), None, None, Some(index)))
                .collect(),
        ),
    };
    for (format, _, parsed) in all_round_trip(&hundred_files) {
        let mut names = Vec::new();
        collect_names(&parsed.root, &mut names);
        assert_eq!(names.len(), 101, "{} 100-file cardinality", format.name());
        assert_eq!(names[1], "file-099.txt", "{} first file", format.name());
        assert_eq!(names[100], "file-000.txt", "{} last file", format.name());
        let expected_names: Vec<_> = std::iter::once("root".to_owned())
            .chain((0..100).rev().map(|index| format!("file-{index:03}.txt")))
            .collect();
        assert_eq!(names, expected_names, "{} 100-file order", format.name());
    }

    let fifty_directories = StructuredDocument {
        schema: SCHEMA_VERSION.to_owned(),
        complete: true,
        diagnostics: Vec::new(),
        summary: None,
        root: node_directory(
            "root",
            Some(ROOT),
            None,
            None,
            (0..50)
                .rev()
                .map(|index| {
                    node_directory(&format!("dir-{index:03}"), None, None, None, Vec::new())
                })
                .collect(),
        ),
    };
    for (format, _, parsed) in all_round_trip(&fifty_directories) {
        let mut names = Vec::new();
        collect_names(&parsed.root, &mut names);
        assert_eq!(
            names.len(),
            51,
            "{} 50-directory cardinality",
            format.name()
        );
        assert_eq!(names[1], "dir-049", "{} first directory", format.name());
        assert_eq!(names[50], "dir-000", "{} last directory", format.name());
        let expected_names: Vec<_> = std::iter::once("root".to_owned())
            .chain((0..50).rev().map(|index| format!("dir-{index:03}")))
            .collect();
        assert_eq!(
            names,
            expected_names,
            "{} 50-directory order",
            format.name()
        );
    }

    let special_names = StructuredDocument {
        schema: SCHEMA_VERSION.to_owned(),
        complete: true,
        diagnostics: Vec::new(),
        summary: None,
        root: node_directory(
            "带 空格 root",
            Some(r"D:\fixture\带 空格 root"),
            None,
            None,
            vec![
                node_file("space name.txt", None, None, None),
                node_file("中文 名称.txt", None, None, None),
                node_directory("目录 空格", None, None, None, Vec::new()),
            ],
        ),
    };
    for (format, _, parsed) in all_round_trip(&special_names) {
        let mut names = Vec::new();
        collect_names(&parsed.root, &mut names);
        assert_eq!(
            names,
            [
                "带 空格 root",
                "space name.txt",
                "中文 名称.txt",
                "目录 空格"
            ],
            "{} special names",
            format.name()
        );
    }
}

fn toml_table<'a>(value: &'a toml::Value, path: &str) -> &'a toml::Table {
    value
        .as_table()
        .unwrap_or_else(|| panic!("{path}: expected TOML table"))
}

fn toml_array<'a>(value: &'a toml::Value, path: &str) -> &'a [toml::Value] {
    value
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_else(|| panic!("{path}: expected TOML array"))
}

fn assert_direct_recursive_toml_node(value: &toml::Value, path: &str) {
    let table = toml_table(value, path);
    assert!(!table.contains_key("files"), "{path}: legacy files table");
    assert!(!table.contains_key("dirs"), "{path}: legacy dirs table");
    let node_type = table
        .get("type")
        .and_then(toml::Value::as_str)
        .unwrap_or_else(|| panic!("{path}.type is required"));
    match node_type {
        "directory" => {
            assert!(
                !table.contains_key("size"),
                "{path}: directory has file size"
            );
            let children = toml_array(
                table
                    .get("children")
                    .unwrap_or_else(|| panic!("{path}.children is required")),
                &format!("{path}.children"),
            );
            for (index, child) in children.iter().enumerate() {
                assert_direct_recursive_toml_node(child, &format!("{path}.children[{index}]"));
            }
        }
        "file" => {
            assert!(
                !table.contains_key("children"),
                "{path}: file has directory children"
            );
            assert!(
                !table.contains_key("disk_usage"),
                "{path}: file has directory disk usage"
            );
        }
        other => panic!("{path}: unexpected node type {other:?}"),
    }
}

#[test]
fn structured_v2_toml_uses_ordered_recursive_tagged_node_arrays() {
    let mut reversed = fixed_document();
    let StructuredNode::Directory {
        children: root_children,
        ..
    } = &mut reversed.root
    else {
        panic!("root is a directory");
    };
    root_children.reverse();
    let StructuredNode::Directory {
        children: alpha_children,
        ..
    } = &mut root_children[1]
    else {
        panic!("reversed alpha is a directory");
    };
    alpha_children.reverse();

    let text = serialize_toml(&reversed).expect("TOML serialization succeeds");
    let value: toml::Value = toml::from_str(&text).expect("TOML parses generically");
    let document = toml_table(&value, "document");
    let root = document.get("root").expect("root table");
    assert_direct_recursive_toml_node(root, "root");

    let root_table = toml_table(root, "root");
    assert_eq!(
        root_table
            .get("disk_usage")
            .and_then(toml::Value::as_integer),
        Some(1_500)
    );
    let children = toml_array(
        root_table.get("children").expect("root.children"),
        "root.children",
    );
    assert_eq!(children.len(), 4);
    assert_eq!(
        toml_table(&children[0], "root.children[0]")
            .get("name")
            .and_then(toml::Value::as_str),
        Some("omega")
    );
    assert_eq!(
        toml_table(&children[1], "root.children[1]")
            .get("name")
            .and_then(toml::Value::as_str),
        Some("alpha")
    );
    assert_eq!(
        toml_table(&children[2], "root.children[2]")
            .get("name")
            .and_then(toml::Value::as_str),
        Some("z.bin")
    );
    assert_eq!(
        toml_table(&children[3], "root.children[3]")
            .get("name")
            .and_then(toml::Value::as_str),
        Some("root.txt")
    );
    let alpha = toml_table(&children[1], "root.children[1]");
    assert_eq!(
        alpha.get("path").and_then(toml::Value::as_str),
        Some(r"D:\fixture\root\alpha")
    );
    assert_eq!(
        alpha.get("modified").and_then(toml::Value::as_str),
        Some(ALPHA_TIME)
    );
    assert_eq!(
        alpha.get("disk_usage").and_then(toml::Value::as_integer),
        Some(700)
    );
    let alpha_children = toml_array(
        alpha.get("children").expect("alpha children"),
        "root.children[1].children",
    );
    assert_eq!(alpha_children.len(), 3);
    assert_eq!(
        toml_table(&alpha_children[0], "root.children[1].children[0]")
            .get("name")
            .and_then(toml::Value::as_str),
        Some("grand")
    );
    let empty_children = toml_array(
        toml_table(&alpha_children[1], "root.children[1].children[1]")
            .get("children")
            .expect("empty directory children"),
        "root.children[1].children[1].children",
    );
    assert!(empty_children.is_empty());
    let grand_children = toml_array(
        toml_table(&alpha_children[0], "root.children[1].children[0]")
            .get("children")
            .expect("grand children"),
        "root.children[1].children[0].children",
    );
    let grand = toml_table(&alpha_children[0], "root.children[1].children[0]");
    assert_eq!(
        grand.get("path").and_then(toml::Value::as_str),
        Some(r"D:\fixture\root\alpha\grand")
    );
    assert_eq!(
        grand.get("modified").and_then(toml::Value::as_str),
        Some(GRAND_TIME)
    );
    assert_eq!(
        grand.get("disk_usage").and_then(toml::Value::as_integer),
        Some(400)
    );
    let deep = toml_table(
        &grand_children[0],
        "root.children[1].children[0].children[0]",
    );
    assert_eq!(
        deep.get("name").and_then(toml::Value::as_str),
        Some("deep.log")
    );
    assert_eq!(
        deep.get("path").and_then(toml::Value::as_str),
        Some(r"D:\fixture\root\alpha\grand\deep.log")
    );
    assert_eq!(
        deep.get("modified").and_then(toml::Value::as_str),
        Some(DEEP_TIME)
    );
    assert_eq!(
        deep.get("size").and_then(toml::Value::as_integer),
        Some(400)
    );

    let nested = toml_table(&alpha_children[2], "root.children[1].children[2]");
    assert_eq!(
        nested.get("name").and_then(toml::Value::as_str),
        Some("nested.rs")
    );
    assert_eq!(
        nested.get("path").and_then(toml::Value::as_str),
        Some(r"D:\fixture\root\alpha\nested.rs")
    );
    assert_eq!(
        nested.get("modified").and_then(toml::Value::as_str),
        Some(NESTED_TIME)
    );
    assert_eq!(
        nested.get("size").and_then(toml::Value::as_integer),
        Some(300)
    );
}

#[test]
fn structured_v2_optional_field_presence_matches_across_formats() {
    let full = fixed_document();
    let omission = omission_document();

    let full_values: Vec<_> = Format::ALL
        .into_iter()
        .map(|format| {
            let text = format
                .serialize(&full)
                .expect("full serialization succeeds");
            let value = format
                .normalized_value(&text)
                .expect("full generic parse succeeds");
            validate_normalized_document(&value).expect("full projection is strict");
            assert!(!contains_null(&value), "{} full null", format.name());
            value
        })
        .collect();
    assert_eq!(full_values[0], full_values[1]);
    assert_eq!(full_values[1], full_values[2]);

    let omission_values: Vec<_> = Format::ALL
        .into_iter()
        .map(|format| {
            let text = format
                .serialize(&omission)
                .expect("omission serialization succeeds");
            let value = format
                .normalized_value(&text)
                .expect("omission generic parse succeeds");
            validate_normalized_document(&value).expect("omission projection is strict");
            assert!(!contains_null(&value), "{} omission null", format.name());
            let document = object(&value, "document").expect("document object");
            assert!(!document.contains_key("summary"));
            assert!(
                array(
                    document.get("diagnostics").expect("diagnostics"),
                    "document.diagnostics"
                )
                .expect("diagnostics array")
                .is_empty()
            );
            let root =
                object(document.get("root").expect("root"), "document.root").expect("root object");
            for omitted in ["modified", "disk_usage"] {
                assert!(
                    !root.contains_key(omitted),
                    "{} root optional {omitted}",
                    format.name()
                );
            }
            let children = array(root.get("children").expect("children"), "root.children")
                .expect("children array");
            let empty = object(&children[0], "root.children[0]").expect("empty directory");
            assert_eq!(
                empty.keys().cloned().collect::<BTreeSet<_>>(),
                keys(&["type", "name", "children"])
            );
            assert!(
                array(
                    empty.get("children").expect("required empty children"),
                    "root.children[0].children"
                )
                .expect("empty children array")
                .is_empty()
            );
            let plain = object(&children[1], "root.children[1]").expect("plain file");
            assert_eq!(
                plain.keys().cloned().collect::<BTreeSet<_>>(),
                keys(&["type", "name"])
            );
            value
        })
        .collect();
    assert_eq!(omission_values[0], omission_values[1]);
    assert_eq!(omission_values[1], omission_values[2]);
}

#[derive(Clone, Copy)]
enum NumericField {
    SummaryDirectories,
    SummaryFiles,
    SummaryElapsed,
    RootFileSize,
    ChildFileSize,
    GrandchildFileSize,
    RootDiskUsage,
    ChildDiskUsage,
    GrandchildDiskUsage,
}

impl NumericField {
    const ALL: [Self; 9] = [
        Self::SummaryDirectories,
        Self::SummaryFiles,
        Self::SummaryElapsed,
        Self::RootFileSize,
        Self::ChildFileSize,
        Self::GrandchildFileSize,
        Self::RootDiskUsage,
        Self::ChildDiskUsage,
        Self::GrandchildDiskUsage,
    ];

    fn path(self) -> &'static str {
        match self {
            Self::SummaryDirectories => "summary.directories",
            Self::SummaryFiles => "summary.files",
            Self::SummaryElapsed => "summary.elapsed_ms",
            Self::RootFileSize => "root.children[0].size",
            Self::ChildFileSize => "root.children[2].children[0].size",
            Self::GrandchildFileSize => "root.children[2].children[2].children[0].size",
            Self::RootDiskUsage => "root.disk_usage",
            Self::ChildDiskUsage => "root.children[2].disk_usage",
            Self::GrandchildDiskUsage => "root.children[2].children[2].disk_usage",
        }
    }
}

fn set_numeric(document: &mut StructuredDocument, field: NumericField, value: u64) {
    match field {
        NumericField::SummaryDirectories => {
            document.summary.as_mut().expect("summary").directories = value;
        }
        NumericField::SummaryFiles => {
            document.summary.as_mut().expect("summary").files = Some(value);
        }
        NumericField::SummaryElapsed => {
            document.summary.as_mut().expect("summary").elapsed_ms = value;
        }
        NumericField::RootFileSize => {
            let StructuredNode::Directory { children, .. } = &mut document.root else {
                panic!("root is directory");
            };
            let StructuredNode::File { size, .. } = &mut children[0] else {
                panic!("root child is file");
            };
            *size = Some(value);
        }
        NumericField::ChildFileSize => {
            let StructuredNode::Directory { children, .. } = &mut document.root else {
                panic!("root is directory");
            };
            let StructuredNode::Directory {
                children: alpha_children,
                ..
            } = &mut children[2]
            else {
                panic!("alpha is directory");
            };
            let StructuredNode::File { size, .. } = &mut alpha_children[0] else {
                panic!("nested node is file");
            };
            *size = Some(value);
        }
        NumericField::GrandchildFileSize => {
            let StructuredNode::Directory { children, .. } = &mut document.root else {
                panic!("root is directory");
            };
            let StructuredNode::Directory {
                children: alpha_children,
                ..
            } = &mut children[2]
            else {
                panic!("alpha is directory");
            };
            let StructuredNode::Directory {
                children: grand_children,
                ..
            } = &mut alpha_children[2]
            else {
                panic!("grand is directory");
            };
            let StructuredNode::File { size, .. } = &mut grand_children[0] else {
                panic!("deep node is file");
            };
            *size = Some(value);
        }
        NumericField::RootDiskUsage => {
            let StructuredNode::Directory { disk_usage, .. } = &mut document.root else {
                panic!("root is directory");
            };
            *disk_usage = Some(value);
        }
        NumericField::ChildDiskUsage => {
            let StructuredNode::Directory { children, .. } = &mut document.root else {
                panic!("root is directory");
            };
            let StructuredNode::Directory { disk_usage, .. } = &mut children[2] else {
                panic!("alpha is directory");
            };
            *disk_usage = Some(value);
        }
        NumericField::GrandchildDiskUsage => {
            let StructuredNode::Directory { children, .. } = &mut document.root else {
                panic!("root is directory");
            };
            let StructuredNode::Directory {
                children: alpha_children,
                ..
            } = &mut children[2]
            else {
                panic!("alpha is directory");
            };
            let StructuredNode::Directory { disk_usage, .. } = &mut alpha_children[2] else {
                panic!("grand is directory");
            };
            *disk_usage = Some(value);
        }
    }
}

#[test]
fn structured_v2_toml_and_non_unicode_errors_remain_typed() {
    for format in [Format::Json, Format::Yaml] {
        let mut document = fixed_document();
        for field in NumericField::ALL {
            set_numeric(&mut document, field, u64::MAX);
        }
        let text = format
            .serialize(&document)
            .expect("JSON/YAML u64::MAX serialization succeeds");
        let parsed = semantic_projection(format, &text).expect("u64 projection succeeds");
        assert_eq!(parsed, document, "{} u64::MAX", format.name());
    }

    let mut toml_boundary = fixed_document();
    for field in NumericField::ALL {
        set_numeric(&mut toml_boundary, field, i64::MAX as u64);
    }
    let toml = serialize_toml(&toml_boundary).expect("i64::MAX TOML serialization succeeds");
    assert_eq!(
        semantic_projection(Format::Toml, &toml).expect("TOML boundary projection"),
        toml_boundary
    );

    let overflow = (i64::MAX as u64) + 1;
    for field in NumericField::ALL {
        let mut document = fixed_document();
        set_numeric(&mut document, field, overflow);
        let error = serialize_toml(&document).expect_err("TOML overflow must be rejected");
        match error {
            OutputError::SerializationFailed { format, reason } => {
                assert_eq!(format, "TOML");
                assert_eq!(
                    reason,
                    format!(
                        "integer out of TOML range at {}: {} exceeds i64::MAX",
                        field.path(),
                        overflow
                    )
                );
            }
            other => panic!("{}: unexpected error {other:?}", field.path()),
        }
    }

    let invalid_name = OsString::from_wide(&[
        b'i' as u16,
        b'n' as u16,
        b'v' as u16,
        b'a' as u16,
        b'l' as u16,
        b'i' as u16,
        b'd' as u16,
        b'-' as u16,
        0xD800,
    ]);
    let unicode_root = PathBuf::from(ROOT);
    let invalid_path = unicode_root.join(&invalid_name);
    let assert_raw_path = |outcome: ScanOutcome<TreeNode>, config: &Config, expected: &Path| {
        let error = build_document(&outcome, config).expect_err("non-Unicode path must fail");
        match error {
            OutputError::StructuredNonUnicodePath { path } => {
                assert_eq!(
                    path.as_os_str().encode_wide().collect::<Vec<_>>(),
                    expected.as_os_str().encode_wide().collect::<Vec<_>>()
                );
            }
            other => panic!("unexpected non-Unicode error: {other:?}"),
        }
    };

    let root_outcome = ScanOutcome {
        value: TreeNode::new(
            PathBuf::from(&invalid_name),
            EntryKind::Directory,
            EntryMetadata::default(),
        ),
        visible_stats: VisibleStats::default(),
        diagnostics: Vec::new(),
        complete: true,
        duration: Duration::ZERO,
    };
    assert_raw_path(root_outcome, &fixed_config(), &PathBuf::from(&invalid_name));

    let descendant_outcome = ScanOutcome {
        value: TreeNode::with_children(
            unicode_root.clone(),
            EntryKind::Directory,
            EntryMetadata::default(),
            vec![TreeNode::new(
                invalid_path.clone(),
                EntryKind::File,
                EntryMetadata::default(),
            )],
        ),
        visible_stats: VisibleStats {
            directories: 0,
            files: 1,
        },
        diagnostics: Vec::new(),
        complete: true,
        duration: Duration::ZERO,
    };
    let mut relative_config = fixed_config();
    relative_config.render.path_mode = PathMode::Relative;
    assert_raw_path(descendant_outcome, &relative_config, &invalid_path);

    let diagnostic_outcome = ScanOutcome {
        value: TreeNode::new(unicode_root, EntryKind::Directory, EntryMetadata::default()),
        visible_stats: VisibleStats::default(),
        diagnostics: vec![ScanDiagnostic {
            path: invalid_path.clone(),
            operation: ScanDiagnosticOperation::Metadata,
            kind: ScanDiagnosticKind::InvalidData,
            message: "invalid diagnostic path".to_owned(),
            os_code: None,
        }],
        complete: false,
        duration: Duration::ZERO,
    };
    assert_raw_path(diagnostic_outcome, &fixed_config(), &invalid_path);
}

fn node_mut_by_indices<'a>(
    document: &'a mut Value,
    indices: &[usize],
) -> &'a mut Map<String, Value> {
    fn descend<'a>(node: &'a mut Value, indices: &[usize]) -> &'a mut Map<String, Value> {
        if let Some((index, remaining)) = indices.split_first() {
            let children = array_mut(
                object_mut(node, "node")
                    .get_mut("children")
                    .expect("directory children"),
                "node.children",
            );
            descend(&mut children[*index], remaining)
        } else {
            object_mut(node, "node")
        }
    }

    let root = object_mut(document, "document")
        .get_mut("root")
        .expect("document root");
    descend(root, indices)
}

fn first_node_difference(
    expected: &StructuredNode,
    actual: &StructuredNode,
    path: &str,
) -> Option<String> {
    match (expected, actual) {
        (
            StructuredNode::Directory {
                name: expected_name,
                path: expected_full_path,
                modified: expected_modified,
                disk_usage: expected_disk_usage,
                children: expected_children,
            },
            StructuredNode::Directory {
                name: actual_name,
                path: actual_full_path,
                modified: actual_modified,
                disk_usage: actual_disk_usage,
                children: actual_children,
            },
        ) => {
            for (field, differs) in [
                ("name", expected_name != actual_name),
                ("path", expected_full_path != actual_full_path),
                ("modified", expected_modified != actual_modified),
                ("disk_usage", expected_disk_usage != actual_disk_usage),
            ] {
                if differs {
                    return Some(format!("{path}.{field}"));
                }
            }
            if expected_children.len() != actual_children.len() {
                return Some(format!("{path}.children"));
            }
            expected_children
                .iter()
                .zip(actual_children)
                .enumerate()
                .find_map(|(index, (expected_child, actual_child))| {
                    first_node_difference(
                        expected_child,
                        actual_child,
                        &format!("{path}.children[{index}]"),
                    )
                })
        }
        (
            StructuredNode::File {
                name: expected_name,
                path: expected_full_path,
                modified: expected_modified,
                size: expected_size,
            },
            StructuredNode::File {
                name: actual_name,
                path: actual_full_path,
                modified: actual_modified,
                size: actual_size,
            },
        ) => {
            for (field, differs) in [
                ("name", expected_name != actual_name),
                ("path", expected_full_path != actual_full_path),
                ("modified", expected_modified != actual_modified),
                ("size", expected_size != actual_size),
            ] {
                if differs {
                    return Some(format!("{path}.{field}"));
                }
            }
            None
        }
        _ => Some(format!("{path}.type")),
    }
}

fn first_document_difference(
    expected: &StructuredDocument,
    actual: &StructuredDocument,
) -> Option<String> {
    if expected.schema != actual.schema {
        return Some("document.schema".to_owned());
    }
    if expected.complete != actual.complete {
        return Some("document.complete".to_owned());
    }
    if expected.diagnostics.len() != actual.diagnostics.len() {
        return Some("document.diagnostics".to_owned());
    }
    for (index, (expected_diagnostic, actual_diagnostic)) in expected
        .diagnostics
        .iter()
        .zip(&actual.diagnostics)
        .enumerate()
    {
        for (field, differs) in [
            ("path", expected_diagnostic.path != actual_diagnostic.path),
            (
                "operation",
                expected_diagnostic.operation != actual_diagnostic.operation,
            ),
            ("kind", expected_diagnostic.kind != actual_diagnostic.kind),
            (
                "message",
                expected_diagnostic.message != actual_diagnostic.message,
            ),
            (
                "os_code",
                expected_diagnostic.os_code != actual_diagnostic.os_code,
            ),
        ] {
            if differs {
                return Some(format!("document.diagnostics[{index}].{field}"));
            }
        }
    }
    match (&expected.summary, &actual.summary) {
        (Some(expected_summary), Some(actual_summary)) => {
            for (field, differs) in [
                (
                    "directories",
                    expected_summary.directories != actual_summary.directories,
                ),
                ("files", expected_summary.files != actual_summary.files),
                (
                    "elapsed_ms",
                    expected_summary.elapsed_ms != actual_summary.elapsed_ms,
                ),
            ] {
                if differs {
                    return Some(format!("document.summary.{field}"));
                }
            }
        }
        (None, None) => {}
        _ => return Some("document.summary".to_owned()),
    }
    first_node_difference(&expected.root, &actual.root, "document.root")
}

fn assert_mutation_rejected<F>(
    label: &str,
    document: &StructuredDocument,
    expected_path: &str,
    mutate: F,
) where
    F: Fn(&mut Value, Format),
{
    for format in Format::ALL {
        let text = format
            .serialize(document)
            .unwrap_or_else(|error| panic!("{label}/{} baseline: {error}", format.name()));
        let mut value = format
            .normalized_value(&text)
            .unwrap_or_else(|error| panic!("{label}/{} generic parse: {error}", format.name()));
        mutate(&mut value, format);
        let mutation = format
            .encode_value(&value)
            .unwrap_or_else(|error| panic!("{label}/{} mutation encode: {error}", format.name()));
        let rejection = match semantic_projection(format, &mutation) {
            Err(error) => error,
            Ok(projected) => first_document_difference(document, &projected).unwrap_or_else(|| {
                panic!(
                    "{label}/{} mutation was accepted without a semantic change",
                    format.name()
                )
            }),
        };
        assert!(
            rejection.contains(expected_path),
            "{label}/{}: expected path {expected_path:?}, got {rejection:?}",
            format.name()
        );
    }
}

fn visible_boundary_document() -> StructuredDocument {
    StructuredDocument {
        schema: SCHEMA_VERSION.to_owned(),
        complete: true,
        diagnostics: Vec::new(),
        summary: Some(StructuredSummary {
            directories: 1,
            files: Some(1),
            elapsed_ms: 7,
        }),
        root: node_directory(
            "root",
            Some(ROOT),
            None,
            Some(1_500),
            vec![
                node_file("root.txt", None, None, Some(100)),
                node_directory("alpha", None, None, Some(1_200), Vec::new()),
            ],
        ),
    }
}

#[test]
fn structured_v2_schema_regression_mutations_are_all_detected() {
    let full = fixed_document();

    assert_mutation_rejected(
        "swapped-children",
        &full,
        "document.root.children",
        |value, _| {
            let children = array_mut(
                node_mut_by_indices(value, &[])
                    .get_mut("children")
                    .expect("root children"),
                "root.children",
            );
            children.swap(0, 1);
        },
    );
    assert_mutation_rejected(
        "swapped-diagnostics",
        &full,
        "document.diagnostics",
        |value, _| {
            let diagnostics = array_mut(
                object_mut(value, "document")
                    .get_mut("diagnostics")
                    .expect("diagnostics"),
                "diagnostics",
            );
            diagnostics.swap(0, 1);
        },
    );
    for field in ["size", "modified", "path"] {
        assert_mutation_rejected(
            &format!("nested-file-missing-{field}"),
            &full,
            &format!("document.root.children[2].children[0].{field}"),
            |value, _| {
                node_mut_by_indices(value, &[2, 0]).remove(field);
            },
        );
    }
    assert_mutation_rejected(
        "metadata-only-at-root",
        &full,
        "document.root.children[2].children[0].path",
        |value, _| {
            for indices in [&[2, 0][..], &[2, 2, 0][..]] {
                let nested = node_mut_by_indices(value, indices);
                nested.remove("path");
                nested.remove("modified");
                nested.remove("size");
            }
        },
    );

    let mut no_files_summary = omission_document();
    no_files_summary.summary = Some(StructuredSummary {
        directories: 1,
        files: None,
        elapsed_ms: 0,
    });
    assert_mutation_rejected(
        "absent-summary-files-becomes-zero",
        &no_files_summary,
        "document.summary.files",
        |value, _| {
            object_mut(
                object_mut(value, "document")
                    .get_mut("summary")
                    .expect("summary"),
                "summary",
            )
            .insert("files".to_owned(), Value::from(0_u64));
        },
    );

    let omission = omission_document();
    assert_mutation_rejected(
        "omitted-modified-becomes-null-or-empty",
        &omission,
        "document.root.modified",
        |value, format| {
            node_mut_by_indices(value, &[]).insert(
                "modified".to_owned(),
                match format {
                    Format::Toml => Value::String(String::new()),
                    Format::Json | Format::Yaml => Value::Null,
                },
            );
        },
    );
    assert_mutation_rejected(
        "integer-becomes-string",
        &full,
        "document.summary.directories",
        |value, _| {
            object_mut(
                object_mut(value, "document")
                    .get_mut("summary")
                    .expect("summary"),
                "summary",
            )
            .insert("directories".to_owned(), Value::String("4".to_owned()));
        },
    );
    assert_mutation_rejected(
        "integer-becomes-float",
        &full,
        "document.summary.elapsed_ms",
        |value, _| {
            object_mut(
                object_mut(value, "document")
                    .get_mut("summary")
                    .expect("summary"),
                "summary",
            )
            .insert(
                "elapsed_ms".to_owned(),
                Value::Number(serde_json::Number::from_f64(7.5).expect("finite float")),
            );
        },
    );
    assert_mutation_rejected(
        "directory-tag-becomes-legacy-dir",
        &full,
        "document.root.type",
        |value, _| {
            node_mut_by_indices(value, &[])
                .insert("type".to_owned(), Value::String("dir".to_owned()));
        },
    );

    for (field, replacement) in [
        ("operation", Value::String("read_entry".to_owned())),
        ("kind", Value::String("permission_denied".to_owned())),
        ("os_code", Value::from(3_i64)),
        (
            "message",
            Value::String("different legal message".to_owned()),
        ),
    ] {
        assert_mutation_rejected(
            &format!("diagnostic-{field}"),
            &full,
            &format!("document.diagnostics[0].{field}"),
            |value, _| {
                let diagnostics = array_mut(
                    object_mut(value, "document")
                        .get_mut("diagnostics")
                        .expect("diagnostics"),
                    "diagnostics",
                );
                object_mut(&mut diagnostics[0], "diagnostic")
                    .insert(field.to_owned(), replacement.clone());
            },
        );
    }

    assert_mutation_rejected(
        "required-empty-children-removed",
        &full,
        "document.root.children[2].children[1].children",
        |value, _| {
            node_mut_by_indices(value, &[2, 1]).remove("children");
        },
    );
    for legacy in ["files", "dirs"] {
        assert_mutation_rejected(
            &format!("legacy-{legacy}"),
            &full,
            "document.root",
            |value, _| {
                node_mut_by_indices(value, &[]).insert(legacy.to_owned(), Value::Array(Vec::new()));
            },
        );
    }
    let visible_boundary = visible_boundary_document();
    assert_mutation_rejected(
        "measure-only-deep-sentinel-leaked",
        &visible_boundary,
        "document.root.children[1].children",
        |value, _| {
            let children = array_mut(
                node_mut_by_indices(value, &[1])
                    .get_mut("children")
                    .expect("visible boundary children"),
                "boundary.children",
            );
            children.push(serde_json::json!({
                "type": "file",
                "name": "measure-only-sentinel.bin",
                "size": 9
            }));
        },
    );
    assert_mutation_rejected(
        "complete-flipped",
        &full,
        "document.complete",
        |value, _| {
            object_mut(value, "document").insert("complete".to_owned(), Value::Bool(true));
        },
    );
    assert_mutation_rejected("schema-corrupted", &full, "document.schema", |value, _| {
        object_mut(value, "document").insert(
            "schema".to_owned(),
            Value::String("treepp.pretty.corrupt".to_owned()),
        );
    });
}

fn golden_path(format: Format) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("golden")
        .join(format!("structured-v2.{}", format.name()))
}

fn golden_bytes() -> Vec<(Format, String)> {
    Format::ALL
        .into_iter()
        .map(|format| {
            (
                format,
                format
                    .serialize(&fixed_document())
                    .expect("golden fixture serialization succeeds"),
            )
        })
        .collect()
}

#[test]
fn structured_v2_frozen_goldens_match_public_serializers() {
    let expected_document = fixed_document();
    for (format, actual) in golden_bytes() {
        let expected = fs::read(golden_path(format))
            .unwrap_or_else(|error| panic!("{} golden read failed: {error}", format.name()));
        assert_eq!(
            actual.as_bytes(),
            expected.as_slice(),
            "{} exact golden bytes",
            format.name()
        );
        assert_one_terminal_lf(&actual, format);
        assert!(!actual.as_bytes().contains(&b'\r'));
        assert_eq!(
            decode_candidate_v2(format, &expected)
                .unwrap_or_else(|error| panic!("{} golden decode failed: {error}", format.name())),
            expected_document,
            "{} complete frozen document",
            format.name()
        );

        let mut normalized = format.normalized_value(&actual).expect("golden normalizes");
        object_mut(&mut normalized, "document").insert(
            "schema".to_owned(),
            Value::String("treepp.pretty.corrupt".to_owned()),
        );
        let schema_mutation = format
            .encode_value(&normalized)
            .expect("schema mutation encodes");

        let metadata_mutation = actual.replacen("300", "301", 1);

        let mut reordered = format
            .normalized_value(&actual)
            .expect("order mutation normalizes");
        array_mut(
            node_mut_by_indices(&mut reordered, &[])
                .get_mut("children")
                .expect("root children"),
            "root.children",
        )
        .swap(0, 1);
        let order_mutation = format
            .encode_value(&reordered)
            .expect("order mutation encodes");

        let mut omitted = format
            .normalized_value(&actual)
            .expect("omission mutation normalizes");
        node_mut_by_indices(&mut omitted, &[2, 0]).remove("size");
        let omission_mutation = format
            .encode_value(&omitted)
            .expect("omission mutation encodes");

        let integer_mutation = actual.replacen("1500", "\"1500\"", 1);
        let indentation_mutation = format!(" {actual}");
        let missing_newline = actual
            .strip_suffix('\n')
            .expect("golden has final newline")
            .to_owned();
        let double_newline = format!("{actual}\n");

        for (label, mutation) in [
            ("schema", schema_mutation),
            ("nested-metadata", metadata_mutation),
            ("order", order_mutation),
            ("omission", omission_mutation),
            ("integer-type", integer_mutation),
            ("indentation", indentation_mutation),
            ("missing-newline", missing_newline),
            ("double-newline", double_newline),
        ] {
            assert_ne!(
                mutation.as_bytes(),
                expected.as_slice(),
                "{} {label} mutation must fail the byte comparator",
                format.name()
            );
        }
    }

    let attributes =
        fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(".gitattributes"))
            .expect(".gitattributes is readable");
    assert!(
        attributes.lines().any(|line| {
            line.split_whitespace()
                .eq(["tests/golden/structured-v2.*", "text", "eol=lf"])
        }),
        "structured v2 goldens must be explicitly LF-pinned"
    );
}

#[test]
#[ignore = "explicit structured golden update"]
fn update_structured_v2_goldens() {
    assert_eq!(
        std::env::var("TREEPP_UPDATE_STRUCTURED_GOLDENS").as_deref(),
        Ok("1"),
        "set TREEPP_UPDATE_STRUCTURED_GOLDENS=1 explicitly"
    );
    let known: BTreeSet<_> = Format::ALL.into_iter().map(golden_path).collect();
    assert_eq!(known.len(), 3, "only three structured goldens are known");
    fs::create_dir_all(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("golden"),
    )
    .expect("golden directory creation succeeds");
    let assets = [
        (Format::Json, "structured-v2.json"),
        (Format::Yaml, "structured-v2.yaml"),
        (Format::Toml, "structured-v2.toml"),
    ];
    for ((format, bytes), (expected_format, asset)) in golden_bytes().into_iter().zip(assets) {
        assert_eq!(format.name(), expected_format.name());
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("golden")
            .join(asset);
        assert!(known.contains(&path), "refuse unknown golden path");
        fs::write(path, bytes.as_bytes()).expect("golden update succeeds");
    }
}

fn generic_nodes_have_no_cross_kind_or_created_fields(value: &Value) {
    let document = object(value, "document").expect("generic document");
    fn visit(node: &Value, path: &str) {
        let map = object(node, path).expect("generic node object");
        assert!(
            !map.contains_key("created"),
            "{path}.created must be absent"
        );
        match map.get("type").and_then(Value::as_str) {
            Some("directory") => {
                assert!(!map.contains_key("size"), "{path}.size must be absent");
                for (index, child) in map
                    .get("children")
                    .and_then(Value::as_array)
                    .expect("directory children")
                    .iter()
                    .enumerate()
                {
                    visit(child, &format!("{path}.children[{index}]"));
                }
            }
            Some("file") => {
                assert!(
                    !map.contains_key("children"),
                    "{path}.children must be absent"
                );
                assert!(
                    !map.contains_key("disk_usage"),
                    "{path}.disk_usage must be absent"
                );
            }
            other => panic!("{path}: unexpected node type {other:?}"),
        }
    }
    visit(document.get("root").expect("generic root"), "document.root");
}

#[test]
fn structured_v2_metadata_is_frozen_at_every_recursive_depth() {
    let expected = fixed_document();
    for format in Format::ALL {
        let bytes = fs::read(golden_path(format)).expect("frozen golden");
        let document = decode_candidate_v2(format, &bytes)
            .unwrap_or_else(|error| panic!("{} decode: {error}", format.name()));
        assert_eq!(document, expected, "{} complete document", format.name());

        let StructuredNode::Directory {
            name,
            path,
            modified,
            disk_usage,
            children,
        } = &document.root
        else {
            panic!("root must be a directory")
        };
        assert_eq!(name, "root");
        assert_eq!(path.as_deref(), Some(ROOT));
        assert_eq!(modified.as_deref(), Some(ROOT_TIME));
        assert_eq!(*disk_usage, Some(1_500));

        let StructuredNode::File {
            name,
            path,
            modified,
            size,
        } = &children[0]
        else {
            panic!("root child 0 must be a file")
        };
        assert_eq!(name, "root.txt");
        assert_eq!(path.as_deref(), Some(r"D:\fixture\root\root.txt"));
        assert_eq!(modified.as_deref(), Some(ROOT_FILE_TIME));
        assert_eq!(*size, Some(100));

        let StructuredNode::Directory {
            name,
            path,
            modified,
            disk_usage,
            children: alpha_children,
        } = &children[2]
        else {
            panic!("root child 2 must be alpha")
        };
        assert_eq!(name, "alpha");
        assert_eq!(path.as_deref(), Some(r"D:\fixture\root\alpha"));
        assert_eq!(modified.as_deref(), Some(ALPHA_TIME));
        assert_eq!(*disk_usage, Some(700));

        let StructuredNode::File {
            name,
            path,
            modified,
            size,
        } = &alpha_children[0]
        else {
            panic!("alpha child 0 must be a file")
        };
        assert_eq!(name, "nested.rs");
        assert_eq!(path.as_deref(), Some(r"D:\fixture\root\alpha\nested.rs"));
        assert_eq!(modified.as_deref(), Some(NESTED_TIME));
        assert_eq!(*size, Some(300));

        let StructuredNode::Directory {
            name,
            children: empty_children,
            ..
        } = &alpha_children[1]
        else {
            panic!("alpha child 1 must be empty")
        };
        assert_eq!(name, "empty");
        assert!(empty_children.is_empty());

        let StructuredNode::Directory {
            name,
            path,
            modified,
            disk_usage,
            children: grand_children,
        } = &alpha_children[2]
        else {
            panic!("alpha child 2 must be grand")
        };
        assert_eq!(name, "grand");
        assert_eq!(path.as_deref(), Some(r"D:\fixture\root\alpha\grand"));
        assert_eq!(modified.as_deref(), Some(GRAND_TIME));
        assert_eq!(*disk_usage, Some(400));

        let StructuredNode::File {
            name,
            path,
            modified,
            size,
        } = &grand_children[0]
        else {
            panic!("grand child 0 must be a file")
        };
        assert_eq!(name, "deep.log");
        assert_eq!(
            path.as_deref(),
            Some(r"D:\fixture\root\alpha\grand\deep.log")
        );
        assert_eq!(modified.as_deref(), Some(DEEP_TIME));
        assert_eq!(*size, Some(400));

        let text = std::str::from_utf8(&bytes).expect("golden UTF-8");
        let generic = format.normalized_value(text).expect("generic golden");
        generic_nodes_have_no_cross_kind_or_created_fields(&generic);

        for (label, mutate) in [
            (
                "root-file-size",
                (|document: &mut StructuredDocument| {
                    let StructuredNode::Directory { children, .. } = &mut document.root else {
                        unreachable!()
                    };
                    let StructuredNode::File { size, .. } = &mut children[0] else {
                        unreachable!()
                    };
                    *size = Some(101);
                }) as fn(&mut StructuredDocument),
            ),
            (
                "child-file-modified",
                |document: &mut StructuredDocument| {
                    let StructuredNode::Directory { children, .. } = &mut document.root else {
                        unreachable!()
                    };
                    let StructuredNode::Directory {
                        children: alpha_children,
                        ..
                    } = &mut children[2]
                    else {
                        unreachable!()
                    };
                    let StructuredNode::File { modified, .. } = &mut alpha_children[0] else {
                        unreachable!()
                    };
                    *modified = Some("2026-07-18T10:20:30.999Z".to_owned());
                },
            ),
            (
                "grand-directory-disk-usage",
                |document: &mut StructuredDocument| {
                    let StructuredNode::Directory { children, .. } = &mut document.root else {
                        unreachable!()
                    };
                    let StructuredNode::Directory {
                        children: alpha_children,
                        ..
                    } = &mut children[2]
                    else {
                        unreachable!()
                    };
                    let StructuredNode::Directory { disk_usage, .. } = &mut alpha_children[2]
                    else {
                        unreachable!()
                    };
                    *disk_usage = Some(401);
                },
            ),
        ] {
            let mut mutation = document.clone();
            mutate(&mut mutation);
            assert_ne!(mutation, document, "{label}");
            assert_ne!(
                format.serialize(&mutation).unwrap().as_bytes(),
                bytes,
                "{} {label} frozen bytes",
                format.name()
            );
        }
    }
}

fn direct_typed_decode(format: Format, text: &str) -> Result<StructuredDocument, String> {
    match format {
        Format::Json => serde_json::from_str(text).map_err(|error| error.to_string()),
        Format::Yaml => serde_yaml::from_str(text).map_err(|error| error.to_string()),
        Format::Toml => toml::from_str(text).map_err(|error| error.to_string()),
    }
}

fn minimal_document_text(format: Format) -> String {
    match format {
        Format::Json => format!(
            r#"{{"schema":"{SCHEMA_VERSION}","complete":true,"diagnostics":[],"root":{{"type":"directory","name":"root","children":[]}}}}"#
        ),
        Format::Yaml => format!(
            "schema: {SCHEMA_VERSION}\ncomplete: true\ndiagnostics: []\nroot:\n  type: directory\n  name: root\n  children: []\n"
        ),
        Format::Toml => format!(
            "schema = \"{SCHEMA_VERSION}\"\ncomplete = true\ndiagnostics = []\n\n[root]\ntype = \"directory\"\nname = \"root\"\nchildren = []\n"
        ),
    }
}

#[test]
fn structured_v2_malformed_documents_are_rejected_at_the_correct_boundary() {
    for format in Format::ALL {
        let valid = minimal_document_text(format);
        assert!(
            direct_typed_decode(format, &valid).is_ok(),
            "{} valid control",
            format.name()
        );

        let missing_schema = match format {
            Format::Json => valid.replacen(&format!("\"schema\":\"{SCHEMA_VERSION}\","), "", 1),
            Format::Yaml => valid.replacen(&format!("schema: {SCHEMA_VERSION}\n"), "", 1),
            Format::Toml => valid.replacen(&format!("schema = \"{SCHEMA_VERSION}\"\n"), "", 1),
        };
        assert!(
            direct_typed_decode(format, &missing_schema).is_err(),
            "{} missing schema",
            format.name()
        );

        let unknown_type = valid.replacen("directory", "junction", 1);
        assert!(
            direct_typed_decode(format, &unknown_type).is_err(),
            "{} unknown node type",
            format.name()
        );

        let missing_children = match format {
            Format::Json => valid.replacen(",\"children\":[]", "", 1),
            Format::Yaml => valid.replacen("  children: []\n", "", 1),
            Format::Toml => valid.replacen("children = []\n", "", 1),
        };
        assert!(
            direct_typed_decode(format, &missing_children).is_err(),
            "{} missing directory children",
            format.name()
        );

        let corrupt_version = "treepp.pretty.corrupt";
        let wrong_version = valid.replacen(SCHEMA_VERSION, corrupt_version, 1);
        assert!(
            direct_typed_decode(format, &wrong_version).is_ok(),
            "{} wrong version remains structurally valid",
            format.name()
        );
        assert_eq!(
            decode_candidate_v2(format, wrong_version.as_bytes()).unwrap_err(),
            format!("schema version mismatch: expected {SCHEMA_VERSION}, actual {corrupt_version}"),
            "{} candidate version boundary",
            format.name()
        );
    }

    let negative = format!(
        "schema = \"{SCHEMA_VERSION}\"\ncomplete = true\ndiagnostics = []\n\n[root]\ntype = \"directory\"\nname = \"root\"\n\n[[root.children]]\ntype = \"file\"\nname = \"bad\"\nsize = -1\n"
    );
    assert!(
        toml::from_str::<StructuredDocument>(&negative).is_err(),
        "negative TOML u64 must fail deserialization"
    );
    let out_of_range = negative.replace("-1", "9223372036854775808");
    assert!(
        toml::from_str::<toml::Value>(&out_of_range).is_err(),
        "TOML integer above i64::MAX must fail parsing"
    );

    let file_with_children = format!(
        r#"{{"schema":"{SCHEMA_VERSION}","complete":true,"diagnostics":[],"root":{{"type":"directory","name":"root","children":[{{"type":"file","name":"extra","children":[]}}]}}}}"#
    );
    assert!(
        serde_json::from_str::<StructuredDocument>(&file_with_children).is_ok(),
        "Serde remains forward-compatible with unknown fields"
    );
    let generic: Value = serde_json::from_str(&file_with_children).unwrap();
    let error = validate_normalized_document(&generic)
        .expect_err("strict candidate projection rejects file children");
    assert!(error.contains("document.root.children[0]"));
    assert!(error.contains("unknown fields"));
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct VisibleRecord {
    path: PathBuf,
    name: String,
    kind: EntryKind,
    size: u64,
    modified: Option<SystemTime>,
    created: Option<SystemTime>,
    depth: usize,
}

fn tree_record(node: &TreeNode, depth: usize) -> VisibleRecord {
    VisibleRecord {
        path: node.path.clone(),
        name: node.name.clone(),
        kind: node.kind,
        size: node.metadata.size,
        modified: node.metadata.modified,
        created: node.metadata.created,
        depth,
    }
}

fn flatten_batch_nodes(nodes: &[TreeNode], depth: usize, records: &mut Vec<VisibleRecord>) {
    for node in nodes {
        records.push(tree_record(node, depth));
        flatten_batch_nodes(&node.children, depth + 1, records);
    }
}

fn flatten_structured_nodes(
    node: &StructuredNode,
    depth: usize,
    records: &mut Vec<(PathBuf, String, EntryKind, usize)>,
) {
    let (name, path, kind, children) = match node {
        StructuredNode::Directory {
            name,
            path,
            children,
            ..
        } => (name, path, EntryKind::Directory, Some(children.as_slice())),
        StructuredNode::File { name, path, .. } => (name, path, EntryKind::File, None),
    };
    records.push((
        PathBuf::from(path.as_deref().expect("full-path document node")),
        name.clone(),
        kind,
        depth,
    ));
    if let Some(children) = children {
        for child in children {
            flatten_structured_nodes(child, depth + 1, records);
        }
    }
}

#[test]
fn structured_v2_batch_document_matches_streaming_visible_projection() {
    let fixture = TempDir::new().expect("scanner parity fixture");
    let root = fixture.path().join("root");
    let nested = root.join("b-dir");
    let deep = nested.join("deep-dir");
    fs::create_dir_all(root.join("empty-dir")).unwrap();
    fs::create_dir_all(&deep).unwrap();
    fs::create_dir_all(root.join("ignored-dir")).unwrap();
    for (path, bytes) in [
        (root.join("z-root.txt"), b"z".as_slice()),
        (root.join("a-root.txt"), b"alpha".as_slice()),
        (root.join("excluded.tmp"), b"tmp".as_slice()),
        (root.join("ignored.txt"), b"ignored".as_slice()),
        (nested.join("m-child.txt"), b"middle".as_slice()),
        (deep.join("deep-sentinel.txt"), b"deep".as_slice()),
        (
            root.join("ignored-dir").join("hidden.txt"),
            b"hidden".as_slice(),
        ),
    ] {
        fs::write(path, bytes).unwrap();
    }
    fs::write(root.join(".gitignore"), b"ignored.txt\nignored-dir/\n").unwrap();
    let root = dunce::canonicalize(root).expect("scanner parity root canonicalizes");

    let mut base = Config::with_root(root.clone());
    base.batch_mode = true;
    base.scan.show_files = true;
    base.render.path_mode = PathMode::Full;
    let cases: Vec<(&str, Config)> = vec![
        ("files-full-path", base.clone()),
        ("metadata", {
            let mut config = base.clone();
            config.render.show_size = true;
            config.render.show_date = true;
            config
        }),
        ("depth-zero", {
            let mut config = base.clone();
            config.scan.max_depth = Some(0);
            config
        }),
        ("depth-one", {
            let mut config = base.clone();
            config.scan.max_depth = Some(1);
            config
        }),
        ("reverse", {
            let mut config = base.clone();
            config.render.reverse_sort = true;
            config
        }),
        ("files-hidden", {
            let mut config = base.clone();
            config.scan.show_files = false;
            config
        }),
        ("gitignore-and-patterns", {
            let mut config = base;
            config.scan.respect_gitignore = true;
            config.matching.include_patterns = vec!["*.txt".to_owned()];
            config.matching.exclude_patterns = vec!["z-*".to_owned()];
            config
        }),
    ];

    for (label, config) in cases {
        let exclusions = ScanExclusions::default();
        let mut streamed = Vec::new();
        let streaming = scan_streaming(&config, &exclusions, |event| {
            if let StreamEvent::Entry(entry) = event {
                streamed.push(VisibleRecord {
                    path: entry.path,
                    name: entry.name,
                    kind: entry.kind,
                    size: entry.metadata.size,
                    modified: entry.metadata.modified,
                    created: entry.metadata.created,
                    depth: entry.depth,
                });
            }
            Ok(StreamControl::Continue)
        })
        .unwrap_or_else(|error| panic!("{label} streaming scan: {error}"));
        let batch = scan(&config, &exclusions)
            .unwrap_or_else(|error| panic!("{label} batch scan: {error}"));
        let mut collected = Vec::new();
        flatten_batch_nodes(&batch.value.children, 0, &mut collected);

        assert_eq!(streamed, collected, "{label} visible records");
        assert_eq!(
            streaming.visible_stats, batch.visible_stats,
            "{label} stats"
        );
        assert_eq!(
            streaming.diagnostics, batch.diagnostics,
            "{label} diagnostics"
        );
        assert_eq!(streaming.complete, batch.complete, "{label} completeness");

        let document = build_document(&batch, &config)
            .unwrap_or_else(|error| panic!("{label} document conversion: {error}"));
        let StructuredNode::Directory { children, .. } = &document.root else {
            panic!("{label}: document root must be a directory")
        };
        let mut projected = Vec::new();
        for child in children {
            flatten_structured_nodes(child, 0, &mut projected);
        }
        let expected_projection: Vec<_> = streamed
            .iter()
            .map(|record| {
                (
                    record.path.clone(),
                    record.name.clone(),
                    record.kind,
                    record.depth,
                )
            })
            .collect();
        assert_eq!(projected, expected_projection, "{label} document order");

        if label == "depth-zero" {
            assert!(streamed.is_empty(), "depth zero emits no child");
        }
        if label == "depth-one" {
            assert!(streamed.iter().all(|record| record.depth == 0));
            assert!(
                !streamed
                    .iter()
                    .any(|record| record.name == "deep-sentinel.txt")
            );
        }
    }
}

#[test]
fn structured_v2_readme_example_matches_checked_in_json_golden() {
    const START: &str = "<!-- treepp-structured-v2-json:start -->";
    const END: &str = "<!-- treepp-structured-v2-json:end -->";
    let readme_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("README.md");
    let readme = fs::read_to_string(readme_path).expect("README is readable");
    assert_eq!(readme.matches(START).count(), 1, "README start marker");
    assert_eq!(readme.matches(END).count(), 1, "README end marker");

    let opening = format!("{START}\n```json\n");
    let closing = format!("```\n{END}");
    let content_start = readme
        .find(&opening)
        .expect("README has the exact opening marker and JSON fence")
        + opening.len();
    let content_end = readme[content_start..]
        .find(&closing)
        .map(|offset| content_start + offset)
        .expect("README has the exact closing fence and marker");
    let extracted = &readme.as_bytes()[content_start..content_end];
    let golden = include_bytes!("golden/structured-v2.json");
    assert_eq!(extracted, golden, "README JSON bytes are the golden");

    let mut field_mutation = extracted.to_vec();
    let index = field_mutation
        .iter()
        .position(|byte| *byte == b'4')
        .expect("golden contains a mutable numeric field");
    field_mutation[index] = b'5';
    assert_ne!(field_mutation, golden);
    assert_ne!(&extracted[..extracted.len() - 1], golden);
    let mut extra_lf = extracted.to_vec();
    extra_lf.push(b'\n');
    assert_ne!(extra_lf, golden);
}

struct CandidateFixture {
    _temp: TempDir,
    root: PathBuf,
    root_modified: SystemTime,
    alpha_modified: SystemTime,
    empty_modified: SystemTime,
    grand_modified: SystemTime,
    root_file_modified: SystemTime,
    nested_modified: SystemTime,
    deep_modified: SystemTime,
}

fn set_file_modified(path: &Path, modified: SystemTime) {
    let file = File::options()
        .write(true)
        .open(path)
        .unwrap_or_else(|error| panic!("open {} for timestamp: {error}", path.display()));
    file.set_times(FileTimes::new().set_modified(modified))
        .unwrap_or_else(|error| panic!("set timestamp {}: {error}", path.display()));
    let actual = fs::metadata(path)
        .unwrap_or_else(|error| panic!("metadata {}: {error}", path.display()))
        .modified()
        .unwrap_or_else(|error| panic!("modified {}: {error}", path.display()));
    assert_eq!(
        actual,
        modified,
        "{} timestamp precondition",
        path.display()
    );
}

fn candidate_fixture() -> CandidateFixture {
    let temp = TempDir::new().expect("candidate temp root");
    let root = temp.path().join("root");
    let alpha = root.join("alpha");
    let empty = alpha.join("empty");
    let grand = alpha.join("grand");
    fs::create_dir_all(&empty).expect("empty directory");
    fs::create_dir_all(&grand).expect("grand directory");
    let root_file = root.join("root.txt");
    let nested = alpha.join("nested.bin");
    let deep = grand.join("deep.log");
    fs::write(&root_file, b"abc").expect("root file");
    fs::write(&nested, b"12345").expect("nested file");
    fs::write(&deep, b"1234567").expect("deep file");
    for (path, expected_bytes) in [(&root_file, 3), (&nested, 5), (&deep, 7)] {
        let bytes =
            fs::read(path).unwrap_or_else(|error| panic!("read back {}: {error}", path.display()));
        assert_eq!(
            bytes.len(),
            expected_bytes,
            "{} byte-length precondition",
            path.display()
        );
    }

    let root_file_modified = fixed_time(123);
    let nested_modified = fixed_time(124);
    let deep_modified = fixed_time(125);
    set_file_modified(&root_file, root_file_modified);
    set_file_modified(&nested, nested_modified);
    set_file_modified(&deep, deep_modified);

    let directory_modified = |path: &Path| {
        fs::metadata(path)
            .unwrap_or_else(|error| panic!("metadata {}: {error}", path.display()))
            .modified()
            .unwrap_or_else(|error| panic!("modified {}: {error}", path.display()))
    };
    CandidateFixture {
        root_modified: directory_modified(&root),
        alpha_modified: directory_modified(&alpha),
        empty_modified: directory_modified(&empty),
        grand_modified: directory_modified(&grand),
        root_file_modified,
        nested_modified,
        deep_modified,
        root: dunce::canonicalize(&root).expect("canonicalize candidate root"),
        _temp: temp,
    }
}

fn timestamp(value: SystemTime) -> String {
    DateTime::<Utc>::from(value).to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn candidate_full_document(fixture: &CandidateFixture) -> StructuredDocument {
    let root = fixture
        .root
        .to_str()
        .expect("candidate root is Unicode")
        .to_owned();
    let alpha = fixture.root.join("alpha");
    let empty = alpha.join("empty");
    let grand = alpha.join("grand");
    let path = |value: &Path| {
        value
            .to_str()
            .expect("candidate fixture path is Unicode")
            .to_owned()
    };
    StructuredDocument {
        schema: SCHEMA_VERSION.to_owned(),
        complete: true,
        diagnostics: Vec::new(),
        summary: Some(StructuredSummary {
            directories: 3,
            files: Some(3),
            elapsed_ms: 0,
        }),
        root: StructuredNode::Directory {
            name: fixture
                .root
                .file_name()
                .expect("candidate root name")
                .to_string_lossy()
                .into_owned(),
            path: Some(root),
            modified: Some(timestamp(fixture.root_modified)),
            disk_usage: Some(15),
            children: vec![
                StructuredNode::File {
                    name: "root.txt".to_owned(),
                    path: Some(path(&fixture.root.join("root.txt"))),
                    modified: Some(timestamp(fixture.root_file_modified)),
                    size: Some(3),
                },
                StructuredNode::Directory {
                    name: "alpha".to_owned(),
                    path: Some(path(&alpha)),
                    modified: Some(timestamp(fixture.alpha_modified)),
                    disk_usage: Some(12),
                    children: vec![
                        StructuredNode::File {
                            name: "nested.bin".to_owned(),
                            path: Some(path(&alpha.join("nested.bin"))),
                            modified: Some(timestamp(fixture.nested_modified)),
                            size: Some(5),
                        },
                        StructuredNode::Directory {
                            name: "empty".to_owned(),
                            path: Some(path(&empty)),
                            modified: Some(timestamp(fixture.empty_modified)),
                            disk_usage: Some(0),
                            children: Vec::new(),
                        },
                        StructuredNode::Directory {
                            name: "grand".to_owned(),
                            path: Some(path(&grand)),
                            modified: Some(timestamp(fixture.grand_modified)),
                            disk_usage: Some(7),
                            children: vec![StructuredNode::File {
                                name: "deep.log".to_owned(),
                                path: Some(path(&grand.join("deep.log"))),
                                modified: Some(timestamp(fixture.deep_modified)),
                                size: Some(7),
                            }],
                        },
                    ],
                },
            ],
        },
    }
}

fn candidate_output(
    root: &Path,
    format: Format,
    before_format: &[&str],
    after_format: &[&str],
) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_treepp"));
    command.arg(root.as_os_str());
    command.args(before_format);
    command.args(["--format", format.name()]);
    command.args(after_format);
    command
        .output()
        .unwrap_or_else(|error| panic!("candidate {} failed to launch: {error}", format.name()))
}

fn parse_candidate_output(output: Output, format: Format) -> (StructuredDocument, Value) {
    assert_eq!(
        output.status.code(),
        Some(0),
        "{} exit status; stderr={}",
        format.name(),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stderr.is_empty(),
        "{} stderr must be byte-empty: {:?}",
        format.name(),
        output.stderr
    );
    assert!(!output.stdout.starts_with(&[0xEF, 0xBB, 0xBF]));
    assert!(!output.stdout.contains(&b'\r'));
    assert_eq!(output.stdout.last(), Some(&b'\n'));
    assert!(!output.stdout.ends_with(b"\n\n"));
    let text = String::from_utf8(output.stdout).expect("structured stdout is UTF-8");
    let normalized = format
        .normalized_value(&text)
        .unwrap_or_else(|error| panic!("{} generic candidate projection: {error}", format.name()));
    validate_normalized_document(&normalized)
        .unwrap_or_else(|error| panic!("{} strict candidate projection: {error}", format.name()));
    let document = semantic_projection(format, &text)
        .unwrap_or_else(|error| panic!("{} candidate projection: {error}", format.name()));
    (document, normalized)
}

fn normalize_elapsed(document: &mut StructuredDocument) {
    document
        .summary
        .as_mut()
        .expect("candidate summary")
        .elapsed_ms = 0;
}

fn collect_generic_names(value: &Value, names: &mut Vec<String>) {
    let node = object(value, "generic node").expect("strict projection already validated nodes");
    names.push(
        string_field(node, "name", "generic node")
            .expect("strict projection already validated name")
            .to_owned(),
    );
    if node.get("type").and_then(Value::as_str) == Some("directory") {
        for child in array(
            node.get("children")
                .expect("strict projection requires directory children"),
            "generic node.children",
        )
        .expect("strict projection validated children")
        {
            collect_generic_names(child, names);
        }
    }
}

#[test]
fn structured_v2_candidate_binary_emits_one_equivalent_document_per_format() {
    let fixture = candidate_fixture();
    let expected = candidate_full_document(&fixture);
    let mut documents = Vec::new();
    for format in Format::ALL {
        let output = candidate_output(
            &fixture.root,
            format,
            &["/B", "/F", "/S", "/DT", "/DU", "/FP", "/RP", "/NB"],
            &[],
        );
        let (mut document, _) = parse_candidate_output(output, format);
        normalize_elapsed(&mut document);
        assert_eq!(document, expected, "{} candidate document", format.name());
        documents.push(document);
    }
    assert_eq!(documents[0], documents[1]);
    assert_eq!(documents[1], documents[2]);
}

fn depth_document(
    fixture: &CandidateFixture,
    level: usize,
    disk_usage: bool,
) -> StructuredDocument {
    let root_name = fixture
        .root
        .file_name()
        .expect("candidate root name")
        .to_string_lossy()
        .into_owned();
    let root_path = fixture
        .root
        .to_str()
        .expect("candidate root is Unicode")
        .to_owned();
    let children = if level == 0 {
        Vec::new()
    } else {
        vec![
            node_file("root.txt", None, None, disk_usage.then_some(3)),
            node_directory("alpha", None, None, disk_usage.then_some(12), Vec::new()),
        ]
    };
    StructuredDocument {
        schema: SCHEMA_VERSION.to_owned(),
        complete: true,
        diagnostics: Vec::new(),
        summary: Some(StructuredSummary {
            directories: u64::from(level != 0),
            files: Some(u64::from(level != 0)),
            elapsed_ms: 0,
        }),
        root: node_directory(
            &root_name,
            Some(&root_path),
            None,
            disk_usage.then_some(15),
            children,
        ),
    }
}

fn run_depth_case(fixture: &CandidateFixture, extra: &[&str], expected: &StructuredDocument) {
    let mut documents = Vec::new();
    for format in Format::ALL {
        let output = candidate_output(&fixture.root, format, &["/B", "/F", "/RP", "/NB"], extra);
        let (mut document, generic) = parse_candidate_output(output, format);
        normalize_elapsed(&mut document);
        assert_eq!(
            document,
            *expected,
            "{} depth args {extra:?}",
            format.name()
        );
        let mut names = Vec::new();
        collect_names(&document.root, &mut names);
        assert!(
            !names
                .iter()
                .any(|name| name == "nested.bin" || name == "grand" || name == "deep.log"),
            "{} leaked a measure-only descendant: {names:?}",
            format.name()
        );
        let generic_root = object(&generic, "document")
            .expect("generic document")
            .get("root")
            .expect("generic root");
        let mut generic_names = Vec::new();
        collect_generic_names(generic_root, &mut generic_names);
        assert_eq!(
            generic_names,
            names,
            "{} typed/generic visible names diverged",
            format.name()
        );
        assert!(
            !generic_names
                .iter()
                .any(|name| name == "nested.bin" || name == "grand" || name == "deep.log"),
            "{} generic projection leaked a measure-only descendant: {generic_names:?}",
            format.name()
        );
        documents.push(document);
    }
    assert_eq!(documents[0], documents[1]);
    assert_eq!(documents[1], documents[2]);
}

#[test]
fn structured_v2_depth_and_du_visibility_match_across_formats() {
    let fixture = candidate_fixture();
    run_depth_case(&fixture, &["/L", "0"], &depth_document(&fixture, 0, false));
    run_depth_case(&fixture, &["/L", "1"], &depth_document(&fixture, 1, false));
    run_depth_case(
        &fixture,
        &["/DU", "/L", "1"],
        &depth_document(&fixture, 1, true),
    );
}

fn basic_candidate_document(fixture: &CandidateFixture) -> StructuredDocument {
    let root_name = fixture
        .root
        .file_name()
        .expect("candidate root name")
        .to_string_lossy()
        .into_owned();
    StructuredDocument {
        schema: SCHEMA_VERSION.to_owned(),
        complete: true,
        diagnostics: Vec::new(),
        summary: None,
        root: node_directory(
            &root_name,
            Some(
                fixture
                    .root
                    .to_str()
                    .expect("candidate root path is Unicode"),
            ),
            None,
            None,
            vec![
                node_file("root.txt", None, None, None),
                node_directory(
                    "alpha",
                    None,
                    None,
                    None,
                    vec![
                        node_file("nested.bin", None, None, None),
                        node_directory("empty", None, None, None, Vec::new()),
                        node_directory(
                            "grand",
                            None,
                            None,
                            None,
                            vec![node_file("deep.log", None, None, None)],
                        ),
                    ],
                ),
            ],
        ),
    }
}

fn run_candidate_command(root: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_treepp"))
        .arg(root)
        .args(arguments)
        .output()
        .expect("candidate command launches")
}

fn parse_exact_document(bytes: &[u8], format: Format) -> StructuredDocument {
    assert_eq!(bytes.last(), Some(&b'\n'), "{} final LF", format.name());
    assert!(
        !bytes.ends_with(b"\n\n"),
        "{} has exactly one final LF",
        format.name()
    );
    let text = std::str::from_utf8(bytes).expect("structured bytes are UTF-8");
    let document = semantic_projection(format, text)
        .unwrap_or_else(|error| panic!("{} typed projection: {error}", format.name()));
    let generic = format
        .normalized_value(text)
        .unwrap_or_else(|error| panic!("{} generic projection: {error}", format.name()));
    validate_normalized_document(&generic)
        .unwrap_or_else(|error| panic!("{} strict projection: {error}", format.name()));
    assert_eq!(
        format
            .serialize(&document)
            .expect("selected serializer succeeds")
            .as_bytes(),
        bytes,
        "{} selected serializer byte round trip",
        format.name()
    );
    document
}

fn directory_names(path: &Path) -> BTreeSet<String> {
    fs::read_dir(path)
        .expect("directory is readable")
        .map(|entry| {
            entry
                .expect("directory entry is readable")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect()
}

fn document_names(document: &StructuredDocument) -> Vec<String> {
    let mut names = Vec::new();
    collect_names(&document.root, &mut names);
    names
}

fn diagnostic_warning(record: &DiagnosticRecord) -> String {
    let operation = match record.operation {
        DiagnosticOperation::ReadDirectory => "read_directory",
        DiagnosticOperation::ReadEntry => "read_entry",
        DiagnosticOperation::Metadata => "metadata",
        DiagnosticOperation::GitignoreRead => "gitignore_read",
        DiagnosticOperation::GitignoreParse => "gitignore_parse",
        DiagnosticOperation::GitignoreBuild => "gitignore_build",
    };
    let kind = match record.kind {
        DiagnosticKind::PermissionDenied => "permission_denied",
        DiagnosticKind::NotFound => "not_found",
        DiagnosticKind::InvalidData => "invalid_data",
        DiagnosticKind::Io => "io",
    };
    let os_code = record
        .os_code
        .map_or_else(|| "none".to_owned(), |code| code.to_string());
    format!(
        "tree++: warning: scan operation={operation} kind={kind} \
         os_code={os_code} path={}: {}\n",
        record.path, record.message
    )
}

#[test]
fn structured_stdout_is_pure_for_every_format() {
    let fixture = candidate_fixture();
    let expected = basic_candidate_document(&fixture);
    for format in Format::ALL {
        let output = run_candidate_command(
            &fixture.root,
            &["/B", "/F", "/NB", "--format", format.name()],
        );
        assert_eq!(
            output.status.code(),
            Some(0),
            "{} stderr={}",
            format.name(),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.stderr.is_empty(), "{} stderr", format.name());
        assert!(!output.stdout.starts_with(&[0xEF, 0xBB, 0xBF]));
        assert!(!output.stdout.contains(&b'\r'));
        assert_eq!(
            parse_exact_document(&output.stdout, format),
            expected,
            "{} exact document",
            format.name()
        );
        assert!(
            !output
                .stdout
                .windows(b"tree++: warning:".len())
                .any(|window| window == b"tree++: warning:")
        );
    }
    assert!(!fixture.root.join("-").exists());
}

#[test]
fn structured_explicit_stdout_dash_matches_implicit_stdout() {
    let fixture = candidate_fixture();
    for format in Format::ALL {
        let implicit = run_candidate_command(
            &fixture.root,
            &["/B", "/F", "/NB", "--format", format.name()],
        );
        let explicit = run_candidate_command(
            &fixture.root,
            &[
                "/B",
                "/F",
                "/NB",
                "--format",
                format.name(),
                "--output",
                "-",
            ],
        );
        assert_eq!(
            implicit.status.code(),
            Some(0),
            "implicit {}",
            format.name()
        );
        assert_eq!(
            explicit.status.code(),
            Some(0),
            "explicit {}",
            format.name()
        );
        assert_eq!(
            explicit.stdout,
            implicit.stdout,
            "{} stdout selection",
            format.name()
        );
        assert!(implicit.stderr.is_empty(), "implicit {}", format.name());
        assert!(explicit.stderr.is_empty(), "explicit {}", format.name());
        let _ = parse_exact_document(&explicit.stdout, format);
        assert!(!fixture.root.join("-").exists());
    }
}

#[test]
fn structured_stdout_and_file_are_byte_identical_and_notice_is_stderr_only() {
    for format in Format::ALL {
        let fixture = candidate_fixture();
        let output_path = fixture.root.join(format!("report.{}", format.name()));
        let before = directory_names(&fixture.root);
        let output = run_candidate_command(
            &fixture.root,
            &[
                "/B",
                "/F",
                "/NB",
                "--format",
                format.name(),
                "/O",
                output_path
                    .to_str()
                    .expect("candidate output path is Unicode"),
            ],
        );
        assert_eq!(
            output.status.code(),
            Some(0),
            "{} stderr={}",
            format.name(),
            String::from_utf8_lossy(&output.stderr)
        );
        let file_bytes = fs::read(&output_path).expect("committed output file");
        assert_eq!(output.stdout, file_bytes, "{} fan-out", format.name());
        assert_eq!(
            output.stderr,
            format!("output: {}\n", output_path.display()).as_bytes(),
            "{} notice",
            format.name()
        );
        let document = parse_exact_document(&file_bytes, format);
        assert_eq!(document, basic_candidate_document(&fixture));
        let names = document_names(&document);
        let output_name = output_path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert!(!names.iter().any(|name| name == &output_name));
        let after = directory_names(&fixture.root);
        let expected_after: BTreeSet<_> = before
            .into_iter()
            .chain([output_path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned()])
            .collect();
        assert_eq!(
            after,
            expected_after,
            "{} no temporary artifact",
            format.name()
        );

        let repeated = run_candidate_command(
            &fixture.root,
            &[
                "/B",
                "/F",
                "/NB",
                "--format",
                format.name(),
                "/O",
                output_path.to_str().unwrap(),
            ],
        );
        assert_eq!(repeated.status.code(), Some(0));
        assert_eq!(
            repeated.stdout,
            file_bytes,
            "{} repeat bytes",
            format.name()
        );
        assert_eq!(directory_names(&fixture.root), expected_after);
    }
}

#[test]
fn structured_silent_writes_only_a_complete_atomic_document() {
    for format in Format::ALL {
        let fixture = candidate_fixture();
        let output_path = fixture.root.join(format!("silent.{}", format.name()));
        fs::write(&output_path, b"old destination").expect("seed old destination");
        let before = directory_names(&fixture.root);
        let output = run_candidate_command(
            &fixture.root,
            &[
                "/B",
                "/F",
                "/NB",
                "--format",
                format.name(),
                "/O",
                output_path.to_str().unwrap(),
                "/SI",
            ],
        );
        assert_eq!(
            output.status.code(),
            Some(0),
            "{} stderr={}",
            format.name(),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.stdout.is_empty(), "{} stdout", format.name());
        assert!(output.stderr.is_empty(), "{} stderr", format.name());
        let bytes = fs::read(&output_path).expect("silent output committed");
        let document = parse_exact_document(&bytes, format);
        assert_eq!(document, basic_candidate_document(&fixture));
        assert_eq!(directory_names(&fixture.root), before);
    }
}

fn malformed_gitignore_fixture() -> TempDir {
    let fixture = TempDir::new().expect("malformed gitignore fixture");
    fs::write(fixture.path().join("visible.txt"), b"visible").expect("visible file");
    fs::write(fixture.path().join(".gitignore"), [0xFF, b'\n']).expect("malformed gitignore bytes");
    fixture
}

#[test]
fn structured_warn_diagnostics_stay_in_document_and_stderr() {
    for (silent, file_target) in [(false, false), (false, true), (true, true)] {
        let fixture = malformed_gitignore_fixture();
        let output_path = fixture.path().join("warn.json");
        if file_target {
            fs::write(&output_path, b"old destination").expect("seed target");
        }
        let mut arguments = vec![
            "/B", "/F", "/NB", "/G", "--errors", "warn", "--format", "json",
        ];
        if file_target {
            arguments.extend(["/O", output_path.to_str().unwrap()]);
        }
        if silent {
            arguments.push("/SI");
        }
        let output = run_candidate_command(fixture.path(), &arguments);
        assert_eq!(
            output.status.code(),
            Some(0),
            "stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
        let bytes = if silent {
            assert!(output.stdout.is_empty());
            fs::read(&output_path).expect("silent warn file")
        } else {
            output.stdout.clone()
        };
        if file_target {
            assert_eq!(fs::read(&output_path).unwrap(), bytes);
        }
        let document = parse_exact_document(&bytes, Format::Json);
        assert!(!document.complete);
        assert_eq!(document.diagnostics.len(), 1);
        let warning = diagnostic_warning(&document.diagnostics[0]);
        let expected_stderr = if file_target && !silent {
            format!("{warning}output: {}\n", output_path.display())
        } else {
            warning
        };
        assert_eq!(output.stderr, expected_stderr.as_bytes());
        assert!(
            !bytes
                .windows(16)
                .any(|window| window == b"tree++: warning:")
        );
    }
}

#[test]
fn structured_ignore_is_incomplete_without_diagnostics_or_stderr() {
    let fixture = malformed_gitignore_fixture();
    for format in Format::ALL {
        let output = run_candidate_command(
            fixture.path(),
            &[
                "/B",
                "/F",
                "/NB",
                "/G",
                "--errors",
                "ignore",
                "--format",
                format.name(),
            ],
        );
        assert_eq!(output.status.code(), Some(0), "{}", format.name());
        assert!(output.stderr.is_empty(), "{}", format.name());
        let document = parse_exact_document(&output.stdout, format);
        assert!(!document.complete, "{}", format.name());
        assert!(document.diagnostics.is_empty(), "{}", format.name());
    }
}

#[test]
fn structured_format_precedence_and_extension_inference_are_exact() {
    let fixture = candidate_fixture();
    let expected = basic_candidate_document(&fixture);
    let cases = [
        ("explicit-json.toml", Some("json"), Format::Json),
        ("inferred.json", None, Format::Json),
        ("inferred.yaml", None, Format::Yaml),
        ("inferred.yml", None, Format::Yaml),
        ("inferred.toml", None, Format::Toml),
    ];
    for (name, explicit, format) in cases {
        let output_path = fixture._temp.path().join(name);
        let mut arguments = vec!["/B", "/F", "/NB"];
        if let Some(explicit) = explicit {
            arguments.extend(["--format", explicit]);
        }
        arguments.extend(["/O", output_path.to_str().unwrap()]);
        let output = run_candidate_command(&fixture.root, &arguments);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{name}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let file_bytes = fs::read(&output_path).expect("inferred file");
        assert_eq!(output.stdout, file_bytes, "{name} fan-out");
        let document = parse_exact_document(&file_bytes, format);
        assert_eq!(document, expected, "{name} document");
        let prefix = match format {
            Format::Json => b'{' as char,
            Format::Yaml => 's',
            Format::Toml => 's',
        };
        assert_eq!(
            std::str::from_utf8(&file_bytes)
                .unwrap()
                .chars()
                .next()
                .unwrap(),
            prefix,
            "{name} fingerprint"
        );
    }

    let baseline = run_candidate_command(&fixture.root, &["/B", "/F", "/NB", "--format", "text"]);
    assert_eq!(baseline.status.code(), Some(0));
    for (name, explicit_text) in [("explicit-text.json", true), ("unknown.data", false)] {
        let output_path = fixture._temp.path().join(name);
        let mut arguments = vec!["/B", "/F", "/NB"];
        if explicit_text {
            arguments.extend(["--format", "text"]);
        }
        arguments.extend(["/O", output_path.to_str().unwrap()]);
        let output = run_candidate_command(&fixture.root, &arguments);
        assert_eq!(output.status.code(), Some(0), "{name}");
        assert_eq!(output.stdout, baseline.stdout, "{name} stdout");
        assert_eq!(
            fs::read(output_path).unwrap(),
            baseline.stdout,
            "{name} file"
        );
    }
}

#[test]
fn structured_silent_explicit_stdout_is_rejected_before_scanning() {
    let fixture = TempDir::new().expect("isolated invalid invocation");
    let before = directory_names(fixture.path());
    let output = Command::new(env!("CARGO_BIN_EXE_treepp"))
        .current_dir(fixture.path())
        .args(["/B", "/F", "--format", "json", "/SI", "--output", "-"])
        .output()
        .expect("invalid candidate invocation launches");
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert_eq!(
        output.stderr,
        concat!(
            "tree++: CLI error: Argument parsing failed: Option conflict: ",
            "--silent and --output - cannot be used together ",
            "(Silent mode requires a real output file and conflicts with explicit stdout.)\n"
        )
        .as_bytes()
    );
    assert_eq!(directory_names(fixture.path()), before);
    assert!(!fixture.path().join("-").exists());
}
