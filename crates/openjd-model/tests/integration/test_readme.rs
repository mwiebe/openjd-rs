// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Checks that each Rust block in `README.md` is a complete program that
//! compiles and runs as shown, so a reader can paste it into `src/main.rs`.
//!
//! `ReadmeDoctests` in `src/lib.rs` makes `cargo test --doc` compile and run
//! these blocks, but rustdoc first rewrites a block: it drops lines starting
//! with `# `, turns `##` into `#`, and wraps a block that has no `fn main`
//! in one. A block that relies on any of that passes its doctest while the
//! text on GitHub and crates.io does not compile. These tests reject those
//! blocks, and blocks that rustdoc skips or only compiles, so what rustdoc
//! runs is the block as written. The remaining rewrites (lint `allow`
//! attributes and an `extern crate openjd_model;`) don't change whether the
//! block compiles in a crate that depends on `openjd-model`.
//!
//! Indented code blocks are rejected outright rather than checked, because
//! telling one apart from an indented list paragraph needs a full Markdown
//! parser.

const README: &str = include_str!("../../README.md");

/// Info-string attributes rustdoc recognizes. A block whose info string holds
/// only these, or holds `rust`, is a Rust block.
const RUSTDOC_ATTRIBUTES: &[&str] = &[
    "rust",
    "ignore",
    "should_panic",
    "no_run",
    "compile_fail",
    "standalone_crate",
    "test_harness",
    "edition2015",
    "edition2018",
    "edition2021",
    "edition2024",
];

#[derive(Debug)]
struct RustBlock<'a> {
    /// 1-based line number of the opening fence.
    line: usize,
    info: &'a str,
    body: Vec<&'a str>,
}

fn info_tokens(info: &str) -> impl Iterator<Item = &str> {
    info.split(|c: char| c == ',' || c.is_whitespace())
        .filter(|t| !t.is_empty())
}

/// Returns the fenced code blocks (```` ``` ```` or `~~~`, indented at most
/// three spaces) that rustdoc treats as Rust: those whose info string is
/// empty, holds `rust`, or holds only rustdoc attributes. Returns an error
/// naming the line of any indented code block.
fn rust_blocks(markdown: &str) -> Result<Vec<RustBlock<'_>>, String> {
    let mut blocks = Vec::new();
    let mut previous_blank = true;
    let mut lines = markdown.lines().enumerate();
    while let Some((index, line)) = lines.next() {
        let indent = line.len() - line.trim_start_matches(' ').len();
        let opener = line.trim_start_matches(' ');
        let fence = ["```", "~~~"]
            .into_iter()
            .find(|f| indent <= 3 && opener.starts_with(f));
        let Some(fence) = fence else {
            if previous_blank
                && !line.trim().is_empty()
                && (indent >= 4 || opener.starts_with('\t'))
            {
                return Err(format!(
                    "README.md line {}: an indented code block, which rustdoc runs as Rust; \
                     use a fenced block instead",
                    index + 1
                ));
            }
            previous_blank = line.trim().is_empty();
            continue;
        };
        let info = opener
            .trim_start_matches(fence.chars().next().unwrap())
            .trim();
        let body: Vec<&str> = lines
            .by_ref()
            .map(|(_, l)| l)
            .take_while(|l| !l.trim_start().starts_with(fence))
            .collect();
        previous_blank = false;
        let mut tokens = info_tokens(info).peekable();
        let is_rust = tokens.peek().is_none()
            || info_tokens(info).any(|t| t == "rust")
            || tokens.all(|t| RUSTDOC_ATTRIBUTES.contains(&t) || t.starts_with("ignore-"));
        if is_rust {
            blocks.push(RustBlock {
                line: index + 1,
                info,
                body,
            });
        }
    }
    Ok(blocks)
}

/// Whether rustdoc hides or rewrites `line` before compiling the block.
fn rustdoc_rewrites(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed == "#" || trimmed.starts_with("# ") || trimmed.starts_with("##")
}

/// Whether `code` declares `fn main` outside any brace, string literal or
/// comment, which is what makes rustdoc compile it without a wrapper.
fn has_top_level_fn_main(code: &str) -> bool {
    let bytes = code.as_bytes();
    let mut depth = 0usize;
    let mut i = 0;
    while i < bytes.len() {
        let rest = &code[i..];
        if rest.starts_with("//") {
            i += rest.find('\n').unwrap_or(rest.len());
        } else if rest.starts_with("/*") {
            i += rest.find("*/").map_or(rest.len(), |e| e + 2);
        } else if let Some(hashes) = rest
            .strip_prefix('r')
            .map(|r| r.len() - r.trim_start_matches('#').len())
            .filter(|&h| rest[1 + h..].starts_with('"'))
        {
            let close = format!("\"{}", "#".repeat(hashes));
            let start = 2 + hashes;
            i += start
                + rest[start..]
                    .find(&close)
                    .map_or(rest.len(), |e| e + close.len());
        } else if rest.starts_with('"') {
            let mut j = 1;
            while j < rest.len() && rest.as_bytes()[j] != b'"' {
                j += if rest.as_bytes()[j] == b'\\' { 2 } else { 1 };
            }
            i += j + 1;
        } else if ["'{'", "'}'", "'\"'"].iter().any(|c| rest.starts_with(c)) {
            i += 3;
        } else {
            match bytes[i] {
                b'{' => depth += 1,
                b'}' => depth = depth.saturating_sub(1),
                _ => {}
            }
            let at_word_start =
                i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
            if depth == 0 && at_word_start && rest.starts_with("fn main") {
                let after = rest["fn main".len()..].trim_start();
                if after.starts_with('(') {
                    return true;
                }
            }
            i += rest.chars().next().map_or(1, char::len_utf8);
        }
    }
    false
}

