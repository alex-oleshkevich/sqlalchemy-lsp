use tower_lsp_server::ls_types::{Position, PositionEncodingKind, Range, Uri};

// ── Byte offset → LSP position ────────────────────────────────────────────────

/// Convert a UTF-8 byte offset into the LSP `Position` (line/character) using
/// the negotiated encoding. UTF-8 means byte column; UTF-16 means UTF-16
/// code-unit column (matching what most editors historically expect).
#[cfg(test)]
pub fn offset_to_position(
    source: &str,
    byte_offset: usize,
    encoding: &PositionEncodingKind,
) -> Position {
    let clamped = byte_offset.min(source.len());
    let prefix = &source[..clamped];
    let line = prefix.bytes().filter(|&b| b == b'\n').count() as u32;
    let line_start = prefix.rfind('\n').map(|i| i + 1).unwrap_or(0);
    let line_text = &prefix[line_start..];
    let character = if *encoding == PositionEncodingKind::UTF8 {
        line_text.len() as u32
    } else {
        line_text.chars().map(|c| c.len_utf16() as u32).sum()
    };
    Position { line, character }
}

// ── LSP position → byte offset ────────────────────────────────────────────────

/// Convert an LSP `Position` back to a UTF-8 byte offset in `source`.
/// Returns `source.len()` on out-of-range inputs.
pub fn position_to_offset(source: &str, pos: Position, encoding: &PositionEncodingKind) -> usize {
    // Find the byte offset of the start of `pos.line`
    let mut line = 0u32;
    let mut line_start = 0usize;
    for (i, b) in source.bytes().enumerate() {
        if line == pos.line {
            break;
        }
        if b == b'\n' {
            line += 1;
            line_start = i + 1;
        }
    }
    if line < pos.line {
        return source.len();
    }
    let line_text = &source[line_start..];
    // A column past EOL clamps to the line end — it must never run across the newline.
    let line_text = line_text.split('\n').next().unwrap_or("");
    let line_text = line_text.strip_suffix('\r').unwrap_or(line_text);
    let char_offset = character_to_byte(line_text, pos.character, encoding);
    (line_start + char_offset).min(source.len())
}

/// Clamp a raw LSP `character` value to the nearest valid UTF-8 char boundary
/// in `line`, never past its byte length.
///
/// Feature handlers that slice a line directly by `pos.character` (rather than
/// going through [`position_to_offset`]) treat it as a raw byte offset; under
/// UTF-16 encoding, or when the position is stale relative to the current
/// text, that offset can land mid-character and panic on `line[..idx]`. This
/// snaps it back to a safe boundary instead.
pub fn safe_byte_col(line: &str, col: usize) -> usize {
    let mut idx = col.min(line.len());
    while idx > 0 && !line.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn character_to_byte(line: &str, character: u32, encoding: &PositionEncodingKind) -> usize {
    if *encoding == PositionEncodingKind::UTF8 {
        safe_byte_col(line, character as usize)
    } else {
        // UTF-16 code-unit count
        let mut units = 0u32;
        let mut byte_offset = 0usize;
        for c in line.chars() {
            if units >= character {
                break;
            }
            units += c.len_utf16() as u32;
            byte_offset += c.len_utf8();
        }
        byte_offset
    }
}

// ── LSP Range → byte range ────────────────────────────────────────────────────

pub fn range_to_byte_range(
    source: &str,
    range: Range,
    encoding: &PositionEncodingKind,
) -> (usize, usize) {
    let start = position_to_offset(source, range.start, encoding);
    let end = position_to_offset(source, range.end, encoding);
    (start, end.max(start))
}

// ── Apply incremental text changes ───────────────────────────────────────────

/// Apply a list of LSP `TextDocumentContentChangeEvent` changes to `source`.
/// Changes with `range: None` replace the whole document.
/// Changes are applied in the order given — the caller must ensure they are
/// non-overlapping and in reverse-source order when incremental.
pub fn apply_changes(
    source: &str,
    changes: &[tower_lsp_server::ls_types::TextDocumentContentChangeEvent],
    encoding: &PositionEncodingKind,
) -> String {
    let mut text = source.to_string();
    for change in changes {
        match change.range {
            None => {
                text = change.text.clone();
            }
            Some(range) => {
                let (start, end) = range_to_byte_range(&text, range, encoding);
                text.replace_range(start..end, &change.text);
            }
        }
    }
    text
}

// ── Client-encoding ↔ UTF-8 byte-column conversion ───────────────────────────
//
// Features index and emit UTF-8 byte columns (tree-sitter native). The server
// converts at the LSP boundary: incoming positions to byte columns, outgoing
// ranges to the negotiated encoding. With UTF-8 negotiated all of these are the
// identity.

/// Start offsets of every line of `source`, for repeated column conversions.
pub struct LineIndex<'a> {
    source: &'a str,
    starts: Vec<usize>,
}

