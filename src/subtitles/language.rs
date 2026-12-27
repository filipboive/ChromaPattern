//! Shared subtitle language names and aliases for discovery and the UI.

const LANGUAGES: &[(&str, &str, &[&str])] = &[
    ("ar", "Arabic", &["ara"]),
    ("bg", "Bulgarian", &["bul"]),
    ("ca", "Catalan", &["cat"]),
    ("cs", "Czech", &["ces", "cze"]),
    ("da", "Danish", &["dan"]),
    ("de", "German", &["deu", "ger"]),
    ("el", "Greek", &["ell", "gre"]),
    ("en", "English", &["eng"]),
    ("es", "Spanish", &["spa"]),
    ("et", "Estonian", &["est"]),
    ("fa", "Persian", &["fas", "per"]),
    ("fi", "Finnish", &["fin"]),
    ("fr", "French", &["fra", "fre"]),
    ("he", "Hebrew", &["heb", "iw"]),
    ("hi", "Hindi", &["hin"]),
    ("hr", "Croatian", &["hrv"]),
    ("hu", "Hungarian", &["hun"]),
    ("id", "Indonesian", &["ind"]),
    ("is", "Icelandic", &["isl", "ice"]),
    ("it", "Italian", &["ita"]),
    ("ja", "Japanese", &["jpn"]),
    ("ko", "Korean", &["kor"]),
    ("lt", "Lithuanian", &["lit"]),
    ("lv", "Latvian", &["lav"]),
    ("ms", "Malay", &["msa", "may"]),
    ("nl", "Dutch", &["nld", "dut"]),
    ("no", "Norwegian", &["nor", "nb", "nob", "bokmål"]),
    ("pl", "Polish", &["pol"]),
    ("pt", "Portuguese", &["por"]),
    ("ro", "Romanian", &["ron", "rum"]),
    ("ru", "Russian", &["rus"]),
    ("sk", "Slovak", &["slk", "slo"]),
    ("sl", "Slovenian", &["slv"]),
    ("sr", "Serbian", &["srp"]),
    ("sv", "Swedish", &["swe"]),
    ("ta", "Tamil", &["tam"]),
    ("te", "Telugu", &["tel"]),
    ("th", "Thai", &["tha"]),
    ("tr", "Turkish", &["tur"]),
    ("uk", "Ukrainian", &["ukr"]),
    ("vi", "Vietnamese", &["vie"]),
    ("zh", "Chinese", &["zho", "chi"]),
];

pub(super) fn canonical_language(token: &str) -> &str {
    LANGUAGES
        .iter()
        .find(|(_, name, aliases)| name.eq_ignore_ascii_case(token) || aliases.contains(&token))
        .map_or(token, |(code, _, _)| *code)
}

pub(crate) fn normalize_language(language: &str) -> String {
    canonical_language(&language.to_lowercase()).to_string()
}

pub fn language_name(code: &str) -> Option<&'static str> {
    LANGUAGES
        .iter()
        .find(|(key, _, _)| *key == code)
        .map(|(_, name, _)| *name)
}

pub fn language_label(code: &str) -> String {
    language_name(code).map_or_else(|| code.to_owned(), |name| format!("{name} ({code})"))
}
