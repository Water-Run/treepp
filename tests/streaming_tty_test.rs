//! Manual ConPTY evidence for terminal-visible streaming order.
//!
//! A pipe cannot prove this contract because treepp intentionally uses block
//! buffering when stdout is redirected. The ignored parent test accepts exact
//! baseline/candidate binaries and runs both behind the Windows ConPTY backend.

use std::env;
use std::fs;
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use portable_pty::{CommandBuilder, NativePtySystem, PtySize, PtySystem};

const CHILD_MARKER: &str = "TREEPP_CONPTY_IS_TERMINAL=true";
const REPEAT_COUNT: usize = 5;
const BASELINE_GATE_FILE_COUNT: usize = 2_000;
const CANDIDATE_GATE_FILE_COUNT: usize = 50_000;
const PROCESS_TIMEOUT: Duration = Duration::from_secs(30);

enum ReaderEvent {
    RootLine,
    Finished(Result<Vec<u8>, String>),
}

struct PtyRun {
    output: String,
    root_line_observed_before_mutation: bool,
}

fn strip_terminal_sequences(bytes: &[u8]) -> String {
    let decoded = std::str::from_utf8(bytes).expect("ConPTY output must be strict UTF-8");
    let bytes = decoded.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != 0x1b {
            if bytes[index] != 0 {
                output.push(bytes[index]);
            }
            index += 1;
            continue;
        }

        index += 1;
        if index >= bytes.len() {
            break;
        }
        match bytes[index] {
            b'[' => {
                index += 1;
                while index < bytes.len() {
                    let byte = bytes[index];
                    index += 1;
                    if (0x40..=0x7e).contains(&byte) {
                        break;
                    }
                }
            }
            b']' => {
                index += 1;
                while index < bytes.len() {
                    if bytes[index] == 0x07 {
                        index += 1;
                        break;
                    }
                    if bytes[index] == 0x1b && bytes.get(index + 1).copied() == Some(b'\\') {
                        index += 2;
                        break;
                    }
                    index += 1;
                }
            }
            _ => index += 1,
        }
    }
    String::from_utf8(output)
        .expect("stripping terminal sequences preserves UTF-8")
        .replace("\r\n", "\n")
        .replace('\r', "\n")
}

