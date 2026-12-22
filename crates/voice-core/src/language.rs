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