/// Returns why `block` does not run as written, or `None` if it does.
fn block_problem(block: &RustBlock<'_>) -> Option<String> {
    if let Some(attr) =
        info_tokens(block.info).find(|t| !(*t == "rust" || t.starts_with("edition")))
    {
        return Some(format!(
            "README.md line {}: with the `{attr}` attribute, rustdoc does not run the block \
             as a plain `rust` program",
            block.line
        ));
    }
    for (offset, line) in block.body.iter().enumerate() {
        if rustdoc_rewrites(line) {
            return Some(format!(
                "README.md line {}: rustdoc hides or rewrites this line, so the block shown \
                 differs from the doctest: {line:?}",
                block.line + 1 + offset
            ));
        }
    }
    if !has_top_level_fn_main(&block.body.join("\n")) {
        return Some(format!(
            "README.md line {}: the block has no top-level `fn main`, so rustdoc wraps it in \
             one and the block shown is not a complete program",
            block.line
        ));
    }
    None
}

#[test]
fn readme_rust_blocks_run_as_written() {
    let blocks = rust_blocks(README).unwrap_or_else(|e| panic!("{e}"));
    assert!(
        !blocks.is_empty(),
        "README.md has no Rust code block for ReadmeDoctests to run"
    );
    for block in &blocks {
        if let Some(problem) = block_problem(block) {
            panic!("{problem}");
        }
    }
}

#[test]
fn rust_blocks_finds_the_fences_rustdoc_runs() {
    let markdown = "```rust\nfn main() {}\n```\n\n```text\n# not rust\n```\n\n```\nx\n```\n\n\
                    ~~~rust\nx\n~~~\n\n```rust,foo\nx\n```\n\n   ```no_run\nx\n```\n\n```sh\nx\n```\n";
    let lines: Vec<usize> = rust_blocks(markdown)
        .unwrap()
        .iter()
        .map(|b| b.line)
        .collect();
    assert_eq!(lines, [1, 9, 13, 17, 21]);
}

#[test]
fn rust_blocks_rejects_an_indented_code_block() {
    let err = rust_blocks("Text.\n\n    fn main() {}\n").unwrap_err();
    assert!(
        err.starts_with("README.md line 3: an indented code block"),
        "{err}"
    );
    let err = rust_blocks("Text.\n\n\tfn main() {}\n").unwrap_err();
    assert!(
        err.starts_with("README.md line 3: an indented code block"),
        "{err}"
    );
    assert!(rust_blocks("Text\n    continued.\n- item\n  more\n").is_ok());
}

#[test]
fn rustdoc_rewrites_matches_hidden_and_escaped_lines() {
    for line in [
        "#",
        "# Ok::<(), E>(())",
        "    # let x = 1;",
        "##[derive(Debug)]",
    ] {
        assert!(rustdoc_rewrites(line), "{line:?}");
    }
    for line in [
        "#[derive(Debug)]",
        "#![allow(unused)]",
        "#\tx",
        "let s = \"# x\";",
        "",
    ] {
        assert!(!rustdoc_rewrites(line), "{line:?}");
    }
}

#[test]
fn has_top_level_fn_main_ignores_strings_comments_and_bodies() {
    for code in [
        "use x;\n\nfn main() -> Result<(), E> {\n    Ok(())\n}",
        "fn main () {}",
        "let c = '{';\nlet q = '\"';\nfn main() {}",
    ] {
        assert!(has_top_level_fn_main(code), "{code:?}");
    }
    for code in [
        "let s = r#\"\nfn main() {}\n\"#;",
        "let s = r\"fn main() {}\";",
        "let s = \"\\\" fn main() {}\";",
        "// fn main() {}\nlet x = 1;",
        "/* fn main() {} */",
        "fn run() {\n    fn main() {}\n}",
        "fn main_loop() {}",
        "fn not_main() {}",
    ] {
        assert!(!has_top_level_fn_main(code), "{code:?}");
    }
}

#[test]
fn block_problem_rejects_blocks_that_do_not_run_as_written() {
    let block = |info, body: &[&'static str]| RustBlock {
        line: 1,
        info,
        body: body.to_vec(),
    };
    let main = ["fn main() {}"];
    assert_eq!(block_problem(&block("rust", &main)), None);
    assert_eq!(block_problem(&block("", &main)), None);
    assert_eq!(block_problem(&block("rust,edition2021", &main)), None);
    for info in [
        "rust,ignore",
        "rust ignore",
        "ignore",
        "rust,no_run",
        "rust,should_panic",
        "compile_fail",
    ] {
        let problem = block_problem(&block(info, &main)).unwrap();
        assert!(
            problem.contains("does not run the block"),
            "{info:?}: {problem}"
        );
    }
    let problem = block_problem(&block("rust", &["fn main() {", "# let x = 1;", "}"])).unwrap();
    assert!(
        problem.starts_with("README.md line 3: rustdoc hides"),
        "{problem}"
    );
    let problem = block_problem(&block("rust", &["let x = f()?;"])).unwrap();
    assert!(problem.contains("no top-level `fn main`"), "{problem}");
    let problem = block_problem(&block("rust", &["let s = r#\"", "fn main() {}", "\"#;"])).unwrap();
    assert!(problem.contains("no top-level `fn main`"), "{problem}");
}
