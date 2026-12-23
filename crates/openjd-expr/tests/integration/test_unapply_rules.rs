// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Reverse path mapping (`path_mapping::unapply_rules`), the reference inverse
//! of RFC 0012 §Path values (CONTROL_FLOW). See
//! `specs/expr/path-mapping.md` § Reverse mapping.

use openjd_expr::path_mapping::{
    unapply_rules, unapply_rules_with_source_format, PathFormat, PathMapper, PathMappingRule,
    UnmapError, MAX_PATH_LEN,
};

fn rule(format: PathFormat, src: &str, dst: &str) -> PathMappingRule {
    PathMappingRule {
        source_path_format: format,
        source_path: src.to_string(),
        destination_path: dst.to_string(),
    }
}

fn posix(src: &str, dst: &str) -> PathMappingRule {
    rule(PathFormat::Posix, src, dst)
}

fn windows(src: &str, dst: &str) -> PathMappingRule {
    rule(PathFormat::Windows, src, dst)
}

fn mapper(rules: &[PathMappingRule]) -> PathMapper {
    PathMapper::new(rules.to_vec()).expect("valid rules")
}

fn unmap_posix(rules: &[PathMappingRule], path: &str) -> Result<String, UnmapError> {
    unapply_rules(&mapper(rules), path, PathFormat::Posix)
}

fn unmap_windows(rules: &[PathMappingRule], path: &str) -> Result<String, UnmapError> {
    unapply_rules(&mapper(rules), path, PathFormat::Windows)
}

// Steps follow specs/expr/path-mapping.md § Reverse mapping.

// === Step 1: URIs pass through ===

#[test]
fn uri_is_unchanged_with_rules() {
    let rules = [rule(PathFormat::Uri, "s3://bucket/assets", "/mnt/assets")];
    assert_eq!(
        unmap_posix(&rules, "s3://bucket/assets/a.exr"),
        Ok("s3://bucket/assets/a.exr".to_string())
    );
}

#[test]
fn uri_is_unchanged_without_rules() {
    assert_eq!(
        unmap_windows(&[], "https://host/a/./b"),
        Ok("https://host/a/./b".to_string())
    );
}

#[test]
fn doubled_separator_drive_path_is_not_a_uri() {
    // `is_uri` needs a scheme of two or more characters, so `C://proj/a` is a
    // Windows drive path and is mapped back, not stored unchanged.
    let rules = [posix("/proj", "C:\\proj")];
    assert_eq!(
        unmap_windows(&rules, "C://proj/a"),
        Ok("/proj/a".to_string())
    );
}

// === Step 2: relative paths are invalid ===

#[test]
fn posix_relative_is_relative_error() {
    let rules = [posix("/src", "/dst")];
    assert_eq!(unmap_posix(&rules, "out/f.exr"), Err(UnmapError::Relative));
    assert_eq!(unmap_posix(&rules, "./out"), Err(UnmapError::Relative));
    assert_eq!(unmap_posix(&rules, ""), Err(UnmapError::Relative));
}

#[test]
fn relative_is_error_even_without_rules() {
    assert_eq!(unmap_posix(&[], "out/f.exr"), Err(UnmapError::Relative));
    assert_eq!(unmap_windows(&[], "out\\f.exr"), Err(UnmapError::Relative));
}

#[test]
fn posix_backslashes_are_not_a_unc_root() {
    // Under POSIX `\` is an ordinary character, so `\\srv\share` is relative.
    assert_eq!(
        unmap_posix(&[], "\\\\srv\\share\\f"),
        Err(UnmapError::Relative)
    );
}

#[test]
fn posix_drive_spelling_is_relative() {
    assert_eq!(unmap_posix(&[], "C:\\x"), Err(UnmapError::Relative));
}