impl<'a> LineIndex<'a> {
    pub fn new(source: &'a str) -> Self {
        let mut starts = vec![0];
        starts.extend(
            source
                .bytes()
                .enumerate()
                .filter(|&(_, b)| b == b'\n')
                .map(|(i, _)| i + 1),
        );
        Self { source, starts }
    }

    /// Text of `line` without its terminator; `None` past the last line.
    fn line(&self, line: u32) -> Option<&'a str> {
        let start = *self.starts.get(line as usize)?;
        let end = self
            .starts
            .get(line as usize + 1)
            .map(|n| n - 1)
            .unwrap_or(self.source.len());
        let text = &self.source[start..end];
        Some(text.strip_suffix('\r').unwrap_or(text))
    }

    /// Client-encoding position → UTF-8 byte-column position.
    #[cfg(test)]
    pub fn to_utf8(&self, pos: Position, encoding: &PositionEncodingKind) -> Position {
        if *encoding == PositionEncodingKind::UTF8 {
            return pos;
        }
        match self.line(pos.line) {
            Some(l) => Position {
                line: pos.line,
                character: character_to_byte(l, pos.character, encoding) as u32,
            },
            None => pos,
        }
    }

    /// UTF-8 byte-column position → client-encoding position.
    pub fn to_client(&self, pos: Position, encoding: &PositionEncodingKind) -> Position {
        if *encoding == PositionEncodingKind::UTF8 {
            return pos;
        }
        match self.line(pos.line) {
            Some(l) => {
                let col = safe_byte_col(l, pos.character as usize);
                Position {
                    line: pos.line,
                    character: l[..col].chars().map(|c| c.len_utf16() as u32).sum(),
                }
            }
            None => pos,
        }
    }

    pub fn range_to_client(&self, r: Range, encoding: &PositionEncodingKind) -> Range {
        Range {
            start: self.to_client(r.start, encoding),
            end: self.to_client(r.end, encoding),
        }
    }
}

/// Convert the ranges of `diags` (byte columns) to the client encoding in place. The
/// diagnostic's own range uses `source`; each `relatedInformation` location points into
/// another file, so `related` converts it with that file's own text (REQ-ARCH-10).
pub fn diagnostics_from_utf8(
    source: &str,
    diags: &mut [tower_lsp_server::ls_types::Diagnostic],
    encoding: &PositionEncodingKind,
    related: &dyn Fn(&Uri, Range) -> Range,
) {
    if *encoding == PositionEncodingKind::UTF8 || diags.is_empty() {
        return;
    }
    let idx = LineIndex::new(source);
    for d in diags {
        d.range = idx.range_to_client(d.range, encoding);
        for info in d.related_information.iter_mut().flatten() {
            info.location.range = related(&info.location.uri, info.location.range);
        }
    }
}

fn nth_line(source: &str, line: u32) -> Option<&str> {
    let text = source.split('\n').nth(line as usize)?;
    Some(text.strip_suffix('\r').unwrap_or(text))
}

