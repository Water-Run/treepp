//! Conversion from scanner outcomes to recursive structured documents.

use chrono::{DateTime, SecondsFormat, Utc};

use crate::config::{Config, PathMode};
use crate::error::OutputError;
use crate::scan::{
    DiagnosticKind as ScanDiagnosticKind, DiagnosticOperation as ScanDiagnosticOperation,
    EntryKind, ScanOutcome, TreeNode,
};

use super::{
    DiagnosticKind as StructuredDiagnosticKind,
    DiagnosticOperation as StructuredDiagnosticOperation, DiagnosticRecord, SCHEMA_VERSION,
    StructuredDocument, StructuredNode, StructuredSummary,
};

/// Builds the recursive structured-output document for a completed scan.
pub fn build_document(
    outcome: &ScanOutcome<TreeNode>,
    config: &Config,
) -> Result<StructuredDocument, OutputError> {
    if outcome.value.kind != EntryKind::Directory {
        return Err(OutputError::StructuredRootNotDirectory {
            path: outcome.value.path.clone(),
        });
    }

    let root = convert_node(&outcome.value, config, true)?;
    let diagnostics = outcome
        .diagnostics
        .iter()
        .map(convert_diagnostic)
        .collect::<Result<Vec<_>, _>>()?;
    let summary = if config.render.show_report {
        let milliseconds = outcome.duration.as_millis();
        let elapsed_ms = u64::try_from(milliseconds)
            .map_err(|_| OutputError::StructuredDurationOverflow { milliseconds })?;
        Some(StructuredSummary {
            directories: outcome.visible_stats.directories,
            files: config
                .scan
                .show_files
                .then_some(outcome.visible_stats.files),
            elapsed_ms,
        })
    } else {
        None
    };
    let schema = SCHEMA_VERSION.to_owned();
    let complete = outcome.complete;

    Ok(StructuredDocument {
        schema,
        complete,
        diagnostics,
        summary,
        root,
    })
}

fn convert_node(
    node: &TreeNode,
    config: &Config,
    is_root: bool,
) -> Result<StructuredNode, OutputError> {
    let path_text = node
        .path
        .to_str()
        .ok_or_else(|| OutputError::non_unicode_path(&node.path))?
        .to_owned();
    let name = match node.path.file_name() {
        Some(raw_name) => raw_name
            .to_str()
            .ok_or_else(|| OutputError::non_unicode_path(&node.path))?
            .to_owned(),
        None => path_text.clone(),
    };
    let path = if is_root || config.render.path_mode == PathMode::Full {
        Some(path_text)
    } else {
        None
    };
    let modified = if config.render.show_date {
        node.metadata.modified.as_ref().map(|system_time| {
            DateTime::<Utc>::from(*system_time).to_rfc3339_opts(SecondsFormat::Millis, true)
        })
    } else {
        None
    };

    match node.kind {
        EntryKind::File => {
            if !node.children.is_empty() {
                return Err(OutputError::StructuredFileHasChildren {
                    path: node.path.clone(),
                });
            }
            let size = (config.render.show_size || config.render.human_readable)
                .then_some(node.metadata.size);
            Ok(StructuredNode::File {
                name,
                path,
                modified,
                size,
            })
        }
        EntryKind::Directory => {
            let children = node
                .children
                .iter()
                .map(|child| convert_node(child, config, false))
                .collect::<Result<Vec<_>, _>>()?;
            let disk_usage = config
                .render
                .show_disk_usage
                .then_some(node.disk_usage)
                .flatten();
            Ok(StructuredNode::Directory {
                name,
                path,
                modified,
                disk_usage,
                children,
            })
        }
    }
}