#[test]
fn windows_non_absolute_forms_are_relative() {
    // Rooted without a drive (with one- and multi-character names),
    // drive-relative, bare drive, non-letter drive, UNC without a share, UNC
    // without a server, and UNC with an empty share (the server ends at the
    // first separator).
    for path in [
        "\\x\\f",
        "\\ab\\cd\\f",
        "/x/f",
        "C:x",
        "C:",
        "1:\\x",
        "\\\\srv",
        "\\\\srv\\",
        "\\\\\\share\\x",
        "\\\\srv\\\\share\\x",
    ] {
        assert_eq!(
            unmap_windows(&[], path),
            Err(UnmapError::Relative),
            "{path:?}"
        );
    }
}

#[test]
fn windows_absolute_forms_are_accepted() {
    for path in ["C:\\x", "c:/x", "C:\\", "\\\\srv\\share", "//srv/share/f"] {
        assert_eq!(unmap_windows(&[], path), Ok(path.to_string()), "{path:?}");
    }
}

#[test]
fn windows_mixed_separator_unc_is_absolute() {
    // The path `\/srv/sh/f` has the `PureWindowsPath` anchor `\\srv\sh\`.
    assert_eq!(
        unmap_windows(&[], "\\/srv/sh/f"),
        Ok("\\/srv/sh/f".to_string())
    );
    let rules = [posix("/p", "\\\\srv\\sh")];
    assert_eq!(unmap_windows(&rules, "\\/srv/sh/f"), Ok("/p/f".to_string()));
}

// === Step 3: no rules, absolute path returned unchanged ===

#[test]
fn no_rules_returns_absolute_path_unchanged_without_normalizing() {
    assert_eq!(
        unmap_posix(&[], "/a/./b/../c/"),
        Ok("/a/./b/../c/".to_string())
    );
}

// === Steps 4–5: candidates and the round trip ===

#[test]
fn rfc_conversion_table_row() {
    // RFC 0012 §Processing a directive conversion table: `P="/mnt/proj/shot01/out"`
    // is stored as `P:\shot01\out` with a rule from `P:\` (WINDOWS) to `/mnt/proj`.
    let rules = [windows("P:\\", "/mnt/proj")];
    assert_eq!(
        unmap_posix(&rules, "/mnt/proj/shot01/out"),
        Ok("P:\\shot01\\out".to_string())
    );
}

#[test]
fn root_source_path_with_no_remaining_components() {
    // No components remain, so the candidate is `source_path` itself, which
    // keeps its root separator. Forward mapping `P:\` gives `/mnt/proj/`, equal
    // to the reported path after normalization.
    let rules = [windows("P:\\", "/mnt/proj")];
    assert_eq!(unmap_posix(&rules, "/mnt/proj"), Ok("P:\\".to_string()));
    assert_eq!(unmap_posix(&rules, "/mnt/proj/"), Ok("P:\\".to_string()));
}

#[test]
fn source_path_without_trailing_separator_gets_one() {
    let rules = [windows("P:\\proj", "/mnt/proj")];
    assert_eq!(
        unmap_posix(&rules, "/mnt/proj/a/b"),
        Ok("P:\\proj\\a\\b".to_string())
    );
}

#[test]
fn rfc_nested_rule_example() {
    // RFC 0012 §Path values step 4: with `P:\` → `/mnt/p` and `P:\x` → `/data/x`,
    // `/mnt/p/x/f` can't be stored as `P:\x\f`, which maps forward to
    // `/data/x/f`. Rules listed as the Session sorts them (longest source first).
    let rules = [windows("P:\\x", "/data/x"), windows("P:\\", "/mnt/p")];
    assert_eq!(
        unmap_posix(&rules, "/mnt/p/x/f"),
        Err(UnmapError::NoRoundTrip)
    );
    assert_eq!(unmap_posix(&rules, "/data/x/f"), Ok("P:\\x\\f".to_string()));
    assert_eq!(
        unmap_posix(&rules, "/mnt/p/y/f"),
        Ok("P:\\y\\f".to_string())
    );
}

