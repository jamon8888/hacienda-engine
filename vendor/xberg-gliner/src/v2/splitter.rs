use regex::Regex;

use crate::{Result, Token};

pub(crate) const V2_SPLITTER_REGEX: &str = r"(?i)(?:https?://[^\s]+|www\.[^\s]+)|[a-z0-9._%+-]+@[a-z0-9.-]+\.[a-z]{2,}|@[a-z0-9_]+|\w+(?:[-_]\w+)*|\S";

/// GLiNER2 word splitter. Lowercases the input before matching, mirroring the
/// `fastino/gliner2` reference preprocessing the model was trained against.
///
/// Token matching uses lowercased text, while byte offsets map back to the
/// original UTF-8 source, including lowercase expansions such as `İ`.
pub struct V2Splitter {
    regex: Regex,
}

impl V2Splitter {
    pub fn new() -> Result<Self> {
        Ok(Self {
            regex: Regex::new(V2_SPLITTER_REGEX)?,
        })
    }

    pub fn split(&self, input: &str) -> Vec<Token> {
        let mut lowered = String::new();
        let mut starts = vec![0];
        let mut ends = vec![0];
        for (source_start, character) in input.char_indices() {
            let source_end = source_start + character.len_utf8();
            let lower_chars: Vec<char> = character.to_lowercase().collect();
            for (index, lower_char) in lower_chars.iter().enumerate() {
                let lower_start = lowered.len();
                if index == 0 {
                    starts[lower_start] = source_start;
                    ends[lower_start] = source_start;
                }
                lowered.push(*lower_char);
                while starts.len() <= lowered.len() {
                    starts.push(source_start);
                    ends.push(source_end);
                }
                let lower_end = lowered.len();
                if index + 1 == lower_chars.len() {
                    starts[lower_end] = source_end;
                    ends[lower_end] = source_end;
                } else {
                    starts[lower_end] = source_start;
                    ends[lower_end] = source_end;
                }
            }
        }
        self.regex
            .find_iter(&lowered)
            .map(|m| Token::new(starts[m.start()], ends[m.end()], m.as_str()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_and_lowercases_plain_words() {
        let splitter = V2Splitter::new().expect("valid regex");
        let tokens = splitter.split("Steve Jobs founded Apple Inc.");
        let texts: Vec<&str> = tokens.iter().map(Token::text).collect();
        assert_eq!(texts, vec!["steve", "jobs", "founded", "apple", "inc", "."]);
    }

    #[test]
    fn matches_emails_and_urls_as_single_tokens() {
        let splitter = V2Splitter::new().expect("valid regex");
        let tokens = splitter.split("contact ada@example.com or https://example.com/path now");
        let texts: Vec<&str> = tokens.iter().map(Token::text).collect();
        assert_eq!(
            texts,
            vec![
                "contact",
                "ada@example.com",
                "or",
                "https://example.com/path",
                "now"
            ]
        );
    }

    #[test]
    fn preserves_byte_offsets_into_original_text() {
        let splitter = V2Splitter::new().expect("valid regex");
        let text = "Apple Inc. was founded in Cupertino.";
        let tokens = splitter.split(text);
        let cupertino = tokens
            .iter()
            .find(|token| token.text() == "cupertino")
            .expect("found");
        assert_eq!(&text[cupertino.start()..cupertino.end()], "Cupertino");
    }

    #[test]
    fn lowercase_expansion_keeps_offsets_on_original_utf8_boundaries() {
        let splitter = V2Splitter::new().expect("valid regex");
        let text = "İpek met Alice";
        for token in splitter.split(text) {
            assert!(text.is_char_boundary(token.start()));
            assert!(text.is_char_boundary(token.end()));
        }
        let ipek = splitter
            .split(text)
            .into_iter()
            .find(|token| token.text().starts_with('i'))
            .expect("expanded lowercase token");
        assert_eq!(&text[ipek.start()..ipek.end()], "İpek");
    }
}
