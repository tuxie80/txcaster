use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read as _, Write as _};
use std::path::{Path, PathBuf};

use chardetng::EncodingDetector;
use encoding_rs::{Encoding, UTF_8, UTF_16BE, UTF_16LE, WINDOWS_1250};
use uuid::Uuid;

const MAX_SUBTITLE_BYTES: u64 = 16 * 1024 * 1024;
const CZECH_CHARS: &str = "ěščřžýáíéůúďťňĚŠČŘŽÝÁÍÉŮÚĎŤŇľĺŕôä";
const MOJIBAKE_CHARS: &str = "¾¿¹º»¼½«¬®¯¤¦¨´¸";
const UTF8_AS_1252_MOJIBAKE_BIGRAMS: &[&str] = &[
    "Ã¡",
    "Ã©",
    "Ã\u{00ad}",
    "Ã³",
    "Ãº",
    "Ã½",
    "Ã¤",
    "Ã¶",
    "Ã¼",
    "ÃŸ",
    "Ä›",
    "Ä\u{008d}",
    "ÄŒ",
    "ÄŽ",
    "Ä\u{008f}",
    "Å™",
    "Å˜",
    "Å¡",
    "Å\u{00a0}",
    "Å¾",
    "Å½",
    "Å¯",
    "Å®",
    "Åˆ",
    "Å¥",
];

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

fn strip_nuls(s: String) -> String {
    if s.contains('\0') {
        s.replace('\0', "")
    } else {
        s
    }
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
    for bigram in UTF8_AS_1252_MOJIBAKE_BIGRAMS {
        score -= (s.matches(bigram).count() as i32) * 4;
    }
    score
}

/// Balanced heuristic comparing Windows-1250 (Czech/Slovak/Central European) against
/// Windows-1252 (Western/Nordic European) so legitimate Western/Nordic letters (`Ä`, `Å`, `Ã`,
/// `ø`, `æ`, `à`, `è`, `ù`) are not penalized or misclassified as CP1250.
fn cp1250_vs_cp1252_scores(raw: &[u8], cp1250: &str, cp1252: &str) -> (i32, i32) {
    let mut cp1250_score = 0i32;
    for ch in cp1250.chars() {
        match ch {
            'ť' | 'Ť' | 'ź' | 'Ź' | 'ľ' | 'Ľ' | 'ś' | 'Ś' => cp1250_score += 4,
            'š' | 'Š' | 'ž' | 'Ž' => cp1250_score += 3,
            'ě' | 'Ě' | 'č' | 'Č' | 'ř' | 'Ř' | 'ů' | 'Ů' | 'ď' | 'Ď' | 'ň' | 'Ň' => {
                cp1250_score += 2;
            }
            '\u{FFFD}' => cp1250_score -= 5,
            c if MOJIBAKE_CHARS.contains(c) => cp1250_score -= 2,
            _ => {}
        }
    }
    for bigram in UTF8_AS_1252_MOJIBAKE_BIGRAMS {
        cp1250_score -= (cp1250.matches(bigram).count() as i32) * 4;
    }

    let mut cp1252_score = 0i32;
    for ch in cp1252.chars() {
        match ch {
            'å' | 'Å' | 'æ' | 'Æ' | 'à' | 'À' | 'ê' | 'Ê' | 'ã' | 'Ã' | 'õ' | 'Õ' | 'ñ' | 'Ñ' => {
                cp1252_score += 3;
            }
            'ø' | 'Ø' | 'è' | 'È' | 'ù' | 'Ù' | 'ò' | 'Ò' => cp1252_score += 2,
            'ì' | 'Ì' | 'ï' | 'Ï' => cp1252_score += 1,
            '\u{FFFD}' => cp1252_score -= 5,
            c if MOJIBAKE_CHARS.contains(c) => cp1252_score -= 2,
            _ => {}
        }
    }
    // Undefined Windows-1252 C1 slots (e.g. 0x8D=Ť, 0x8F=Ź, 0x9D=ť in CP1250) strongly argue against CP1252.
    for &b in raw {
        if matches!(b, 0x81 | 0x8D | 0x8F | 0x90 | 0x9D) {
            cp1252_score -= 4;
        }
    }
    for bigram in UTF8_AS_1252_MOJIBAKE_BIGRAMS {
        cp1252_score -= (cp1252.matches(bigram).count() as i32) * 4;
    }

    (cp1250_score, cp1252_score)
}