#[test]
fn uri_source_rule_gives_uri() {
    let rules = [rule(PathFormat::Uri, "s3://bucket/assets", "/mnt/assets")];
    assert_eq!(
        unmap_posix(&rules, "/mnt/assets/shots/a.exr"),
        Ok("s3://bucket/assets/shots/a.exr".to_string())
    );
    assert_eq!(
        unmap_posix(&rules, "/mnt/assets"),
        Ok("s3://bucket/assets".to_string())
    );
}

#[test]
fn uri_source_rule_joins_with_slash_on_windows_worker() {
    let rules = [rule(PathFormat::Uri, "s3://bucket", "D:\\assets")];
    assert_eq!(
        unmap_windows(&rules, "D:\\assets\\shots\\a.exr"),
        Ok("s3://bucket/shots/a.exr".to_string())
    );
}

#[test]
fn path_outside_every_destination_is_no_round_trip() {
    // The usual case: a path under the Session Working Directory.
    let rules = [windows("P:\\", "/mnt/proj")];
    assert_eq!(
        unmap_posix(&rules, "/tmp/session-1/out.exr"),
        Err(UnmapError::NoRoundTrip)
    );
}

#[test]
fn destination_matches_only_on_component_boundary() {
    let rules = [windows("P:\\", "/mnt/proj")];
    assert_eq!(
        unmap_posix(&rules, "/mnt/projX/a"),
        Err(UnmapError::NoRoundTrip)
    );
}

#[test]
fn reported_path_is_normalized() {
    // `.` and empty components are dropped; `..` is kept (next test).
    let rules = [windows("P:\\", "/mnt/proj")];
    assert_eq!(
        unmap_posix(&rules, "/mnt/proj/./a//b/"),
        Ok("P:\\a\\b".to_string())
    );
}

/// RFC 0012 §Path values: `..` components are kept, not collapsed, as
/// forward mapping keeps them, because the component before one may be a
/// symbolic link. The examples are the RFC's, with `/s` → `/mnt/p`.
#[test]
fn dotdot_is_kept_not_collapsed() {
    let rules = [posix("/s", "/mnt/p")];
    // Collapsed, `/mnt/x/../p/f` would be `/mnt/p/f`, stored as `/s/f`. Kept,
    // it starts with `mnt`, `x`, so no destination is a prefix of it.
    assert_eq!(
        unmap_posix(&rules, "/mnt/x/../p/f"),
        Err(UnmapError::NoRoundTrip)
    );
    // Under the destination, the `..` is carried into the stored form, which
    // maps forward to the reported path as written.
    assert_eq!(
        unmap_posix(&rules, "/mnt/p/l/../f"),
        Ok("/s/l/../f".to_string())
    );
    assert_eq!(
        unmap_posix(&rules, "/mnt/p/../other/b"),
        Ok("/s/../other/b".to_string())
    );
    // A `..` directly below the root is a component too.
    assert_eq!(
        unmap_posix(&rules, "/../mnt/p/b"),
        Err(UnmapError::NoRoundTrip)
    );
    // In a destination, `..` is kept as well: `/mnt/q/../p` is not `/mnt/p`.
    let rules = [posix("/s", "/mnt/q/../p")];
    assert_eq!(
        unmap_posix(&rules, "/mnt/p/f"),
        Err(UnmapError::NoRoundTrip)
    );
    assert_eq!(unmap_posix(&rules, "/mnt/q/../p/f"), Ok("/s/f".to_string()));
}

/// A `..` in the components after a Windows destination is carried into a
/// POSIX stored form with `/`, and one in a Windows worker path is kept too.
#[test]
fn windows_dotdot_is_kept_not_collapsed() {
    let rules = [windows("P:\\", "/mnt/proj")];
    assert_eq!(
        unmap_posix(&rules, "/mnt/proj/a/../b"),
        Ok("P:\\a\\..\\b".to_string())
    );
    let rules = [posix("/proj", "C:\\proj")];
    assert_eq!(
        unmap_windows(&rules, "C:\\proj\\a\\..\\b"),
        Ok("/proj/a/../b".to_string())
    );
    // Below the drive's root, `..` does not disappear either.
    assert_eq!(
        unmap_windows(&rules, "C:\\..\\proj\\a"),
        Err(UnmapError::NoRoundTrip)
    );
}

