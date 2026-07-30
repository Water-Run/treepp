mod common;

use std::fs;
use std::path::PathBuf;

use tempfile::TempDir;

struct TextFixture {
    temp: TempDir,
    root: PathBuf,
}

impl TextFixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("create text fixture");
        let root = temp.path().join("tree");
        fs::create_dir_all(root.join("alpha").join("nested")).expect("create nested directory");
        fs::create_dir(root.join("zeta")).expect("create zeta directory");
        fs::write(root.join("root.txt"), [1_u8, 2, 3]).expect("write root file");
        fs::write(root.join("root.log"), [4_u8]).expect("write root log");
        fs::write(root.join("alpha").join("a.txt"), [5_u8, 6]).expect("write child file");
        fs::write(root.join("alpha").join("a.bin"), [7_u8]).expect("write child binary");
        Self { temp, root }
    }

    fn run(&self, args: &[&str]) -> common::ProcessResult {
        let root = self.root.to_str().expect("fixture path is Unicode");
        let mut complete = vec![root, "/NB"];
        complete.extend_from_slice(args);
        common::run_treepp(self.temp.path(), &complete)
    }

    fn displayed_root(&self) -> String {
        dunce::canonicalize(&self.root)
            .expect("canonicalize fixture")
            .to_string_lossy()
            .to_uppercase()
    }
}

fn unicode_expected(fixture: &TextFixture) -> String {
    format!(
        "{}\n\
         │   root.log\n\
         │   root.txt\n\
         │   \n\
         ├───alpha\n\
         │   │   a.bin\n\
         │   │   a.txt\n\
         │   │   \n\
         │   └───nested\n\
         └───zeta\n",
        fixture.displayed_root()
    )
}

fn ascii_expected(fixture: &TextFixture) -> String {
    format!(
        "{}\n\
         |   root.log\n\
         |   root.txt\n\
         |   \n\
         +---alpha\n\
         |   |   a.bin\n\
         |   |   a.txt\n\
         |   |   \n\
         |   \\---nested\n\
         \\---zeta\n",
        fixture.displayed_root()
    )
}

fn exact_lines(lines: &[String]) -> String {
    format!("{}\n", lines.join("\n"))
}

#[test]
fn text_unicode_streaming_output_is_exact() {
    let fixture = TextFixture::new();
    let result = fixture.run(&["/F"]);
    result.assert_success();
    assert_eq!(result.stderr, b"");
    assert_eq!(result.stdout_utf8(), unicode_expected(&fixture));
}

#[test]
fn text_ascii_streaming_output_is_exact() {
    let fixture = TextFixture::new();
    let result = fixture.run(&["/F", "/A"]);
    result.assert_success();
    assert_eq!(result.stderr, b"");
    assert_eq!(result.stdout_utf8(), ascii_expected(&fixture));
}

#[test]
fn text_streaming_and_batch_are_byte_identical() {
    let fixture = TextFixture::new();
    let streaming = fixture.run(&["/F"]);
    let batch = fixture.run(&["/F", "/B", "/T", "4"]);
    streaming.assert_success();
    batch.assert_success();
    assert_eq!(streaming.stderr, b"");
    assert_eq!(batch.stderr, b"");
    assert_eq!(streaming.stdout, batch.stdout);
    assert_eq!(batch.stdout_utf8(), unicode_expected(&fixture));
}

#[test]
fn text_depth_limit_has_one_exact_visible_tree() {
    let fixture = TextFixture::new();
    let result = fixture.run(&["/F", "/L", "1"]);
    result.assert_success();
    assert_eq!(result.stderr, b"");
    assert_eq!(
        result.stdout_utf8(),
        format!(
            "{}\n\
             │   root.log\n\
             │   root.txt\n\
             │   \n\
             ├───alpha\n\
             └───zeta\n",
            fixture.displayed_root()
        )
    );
}

#[test]
fn text_include_exclude_and_gitignore_share_one_exact_projection() {
    let fixture = TextFixture::new();
    fs::write(fixture.root.join(".gitignore"), "root.log\nalpha/a.bin\n").expect("write gitignore");

    let result = fixture.run(&["/F", "/G", "/M", "*.txt", "/X", "zeta"]);
    result.assert_success();
    assert_eq!(result.stderr, b"");
    assert_eq!(
        result.stdout_utf8(),
        exact_lines(&[
            fixture.displayed_root(),
            "│   root.txt".to_owned(),
            "│   ".to_owned(),
            "└───alpha".to_owned(),
            "    │   a.txt".to_owned(),
            "    │   ".to_owned(),
            "    └───nested".to_owned(),
        ])
    );
}

