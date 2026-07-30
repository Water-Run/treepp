use std::fs;
use std::io;
use std::path::PathBuf;

use tempfile::TempDir;
use treepp::config::Config;
use treepp::error::{OutputError, TreeppError};
use treepp::output::ScanExclusions;
use treepp::scan::{EntryKind, StreamControl, StreamEvent, VisibleStats, scan_streaming};

fn event_projection(event: StreamEvent) -> String {
    match event {
        StreamEvent::Entry(entry) => format!(
            "entry:{}:{:?}:{}:{}:{}:{}",
            entry.name, entry.kind, entry.depth, entry.is_last, entry.is_file, entry.has_more_dirs
        ),
        StreamEvent::EnterDir { is_last } => format!("enter:{is_last}"),
        StreamEvent::LeaveDir => "leave".to_string(),
    }
}

#[test]
fn public_streaming_returns_exact_outcome_and_events() {
    let fixture = TempDir::new().expect("temporary fixture should be created");
    let child = fixture.path().join("child");
    fs::create_dir(&child).expect("child directory should be created");
    fs::write(fixture.path().join("root.txt"), b"root").expect("root file should be created");
    fs::write(child.join("nested.txt"), b"nested").expect("nested file should be created");
    let mut config = Config::with_root(fixture.path().to_path_buf());
    config.scan.show_files = true;
    let mut events = Vec::new();

    let outcome = scan_streaming(&config, &ScanExclusions::default(), |event| {
        events.push(event_projection(event));
        Ok(StreamControl::Continue)
    })
    .expect("public streaming scan should succeed");

    assert_eq!(
        events,
        [
            "entry:root.txt:File:0:false:true:true",
            "entry:child:Directory:0:true:false:false",
            "enter:true",
            "entry:nested.txt:File:1:true:true:false",
            "leave",
        ]
    );
    assert_eq!(outcome.value, ());
    assert_eq!(
        outcome.visible_stats,
        VisibleStats {
            directories: 1,
            files: 2,
        }
    );
    assert!(outcome.diagnostics.is_empty());
    assert!(outcome.complete);
    assert!(outcome.duration <= std::time::Duration::from_secs(30));
}

#[test]
fn public_streaming_callback_output_error_remains_output_error() {
    let fixture = TempDir::new().expect("temporary fixture should be created");
    fs::write(fixture.path().join("entry.txt"), b"entry").expect("fixture file should be created");
    let mut config = Config::with_root(fixture.path().to_path_buf());
    config.scan.show_files = true;
    let output_path = PathBuf::from(r"C:\streaming-contract\tree.txt");
    let mut callbacks = 0;

    let error = scan_streaming(&config, &ScanExclusions::default(), |event| {
        let StreamEvent::Entry(entry) = event else {
            panic!("first public event should be an entry");
        };
        assert_eq!(entry.kind, EntryKind::File);
        assert_eq!(entry.name, "entry.txt");
        callbacks += 1;
        Err(TreeppError::Output(OutputError::WriteFailed {
            path: output_path.clone(),
            source: io::Error::new(
                io::ErrorKind::WriteZero,
                "public streaming callback failure",
            ),
        }))
    })
    .expect_err("public callback failure should stop the scan");

    assert_eq!(callbacks, 1);
    let TreeppError::Output(OutputError::WriteFailed { path, source }) = error else {
        panic!("public callback error was retyped");
    };
    assert_eq!(path, output_path);
    assert_eq!(source.kind(), io::ErrorKind::WriteZero);
    assert_eq!(source.raw_os_error(), None);
    assert_eq!(source.to_string(), "public streaming callback failure");
}