#[test]
fn destination_path_is_normalized() {
    // Forward mapping with this rule gives `/mnt/./proj//b` (it does not
    // normalize), which still compares equal to `/mnt/proj/b`.
    let rules = [windows("P:\\", "/mnt/./proj/")];
    assert_eq!(unmap_posix(&rules, "/mnt/proj/b"), Ok("P:\\b".to_string()));
}

#[test]
fn posix_worker_compares_case_sensitively() {
    let rules = [windows("P:\\", "/mnt/proj")];
    assert_eq!(
        unmap_posix(&rules, "/MNT/proj/a"),
        Err(UnmapError::NoRoundTrip)
    );
}

#[test]
fn posix_worker_leading_slashes_fold_to_one_root() {
    // POSIX's implementation-defined `//` root is folded into `/`, so a
    // reported `//x` or `///x` matches a destination under `/`.
    let rules = [windows("P:\\", "/mnt/proj")];
    assert_eq!(unmap_posix(&rules, "//mnt/proj/a"), Ok("P:\\a".to_string()));
    assert_eq!(
        unmap_posix(&rules, "///mnt/proj/a"),
        Ok("P:\\a".to_string())
    );
}

#[test]
fn posix_root_destination_round_trips() {
    // Forward mapping onto a root destination gives `//a/b` (it appends a
    // separator after one), which must compare equal to the reported `/a/b`.
    let rules = [windows("P:\\", "/")];
    assert_eq!(unmap_posix(&rules, "/a/b"), Ok("P:\\a\\b".to_string()));
    assert_eq!(unmap_posix(&rules, "/"), Ok("P:\\".to_string()));
    let rules = [posix("/proj", "/")];
    assert_eq!(unmap_posix(&rules, "/a"), Ok("/proj/a".to_string()));
}

#[test]
fn windows_root_destinations_round_trip() {
    let rules = [posix("/proj", "C:\\")];
    assert_eq!(
        unmap_windows(&rules, "C:\\a\\b"),
        Ok("/proj/a/b".to_string())
    );
    let rules = [posix("/proj", "\\\\srv\\share\\")];
    assert_eq!(
        unmap_windows(&rules, "\\\\SRV\\share\\a"),
        Ok("/proj/a".to_string())
    );
}

#[test]
fn posix_round_trip_compares_case_sensitively() {
    // The candidate `/s/f` maps forward through the first rule to `/M/c/f`,
    // which differs from the reported `/m/c/f` only in case.
    let rules = [posix("/s/f", "/M/c/f"), posix("/s", "/m/c")];
    assert_eq!(unmap_posix(&rules, "/m/c/f"), Err(UnmapError::NoRoundTrip));
}

#[test]
fn posix_destination_matching_is_case_sensitive() {
    // Only destination matching decides: `/M/Q` must not match `/m/q/f`, or
    // its candidate `S3://B/f` would be tried first (equal length, listed
    // first), and it would pass the round trip, because the second rule (its
    // scheme and authority compare case-insensitively) maps it forward to
    // `/m/q/f`.
    let rules = [
        rule(PathFormat::Uri, "S3://B/", "/M/Q"),
        rule(PathFormat::Uri, "s3://b", "/m/q"),
    ];
    assert_eq!(unmap_posix(&rules, "/m/q/f"), Ok("s3://b/f".to_string()));
}

#[test]
fn posix_worker_splits_components_on_slash_only() {
    // Under POSIX `proj\x` is one directory name, so `/mnt/proj\x/f` is not
    // under `/mnt/proj`.
    let rules = [posix("/proj", "/mnt/proj")];
    assert_eq!(
        unmap_posix(&rules, "/mnt/proj\\x/f"),
        Err(UnmapError::NoRoundTrip)
    );
}

