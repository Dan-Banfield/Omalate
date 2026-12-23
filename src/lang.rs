use lingua::{Language, LanguageDetector, LanguageDetectorBuilder};

use crate::grouping::{is_cjk_char, is_kana, is_standalone_handle};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LangDecision {
    Foreign {
        lang_code: String,
        lang_name: String,
    },
    Skip,
}

pub struct LangFilter {
    detector: LanguageDetector,
    cjk_detector: LanguageDetector,
}

impl Default for LangFilter {
    fn default() -> Self {
        Self::new()
    }
}

impl LangFilter {
    pub fn new() -> Self {
        let languages = vec![
            Language::English,
            Language::Spanish,
            Language::French,
            Language::German,
            Language::Italian,
            Language::Portuguese,
            Language::Dutch,
            Language::Polish,
            Language::Danish,
            Language::Swedish,
            Language::Bokmal,
            Language::Nynorsk,
            Language::Chinese,
            Language::Japanese,
        ];
        let detector = LanguageDetectorBuilder::from_languages(&languages)
            .with_preloaded_language_models()
            .build();
        let cjk_detector =
            LanguageDetectorBuilder::from_languages(&[Language::Chinese, Language::Japanese])
                .with_preloaded_language_models()
                .build();
        Self {
            detector,
            cjk_detector,
        }
    }

    pub fn classify(&self, text: &str) -> LangDecision {
        let trimmed = text.trim();
        if trimmed.is_empty() || is_noise(trimmed) || is_lone_icon_glyph(trimmed) {
            return LangDecision::Skip;
        }

        // CJK fast-path: keep even 1-2 character labels like 設定 or 送信.
        if trimmed.chars().any(is_kana) {
            return LangDecision::Foreign {
                lang_code: "ja".to_string(),
                lang_name: "Japanese".to_string(),
            };
        }
        if trimmed.chars().any(is_cjk_char) {
            let lang = self
                .cjk_detector
                .detect_language_of(trimmed)
                .unwrap_or(Language::Chinese);
            let (code, name) = lang_info(lang);
            return LangDecision::Foreign {
                lang_code: code.to_string(),
                lang_name: name.to_string(),
            };
        }

        if looks_like_code(trimmed) {
            return LangDecision::Skip;
        }

        // Strip @handles before Latin scoring so usernames never skew Lingua.
        let cleaned = strip_handles(trimmed);
        let cleaned = cleaned.trim();
        if cleaned.is_empty() || is_noise(cleaned) || looks_like_code(cleaned) {
            return LangDecision::Skip;
        }

        let alpha_chars = cleaned.chars().filter(|c| c.is_alphabetic()).count();
        let word_count = cleaned
            .split_whitespace()
            .filter(|w| w.chars().any(|c| c.is_alphabetic()))
            .count();
        if alpha_chars < 2 {
            return LangDecision::Skip;
        }

        let has_diacritics = has_non_english_latin_diacritics(cleaned);
        if !has_diacritics && word_count < 2 && alpha_chars < 8 {
            return LangDecision::Skip;
        }

        let confs = self.detector.compute_language_confidence_values(cleaned);
        let Some((top_lang, top_conf)) = confs.first().copied() else {
            return LangDecision::Skip;
        };
        let en_conf = confs
            .iter()
            .find(|(l, _)| *l == Language::English)
            .map(|(_, c)| *c)
            .unwrap_or(0.0);

        if has_diacritics {
            if top_lang != Language::English && top_conf >= 0.45 {
                let (code, name) = lang_info(top_lang);
                return LangDecision::Foreign {
                    lang_code: code.to_string(),
                    lang_name: name.to_string(),
                };
            }
            if en_conf < 0.70
                && let Some((best_non_en, best_conf)) =
                    confs.iter().find(|(l, _)| *l != Language::English).copied()
                && best_conf >= 0.20
            {
                let (code, name) = lang_info(best_non_en);
                return LangDecision::Foreign {
                    lang_code: code.to_string(),
                    lang_name: name.to_string(),
                };
            }
            // Inverted punctuation (¡/¿), ñ, or ß strongly signals non-English even for short phrases.
            if has_unambiguous_foreign_marker(cleaned) {
                let fallback = if cleaned.contains(['¡', '¿', 'ñ', 'Ñ']) {
                    Language::Spanish
                } else if cleaned.contains('ß') {
                    Language::German
                } else {
                    confs
                        .iter()
                        .find(|(l, _)| *l != Language::English)
                        .map(|(l, _)| *l)
                        .unwrap_or(Language::Spanish)
                };
                let (code, name) = lang_info(fallback);
                return LangDecision::Foreign {
                    lang_code: code.to_string(),
                    lang_name: name.to_string(),
                };
            }
            return LangDecision::Skip;
        }

        // Pure ASCII Latin: allow closely related sibling languages (e.g. es/pt, da/no)
        // to split probability mass as long as English confidence is clearly low.
        if top_lang != Language::English
            && ((top_conf >= 0.50 && (top_conf - en_conf) >= 0.25)
                || (en_conf < 0.12 && top_conf >= 0.20 && (top_conf - en_conf) >= 0.12))
        {
            let (code, name) = lang_info(top_lang);
            return LangDecision::Foreign {
                lang_code: code.to_string(),
                lang_name: name.to_string(),
            };
        }

        LangDecision::Skip
    }
}

