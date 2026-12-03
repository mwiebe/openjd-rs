// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Checks that each Rust block in `README.md` is a complete program that
//! rustdoc compiles as shown, so a reader can paste it into `src/main.rs`.
//!
//! `ReadmeDoctests` in `src/lib.rs` makes `cargo test --doc` compile and run
//! the README's Rust blocks, but rustdoc first rewrites a block: it hides
//! lines starting with `# ` from the rendered page but still compiles them,
//! turns `##` into `#`, and wraps the block in a `fn main` unless the block
//! parses as items that include one. A block that relies on any of that
//! passes its doctest while the text on GitHub and crates.io does not
//! compile.
//!
//! The blocks come from `pulldown-cmark`, the Markdown parser rustdoc uses,
//! with the extensions rustdoc enables for doc text. rustdoc links its own
//! version of the crate (0.11 in Rust 1.99), so on malformed Markdown, such
//! as a block quote indented by a tab, or a task-list marker or link
//! reference definition followed by a whitespace-only line and an HTML line,
//! the two can disagree about where a code block is. Then this test may
//! reject a block rustdoc does not run, or miss one rustdoc runs; in the
//! cases found, GitHub shows no code block there either.
//!
//! Every code block must have the info string exactly `rust` or a language
//! from [`OTHER_LANGUAGES`]: an indented block, an empty info string, or
//! rustdoc attributes such as `ignore` or `no_run` would make rustdoc skip
//! the block, only compile it, or decide by rules this test does not repeat. Each `rust` block must have no line rustdoc hides or rewrites,
//! and must parse with `syn` as a file whose items include `fn main`, so
//! rustdoc compiles it without a wrapper. The remaining rewrites (lint
//! `allow` attributes and an `extern crate openjd_model;`) don't change
//! whether the block compiles in a crate that depends on `openjd-model`.

use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};

const README: &str = include_str!("../../README.md");

/// Fence languages that rustdoc does not run as Rust.
const OTHER_LANGUAGES: &[&str] = &["text", "console", "sh", "yaml", "json", "toml"];

/// A code block of a Markdown document whose info string is `rust`.
#[derive(Debug, PartialEq)]
struct RustBlock {
    /// 1-based line number of the opening fence.
    line: usize,
    code: String,
}

/// Returns the `rust` code blocks of `markdown`, or why a code block
/// has a form this test does not accept.
fn rust_blocks(markdown: &str) -> Result<Vec<RustBlock>, String> {
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_SMART_PUNCTUATION;
    let line_of = |offset: usize| markdown[..offset].matches('\n').count() + 1;
    let mut blocks = Vec::new();
    let mut open: Option<RustBlock> = None;
    for (event, range) in Parser::new_ext(markdown, options).into_offset_iter() {
        match event {
            Event::Start(Tag::CodeBlock(kind)) => {
                let line = line_of(range.start);
                match kind {
                    CodeBlockKind::Fenced(info) if &*info == "rust" => {
                        open = Some(RustBlock {
                            line,
                            code: String::new(),
                        });
                    }
                    CodeBlockKind::Fenced(info) if OTHER_LANGUAGES.contains(&&*info) => {}
                    CodeBlockKind::Fenced(info) => {
                        return Err(format!(
                            "README.md line {line}: a code block with the info string {:?}; give \
                             Rust the info string exactly `rust`, or use a language from \
                             OTHER_LANGUAGES",
                            &*info
                        ));
                    }
                    CodeBlockKind::Indented => {
                        return Err(format!(
                            "README.md line {line}: an indented code block, which rustdoc runs \
                             as Rust; fence it as ```rust"
                        ));
                    }
                }
            }
            Event::Text(text) => {
                if let Some(block) = &mut open {
                    block.code.push_str(&text);
                }
            }
            Event::End(TagEnd::CodeBlock) => blocks.extend(open.take()),
            _ => {}
        }
    }
    Ok(blocks)
}

/// Whether rustdoc hides or rewrites `line` before compiling the block.
/// rustdoc trims the line at both ends before it looks for `#`, so `#`
/// followed only by whitespace is hidden too.
fn rustdoc_rewrites(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed == "#" || trimmed.starts_with("# ") || trimmed.starts_with("##")
}

/// Returns why rustdoc does not compile `block` as written, or `None` if it
/// does.
fn block_problem(block: &RustBlock) -> Option<String> {
    for (offset, line) in block.code.lines().enumerate() {
        if rustdoc_rewrites(line) {
            return Some(format!(
                "README.md line {}: rustdoc hides or rewrites this line, so the block shown \
                 differs from the doctest: {line:?}",
                block.line + 1 + offset
            ));
        }
    }
    let has_main = syn::parse_file(&block.code).is_ok_and(|file| {
        file.items
            .iter()
            .any(|item| matches!(item, syn::Item::Fn(f) if f.sig.ident == "main"))
    });
    (!has_main).then(|| {
        format!(
            "README.md line {}: the block does not parse as items that include `fn main`, \
             so rustdoc wraps it in one and the block shown is not a complete program",
            block.line
        )
    })
}

