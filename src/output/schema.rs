//! Recursive schema values and serializers for structured output.

use serde::{Deserialize, Serialize};

use crate::error::OutputError;

/// Current schema identifier for recursive structured output.
pub const SCHEMA_VERSION: &str = "treepp.pretty.v2";

/// Complete structured-output document.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StructuredDocument {
    /// Schema identifier used by this document.
    pub schema: String,
    /// Whether the scan completed without recoverable failures.
    pub complete: bool,
    /// Ordered scanner diagnostics retained by the selected error policy.
    pub diagnostics: Vec<DiagnosticRecord>,
    /// Optional visible-tree summary.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<StructuredSummary>,
    /// Recursive root node.
    pub root: StructuredNode,
}

/// Optional visible-tree summary.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StructuredSummary {
    /// Number of visible directories below the root.
    pub directories: u64,
    /// Number of visible files, when file output is enabled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files: Option<u64>,
    /// Scanner duration in whole milliseconds.
    pub elapsed_ms: u64,
}

/// Machine-readable scanner diagnostic.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiagnosticRecord {
    /// Path associated with the failed operation.
    pub path: String,
    /// Operation that failed.
    pub operation: DiagnosticOperation,
    /// Stable category for the failure.
    pub kind: DiagnosticKind,
    /// Human-readable operating-system or parser message.
    pub message: String,
    /// Optional operating-system error code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub os_code: Option<i32>,
}

/// Scanner operation associated with a structured diagnostic.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticOperation {
    /// Opening or iterating a directory failed.
    ReadDirectory,
    /// Reading one enumerated directory entry failed.
    ReadEntry,
    /// Inspecting filesystem metadata failed.
    Metadata,
    /// Reading a `.gitignore` file failed.
    GitignoreRead,
    /// Parsing a `.gitignore` rule failed.
    GitignoreParse,
    /// Finalizing a `.gitignore` matcher failed.
    GitignoreBuild,
}

/// Stable kind associated with a structured diagnostic.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticKind {
    /// Access was denied.
    PermissionDenied,
    /// A referenced filesystem object was not found.
    NotFound,
    /// Input data was malformed.
    InvalidData,
    /// Another input/output failure occurred.
    Io,
}

/// Recursive directory or file node.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StructuredNode {
    /// Directory and its ordered visible children.
    Directory {
        /// Display name.
        name: String,
        /// Optional full display path.
        #[serde(skip_serializing_if = "Option::is_none")]
        path: Option<String>,
        /// Optional formatted modification timestamp.
        #[serde(skip_serializing_if = "Option::is_none")]
        modified: Option<String>,
        /// Optional cumulative disk usage in bytes.
        #[serde(skip_serializing_if = "Option::is_none")]
        disk_usage: Option<u64>,
        /// Ordered visible child nodes.
        children: Vec<StructuredNode>,
    },
    /// File and its optional metadata.
    File {
        /// Display name.
        name: String,
        /// Optional full display path.
        #[serde(skip_serializing_if = "Option::is_none")]
        path: Option<String>,
        /// Optional formatted modification timestamp.
        #[serde(skip_serializing_if = "Option::is_none")]
        modified: Option<String>,
        /// Optional file size in bytes.
        #[serde(skip_serializing_if = "Option::is_none")]
        size: Option<u64>,
    },
}

/// Serializes a structured document as pretty JSON.
///
/// # Errors
///
/// Returns an output error when JSON serialization fails.
pub fn serialize_json(document: &StructuredDocument) -> Result<String, OutputError> {
    serde_json::to_string_pretty(document)
        .map(ensure_terminal_newline)
        .map_err(|error| OutputError::json_error(error.to_string()))
}

/// Serializes a structured document as readable YAML.
///
/// # Errors
///
/// Returns an output error when YAML serialization fails.
pub fn serialize_yaml(document: &StructuredDocument) -> Result<String, OutputError> {
    serde_yaml::to_string(document)
        .map(ensure_terminal_newline)
        .map_err(|error| OutputError::yaml_error(error.to_string()))
}

/// Serializes a structured document as pretty TOML.
///
/// # Errors
///
/// Returns an output error when TOML serialization fails.
pub fn serialize_toml(document: &StructuredDocument) -> Result<String, OutputError> {
    preflight_toml_integers(document)?;
    toml::to_string_pretty(document)
        .map(ensure_terminal_newline)
        .map_err(|error| OutputError::toml_error(error.to_string()))
}

fn ensure_terminal_newline(mut serialized: String) -> String {
    if !serialized.ends_with('\n') {
        serialized.push('\n');
    }
    serialized
}

fn preflight_toml_integers(document: &StructuredDocument) -> Result<(), OutputError> {
    if let Some(summary) = &document.summary {
        preflight_toml_integer("summary.directories", summary.directories)?;
        if let Some(files) = summary.files {
            preflight_toml_integer("summary.files", files)?;
        }
        preflight_toml_integer("summary.elapsed_ms", summary.elapsed_ms)?;
    }
    preflight_toml_node(&document.root, "root")
}

fn preflight_toml_node(node: &StructuredNode, field_path: &str) -> Result<(), OutputError> {
    match node {
        StructuredNode::Directory {
            disk_usage,
            children,
            ..
        } => {
            if let Some(value) = disk_usage {
                preflight_toml_integer(&format!("{field_path}.disk_usage"), *value)?;
            }
            for (index, child) in children.iter().enumerate() {
                preflight_toml_node(child, &format!("{field_path}.children[{index}]"))?;
            }
        }
        StructuredNode::File { size, .. } => {
            if let Some(value) = size {
                preflight_toml_integer(&format!("{field_path}.size"), *value)?;
            }
        }
    }
    Ok(())
}