fn wait_for_child(
    child: &mut Box<dyn portable_pty::Child + Send + Sync>,
) -> portable_pty::ExitStatus {
    let deadline = Instant::now() + PROCESS_TIMEOUT;
    loop {
        if let Some(status) = child.try_wait().expect("poll ConPTY child") {
            return status;
        }
        if Instant::now() >= deadline {
            child.kill().expect("terminate timed-out ConPTY child");
            panic!("ConPTY child exceeded {PROCESS_TIMEOUT:?}");
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn receive_finished(receiver: &Receiver<ReaderEvent>) -> Vec<u8> {
    loop {
        match receiver
            .recv_timeout(PROCESS_TIMEOUT)
            .expect("ConPTY reader must finish before timeout")
        {
            ReaderEvent::RootLine => {}
            ReaderEvent::Finished(result) => {
                return result.unwrap_or_else(|error| panic!("ConPTY read failed: {error}"));
            }
        }
    }
}

fn run_pty_command(
    command: CommandBuilder,
    root_line: Option<&str>,
    mutation: Option<&Path>,
) -> PtyRun {
    let pty = NativePtySystem::default()
        .openpty(PtySize {
            rows: 40,
            cols: 240,
            pixel_width: 0,
            pixel_height: 0,
        })
        .expect("open native Windows ConPTY");
    let mut reader = pty.master.try_clone_reader().expect("clone ConPTY reader");
    let mut writer = pty.master.take_writer().expect("take ConPTY writer");
    let mut child = pty
        .slave
        .spawn_command(command.clone())
        .unwrap_or_else(|error| panic!("spawn ConPTY command {command:?}: {error}"));
    drop(pty.slave);
    // portable-pty requests inherited cursor state when it opens ConPTY.
    // Supplying the terminal's position prevents the child from waiting for
    // an interactive host response before it starts.
    writer
        .write_all(b"\x1b[1;1R")
        .expect("answer ConPTY cursor-position request");
    writer
        .flush()
        .expect("flush the ConPTY cursor-position response");

    let (sender, receiver) = mpsc::channel();
    let needle = root_line.map(|line| format!("{line}\r\n").into_bytes());
    thread::spawn(move || {
        let mut output = Vec::new();
        let mut buffer = [0_u8; 4_096];
        let mut root_sent = false;
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => {
                    output.extend_from_slice(&buffer[..count]);
                    if !root_sent {
                        if let Some(needle) = &needle {
                            if output
                                .windows(needle.len())
                                .any(|window| window == needle.as_slice())
                            {
                                root_sent = true;
                                if sender.send(ReaderEvent::RootLine).is_err() {
                                    return;
                                }
                            }
                        }
                    }
                }
                Err(error) => {
                    let _ = sender.send(ReaderEvent::Finished(Err(error.to_string())));
                    return;
                }
            }
        }
        let _ = sender.send(ReaderEvent::Finished(Ok(output)));
    });

    let mut observed = false;
    if root_line.is_some() {
        match receiver
            .recv_timeout(PROCESS_TIMEOUT)
            .expect("root line or process completion must be observed")
        {
            ReaderEvent::RootLine => {
                observed = true;
                fs::create_dir(mutation.expect("root observation requires a mutation path"))
                    .expect("atomically create post-header sentinel directory");
            }
            ReaderEvent::Finished(result) => {
                let output = result
                    .unwrap_or_else(|error| panic!("ConPTY read failed before root: {error}"));
                panic!(
                    "ConPTY process ended before its root line was observed: {:?}",
                    strip_terminal_sequences(&output)
                );
            }
        }
    }

    let status = wait_for_child(&mut child);
    assert!(
        status.success(),
        "ConPTY child failed with exit code {}",
        status.exit_code()
    );
    drop(writer);
    drop(pty.master);
    let output = receive_finished(&receiver);
    PtyRun {
        output: strip_terminal_sequences(&output),
        root_line_observed_before_mutation: observed,
    }
}

fn fixture(parent: &Path, name: &str, gate_file_count: usize) -> (PathBuf, PathBuf) {
    let root = parent.join(name);
    let gate = root.join("00_gate");
    let observe = root.join("99_observe");
    fs::create_dir_all(&gate).expect("create ConPTY gate directory");
    fs::create_dir(&observe).expect("create ConPTY observation directory");
    for index in 0..gate_file_count {
        fs::write(gate.join(format!("gate-{index:04}.tmp")), [])
            .expect("create non-displayed gate file");
    }
    (root, observe.join("sentinel"))
}

fn expected_tree(root: &Path, include_sentinel: bool, native_width: bool) -> String {
    let root = dunce::canonicalize(root)
        .expect("canonicalize ConPTY fixture")
        .to_string_lossy()
        .to_uppercase();
    if native_width && include_sentinel {
        [
            root,
            "├───00_gate".to_owned(),
            "└───99_observe".to_owned(),
            "    └───sentinel".to_owned(),
            String::new(),
        ]
        .join("\n")
    } else if native_width {
        format!("{root}\n├───00_gate\n└───99_observe\n")
    } else if include_sentinel {
        [
            root,
            "├─00_gate".to_owned(),
            "└─99_observe".to_owned(),
            "  └─sentinel".to_owned(),
            String::new(),
        ]
        .join("\n")
    } else {
        format!("{root}\n├─00_gate\n└─99_observe\n")
    }
}

fn tree_command(binary: &Path, root: &Path) -> CommandBuilder {
    let mut command = CommandBuilder::new(binary);
    command.args(["/NB", "/NAE"]);
    command.arg(root);
    command
}

#[test]
fn portable_pty_native_backend_is_windows_conpty() {
    assert_eq!(
        std::any::type_name::<NativePtySystem>(),
        "portable_pty::win::conpty::ConPtySystem"
    );
}

#[test]
#[ignore = "spawned only by the manual ConPTY evidence parent"]
fn conpty_terminal_smoke_child() {
    if env::var_os("TREEPP_CONPTY_SMOKE_CHILD").is_some() {
        println!(
            "TREEPP_CONPTY_IS_TERMINAL={}",
            std::io::stdout().is_terminal()
        );
    }
}

#[test]
#[ignore = "manual 1.0.0 baseline/candidate ConPTY release evidence"]
fn conpty_streaming_order_evidence() {
    let baseline = PathBuf::from(
        env::var_os("TREEPP_BASELINE_BIN")
            .expect("TREEPP_BASELINE_BIN must identify the pinned 0.5.0 binary"),
    );
    let candidate = PathBuf::from(
        env::var_os("TREEPP_CANDIDATE_BIN")
            .expect("TREEPP_CANDIDATE_BIN must identify the frozen candidate binary"),
    );
    assert!(baseline.is_file(), "baseline binary does not exist");
    assert!(candidate.is_file(), "candidate binary does not exist");
    assert_ne!(
        fs::canonicalize(&baseline).expect("canonicalize baseline"),
        fs::canonicalize(&candidate).expect("canonicalize candidate")
    );

    let mut smoke = CommandBuilder::new(env::current_exe().expect("locate this test executable"));
    smoke.args([
        "--ignored",
        "--exact",
        "conpty_terminal_smoke_child",
        "--nocapture",
    ]);
    smoke.env("TREEPP_CONPTY_SMOKE_CHILD", "1");
    let smoke = run_pty_command(smoke, None, None);
    assert_eq!(
        smoke
            .output
            .lines()
            .filter(|line| *line == CHILD_MARKER)
            .count(),
        1,
        "ConPTY smoke output:\n{}",
        smoke.output
    );

    let temp = tempfile::tempdir().expect("create ConPTY evidence root");
    for repetition in 0..REPEAT_COUNT {
        let (baseline_root, baseline_sentinel) = fixture(
            temp.path(),
            &format!("baseline-{repetition}"),
            BASELINE_GATE_FILE_COUNT,
        );
        let baseline_root_line = dunce::canonicalize(&baseline_root)
            .expect("canonicalize baseline fixture")
            .to_string_lossy()
            .to_uppercase();
        let baseline_run = run_pty_command(
            tree_command(&baseline, &baseline_root),
            Some(&baseline_root_line),
            Some(&baseline_sentinel),
        );
        assert!(baseline_run.root_line_observed_before_mutation);
        assert_eq!(
            baseline_run.output,
            expected_tree(&baseline_root, false, false),
            "baseline repetition {repetition}"
        );

        let (candidate_root, candidate_sentinel) = fixture(
            temp.path(),
            &format!("candidate-{repetition}"),
            CANDIDATE_GATE_FILE_COUNT,
        );
        let candidate_root_line = dunce::canonicalize(&candidate_root)
            .expect("canonicalize candidate fixture")
            .to_string_lossy()
            .to_uppercase();
        let candidate_run = run_pty_command(
            tree_command(&candidate, &candidate_root),
            Some(&candidate_root_line),
            Some(&candidate_sentinel),
        );
        assert!(candidate_run.root_line_observed_before_mutation);
        assert_eq!(
            candidate_run.output,
            expected_tree(&candidate_root, true, true),
            "candidate repetition {repetition}"
        );

        println!(
            "conpty repetition {repetition}: baseline omitted sentinel; candidate rendered sentinel"
        );
    }
}