#[test]
fn round_trip_compares_anchors() {
    // The candidate `s3://bk/a` matches no rule (forward `apply_uri` does not
    // match under a source ending in `/`), so it maps forward to itself. Its
    // parts equal the reported path's, but its anchor (none) does not (`/`).
    let rules = [rule(PathFormat::Uri, "s3://bk/", "/s3:/bk")];
    assert_eq!(
        unmap_posix(&rules, "/s3:/bk/a"),
        Err(UnmapError::NoRoundTrip)
    );
}

/// RFC 0012 §Path values: Windows paths compare case-insensitively, the way
/// Windows compares file names, as forward matching does (the Windows
/// uppercase table, not ASCII-only folding).
#[test]
fn windows_case_folding_uses_the_windows_uppercase_table() {
    let rules = [posix("/p", "C:\\Proj\\\u{c4}")];
    assert_eq!(
        unmap_windows(&rules, "c:\\proj\\\u{e4}\\f"),
        Ok("/p/f".to_string())
    );
    // The UNC server and share fold the same way.
    let rules = [posix("/p", "\\\\\u{c4}\\S")];
    assert_eq!(
        unmap_windows(&rules, "\\\\\u{e4}\\s\\f"),
        Ok("/p/f".to_string())
    );
    // The table is not a Unicode case folding: `ß` does not match `SS`, and
    // the Kelvin sign (U+212A) does not match `K`, though Unicode lowercases
    // it to `k`.
    let rules = [posix("/p", "C:\\SS")];
    assert_eq!(
        unmap_windows(&rules, "C:\\\u{df}\\f"),
        Err(UnmapError::NoRoundTrip)
    );
    let rules = [posix("/p", "C:\\K")];
    assert_eq!(
        unmap_windows(&rules, "C:\\\u{212a}\\f"),
        Err(UnmapError::NoRoundTrip)
    );
}

#[test]
fn windows_worker_compares_case_insensitively_with_both_separators() {
    let rules = [posix("/home/u", "C:\\Users\\U")];
    // Remaining components keep the reported spelling.
    assert_eq!(
        unmap_windows(&rules, "c:/users/u/Docs\\f.txt"),
        Ok("/home/u/Docs/f.txt".to_string())
    );
}

#[test]
fn windows_worker_unc_destination() {
    let rules = [posix("/proj", "\\\\fs\\Share\\proj")];
    assert_eq!(
        unmap_windows(&rules, "//FS/share/proj/a/b"),
        Ok("/proj/a/b".to_string())
    );
    // Both the share and the server must match.
    assert_eq!(
        unmap_windows(&rules, "\\\\fs\\other\\proj\\a"),
        Err(UnmapError::NoRoundTrip)
    );
    assert_eq!(
        unmap_windows(&rules, "\\\\other\\Share\\proj\\a"),
        Err(UnmapError::NoRoundTrip)
    );
}

#[test]
fn posix_relative_destination_never_matches() {
    // Forward mapping `/a/f` gives `dst/f`, not the reported `/dst/f`.
    let rules = [posix("/a", "dst")];
    assert_eq!(unmap_posix(&rules, "/dst/f"), Err(UnmapError::NoRoundTrip));
}

#[test]
fn windows_root_relative_destination_never_matches_drive_path() {
    // `\proj` has a root but no drive; its anchor `\` differs from `C:\`.
    let rules = [posix("/p", "\\proj")];
    assert_eq!(
        unmap_windows(&rules, "C:\\proj\\a"),
        Err(UnmapError::NoRoundTrip)
    );
}

#[test]
fn windows_drive_relative_destination_never_matches() {
    // `C:proj` is drive-relative; its anchor `C:` differs from `C:\`.
    let rules = [posix("/proj", "C:proj")];
    assert_eq!(
        unmap_windows(&rules, "C:\\proj\\a"),
        Err(UnmapError::NoRoundTrip)
    );
}

#[test]
fn windows_worker_drive_must_match() {
    let rules = [posix("/proj", "D:\\proj")];
    assert_eq!(
        unmap_windows(&rules, "C:\\proj\\a"),
        Err(UnmapError::NoRoundTrip)
    );
}

