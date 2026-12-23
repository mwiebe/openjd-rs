// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! The bounded line both readers of child output keep a line in: the
//! cross-user helper's `LineFramer` (`framer.rs`) and openjd-sessions'
//! same-user `read_line_capped` (`subprocess.rs`).
//!
//! `std`-only, because it compiles into the standalone helper binary (a
//! nested crate that cannot depend on `openjd-sessions`) and is also
//! `#[path]`-included at the root of `openjd-sessions` and of the fuzz
//! crate, the way `win32_which.rs` is shared. Each crate declares it as
//! `crate::bounded_line`, which `framer.rs` refers to.

/// Max bytes of a raw logical line; the rest of a longer line, up to its
/// newline, is discarded.
pub const MAX_LINE_BYTES: usize = 64 * 1024;

/// A line of child output read so far, at most [`MAX_LINE_BYTES`] of it.
///
/// A reader [`append`](Self::append)s each newline-free segment it reads.
/// Once the line reaches the cap, the rest of it is dropped as it arrives,
/// and the line is [cut](Self::is_cut), except for one `\r` right after the
/// cap: a CRLF terminator, which is not part of a line of exactly
/// `MAX_LINE_BYTES` (RFC 0012 §Limits item 1 does not count it), so that line
/// is not cut unless another byte follows. At the line's newline, or at EOF
/// when it [is started](Self::is_started), the reader takes its
/// [bytes](Self::bytes) and [clear](Self::clear)s it for the next line. What
/// each reader does with the bytes then differs; see `LineFramer` and
/// `subprocess.rs`'s `take_text`.
#[derive(Default)]
pub struct BoundedLine {
    /// The line's bytes without its newline, at most `MAX_LINE_BYTES`.
    bytes: Vec<u8>,
    /// Set once the line reached `MAX_LINE_BYTES` and a byte past it
    /// arrived: the rest, up to the newline, is dropped.
    cut: bool,
    /// Set when the line reached `MAX_LINE_BYTES` and the one byte past it
    /// so far is a `\r`, which is dropped: the line is cut only if another
    /// byte arrives before the newline.
    cr_past_cap: bool,
}

impl BoundedLine {
    /// Append a newline-free segment, keeping at most `MAX_LINE_BYTES` of
    /// the line and dropping the rest. A single `\r` right after the cap is
    /// dropped without cutting the line (see [`BoundedLine`]).
    pub fn append(&mut self, segment: &[u8]) {
        if self.cut || segment.is_empty() {
            return;
        }
        if self.cr_past_cap {
            self.cr_past_cap = false;
            self.cut = true;
            return;
        }
        let room = MAX_LINE_BYTES - self.bytes.len();
        if segment.len() <= room {
            self.bytes.extend_from_slice(segment);
        } else {
            self.bytes.extend_from_slice(&segment[..room]);
            if &segment[room..] == b"\r" {
                self.cr_past_cap = true;
            } else {
                self.cut = true;
            }
        }
    }

    /// Whether any of a line has been read since the last
    /// [`clear`](Self::clear).
    pub fn is_started(&self) -> bool {
        self.cut || self.cr_past_cap || !self.bytes.is_empty()
    }

    /// Whether bytes past `MAX_LINE_BYTES` were dropped from the line, other
    /// than a single `\r` right after the cap.
    pub fn is_cut(&self) -> bool {
        self.cut
    }

    /// The line's text bytes, ready to decode, by the rule both readers
    /// finish a line with: a line that was not cut loses a trailing `\r`
    /// (its CRLF terminator's, unless that came right after the cap and was
    /// dropped already); a cut line keeps a `\r` at the cut, which is not
    /// its end, and loses a UTF-8 character the cut split
    /// ([`utf8_complete_prefix_len`]), so a line of valid UTF-8 decodes to
    /// the text the whole line's first `MAX_LINE_BYTES` give on a character
    /// boundary, without a `\xNN` escape for the part kept.
    pub fn text_bytes(&self) -> &[u8] {
        let bytes = &self.bytes;
        if self.cut {
            &bytes[..utf8_complete_prefix_len(bytes)]
        } else if self.cr_past_cap {
            bytes
        } else {
            bytes.strip_suffix(b"\r").unwrap_or(bytes)
        }
    }