fn lang_info(lang: Language) -> (&'static str, &'static str) {
    match lang {
        Language::English => ("en", "English"),
        Language::Spanish => ("es", "Spanish"),
        Language::French => ("fr", "French"),
        Language::German => ("de", "German"),
        Language::Italian => ("it", "Italian"),
        Language::Portuguese => ("pt", "Portuguese"),
        Language::Dutch => ("nl", "Dutch"),
        Language::Polish => ("pl", "Polish"),
        Language::Danish => ("da", "Danish"),
        Language::Swedish => ("sv", "Swedish"),
        Language::Bokmal | Language::Nynorsk => ("no", "Norwegian"),
        Language::Chinese => ("zh", "Chinese"),
        Language::Japanese => ("ja", "Japanese"),
    }
}

fn has_unambiguous_foreign_marker(text: &str) -> bool {
    text.chars().any(|c| matches!(c, '¡' | '¿' | 'ñ' | 'Ñ' | 'ß' | 'ł' | 'Ł' | 'ø' | 'Ø' | 'æ' | 'Æ'))
}

fn has_non_english_latin_diacritics(text: &str) -> bool {
    text.chars().any(|c| {
        matches!(
            c,
            'ñ' | 'Ñ'
                | '¿'
                | '¡'
                | 'ß'
                | 'ü'
                | 'Ü'
                | 'ö'
                | 'Ö'
                | 'ä'
                | 'Ä'
                | 'ç'
                | 'Ç'
                | 'é'
                | 'É'
                | 'è'
                | 'È'
                | 'ê'
                | 'Ê'
                | 'à'
                | 'À'
                | 'â'
                | 'Â'
                | 'ô'
                | 'Ô'
                | 'î'
                | 'Î'
                | 'û'
                | 'Û'
                | 'ù'
                | 'Ù'
                | 'ë'
                | 'Ë'
                | 'ï'
                | 'Ï'
                | 'ó'
                | 'Ó'
                | 'á'
                | 'Á'
                | 'í'
                | 'Í'
                | 'ú'
                | 'Ú'
                | 'ã'
                | 'Ã'
                | 'õ'
                | 'Õ'
                | 'ł'
                | 'Ł'
                | 'ą'
                | 'Ą'
                | 'ę'
                | 'Ę'
                | 'ś'
                | 'Ś'
                | 'ź'
                | 'Ź'
                | 'ż'
                | 'Ż'
                | 'ć'
                | 'Ć'
                | 'ń'
                | 'Ń'
                | 'ø'
                | 'Ø'
                | 'æ'
                | 'Æ'
                | 'å'
                | 'Å'
        )
    })
}

fn is_lone_icon_glyph(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(ch) = chars.next() else {
        return false;
    };
    if chars.next().is_some() {
        return false;
    }
    matches!(
        ch,
        '口' | '囗'
            | '回'
            | '日'
            | '目'
            | '田'
            | '凸'
            | '凹'
            | '〇'
            | 'ー'
            | '一'
            | '二'
            | '三'
            | '十'
            | '人'
            | '八'
            | '入'
            | 'ノ'
            | 'メ'
            | '×'
            | 'レ'
            | 'コ'
            | 'ロ'
    )
}

