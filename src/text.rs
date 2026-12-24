//! Text clean-up shared by all tables.

use std::borrow::Cow;

fn is_junk(c: char) -> bool {
    // No-break space, zero-width characters and stray byte order marks.
    matches!(
        c,
        '\u{A0}' | '\u{200B}' | '\u{200C}' | '\u{200D}' | '\u{FEFF}'
    )
}

/// Remove invisible characters and surrounding whitespace.
pub fn clean(value: &str) -> Cow<'_, str> {
    if value.is_ascii() || !value.contains(is_junk) {
        return Cow::Borrowed(value.trim());
    }
    let kept: String = value.chars().filter(|c| !is_junk(*c)).collect();
    Cow::Owned(kept.trim().to_owned())
}

fn is_all_caps(text: &str) -> bool {
    text.chars().any(char::is_uppercase) && !text.chars().any(char::is_lowercase)
}

fn lower(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

/// Find `part` in `text` ignoring case and return it as written in `text`.
fn find_as_written(part: &str, text: &str) -> Option<String> {
    let part: Vec<char> = part.chars().map(lower).collect();
    let text: Vec<char> = text.chars().collect();
    if part.is_empty() {
        return None;
    }
    text.windows(part.len())
        .find(|window| window.iter().zip(&part).all(|(a, b)| lower(*a) == *b))
        .map(|window| window.iter().collect())
}

fn capitalize(word: &str) -> String {
    let mut chars = word.chars();
    chars.next().map_or_else(String::new, |first| {
        first
            .to_uppercase()
            .chain(chars.flat_map(char::to_lowercase))
            .collect()
    })
}

/// Give an ALL CAPS route name normal casing, copied from the description where
/// possible, and blank a description that only repeats the name.
pub fn route_names(long_name: &str, desc: &str) -> (String, String) {
    let mut name = long_name.to_owned();
    if !desc.is_empty() && is_all_caps(long_name) {
        let parts: Vec<String> = long_name
            .split(" - ")
            .map(|part| {
                find_as_written(part, desc).unwrap_or_else(|| {
                    let words: Vec<String> = part.split_whitespace().map(capitalize).collect();
                    words.join(" ")
                })
            })
            .collect();
        name = parts.join(" - ");
    }
    let repeated = !name.is_empty() && desc.to_lowercase() == name.to_lowercase();
    let desc = if repeated {
        String::new()
    } else {
        desc.to_owned()
    };
    (name, desc)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_invisible_characters_and_padding() {
        assert_eq!(clean("  Plac\u{A0}Wolności\u{200B} "), "PlacWolności");
        assert_eq!(clean("\u{FEFF}Łąkowa"), "Łąkowa");
        assert!(matches!(clean("Katowice"), Cow::Borrowed("Katowice")));
    }

    #[test]
    fn route_name_takes_casing_from_description() {
        let (name, desc) = route_names(
            "TYCHY TOWAROWA - TYCHY DWORZEC PKP",
            "Tychy Towarowa - Tychy Skałka - Tychy Dworzec PKP",
        );
        assert_eq!(name, "Tychy Towarowa - Tychy Dworzec PKP");
        assert_eq!(desc, "Tychy Towarowa - Tychy Skałka - Tychy Dworzec PKP");
    }

    #[test]
    fn route_name_falls_back_to_capitalized_words() {
        let (name, _) = route_names("ŻORY ŁĄKOWA - RYBNIK", "Rybnik - Gliwice");
        assert_eq!(name, "Żory Łąkowa - Rybnik");
    }

    #[test]
    fn mixed_case_names_are_untouched_and_repeated_description_is_blanked() {
        assert_eq!(
            route_names("Linia A", "linia a"),
            ("Linia A".into(), String::new())
        );
        assert_eq!(
            route_names("LINIA A", ""),
            ("LINIA A".into(), String::new())
        );
    }
}
