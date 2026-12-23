//! The natural languages a voice session can work in.

use core::fmt;
use core::str::FromStr;

/// A natural language, limited to the ten that `Qwen3-TTS` speaks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Language {
    /// English.
    #[default]
    English,
    /// Chinese.
    Chinese,
    /// Japanese.
    Japanese,
    /// Korean.
    Korean,
    /// German.
    German,
    /// French.
    French,
    /// Spanish.
    Spanish,
    /// Italian.
    Italian,
    /// Portuguese.
    Portuguese,
    /// Russian.
    Russian,
}

impl Language {
    /// Every supported language.
    pub const ALL: [Self; 10] = [
        Self::English,
        Self::Chinese,
        Self::Japanese,
        Self::Korean,
        Self::German,
        Self::French,
        Self::Spanish,
        Self::Italian,
        Self::Portuguese,
        Self::Russian,
    ];

    /// Returns the language's name in English, for example `"Japanese"`.
    #[must_use]
    pub const fn english_name(self) -> &'static str {
        match self {
            Self::English => "English",
            Self::Chinese => "Chinese",
            Self::Japanese => "Japanese",
            Self::Korean => "Korean",
            Self::German => "German",
            Self::French => "French",
            Self::Spanish => "Spanish",
            Self::Italian => "Italian",
            Self::Portuguese => "Portuguese",
            Self::Russian => "Russian",
        }
    }

    /// Returns the language's ISO 639-1 code, for example `"ja"`.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::English => "en",
            Self::Chinese => "zh",
            Self::Japanese => "ja",
            Self::Korean => "ko",
            Self::German => "de",
            Self::French => "fr",
            Self::Spanish => "es",
            Self::Italian => "it",
            Self::Portuguese => "pt",
            Self::Russian => "ru",
        }
    }

    /// Returns `true` unless `ch` is a letter that this language is not written with.
    ///
    /// Digits, spaces, punctuation, symbols and Latin letters are accepted for every language,
    /// because names and loan words appear in all of them. Kana belongs to Japanese, Hangul to
    /// Korean, Han characters to Chinese, Japanese and Korean, and Cyrillic to Russian. Every other
    /// letter belongs to none of the supported languages.
    ///
    /// # Examples
    ///
    /// ```
    /// use voice_core::Language;
    ///
    /// assert!(Language::Japanese.is_written_with('ね'));
    /// assert!(!Language::English.is_written_with('ね'));
    /// ```
    #[must_use]
    pub fn is_written_with(self, ch: char) -> bool {
        if !ch.is_alphabetic() {
            return true;
        }
        match ch {
            // Latin: ASCII, ordinals, accented and extended, fullwidth.
            'A'..='Z'
            | 'a'..='z'
            | 'ª'
            | 'º'
            | '\u{C0}'..='\u{2AF}'
            | '\u{1E00}'..='\u{1EFF}'
            | '\u{FF21}'..='\u{FF3A}'
            | '\u{FF41}'..='\u{FF5A}' => true,
            // Hiragana, Katakana (with `ー`), repeat marks and halfwidth Katakana.
            '\u{3031}'..='\u{3035}'
            | '\u{3041}'..='\u{30FF}'
            | '\u{31F0}'..='\u{31FF}'
            | '\u{FF66}'..='\u{FF9F}' => matches!(self, Self::Japanese),
            // Hangul syllables and jamo.
            '\u{1100}'..='\u{11FF}'
            | '\u{3130}'..='\u{318F}'
            | '\u{A960}'..='\u{A97F}'
            | '\u{AC00}'..='\u{D7FF}'
            | '\u{FFA0}'..='\u{FFDC}' => matches!(self, Self::Korean),
            // Han ideographs, including `々`, `〆` and `〇`.
            '\u{3005}'..='\u{3007}'
            | '\u{303B}'
            | '\u{3400}'..='\u{4DBF}'
            | '\u{4E00}'..='\u{9FFF}'
            | '\u{F900}'..='\u{FAFF}'
            | '\u{20000}'..='\u{3FFFF}' => {
                matches!(self, Self::Chinese | Self::Japanese | Self::Korean)
            }
            // Cyrillic.
            '\u{400}'..='\u{52F}'
            | '\u{1C80}'..='\u{1C8F}'
            | '\u{2DE0}'..='\u{2DFF}'
            | '\u{A640}'..='\u{A69F}' => matches!(self, Self::Russian),
            _ => false,
        }
    }

    /// Returns the language to speak `text` in, when `self` is the reply language and
    /// `alternatives` are the other languages the text may be written in.
    ///
    /// That is `self` if it is written with every character of `text` (see
    /// [`Self::is_written_with`]). Otherwise it is the first of `alternatives` that is, or `self`
    /// if none is. A text that mixes scripts is not divided: it gets one language.
    ///
    /// # Examples
    ///
    /// ```
    /// use voice_core::Language;
    ///
    /// let inputs = [Language::English, Language::Japanese];
    /// let english = Language::English;
    /// assert_eq!(english.for_text("駅はどこですか。", &inputs), Language::Japanese);
    /// assert_eq!(english.for_text("Now you try.", &inputs), Language::English);
    /// ```
    #[must_use]
    pub fn for_text(self, text: &str, alternatives: &[Self]) -> Self {
        let writes = |language: &Self| text.chars().all(|ch| language.is_written_with(ch));
        if writes(&self) {
            return self;
        }
        alternatives.iter().copied().find(writes).unwrap_or(self)
    }
}

impl fmt::Display for Language {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.english_name())
    }
}

/// Error returned when a string is not the English name of a supported [`Language`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseLanguageError {
    name: String,
}