fn strip_handles(s: &str) -> String {
    s.split_whitespace()
        .filter(|tok| !is_standalone_handle(tok))
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_noise(s: &str) -> bool {
    if is_standalone_handle(s) {
        return true;
    }
    let lower = s.to_ascii_lowercase();
    if lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("www.")
        || lower.starts_with("~/")
    {
        return true;
    }

    // Looks like a Unix file path without spaces.
    if !s.contains(' ') && s.starts_with('/') && s.len() > 2 {
        return true;
    }

    // Email address without spaces.
    if !s.contains(' ') && s.contains('@') && s.contains('.') {
        return true;
    }

    // Domain-like single token (e.g., example.com).
    if !s.contains(' ')
        && s.contains('.')
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '/' | ':' | '_' | '?'))
        && !s.ends_with('.')
        && s.split('.')
            .next_back()
            .map(|tld| tld.len() >= 2 && tld.len() <= 6 && tld.chars().all(|c| c.is_ascii_alphabetic()))
            .unwrap_or(false)
    {
        return true;
    }

    // Pure digits, timestamps, currency, punctuation.
    if !s.chars().any(|c| c.is_alphabetic() || is_cjk_char(c)) {
        return true;
    }

    false
}

fn looks_like_code(s: &str) -> bool {
    if s.contains("::") || s.starts_with("--") {
        return true;
    }
    let tokens: Vec<&str> = s.split_whitespace().collect();
    if tokens.len() == 1 {
        let tok = tokens[0];
        if tok.contains('_') && tok.is_ascii() {
            return true;
        }
        // Simple camelCase single token (e.g. getElementById).
        if tok.is_ascii() {
            let mut has_lower = false;
            let mut has_internal_upper = false;
            for (i, ch) in tok.chars().enumerate() {
                if ch.is_ascii_lowercase() {
                    has_lower = true;
                } else if i > 0 && ch.is_ascii_uppercase() && has_lower {
                    has_internal_upper = true;
                }
            }
            if has_lower && has_internal_upper {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::OnceLock;

    fn filter() -> &'static LangFilter {
        static F: OnceLock<LangFilter> = OnceLock::new();
        F.get_or_init(LangFilter::new)
    }

    #[test]
    fn skips_english_ui_and_noise() {
        for s in [
            "File",
            "Edit",
            "View",
            "Settings",
            "Cancel",
            "Search the web",
            "2026-12-23 23:04",
            "$19.99",
            "https://example.com/path",
            "/home/dbanfi/.config",
            "user@example.com",
            "snake_case_identifier",
            "getElementById",
            "std::collections::HashMap",
            "--no-cache",
            "A",
            "口",
            "ロ",
            "〇",
            "@Doodcijenebejxi",
            "Jacku @Doodcijenebejxi",
        ] {
            assert_eq!(filter().classify(s), LangDecision::Skip, "expected skip for {s:?}");
        }
    }

    #[test]
    fn detects_japanese_and_chinese() {
        assert!(matches!(
            filter().classify("お疲れ様です"),
            LangDecision::Foreign { lang_code, .. } if lang_code == "ja"
        ));
        assert!(matches!(
            filter().classify("猫の手も借りたい"),
            LangDecision::Foreign { lang_code, .. } if lang_code == "ja"
        ));
        assert!(matches!(
            filter().classify("設定"),
            LangDecision::Foreign { .. }
        ));
        assert!(matches!(
            filter().classify("加油！明天会更好"),
            LangDecision::Foreign { lang_code, .. } if lang_code == "zh"
        ));
    }

    #[test]
    fn detects_european_idioms() {
        for (phrase, expected) in [
            ("¡No me digas!", "es"),
            ("No hay mal que por bien no venga", "es"),
            ("Il pleut des cordes aujourd'hui", "fr"),
            ("Schadenfreude ist die schönste Freude", "de"),
            ("In bocca al lupo per domani", "it"),
            ("Não há mal que sempre dure", "pt"),
            ("Wszystko będzie dobrze jutro", "pl"),
            ("Det regner skomagerdrenge i dag", "da"),
        ] {
            match filter().classify(phrase) {
                LangDecision::Foreign { lang_code, .. } => {
                    assert_eq!(lang_code, expected, "unexpected language for {phrase:?}");
                }
                LangDecision::Skip => panic!("expected foreign for {phrase:?}"),
            }
        }
    }
}
