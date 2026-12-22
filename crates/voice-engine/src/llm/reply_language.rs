//! The system prompt instruction that makes a model reply in the session's output language.

use voice_core::Language;

/// Appends an instruction to write every reply in `language` to `prompt`.
///
/// English returns `prompt` unchanged, and a blank prompt returns the instruction alone.
pub(super) fn with_reply_language(prompt: String, language: Language) -> String {
    if language == Language::English {
        return prompt;
    }
    let instruction =
        format!("Write every reply in {language}, whatever language the user speaks.");
    if prompt.trim().is_empty() {
        instruction
    } else {
        format!("{prompt}\n\n{instruction}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn english_is_unchanged_and_other_languages_append_the_instruction() {
        for prompt in ["", "  ", "Be brief.\n"] {
            assert_eq!(
                with_reply_language(prompt.to_owned(), Language::English),
                prompt
            );
        }
        assert_eq!(
            with_reply_language("Be brief.".to_owned(), Language::French),
            "Be brief.\n\nWrite every reply in French, whatever language the user speaks."
        );
        assert_eq!(
            with_reply_language(" ".to_owned(), Language::French),
            "Write every reply in French, whatever language the user speaks."
        );
    }
}