#[test]
fn uri_worker_format_is_treated_as_posix() {
    let rules = [posix("/a", "/M")];
    assert_eq!(
        unapply_rules(&mapper(&rules), "/m/f", PathFormat::Uri),
        Err(UnmapError::NoRoundTrip)
    );
    assert_eq!(
        unapply_rules(&mapper(&rules), "/M/f", PathFormat::Uri),
        Ok("/a/f".to_string())
    );
}

#[test]
fn posix_source_ending_in_backslash_gets_a_separator() {
    // Under POSIX `\` is not a separator, so `/src\` needs a `/` appended.
    let rules = [posix("/src\\", "/dst")];
    assert_eq!(unmap_posix(&rules, "/dst/f"), Ok("/src\\/f".to_string()));
}

#[test]
fn windows_source_ending_in_forward_slash_gets_no_extra_separator() {
    // `P:/` already ends with a Windows separator, so none is added.
    let rules = [windows("P:/", "/mnt/p")];
    assert_eq!(unmap_posix(&rules, "/mnt/p/a"), Ok("P:/a".to_string()));
}

// === Candidate order ===

#[test]
fn longest_destination_is_tried_first() {
    // Both candidates map back; the longer destination wins in either listed order.
    let a = posix("/proj/shots", "/dst/a");
    let b = posix("/other", "/dst");
    assert_eq!(
        unmap_posix(&[a.clone(), b.clone()], "/dst/a/f"),
        Ok("/proj/shots/f".to_string())
    );
    assert_eq!(
        unmap_posix(&[b, a], "/dst/a/f"),
        Ok("/proj/shots/f".to_string())
    );
}

#[test]
fn destination_length_is_counted_in_normalized_components() {
    // `/d/./b/` is longer as a string than `/d/b` but has the same components,
    // so the listed order decides.
    let x = posix("/x", "/d/b");
    let y = posix("/y", "/d/./b/");
    assert_eq!(
        unmap_posix(&[x.clone(), y.clone()], "/d/b/f"),
        Ok("/x/f".to_string())
    );
    assert_eq!(unmap_posix(&[y, x], "/d/b/f"), Ok("/y/f".to_string()));
}

#[test]
fn equal_destinations_are_tried_in_listed_order() {
    let x = posix("/x", "/dst");
    let y = posix("/y", "/dst");
    assert_eq!(
        unmap_posix(&[x.clone(), y.clone()], "/dst/f"),
        Ok("/x/f".to_string())
    );
    assert_eq!(unmap_posix(&[y, x], "/dst/f"), Ok("/y/f".to_string()));
}

#[test]
fn listed_order_breaks_ties_among_many_candidates() {
    // Enough candidates, with mixed destination depths, that an unstable sort
    // reorders equal lengths. No source nests in another, so their order
    // cannot change forward mapping.
    let depths = ["/dst", "/dst/f", "/dst/f/g"];
    let rules: Vec<PathMappingRule> = (0..300)
        .map(|i| posix(&format!("/s{i}"), depths[i % 3]))
        .collect();
    assert_eq!(unmap_posix(&rules, "/dst/f/g/h"), Ok("/s2/h".to_string()));
}

#[test]
fn later_rule_for_the_same_location_decides_the_round_trip() {
    // `P:\a` and `P:/a` name the same location, so the `PathMapper` keeps
    // only the later rule and maps `P:\a\f` forward to `/y/f`. The candidate
    // that the earlier rule gives for `/x/f` therefore does not round-trip,
    // which is why the round trip must use the Session's own mapper.
    let rules = [windows("P:\\a", "/x"), windows("P:/a", "/y")];
    assert_eq!(unmap_posix(&rules, "/x/f"), Err(UnmapError::NoRoundTrip));
    assert_eq!(unmap_posix(&rules, "/y/f"), Ok("P:/a\\f".to_string()));
}

