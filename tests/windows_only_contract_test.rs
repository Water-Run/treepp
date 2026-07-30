use proc_macro2::{Delimiter, Group, TokenStream, TokenTree};
use std::fs;
use std::path::{Path, PathBuf};
use syn::ext::IdentExt;
use syn::visit::{self, Visit};

const WINDOWS_TARGET: &str = "x86_64-pc-windows-msvc";
const WINDOWS_ONLY_ERROR: &str = "treepp supports Windows only";

fn repository_file(path: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(path);
    fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display()))
}

#[test]
fn msvc_release_binary_requests_reproducible_linking() {
    let build_script = repository_file("build.rs");
    assert_eq!(build_script.matches("CARGO_CFG_TARGET_ENV").count(), 2);
    assert_eq!(build_script.matches(r#"== Ok("msvc")"#).count(), 1);
    assert_eq!(
        build_script
            .matches(r#"cargo:rustc-link-arg-bins=/Brepro"#)
            .count(),
        1
    );
}

#[test]
fn unsupported_target_workflow_clears_the_validated_native_exit_code() {
    let workflow = repository_file(".github/workflows/ci.yml");
    let validation = workflow
        .find("if ($ExitCode -eq 0 -or $Count -ne 1)")
        .expect("unsupported-target workflow must validate the native exit code");
    let reset = workflow
        .find("$global:LASTEXITCODE = 0")
        .expect("unsupported-target workflow must clear the expected Cargo failure");
    assert!(
        reset > validation,
        "the expected native failure may be cleared only after validation"
    );
    assert_eq!(workflow.matches("$global:LASTEXITCODE = 0").count(), 1);
}

#[test]
fn repository_text_checkouts_are_forced_to_lf() {
    let attributes = repository_file(".gitattributes");
    assert_eq!(
        attributes
            .lines()
            .filter(|line| *line == "* text=auto eol=lf")
            .count(),
        1
    );
}

fn collect_rust_files(directory: &Path, files: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(directory)
        .unwrap_or_else(|error| panic!("failed to read {}: {error}", directory.display()))
    {
        let path = entry
            .expect("source directory entry must be readable")
            .path();
        if path.is_dir() {
            collect_rust_files(&path, files);
        } else if path.extension().and_then(|value| value.to_str()) == Some("rs") {
            files.push(path);
        }
    }
}

fn conditional_keyword() -> String {
    ["c", "fg"].concat()
}

fn conditional_attribute(predicate: &str) -> String {
    format!("#[{}({predicate})]", conditional_keyword())
}

fn conditional_attribute_keyword() -> String {
    format!("{}_{}", conditional_keyword(), ["at", "tr"].concat())
}

fn forbidden_platform_names() -> [String; 2] {
    [["un", "ix"].concat(), ["lin", "ux"].concat()]
}

fn allowed_epoch_tokens() -> [String; 2] {
    let epoch = ["UN", "IX_EPOCH"].concat();
    [
        format!("std::time::SystemTime::{epoch}"),
        format!("SystemTime::{epoch}"),
    ]
}

fn strip_exact_token(mut source: String, token: &str) -> String {
    let mut search_from = 0;
    while let Some(relative_offset) = source[search_from..].find(token) {
        let start = search_from + relative_offset;
        let end = start + token.len();
        let touches_path_or_identifier = source[..start]
            .chars()
            .next_back()
            .is_some_and(rust_identifier_or_path_character)
            || source[end..]
                .chars()
                .next()
                .is_some_and(rust_identifier_or_path_character);

        if touches_path_or_identifier {
            search_from = end;
        } else {
            source.replace_range(start..end, "");
            search_from = start;
        }
    }
    source
}

fn rust_identifier_or_path_character(character: char) -> bool {
    !character.is_ascii()
        || character.is_ascii_alphanumeric()
        || character == '_'
        || character == ':'
}

fn semantic_identifier(identifier: &syn::Ident) -> String {
    identifier.unraw().to_string()
}

fn identifier_has_name(identifier: &syn::Ident, expected: &str) -> bool {
    semantic_identifier(identifier) == expected
}

fn path_has_name(path: &syn::Path, expected: &str) -> bool {
    let Some(segment) = path.segments.first() else {
        return false;
    };
    path.leading_colon.is_none()
        && path.segments.len() == 1
        && matches!(&segment.arguments, syn::PathArguments::None)
        && identifier_has_name(&segment.ident, expected)
}

fn path_ends_with_conditional_name(path: &syn::Path) -> bool {
    path.segments.last().is_some_and(|segment| {
        identifier_has_name(&segment.ident, &conditional_keyword())
            || identifier_has_name(&segment.ident, &conditional_attribute_keyword())
    })
}

fn is_exact_test_conditional(attribute: &syn::Attribute) -> bool {
    let syn::Meta::List(list) = &attribute.meta else {
        return false;
    };
    if !path_has_name(&list.path, &conditional_keyword()) {
        return false;
    }
    syn::parse2::<syn::Ident>(list.tokens.clone())
        .is_ok_and(|predicate| identifier_has_name(&predicate, "test"))
}

fn uses_non_windows_os_path<'a>(segments: impl IntoIterator<Item = &'a str>) -> bool {
    let mut segments = segments.into_iter();
    if segments.next() != Some("std") || segments.next() != Some("os") {
        return false;
    }
    segments.next() != Some("windows")
}

fn imports_conditional_macro(segments: &[String]) -> bool {
    matches!(
        segments,
        [root, name, ..]
            if (root == "std" || root == "core")
                && (name == &conditional_keyword()
                    || name == &conditional_attribute_keyword())
    )
}

fn punctuation_is(token: Option<&TokenTree>, expected: char) -> bool {
    matches!(token, Some(TokenTree::Punct(punctuation)) if punctuation.as_char() == expected)
}

fn identifier_is(token: Option<&TokenTree>, expected: &str) -> bool {
    matches!(
        token,
        Some(TokenTree::Ident(identifier)) if identifier_has_name(identifier, expected)
    )
}

fn token_stream_contains_conditional(tokens: TokenStream) -> bool {
    for token in tokens {
        match token {
            TokenTree::Ident(identifier)
                if identifier_has_name(&identifier, &conditional_keyword())
                    || identifier_has_name(&identifier, &conditional_attribute_keyword()) =>
            {
                return true;
            }
            TokenTree::Group(group) if token_stream_contains_conditional(group.stream()) => {
                return true;
            }
            TokenTree::Ident(_)
            | TokenTree::Group(_)
            | TokenTree::Punct(_)
            | TokenTree::Literal(_) => {}
        }
    }
    false
}

fn path_separator_at(tokens: &[TokenTree], index: usize) -> bool {
    punctuation_is(tokens.get(index), ':') && punctuation_is(tokens.get(index + 1), ':')
}

#[derive(Clone, Copy)]
enum MacroUsePathState {
    Std,
    StdOs,
    Windows,
}

fn macro_use_group_contains_non_windows_os_path(group: &Group, state: MacroUsePathState) -> bool {
    if group.delimiter() != Delimiter::Brace {
        return true;
    }

    let tokens: Vec<TokenTree> = group.stream().into_iter().collect();
    let mut branch_start = 0;
    let mut saw_branch = false;
    for index in 0..=tokens.len() {
        if index != tokens.len() && !punctuation_is(tokens.get(index), ',') {
            continue;
        }
        if branch_start == index {
            return index != tokens.len() || !saw_branch;
        }
        if macro_use_branch_contains_non_windows_os_path(&tokens[branch_start..index], state) {
            return true;
        }
        saw_branch = true;
        branch_start = index + 1;
    }
    false
}

fn macro_use_branch_contains_non_windows_os_path(
    tokens: &[TokenTree],
    state: MacroUsePathState,
) -> bool {
    if matches!(state, MacroUsePathState::Windows) {
        return false;
    }

    let Some(first) = tokens.first() else {
        return true;
    };
    if let TokenTree::Group(group) = first {
        return macro_use_group_contains_non_windows_os_path(group, state);
    }
    let TokenTree::Ident(segment) = first else {
        return true;
    };

    match state {
        MacroUsePathState::Std if identifier_has_name(segment, "os") => {
            if !path_separator_at(tokens, 1) {
                return true;
            }
            macro_use_branch_contains_non_windows_os_path(&tokens[3..], MacroUsePathState::StdOs)
        }
        MacroUsePathState::Std => false,
        MacroUsePathState::StdOs if identifier_has_name(segment, "windows") => {
            macro_use_branch_contains_non_windows_os_path(&tokens[1..], MacroUsePathState::Windows)
        }
        MacroUsePathState::StdOs => true,
        MacroUsePathState::Windows => false,
    }
}

fn tokens_after_std_contain_non_windows_os_path(
    tokens: &[TokenTree],
    separator_index: usize,
) -> bool {
    if !path_separator_at(tokens, separator_index) {
        return false;
    }
    macro_use_branch_contains_non_windows_os_path(
        &tokens[separator_index + 2..],
        MacroUsePathState::Std,
    )
}

fn token_slice_contains_non_windows_os_path(tokens: &[TokenTree]) -> bool {
    for (index, token) in tokens.iter().enumerate() {
        if let TokenTree::Group(group) = token {
            let nested: Vec<TokenTree> = group.stream().into_iter().collect();
            if token_slice_contains_non_windows_os_path(&nested) {
                return true;
            }
        }

        if identifier_is(Some(token), "std")
            && tokens_after_std_contain_non_windows_os_path(tokens, index + 1)
        {
            return true;
        }
    }
    false
}

fn token_stream_contains_non_windows_os_path(tokens: TokenStream) -> bool {
    let tokens: Vec<TokenTree> = tokens.into_iter().collect();
    token_slice_contains_non_windows_os_path(&tokens)
}

#[derive(Default)]
struct RustSourceAudit {
    violations: Vec<String>,
}

impl RustSourceAudit {
    fn reject(&mut self, reason: impl Into<String>) {
        self.violations.push(reason.into());
    }

    fn audit_use_tree(&mut self, tree: &syn::UseTree, segments: &mut Vec<String>) {
        match tree {
            syn::UseTree::Path(path) => {
                segments.push(semantic_identifier(&path.ident));
                self.audit_use_tree(&path.tree, segments);
                segments.pop();
            }
            syn::UseTree::Name(name) => {
                segments.push(semantic_identifier(&name.ident));
                self.audit_use_segments(segments);
                segments.pop();
            }
            syn::UseTree::Rename(rename) => {
                segments.push(semantic_identifier(&rename.ident));
                self.audit_use_segments(segments);
                segments.pop();
            }
            syn::UseTree::Glob(_) => self.audit_use_segments(segments),
            syn::UseTree::Group(group) => {
                for tree in &group.items {
                    self.audit_use_tree(tree, segments);
                }
            }
        }
    }

    fn audit_use_segments(&mut self, segments: &[String]) {
        if uses_non_windows_os_path(segments.iter().map(String::as_str)) {
            self.reject("contains a non-Windows operating-system use tree");
        }
        if imports_conditional_macro(segments) {
            self.reject("imports a forbidden conditional macro");
        }
    }
}

impl<'ast> Visit<'ast> for RustSourceAudit {
    fn visit_attribute(&mut self, attribute: &'ast syn::Attribute) {
        if path_has_name(attribute.path(), &conditional_keyword()) {
            if !is_exact_test_conditional(attribute) {
                self.reject("contains a forbidden conditional attribute");
            }
        } else if path_has_name(attribute.path(), &conditional_attribute_keyword()) {
            self.reject("contains a forbidden conditional-attribute form");
        }
        visit::visit_attribute(self, attribute);
    }

    fn visit_macro(&mut self, macro_node: &'ast syn::Macro) {
        if path_ends_with_conditional_name(&macro_node.path) {
            self.reject("contains a forbidden runtime conditional macro");
        }
        if token_stream_contains_conditional(macro_node.tokens.clone()) {
            self.reject("contains forbidden conditional tokens in a macro body");
        }
        if token_stream_contains_non_windows_os_path(macro_node.tokens.clone()) {
            self.reject("contains a non-Windows operating-system path in a macro body");
        }
        visit::visit_macro(self, macro_node);
    }

    fn visit_item_use(&mut self, item_use: &'ast syn::ItemUse) {
        self.audit_use_tree(&item_use.tree, &mut Vec::new());
        visit::visit_item_use(self, item_use);
    }

    fn visit_path(&mut self, path: &'ast syn::Path) {
        let segments: Vec<String> = path
            .segments
            .iter()
            .map(|segment| semantic_identifier(&segment.ident))
            .collect();
        if uses_non_windows_os_path(segments.iter().map(String::as_str)) {
            self.reject("contains a non-Windows operating-system path");
        }
        visit::visit_path(self, path);
    }
}

fn audit_loaded_source(source: &str) -> Result<(), String> {
    let syntax = syn::parse_file(source).map_err(|error| format!("failed to parse: {error}"))?;
    let mut audit = RustSourceAudit::default();
    audit.visit_file(&syntax);
    if let Some(violation) = audit.violations.into_iter().next() {
        return Err(violation);
    }

    let mut naming_source = source.to_owned();
    for token in allowed_epoch_tokens() {
        naming_source = strip_exact_token(naming_source, &token);
    }

    let lowercase = naming_source.to_ascii_lowercase();
    for forbidden in forbidden_platform_names() {
        if lowercase.contains(&forbidden) {
            return Err(format!("contains forbidden platform name {forbidden}"));
        }
    }

    Ok(())
}

fn mask_validated_attribute_once(
    source: &mut String,
    expected: &str,
    attribute: &str,
    label: &str,
) -> Result<(), String> {
    let count = source.matches(expected).count();
    if count != 1 {
        return Err(format!("expected exactly one {label}, found {count}"));
    }
    let offset = source.find(expected).expect("validated exact source token");
    if !expected.starts_with(attribute) {
        return Err(format!(
            "{label} does not begin with its expected attribute"
        ));
    }
    source.replace_range(
        offset..offset + attribute.len(),
        &" ".repeat(attribute.len()),
    );
    Ok(())
}

fn library_without_expected_gates(source: &str) -> Result<String, String> {
    let mut audited = source.to_owned();
    let unsupported_attribute = conditional_attribute("not(windows)");
    let unsupported_gate = format!(
        "{}\ncompile_error!(\"{WINDOWS_ONLY_ERROR}\");",
        unsupported_attribute
    );
    mask_validated_attribute_once(
        &mut audited,
        &unsupported_gate,
        &unsupported_attribute,
        "unsupported-target gate",
    )?;

    for module in ["app", "cli", "config", "error", "output", "render", "scan"] {
        let module_attribute = conditional_attribute("windows");
        let module_gate = format!("{}\npub mod {module};", module_attribute);
        mask_validated_attribute_once(
            &mut audited,
            &module_gate,
            &module_attribute,
            &format!("Windows gate for {module}"),
        )?;
    }

    Ok(audited)
}

#[test]
fn crate_and_manifest_declare_windows_only_support() {
    let library = repository_file("src/lib.rs");
    let platform_gate = format!(
        "{}\ncompile_error!(\"{WINDOWS_ONLY_ERROR}\");",
        conditional_attribute("not(windows)")
    );
    assert_eq!(library.matches(&platform_gate).count(), 1);
    let gate_offset = library
        .find(&platform_gate)
        .expect("Windows-only platform gate");
    let first_module_offset = library.find("pub mod app;").expect("first module export");
    assert!(gate_offset < first_module_offset);
    for module in ["app", "cli", "config", "error", "output", "render", "scan"] {
        let export = format!("{}\npub mod {module};", conditional_attribute("windows"));
        assert!(
            library.contains(&export),
            "missing Windows gate for {module}"
        );
    }

    let manifest: toml::Value =
        toml::from_str(&repository_file("Cargo.toml")).expect("Cargo.toml must parse");
    assert!(manifest.get("dependencies").is_none());
    let targets = manifest["target"].as_table().expect("Cargo target tables");
    assert_eq!(targets.len(), 1);
    let windows_target = format!("{}(windows)", conditional_keyword());
    let windows = targets.get(&windows_target).expect("Windows target table");
    let runtime = windows["dependencies"]
        .as_table()
        .expect("Windows runtime dependency table");
    assert!(runtime.contains_key("rayon"));
    assert!(!runtime.contains_key("proc-macro2"));
    assert!(!runtime.contains_key("regex"));
    assert!(!runtime.contains_key("syn"));
    let development = windows["dev-dependencies"]
        .as_table()
        .expect("Windows development dependency table");
    assert_eq!(development["proc-macro2"].as_str(), Some("1.0.103"));
    assert!(development["regex"].is_str());
    let syn_dependency = development["syn"]
        .as_table()
        .expect("syn development dependency");
    assert_eq!(syn_dependency["version"].as_str(), Some("2.0.111"));
    assert_eq!(
        syn_dependency["features"]
            .as_array()
            .expect("syn feature list"),
        &[
            toml::Value::String("full".to_owned()),
            toml::Value::String("visit".to_owned()),
        ]
    );

    let docs = &manifest["package"]["metadata"]["docs"]["rs"];
    assert_eq!(docs["default-target"].as_str(), Some(WINDOWS_TARGET));
    assert_eq!(
        docs["targets"].as_array().expect("docs.rs targets"),
        &[toml::Value::String(WINDOWS_TARGET.to_owned())]
    );
}

#[test]
fn loaded_sources_have_no_portability_fallbacks() {
    let repository = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let library = repository.join("src/lib.rs");
    let mut files = Vec::new();
    collect_rust_files(&repository.join("src"), &mut files);
    collect_rust_files(&repository.join("tests"), &mut files);
    files.sort();

    for path in files {
        let source = fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display()));
        let audited = if path == library {
            library_without_expected_gates(&source)
                .unwrap_or_else(|error| panic!("{}: {error}", path.display()))
        } else {
            source
        };
        audit_loaded_source(&audited).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    }

    let english = repository_file("README.md");
    assert!(english.contains("Windows-only"));
    assert!(!english.contains(&["Un", "ix-style"].concat()));
    let chinese = repository_file("README-zh.md");
    assert!(chinese.contains("仅支持 Windows"));
    assert!(!chinese.contains(&["Un", "ix风格"].concat()));
}