fn convert_diagnostic(
    diagnostic: &crate::scan::Diagnostic,
) -> Result<DiagnosticRecord, OutputError> {
    let path = diagnostic
        .path
        .to_str()
        .ok_or_else(|| OutputError::non_unicode_path(&diagnostic.path))?
        .to_owned();
    let operation = match diagnostic.operation {
        ScanDiagnosticOperation::ReadDirectory => StructuredDiagnosticOperation::ReadDirectory,
        ScanDiagnosticOperation::ReadEntry => StructuredDiagnosticOperation::ReadEntry,
        ScanDiagnosticOperation::Metadata => StructuredDiagnosticOperation::Metadata,
        ScanDiagnosticOperation::GitignoreRead => StructuredDiagnosticOperation::GitignoreRead,
        ScanDiagnosticOperation::GitignoreParse => StructuredDiagnosticOperation::GitignoreParse,
        ScanDiagnosticOperation::GitignoreBuild => StructuredDiagnosticOperation::GitignoreBuild,
    };
    let kind = match diagnostic.kind {
        ScanDiagnosticKind::PermissionDenied => StructuredDiagnosticKind::PermissionDenied,
        ScanDiagnosticKind::NotFound => StructuredDiagnosticKind::NotFound,
        ScanDiagnosticKind::InvalidData => StructuredDiagnosticKind::InvalidData,
        ScanDiagnosticKind::Io => StructuredDiagnosticKind::Io,
    };
    let message = diagnostic.message.clone();
    let os_code = diagnostic.os_code;

    Ok(DiagnosticRecord {
        path,
        operation,
        kind,
        message,
        os_code,
    })
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::PathBuf;
    use std::time::{Duration, SystemTime};

    use chrono::{DateTime, Utc};

    use super::super::schema::{serialize_json, serialize_toml, serialize_yaml};
    use super::super::{
        DiagnosticKind, DiagnosticOperation, DiagnosticRecord, SCHEMA_VERSION, StructuredDocument,
        StructuredNode, StructuredSummary,
    };
    use super::build_document;
    use crate::config::{Config, PathMode};
    use crate::error::OutputError;
    use crate::scan::{
        Diagnostic as ScanDiagnostic, DiagnosticKind as ScanDiagnosticKind,
        DiagnosticOperation as ScanDiagnosticOperation, EntryKind, EntryMetadata, ScanOutcome,
        TreeNode, VisibleStats,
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

    fn fixed_time(milliseconds: u32) -> SystemTime {
        let timestamp = format!("2026-07-18T10:20:30.{milliseconds:03}Z");
        let parsed = DateTime::parse_from_rfc3339(&timestamp)
            .expect("fixed test timestamp is valid")
            .with_timezone(&Utc);
        SystemTime::from(parsed)
    }

    fn metadata(size: u64, modified_ms: Option<u32>, created_index: u32) -> EntryMetadata {
        EntryMetadata {
            size,
            modified: modified_ms.map(fixed_time),
            created: Some(fixed_time(700 + created_index)),
        }
    }

    fn file(path: &str, size: u64, modified_ms: Option<u32>, created_index: u32) -> TreeNode {
        TreeNode::new(
            PathBuf::from(path),
            EntryKind::File,
            metadata(size, modified_ms, created_index),
        )
    }

    fn directory(
        path: &str,
        modified_ms: Option<u32>,
        created_index: u32,
        disk_usage: u64,
        children: Vec<TreeNode>,
    ) -> TreeNode {
        let mut node = TreeNode::with_children(
            PathBuf::from(path),
            EntryKind::Directory,
            metadata(0, modified_ms, created_index),
            children,
        );
        node.disk_usage = Some(disk_usage);
        node
    }

    fn normal_tree() -> TreeNode {
        directory(
            ROOT,
            Some(123),
            1,
            1_500,
            vec![
                file(r"D:\fixture\root\root.txt", 100, Some(124), 2),
                file(r"D:\fixture\root\z.bin", 200, None, 3),
                directory(
                    r"D:\fixture\root\alpha",
                    Some(125),
                    4,
                    700,
                    vec![
                        file(r"D:\fixture\root\alpha\nested.rs", 300, Some(126), 5),
                        directory(r"D:\fixture\root\alpha\empty", None, 6, 0, Vec::new()),
                        directory(
                            r"D:\fixture\root\alpha\grand",
                            Some(127),
                            7,
                            400,
                            vec![file(
                                r"D:\fixture\root\alpha\grand\deep.log",
                                400,
                                Some(128),
                                8,
                            )],
                        ),
                    ],
                ),
                directory(
                    r"D:\fixture\root\omega",
                    Some(129),
                    9,
                    500,
                    vec![file(r"D:\fixture\root\omega\only.dat", 500, Some(130), 10)],
                ),
            ],
        )
    }

    fn outcome_with(
        value: TreeNode,
        visible_stats: VisibleStats,
        diagnostics: Vec<ScanDiagnostic>,
        complete: bool,
        duration: Duration,
    ) -> ScanOutcome<TreeNode> {
        ScanOutcome {
            value,
            visible_stats,
            diagnostics,
            complete,
            duration,
        }
    }

    fn clean_outcome() -> ScanOutcome<TreeNode> {
        outcome_with(
            normal_tree(),
            VisibleStats {
                directories: 4,
                files: 5,
            },
            Vec::new(),
            true,
            Duration::from_micros(7_999),
        )
    }

    fn diagnostic(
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

    fn warn_outcome() -> ScanOutcome<TreeNode> {
        outcome_with(
            normal_tree(),
            VisibleStats {
                directories: 4,
                files: 5,
            },
            vec![
                diagnostic(
                    r"D:\fixture\root\alpha\gone.txt",
                    ScanDiagnosticOperation::Metadata,
                    ScanDiagnosticKind::NotFound,
                    "entry vanished",
                    Some(2),
                ),
                diagnostic(
                    r"D:\fixture\root\omega\.gitignore",
                    ScanDiagnosticOperation::GitignoreParse,
                    ScanDiagnosticKind::InvalidData,
                    "line 2: invalid pattern",
                    None,
                ),
            ],
            false,
            Duration::from_micros(7_999),
        )
    }

    fn six_diagnostic_outcome() -> ScanOutcome<TreeNode> {
        outcome_with(
            normal_tree(),
            VisibleStats {
                directories: 4,
                files: 5,
            },
            vec![
                diagnostic(
                    r"D:\fixture\root\omega\.gitignore",
                    ScanDiagnosticOperation::GitignoreBuild,
                    ScanDiagnosticKind::Io,
                    "builder failed",
                    None,
                ),
                diagnostic(
                    r"D:\fixture\root\zeta",
                    ScanDiagnosticOperation::ReadDirectory,
                    ScanDiagnosticKind::PermissionDenied,
                    "directory denied",
                    Some(5),
                ),
                diagnostic(
                    r"D:\fixture\root\alpha\gone.txt",
                    ScanDiagnosticOperation::Metadata,
                    ScanDiagnosticKind::NotFound,
                    "entry vanished",
                    Some(2),
                ),
                diagnostic(
                    ROOT,
                    ScanDiagnosticOperation::ReadEntry,
                    ScanDiagnosticKind::Io,
                    "iterator failed",
                    Some(123),
                ),
                diagnostic(
                    r"D:\fixture\root\beta\.gitignore",
                    ScanDiagnosticOperation::GitignoreParse,
                    ScanDiagnosticKind::InvalidData,
                    "line 2: invalid pattern",
                    None,
                ),
                diagnostic(
                    r"D:\fixture\root\gamma\.gitignore",
                    ScanDiagnosticOperation::GitignoreRead,
                    ScanDiagnosticKind::PermissionDenied,
                    "cannot read ignore",
                    Some(13),
                ),
            ],
            true,
            Duration::from_micros(7_999),
        )
    }

    fn expected_six_diagnostics() -> Vec<DiagnosticRecord> {
        vec![
            DiagnosticRecord {
                path: r"D:\fixture\root\omega\.gitignore".to_owned(),
                operation: DiagnosticOperation::GitignoreBuild,
                kind: DiagnosticKind::Io,
                message: "builder failed".to_owned(),
                os_code: None,
            },
            DiagnosticRecord {
                path: r"D:\fixture\root\zeta".to_owned(),
                operation: DiagnosticOperation::ReadDirectory,
                kind: DiagnosticKind::PermissionDenied,
                message: "directory denied".to_owned(),
                os_code: Some(5),
            },
            DiagnosticRecord {
                path: r"D:\fixture\root\alpha\gone.txt".to_owned(),
                operation: DiagnosticOperation::Metadata,
                kind: DiagnosticKind::NotFound,
                message: "entry vanished".to_owned(),
                os_code: Some(2),
            },
            DiagnosticRecord {
                path: ROOT.to_owned(),
                operation: DiagnosticOperation::ReadEntry,
                kind: DiagnosticKind::Io,
                message: "iterator failed".to_owned(),
                os_code: Some(123),
            },
            DiagnosticRecord {
                path: r"D:\fixture\root\beta\.gitignore".to_owned(),
                operation: DiagnosticOperation::GitignoreParse,
                kind: DiagnosticKind::InvalidData,
                message: "line 2: invalid pattern".to_owned(),
                os_code: None,
            },
            DiagnosticRecord {
                path: r"D:\fixture\root\gamma\.gitignore".to_owned(),
                operation: DiagnosticOperation::GitignoreRead,
                kind: DiagnosticKind::PermissionDenied,
                message: "cannot read ignore".to_owned(),
                os_code: Some(13),
            },
        ]
    }

    fn reverse_outcome() -> ScanOutcome<TreeNode> {
        let mut tree = normal_tree();
        tree.children = vec![
            file(r"D:\fixture\root\z.bin", 200, None, 3),
            file(r"D:\fixture\root\root.txt", 100, Some(124), 2),
            directory(
                r"D:\fixture\root\omega",
                Some(129),
                9,
                500,
                vec![file(r"D:\fixture\root\omega\only.dat", 500, Some(130), 10)],
            ),
            directory(
                r"D:\fixture\root\alpha",
                Some(125),
                4,
                700,
                vec![
                    file(r"D:\fixture\root\alpha\nested.rs", 300, Some(126), 5),
                    directory(
                        r"D:\fixture\root\alpha\grand",
                        Some(127),
                        7,
                        400,
                        vec![file(
                            r"D:\fixture\root\alpha\grand\deep.log",
                            400,
                            Some(128),
                            8,
                        )],
                    ),
                    directory(r"D:\fixture\root\alpha\empty", None, 6, 0, Vec::new()),
                ],
            ),
        ];
        outcome_with(
            tree,
            VisibleStats {
                directories: 4,
                files: 5,
            },
            Vec::new(),
            true,
            Duration::from_micros(7_999),
        )
    }

    fn boundary_outcome() -> ScanOutcome<TreeNode> {
        let tree = directory(
            ROOT,
            Some(123),
            1,
            1_500,
            vec![
                file(r"D:\fixture\root\root.txt", 100, Some(124), 2),
                file(r"D:\fixture\root\z.bin", 200, None, 3),
                directory(r"D:\fixture\root\alpha", Some(125), 4, 700, Vec::new()),
                directory(r"D:\fixture\root\omega", Some(129), 9, 500, Vec::new()),
            ],
        );
        outcome_with(
            tree,
            VisibleStats {
                directories: 2,
                files: 2,
            },
            Vec::new(),
            true,
            Duration::from_micros(7_999),
        )
    }

    fn files_config() -> Config {
        let mut config = Config::default();
        config.scan.show_files = true;
        config
    }

    fn normalized_du_config() -> Config {
        let mut config = files_config();
        config.batch_mode = true;
        config.render.show_disk_usage = true;
        config
            .validate()
            .expect("the fixed disk-usage test config validates")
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

    fn expected_baseline_tree() -> StructuredNode {
        node_directory(
            "root",
            Some(ROOT),
            None,
            None,
            vec![
                node_file("root.txt", None, None, None),
                node_file("z.bin", None, None, None),
                node_directory(
                    "alpha",
                    None,
                    None,
                    None,
                    vec![
                        node_file("nested.rs", None, None, None),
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
                node_directory(
                    "omega",
                    None,
                    None,
                    None,
                    vec![node_file("only.dat", None, None, None)],
                ),
            ],
        )
    }

    fn expected_size_tree() -> StructuredNode {
        node_directory(
            "root",
            Some(ROOT),
            None,
            None,
            vec![
                node_file("root.txt", None, None, Some(100)),
                node_file("z.bin", None, None, Some(200)),
                node_directory(
                    "alpha",
                    None,
                    None,
                    None,
                    vec![
                        node_file("nested.rs", None, None, Some(300)),
                        node_directory("empty", None, None, None, Vec::new()),
                        node_directory(
                            "grand",
                            None,
                            None,
                            None,
                            vec![node_file("deep.log", None, None, Some(400))],
                        ),
                    ],
                ),
                node_directory(
                    "omega",
                    None,
                    None,
                    None,
                    vec![node_file("only.dat", None, None, Some(500))],
                ),
            ],
        )
    }

    fn expected_date_tree() -> StructuredNode {
        node_directory(
            "root",
            Some(ROOT),
            Some(ROOT_TIME),
            None,
            vec![
                node_file("root.txt", None, Some(ROOT_FILE_TIME), None),
                node_file("z.bin", None, None, None),
                node_directory(
                    "alpha",
                    None,
                    Some(ALPHA_TIME),
                    None,
                    vec![
                        node_file("nested.rs", None, Some(NESTED_TIME), None),
                        node_directory("empty", None, None, None, Vec::new()),
                        node_directory(
                            "grand",
                            None,
                            Some(GRAND_TIME),
                            None,
                            vec![node_file("deep.log", None, Some(DEEP_TIME), None)],
                        ),
                    ],
                ),
                node_directory(
                    "omega",
                    None,
                    Some(OMEGA_TIME),
                    None,
                    vec![node_file("only.dat", None, Some(ONLY_TIME), None)],
                ),
            ],
        )
    }

    fn expected_du_tree() -> StructuredNode {
        node_directory(
            "root",
            Some(ROOT),
            None,
            Some(1_500),
            vec![
                node_file("root.txt", None, None, Some(100)),
                node_file("z.bin", None, None, Some(200)),
                node_directory(
                    "alpha",
                    None,
                    None,
                    Some(700),
                    vec![
                        node_file("nested.rs", None, None, Some(300)),
                        node_directory("empty", None, None, Some(0), Vec::new()),
                        node_directory(
                            "grand",
                            None,
                            None,
                            Some(400),
                            vec![node_file("deep.log", None, None, Some(400))],
                        ),
                    ],
                ),
                node_directory(
                    "omega",
                    None,
                    None,
                    Some(500),
                    vec![node_file("only.dat", None, None, Some(500))],
                ),
            ],
        )
    }

    fn expected_collector_du_tree() -> StructuredNode {
        node_directory(
            "root",
            Some(ROOT),
            None,
            Some(1_500),
            vec![
                node_file("root.txt", None, None, None),
                node_file("z.bin", None, None, None),
                node_directory(
                    "alpha",
                    None,
                    None,
                    Some(700),
                    vec![
                        node_file("nested.rs", None, None, None),
                        node_directory("empty", None, None, Some(0), Vec::new()),
                        node_directory(
                            "grand",
                            None,
                            None,
                            Some(400),
                            vec![node_file("deep.log", None, None, None)],
                        ),
                    ],
                ),
                node_directory(
                    "omega",
                    None,
                    None,
                    Some(500),
                    vec![node_file("only.dat", None, None, None)],
                ),
            ],
        )
    }

    fn expected_full_path_tree() -> StructuredNode {
        node_directory(
            "root",
            Some(ROOT),
            None,
            None,
            vec![
                node_file("root.txt", Some(r"D:\fixture\root\root.txt"), None, None),
                node_file("z.bin", Some(r"D:\fixture\root\z.bin"), None, None),
                node_directory(
                    "alpha",
                    Some(r"D:\fixture\root\alpha"),
                    None,
                    None,
                    vec![
                        node_file(
                            "nested.rs",
                            Some(r"D:\fixture\root\alpha\nested.rs"),
                            None,
                            None,
                        ),
                        node_directory(
                            "empty",
                            Some(r"D:\fixture\root\alpha\empty"),
                            None,
                            None,
                            Vec::new(),
                        ),
                        node_directory(
                            "grand",
                            Some(r"D:\fixture\root\alpha\grand"),
                            None,
                            None,
                            vec![node_file(
                                "deep.log",
                                Some(r"D:\fixture\root\alpha\grand\deep.log"),
                                None,
                                None,
                            )],
                        ),
                    ],
                ),
                node_directory(
                    "omega",
                    Some(r"D:\fixture\root\omega"),
                    None,
                    None,
                    vec![node_file(
                        "only.dat",
                        Some(r"D:\fixture\root\omega\only.dat"),
                        None,
                        None,
                    )],
                ),
            ],
        )
    }

    fn expected_all_tree() -> StructuredNode {
        node_directory(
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
        )
    }

    fn document(
        root: StructuredNode,
        complete: bool,
        diagnostics: Vec<DiagnosticRecord>,
        summary: Option<StructuredSummary>,
    ) -> StructuredDocument {
        StructuredDocument {
            schema: SCHEMA_VERSION.to_owned(),
            complete,
            diagnostics,
            summary,
            root,
        }
    }

    fn require_document(
        result: Result<StructuredDocument, OutputError>,
        row: &str,
    ) -> StructuredDocument {
        assert!(
            result.is_ok(),
            "{row}: expected a structured document, got {result:?}"
        );
        match result {
            Ok(document) => document,
            Err(_) => unreachable!("the explicit result assertion above failed"),
        }
    }

    fn assert_document(
        outcome: &ScanOutcome<TreeNode>,
        config: &Config,
        expected: StructuredDocument,
        row: &str,
    ) {
        let actual = require_document(build_document(outcome, config), row);
        assert_eq!(actual, expected, "{row}");
    }

    #[test]
    fn file_metadata_is_preserved_at_every_depth() {
        let outcome = clean_outcome();

        let mut size_config = files_config();
        size_config.render.show_size = true;
        assert_document(
            &outcome,
            &size_config,
            document(expected_size_tree(), true, Vec::new(), None),
            "size-root-child-grandchild",
        );

        let mut human_config = files_config();
        human_config.render.human_readable = true;
        assert_document(
            &outcome,
            &human_config,
            document(expected_size_tree(), true, Vec::new(), None),
            "human-readable-remains-raw-u64",
        );

        let mut all_config = normalized_du_config();
        all_config.render.path_mode = PathMode::Full;
        all_config.render.show_date = true;
        all_config.render.show_report = true;
        assert_document(
            &outcome,
            &all_config,
            document(
                expected_all_tree(),
                true,
                Vec::new(),
                Some(StructuredSummary {
                    directories: 4,
                    files: Some(5),
                    elapsed_ms: 7,
                }),
            ),
            "all-file-metadata-at-every-depth",
        );
    }

    #[test]
    fn directory_metadata_disk_usage_and_paths_are_exact_at_every_depth() {
        let outcome = clean_outcome();
        let du_config = normalized_du_config();
        assert_document(
            &outcome,
            &du_config,
            document(expected_du_tree(), true, Vec::new(), None),
            "normalized-du-all-depths",
        );

        let mut full_path_config = files_config();
        full_path_config.render.path_mode = PathMode::Full;
        assert_document(
            &outcome,
            &full_path_config,
            document(expected_full_path_tree(), true, Vec::new(), None),
            "full-path-all-depths",
        );

        let mut collector_only = files_config();
        collector_only.render.show_disk_usage = true;
        collector_only.render.show_size = false;
        collector_only.render.human_readable = false;
        assert_document(
            &outcome,
            &collector_only,
            document(expected_collector_du_tree(), true, Vec::new(), None),
            "collector-only-du-does-not-infer-file-size",
        );
    }

    #[test]
    fn conversion_preserves_scanner_order_and_reverse_without_sorting() {
        let outcome = clean_outcome();
        let mut reverse_flag_only = files_config();
        reverse_flag_only.render.reverse_sort = true;
        assert_document(
            &outcome,
            &reverse_flag_only,
            document(expected_baseline_tree(), true, Vec::new(), None),
            "reverse-flag-does-not-resort-normal-scanner-tree",
        );

        let expected_reverse = node_directory(
            "root",
            Some(ROOT),
            None,
            None,
            vec![
                node_file("z.bin", None, None, None),
                node_file("root.txt", None, None, None),
                node_directory(
                    "omega",
                    None,
                    None,
                    None,
                    vec![node_file("only.dat", None, None, None)],
                ),
                node_directory(
                    "alpha",
                    None,
                    None,
                    None,
                    vec![
                        node_file("nested.rs", None, None, None),
                        node_directory(
                            "grand",
                            None,
                            None,
                            None,
                            vec![node_file("deep.log", None, None, None)],
                        ),
                        node_directory("empty", None, None, None, Vec::new()),
                    ],
                ),
            ],
        );
        assert_document(
            &reverse_outcome(),
            &files_config(),
            document(expected_reverse, true, Vec::new(), None),
            "scanner-provided-reverse-order",
        );
    }

    #[test]
    fn conversion_preserves_visible_boundary_without_depth_logic() {
        let outcome = boundary_outcome();
        let mut config = normalized_du_config();
        config.scan.max_depth = Some(1);
        config.render.show_report = true;

        let expected = node_directory(
            "root",
            Some(ROOT),
            None,
            Some(1_500),
            vec![
                node_file("root.txt", None, None, Some(100)),
                node_file("z.bin", None, None, Some(200)),
                node_directory("alpha", None, None, Some(700), Vec::new()),
                node_directory("omega", None, None, Some(500), Vec::new()),
            ],
        );
        assert_document(
            &outcome,
            &config,
            document(
                expected,
                true,
                Vec::new(),
                Some(StructuredSummary {
                    directories: 2,
                    files: Some(2),
                    elapsed_ms: 7,
                }),
            ),
            "level-one-boundary-is-scanner-owned",
        );
    }

    #[test]
    fn conversion_option_omission_matrix_is_exact() {
        let outcome = clean_outcome();
        let baseline = require_document(
            build_document(&outcome, &files_config()),
            "baseline-option-omission",
        );
        assert_eq!(
            baseline,
            document(expected_baseline_tree(), true, Vec::new(), None),
            "baseline-option-omission"
        );

        let mut human_readable = files_config();
        human_readable.render.human_readable = true;
        assert_document(
            &outcome,
            &human_readable,
            document(expected_size_tree(), true, Vec::new(), None),
            "human-readable-alone-enables-raw-size",
        );

        let mut collector_only = files_config();
        collector_only.render.show_disk_usage = true;
        collector_only.render.show_size = false;
        collector_only.render.human_readable = false;
        assert_document(
            &outcome,
            &collector_only,
            document(expected_collector_du_tree(), true, Vec::new(), None),
            "collector-only-du-does-not-imply-file-size",
        );

        let json = serialize_json(&baseline).expect("baseline JSON serializes");
        let json_value: serde_json::Value =
            serde_json::from_str(&json).expect("baseline JSON parses");
        let json_root = json_value
            .get("root")
            .and_then(serde_json::Value::as_object)
            .expect("baseline JSON root is an object");
        assert_eq!(
            json_root
                .keys()
                .cloned()
                .collect::<std::collections::BTreeSet<_>>(),
            ["children", "name", "path", "type"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            "baseline-json-root-fields"
        );
        let json_children = json_root
            .get("children")
            .and_then(serde_json::Value::as_array)
            .expect("baseline JSON children are present");
        assert_eq!(
            json_children[0]
                .as_object()
                .expect("first child is an object")
                .keys()
                .cloned()
                .collect::<std::collections::BTreeSet<_>>(),
            ["name", "type"].into_iter().map(str::to_owned).collect(),
            "baseline-json-file-omits-optional-fields"
        );
        assert_eq!(
            json_children[2]
                .get("children")
                .and_then(serde_json::Value::as_array)
                .and_then(|children| children[1].get("children"))
                .and_then(serde_json::Value::as_array)
                .map(Vec::len),
            Some(0),
            "baseline-json-required-empty-children"
        );
        assert_eq!(
            json_value
                .get("diagnostics")
                .and_then(serde_json::Value::as_array)
                .map(Vec::len),
            Some(0),
            "baseline-json-required-empty-diagnostics"
        );
        assert!(
            json_value.get("summary").is_none(),
            "baseline-json-summary-is-absent"
        );
        assert!(
            json_value.get("files").is_none() && json_value.get("dirs").is_none(),
            "baseline-json-has-no-legacy-layout"
        );

        let yaml = serialize_yaml(&baseline).expect("baseline YAML serializes");
        let yaml_value: serde_yaml::Value =
            serde_yaml::from_str(&yaml).expect("baseline YAML parses");
        assert!(
            yaml_value.get("summary").is_none(),
            "baseline-yaml-summary-is-absent"
        );
        let yaml_root = yaml_value.get("root").expect("baseline YAML root exists");
        let yaml_first = yaml_root
            .get("children")
            .and_then(serde_yaml::Value::as_sequence)
            .and_then(|children| children.first())
            .expect("baseline YAML first child exists");
        assert!(
            yaml_first.get("path").is_none()
                && yaml_first.get("modified").is_none()
                && yaml_first.get("size").is_none(),
            "baseline-yaml-file-omits-optional-fields"
        );

        let toml_text = serialize_toml(&baseline).expect("baseline TOML serializes");
        let toml_value: toml::Value = toml::from_str(&toml_text).expect("baseline TOML parses");
        assert!(
            toml_value.get("summary").is_none(),
            "baseline-toml-summary-is-absent"
        );
        assert_eq!(
            toml_value
                .get("diagnostics")
                .and_then(toml::Value::as_array)
                .map(Vec::len),
            Some(0),
            "baseline-toml-required-empty-diagnostics"
        );

        let mut all_config = normalized_du_config();
        all_config.render.path_mode = PathMode::Full;
        all_config.render.show_date = true;
        all_config.render.show_report = true;
        let all = require_document(
            build_document(&outcome, &all_config),
            "all-options-whole-document",
        );
        let expected_all = document(
            expected_all_tree(),
            true,
            Vec::new(),
            Some(StructuredSummary {
                directories: 4,
                files: Some(5),
                elapsed_ms: 7,
            }),
        );
        assert_eq!(all, expected_all, "all-options-whole-document");
        let json_round_trip: StructuredDocument =
            serde_json::from_str(&serialize_json(&all).expect("all-options JSON serializes"))
                .expect("all-options JSON round trips");
        let yaml_round_trip: StructuredDocument =
            serde_yaml::from_str(&serialize_yaml(&all).expect("all-options YAML serializes"))
                .expect("all-options YAML round trips");
        let toml_round_trip: StructuredDocument =
            toml::from_str(&serialize_toml(&all).expect("all-options TOML serializes"))
                .expect("all-options TOML round trips");
        assert_eq!(json_round_trip, all, "all-options-json-round-trip");
        assert_eq!(yaml_round_trip, all, "all-options-yaml-round-trip");
        assert_eq!(toml_round_trip, all, "all-options-toml-round-trip");

        let mut no_files_tree = normal_tree();
        no_files_tree
            .children
            .retain(|node| node.kind == EntryKind::Directory);
        for directory in &mut no_files_tree.children {
            directory
                .children
                .retain(|node| node.kind == EntryKind::Directory);
            for grandchild in &mut directory.children {
                grandchild.children.clear();
            }
        }
        let no_files_outcome = outcome_with(
            no_files_tree,
            VisibleStats {
                directories: 4,
                files: 0,
            },
            Vec::new(),
            true,
            Duration::from_micros(7_999),
        );
        let mut no_files_config = Config::default();
        no_files_config.render.show_report = true;
        let expected_no_files = node_directory(
            "root",
            Some(ROOT),
            None,
            None,
            vec![
                node_directory(
                    "alpha",
                    None,
                    None,
                    None,
                    vec![
                        node_directory("empty", None, None, None, Vec::new()),
                        node_directory("grand", None, None, None, Vec::new()),
                    ],
                ),
                node_directory("omega", None, None, None, Vec::new()),
            ],
        );
        assert_document(
            &no_files_outcome,
            &no_files_config,
            document(
                expected_no_files,
                true,
                Vec::new(),
                Some(StructuredSummary {
                    directories: 4,
                    files: None,
                    elapsed_ms: 7,
                }),
            ),
            "files-off-never-recovers-file-nodes",
        );
    }

    #[test]
    fn conversion_maps_complete_diagnostics_and_summary_exactly() {
        let mut config = files_config();
        config.render.show_report = true;
        let expected_warn_diagnostics = vec![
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
                message: "line 2: invalid pattern".to_owned(),
                os_code: None,
            },
        ];
        assert_document(
            &warn_outcome(),
            &config,
            document(
                expected_baseline_tree(),
                false,
                expected_warn_diagnostics,
                Some(StructuredSummary {
                    directories: 4,
                    files: Some(5),
                    elapsed_ms: 7,
                }),
            ),
            "warn-false-with-diagnostics",
        );

        let ignore_outcome = outcome_with(
            normal_tree(),
            VisibleStats {
                directories: 4,
                files: 5,
            },
            Vec::new(),
            false,
            Duration::from_micros(7_999),
        );
        assert_document(
            &ignore_outcome,
            &config,
            document(
                expected_baseline_tree(),
                false,
                Vec::new(),
                Some(StructuredSummary {
                    directories: 4,
                    files: Some(5),
                    elapsed_ms: 7,
                }),
            ),
            "ignore-false-with-empty-diagnostics",
        );
        assert_document(
            &clean_outcome(),
            &config,
            document(
                expected_baseline_tree(),
                true,
                Vec::new(),
                Some(StructuredSummary {
                    directories: 4,
                    files: Some(5),
                    elapsed_ms: 7,
                }),
            ),
            "clean-true-with-empty-diagnostics",
        );
    }

    #[test]
    fn conversion_maps_every_diagnostic_variant_without_reordering() {
        assert_document(
            &six_diagnostic_outcome(),
            &files_config(),
            document(
                expected_baseline_tree(),
                true,
                expected_six_diagnostics(),
                None,
            ),
            "six-operation-four-kind-supplied-order",
        );
    }

    #[test]
    fn conversion_treats_children_and_stats_as_scanner_authoritative() {
        let outcome = outcome_with(
            normal_tree(),
            VisibleStats {
                directories: 91,
                files: 73,
            },
            Vec::new(),
            true,
            Duration::from_micros(7_999),
        );
        let mut files_off = Config::default();
        files_off.scan.max_depth = Some(0);
        files_off.render.show_report = true;
        assert_document(
            &outcome,
            &files_off,
            document(
                expected_baseline_tree(),
                true,
                Vec::new(),
                Some(StructuredSummary {
                    directories: 91,
                    files: None,
                    elapsed_ms: 7,
                }),
            ),
            "files-off-keeps-supplied-file-children-and-stats",
        );

        let mut files_on = files_config();
        files_on.render.show_report = true;
        assert_document(
            &outcome,
            &files_on,
            document(
                expected_baseline_tree(),
                true,
                Vec::new(),
                Some(StructuredSummary {
                    directories: 91,
                    files: Some(73),
                    elapsed_ms: 7,
                }),
            ),
            "files-on-keeps-supplied-file-children-and-stats",
        );
    }

    #[test]
    fn conversion_maps_windows_namespace_roots_exactly() {
        for (row, path) in [
            ("drive-root", r"C:\"),
            ("unc-root", r"\\server\share\"),
            ("verbatim-drive-root", r"\\?\C:\"),
            ("verbatim-unc-root", r"\\?\UNC\server\share\"),
        ] {
            let tree = directory(path, None, 1, 0, Vec::new());
            let outcome = outcome_with(
                tree,
                VisibleStats::default(),
                Vec::new(),
                true,
                Duration::ZERO,
            );
            assert_document(
                &outcome,
                &Config::default(),
                document(
                    node_directory(path, Some(path), None, None, Vec::new()),
                    true,
                    Vec::new(),
                    None,
                ),
                row,
            );
        }

        let unicode_root = r"D:\fixture\😀";
        let unicode_child = r"D:\fixture\😀\𐐷.txt";
        let tree = directory(
            unicode_root,
            None,
            1,
            7,
            vec![file(unicode_child, 7, None, 2)],
        );
        let outcome = outcome_with(
            tree,
            VisibleStats {
                directories: 0,
                files: 1,
            },
            Vec::new(),
            true,
            Duration::ZERO,
        );
        let mut config = files_config();
        config.render.path_mode = PathMode::Full;
        assert_document(
            &outcome,
            &config,
            document(
                node_directory(
                    "😀",
                    Some(unicode_root),
                    None,
                    None,
                    vec![node_file("𐐷.txt", Some(unicode_child), None, None)],
                ),
                true,
                Vec::new(),
                None,
            ),
            "supplementary-plane-unicode",
        );
    }

    #[test]
    fn conversion_formats_utc_milliseconds_exactly() {
        let outcome = clean_outcome();
        let mut config = files_config();
        config.render.show_date = true;
        assert_document(
            &outcome,
            &config,
            document(expected_date_tree(), true, Vec::new(), None),
            "utc-fixed-milliseconds-at-every-depth",
        );

        let mut created_mutation = clean_outcome();
        created_mutation.value.metadata.created = Some(fixed_time(999));
        created_mutation.value.children[0].metadata.created = Some(fixed_time(998));
        created_mutation.value.children[2].children[2].children[0]
            .metadata
            .created = Some(fixed_time(997));
        assert_document(
            &created_mutation,
            &config,
            document(expected_date_tree(), true, Vec::new(), None),
            "created-times-are-intentionally-ignored",
        );
    }

    fn invalid_path(prefix: &str) -> PathBuf {
        let mut units = prefix.encode_utf16().collect::<Vec<_>>();
        units.push(0xD800);
        PathBuf::from(OsString::from_wide(&units))
    }

    fn invalid_ancestor_path(prefix: &str, valid_leaf: &str) -> PathBuf {
        let mut units = prefix.encode_utf16().collect::<Vec<_>>();
        units.push(0xD800);
        units.push(b'\\' as u16);
        units.extend(valid_leaf.encode_utf16());
        PathBuf::from(OsString::from_wide(&units))
    }

    fn assert_non_unicode_error(
        result: Result<StructuredDocument, OutputError>,
        expected: &PathBuf,
        row: &str,
    ) {
        assert!(
            matches!(
                &result,
                Err(OutputError::StructuredNonUnicodePath { path }) if path == expected
            ),
            "{row}: expected complete raw non-Unicode path, got {result:?}"
        );
        if let Err(OutputError::StructuredNonUnicodePath { path }) = result {
            assert_eq!(
                path.as_os_str().encode_wide().collect::<Vec<_>>(),
                expected.as_os_str().encode_wide().collect::<Vec<_>>(),
                "{row}: raw UTF-16 units"
            );
        }
    }

    #[test]
    fn conversion_rejects_non_unicode_tree_and_diagnostic_paths() {
        let invalid_root = invalid_path("D:\\fixture\\root\\");
        let root_outcome = outcome_with(
            TreeNode::new(
                invalid_root.clone(),
                EntryKind::Directory,
                EntryMetadata::default(),
            ),
            VisibleStats::default(),
            Vec::new(),
            true,
            Duration::ZERO,
        );
        assert_non_unicode_error(
            build_document(&root_outcome, &Config::default()),
            &invalid_root,
            "invalid-root-path",
        );

        let invalid_child = invalid_path("D:\\fixture\\root\\bad");
        let mut child_tree = normal_tree();
        child_tree.children[0].path = invalid_child.clone();
        let child_outcome = outcome_with(
            child_tree,
            VisibleStats {
                directories: 4,
                files: 5,
            },
            Vec::new(),
            true,
            Duration::ZERO,
        );
        assert_non_unicode_error(
            build_document(&child_outcome, &files_config()),
            &invalid_child,
            "invalid-child-filename-relative-mode",
        );

        let mut full_path = files_config();
        full_path.render.path_mode = PathMode::Full;
        assert_non_unicode_error(
            build_document(&child_outcome, &full_path),
            &invalid_child,
            "invalid-child-filename-full-mode",
        );

        let invalid_diagnostic = invalid_path("D:\\fixture\\root\\diagnostic");
        let diagnostic_outcome = outcome_with(
            normal_tree(),
            VisibleStats {
                directories: 4,
                files: 5,
            },
            vec![ScanDiagnostic {
                path: invalid_diagnostic.clone(),
                operation: ScanDiagnosticOperation::ReadEntry,
                kind: ScanDiagnosticKind::Io,
                message: "invalid path".to_owned(),
                os_code: None,
            }],
            false,
            Duration::ZERO,
        );
        assert_non_unicode_error(
            build_document(&diagnostic_outcome, &files_config()),
            &invalid_diagnostic,
            "invalid-diagnostic-path",
        );
    }

    #[test]
    fn conversion_validates_every_raw_path_even_when_not_emitted() {
        let invalid_ancestor = invalid_ancestor_path("D:\\fixture\\root\\bad-ancestor-", "alpha");
        let mut ancestor_tree = normal_tree();
        ancestor_tree.children[2].path = invalid_ancestor.clone();
        ancestor_tree.children[2].children[0].path =
            PathBuf::from(r"D:\fixture\root\alpha\nested.rs");
        let ancestor_outcome = outcome_with(
            ancestor_tree,
            VisibleStats {
                directories: 4,
                files: 5,
            },
            Vec::new(),
            true,
            Duration::ZERO,
        );
        assert_non_unicode_error(
            build_document(&ancestor_outcome, &files_config()),
            &invalid_ancestor,
            "invalid-ancestor-relative-mode",
        );

        let invalid_grandchild = invalid_path("D:\\fixture\\root\\alpha\\grand\\deep");
        let mut grandchild_tree = normal_tree();
        grandchild_tree.children[2].children[2].children[0].path = invalid_grandchild.clone();
        let grandchild_outcome = outcome_with(
            grandchild_tree,
            VisibleStats {
                directories: 4,
                files: 5,
            },
            Vec::new(),
            true,
            Duration::ZERO,
        );
        assert_non_unicode_error(
            build_document(&grandchild_outcome, &files_config()),
            &invalid_grandchild,
            "invalid-grandchild-relative-mode",
        );
    }

    #[test]
    fn conversion_rejects_elapsed_milliseconds_over_u64() {
        let outcome = outcome_with(
            normal_tree(),
            VisibleStats {
                directories: 4,
                files: 5,
            },
            Vec::new(),
            true,
            Duration::from_secs(u64::MAX),
        );
        let expected_milliseconds = outcome.duration.as_millis();
        assert_document(
            &outcome,
            &files_config(),
            document(expected_baseline_tree(), true, Vec::new(), None),
            "overflow-duration-is-irrelevant-without-report",
        );

        let mut config = files_config();
        config.render.show_report = true;
        let result = build_document(&outcome, &config);
        assert!(
            matches!(
                result,
                Err(OutputError::StructuredDurationOverflow { milliseconds })
                    if milliseconds == expected_milliseconds
            ),
            "duration-over-u64: expected typed overflow, got {result:?}"
        );
    }

    #[test]
    fn conversion_rejects_a_file_root() {
        let root_path = PathBuf::from(r"D:\fixture\root.txt");
        let outcome = outcome_with(
            TreeNode::new(
                root_path.clone(),
                EntryKind::File,
                metadata(9, Some(124), 1),
            ),
            VisibleStats {
                directories: 0,
                files: 1,
            },
            Vec::new(),
            true,
            Duration::ZERO,
        );
        let result = build_document(&outcome, &files_config());
        assert!(
            matches!(
                &result,
                Err(OutputError::StructuredRootNotDirectory { path }) if path == &root_path
            ),
            "file-root: expected typed root invariant error, got {result:?}"
        );

        let invalid_file_root = invalid_path("D:\\fixture\\file-root");
        let mut invalid_outcome = outcome.clone();
        invalid_outcome.value.path = invalid_file_root.clone();
        invalid_outcome
            .value
            .children
            .push(file(r"D:\fixture\impossible-child.txt", 1, None, 2));
        let result = build_document(&invalid_outcome, &files_config());
        assert!(
            matches!(
                &result,
                Err(OutputError::StructuredRootNotDirectory { path })
                    if path == &invalid_file_root
            ),
            "file-root-check-precedes-path-and-children, got {result:?}"
        );
    }

    #[test]
    fn conversion_rejects_nested_file_children() {
        let leaf_path = PathBuf::from(r"D:\fixture\root\leaf.txt");
        let leaf = TreeNode::new(leaf_path.clone(), EntryKind::File, metadata(11, None, 1));
        let leaf_outcome = outcome_with(
            directory(ROOT, None, 2, 11, vec![leaf]),
            VisibleStats {
                directories: 0,
                files: 1,
            },
            Vec::new(),
            true,
            Duration::ZERO,
        );
        assert_document(
            &leaf_outcome,
            &files_config(),
            document(
                node_directory(
                    "root",
                    Some(ROOT),
                    None,
                    None,
                    vec![node_file("leaf.txt", None, None, None)],
                ),
                true,
                Vec::new(),
                None,
            ),
            "file-with-empty-children-is-valid",
        );

        let mut invalid_leaf =
            TreeNode::new(leaf_path.clone(), EntryKind::File, metadata(11, None, 1));
        invalid_leaf
            .children
            .push(file(r"D:\fixture\root\hidden-child.txt", 1, None, 2));
        let invalid_outcome = outcome_with(
            directory(ROOT, None, 3, 12, vec![invalid_leaf]),
            VisibleStats {
                directories: 0,
                files: 1,
            },
            Vec::new(),
            true,
            Duration::ZERO,
        );
        let result = build_document(&invalid_outcome, &files_config());
        assert!(
            matches!(
                &result,
                Err(OutputError::StructuredFileHasChildren { path }) if path == &leaf_path
            ),
            "nested-file-children: expected typed invariant error, got {result:?}"
        );
    }

    #[test]
    fn conversion_multiple_failures_select_first_exactly() {
        let invalid_tree_path = invalid_path("D:\\fixture\\root\\first-tree");
        let later_tree_path = invalid_path("D:\\fixture\\root\\later-tree");
        let invalid_diagnostic_path = invalid_path("D:\\fixture\\root\\second-diagnostic");
        let mut tree = normal_tree();
        tree.children[0].path = invalid_tree_path.clone();
        tree.children[1].path = later_tree_path.clone();
        let outcome = outcome_with(
            tree.clone(),
            VisibleStats {
                directories: 4,
                files: 5,
            },
            vec![ScanDiagnostic {
                path: invalid_diagnostic_path,
                operation: ScanDiagnosticOperation::Metadata,
                kind: ScanDiagnosticKind::InvalidData,
                message: "later diagnostic".to_owned(),
                os_code: None,
            }],
            false,
            Duration::from_secs(u64::MAX),
        );
        let mut config = files_config();
        config.render.show_report = true;
        assert_non_unicode_error(
            build_document(&outcome, &config),
            &invalid_tree_path,
            "preorder-tree-before-diagnostic-before-duration",
        );

        tree.children.swap(0, 1);
        let swapped_outcome = outcome_with(
            tree,
            VisibleStats {
                directories: 4,
                files: 5,
            },
            Vec::new(),
            true,
            Duration::ZERO,
        );
        assert_non_unicode_error(
            build_document(&swapped_outcome, &files_config()),
            &later_tree_path,
            "supplied-sibling-index-selects-first-tree-error",
        );

        let diagnostic_first = invalid_path("D:\\fixture\\root\\diagnostic-first");
        let diagnostic_second = invalid_path("D:\\fixture\\root\\diagnostic-second");
        let outcome = outcome_with(
            normal_tree(),
            VisibleStats {
                directories: 4,
                files: 5,
            },
            vec![
                ScanDiagnostic {
                    path: diagnostic_first.clone(),
                    operation: ScanDiagnosticOperation::GitignoreRead,
                    kind: ScanDiagnosticKind::PermissionDenied,
                    message: "first".to_owned(),
                    os_code: Some(5),
                },
                ScanDiagnostic {
                    path: diagnostic_second,
                    operation: ScanDiagnosticOperation::ReadDirectory,
                    kind: ScanDiagnosticKind::Io,
                    message: "second".to_owned(),
                    os_code: None,
                },
            ],
            false,
            Duration::from_secs(u64::MAX),
        );
        assert_non_unicode_error(
            build_document(&outcome, &config),
            &diagnostic_first,
            "diagnostic-vector-order-before-duration",
        );
    }

    #[test]
    fn conversion_preserves_u64_width_and_zero_values() {
        let width_tree = directory(
            ROOT,
            None,
            1,
            u64::MAX,
            vec![
                file(r"D:\fixture\root\zero.bin", 0, None, 2),
                file(r"D:\fixture\root\max.bin", u64::MAX, None, 3),
                directory(r"D:\fixture\root\empty", None, 4, 0, Vec::new()),
            ],
        );
        let width_outcome = outcome_with(
            width_tree,
            VisibleStats {
                directories: u64::from(u32::MAX) + 17,
                files: u64::MAX,
            },
            Vec::new(),
            true,
            Duration::from_millis(u64::MAX),
        );
        let mut config = normalized_du_config();
        config.render.show_report = true;
        let expected = document(
            node_directory(
                "root",
                Some(ROOT),
                None,
                Some(u64::MAX),
                vec![
                    node_file("zero.bin", None, None, Some(0)),
                    node_file("max.bin", None, None, Some(u64::MAX)),
                    node_directory("empty", None, None, Some(0), Vec::new()),
                ],
            ),
            true,
            Vec::new(),
            Some(StructuredSummary {
                directories: u64::from(u32::MAX) + 17,
                files: Some(u64::MAX),
                elapsed_ms: u64::MAX,
            }),
        );
        let actual = require_document(
            build_document(&width_outcome, &config),
            "u64-width-and-zero",
        );
        assert_eq!(actual, expected, "u64-width-and-zero");

        let json: StructuredDocument =
            serde_json::from_str(&serialize_json(&actual).expect("width JSON serializes"))
                .expect("width JSON round trips");
        let yaml: StructuredDocument =
            serde_yaml::from_str(&serialize_yaml(&actual).expect("width YAML serializes"))
                .expect("width YAML round trips");
        assert_eq!(json, actual, "width-json-round-trip");
        assert_eq!(yaml, actual, "width-yaml-round-trip");

        let toml_error =
            serialize_toml(&actual).expect_err("u64::MAX is outside TOML integer range");
        assert!(
            matches!(
                &toml_error,
                OutputError::SerializationFailed { format, reason }
                    if format == "TOML"
                        && reason
                            == "integer out of TOML range at summary.files: \
                                18446744073709551615 exceeds i64::MAX"
            ),
            "width-toml-first-field: got {toml_error:?}"
        );

        let empty_outcome = outcome_with(
            directory(ROOT, None, 1, 0, Vec::new()),
            VisibleStats {
                directories: 0,
                files: 0,
            },
            Vec::new(),
            true,
            Duration::ZERO,
        );
        let mut zero_config = files_config();
        zero_config.render.show_size = true;
        zero_config.render.show_report = true;
        assert_document(
            &empty_outcome,
            &zero_config,
            document(
                node_directory("root", Some(ROOT), None, None, Vec::new()),
                true,
                Vec::new(),
                Some(StructuredSummary {
                    directories: 0,
                    files: Some(0),
                    elapsed_ms: 0,
                }),
            ),
            "empty-root-zero-summary",
        );

        let file_only_outcome = outcome_with(
            directory(
                ROOT,
                None,
                1,
                0,
                vec![file(r"D:\fixture\root\zero.bin", 0, None, 2)],
            ),
            VisibleStats {
                directories: 0,
                files: 1,
            },
            Vec::new(),
            true,
            Duration::ZERO,
        );
        assert_document(
            &file_only_outcome,
            &zero_config,
            document(
                node_directory(
                    "root",
                    Some(ROOT),
                    None,
                    None,
                    vec![node_file("zero.bin", None, None, Some(0))],
                ),
                true,
                Vec::new(),
                Some(StructuredSummary {
                    directories: 0,
                    files: Some(1),
                    elapsed_ms: 0,
                }),
            ),
            "file-only-zero-size",
        );
    }

    fn structured_children_mut(node: &mut StructuredNode) -> &mut Vec<StructuredNode> {
        match node {
            StructuredNode::Directory { children, .. } => children,
            StructuredNode::File { .. } => panic!("expected structured directory"),
        }
    }

    #[test]
    fn conversion_recursive_mutations_reject_every_regression() {
        let outcome = six_diagnostic_outcome();
        let mut config = normalized_du_config();
        config.render.path_mode = PathMode::Full;
        config.render.show_date = true;
        config.render.show_report = true;
        let expected = document(
            expected_all_tree(),
            true,
            expected_six_diagnostics(),
            Some(StructuredSummary {
                directories: 4,
                files: Some(5),
                elapsed_ms: 7,
            }),
        );
        let actual = require_document(
            build_document(&outcome, &config),
            "recursive-mutation-baseline",
        );
        assert_eq!(actual, expected, "recursive-mutation-baseline");

        macro_rules! reject_mutation {
            ($row:literal, $mutation:expr) => {
                assert_ne!(actual, $mutation, $row);
            };
        }

        let mut mutation = expected.clone();
        mutation.schema = "treepp.pretty.v1".to_owned();
        reject_mutation!("schema-v2-to-v1", mutation);

        let mut mutation = expected.clone();
        mutation.complete = false;
        reject_mutation!("complete-true-to-false", mutation);

        let mut mutation = expected.clone();
        mutation.diagnostics.swap(0, 1);
        reject_mutation!("diagnostic-order", mutation);

        let mut mutation = expected.clone();
        mutation.diagnostics[0].operation = DiagnosticOperation::Metadata;
        reject_mutation!("diagnostic-operation", mutation);

        let mut mutation = expected.clone();
        mutation.diagnostics[0].kind = DiagnosticKind::InvalidData;
        reject_mutation!("diagnostic-kind", mutation);

        let mut mutation = expected.clone();
        mutation.diagnostics[0].message = "rewritten".to_owned();
        reject_mutation!("diagnostic-message", mutation);

        let mut mutation = expected.clone();
        mutation.diagnostics[0].os_code = Some(0);
        reject_mutation!("diagnostic-os-code", mutation);

        let mut mutation = expected.clone();
        mutation.diagnostics[0].path = r"D:\rewritten".to_owned();
        reject_mutation!("diagnostic-path", mutation);

        let mut mutation = expected.clone();
        mutation
            .summary
            .as_mut()
            .expect("mutation fixture has summary")
            .directories = 5;
        reject_mutation!("summary-directory-count", mutation);

        let mut mutation = expected.clone();
        mutation
            .summary
            .as_mut()
            .expect("mutation fixture has summary")
            .files = Some(6);
        reject_mutation!("summary-file-count", mutation);

        let mut mutation = expected.clone();
        mutation
            .summary
            .as_mut()
            .expect("mutation fixture has summary")
            .elapsed_ms = 8;
        reject_mutation!("summary-elapsed-milliseconds", mutation);

        let mut mutation = expected.clone();
        match &mut mutation.root {
            StructuredNode::Directory { path, .. } => *path = None,
            StructuredNode::File { .. } => panic!("expected root directory"),
        }
        reject_mutation!("root-path-removed", mutation);

        let mut mutation = expected.clone();
        match &mut structured_children_mut(&mut mutation.root)[2] {
            StructuredNode::Directory { path, .. } => *path = None,
            StructuredNode::File { .. } => panic!("expected alpha directory"),
        }
        reject_mutation!("descendant-path-removed", mutation);

        let mut mutation = expected.clone();
        match &mut structured_children_mut(&mut mutation.root)[0] {
            StructuredNode::File { size, .. } => *size = Some(101),
            StructuredNode::Directory { .. } => panic!("expected root file"),
        }
        reject_mutation!("root-file-size", mutation);

        let mut mutation = expected.clone();
        let root_children = structured_children_mut(&mut mutation.root);
        let alpha_children = structured_children_mut(&mut root_children[2]);
        match &mut alpha_children[0] {
            StructuredNode::File { modified, .. } => {
                *modified = Some("2026-07-18T10:20:30.999Z".to_owned());
            }
            StructuredNode::Directory { .. } => panic!("expected nested file"),
        }
        reject_mutation!("child-file-modified", mutation);

        let mut mutation = expected.clone();
        let root_children = structured_children_mut(&mut mutation.root);
        let alpha_children = structured_children_mut(&mut root_children[2]);
        let grand_children = structured_children_mut(&mut alpha_children[2]);
        match &mut grand_children[0] {
            StructuredNode::File { name, .. } => *name = "rewritten.log".to_owned(),
            StructuredNode::Directory { .. } => panic!("expected deep file"),
        }
        reject_mutation!("grandchild-file-name", mutation);

        let mut mutation = expected.clone();
        match &mut structured_children_mut(&mut mutation.root)[2] {
            StructuredNode::Directory { disk_usage, .. } => *disk_usage = Some(701),
            StructuredNode::File { .. } => panic!("expected alpha directory"),
        }
        reject_mutation!("directory-disk-usage", mutation);

        let mut mutation = expected.clone();
        let root_children = structured_children_mut(&mut mutation.root);
        let alpha_children = structured_children_mut(&mut root_children[2]);
        structured_children_mut(&mut alpha_children[1]).push(node_file(
            "impossible.txt",
            Some(r"D:\fixture\root\alpha\empty\impossible.txt"),
            None,
            Some(0),
        ));
        reject_mutation!("empty-directory-child-inserted", mutation);

        let mut mutation = expected.clone();
        let root_children = structured_children_mut(&mut mutation.root);
        structured_children_mut(&mut root_children[2]).swap(0, 1);
        reject_mutation!("nested-child-pair-swapped", mutation);

        let mut mutation = expected.clone();
        let root_children = structured_children_mut(&mut mutation.root);
        let alpha_children = structured_children_mut(&mut root_children[2]);
        structured_children_mut(&mut alpha_children[2]).push(node_file(
            "sentinel.bin",
            Some(r"D:\fixture\root\alpha\grand\sentinel.bin"),
            None,
            Some(1),
        ));
        reject_mutation!("deep-sentinel-inserted", mutation);

        let mut mutation = expected.clone();
        structured_children_mut(&mut mutation.root)[2] = node_file(
            "alpha",
            Some(r"D:\fixture\root\alpha"),
            Some(ALPHA_TIME),
            Some(700),
        );
        reject_mutation!("directory-changed-to-file", mutation);

        let mut mutation = expected.clone();
        structured_children_mut(&mut mutation.root)[0] = node_directory(
            "root.txt",
            Some(r"D:\fixture\root\root.txt"),
            Some(ROOT_FILE_TIME),
            None,
            Vec::new(),
        );
        reject_mutation!("file-changed-to-directory", mutation);

        let mut created_mutation = outcome.clone();
        created_mutation.value.metadata.created = Some(fixed_time(999));
        created_mutation.value.children[0].metadata.created = Some(fixed_time(998));
        created_mutation.value.children[2].children[2].children[0]
            .metadata
            .created = Some(fixed_time(997));
        assert_document(
            &created_mutation,
            &config,
            expected.clone(),
            "created-metadata-is-intentionally-excluded",
        );

        let mut cached_name_mutation = outcome.clone();
        cached_name_mutation.value.name = "cached-root-is-wrong".to_owned();
        cached_name_mutation.value.children[0].name = "cached-child-is-wrong".to_owned();
        cached_name_mutation.value.children[2].children[2].children[0].name =
            "cached-grandchild-is-wrong".to_owned();
        assert_document(
            &cached_name_mutation,
            &config,
            expected,
            "raw-path-components-defeat-cached-name-mutations",
        );

        let root_units = cached_name_mutation
            .value
            .path
            .as_os_str()
            .encode_wide()
            .collect::<Vec<_>>();
        assert_eq!(
            root_units,
            ROOT.encode_utf16().collect::<Vec<_>>(),
            "fixture-retains-exact-root-units"
        );
    }
}