#[test]
fn failing_candidate_falls_back_to_next() {
    // The longest-destination candidate `/s/f` maps forward through the nested
    // rule `/s/f` to `/elsewhere`, so the shorter destination's candidate wins.
    let rules = [
        posix("/s/f", "/elsewhere"),
        posix("/s", "/m/c"),
        posix("/t", "/m"),
    ];
    assert_eq!(unmap_posix(&rules, "/m/c/f"), Ok("/t/c/f".to_string()));
}

#[test]
fn forward_result_deeper_than_reported_is_rejected() {
    // The only candidate is `/a`, which maps forward to `/m/z`, a descendant
    // of the reported `/m`: the later rule for `/a` replaces the earlier one.
    let rules = [posix("/a", "/m"), posix("/a", "/m/z")];
    assert_eq!(unmap_posix(&rules, "/m"), Err(UnmapError::NoRoundTrip));
}

#[test]
fn forward_result_shallower_than_reported_is_rejected() {
    // The first candidate `/a/f` maps forward to `/m`, an ancestor of the
    // reported `/m/x/f`, so the second candidate is the answer.
    let rules = [posix("/a/f", "/m"), posix("/a", "/m/x")];
    assert_eq!(unmap_posix(&rules, "/m/x/f"), Ok("/a/f/x/f".to_string()));
}

// === Errors ===

#[test]
fn error_messages() {
    assert_eq!(
        UnmapError::Relative.to_string(),
        "the path is relative; a PATH value must be an absolute path or a URI"
    );
    assert_eq!(
        UnmapError::NoRoundTrip.to_string(),
        "no path mapping rule maps the path back to the submission path context, \
         so it names a location only this worker can see"
    );
    assert_eq!(
        UnmapError::TooLong.to_string(),
        "the path's form in the submission path context would be longer than 32768 bytes, \
         the most that path mapping handles"
    );
}

// === Paths longer than MAX_PATH_LEN ===

#[test]
fn candidate_at_max_path_len_maps_back_and_one_past_it_is_too_long() {
    let rules = [posix("/src", "/mnt/dst")];
    let fits = "a".repeat(MAX_PATH_LEN - "/src/".len());
    assert_eq!(
        unmap_posix(&rules, &format!("/mnt/dst/{fits}")),
        Ok(format!("/src/{fits}"))
    );
    let over = "a".repeat(MAX_PATH_LEN - "/src/".len() + 1);
    assert_eq!(
        unmap_posix(&rules, &format!("/mnt/dst/{over}")),
        Err(UnmapError::TooLong)
    );
}

#[test]
fn reported_path_longer_than_max_path_len_maps_back_to_a_short_form() {
    // Forward mapping takes inputs of at most MAX_PATH_LEN bytes, but its
    // result may be longer, so a long reported path can have a short stored
    // form.
    let dest = format!("/mnt/{}", "d".repeat(MAX_PATH_LEN - 10));
    let tail = "f".repeat(100);
    let reported = format!("{dest}/{tail}");
    assert!(reported.len() > MAX_PATH_LEN);
    let rules = [posix("/s", &dest)];
    assert_eq!(unmap_posix(&rules, &reported), Ok(format!("/s/{tail}")));
}

#[test]
fn reported_path_longer_than_max_path_len_is_unchanged_without_rules() {
    let long = format!("/out/{}", "a".repeat(MAX_PATH_LEN));
    assert_eq!(unmap_posix(&[], &long), Ok(long.clone()));
}

#[test]
fn candidate_longer_than_max_path_len_is_not_accepted_by_identity() {
    // The candidate `/m/a/...` from `/m` -> `/m` is the reported path itself,
    // one byte too long for forward mapping, which would return it unchanged.
    // Accepting it by identity would store a value that the Session's rules
    // send to `/elsewhere`.
    let reported = format!("/m/a/{}", "a".repeat(MAX_PATH_LEN - "/m/a/".len() + 1));
    let rules = [posix("/m", "/m"), posix("/m/a", "/elsewhere")];
    assert_eq!(unmap_posix(&rules, &reported), Err(UnmapError::TooLong));
}

