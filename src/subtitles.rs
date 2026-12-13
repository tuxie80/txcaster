use std::fs;
use std::path::{Path, PathBuf};

use chardetng::EncodingDetector;
use encoding_rs::{Encoding, UTF_8, WINDOWS_1250};
use uuid::Uuid;

const CZECH_CHARS: &str = "ěščřžýáíéůúďťňĚŠČŘŽÝÁÍÉŮÚĎŤŇľĺŕôä";
const MOJIBAKE_CHARS: &str = "¾¿¹º»¼½«¬®¯¤¦¨´¸ÃÅÄ";

#[derive(Debug, Clone)]
pub struct PreparedSubtitle {
    pub original_path: PathBuf,
    pub utf8_path: PathBuf,
    pub detected_encoding: String,
}

/// Finds an external `.srt` subtitle file matching the video filename in the same folder.
pub fn find_matching_subtitle(video_path: &Path) -> Option<PathBuf> {
    let parent = video_path.parent()?;
    let stem = video_path.file_stem()?.to_string_lossy();

    // 1) Exact match
    let exact = parent.join(format!("{stem}.srt"));
    if exact.is_file() {
        return Some(exact);
    }

    // 2) Language-tagged matches (Czech / Slovak / German / English)
    for suffix in [
        ".cs.srt", ".cz.srt", ".cze.srt", ".sk.srt", ".de.srt", ".ger.srt", ".en.srt", ".eng.srt",
    ] {
        let cand = parent.join(format!("{stem}{suffix}"));
        if cand.is_file() {
            return Some(cand);
        }
    }

    // 3) Case-insensitive scan in folder (sorted deterministically)
    let stem_lower = stem.to_lowercase();
    let prefix = format!("{stem_lower}.");
    let mut partial_candidates: Vec<PathBuf> = Vec::new();

    if let Ok(entries) = fs::read_dir(parent) {
        let mut srt_paths: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("srt"))
            })
            .collect();
        srt_paths.sort();

        for path in srt_paths {
            let entry_stem = path
                .file_stem()
                .map(|s| s.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            if entry_stem == stem_lower {
                return Some(path);
            }
            if entry_stem.starts_with(&prefix) {
                partial_candidates.push(path);
            }
        }
    }
    partial_candidates.into_iter().next()
}

fn czech_score(s: &str) -> i32 {
    let mut score = 0i32;
    for ch in s.chars() {
        if CZECH_CHARS.contains(ch) {
            score += 2;
        } else if MOJIBAKE_CHARS.contains(ch) {
            score -= 2;
        } else if ch == '\u{FFFD}' {
            score -= 5;
        }
    }
    score
}

/// Decodes raw subtitle bytes (UTF-8/UTF-16LE/UTF-16BE BOM, valid UTF-8, or legacy 8-bit encodings
/// such as Windows-1250/Windows-1252) without corrupting near-valid UTF-8 or Western European text.
pub fn decode_subtitle_bytes(raw: &[u8]) -> (String, String) {
    // 1) Respect explicit BOMs first (handles UTF-8 BOM, UTF-16LE, and UTF-16BE from Windows editors)
    if let Some((enc, bom_len)) = Encoding::for_bom(raw) {
        let (cow, _, _) = enc.decode(&raw[bom_len..]);
        let label = if enc == UTF_8 {
            "utf-8-sig".to_string()
        } else {
            format!("{}-bom", enc.name().to_lowercase())
        };
        return (cow.into_owned(), label);
    }

    // 2) Clean valid UTF-8 (fast path)
    if let Ok(valid_utf8) = std::str::from_utf8(raw) {
        return (valid_utf8.to_string(), "utf-8".to_string());
    }

    // 3) Heuristic detection via chardetng
    let mut detector = EncodingDetector::new();
    detector.feed(raw, true);
    let guessed: &'static Encoding = detector.guess(None, true);

    // If chardetng identified UTF-8 (e.g. a 99.9% valid UTF-8 file with a single stray/truncated byte),
    // decode as lossy UTF-8 rather than mangling every multi-byte character as Windows-1250!
    if guessed == UTF_8 {
        let (utf8_cow, _, _) = UTF_8.decode(raw);
        let (cp1250_cow, _, _) = WINDOWS_1250.decode(raw);
        let utf8_repl = utf8_cow.chars().filter(|&c| c == '\u{FFFD}').count();
        // Only override to CP1250 if UTF-8 had many replacement chars AND CP1250 scores strictly better
        if utf8_repl >= 3 && czech_score(&cp1250_cow) > czech_score(&utf8_cow) + 4 {
            return (cp1250_cow.into_owned(), "windows-1250".to_string());
        }
        return (utf8_cow.into_owned(), "utf-8".to_string());
    }

    if guessed == WINDOWS_1250 {
        let (cp1250_cow, _, _) = WINDOWS_1250.decode(raw);
        return (cp1250_cow.into_owned(), "windows-1250".to_string());
    }

    let (guessed_cow, _, _) = guessed.decode(raw);
    let suspect = matches!(
        guessed.name().to_lowercase().as_str(),
        "windows-1252" | "iso-8859-1" | "iso-8859-2" | "macintosh" | "x-mac-cyrillic"
    );
    if suspect {
        let (cp1250_cow, _, _) = WINDOWS_1250.decode(raw);
        // Require a strict positive margin (and distinctive CP1250 bytes when overriding Windows-1252)
        // so Western European CP1252 subtitles (`très`, `à`, `ù`) aren't misread as Czech CP1250.
        let has_distinctive_cp1250 = raw.iter().any(|&b| {
            matches!(b, 0x8A | 0x8C | 0x8D | 0x8E | 0x8F | 0x9A | 0x9C | 0x9D | 0x9E | 0x9F | 0xE8 | 0xEC | 0xF8 | 0xF9)
        });
        let cp_score = czech_score(&cp1250_cow);
        let gu_score = czech_score(&guessed_cow);
        if has_distinctive_cp1250 && cp_score > gu_score + 2 {
            return (cp1250_cow.into_owned(), "windows-1250".to_string());
        }
    }

    (guessed_cow.into_owned(), guessed.name().to_lowercase())
}

