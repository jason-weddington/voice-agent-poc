//! The system prompt instruction that makes a model reply in the session's output language.

use voice_core::Language;

/// Appends an instruction to write every reply in `language` to `prompt`.
///
/// `None` returns `prompt` unchanged, and a blank prompt returns the instruction alone.
pub(super) fn with_reply_language(prompt: String, language: Option<Language>) -> String {
    let Some(language) = language else {
        return prompt;
    };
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
    fn no_language_is_unchanged_and_any_language_appends_the_instruction() {
        for prompt in ["", "  ", "Be brief.\n"] {
            assert_eq!(with_reply_language(prompt.to_owned(), None), prompt);
        }
        assert_eq!(
            with_reply_language(String::new(), Some(Language::English)),
            "Write every reply in English, whatever language the user speaks."
        );
        assert_eq!(
            with_reply_language("Be brief.".to_owned(), Some(Language::French)),
            "Be brief.\n\nWrite every reply in French, whatever language the user speaks."
        );
        assert_eq!(
            with_reply_language(" ".to_owned(), Some(Language::French)),
            "Write every reply in French, whatever language the user speaks."
        );
    }
}
