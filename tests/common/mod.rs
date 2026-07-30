use std::path::{Path, PathBuf};
use std::process::{Command, Output};

#[derive(Debug)]
pub struct ProcessResult {
    pub code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

// Each integration-test crate compiles this shared module independently, so a
// helper used by one contract suite can be intentionally unused by another.
#[allow(dead_code)]
impl ProcessResult {
    pub fn stdout_utf8(&self) -> &str {
        std::str::from_utf8(&self.stdout)
            .unwrap_or_else(|error| panic!("treepp stdout must be strict UTF-8: {error}"))
    }

    pub fn stderr_utf8(&self) -> &str {
        std::str::from_utf8(&self.stderr)
            .unwrap_or_else(|error| panic!("treepp stderr must be strict UTF-8: {error}"))
    }

    pub fn assert_success(&self) {
        assert_eq!(
            self.code,
            0,
            "treepp failed\nstdout:\n{}\nstderr:\n{}",
            self.stdout_utf8(),
            self.stderr_utf8()
        );
    }
}

impl From<Output> for ProcessResult {
    fn from(output: Output) -> Self {
        Self {
            code: output
                .status
                .code()
                .expect("treepp must terminate with an exit code"),
            stdout: output.stdout,
            stderr: output.stderr,
        }
    }
}

pub fn candidate_binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_treepp"))
}

pub fn treepp_command() -> Command {
    Command::new(candidate_binary())
}

pub fn run_treepp(cwd: &Path, args: &[&str]) -> ProcessResult {
    treepp_command()
        .current_dir(cwd)
        .args(args)
        .output()
        .expect("Cargo-built treepp candidate must launch")
        .into()
}