/// Splits an ASS override block's inner text on top-level `\` tokens while keeping parenthesized
/// arguments (such as `\t(0,500,\fs30\c&H00FF00&)`) intact so transform tags are never corrupted.
fn split_ass_top_level_tags(inner: &str) -> Vec<&str> {
    let mut tags = Vec::new();
    let mut paren_depth = 0usize;
    let mut start: Option<usize> = None;

    for (idx, ch) in inner.char_indices() {
        match ch {
            '(' => paren_depth += 1,
            ')' => paren_depth = paren_depth.saturating_sub(1),
            '\\' if paren_depth == 0 => {
                if let Some(s) = start {
                    let piece = &inner[s..idx];
                    if !piece.is_empty() {
                        tags.push(piece);
                    }
                }
                start = Some(idx + 1);
            }
            _ => {}
        }
    }
    if let Some(s) = start {
        let piece = &inner[s..];
        if !piece.is_empty() {
            tags.push(piece);
        }
    }
    tags
}

/// Strips inline `<font ...>`, `</font>`, and ASS font/size/color override tags (`\fn`, `\fs`, `\c`, `\1c`)
/// from SRT text so user-selected Burn-in `force_style` is never silently overridden by MKV/SRT inline styling.
/// Preserves semantic tags like `<i>`, `</i>`, `<b>`, `</b>`, ASS positioning like `{\an8}`, and `\t(...)`.
pub fn strip_inline_font_overrides(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    while i < len {
        // 1) Strip <font ...> and </font> (case-insensitive, any ASCII whitespace after tag name)
        if bytes[i] == b'<' {
            let rest = &input[i..];
            let rest_bytes = rest.as_bytes();
            let is_open_font = rest_bytes.len() >= 6
                && rest_bytes[..5].eq_ignore_ascii_case(b"<font")
                && (rest_bytes[5] == b'>' || rest_bytes[5].is_ascii_whitespace());
            let is_close_font = rest_bytes.len() >= 7
                && rest_bytes[..6].eq_ignore_ascii_case(b"</font")
                && (rest_bytes[6] == b'>' || rest_bytes[6].is_ascii_whitespace());
            if (is_open_font || is_close_font)
                && let Some(close_rel) = rest.find('>')
            {
                i += close_rel + 1;
                continue;
            }
        }

        // 2) Filter ASS override blocks `{...}` on the SAME line (never swallow across lines on unclosed `{`)
        if bytes[i] == b'{'
            && let Some(end_rel) = input[i..].find(['}', '\n', '\r'])
            && input.as_bytes()[i + end_rel] == b'}'
        {
            let inner = &input[i + 1..i + end_rel];
            if inner.trim_start().starts_with('\\') {
                let mut kept = String::new();
                for part in split_ass_top_level_tags(inner.trim_start()) {
                    let lp = part.to_ascii_lowercase();
                    let is_font_override = lp.starts_with("fn")
                        || lp.starts_with("fs")
                        || lp.starts_with("1c")
                        || lp.starts_with("3c")
                        || lp.starts_with("4c")
                        || lp.starts_with("bord")
                        || lp.starts_with("shad")
                        || (lp.starts_with('c') && lp[1..].starts_with('&'));
                    if !is_font_override {
                        kept.push('\\');
                        kept.push_str(part);
                    }
                }
                if !kept.is_empty() {
                    out.push('{');
                    out.push_str(&kept);
                    out.push('}');
                }
                i += end_rel + 1;
                continue;
            }
        }

        if let Some(ch) = input[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

/// Detects encoding (UTF-8, UTF-16LE/BE, Windows-1250, ISO-8859-2, etc.) and writes a clean unique UTF-8 `.srt`.
pub fn convert_srt_to_utf8(srt_path: &Path, temp_dir: &Path) -> Result<PreparedSubtitle, String> {
    let raw = fs::read(srt_path).map_err(|e| format!("Cannot read subtitles: {e}"))?;
    let (text, detected_enc) = decode_subtitle_bytes(&raw);

    // Normalize line endings (\r\n + trailing blank line for both Smart TVs and FFmpeg libass)
    let cleaned = strip_inline_font_overrides(text.trim_start_matches('\u{FEFF}'));
    let normalized = cleaned.replace("\r\n", "\n").replace('\r', "\n");
    let trimmed = normalized.trim();
    let final_srt = if trimmed.is_empty() {
        String::new()
    } else {
        format!("{}\r\n\r\n", trimmed.replace('\n', "\r\n"))
    };

    fs::create_dir_all(temp_dir).map_err(|e| format!("Cannot create temp directory: {e}"))?;
    // Unique filename prevents overwriting an active stream's subtitle file
    let unique_name = format!("subs_{}.srt", &Uuid::new_v4().simple().to_string()[..8]);
    let out_path = temp_dir.join(unique_name);
    fs::write(&out_path, final_srt.as_bytes()).map_err(|e| format!("Cannot write UTF-8 subtitles: {e}"))?;

    Ok(PreparedSubtitle {
        original_path: srt_path.to_path_buf(),
        utf8_path: out_path,
        detected_encoding: detected_enc,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_strip_inline_font_overrides() {
        let raw = "1\n00:00:01,000 --> 00:00:03,000\n<font face=\"Tahoma\" size=\"14\" color=\"#ffff00\"><i>Příliš žluťoučký</i></font>\n{\\an8\\fs16\\fnArial\\c&H00FF00&}Top line\n{\\fs20}Clean line\n{\\t(0,500,\\fs30\\c&H00FF00&)\\fs18}Animated\n{\\unclosed line\nNext line {ok}\n";
        let cleaned = strip_inline_font_overrides(raw);
        assert!(cleaned.contains("<i>Příliš žluťoučký</i>"), "Got: {cleaned}");
        assert!(!cleaned.contains("<font"), "Got: {cleaned}");
        assert!(!cleaned.contains("</font>"), "Got: {cleaned}");
        assert!(cleaned.contains("{\\an8}Top line"), "Got: {cleaned}");
        assert!(cleaned.contains("\nClean line\n"), "Got: {cleaned}");
        // \t(...) transform must stay intact with balanced parentheses
        assert!(
            cleaned.contains("{\\t(0,500,\\fs30\\c&H00FF00&)}Animated"),
            "Got: {cleaned}"
        );
        // Unclosed `{` on one line must not swallow text on subsequent lines
        assert!(cleaned.contains("Next line {ok}"), "Got: {cleaned}");
    }

    #[test]
    fn test_cp1250_and_utf8_conversion() {
        let dir = std::env::temp_dir().join(format!("txcaster_sub_test_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);

        let sample = "1\n00:00:01,000 --> 00:00:04,000\nPříliš žluťoučký kůň úpěl ďábelské ódy.";
        let (encoded, _, _) = WINDOWS_1250.encode(sample);
        let srt = dir.join("film.srt");
        fs::write(&srt, encoded.as_ref()).unwrap();

        let prep = convert_srt_to_utf8(&srt, &dir).unwrap();
        assert_eq!(prep.detected_encoding, "windows-1250");
        let out = fs::read_to_string(&prep.utf8_path).unwrap();
        assert!(out.contains("Příliš žluťoučký kůň úpěl ďábelské ódy."));
        assert!(out.ends_with("\r\n\r\n"));

        // Verify UTF-16LE BOM subtitles (common on Windows) decode cleanly with no NUL bytes
        let mut utf16_bytes = vec![0xFFu8, 0xFEu8];
        for u in sample.encode_utf16() {
            utf16_bytes.extend_from_slice(&u.to_le_bytes());
        }
        let srt16 = dir.join("film_utf16.srt");
        fs::write(&srt16, &utf16_bytes).unwrap();
        let prep16 = convert_srt_to_utf8(&srt16, &dir).unwrap();
        assert!(prep16.detected_encoding.contains("utf-16le"), "got {}", prep16.detected_encoding);
        let out16 = fs::read_to_string(&prep16.utf8_path).unwrap();
        assert!(out16.contains("Příliš žluťoučký"));
        assert!(!out16.contains('\0'));

        // Verify unique output filenames don't collide
        let prep2 = convert_srt_to_utf8(&srt, &dir).unwrap();
        assert_ne!(prep.utf8_path, prep2.utf8_path);

        let _ = fs::remove_dir_all(&dir);
    }
}