#[test]
fn readme_rust_blocks_are_compiled_as_written() {
    let blocks = rust_blocks(README).unwrap_or_else(|e| panic!("{e}"));
    assert!(
        !blocks.is_empty(),
        "README.md has no ```rust block for ReadmeDoctests to run"
    );
    for block in &blocks {
        if let Some(problem) = block_problem(block) {
            panic!("{problem}");
        }
    }
}

#[test]
fn rust_blocks_returns_rust_fences_and_skips_other_languages() {
    let markdown = "Text\n\n```rust\nfn main() {}\n```\n\n```text\n# x\n```\n\n\
                    > ```rust\n> use a;\n> ```\n\n<!--\n```rust\nhidden\n```\n-->\n\n\
                    Note[^1].\n\n[^1]: ```rust\n    # x\n    ```\n\n~~~~rust\nfn f() {}\n~~~~\n\n```rust\n```\n";
    let blocks = rust_blocks(markdown).unwrap();
    assert_eq!(
        blocks,
        [
            RustBlock {
                line: 3,
                code: "fn main() {}\n".into()
            },
            RustBlock {
                line: 11,
                code: "use a;\n".into()
            },
            RustBlock {
                line: 23,
                code: "# x\n".into()
            },
            RustBlock {
                line: 27,
                code: "fn f() {}\n".into()
            },
            RustBlock {
                line: 31,
                code: String::new()
            },
        ]
    );
}

#[test]
fn rust_blocks_rejects_blocks_rustdoc_does_not_run_as_shown() {
    let info = |info: &str| {
        format!(
            "a code block with the info string {info:?}; give Rust the info string exactly \
             `rust`, or use a language from OTHER_LANGUAGES"
        )
    };
    let indented =
        "an indented code block, which rustdoc runs as Rust; fence it as ```rust".to_string();
    for (markdown, line, message) in [
        ("```\nfn main() {}\n```\n", 1, info("")),
        ("```rust,no_run\nx\n```\n", 1, info("rust,no_run")),
        ("```rust ignore\nx\n```\n", 1, info("rust ignore")),
        ("```ignore,foo\nx\n```\n", 1, info("ignore,foo")),
        ("~~~edition2021\nx\n~~~\n", 1, info("edition2021")),
        ("Text.\n\n    fn main() {}\n", 3, indented.clone()),
        ("# Heading\n    fn main() {}\n", 2, indented.clone()),
        ("-     let x = 1;\n", 1, indented.clone()),
        (">     let x = 1;\n", 1, indented.clone()),
    ] {
        let err = rust_blocks(markdown).unwrap_err();
        assert_eq!(
            err,
            format!("README.md line {line}: {message}"),
            "{markdown:?}"
        );
    }
}

#[test]
fn rustdoc_rewrites_matches_hidden_and_escaped_lines() {
    for line in [
        "#",
        "# Ok::<(), E>(())",
        "    # let x = 1;",
        "##[derive(Debug)]",
        "#\t",
        "# \t",
        "#\u{a0}",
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
fn block_problem_requires_items_with_fn_main_and_no_rewritten_lines() {
    let block = |code: &str| RustBlock {
        line: 1,
        code: code.into(),
    };
    for ok in [
        "fn main() {}\n",
        "use a::b;\n\n// Comment.\nfn main() -> Result<(), E> {\n    let s = r#\"\n}\n\"#;\n    Ok(())\n}\n",
        "fn helper() {}\nfn main() {}\n",
    ] {
        assert_eq!(block_problem(&block(ok)), None, "{ok:?}");
    }
    assert_eq!(
        block_problem(&block("fn main() {\n# let x = 1;\n}\n")).unwrap(),
        "README.md line 3: rustdoc hides or rewrites this line, so the block shown differs \
         from the doctest: \"# let x = 1;\""
    );
    for wrapped in [
        "",
        "let x = f()?;\n",
        "fn main() {}\nlet x = 1;\n",
        "let s = r#\"\nfn main() {}\n\"#;\n",
        "let c = '\\\"'; let s = \"\nfn main() {}\n\";\n",
        "/* /* */\nfn main() {}\n*/\n",
        "fn run() {\n    fn main() {}\n}\n",
        "fn not_main() {}\n",
    ] {
        assert_eq!(
            block_problem(&block(wrapped)).unwrap(),
            "README.md line 1: the block does not parse as items that include `fn main`, so \
             rustdoc wraps it in one and the block shown is not a complete program",
            "{wrapped:?}"
        );
    }
}