#[test]
fn source_audit_rejects_portability_variants() {
    let conditional = ["c", "fg"].concat();
    let legacy_a = ["un", "ix"].concat();
    let legacy_b = ["lin", "ux"].concat();
    let os_prefix = ["std::", "os::"].concat();

    let accepted_test = format!("#[{conditional}(test)]\nfn helper() {{}}");
    assert!(audit_loaded_source(&accepted_test).is_ok());
    assert!(audit_loaded_source("use std::os::windows::fs::MetadataExt;").is_ok());
    assert!(
        audit_loaded_source("use std::os::{windows::ffi, windows::fs as platform_fs, windows::*};")
            .is_ok()
    );
    let inert_macro_text = format!(
        "#[{conditional}(windows)] {conditional}!(windows) #[{}_{}(windows)]",
        conditional,
        ["at", "tr"].concat()
    );
    assert!(
        audit_loaded_source(&format!(
            "fn helper() {{ let text = {inert_macro_text:?}; }}"
        ))
        .is_ok()
    );
    for accepted in [
        format!(
            "macro_rules! helper {{ () => {{ let _: {os_prefix}windows::ffi::OsStringExt; }}; }}"
        ),
        format!(
            "macro_rules! helper {{ () => {{ use {os_prefix}{{windows::ffi, windows::fs}}; }}; }}"
        ),
        "macro_rules! helper { () => { use std::{os::windows::ffi}; }; }".to_owned(),
        "macro_rules! helper { () => { use std::{os::{windows::ffi, windows::fs}}; }; }".to_owned(),
        "macro_rules! helper { () => { use std::{os::{windows::ffi, windows::fs,},}; }; }"
            .to_owned(),
        "macro_rules! helper { () => { use std::{os::{windows::{ffi, fs}}}; }; }".to_owned(),
    ] {
        assert!(
            audit_loaded_source(&accepted).is_ok(),
            "source audit unexpectedly rejected {accepted:?}"
        );
    }
    let inert_token_text = format!(
        "{conditional}!{{windows}} {conditional}![windows] #[{conditional}{{windows}}] \
         {os_prefix}portable::Thing {os_prefix}{{windows::ffi, portable::Thing}} \
         std::{{os::portable::Thing}} std::{{os::{{windows::ffi, portable::Thing}}}}"
    );
    assert!(
        audit_loaded_source(&format!(
            "fn helper() {{ let text = {inert_token_text:?}; }}"
        ))
        .is_ok()
    );
    let inert_raw_text = format!(
        "r#{conditional}!(windows) #[r#{conditional}(windows)] #[r#{}_{}(windows)] \
         r#std::r#os::portable::Thing std::r#{conditional}!(windows) \
         use core::r#{conditional} as platform_enabled",
        conditional,
        ["at", "tr"].concat()
    );
    assert!(
        audit_loaded_source(&format!("fn helper() {{ let text = {inert_raw_text:?}; }}")).is_ok()
    );
    assert!(
        audit_loaded_source(&format!(
            "// use std::r#{conditional} as platform_enabled\nfn helper() {{}}"
        ))
        .is_ok()
    );
    for epoch in allowed_epoch_tokens() {
        assert!(audit_loaded_source(&format!("fn helper() {{ let value = {epoch}; }}")).is_ok());
    }

    let short_epoch = allowed_epoch_tokens()[1].clone();
    let conditional_attribute_name = conditional_attribute_keyword();
    let qualified_conditional_mutations = [
        format!("fn enabled() -> bool {{ std::r#{conditional}!(windows) }}"),
        format!("fn enabled() -> bool {{ core::{conditional}!(windows) }}"),
        format!("fn helper() {{ std::r#{conditional_attribute_name}!(windows); }}"),
        format!("fn helper() {{ core::{conditional_attribute_name}!(windows); }}"),
        format!(
            "use std::r#{conditional} as platform_enabled; \
             fn enabled() -> bool {{ platform_enabled!(windows) }}"
        ),
        format!(
            "use core::{conditional} as platform_enabled; \
             fn enabled() -> bool {{ platform_enabled!(windows) }}"
        ),
        format!("use std::r#{conditional_attribute_name} as platform_attribute;"),
        format!("use core::{conditional_attribute_name} as platform_attribute;"),
    ];
    let unexpectedly_accepted: Vec<&String> = qualified_conditional_mutations
        .iter()
        .filter(|mutation| audit_loaded_source(mutation).is_ok())
        .collect();
    assert!(
        unexpectedly_accepted.is_empty(),
        "source audit unexpectedly accepted qualified conditional mutations: \
         {unexpectedly_accepted:?}"
    );

    for rejected in [
        format!("#[{conditional}/**/(windows)]\nfn helper() {{}}"),
        format!("fn enabled() -> bool {{ {conditional}!/**/(windows) }}"),
        format!(
            "#[{}_{}/**/(windows, path = \"other.rs\")]\nmod helper;",
            conditional,
            ["at", "tr"].concat()
        ),
        format!("#[{conditional}(all(windows, test))]\nfn helper() {{}}"),
        format!("#[{conditional}(any({legacy_a}, test))]\nfn helper() {{}}"),
        format!("fn enabled() -> bool {{ {conditional}!(windows) }}"),
        format!(
            "#[{}_{}(windows, path = \"other.rs\")]\nmod helper;",
            conditional,
            ["at", "tr"].concat()
        ),
        format!(
            "macro_rules! helper {{ () => {{ #[{conditional}(windows)] fn guarded() {{}} }}; }}"
        ),
        format!("macro_rules! helper {{ () => {{ {conditional}!(windows) }}; }}"),
        format!(
            "macro_rules! helper {{ () => {{ #[{}_{}(windows, path = \"other.rs\")] mod guarded; }}; }}",
            conditional,
            ["at", "tr"].concat()
        ),
        format!("macro_rules! helper {{ () => {{ {conditional}!{{windows}} }}; }}"),
        format!("macro_rules! helper {{ () => {{ {conditional}![windows] }}; }}"),
        format!(
            "macro_rules! helper {{ () => {{ #[{conditional}{{windows}}] fn guarded() {{}} }}; }}"
        ),
        format!(
            "macro_rules! helper {{ () => {{ #[{}_{}[windows]] mod guarded; }}; }}",
            conditional,
            ["at", "tr"].concat()
        ),
        format!("macro_rules! helper {{ () => {{ let _: {os_prefix}portable::Thing; }}; }}"),
        format!(
            "macro_rules! helper {{ () => {{ use {os_prefix}{{windows::ffi, portable::Thing}}; }}; }}"
        ),
        format!(
            "macro_rules! helper {{ ($platform:ident) => {{ let _: {os_prefix}$platform::Thing; }}; }}"
        ),
        "macro_rules! helper { () => { use std::{os::portable::Thing}; }; }".to_owned(),
        "macro_rules! helper { () => { use std::{os::{windows::ffi, portable::Thing}}; }; }"
            .to_owned(),
        "macro_rules! helper { ($platform:ident) => { use std::{os::$platform::Thing}; }; }"
            .to_owned(),
        "macro_rules! helper { ($module:ident) => { use std::{$module::portable::Thing}; }; }"
            .to_owned(),
        "macro_rules! helper { () => { let _: std::os; }; }".to_owned(),
        "macro_rules! helper { () => { use std::{os}; }; }".to_owned(),
        "macro_rules! helper { () => { use std::{os::*}; }; }".to_owned(),
        "macro_rules! helper { () => { use std::{os::{}}; }; }".to_owned(),
        "macro_rules! helper { () => { use std::{os::{windows::ffi,,}}; }; }".to_owned(),
        "macro_rules! helper { () => { use std::{os::(windows)}; }; }".to_owned(),
        "macro_rules! helper { () => { use std::{os::[windows]}; }; }".to_owned(),
        format!(
            "macro_rules! gated {{ ($attribute:meta) => {{ #[$attribute] fn guarded() {{}} }}; }} \
             gated!({conditional}(windows));"
        ),
        format!(
            "macro_rules! gated {{ ($attribute:ident) => {{ #[$attribute(windows)] fn guarded() {{}} }}; }} \
             gated!({conditional});"
        ),
        "use std::r#os::portable::Thing;".to_owned(),
        "use r#std::os::portable::Thing;".to_owned(),
        "fn enabled() -> bool { r#cfg!(windows) }".to_owned(),
        "#[r#cfg(windows)]\nfn helper() {}".to_owned(),
        "#[r#cfg_attr(windows, path = \"other.rs\")]\nmod helper;".to_owned(),
        "macro_rules! helper { () => { r#cfg!(windows) }; }".to_owned(),
        "macro_rules! helper { () => { #[r#cfg(windows)] fn guarded() {} }; }".to_owned(),
        "macro_rules! helper { () => { #[r#cfg_attr(windows, path = \"other.rs\")] mod guarded; }; }"
            .to_owned(),
        "macro_rules! helper { () => { use r#std::os::portable::Thing; }; }".to_owned(),
        "macro_rules! helper { () => { use std::r#os::portable::Thing; }; }".to_owned(),
        "macro_rules! helper { () => { use r#std::{r#os::portable::Thing}; }; }".to_owned(),
        format!("use {}{legacy_a}::ffi::OsStrExt;", os_prefix),
        format!("fn helper(_: {os_prefix}portable::Thing) {{}}"),
        format!("use {os_prefix}portable::Thing as PlatformThing;"),
        format!("use {os_prefix}{{windows::fs, portable::Thing}};"),
        format!("use {os_prefix}*;"),
        format!("fn supports_{legacy_a}() {{}}"),
        format!("fn supports_{legacy_b}() {{}}"),
        format!("fn helper() {{ let value = My{short_epoch}; }}"),
        format!("fn helper() {{ let value = {short_epoch}_EXTRA; }}"),
        format!("fn helper() {{ let value = λ{short_epoch}; }}"),
        format!("fn helper() {{ let value = {short_epoch}λ; }}"),
    ] {
        assert!(
            audit_loaded_source(&rejected).is_err(),
            "source audit unexpectedly accepted {rejected:?}"
        );
    }

    for accepted in [
        "#[r#cfg(r#test)]\nfn helper() {}".to_owned(),
        "#[cfg(r#test)]\nfn helper() {}".to_owned(),
        "use std::os::r#windows::ffi::OsStrExt;".to_owned(),
        "use std::os::{r#windows::ffi, r#windows::fs};".to_owned(),
        "use r#std::r#os::r#windows::ffi::OsStrExt;".to_owned(),
        "use std::os::r#windows as platform;".to_owned(),
        "macro_rules! helper { () => { use std::os::r#windows::ffi; }; }".to_owned(),
        "macro_rules! helper { () => { use r#std::{r#os::{r#windows::ffi, r#windows::fs}}; }; }"
            .to_owned(),
    ] {
        assert!(
            audit_loaded_source(&accepted).is_ok(),
            "source audit unexpectedly rejected {accepted:?}"
        );
    }
}