/// Client-encoding position → UTF-8 byte-column position in `source` (identity for UTF-8).
pub fn position_to_utf8(source: &str, pos: Position, encoding: &PositionEncodingKind) -> Position {
    if *encoding == PositionEncodingKind::UTF8 {
        return pos;
    }
    match nth_line(source, pos.line) {
        Some(l) => Position {
            line: pos.line,
            character: character_to_byte(l, pos.character, encoding) as u32,
        },
        None => pos,
    }
}

/// UTF-8 byte-column position → client-encoding position in `source` (identity for UTF-8).
pub fn position_from_utf8(
    source: &str,
    pos: Position,
    encoding: &PositionEncodingKind,
) -> Position {
    if *encoding == PositionEncodingKind::UTF8 {
        return pos;
    }
    match nth_line(source, pos.line) {
        Some(l) => {
            let col = safe_byte_col(l, pos.character as usize);
            Position {
                line: pos.line,
                character: l[..col].chars().map(|c| c.len_utf16() as u32).sum(),
            }
        }
        None => pos,
    }
}

pub fn range_to_utf8(source: &str, r: Range, encoding: &PositionEncodingKind) -> Range {
    Range {
        start: position_to_utf8(source, r.start, encoding),
        end: position_to_utf8(source, r.end, encoding),
    }
}

