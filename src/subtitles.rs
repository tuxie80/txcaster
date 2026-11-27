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

    // 3) Case-insensitive scan in folder
    let stem_lower = stem.to_lowercase();
    let prefix = format!("{stem_lower}.");
    let mut partial: Option<PathBuf> = None;

    if let Ok(entries) = fs::read_dir(parent) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let is_srt = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.eq_ignore_ascii_case("srt"))
                .unwrap_or(false);
            if !is_srt {
                continue;
            }
            let entry_stem = path
                .file_stem()
                .map(|s| s.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            if entry_stem == stem_lower {
                return Some(path);
            }
            if partial.is_none() && entry_stem.starts_with(&prefix) {
                partial = Some(path);
            }
        }
    }
    partial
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

/// Strips inline `<font ...>`, `</font>`, and ASS font/size/color override tags (`\fn`, `\fs`, `\c`, `\1c`)
/// from SRT text so user-selected Burn-in `force_style` is never silently overridden by MKV/SRT inline styling.
/// Preserves semantic tags like `<i>`, `</i>`, `<b>`, `</b>`, and ASS positioning like `{\an8}`.
pub fn strip_inline_font_overrides(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    while i < len {
        // 1) Strip <font ...> and </font> (case-insensitive)
        if bytes[i] == b'<' {
            let rest = &input[i..];
            let lower_prefix: String = rest.chars().take(7).collect::<String>().to_lowercase();
            let is_font_tag = lower_prefix.starts_with("<font ")
                || lower_prefix.starts_with("<font>")
                || lower_prefix.starts_with("</font>")
                || lower_prefix.starts_with("</font ");
            if is_font_tag && let Some(close_rel) = rest.find('>') {
                i += close_rel + 1;
                continue;
            }
        }

        // 2) Filter ASS override blocks `{...}`: remove \fn, \fs, \c, \1c, \3c, \4c, \bord, \shad tags
        if bytes[i] == b'{'
            && let Some(close_rel) = input[i..].find('}')
        {
            let inner = &input[i + 1..i + close_rel];
            if inner.starts_with('\\') {
                let mut kept = String::new();
                for part in inner.split('\\') {
                    if part.is_empty() {
                        continue;
                    }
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
                i += close_rel + 1;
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

/// Detects encoding (UTF-8, Windows-1250, ISO-8859-2, etc.) and writes a clean unique UTF-8 `.srt`.
pub fn convert_srt_to_utf8(srt_path: &Path, temp_dir: &Path) -> Result<PreparedSubtitle, String> {
    let raw = fs::read(srt_path).map_err(|e| format!("Cannot read subtitles: {e}"))?;

    let (text, detected_enc): (String, String) = if let Some(stripped) = raw.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        (String::from_utf8_lossy(stripped).into_owned(), "utf-8-sig".to_string())
    } else if let Ok(valid_utf8) = std::str::from_utf8(&raw) {
        (valid_utf8.to_string(), "utf-8".to_string())
    } else {
        let mut detector = EncodingDetector::new();
        detector.feed(&raw, true);
        let guessed: &'static Encoding = detector.guess(None, true);

        let (cp1250_cow, _, _) = WINDOWS_1250.decode(&raw);
        let (guessed_cow, _, _) = guessed.decode(&raw);

        let suspect = matches!(
            guessed.name().to_lowercase().as_str(),
            "windows-1252" | "iso-8859-1" | "iso-8859-2" | "macintosh" | "x-mac-cyrillic"
        );

        if guessed == WINDOWS_1250
            || guessed == UTF_8
            || (suspect && czech_score(&cp1250_cow) >= czech_score(&guessed_cow))
        {
            (cp1250_cow.into_owned(), "windows-1250".to_string())
        } else {
            (guessed_cow.into_owned(), guessed.name().to_lowercase())
        }
    };

    // Normalize line endings (\r\n + trailing blank line for both Smart TVs and FFmpeg libass)
    let cleaned = strip_inline_font_overrides(&text);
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
        let raw = "1\n00:00:01,000 --> 00:00:03,000\n<font face=\"Tahoma\" size=\"14\" color=\"#ffff00\"><i>Příliš žluťoučký</i></font>\n{\\an8\\fs16\\fnArial\\c&H00FF00&}Top line\n{\\fs20}Clean line\n";
        let cleaned = strip_inline_font_overrides(raw);
        assert!(cleaned.contains("<i>Příliš žluťoučký</i>"), "Got: {cleaned}");
        assert!(!cleaned.contains("<font"), "Got: {cleaned}");
        assert!(!cleaned.contains("</font>"), "Got: {cleaned}");
        assert!(cleaned.contains("{\\an8}Top line"), "Got: {cleaned}");
        assert!(cleaned.contains("\nClean line\n"), "Got: {cleaned}");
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

        // Verify unique output filenames don't collide
        let prep2 = convert_srt_to_utf8(&srt, &dir).unwrap();
        assert_ne!(prep.utf8_path, prep2.utf8_path);

        let _ = fs::remove_dir_all(&dir);
    }
}