    /// The line's kept bytes, at most `MAX_LINE_BYTES`, before
    /// [`text_bytes`](Self::text_bytes)' rule; for tests that bound them.
    #[cfg(test)]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Empty the line for the next one, keeping its buffer's allocation.
    pub fn clear(&mut self) {
        self.bytes.clear();
        self.cut = false;
        self.cr_past_cap = false;
    }

    /// The buffer's allocated capacity, for tests that bound it.
    #[cfg(test)]
    pub fn capacity(&self) -> usize {
        self.bytes.capacity()
    }
}

/// The length of `bytes` without a UTF-8 character it ends partway through:
/// a lead byte at most three bytes from the end, followed only by
/// continuation bytes and fewer of them than it needs. Bytes that are not
/// valid UTF-8 for any other reason are kept, for `decode_backslashreplace`
/// to escape.
pub fn utf8_complete_prefix_len(bytes: &[u8]) -> usize {
    let len = bytes.len();
    for back in 1..=len.min(3) {
        let byte = bytes[len - back];
        if byte & 0xC0 == 0x80 {
            continue; // a continuation byte: keep looking for its lead byte
        }
        let needed = match byte {
            0xC2..=0xDF => 2,
            0xE0..=0xEF => 3,
            0xF0..=0xF4 => 4,
            _ => return len,
        };
        return if back < needed { len - back } else { len };
    }
    len
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The cap is 64 KiB, the limit the sessions spec gives for a line.
    #[test]
    fn the_cap_is_64_kib() {
        assert_eq!(MAX_LINE_BYTES, 65_536);
    }

    /// Appending past the cap keeps the first `MAX_LINE_BYTES` and marks the
    /// line cut; later segments are dropped. Exactly `MAX_LINE_BYTES` is not
    /// a cut.
    #[test]
    fn append_keeps_the_first_max_line_bytes() {
        let mut line = BoundedLine::default();
        assert!(!line.is_started());
        line.append(&[b'a'; MAX_LINE_BYTES - 1]);
        line.append(b"b");
        assert_eq!(line.bytes().len(), MAX_LINE_BYTES);
        assert!(!line.is_cut());
        line.append(b"");
        assert!(!line.is_cut());
        line.append(b"c");
        assert!(line.is_cut());
        line.append(b"d");
        assert_eq!(line.bytes().len(), MAX_LINE_BYTES);
        assert_eq!(line.bytes()[MAX_LINE_BYTES - 1], b'b');
    }

    /// A segment that crosses the cap keeps the part that fits.
    #[test]
    fn append_splits_a_segment_at_the_cap() {
        let mut line = BoundedLine::default();
        line.append(&[b'a'; MAX_LINE_BYTES - 2]);
        line.append(b"bcde");
        assert!(line.is_cut());
        assert_eq!(&line.bytes()[MAX_LINE_BYTES - 3..], b"abc");
    }

    /// An empty segment starts nothing; any byte does, and `clear` ends the
    /// line.
    #[test]
    fn is_started_tracks_bytes_and_cut() {
        let mut line = BoundedLine::default();
        line.append(b"");
        assert!(!line.is_started());
        line.append(b"x");
        assert!(line.is_started());
        line.clear();
        assert!(!line.is_started());
        line.append(&[b'a'; MAX_LINE_BYTES + 1]);
        assert!(line.is_started() && line.is_cut());
    }

    /// `clear` empties the line and resets the cut, keeping the allocation,
    /// and the buffer never allocates more than twice the cap.
    #[test]
    fn clear_keeps_the_allocation() {
        let mut line = BoundedLine::default();
        for _ in 0..1024 {
            line.append(&[b'a'; 1024]);
        }
        assert!(line.is_cut());
        assert!(line.capacity() >= MAX_LINE_BYTES);
        assert!(line.capacity() <= 2 * MAX_LINE_BYTES);
        line.clear();
        assert!(!line.is_started() && !line.is_cut());
        assert!(line.bytes().is_empty());
        assert!(line.capacity() >= MAX_LINE_BYTES);
        line.append(b"next");
        assert_eq!(line.bytes(), b"next");
        assert!(!line.is_cut());
    }

    #[test]
    fn a_cr_right_after_the_cap_does_not_cut_the_line() {
        let mut line = BoundedLine::default();
        line.append(&[b'a'; MAX_LINE_BYTES]);
        line.append(b"\r");
        assert!(!line.is_cut());
        assert!(line.is_started());
        assert_eq!(line.bytes().len(), MAX_LINE_BYTES);
        // Any byte after it cuts the line.
        line.append(b"x");
        assert!(line.is_cut());
        line.clear();
        assert!(!line.is_started());
        // In one segment, the same.
        let mut data = vec![b'a'; MAX_LINE_BYTES];
        data.push(b'\r');
        line.append(&data);
        assert!(!line.is_cut());
        data.push(b'\r');
        line.clear();
        line.append(&data);
        assert!(line.is_cut());
        // An empty segment changes nothing.
        line.clear();
        line.append(&[b'a'; MAX_LINE_BYTES]);
        line.append(b"\r");
        line.append(b"");
        assert!(!line.is_cut());
        assert_eq!(line.text_bytes().len(), MAX_LINE_BYTES);
        // Without the dropped `\r`, the line's own trailing `\r` is its
        // terminator's.
        line.clear();
        line.append(b"a\r");
        assert_eq!(line.text_bytes(), b"a");
    }

    /// A cut that splits a UTF-8 character drops the part kept, so the line
    /// decodes as `truncate_line` cuts the whole line; other bytes that are
    /// not valid UTF-8 stay, to be escaped.
    #[test]
    fn utf8_complete_prefix_len_drops_only_a_split_character() {
        assert_eq!(utf8_complete_prefix_len(b"ab"), 2);
        assert_eq!(utf8_complete_prefix_len(b""), 0);
        // "€" is E2 82 AC.
        assert_eq!(utf8_complete_prefix_len(b"a\xe2"), 1);
        assert_eq!(utf8_complete_prefix_len(b"a\xe2\x82"), 1);
        assert_eq!(utf8_complete_prefix_len(b"a\xe2\x82\xac"), 4);
        // "😀" is F0 9F 98 80.
        assert_eq!(utf8_complete_prefix_len(b"a\xf0\x9f\x98"), 1);
        assert_eq!(utf8_complete_prefix_len(b"a\xc3"), 1);
        assert_eq!(utf8_complete_prefix_len(b"a\xc3\xa9"), 3);
        // The edges of each lead-byte range.
        assert_eq!(utf8_complete_prefix_len(b"a\xc2"), 1);
        assert_eq!(utf8_complete_prefix_len(b"a\xdf"), 1);
        assert_eq!(utf8_complete_prefix_len(b"a\xe0"), 1);
        assert_eq!(utf8_complete_prefix_len(b"a\xef\xbf"), 1);
        assert_eq!(utf8_complete_prefix_len(b"a\xf4\x8f\xbf"), 1);
        // An overlong E0 80 and a surrogate ED A0 can never be valid, but the
        // test is on the kept bytes alone, so they are dropped too.
        assert_eq!(utf8_complete_prefix_len(b"a\xe0\x80"), 1);
        assert_eq!(utf8_complete_prefix_len(b"a\xed\xa0"), 1);
        // Not the start of a character: kept for decode_backslashreplace.
        assert_eq!(utf8_complete_prefix_len(b"a\x97"), 2);
        assert_eq!(utf8_complete_prefix_len(b"a\xff"), 2);
        assert_eq!(utf8_complete_prefix_len(b"a\xc0"), 2);
        assert_eq!(utf8_complete_prefix_len(b"a\xc1"), 2);
        assert_eq!(utf8_complete_prefix_len(b"a\xf5"), 2);
        assert_eq!(utf8_complete_prefix_len(b"a\xf7\x80"), 3);
        assert_eq!(utf8_complete_prefix_len(b"\x82\x82\x82\x82"), 4);
    }
}