#[test]
fn max_path_len_is_counted_in_bytes() {
    // 20,005 characters but 40,005 bytes: over the limit, so the candidate
    // that would be accepted by identity is skipped.
    let reported = format!("/m/a/{}", "é".repeat(20_000));
    assert!(reported.chars().count() < MAX_PATH_LEN && reported.len() > MAX_PATH_LEN);
    let rules = [posix("/m", "/m"), posix("/m/a", "/elsewhere")];
    assert_eq!(unmap_posix(&rules, &reported), Err(UnmapError::TooLong));
}

#[test]
fn candidate_longer_than_max_path_len_is_skipped() {
    // The reported path fits, but the candidate from the longer source path
    // does not, so it is skipped.
    let tail = "a".repeat(MAX_PATH_LEN - "/m/a/".len());
    let reported = format!("/m/a/{tail}");
    assert_eq!(reported.len(), MAX_PATH_LEN);
    let long_source = format!("/{}", "s".repeat(40));
    let rules = [posix(&long_source, "/m")];
    assert_eq!(unmap_posix(&rules, &reported), Err(UnmapError::TooLong));
    // A shorter candidate that maps back is still chosen.
    let rules = [posix(&long_source, "/m"), posix("/t", "/m/a")];
    assert_eq!(unmap_posix(&rules, &reported), Ok(format!("/t/{tail}")));
    // When the short candidate fails its round trip too, the result is still
    // TooLong: a skipped candidate might have been the stored form.
    let rules = [
        posix(&long_source, "/m/a"),
        posix("/t", "/m"),
        posix("/t/a", "/x"),
    ];
    assert_eq!(unmap_posix(&rules, &reported), Err(UnmapError::TooLong));
}

// === unapply_rules_with_source_format ===

#[test]
fn source_format_of_a_uri_is_uri() {
    let rules = [posix("/proj", "/mnt/proj")];
    assert_eq!(
        unapply_rules_with_source_format(&mapper(&rules), "s3://b/k", PathFormat::Posix),
        Ok(("s3://b/k".to_string(), PathFormat::Uri))
    );
    assert_eq!(
        unapply_rules_with_source_format(&PathMapper::default(), "s3://b/k", PathFormat::Windows),
        Ok(("s3://b/k".to_string(), PathFormat::Uri))
    );
}

#[test]
fn source_format_without_rules_is_the_worker_format() {
    assert_eq!(
        unapply_rules_with_source_format(&PathMapper::default(), "C:\\a\\b", PathFormat::Windows),
        Ok(("C:\\a\\b".to_string(), PathFormat::Windows))
    );
    assert_eq!(
        unapply_rules_with_source_format(&PathMapper::default(), "/a/b", PathFormat::Posix),
        Ok(("/a/b".to_string(), PathFormat::Posix))
    );
}

#[test]
fn source_format_is_the_returned_candidate_rules_format() {
    // Two rules match; the longer destination's candidate (a URI rule) is
    // returned, so its format is reported, not the other rule's.
    let rules = [
        rule(PathFormat::Uri, "s3://bucket/assets", "/mnt/p/assets"),
        windows("P:\\", "/mnt/p"),
    ];
    assert_eq!(
        unapply_rules_with_source_format(&mapper(&rules), "/mnt/p/assets/a.exr", PathFormat::Posix),
        Ok(("s3://bucket/assets/a.exr".to_string(), PathFormat::Uri))
    );
    assert_eq!(
        unapply_rules_with_source_format(&mapper(&rules), "/mnt/p/shot/a.exr", PathFormat::Posix),
        Ok(("P:\\shot\\a.exr".to_string(), PathFormat::Windows))
    );
}

#[test]
fn source_format_errors_match_unapply_rules() {
    let rules = [posix("/proj", "/mnt/proj")];
    assert_eq!(
        unapply_rules_with_source_format(&mapper(&rules), "rel/x", PathFormat::Posix),
        Err(UnmapError::Relative)
    );
    assert_eq!(
        unapply_rules_with_source_format(&mapper(&rules), "/tmp/x", PathFormat::Posix),
        Err(UnmapError::NoRoundTrip)
    );
}
