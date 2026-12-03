// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Checks that each Rust block in `README.md` is a complete program that
//! compiles and runs as shown, so a reader can paste it into `src/main.rs`.
//!
//! `ReadmeDoctests` in `src/lib.rs` makes `cargo test --doc` compile and run
//! the README's Rust blocks, but rustdoc first rewrites a block: it drops
//! lines starting with `# `, turns `##` into `#`, and wraps a block that has
//! no `fn main` in one. A block that relies on any of that passes its
//! doctest while the text on GitHub and crates.io does not compile.
//!
//! Rather than reproduce how rustdoc finds code blocks, these tests limit
//! `README.md` to a few forms whose handling is known:
//!
//! - every code fence starts at column 0 and opens with exactly
//!   ```` ```rust ```` or with ```` ``` ```` and a language from
//!   [`OTHER_LANGUAGES`], and closes with exactly ```` ``` ````;
//! - no other line contains ```` ``` ```` or `~~~`;
//! - outside a fence, no line (after any `>` quote markers) is indented by a
//!   tab or four or more spaces, so there are no indented code blocks. This
//!   also rejects an indented list paragraph.
//!
//! Each ```` ```rust ```` block must then have no line that rustdoc hides
//! or rewrites, and must contain only `use` lines, blank lines and `//`
//! comments before a line starting `fn main(`. That makes `fn main` the
//! block's first item, so rustdoc compiles the block without a wrapper, and
//! any statement outside `main` fails to compile in the doctest. The
//! remaining rewrites (lint `allow` attributes and an
//! `extern crate openjd_model;`) don't change whether the block compiles in
//! a crate that depends on `openjd-model`.

const README: &str = include_str!("../../README.md");

/// Fence languages that rustdoc does not run as Rust.
const OTHER_LANGUAGES: &[&str] = &["text", "console", "sh", "yaml", "json", "toml"];

#[derive(Debug)]
struct RustBlock<'a> {
    /// 1-based line number of the opening fence.
    line: usize,
    body: Vec<&'a str>,
}

/// Returns the ```` ```rust ```` blocks of `markdown`, or the first line that
/// breaks the rules in the module documentation.
fn rust_blocks(markdown: &str) -> Result<Vec<RustBlock<'_>>, String> {
    let mut blocks = Vec::new();
    let mut open: Option<RustBlock<'_>> = None;
    let mut in_other_fence = false;
    for (index, line) in markdown.lines().enumerate() {
        let number = index + 1;
        let fence_like = line.contains("```") || line.contains("~~~");
        if open.is_some() || in_other_fence {
            if line == "```" {
                blocks.extend(open.take());
                in_other_fence = false;
            } else if fence_like {
                return Err(format!(
                    "README.md line {number}: a fence marker inside a code block; close \
                     the block with exactly ```"
                ));
            } else if let Some(block) = &mut open {
                block.body.push(line);
            }
            continue;
        }
        if line == "```rust" {
            open = Some(RustBlock {
                line: number,
                body: Vec::new(),
            });
        } else if line
            .strip_prefix("```")
            .is_some_and(|lang| OTHER_LANGUAGES.contains(&lang))
        {
            in_other_fence = true;
        } else if fence_like {
            return Err(format!(
                "README.md line {number}: open a code block with exactly ```rust or \
                 ```<language> from OTHER_LANGUAGES, at column 0"
            ));
        } else {
            let content = unquote(line);
            let indent = content.len() - content.trim_start().len();
            if !content.trim().is_empty() && (indent >= 4 || content[..indent].contains('\t')) {
                return Err(format!(
                    "README.md line {number}: an indented line outside a code block, which \
                     Markdown may treat as an indented code block that rustdoc runs"
                ));
            }
        }
    }
    if let Some(block) = open {
        return Err(format!(
            "README.md line {}: the code block is never closed",
            block.line
        ));
    }
    Ok(blocks)
}

/// Returns `line` without its blockquote markers (`>` and one optional space
/// each), as Markdown reads the line's content.
fn unquote(line: &str) -> &str {
    let mut rest = line;
    loop {
        let trimmed = rest.trim_start_matches(' ');
        match trimmed.strip_prefix('>') {
            Some(after) if rest.len() - trimmed.len() <= 3 => {
                rest = after.strip_prefix(' ').unwrap_or(after);
            }
            _ => return rest,
        }
    }
}

/// Whether rustdoc hides or rewrites `line` before compiling the block.
fn rustdoc_rewrites(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed == "#" || trimmed.starts_with("# ") || trimmed.starts_with("##")
}

/// Whether `line` may come before `fn main` in a README block.
fn is_preamble(line: &str) -> bool {
    line.trim().is_empty()
        || line.starts_with("// ")
        || line.strip_prefix("use ").is_some_and(|path| {
            path.strip_suffix(';').is_some_and(|path| {
                path.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "_:{}, ".contains(c))
            })
        })
}

