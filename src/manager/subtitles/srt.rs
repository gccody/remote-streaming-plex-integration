//! Reading, checking and cleaning SRT files.

use std::sync::LazyLock;

use anyhow::{Result, bail};
use encoding_rs::Encoding;
use regex::Regex;

static TIMES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^\s*(\d{1,3}):(\d{2}):(\d{2})[,.](\d{1,3})\s*-->\s*(\d{1,3}):(\d{2}):(\d{2})[,.](\d{1,3})",
    )
    .expect("valid regex")
});
/// Advertising providers put into the text.
static ADS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)opensubtitles|osdb\.link|addic7ed|subscene|yts\.|yify|subdl|www\.|https?://|subtitles? by|sync(?:ed|hronized)? (?:and|&) correct",
    )
    .expect("valid regex")
});

struct Cue {
    /// Milliseconds.
    start: u64,
    end: u64,
    text: String,
}

/// The encodings a language's old subtitle files use.
fn legacy_encoding(lang: &str) -> &'static Encoding {
    use encoding_rs::*;
    match lang {
        "ru" | "bg" | "uk" | "sr" | "mk" => WINDOWS_1251,
        "cs" | "pl" | "hu" | "ro" | "hr" | "sl" | "sk" | "sq" => WINDOWS_1250,
        "el" => WINDOWS_1253,
        "tr" => WINDOWS_1254,
        "he" => WINDOWS_1255,
        "ar" | "fa" | "ur" => WINDOWS_1256,
        "et" | "lt" | "lv" => WINDOWS_1257,
        "vi" => WINDOWS_1258,
        "th" => WINDOWS_874,
        "zh" => GB18030,
        "ja" => SHIFT_JIS,
        "ko" => EUC_KR,
        _ => WINDOWS_1252,
    }
}

fn decode(bytes: &[u8], lang: &str) -> String {
    if let Some((enc, _)) = Encoding::for_bom(bytes) {
        return enc.decode(bytes).0.into_owned();
    }
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_owned(),
        Err(_) => legacy_encoding(lang).decode(bytes).0.into_owned(),
    }
}

fn parse(text: &str) -> Vec<Cue> {
    let mut cues: Vec<Cue> = Vec::new();
    let mut lines = text.lines().peekable();
    while let Some(line) = lines.next() {
        let Some(c) = TIMES.captures(line) else {
            continue;
        };
        let at = |i: usize| {
            let n = |k: usize| c[i + k].parse::<u64>().unwrap_or(0);
            // `,5` is half a second.
            let ms = format!("{:0<3}", &c[i + 3]).parse::<u64>().unwrap_or(0);
            ((n(0) * 60 + n(1)) * 60 + n(2)) * 1000 + ms
        };
        let (start, end) = (at(1), at(5));
        let mut body = Vec::new();
        while let Some(l) = lines.peek() {
            if TIMES.is_match(l) {
                // The number before the next cue isn't text.
                body.pop();
                break;
            }
            let l = lines.next().unwrap_or("").trim_end();
            if l.trim().is_empty() {
                break;
            }
            body.push(l.to_owned());
        }
        if !body.is_empty() && end > start {
            cues.push(Cue {
                start,
                end,
                text: body.join("\n"),
            });
        }
    }
    cues.sort_by_key(|c| c.start);
    cues
}

fn stamp(ms: u64) -> String {
    format!(
        "{:02}:{:02}:{:02},{:03}",
        ms / 3_600_000,
        ms / 60_000 % 60,
        ms / 1000 % 60,
        ms % 1000
    )
}

/// Turn a downloaded file into clean UTF-8 SRT, or refuse it: not a
/// subtitle, or made for a longer or much shorter cut. `duration` is the
/// video's, in seconds (0 = don't check).
pub fn tidy(bytes: &[u8], lang: &str, duration: f64) -> Result<String> {
    let text = decode(bytes, lang);
    let mut cues = parse(&text);
    if cues.is_empty() {
        bail!("not an SRT file");
    }
    // Ads sit at the very beginning and end; dialogue may mention a URL.
    let n = cues.len();
    let mut i = 0;
    cues.retain(|c| {
        i += 1;
        !((i <= 3 || i + 3 > n) && ADS.is_match(&c.text))
    });
    let Some(last) = cues.last() else {
        bail!("nothing but advertising");
    };
    if duration > 0.0 {
        let end = last.start as f64 / 1000.0;
        if end > duration + 30.0 {
            bail!("made for a longer version ({end:.0} s, the video has {duration:.0} s)");
        }
        // Dialogue rarely ends before half time.
        if duration > 600.0 && end < duration * 0.5 {
            bail!("incomplete, or made for a shorter version");
        }
    }
    let mut out = String::with_capacity(text.len());
    for (i, c) in cues.iter().enumerate() {
        out += &format!(
            "{}\n{} --> {}\n{}\n\n",
            i + 1,
            stamp(c.start),
            stamp(c.end),
            c.text
        );
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SRT: &str = "\u{feff}1\r\n00:00:01,000 --> 00:00:02,000\r\nwww.example.com\r\n\r\n2\r\n00:00:03,5 --> 00:00:04,000\r\nHello\r\nthere\r\n3\r\n00:20:00,000 --> 00:20:01,000\r\nBye\r\n";

    #[test]
    fn cleans() {
        let t = tidy(SRT.as_bytes(), "en", 1300.0).unwrap();
        assert_eq!(
            t,
            "1\n00:00:03,500 --> 00:00:04,000\nHello\nthere\n\n2\n00:20:00,000 --> 00:20:01,000\nBye\n\n"
        );
    }

    #[test]
    fn refuses() {
        assert!(tidy(b"<html>", "en", 0.0).is_err());
        assert!(tidy(SRT.as_bytes(), "en", 900.0).is_err(), "longer cut");
        assert!(tidy(SRT.as_bytes(), "en", 7200.0).is_err(), "too short");
        assert!(tidy(SRT.as_bytes(), "en", 0.0).is_ok());
    }

    #[test]
    fn decodes_old_files() {
        let (b, _, _) =
            encoding_rs::WINDOWS_1251.encode("1\n00:00:01,000 --> 00:00:02,000\nПривет\n");
        assert!(tidy(&b, "ru", 0.0).unwrap().contains("Привет"));
        let b = b"1\n00:00:01,000 --> 00:00:02,000\ncaf\xe9\n";
        assert!(tidy(b, "fr", 0.0).unwrap().contains("café"));
    }
}