pub fn range_from_utf8(source: &str, r: Range, encoding: &PositionEncodingKind) -> Range {
    Range {
        start: position_from_utf8(source, r.start, encoding),
        end: position_from_utf8(source, r.end, encoding),
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    const UTF8: PositionEncodingKind = PositionEncodingKind::UTF8;
    const UTF16: PositionEncodingKind = PositionEncodingKind::UTF16;

    #[test]
    fn offset_to_pos_ascii() {
        let src = "hello\nworld\n";
        assert_eq!(
            offset_to_position(src, 0, &UTF8),
            Position {
                line: 0,
                character: 0
            }
        );
        assert_eq!(
            offset_to_position(src, 5, &UTF8),
            Position {
                line: 0,
                character: 5
            }
        );
        assert_eq!(
            offset_to_position(src, 6, &UTF8),
            Position {
                line: 1,
                character: 0
            }
        );
        assert_eq!(
            offset_to_position(src, 11, &UTF8),
            Position {
                line: 1,
                character: 5
            }
        );
    }

    #[test]
    fn offset_to_pos_multibyte_utf16() {
        // "é" is U+00E9, 2 bytes in UTF-8, 1 code unit in UTF-16
        let src = "caféé\n";
        // 'é' at byte 3, 4 (2 bytes each)
        let pos = offset_to_position(src, src.len() - 1 /* before \n */, &UTF16);
        // "caféé" has 5 chars, all 1 UTF-16 unit → character = 5
        assert_eq!(
            pos,
            Position {
                line: 0,
                character: 5
            }
        );
    }

    #[test]
    fn offset_to_pos_surrogate_utf16() {
        // "𝕳" is U+1D573 (Mathematical Fraktur), 4 bytes UTF-8, 2 UTF-16 code units
        let src = "a𝕳b\n";
        // byte 0 = 'a', bytes 1-4 = "𝕳", byte 5 = 'b'
        let pos_b = offset_to_position(src, 5, &UTF16);
        assert_eq!(
            pos_b,
            Position {
                line: 0,
                character: 3
            }
        ); // a=1 + 𝕳=2 = 3
    }

    #[test]
    fn round_trip_utf8() {
        let src = "line1\nline2\nline3\n";
        let enc = &UTF8;
        for offset in [0, 5, 6, 11, 12] {
            let pos = offset_to_position(src, offset, enc);
            let back = position_to_offset(src, pos, enc);
            assert_eq!(back, offset, "round-trip failed at offset {offset}");
        }
    }

    #[test]
    fn round_trip_utf16_multibyte() {
        let src = "caféé\n";
        let enc = &UTF16;
        // 'é' is at bytes 3 and 5 respectively
        for byte_offset in [0, 1, 2, 3, 5, 7] {
            // Only test at char boundaries
            if !src.is_char_boundary(byte_offset) {
                continue;
            }
            let pos = offset_to_position(src, byte_offset, enc);
            let back = position_to_offset(src, pos, enc);
            assert_eq!(back, byte_offset, "round-trip failed at byte {byte_offset}");
        }
    }

    #[test]
    fn safe_byte_col_snaps_to_boundary() {
        // "х" (Cyrillic) occupies bytes 2..4 of "x х y".
        let line = "x х y";
        assert_eq!(safe_byte_col(line, 0), 0);
        assert_eq!(safe_byte_col(line, 2), 2); // already a boundary
        assert_eq!(safe_byte_col(line, 3), 2); // mid-char -> snaps back
        assert_eq!(safe_byte_col(line, 4), 4); // already a boundary
        assert_eq!(safe_byte_col(line, 1000), line.len()); // clamps past end
    }

    #[test]
    fn utf8_column_inside_a_character_snaps_back_to_its_start() {
        // `х` occupies bytes 2..4; a stale or mid-char column 3 must not split it.
        let src = "x х y\n";
        let off = position_to_offset(src, pos(0, 3), &UTF8);
        assert_eq!(off, 2);
        assert!(src.is_char_boundary(off));
    }

    fn pos(line: u32, character: u32) -> Position {
        Position { line, character }
    }

    #[test]
    fn apply_changes_clamps_end_past_eol() {
        use tower_lsp_server::ls_types::TextDocumentContentChangeEvent;
        let change = TextDocumentContentChangeEvent {
            range: Some(Range {
                start: pos(0, 1),
                end: pos(0, 999),
            }),
            range_length: None,
            text: "X".into(),
        };
        assert_eq!(apply_changes("abc\ndef\n", &[change], &UTF16), "aX\ndef\n");
    }

    #[test]
    fn line_index_utf16_round_trip() {
        let src = "    ñame_id: int\nИмя = foo\n";
        let idx = LineIndex::new(src);
        // byte col 7 is after `ñ` (2 bytes) + "a": UTF-16 col 6.
        assert_eq!(idx.to_client(pos(0, 7), &UTF16), pos(0, 6));
        assert_eq!(idx.to_utf8(pos(0, 6), &UTF16), pos(0, 7));
        // `Имя ` = 3 Cyrillic chars (6 bytes) + space; `foo` starts at byte 9, UTF-16 col 6.
        assert_eq!(idx.to_client(pos(1, 9), &UTF16), pos(1, 6));
        assert_eq!(idx.to_utf8(pos(1, 6), &UTF16), pos(1, 9));
        assert_eq!(idx.to_client(pos(1, 9), &UTF8), pos(1, 9));
    }

    #[test]
    fn related_information_uses_the_related_files_own_text() {
        use tower_lsp_server::ls_types::{Diagnostic, DiagnosticRelatedInformation, Location};
        let other: Uri = "file:///other.py".parse().expect("uri");
        let other_src = "ñññ = 1\n";
        let mut diags = vec![Diagnostic {
            range: Range {
                start: pos(0, 0),
                end: pos(0, 1),
            },
            related_information: Some(vec![DiagnosticRelatedInformation {
                location: Location {
                    uri: other.clone(),
                    range: Range {
                        start: pos(0, 6),
                        end: pos(0, 7),
                    },
                },
                message: String::new(),
            }]),
            ..Default::default()
        }];
        let conv = |_: &Uri, r: Range| range_from_utf8(other_src, r, &UTF16);
        diagnostics_from_utf8("abc\n", &mut diags, &UTF16, &conv);
        let r = diags[0].related_information.as_ref().expect("related")[0]
            .location
            .range;
        // Byte column 6 is after three 2-byte `ñ`: UTF-16 column 3.
        assert_eq!((r.start.character, r.end.character), (3, 4));
    }
}