/// Returns why `block` is not compiled as written, or `None` if it is.
fn block_problem(block: &RustBlock<'_>) -> Option<String> {
    for (offset, line) in block.body.iter().enumerate() {
        if rustdoc_rewrites(line) {
            return Some(format!(
                "README.md line {}: rustdoc hides or rewrites this line, so the block shown \
                 differs from the doctest: {line:?}",
                block.line + 1 + offset
            ));
        }
    }
    match block.body.iter().find(|l| !is_preamble(l)) {
        Some(line) if line.starts_with("fn main(") => None,
        _ => Some(format!(
            "README.md line {}: the block must have only `use` lines, blank lines and `// ` \
             comments before `fn main(`; otherwise rustdoc may wrap it in a `fn main`, and the \
             block shown is not a complete program",
            block.line
        )),
    }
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
    let markdown = "Text\n\n```rust\nfn main() {}\n```\n\n```text\n# not rust\n    x\n```\n\n\
                    - item\n  more\n> quote\n>   three spaces\n    \n```rust\nuse a;\n```\n";
    let blocks = rust_blocks(markdown).unwrap();
    let found: Vec<(usize, Vec<&str>)> = blocks.iter().map(|b| (b.line, b.body.clone())).collect();
    assert_eq!(found, [(3, vec!["fn main() {}"]), (17, vec!["use a;"])]);
}

#[test]
fn rust_blocks_rejects_forms_it_cannot_check() {
    for (markdown, line, message) in [
        ("```\nfn main() {}\n```\n", 1, "open a code block"),
        (
            "```rust,no_run\nfn main() {}\n```\n",
            1,
            "open a code block",
        ),
        (
            "```rust ignore\nfn main() {}\n```\n",
            1,
            "open a code block",
        ),
        ("```foo\nx\n```\n", 1, "open a code block"),
        ("~~~rust\nfn main() {}\n~~~\n", 1, "open a code block"),
        ("  ```rust\nfn main() {}\n```\n", 1, "open a code block"),
        ("> ```rust\n> x\n> ```\n", 1, "open a code block"),
        ("Use ``` for code.\n", 1, "open a code block"),
        ("```rust\nx\n```text\n```\n", 3, "a fence marker inside"),
        (
            "```rust\nfn main() {}\n",
            1,
            "the code block is never closed",
        ),
        ("Text.\n\n    fn main() {}\n", 3, "an indented line"),
        ("# Heading\n    fn main() {}\n", 2, "an indented line"),
        ("```text\nx\n```\n    fn main() {}\n", 4, "an indented line"),
        ("Text.\n\n\tfn main() {}\n", 3, "an indented line"),
        (">     fn main() {}\n", 1, "an indented line"),
        ("> >     fn main() {}\n", 1, "an indented line"),
        ("    > x\n", 1, "an indented line"),
        ("Text\n    continued.\n", 2, "an indented line"),
    ] {
        let err = rust_blocks(markdown).unwrap_err();
        let prefix = format!("README.md line {line}: {message}");
        assert!(err.starts_with(&prefix), "{markdown:?}: {err}");
    }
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
fn block_problem_requires_fn_main_first_and_no_rewritten_lines() {
    let block = |body: &[&'static str]| RustBlock {
        line: 1,
        body: body.to_vec(),
    };
    for ok in [
        &["fn main() {}"][..],
        &[
            "use a::b;",
            "use a::{B, C};",
            "",
            "// Comment.",
            "fn main() -> Result<(), E> {",
            "    Ok(())",
            "}",
        ],
    ] {
        assert_eq!(block_problem(&block(ok)), None, "{ok:?}");
    }
    let problem = block_problem(&block(&["fn main() {", "# let x = 1;", "}"])).unwrap();
    assert!(
        problem.starts_with("README.md line 3: rustdoc hides"),
        "{problem}"
    );
    for wrapped in [
        &[][..],
        &["let x = f()?;"],
        &["let s = r#\"", "fn main() {}", "\"#;"],
        &["let c = '\"'; let s = \"", "fn main() {}", "\";"],
        &["/* /* */", "fn main() {}", "*/"],
        &["use a; let s = \"", "fn main() {}", "\";"],
        &["use a; let s = \"x;", "fn main() {}", "\";"],
        &["fn run() {}", "fn main() {}"],
        &["fn not_main() {}"],
        &["    fn main() {}"],
    ] {
        let problem = block_problem(&block(wrapped)).unwrap();
        assert!(
            problem.contains("before `fn main(`"),
            "{wrapped:?}: {problem}"
        );
    }
}
