// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Checks that each Rust block in `README.md` is a complete program that
//! compiles as shown, so a reader can paste it into `src/main.rs`.
//!
//! `ReadmeDoctests` in `src/lib.rs` makes `cargo test --doc` compile and run
//! these blocks, but rustdoc first rewrites a block: it drops lines starting
//! with `# `, turns `##` into `#`, and wraps a block that has no `fn main`
//! in one. A block that relies on any of that passes its doctest while the
//! text on GitHub and crates.io does not compile. These tests reject those
//! blocks, so what rustdoc compiles is the block as written. The remaining
//! rewrites (lint `allow` attributes and an `extern crate openjd_model;`)
//! don't change whether the block compiles in a crate that depends on
//! `openjd-model`.

const README: &str = include_str!("../../README.md");

/// Attributes rustdoc accepts in a code block's info string without treating
/// the block as another language.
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

struct RustBlock<'a> {
    /// 1-based line number of the opening fence.
    line: usize,
    info: &'a str,
    body: Vec<&'a str>,
}

/// Returns the fenced code blocks that rustdoc treats as Rust: those whose
/// info string is empty or holds only rustdoc attributes.
fn rust_blocks(markdown: &str) -> Vec<RustBlock<'_>> {
    let mut blocks = Vec::new();
    let mut lines = markdown.lines().enumerate();
    while let Some((index, line)) = lines.next() {
        let Some(info) = line.trim_start().strip_prefix("```") else {
            continue;
        };
        let info = info.trim();
        let body: Vec<&str> = lines
            .by_ref()
            .map(|(_, l)| l)
            .take_while(|l| !l.trim_start().starts_with("```"))
            .collect();
        let is_rust = info
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|t| !t.is_empty())
            .all(|t| RUSTDOC_ATTRIBUTES.contains(&t) || t.starts_with("ignore-"));
        if is_rust {
            blocks.push(RustBlock {
                line: index + 1,
                info,
                body,
            });
        }
    }
    blocks
}

/// Whether rustdoc hides or rewrites `line` before compiling the block.
fn rustdoc_rewrites(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed == "#"
        || trimmed.starts_with("# ")
        || trimmed.starts_with("#\t")
        || trimmed.starts_with("##")
}

#[test]
fn readme_has_a_rust_example() {
    assert!(
        !rust_blocks(README).is_empty(),
        "README.md has no Rust code block for ReadmeDoctests to run"
    );
}

#[test]
fn readme_rust_blocks_are_compiled_as_written() {
    for block in rust_blocks(README) {
        assert!(
            !block
                .info
                .split(',')
                .any(|t| t.trim().starts_with("ignore")),
            "README.md line {}: a block marked `{}` is never compiled",
            block.line,
            block.info
        );
        for (offset, line) in block.body.iter().enumerate() {
            assert!(
                !rustdoc_rewrites(line),
                "README.md line {}: rustdoc hides or rewrites this line, so the block \
                 shown differs from the doctest: {line:?}",
                block.line + 1 + offset
            );
        }
        assert!(
            block.body.iter().any(|l| l.starts_with("fn main(")),
            "README.md line {}: the block has no top-level `fn main`, so rustdoc wraps it \
             in one and the block shown is not a complete program",
            block.line
        );
    }
}

#[test]
fn rust_blocks_finds_only_rust_fences() {
    let markdown = "```rust\nfn main() {}\n```\n\n```text\n# not rust\n```\n\n```\nfn main() {}\n```\n\n```rust,no_run\nfn main() {}\n```\n";
    let lines: Vec<usize> = rust_blocks(markdown).iter().map(|b| b.line).collect();
    assert_eq!(lines, [1, 9, 13]);
}

#[test]
fn rustdoc_rewrites_matches_hidden_and_escaped_lines() {
    for line in [
        "#",
        "# Ok::<(), E>(())",
        "    # let x = 1;",
        "#\tx",
        "##[derive(Debug)]",
    ] {
        assert!(rustdoc_rewrites(line), "{line:?}");
    }
    for line in [
        "#[derive(Debug)]",
        "#![allow(unused)]",
        "let s = \"# x\";",
        "",
    ] {
        assert!(!rustdoc_rewrites(line), "{line:?}");
    }
}