/// Detects BOM-less UTF-16LE / UTF-16BE by checking for strong odd/even NUL byte cadence
/// (SRT timestamps and ASCII punctuation always produce NUL high bytes in UTF-16).
fn detect_bomless_utf16(raw: &[u8]) -> Option<(&'static Encoding, &'static str)> {
    let sample_len = raw.len().min(4096) & !1;
    if sample_len < 8 {
        return None;
    }
    let pairs = sample_len / 2;
    let mut even_nuls = 0usize;
    let mut odd_nuls = 0usize;
    for pair in raw[..sample_len].as_chunks::<2>().0 {
        if pair[0] == 0 {
            even_nuls += 1;
        }
        if pair[1] == 0 {
            odd_nuls += 1;
        }
    }
    if odd_nuls >= 4 && odd_nuls * 100 >= pairs * 25 && even_nuls * 100 <= pairs * 5 {
        return Some((UTF_16LE, "utf-16le"));
    }
    if even_nuls >= 4 && even_nuls * 100 >= pairs * 25 && odd_nuls * 100 <= pairs * 5 {
        return Some((UTF_16BE, "utf-16be"));
    }
    None
}

/// Decodes raw subtitle bytes (UTF-8/UTF-16LE/UTF-16BE BOM, BOM-less UTF-16, valid UTF-8, or legacy
/// 8-bit encodings such as Windows-1250/Windows-1252) without corrupting near-valid UTF-8 or Western text.
pub fn decode_subtitle_bytes(raw: &[u8]) -> (String, String) {
    // 1) Respect explicit BOMs first (handles UTF-8 BOM, UTF-16LE, and UTF-16BE from Windows editors)
    let mut data = raw;
    if let Some((enc, bom_len)) = Encoding::for_bom(raw) {
        let (cow, _, had_errors) = enc.decode(&raw[bom_len..]);
        if !had_errors || enc != UTF_8 {
            let label = if enc == UTF_8 {
                "utf-8-sig".to_string()
            } else {
                format!("{}-bom", enc.name().to_lowercase())
            };
            return (strip_nuls(cow.into_owned()), label);
        }
        // UTF-8 BOM followed by invalid UTF-8 bytes: fall through to heuristic detection on payload
        data = &raw[bom_len..];
    }

    // 2) Detect BOM-less UTF-16LE / UTF-16BE BEFORE `from_utf8` (NUL bytes are valid ASCII in UTF-8!)
    if let Some((enc, label)) = detect_bomless_utf16(data) {
        let (cow, _, _) = enc.decode(data);
        return (strip_nuls(cow.into_owned()), label.to_string());
    }

    // 3) Clean valid UTF-8 (fast path)
    if let Ok(valid_utf8) = std::str::from_utf8(data) {
        return (strip_nuls(valid_utf8.to_string()), "utf-8".to_string());
    }

    // 4) Heuristic detection via chardetng
    let mut detector = EncodingDetector::new();
    detector.feed(data, true);
    let guessed: &'static Encoding = detector.guess(None, true);

    // If chardetng identified UTF-8 (e.g. a 99.9% valid UTF-8 file with a single stray/truncated byte),
    // decode as lossy UTF-8 rather than mangling every multi-byte character as Windows-1250!
    if guessed == UTF_8 {
        let (utf8_cow, _, _) = UTF_8.decode(data);
        let (cp1250_cow, _, _) = WINDOWS_1250.decode(data);
        let utf8_repl = utf8_cow.chars().filter(|&c| c == '\u{FFFD}').count();
        // Only override to CP1250 if UTF-8 had many replacement chars AND CP1250 scores strictly better
        if utf8_repl >= 3 && czech_score(&cp1250_cow) > czech_score(&utf8_cow) + 4 {
            return (strip_nuls(cp1250_cow.into_owned()), "windows-1250".to_string());
        }
        return (strip_nuls(utf8_cow.into_owned()), "utf-8".to_string());
    }

    if guessed == WINDOWS_1250 {
        let (cp1250_cow, _, _) = WINDOWS_1250.decode(data);
        return (strip_nuls(cp1250_cow.into_owned()), "windows-1250".to_string());
    }

    let (guessed_cow, _, _) = guessed.decode(data);
    let guessed_name = guessed.name().to_lowercase();
    let suspect = matches!(
        guessed_name.as_str(),
        "windows-1252" | "iso-8859-1" | "iso-8859-2" | "macintosh" | "x-mac-cyrillic"
    );
    if suspect {
        let (cp1250_cow, _, _) = WINDOWS_1250.decode(data);
        let has_distinctive_cp1250 = data.iter().any(|&b| {
            matches!(b, 0x8A | 0x8C | 0x8D | 0x8E | 0x8F | 0x9A | 0x9C | 0x9D | 0x9E | 0x9F | 0xE8 | 0xEC | 0xF8 | 0xF9)
        });
        let (cp_score, gu_score) = if matches!(guessed_name.as_str(), "windows-1252" | "iso-8859-1") {
            cp1250_vs_cp1252_scores(data, &cp1250_cow, &guessed_cow)
        } else {
            (czech_score(&cp1250_cow), czech_score(&guessed_cow))
        };
        if has_distinctive_cp1250 && cp_score > gu_score + 2 {
            return (strip_nuls(cp1250_cow.into_owned()), "windows-1250".to_string());
        }
    }

    (strip_nuls(guessed_cow.into_owned()), guessed_name)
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
                && let Some(close_rel) = rest.find(['>', '\n', '\r'])
                && rest_bytes[close_rel] == b'>'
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
                    let is_fs_override = lp == "fs"
                        || (lp.starts_with("fs")
                            && lp.as_bytes()[2..].first().is_some_and(|&b| {
                                b.is_ascii_digit() || matches!(b, b'+' | b'-' | b'.' | b' ' | b'\t')
                            }));
                    let is_font_override = lp.starts_with("fn")
                        || is_fs_override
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
    let file = File::open(srt_path).map_err(|e| format!("Cannot read subtitles: {e}"))?;
    if let Ok(meta) = file.metadata()
        && meta.len() > MAX_SUBTITLE_BYTES
    {
        return Err(format!(
            "Subtitle file is too large ({} bytes; max {} MiB)",
            meta.len(),
            MAX_SUBTITLE_BYTES / (1024 * 1024)
        ));
    }
    let mut raw = Vec::new();
    file.take(MAX_SUBTITLE_BYTES + 1)
        .read_to_end(&mut raw)
        .map_err(|e| format!("Cannot read subtitles: {e}"))?;
    if (raw.len() as u64) > MAX_SUBTITLE_BYTES {
        return Err(format!(
            "Subtitle file exceeds {} MiB limit",
            MAX_SUBTITLE_BYTES / (1024 * 1024)
        ));
    }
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
    // Atomically create a unique filename (`create_new(true)`) so an active stream's subtitle file
    // can never be overwritten or clobbered via symlink/collision.
    let mut out_path = None;
    for _ in 0..8 {
        let unique_name = format!("subs_{}.srt", &Uuid::new_v4().simple().to_string()[..8]);
        let candidate = temp_dir.join(unique_name);
        match OpenOptions::new().write(true).create_new(true).open(&candidate) {
            Ok(mut f) => {
                f.write_all(final_srt.as_bytes())
                    .map_err(|e| format!("Cannot write UTF-8 subtitles: {e}"))?;
                out_path = Some(candidate);
                break;
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("Cannot write UTF-8 subtitles: {e}")),
        }
    }
    let out_path = out_path.ok_or_else(|| "Cannot allocate unique UTF-8 subtitle filename".to_string())?;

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

    #[test]
    fn test_western_nordic_cp1252_and_czech_cp1250_preservation() {
        use encoding_rs::WINDOWS_1252;

        // Danish / Norwegian CP1252 containing Å, å, ø, æ
        let danish = "1\n00:00:01,000 --> 00:00:04,000\nÅret går, øl og brød, før vi går på søen. Ærlig talt!";
        let (da_bytes, _, _) = WINDOWS_1252.encode(danish);
        let (da_text, da_enc) = decode_subtitle_bytes(da_bytes.as_ref());
        assert_eq!(da_enc, "windows-1252", "Danish misclassified as {da_enc}: {da_text}");
        assert!(da_text.contains("Året går, øl og brød"), "Got: {da_text}");

        // German CP1252 containing Ä, ä, ö, ü, ß
        let german = "1\n00:00:01,000 --> 00:00:04,000\nÄrger über große Häuser und Straße im März.";
        let (de_bytes, _, _) = WINDOWS_1252.encode(german);
        let (de_text, de_enc) = decode_subtitle_bytes(de_bytes.as_ref());
        assert_eq!(de_enc, "windows-1252", "German misclassified as {de_enc}: {de_text}");
        assert!(de_text.contains("Ärger über große Häuser"), "Got: {de_text}");

        // French CP1252 containing è, ù, À
        let french = "1\n00:00:01,000 --> 00:00:04,000\nTrès bien! Où est-il allé? À bientôt, mon frère!";
        let (fr_bytes, _, _) = WINDOWS_1252.encode(french);
        let (fr_text, fr_enc) = decode_subtitle_bytes(fr_bytes.as_ref());
        assert_eq!(fr_enc, "windows-1252", "French misclassified as {fr_enc}: {fr_text}");
        assert!(fr_text.contains("Très bien! Où est-il allé? À bientôt"), "Got: {fr_text}");

        // Czech CP1250 must still be detected cleanly
        let czech = "1\n00:00:01,000 --> 00:00:04,000\nČeský film běží dobře a příšerně žluťoučký kůň úpěl.";
        let (cs_bytes, _, _) = WINDOWS_1250.encode(czech);
        let (cs_text, cs_enc) = decode_subtitle_bytes(cs_bytes.as_ref());
        assert_eq!(cs_enc, "windows-1250", "Czech misclassified as {cs_enc}: {cs_text}");
        assert!(cs_text.contains("Český film běží dobře"), "Got: {cs_text}");
    }

    #[test]
    fn test_bomless_utf16_decoding_and_nul_stripping() {
        let sample = "1\r\n00:00:01,000 --> 00:00:04,000\r\nHello world!\r\n";
        let mut le_bytes = Vec::new();
        for u in sample.encode_utf16() {
            le_bytes.extend_from_slice(&u.to_le_bytes());
        }
        let (le_text, le_enc) = decode_subtitle_bytes(&le_bytes);
        assert_eq!(le_enc, "utf-16le");
        assert!(le_text.contains("Hello world!"));
        assert!(!le_text.contains('\0'));

        let mut be_bytes = Vec::new();
        for u in sample.encode_utf16() {
            be_bytes.extend_from_slice(&u.to_be_bytes());
        }
        let (be_text, be_enc) = decode_subtitle_bytes(&be_bytes);
        assert_eq!(be_enc, "utf-16be");
        assert!(be_text.contains("Hello world!"));
        assert!(!be_text.contains('\0'));
    }

    #[test]
    fn test_unclosed_font_tag_and_fscx_preservation() {
        let input = "1\n00:00:01,000 --> 00:00:02,000\n<font color=\"#ffff00\" unclosed line\n2\n00:00:03,000 --> 00:00:05,000\nSecond cue must survive!\n{\\fscx120\\fscy80\\fsp2\\fs24\\an8}Scaled text\n";
        let cleaned = strip_inline_font_overrides(input);
        assert!(cleaned.contains("00:00:03,000 --> 00:00:05,000"), "Unclosed <font swallowed timestamp: {cleaned}");
        assert!(cleaned.contains("Second cue must survive!"), "Unclosed <font swallowed next cue: {cleaned}");
        assert!(cleaned.contains("{\\fscx120\\fscy80\\fsp2\\an8}Scaled text"), "Got: {cleaned}");
        assert!(!cleaned.contains("\\fs24"), "Got: {cleaned}");
    }

    #[test]
    fn test_convert_srt_rejects_oversized_file() {
        let dir = std::env::temp_dir().join(format!(
            "txcaster_sub_big_{}_{}",
            std::process::id(),
            &Uuid::new_v4().simple().to_string()[..8]
        ));
        let _ = fs::create_dir_all(&dir);
        let big_path = dir.join("oversized.srt");
        let f = File::create(&big_path).unwrap();
        f.set_len(MAX_SUBTITLE_BYTES + 1024).unwrap();
        drop(f);

        let err = convert_srt_to_utf8(&big_path, &dir).unwrap_err();
        assert!(err.contains("too large") || err.contains("limit"), "Unexpected err: {err}");

        let _ = fs::remove_dir_all(&dir);
    }
}