#[test]
fn text_reverse_sort_reverses_complete_local_orders_exactly() {
    let fixture = TextFixture::new();
    let result = fixture.run(&["/F", "/R"]);
    result.assert_success();
    assert_eq!(result.stderr, b"");
    assert_eq!(
        result.stdout_utf8(),
        exact_lines(&[
            fixture.displayed_root(),
            "│   root.txt".to_owned(),
            "│   root.log".to_owned(),
            "│   ".to_owned(),
            "├───zeta".to_owned(),
            "└───alpha".to_owned(),
            "    │   a.txt".to_owned(),
            "    │   a.bin".to_owned(),
            "    │   ".to_owned(),
            "    └───nested".to_owned(),
        ])
    );
}

#[test]
fn text_output_contract_rejects_layout_mutations() {
    let fixture = TextFixture::new();
    let expected = unicode_expected(&fixture);
    let mutations = [
        expected.replacen("│   root.log\n", "", 1),
        expected.replacen("├───alpha", "├──alpha", 1),
        expected.replacen("│   │   a.txt", "│  │   a.txt", 1),
        expected.replacen("└───zeta\n", "├───zeta\n", 1),
        expected.trim_end_matches('\n').to_owned(),
    ];

    for mutation in mutations {
        assert_ne!(mutation, expected);
    }
}

#[test]
fn text_default_contents_and_explicit_smart_exclusion_are_distinct() {
    let fixture = TextFixture::new();
    fs::create_dir(fixture.root.join("target")).expect("create target directory");
    fs::write(fixture.root.join("target").join("visible.txt"), b"visible")
        .expect("write target fixture");

    let default_result = fixture.run(&["/F"]);
    default_result.assert_success();
    let smart_result = fixture.run(&["/F", "/AE"]);
    smart_result.assert_success();
    assert_eq!(default_result.stderr, b"");
    assert_eq!(smart_result.stderr, b"");
    assert_eq!(
        default_result.stdout_utf8(),
        exact_lines(&[
            fixture.displayed_root(),
            "│   root.log".to_owned(),
            "│   root.txt".to_owned(),
            "│   ".to_owned(),
            "├───alpha".to_owned(),
            "│   │   a.bin".to_owned(),
            "│   │   a.txt".to_owned(),
            "│   │   ".to_owned(),
            "│   └───nested".to_owned(),
            "├───target".to_owned(),
            "│       visible.txt".to_owned(),
            "│       ".to_owned(),
            "└───zeta".to_owned(),
        ])
    );
    assert_eq!(smart_result.stdout_utf8(), unicode_expected(&fixture));
}

#[test]
fn text_full_path_mode_uses_exact_canonical_paths() {
    let fixture = TextFixture::new();
    let result = fixture.run(&["/F", "/FP", "/L", "1"]);
    result.assert_success();
    assert_eq!(result.stderr, b"");

    let root = dunce::canonicalize(&fixture.root).expect("canonical root");
    let expected_lines = [
        fixture.displayed_root(),
        format!("│   {}", root.join("root.log").display()),
        format!("│   {}", root.join("root.txt").display()),
        "│   ".to_owned(),
        format!("├───{}", root.join("alpha").display()),
        format!("└───{}", root.join("zeta").display()),
    ];
    assert_eq!(
        result.stdout_utf8().lines().collect::<Vec<_>>(),
        expected_lines
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
    );
}

#[test]
fn text_root_only_mode_reads_as_one_exact_record() {
    let fixture = TextFixture::new();
    let result = fixture.run(&["/F", "/L", "0"]);
    result.assert_success();
    assert_eq!(result.stderr, b"");
    assert_eq!(
        result.stdout_utf8(),
        format!("{}\n\n", fixture.displayed_root())
    );
}

#[test]
fn text_fixture_paths_are_contained_in_the_temporary_directory() {
    let fixture = TextFixture::new();
    assert!(fixture.root.starts_with(fixture.temp.path()));
    assert!(fixture.root.is_dir());
    assert!(fixture.root.join("alpha").join("nested").is_dir());
    assert!(fixture.root.join("root.txt").is_file());
}
