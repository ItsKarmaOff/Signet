//! `chrome.i18n`: the page script runs `getMessage` and `getUILanguage` from the data it was given; the host answers
//! `getAcceptLanguages` from the real settings and `detectLanguage` with a language detector (whatlang).

use super::{errors, ApiNamespace, CallCx, Reply};
use crate::host::{Effect, ExtensionHost};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use whatlang::{Detector, Lang};

pub struct I18n;

impl ApiNamespace for I18n {
    fn name(&self) -> &'static str {
        "i18n"
    }

    fn methods(&self, _: &ExtensionHost) -> Vec<String> {
        vec!["i18n.getAllMessages".into(), "i18n.getAcceptLanguages".into(), "i18n.detectLanguage".into()]
    }

    /// `getAllMessages` is plumbing of the page script: `getMessage` runs there, from these messages.
    fn internal(&self, method: &str) -> Option<&'static [&'static str]> {
        (method == "i18n.getAllMessages").then_some(&[][..])
    }

    fn call(&self, host: &mut ExtensionHost, cx: &CallCx<'_>, method: &str, args: &[Value], _: &mut Vec<Effect>) -> Reply {
        match method {
            "i18n.getAllMessages" => Reply::json(host.all_messages(cx.ext, cx.manifest)),
            "i18n.getAcceptLanguages" => Reply::json(json!(host.accept_languages())),
            "i18n.detectLanguage" => Reply::json(detect(args.first().and_then(|t| t.as_str()).unwrap_or(""))),
            _ => Reply::err(errors::not_supported(method)),
        }
    }
}

impl ExtensionHost {
    /// The languages of the user's settings, like the `Accept-Language` header (never empty).
    pub(crate) fn accept_languages(&self) -> Vec<String> {
        let l = (self.cfg.accept_languages)();
        if l.is_empty() { vec![self.cfg.locale.clone()] } else { l }
    }
}

/// ISO 639-3 (what the detector knows) to the codes Chrome's detector reports.
fn code(l: Lang) -> &'static str {
    match l {
        Lang::Epo => "eo", Lang::Eng => "en", Lang::Rus => "ru", Lang::Cmn => "zh", Lang::Spa => "es", Lang::Por => "pt",
        Lang::Ita => "it", Lang::Ben => "bn", Lang::Fra => "fr", Lang::Deu => "de", Lang::Ukr => "uk", Lang::Kat => "ka",
        Lang::Ara => "ar", Lang::Hin => "hi", Lang::Jpn => "ja", Lang::Heb => "he", Lang::Yid => "yi", Lang::Pol => "pl",
        Lang::Amh => "am", Lang::Jav => "jv", Lang::Kor => "ko", Lang::Nob => "no", Lang::Dan => "da", Lang::Swe => "sv",
        Lang::Fin => "fi", Lang::Tur => "tr", Lang::Nld => "nl", Lang::Hun => "hu", Lang::Ces => "cs", Lang::Ell => "el",
        Lang::Bul => "bg", Lang::Bel => "be", Lang::Mar => "mr", Lang::Kan => "kn", Lang::Ron => "ro", Lang::Slv => "sl",
        Lang::Hrv => "hr", Lang::Srp => "sr", Lang::Mkd => "mk", Lang::Lit => "lt", Lang::Lav => "lv", Lang::Est => "et",
        Lang::Tam => "ta", Lang::Vie => "vi", Lang::Urd => "ur", Lang::Tha => "th", Lang::Guj => "gu", Lang::Uzb => "uz",
        Lang::Pan => "pa", Lang::Aze => "az", Lang::Ind => "id", Lang::Tel => "te", Lang::Pes => "fa", Lang::Mal => "ml",
        Lang::Ori => "or", Lang::Mya => "my", Lang::Nep => "ne", Lang::Sin => "si", Lang::Khm => "km", Lang::Tuk => "tk",
        Lang::Aka => "ak", Lang::Zul => "zu", Lang::Sna => "sn", Lang::Afr => "af", Lang::Lat => "la", Lang::Slk => "sk",
        Lang::Cat => "ca", Lang::Tgl => "tl", Lang::Hye => "hy", Lang::Cym => "cy",
    }
}

/// `{ isReliable, languages: [{ language, percentage }] }`: the text is cut into sentences and lines, each is detected
/// alone, and a language's percentage is its share of the reliably detected text (the top ones, at most three).
pub fn detect(text: &str) -> Value {
    let detector = Detector::new();
    let whole = detector.detect(text);
    let mut share: BTreeMap<&'static str, usize> = BTreeMap::new();
    for seg in text.split(|c| matches!(c, '\n' | '.' | '!' | '?' | '。' | '！' | '？')) {
        let seg = seg.trim();
        if seg.chars().count() < 3 {
            continue;
        }
        if let Some(i) = detector.detect(seg).filter(|i| i.is_reliable()) {
            *share.entry(code(i.lang())).or_default() += seg.len();
        }
    }
    // A text with no reliable sentence still has its overall guess, flagged as unreliable.
    let Some(whole) = whole else { return json!({ "isReliable": false, "languages": [] }) };
    if share.is_empty() {
        return json!({ "isReliable": false, "languages": [{ "language": code(whole.lang()), "percentage": 100 }] });
    }
    let total: usize = share.values().sum();
    let mut list: Vec<(&str, usize)> = share.into_iter().collect();
    list.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    list.truncate(3);
    let languages: Vec<Value> = list.iter().map(|(l, n)| json!({ "language": l, "percentage": (n * 100 + total / 2) / total })).collect();
    let top = list.first().map(|(_, n)| n * 100 / total).unwrap_or(0);
    json!({ "isReliable": whole.is_reliable() && top >= 50, "languages": languages })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clear_text_is_detected_and_reliable() {
        let r = detect("The quick brown fox jumps over the lazy dog. It was a sunny afternoon in the park and everybody was happy.");
        assert_eq!(r["isReliable"], true);
        assert_eq!(r["languages"][0]["language"], "en");
        assert_eq!(r["languages"][0]["percentage"], 100);
    }

    #[test]
    fn other_languages_use_two_letter_codes() {
        let fr = detect("Bonjour tout le monde, ceci est une phrase écrite entièrement en français pour le test.");
        assert_eq!(fr["languages"][0]["language"], "fr");
        let ja = detect("これは日本語で書かれた文章です。今日はとても良い天気ですね。");
        assert_eq!(ja["languages"][0]["language"], "ja");
    }

    #[test]
    fn a_mixed_text_reports_each_language_with_its_share() {
        let r = detect("The weather is really nice today and we are going to walk in the forest.\nLe temps est vraiment agréable aujourd'hui et nous allons nous promener dans la forêt.\nThe children are playing outside with their dog and the ball.");
        let langs = r["languages"].as_array().unwrap();
        assert_eq!(langs[0]["language"], "en");
        assert!(langs.iter().any(|l| l["language"] == "fr"));
        let sum: i64 = langs.iter().map(|l| l["percentage"].as_i64().unwrap()).sum();
        assert!((98..=102).contains(&sum), "{sum}");
        assert!(langs[0]["percentage"].as_i64().unwrap() > langs[1]["percentage"].as_i64().unwrap());
    }

    #[test]
    fn nothing_to_detect_is_not_reliable_and_empty() {
        assert_eq!(detect(""), json!({ "isReliable": false, "languages": [] }));
        assert_eq!(detect("   \n  "), json!({ "isReliable": false, "languages": [] }));
        assert_eq!(detect("12345 67890")["isReliable"], false);
    }
}