impl fmt::Display for ParseLanguageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "unknown language `{}` (expected one of: ", self.name)?;
        let mut separator = "";
        for language in Language::ALL {
            write!(f, "{separator}{language}")?;
            separator = ", ";
        }
        f.write_str(")")
    }
}

impl core::error::Error for ParseLanguageError {}

impl FromStr for Language {
    type Err = ParseLanguageError;

    /// Parses an English language name, ignoring ASCII letter case. Surrounding spaces are not
    /// trimmed.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|language| language.english_name().eq_ignore_ascii_case(s))
            .ok_or_else(|| ParseLanguageError { name: s.to_owned() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NAMES: [&str; 10] = [
        "English",
        "Chinese",
        "Japanese",
        "Korean",
        "German",
        "French",
        "Spanish",
        "Italian",
        "Portuguese",
        "Russian",
    ];

    #[test]
    fn all_lists_the_ten_languages_and_defaults_to_english() {
        assert_eq!(Language::ALL.map(Language::english_name), NAMES);
        assert_eq!(Language::ALL.map(|language| language.to_string()), NAMES);
        assert_eq!(Language::default(), Language::English);
    }

    #[test]
    fn every_language_has_its_iso_639_1_code() {
        assert_eq!(
            Language::ALL.map(Language::code),
            ["en", "zh", "ja", "ko", "de", "fr", "es", "it", "pt", "ru"]
        );
    }

    #[test]
    fn every_name_parses_back_in_any_letter_case() {
        for language in Language::ALL {
            let name = language.english_name();
            let alternating: String = name
                .chars()
                .enumerate()
                .map(|(index, ch)| {
                    if index % 2 == 0 {
                        ch.to_ascii_lowercase()
                    } else {
                        ch.to_ascii_uppercase()
                    }
                })
                .collect();
            for spelling in [
                name.to_owned(),
                name.to_lowercase(),
                name.to_uppercase(),
                alternating,
            ] {
                assert_eq!(spelling.parse(), Ok(language), "parse {spelling}");
            }
        }
    }

    /// The languages that accept every character of `text`.
    fn writers(text: &str) -> Vec<Language> {
        Language::ALL
            .into_iter()
            .filter(|language| text.chars().all(|ch| language.is_written_with(ch)))
            .collect()
    }

    #[test]
    fn every_language_accepts_latin_letters_and_non_letters_but_not_thai() {
        // Plain, accented and extended Latin, fullwidth, digits, spaces, punctuation and symbols.
        let shared = "AZazªºÀéñüßŒǅɐạỹＡＺａｚ 0129０９.,!?'-()。、！？・「」€+♪";
        for ch in shared.chars() {
            assert_eq!(writers(&ch.to_string()), Language::ALL, "{ch:?}");
        }
        assert_eq!(writers("ก"), []);
        for other in ["ע", "α", "ا", "अ"] {
            assert_eq!(writers(other), [], "{other}");
        }
    }

    #[test]
    fn each_script_is_accepted_only_by_the_languages_written_with_it() {
        let japanese = [Language::Japanese];
        let korean = [Language::Korean];
        let han = [Language::Chinese, Language::Japanese, Language::Korean];
        let russian = [Language::Russian];
        let cases: [(&str, &[Language]); 4] = [
            ("ぁんゝァヺーヿㇰㇿｦｰﾟ〱〵", &japanese),
            (
                "\u{1100}\u{11FF}ㄱㆎ\u{A960}\u{A97C}가힣\u{D7B0}\u{D7FB}ﾡￜ",
                &korean,
            ),
            ("々〆〇〻㐀䶿一鿿豈\u{FAD9}𠀀𰀀", &han),
            ("Ѐяӿԯ\u{1C80}\u{2DE0}Ꙁꚝ", &russian),
        ];
        for (letters, expected) in cases {
            for ch in letters.chars() {
                assert!(ch.is_alphabetic(), "{ch:?} is not a letter");
                assert_eq!(writers(&ch.to_string()), expected, "{ch:?}");
            }
        }
    }

    #[test]
    fn text_the_language_can_write_stays_in_that_language() {
        let alternatives = [Language::English, Language::Japanese];
        for (language, text) in [
            (Language::Japanese, "USBケーブルを OK と言います。"),
            (Language::English, "Now you try."),
            (Language::Russian, "Say OK."),
            (Language::Chinese, "车站"),
        ] {
            assert_eq!(language.for_text(text, &alternatives), language, "{text}");
        }
    }

    #[test]
    fn other_text_goes_to_the_first_alternative_written_with_all_of_it() {
        let alternatives = [Language::Chinese, Language::Japanese];
        assert_eq!(
            Language::English.for_text("車站", &alternatives),
            Language::Chinese
        );
        assert_eq!(
            Language::English.for_text("駅はどこ", &alternatives),
            Language::Japanese
        );
        assert_eq!(
            Language::English.for_text("Try saying 電車 again.", &[Language::Japanese]),
            Language::Japanese
        );
    }

    #[test]
    fn text_no_alternative_can_write_stays_in_the_language() {
        let alternatives = [Language::English, Language::Japanese];
        for text in ["안녕하세요", "ひら한", "ก"] {
            assert_eq!(
                Language::French.for_text(text, &alternatives),
                Language::French,
                "{text}"
            );
        }
        assert_eq!(
            Language::English.for_text("駅はどこですか。", &[]),
            Language::English
        );
    }

    #[test]
    fn unknown_empty_and_padded_names_are_rejected() {
        for bad in ["Klingon", "", " English", "English ", " japanese "] {
            let error = bad.parse::<Language>().expect_err("must be rejected");
            assert_eq!(
                error.to_string(),
                format!(
                    "unknown language `{bad}` (expected one of: English, Chinese, Japanese, \
                     Korean, German, French, Spanish, Italian, Portuguese, Russian)"
                )
            );
        }
    }
}
