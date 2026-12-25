//! Language codes: files say `eng`, `en`, `English`; settings say `en`.

/// (ISO 639-1, ISO 639-2 codes, English name)
const LANGUAGES: &[(&str, &[&str], &str)] = &[
    ("ar", &["ara"], "arabic"),
    ("bg", &["bul"], "bulgarian"),
    ("bn", &["ben"], "bengali"),
    ("ca", &["cat"], "catalan"),
    ("cs", &["ces", "cze"], "czech"),
    ("da", &["dan"], "danish"),
    ("de", &["deu", "ger"], "german"),
    ("el", &["ell", "gre"], "greek"),
    ("en", &["eng"], "english"),
    ("es", &["spa"], "spanish"),
    ("et", &["est"], "estonian"),
    ("fa", &["fas", "per"], "persian"),
    ("fi", &["fin"], "finnish"),
    ("fr", &["fra", "fre"], "french"),
    ("he", &["heb"], "hebrew"),
    ("hi", &["hin"], "hindi"),
    ("hr", &["hrv"], "croatian"),
    ("hu", &["hun"], "hungarian"),
    ("id", &["ind"], "indonesian"),
    ("is", &["isl", "ice"], "icelandic"),
    ("it", &["ita"], "italian"),
    ("ja", &["jpn"], "japanese"),
    ("ko", &["kor"], "korean"),
    ("lt", &["lit"], "lithuanian"),
    ("lv", &["lav"], "latvian"),
    ("mk", &["mkd", "mac"], "macedonian"),
    ("ml", &["mal"], "malayalam"),
    ("ms", &["msa", "may"], "malay"),
    ("nl", &["nld", "dut"], "dutch"),
    ("no", &["nor", "nob", "nno"], "norwegian"),
    ("pl", &["pol"], "polish"),
    ("pt", &["por"], "portuguese"),
    ("ro", &["ron", "rum"], "romanian"),
    ("ru", &["rus"], "russian"),
    ("sk", &["slk", "slo"], "slovak"),
    ("sl", &["slv"], "slovenian"),
    ("sq", &["sqi", "alb"], "albanian"),
    ("sr", &["srp"], "serbian"),
    ("sv", &["swe"], "swedish"),
    ("ta", &["tam"], "tamil"),
    ("te", &["tel"], "telugu"),
    ("th", &["tha"], "thai"),
    ("tl", &["tgl"], "tagalog"),
    ("tr", &["tur"], "turkish"),
    ("uk", &["ukr"], "ukrainian"),
    ("ur", &["urd"], "urdu"),
    ("vi", &["vie"], "vietnamese"),
    ("zh", &["zho", "chi"], "chinese"),
];

/// The two-letter code of a code or English name, `None` if unknown
/// (`und` included). Regions are ignored: `pt-BR` is `pt`.
pub fn code2(s: &str) -> Option<&'static str> {
    let s = s.trim().to_ascii_lowercase();
    let base = s.split(['-', '_']).next().unwrap_or("");
    LANGUAGES
        .iter()
        .find(|(two, three, name)| *two == base || three.contains(&base) || *name == s)
        .map(|l| l.0)
}

/// The English name of a two-letter code.
pub fn name(code: &str) -> Option<&'static str> {
    LANGUAGES.iter().find(|l| l.0 == code).map(|l| l.2)
}

/// Every known language: (two-letter code, English name).
pub fn all() -> impl Iterator<Item = (&'static str, &'static str)> {
    LANGUAGES.iter().map(|l| (l.0, l.2))
}

/// The three-letter code media files use.
pub fn code3(code: &str) -> Option<&'static str> {
    LANGUAGES.iter().find(|l| l.0 == code).map(|l| l.1[0])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes() {
        assert_eq!(code2("eng"), Some("en"));
        assert_eq!(code2("en"), Some("en"));
        assert_eq!(code2("GER"), Some("de"));
        assert_eq!(code2("English"), Some("en"));
        assert_eq!(code2("pt-BR"), Some("pt"));
        assert_eq!(code2("und"), None);
        assert_eq!(code2(""), None);
        assert_eq!(name("fr"), Some("french"));
    }
}