fn preflight_toml_integer(field_path: &str, value: u64) -> Result<(), OutputError> {
    if value > i64::MAX as u64 {
        return Err(OutputError::toml_error(format!(
            "integer out of TOML range at {field_path}: {value} exceeds i64::MAX"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::{
        DiagnosticKind, DiagnosticOperation, DiagnosticRecord, SCHEMA_VERSION, StructuredDocument,
        StructuredNode, StructuredSummary, serialize_json, serialize_toml, serialize_yaml,
    };
    use crate::error::OutputError;

    const TIMESTAMP: &str = "2026-01-02T03:04:05Z";
    const JSON_FULL_GOLDEN: &str = concat!(
        "{\n",
        "  \"schema\": \"treepp.pretty.v2\",\n",
        "  \"complete\": false,\n",
        "  \"diagnostics\": [\n",
        "    {\n",
        "      \"path\": \"C:\\\\root\\\\locked\",\n",
        "      \"operation\": \"gitignore_parse\",\n",
        "      \"kind\": \"invalid_data\",\n",
        "      \"message\": \"bad rule\",\n",
        "      \"os_code\": 13\n",
        "    }\n",
        "  ],\n",
        "  \"summary\": {\n",
        "    \"directories\": 1,\n",
        "    \"files\": 1,\n",
        "    \"elapsed_ms\": 2\n",
        "  },\n",
        "  \"root\": {\n",
        "    \"type\": \"directory\",\n",
        "    \"name\": \"root\",\n",
        "    \"path\": \"C:\\\\root\",\n",
        "    \"modified\": \"2026-01-02T03:04:05Z\",\n",
        "    \"disk_usage\": 13,\n",
        "    \"children\": [\n",
        "      {\n",
        "        \"type\": \"file\",\n",
        "        \"name\": \"z.txt\",\n",
        "        \"path\": \"C:\\\\root\\\\z.txt\",\n",
        "        \"modified\": \"2026-01-02T03:04:05Z\",\n",
        "        \"size\": 7\n",
        "      },\n",
        "      {\n",
        "        \"type\": \"directory\",\n",
        "        \"name\": \"a-dir\",\n",
        "        \"path\": \"C:\\\\root\\\\a-dir\",\n",
        "        \"modified\": \"2026-01-02T03:04:05Z\",\n",
        "        \"disk_usage\": 6,\n",
        "        \"children\": []\n",
        "      }\n",
        "    ]\n",
        "  }\n",
        "}\n",
    );
    const JSON_OMISSION_GOLDEN: &str = concat!(
        "{\n",
        "  \"schema\": \"treepp.pretty.v2\",\n",
        "  \"complete\": true,\n",
        "  \"diagnostics\": [],\n",
        "  \"root\": {\n",
        "    \"type\": \"directory\",\n",
        "    \"name\": \"root\",\n",
        "    \"children\": [\n",
        "      {\n",
        "        \"type\": \"directory\",\n",
        "        \"name\": \"empty\",\n",
        "        \"children\": []\n",
        "      },\n",
        "      {\n",
        "        \"type\": \"file\",\n",
        "        \"name\": \"plain.txt\"\n",
        "      }\n",
        "    ]\n",
        "  }\n",
        "}\n",
    );
    const YAML_FULL_GOLDEN: &str = concat!(
        "schema: treepp.pretty.v2\n",
        "complete: false\n",
        "diagnostics:\n",
        "- path: C:\\root\\locked\n",
        "  operation: gitignore_parse\n",
        "  kind: invalid_data\n",
        "  message: bad rule\n",
        "  os_code: 13\n",
        "summary:\n",
        "  directories: 1\n",
        "  files: 1\n",
        "  elapsed_ms: 2\n",
        "root:\n",
        "  type: directory\n",
        "  name: root\n",
        "  path: C:\\root\n",
        "  modified: 2026-01-02T03:04:05Z\n",
        "  disk_usage: 13\n",
        "  children:\n",
        "  - type: file\n",
        "    name: z.txt\n",
        "    path: C:\\root\\z.txt\n",
        "    modified: 2026-01-02T03:04:05Z\n",
        "    size: 7\n",
        "  - type: directory\n",
        "    name: a-dir\n",
        "    path: C:\\root\\a-dir\n",
        "    modified: 2026-01-02T03:04:05Z\n",
        "    disk_usage: 6\n",
        "    children: []\n",
    );
    const YAML_OMISSION_GOLDEN: &str = concat!(
        "schema: treepp.pretty.v2\n",
        "complete: true\n",
        "diagnostics: []\n",
        "root:\n",
        "  type: directory\n",
        "  name: root\n",
        "  children:\n",
        "  - type: directory\n",
        "    name: empty\n",
        "    children: []\n",
        "  - type: file\n",
        "    name: plain.txt\n",
    );
    const TOML_FULL_GOLDEN: &str = concat!(
        "schema = \"treepp.pretty.v2\"\n",
        "complete = false\n",
        "\n",
        "[[diagnostics]]\n",
        "path = 'C:\\root\\locked'\n",
        "operation = \"gitignore_parse\"\n",
        "kind = \"invalid_data\"\n",
        "message = \"bad rule\"\n",
        "os_code = 13\n",
        "\n",
        "[summary]\n",
        "directories = 1\n",
        "files = 1\n",
        "elapsed_ms = 2\n",
        "\n",
        "[root]\n",
        "type = \"directory\"\n",
        "name = \"root\"\n",
        "path = 'C:\\root'\n",
        "modified = \"2026-01-02T03:04:05Z\"\n",
        "disk_usage = 13\n",
        "\n",
        "[[root.children]]\n",
        "type = \"file\"\n",
        "name = \"z.txt\"\n",
        "path = 'C:\\root\\z.txt'\n",
        "modified = \"2026-01-02T03:04:05Z\"\n",
        "size = 7\n",
        "\n",
        "[[root.children]]\n",
        "type = \"directory\"\n",
        "name = \"a-dir\"\n",
        "path = 'C:\\root\\a-dir'\n",
        "modified = \"2026-01-02T03:04:05Z\"\n",
        "disk_usage = 6\n",
        "children = []\n",
    );
    const TOML_OMISSION_GOLDEN: &str = concat!(
        "schema = \"treepp.pretty.v2\"\n",
        "complete = true\n",
        "diagnostics = []\n",
        "\n",
        "[root]\n",
        "type = \"directory\"\n",
        "name = \"root\"\n",
        "\n",
        "[[root.children]]\n",
        "type = \"directory\"\n",
        "name = \"empty\"\n",
        "children = []\n",
        "\n",
        "[[root.children]]\n",
        "type = \"file\"\n",
        "name = \"plain.txt\"\n",
    );
    const YAML_TRAILING_CONTENT_GOLDEN: &str = concat!(
        "schema: treepp.pretty.v2\n",
        "complete: true\n",
        "diagnostics: []\n",
        "root:\n",
        "  type: directory\n",
        "  name: root\n",
        "  children:\n",
        "  - type: file\n",
        "    name: |+\n",
        "      line\n",
        "\n",
    );

    trait GenericValue: Sized {
        fn field(&self, key: &str) -> Option<&Self>;
        fn keys(&self) -> BTreeSet<String>;
        fn elements(&self) -> Option<&[Self]>;
        fn scalar(&self) -> Option<&str>;
    }

    impl GenericValue for serde_json::Value {
        fn field(&self, key: &str) -> Option<&Self> {
            self.as_object()?.get(key)
        }

        fn keys(&self) -> BTreeSet<String> {
            self.as_object()
                .expect("expected JSON object")
                .keys()
                .cloned()
                .collect()
        }

        fn elements(&self) -> Option<&[Self]> {
            self.as_array().map(Vec::as_slice)
        }

        fn scalar(&self) -> Option<&str> {
            self.as_str()
        }
    }

    impl GenericValue for serde_yaml::Value {
        fn field(&self, key: &str) -> Option<&Self> {
            self.as_mapping()?
                .iter()
                .find_map(|(candidate, value)| (candidate.as_str() == Some(key)).then_some(value))
        }

        fn keys(&self) -> BTreeSet<String> {
            self.as_mapping()
                .expect("expected YAML mapping")
                .keys()
                .map(|key| key.as_str().expect("expected YAML string key").to_string())
                .collect()
        }

        fn elements(&self) -> Option<&[Self]> {
            self.as_sequence().map(Vec::as_slice)
        }

        fn scalar(&self) -> Option<&str> {
            self.as_str()
        }
    }

    impl GenericValue for toml::Value {
        fn field(&self, key: &str) -> Option<&Self> {
            self.as_table()?.get(key)
        }

        fn keys(&self) -> BTreeSet<String> {
            self.as_table()
                .expect("expected TOML table")
                .keys()
                .cloned()
                .collect()
        }

        fn elements(&self) -> Option<&[Self]> {
            self.as_array().map(Vec::as_slice)
        }

        fn scalar(&self) -> Option<&str> {
            self.as_str()
        }
    }

    fn set(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }

    fn ensure_one_final_newline(serialized: &str) {
        assert!(serialized.ends_with('\n'));
        assert!(!serialized.ends_with("\n\n"));
    }

    fn full_document() -> StructuredDocument {
        StructuredDocument {
            schema: SCHEMA_VERSION.to_string(),
            complete: false,
            diagnostics: vec![DiagnosticRecord {
                path: r"C:\root\locked".to_string(),
                operation: DiagnosticOperation::GitignoreParse,
                kind: DiagnosticKind::InvalidData,
                message: "bad rule".to_string(),
                os_code: Some(13),
            }],
            summary: Some(StructuredSummary {
                directories: 2,
                files: Some(2),
                elapsed_ms: 17,
            }),
            root: StructuredNode::Directory {
                name: "root".to_string(),
                path: Some(r"C:\root".to_string()),
                modified: Some(TIMESTAMP.to_string()),
                disk_usage: Some(111),
                children: vec![
                    StructuredNode::File {
                        name: "z-first.txt".to_string(),
                        path: Some(r"C:\root\z-first.txt".to_string()),
                        modified: Some(TIMESTAMP.to_string()),
                        size: Some(9),
                    },
                    StructuredNode::Directory {
                        name: "a-second".to_string(),
                        path: Some(r"C:\root\a-second".to_string()),
                        modified: Some(TIMESTAMP.to_string()),
                        disk_usage: Some(42),
                        children: vec![StructuredNode::File {
                            name: "nested.txt".to_string(),
                            path: Some(r"C:\root\a-second\nested.txt".to_string()),
                            modified: Some(TIMESTAMP.to_string()),
                            size: Some(7),
                        }],
                    },
                ],
            },
        }
    }

    fn golden_full_document() -> StructuredDocument {
        StructuredDocument {
            schema: SCHEMA_VERSION.to_string(),
            complete: false,
            diagnostics: vec![DiagnosticRecord {
                path: r"C:\root\locked".to_string(),
                operation: DiagnosticOperation::GitignoreParse,
                kind: DiagnosticKind::InvalidData,
                message: "bad rule".to_string(),
                os_code: Some(13),
            }],
            summary: Some(StructuredSummary {
                directories: 1,
                files: Some(1),
                elapsed_ms: 2,
            }),
            root: StructuredNode::Directory {
                name: "root".to_string(),
                path: Some(r"C:\root".to_string()),
                modified: Some(TIMESTAMP.to_string()),
                disk_usage: Some(13),
                children: vec![
                    StructuredNode::File {
                        name: "z.txt".to_string(),
                        path: Some(r"C:\root\z.txt".to_string()),
                        modified: Some(TIMESTAMP.to_string()),
                        size: Some(7),
                    },
                    StructuredNode::Directory {
                        name: "a-dir".to_string(),
                        path: Some(r"C:\root\a-dir".to_string()),
                        modified: Some(TIMESTAMP.to_string()),
                        disk_usage: Some(6),
                        children: Vec::new(),
                    },
                ],
            },
        }
    }

    fn omission_document(with_summary_and_diagnostic: bool) -> StructuredDocument {
        StructuredDocument {
            schema: SCHEMA_VERSION.to_string(),
            complete: true,
            diagnostics: if with_summary_and_diagnostic {
                vec![DiagnosticRecord {
                    path: r"C:\root\entry".to_string(),
                    operation: DiagnosticOperation::Metadata,
                    kind: DiagnosticKind::NotFound,
                    message: "gone".to_string(),
                    os_code: None,
                }]
            } else {
                Vec::new()
            },
            summary: with_summary_and_diagnostic.then_some(StructuredSummary {
                directories: 1,
                files: None,
                elapsed_ms: 0,
            }),
            root: StructuredNode::Directory {
                name: "root".to_string(),
                path: None,
                modified: None,
                disk_usage: None,
                children: vec![
                    StructuredNode::Directory {
                        name: "empty".to_string(),
                        path: None,
                        modified: None,
                        disk_usage: None,
                        children: Vec::new(),
                    },
                    StructuredNode::File {
                        name: "plain.txt".to_string(),
                        path: None,
                        modified: None,
                        size: None,
                    },
                ],
            },
        }
    }

    fn round_trip_json(document: &StructuredDocument) -> (String, StructuredDocument) {
        let serialized = serialize_json(document).unwrap();
        let parsed = serde_json::from_str(&serialized).unwrap();
        (serialized, parsed)
    }

    fn round_trip_yaml(document: &StructuredDocument) -> (String, StructuredDocument) {
        let serialized = serialize_yaml(document).unwrap();
        let parsed = serde_yaml::from_str(&serialized).unwrap();
        (serialized, parsed)
    }

    fn round_trip_toml(document: &StructuredDocument) -> (String, StructuredDocument) {
        let serialized = serialize_toml(document).unwrap();
        let parsed = toml::from_str(&serialized).unwrap();
        (serialized, parsed)
    }

    fn assert_omission_shape<V: GenericValue>(value: &V, includes_summary: bool) {
        let expected_document_keys = if includes_summary {
            set(&["schema", "complete", "diagnostics", "summary", "root"])
        } else {
            set(&["schema", "complete", "diagnostics", "root"])
        };
        assert_eq!(value.keys(), expected_document_keys);

        let diagnostics = value
            .field("diagnostics")
            .and_then(GenericValue::elements)
            .expect("diagnostics must remain an array");
        if includes_summary {
            assert_eq!(diagnostics.len(), 1);
            assert_eq!(
                diagnostics[0].keys(),
                set(&["path", "operation", "kind", "message"])
            );
            assert!(diagnostics[0].field("os_code").is_none());

            let summary = value.field("summary").expect("summary must be present");
            assert_eq!(summary.keys(), set(&["directories", "elapsed_ms"]));
            assert!(summary.field("files").is_none());
        } else {
            assert!(diagnostics.is_empty());
            assert!(value.field("summary").is_none());
        }

        let root = value.field("root").expect("root must be present");
        assert_eq!(root.keys(), set(&["type", "name", "children"]));
        for omitted in ["path", "modified", "disk_usage"] {
            assert!(root.field(omitted).is_none());
        }
        let children = root
            .field("children")
            .and_then(GenericValue::elements)
            .expect("children must remain an array");
        assert_eq!(children.len(), 2);
        assert_eq!(children[0].keys(), set(&["type", "name", "children"]));
        assert!(
            children[0]
                .field("children")
                .and_then(GenericValue::elements)
                .expect("empty directory children must remain an array")
                .is_empty()
        );
        for omitted in ["path", "modified", "disk_usage"] {
            assert!(children[0].field(omitted).is_none());
        }
        assert_eq!(children[1].keys(), set(&["type", "name"]));
        for omitted in ["path", "modified", "size"] {
            assert!(children[1].field(omitted).is_none());
        }
    }

    fn assert_tags_and_names<V: GenericValue>(
        value: &V,
        operation_names: &[&str],
        kind_names: &[&str],
    ) {
        let diagnostics = value
            .field("diagnostics")
            .and_then(GenericValue::elements)
            .unwrap();
        let actual_operations: Vec<_> = diagnostics
            .iter()
            .map(|diagnostic| diagnostic.field("operation").unwrap().scalar().unwrap())
            .collect();
        let actual_kinds: Vec<_> = diagnostics
            .iter()
            .map(|diagnostic| diagnostic.field("kind").unwrap().scalar().unwrap())
            .collect();
        assert_eq!(actual_operations, operation_names);
        assert_eq!(actual_kinds, kind_names);

        let root = value.field("root").unwrap();
        assert_eq!(root.field("type").unwrap().scalar(), Some("directory"));
        let children = root
            .field("children")
            .and_then(GenericValue::elements)
            .unwrap();
        assert_eq!(children[0].field("type").unwrap().scalar(), Some("file"));
        assert_eq!(
            children[1].field("type").unwrap().scalar(),
            Some("directory")
        );
    }

    fn all_formats(document: &StructuredDocument) -> [String; 3] {
        [
            serialize_json(document).unwrap(),
            serialize_yaml(document).unwrap(),
            serialize_toml(document).unwrap(),
        ]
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

    fn contains_name(node: &StructuredNode, needle: &str) -> bool {
        match node {
            StructuredNode::Directory { name, children, .. } => {
                name == needle || children.iter().any(|child| contains_name(child, needle))
            }
            StructuredNode::File { name, .. } => name == needle,
        }
    }

    #[derive(Clone, Copy)]
    enum NumericField {
        SummaryDirectories,
        SummaryFiles,
        SummaryElapsed,
        RootDiskUsage,
        NestedFileSize,
        NestedDirectoryDiskUsage,
    }

    impl NumericField {
        fn path(self) -> &'static str {
            match self {
                Self::SummaryDirectories => "summary.directories",
                Self::SummaryFiles => "summary.files",
                Self::SummaryElapsed => "summary.elapsed_ms",
                Self::RootDiskUsage => "root.disk_usage",
                Self::NestedFileSize => "root.children[0].children[0].size",
                Self::NestedDirectoryDiskUsage => "root.children[1].children[0].disk_usage",
            }
        }
    }

    fn numeric_document() -> StructuredDocument {
        StructuredDocument {
            schema: SCHEMA_VERSION.to_string(),
            complete: true,
            diagnostics: Vec::new(),
            summary: Some(StructuredSummary {
                directories: 1,
                files: Some(1),
                elapsed_ms: 1,
            }),
            root: StructuredNode::Directory {
                name: "root".to_string(),
                path: None,
                modified: None,
                disk_usage: Some(1),
                children: vec![
                    StructuredNode::Directory {
                        name: "files".to_string(),
                        path: None,
                        modified: None,
                        disk_usage: Some(1),
                        children: vec![StructuredNode::File {
                            name: "data.bin".to_string(),
                            path: None,
                            modified: None,
                            size: Some(1),
                        }],
                    },
                    StructuredNode::Directory {
                        name: "directories".to_string(),
                        path: None,
                        modified: None,
                        disk_usage: Some(1),
                        children: vec![StructuredNode::Directory {
                            name: "nested".to_string(),
                            path: None,
                            modified: None,
                            disk_usage: Some(1),
                            children: Vec::new(),
                        }],
                    },
                ],
            },
        }
    }

    fn set_numeric(document: &mut StructuredDocument, field: NumericField, value: u64) {
        match field {
            NumericField::SummaryDirectories => {
                document.summary.as_mut().unwrap().directories = value;
            }
            NumericField::SummaryFiles => {
                document.summary.as_mut().unwrap().files = Some(value);
            }
            NumericField::SummaryElapsed => {
                document.summary.as_mut().unwrap().elapsed_ms = value;
            }
            NumericField::RootDiskUsage => {
                let StructuredNode::Directory { disk_usage, .. } = &mut document.root else {
                    panic!("numeric root must be a directory");
                };
                *disk_usage = Some(value);
            }
            NumericField::NestedFileSize => {
                let StructuredNode::Directory { children, .. } = &mut document.root else {
                    panic!("numeric root must be a directory");
                };
                let StructuredNode::Directory {
                    children: file_children,
                    ..
                } = &mut children[0]
                else {
                    panic!("first child must be a directory");
                };
                let StructuredNode::File { size, .. } = &mut file_children[0] else {
                    panic!("nested child must be a file");
                };
                *size = Some(value);
            }
            NumericField::NestedDirectoryDiskUsage => {
                let StructuredNode::Directory { children, .. } = &mut document.root else {
                    panic!("numeric root must be a directory");
                };
                let StructuredNode::Directory {
                    children: directory_children,
                    ..
                } = &mut children[1]
                else {
                    panic!("second child must be a directory");
                };
                let StructuredNode::Directory { disk_usage, .. } = &mut directory_children[0]
                else {
                    panic!("nested child must be a directory");
                };
                *disk_usage = Some(value);
            }
        }
    }

    fn assert_toml_range_error(result: Result<String, OutputError>, field_path: &str, value: u64) {
        let expected_reason =
            format!("integer out of TOML range at {field_path}: {value} exceeds i64::MAX");
        match result {
            Err(OutputError::SerializationFailed { format, reason }) => {
                assert_eq!(format, "TOML");
                assert_eq!(reason, expected_reason);
            }
            other => panic!("expected exact TOML range error, got {other:?}"),
        }
    }

    #[test]
    fn recursive_v2_round_trips_in_json_yaml_and_toml() {
        let document = full_document();
        let (json, json_document) = round_trip_json(&document);
        let (yaml, yaml_document) = round_trip_yaml(&document);
        let (toml, toml_document) = round_trip_toml(&document);

        assert_eq!(json_document, document);
        assert_eq!(yaml_document, document);
        assert_eq!(toml_document, document);
        assert_eq!(json_document, yaml_document);
        assert_eq!(yaml_document, toml_document);
        ensure_one_final_newline(&json);
        ensure_one_final_newline(&yaml);
        ensure_one_final_newline(&toml);
    }

    #[test]
    fn recursive_v2_omits_none_fields_in_every_format() {
        for includes_summary in [true, false] {
            let document = omission_document(includes_summary);
            let json = serialize_json(&document).unwrap();
            let yaml = serialize_yaml(&document).unwrap();
            let toml = serialize_toml(&document).unwrap();
            let json_value: serde_json::Value = serde_json::from_str(&json).unwrap();
            let yaml_value: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
            let toml_value: toml::Value = toml::from_str(&toml).unwrap();

            assert_omission_shape(&json_value, includes_summary);
            assert_omission_shape(&yaml_value, includes_summary);
            assert_omission_shape(&toml_value, includes_summary);
        }
    }

    #[test]
    fn recursive_v2_tags_names_and_children_order_are_exact() {
        let operations = [
            DiagnosticOperation::ReadDirectory,
            DiagnosticOperation::ReadEntry,
            DiagnosticOperation::Metadata,
            DiagnosticOperation::GitignoreRead,
            DiagnosticOperation::GitignoreParse,
            DiagnosticOperation::GitignoreBuild,
        ];
        let kinds = [
            DiagnosticKind::PermissionDenied,
            DiagnosticKind::NotFound,
            DiagnosticKind::InvalidData,
            DiagnosticKind::Io,
        ];
        let operation_names = [
            "read_directory",
            "read_entry",
            "metadata",
            "gitignore_read",
            "gitignore_parse",
            "gitignore_build",
        ];
        let kind_names = [
            "permission_denied",
            "not_found",
            "invalid_data",
            "io",
            "permission_denied",
            "not_found",
        ];
        let mut document = full_document();
        document.diagnostics = operations
            .into_iter()
            .enumerate()
            .map(|(index, operation)| DiagnosticRecord {
                path: format!(r"C:\root\{index}"),
                operation,
                kind: kinds[index % kinds.len()].clone(),
                message: format!("failure {index}"),
                os_code: None,
            })
            .collect();

        let StructuredNode::Directory { children, .. } = &document.root else {
            panic!("fixture root must be a directory");
        };
        assert!(matches!(children[0], StructuredNode::File { .. }));
        assert!(matches!(children[1], StructuredNode::Directory { .. }));

        let [json, yaml, toml] = all_formats(&document);
        for serialized in [&json, &yaml, &toml] {
            assert!(!serialized.contains("\"dir\""));
            assert!(!serialized.contains("type: dir\n"));
            assert!(!serialized.contains("type = \"dir\""));
        }

        let legacy_json = json.replacen("\"type\": \"directory\"", "\"type\": \"dir\"", 1);
        let legacy_yaml = yaml.replacen("type: directory", "type: dir", 1);
        let legacy_toml = toml.replacen("type = \"directory\"", "type = \"dir\"", 1);
        assert_ne!(legacy_json, json);
        assert_ne!(legacy_yaml, yaml);
        assert_ne!(legacy_toml, toml);
        assert!(serde_json::from_str::<StructuredDocument>(&legacy_json).is_err());
        assert!(serde_yaml::from_str::<StructuredDocument>(&legacy_yaml).is_err());
        assert!(toml::from_str::<StructuredDocument>(&legacy_toml).is_err());

        let json_value: serde_json::Value = serde_json::from_str(&json).unwrap();
        let yaml_value: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
        let toml_value: toml::Value = toml::from_str(&toml).unwrap();
        assert_tags_and_names(&json_value, &operation_names, &kind_names);
        assert_tags_and_names(&yaml_value, &operation_names, &kind_names);
        assert_tags_and_names(&toml_value, &operation_names, &kind_names);

        let mut reversed = document.clone();
        let StructuredNode::Directory { children, .. } = &mut reversed.root else {
            panic!("fixture root must be a directory");
        };
        children.reverse();
        for (serialized, expected) in [
            round_trip_json(&document).1,
            round_trip_yaml(&document).1,
            round_trip_toml(&document).1,
        ]
        .into_iter()
        .zip(std::iter::repeat(&document))
        {
            assert_eq!(&serialized, expected);
        }
        for round_tripped in [
            round_trip_json(&reversed).1,
            round_trip_yaml(&reversed).1,
            round_trip_toml(&reversed).1,
        ] {
            assert_eq!(round_tripped, reversed);
            assert_ne!(round_tripped, document);
        }
    }

    #[test]
    fn recursive_v2_serializers_preserve_the_supplied_visible_boundary() {
        let mut document = StructuredDocument {
            schema: SCHEMA_VERSION.to_string(),
            complete: true,
            diagnostics: Vec::new(),
            summary: None,
            root: StructuredNode::Directory {
                name: "root".to_string(),
                path: None,
                modified: None,
                disk_usage: None,
                children: vec![
                    StructuredNode::File {
                        name: "boundary.txt".to_string(),
                        path: None,
                        modified: None,
                        size: None,
                    },
                    StructuredNode::Directory {
                        name: "boundary-dir".to_string(),
                        path: None,
                        modified: None,
                        disk_usage: None,
                        children: Vec::new(),
                    },
                ],
            },
        };

        for round_tripped in [
            round_trip_json(&document).1,
            round_trip_yaml(&document).1,
            round_trip_toml(&document).1,
        ] {
            assert_eq!(round_tripped, document);
            assert!(!contains_name(&round_tripped.root, "deeper-sentinel"));
            let mut names = Vec::new();
            collect_names(&round_tripped.root, &mut names);
            assert_eq!(names, ["root", "boundary.txt", "boundary-dir"]);
        }

        let StructuredNode::Directory { children, .. } = &mut document.root else {
            panic!("fixture root must be a directory");
        };
        let StructuredNode::Directory {
            children: boundary_children,
            ..
        } = &mut children[1]
        else {
            panic!("boundary child must be a directory");
        };
        boundary_children.push(StructuredNode::File {
            name: "deeper-sentinel".to_string(),
            path: None,
            modified: None,
            size: None,
        });

        for round_tripped in [
            round_trip_json(&document).1,
            round_trip_yaml(&document).1,
            round_trip_toml(&document).1,
        ] {
            assert_eq!(round_tripped, document);
            assert!(contains_name(&round_tripped.root, "deeper-sentinel"));
        }
    }

    #[test]
    fn recursive_v2_numeric_boundaries_are_explicit() {
        let fields = [
            NumericField::SummaryDirectories,
            NumericField::SummaryFiles,
            NumericField::SummaryElapsed,
            NumericField::RootDiskUsage,
            NumericField::NestedFileSize,
            NumericField::NestedDirectoryDiskUsage,
        ];

        for field in fields {
            let mut document = numeric_document();
            set_numeric(&mut document, field, u64::MAX);
            assert_eq!(round_trip_json(&document).1, document);
            assert_eq!(round_trip_yaml(&document).1, document);

            let mut document = numeric_document();
            set_numeric(&mut document, field, i64::MAX as u64);
            assert_eq!(round_trip_toml(&document).1, document);

            let overflow = i64::MAX as u64 + 1;
            let mut document = numeric_document();
            set_numeric(&mut document, field, overflow);
            assert_toml_range_error(serialize_toml(&document), field.path(), overflow);
        }
    }

    #[test]
    fn recursive_v2_toml_multiple_overflows_select_first_exactly() {
        let overflow = i64::MAX as u64 + 1;

        let mut summary_directories_first = numeric_document();
        for field in [
            NumericField::SummaryDirectories,
            NumericField::SummaryFiles,
            NumericField::SummaryElapsed,
            NumericField::RootDiskUsage,
            NumericField::NestedFileSize,
            NumericField::NestedDirectoryDiskUsage,
        ] {
            set_numeric(&mut summary_directories_first, field, overflow);
        }
        assert_toml_range_error(
            serialize_toml(&summary_directories_first),
            "summary.directories",
            overflow,
        );

        let mut summary_files_first = numeric_document();
        for field in [
            NumericField::SummaryFiles,
            NumericField::SummaryElapsed,
            NumericField::RootDiskUsage,
            NumericField::NestedFileSize,
        ] {
            set_numeric(&mut summary_files_first, field, overflow);
        }
        assert_toml_range_error(
            serialize_toml(&summary_files_first),
            "summary.files",
            overflow,
        );

        let elapsed_overflow = overflow + 1;
        let root_overflow = overflow + 2;
        let mut elapsed_before_root = numeric_document();
        set_numeric(
            &mut elapsed_before_root,
            NumericField::SummaryElapsed,
            elapsed_overflow,
        );
        set_numeric(
            &mut elapsed_before_root,
            NumericField::RootDiskUsage,
            root_overflow,
        );
        assert_toml_range_error(
            serialize_toml(&elapsed_before_root),
            "summary.elapsed_ms",
            elapsed_overflow,
        );

        let mut absent_files_elapsed_before_root = elapsed_before_root.clone();
        absent_files_elapsed_before_root
            .summary
            .as_mut()
            .unwrap()
            .files = None;
        assert_toml_range_error(
            serialize_toml(&absent_files_elapsed_before_root),
            "summary.elapsed_ms",
            elapsed_overflow,
        );

        let mut directory_before_child = numeric_document();
        let StructuredNode::Directory { children, .. } = &mut directory_before_child.root else {
            panic!("fixture root must be a directory");
        };
        let StructuredNode::Directory {
            disk_usage,
            children: nested_children,
            ..
        } = &mut children[0]
        else {
            panic!("first child must be a directory");
        };
        *disk_usage = Some(overflow);
        let StructuredNode::File { size, .. } = &mut nested_children[0] else {
            panic!("nested child must be a file");
        };
        *size = Some(overflow);
        assert_toml_range_error(
            serialize_toml(&directory_before_child),
            "root.children[0].disk_usage",
            overflow,
        );

        let mut earlier_child_first = numeric_document();
        set_numeric(
            &mut earlier_child_first,
            NumericField::NestedFileSize,
            overflow,
        );
        set_numeric(
            &mut earlier_child_first,
            NumericField::NestedDirectoryDiskUsage,
            overflow,
        );
        assert_toml_range_error(
            serialize_toml(&earlier_child_first),
            "root.children[0].children[0].size",
            overflow,
        );

        let mut nested_directory_before_file = numeric_document();
        let StructuredNode::Directory { children, .. } = &mut nested_directory_before_file.root
        else {
            panic!("fixture root must be a directory");
        };
        let StructuredNode::Directory {
            children: directory_children,
            ..
        } = &mut children[1]
        else {
            panic!("second child must be a directory");
        };
        let StructuredNode::Directory {
            disk_usage,
            children: nested_children,
            ..
        } = &mut directory_children[0]
        else {
            panic!("nested child must be a directory");
        };
        *disk_usage = Some(overflow);
        nested_children.push(StructuredNode::File {
            name: "overflow.bin".to_string(),
            path: None,
            modified: None,
            size: Some(overflow),
        });
        assert_toml_range_error(
            serialize_toml(&nested_directory_before_file),
            "root.children[1].children[0].disk_usage",
            overflow,
        );

        let absent_earlier_optional = StructuredDocument {
            schema: SCHEMA_VERSION.to_string(),
            complete: true,
            diagnostics: Vec::new(),
            summary: None,
            root: StructuredNode::Directory {
                name: "root".to_string(),
                path: None,
                modified: None,
                disk_usage: None,
                children: vec![
                    StructuredNode::File {
                        name: "absent.bin".to_string(),
                        path: None,
                        modified: None,
                        size: None,
                    },
                    StructuredNode::File {
                        name: "overflow.bin".to_string(),
                        path: None,
                        modified: None,
                        size: Some(root_overflow),
                    },
                ],
            },
        };
        assert_toml_range_error(
            serialize_toml(&absent_earlier_optional),
            "root.children[1].size",
            root_overflow,
        );
    }

    fn assert_golden_rejects(expected: &str, mutation: &str) {
        assert_ne!(expected.as_bytes(), mutation.as_bytes());
    }

    #[test]
    fn recursive_v2_inline_goldens_reject_semantic_mutations() {
        let full = golden_full_document();
        let omission = omission_document(false);
        let actual_full = [
            serialize_json(&full).unwrap(),
            serialize_yaml(&full).unwrap(),
            serialize_toml(&full).unwrap(),
        ];
        let actual_omission = [
            serialize_json(&omission).unwrap(),
            serialize_yaml(&omission).unwrap(),
            serialize_toml(&omission).unwrap(),
        ];
        let full_goldens = [JSON_FULL_GOLDEN, YAML_FULL_GOLDEN, TOML_FULL_GOLDEN];
        let omission_goldens = [
            JSON_OMISSION_GOLDEN,
            YAML_OMISSION_GOLDEN,
            TOML_OMISSION_GOLDEN,
        ];

        for ((actual, expected), (omitted_actual, omitted_expected)) in actual_full
            .iter()
            .zip(full_goldens)
            .zip(actual_omission.iter().zip(omission_goldens))
        {
            assert_eq!(actual.as_bytes(), expected.as_bytes());
            assert_eq!(omitted_actual.as_bytes(), omitted_expected.as_bytes());
        }

        let mut mutation = full.clone();
        mutation.schema = "treepp.pretty.v1".to_string();
        assert_golden_rejects(JSON_FULL_GOLDEN, &serialize_json(&mutation).unwrap());

        assert_golden_rejects(
            JSON_FULL_GOLDEN,
            &JSON_FULL_GOLDEN.replacen("\"directory\"", "\"dir\"", 1),
        );
        assert_golden_rejects(
            JSON_FULL_GOLDEN,
            &JSON_FULL_GOLDEN.replacen("gitignore_parse", "gitignore-parse", 1),
        );

        let mut mutation = full.clone();
        let StructuredNode::Directory { children, .. } = &mut mutation.root else {
            panic!("golden root must be a directory");
        };
        children.swap(0, 1);
        assert_golden_rejects(JSON_FULL_GOLDEN, &serialize_json(&mutation).unwrap());

        assert_golden_rejects(
            JSON_OMISSION_GOLDEN,
            &JSON_OMISSION_GOLDEN.replacen("        \"children\": []\n", "", 1),
        );
        assert_golden_rejects(
            JSON_OMISSION_GOLDEN,
            &JSON_OMISSION_GOLDEN.replacen(
                "    \"name\": \"root\",\n",
                "    \"name\": \"root\",\n    \"disk_usage\": 0,\n",
                1,
            ),
        );
        assert_golden_rejects(
            JSON_FULL_GOLDEN,
            &JSON_FULL_GOLDEN.replacen("\"size\": 7", "\"size\": \"7\"", 1),
        );
        assert_golden_rejects(
            JSON_FULL_GOLDEN,
            &JSON_FULL_GOLDEN.replacen("\"disk_usage\": 6", "\"disk_usage\": 8", 1),
        );
        assert_golden_rejects(
            JSON_FULL_GOLDEN,
            JSON_FULL_GOLDEN.strip_suffix('\n').unwrap(),
        );
        assert_golden_rejects(JSON_FULL_GOLDEN, &format!("{JSON_FULL_GOLDEN}\n"));

        let trailing_content = StructuredDocument {
            schema: SCHEMA_VERSION.to_string(),
            complete: true,
            diagnostics: Vec::new(),
            summary: None,
            root: StructuredNode::Directory {
                name: "root".to_string(),
                path: None,
                modified: None,
                disk_usage: None,
                children: vec![StructuredNode::File {
                    name: "line\n\n".to_string(),
                    path: None,
                    modified: None,
                    size: None,
                }],
            },
        };
        let yaml = serialize_yaml(&trailing_content).unwrap();
        assert_eq!(yaml.as_bytes(), YAML_TRAILING_CONTENT_GOLDEN.as_bytes());
        assert_eq!(yaml.len(), 145);
        assert!(yaml.ends_with("\n\n"));
        assert!(!yaml.ends_with("\n\n\n"));
        assert!(yaml.contains("name: |+"));
        let round_tripped: StructuredDocument = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(round_tripped, trailing_content);
        let StructuredNode::Directory { children, .. } = round_tripped.root else {
            panic!("round-tripped root must be a directory");
        };
        let StructuredNode::File { name, .. } = &children[0] else {
            panic!("round-tripped child must be a file");
        };
        assert_eq!(name.as_bytes(), b"line\n\n");
    }
}
