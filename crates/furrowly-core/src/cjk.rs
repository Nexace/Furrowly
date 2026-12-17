//! CJK detection and bigram segmentation for the FTS5 index.

/// True for Han, Hiragana, Katakana and Hangul characters, but not CJK punctuation.
pub fn is_cjk(c: char) -> bool {
    matches!(c as u32,
        0x4E00..=0x9FFF   // Han
        | 0x3400..=0x4DBF // Han Extension A
        | 0xF900..=0xFAFF // CJK compatibility ideographs
        | 0x3040..=0x309F // Hiragana
        | 0x30A0..=0x30FF // Katakana, incl. U+30FC
        | 0x31F0..=0x31FF // Katakana phonetic extensions
        | 0xFF66..=0xFF9F // half-width Katakana
        | 0xAC00..=0xD7AF // Hangul syllables
        | 0x1100..=0x11FF // Hangul Jamo
        | 0x3130..=0x318F // Hangul compatibility Jamo
        | 0xA960..=0xA97F // Hangul Jamo Extended-A
        | 0xD7B0..=0xD7FF // Hangul Jamo Extended-B
    )
}

/// Turns each CJK run of two or more characters into space-separated overlapping
/// bigrams; single-character runs and non-CJK text are kept, with runs separated
/// from their neighbours by one space.
pub fn segment_for_index(text: &str) -> String {
    let mut out = String::with_capacity(text.len() * 3);
    let mut run: Vec<char> = Vec::new();
    let mut after_token = false;

    for c in text.chars() {
        if is_cjk(c) {
            run.push(c);
            continue;
        }
        if !run.is_empty() {
            emit_run(&mut run, &mut out);
            after_token = true;
        }
        if after_token && !c.is_whitespace() {
            out.push(' ');
        }
        after_token = false;
        out.push(c);
    }
    if !run.is_empty() {
        emit_run(&mut run, &mut out);
    }
    out
}

fn emit_run(run: &mut Vec<char>, out: &mut String) {
    let tokens: Vec<String> = if run.len() == 1 {
        vec![run[0].to_string()]
    } else {
        run.windows(2).map(|w| w.iter().collect()).collect()
    };
    for token in tokens {
        if !out.is_empty() && !out.ends_with(char::is_whitespace) {
            out.push(' ');
        }
        out.push_str(&token);
    }
    run.clear();
}

/// Formats one user term as an FTS5 quoted phrase, as a prefix query when the
/// term is a single CJK character.
pub fn fts_term(term: &str) -> String {
    let mut chars = term.chars();
    let lone_cjk = matches!((chars.next(), chars.next()), (Some(c), None) if is_cjk(c));
    let quoted = segment_for_index(term).replace('"', "\"\"");
    if lone_cjk {
        format!("\"{quoted}\"*")
    } else {
        format!("\"{quoted}\"")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn japanese_bigrams() {
        assert_eq!(
            segment_for_index("東京タワーに行く"),
            "東京 京タ タワ ワー ーに に行 行く"
        );
    }

    #[test]
    fn mixed_script() {
        assert_eq!(segment_for_index("Rust 1.0と東京"), "Rust 1.0 と東 東京");
    }

    #[test]
    fn korean() {
        assert_eq!(segment_for_index("한국어 서울"), "한국 국어 서울");
    }

    #[test]
    fn single_char_run_kept() {
        assert_eq!(segment_for_index("a東b"), "a 東 b");
    }

    #[test]
    fn latin_unchanged() {
        assert_eq!(
            segment_for_index("Tokio runtime, café"),
            "Tokio runtime, café"
        );
    }

    #[test]
    fn fts_terms() {
        assert_eq!(fts_term("東京タワー"), "\"東京 京タ タワ ワー\"");
        assert_eq!(fts_term("東"), "\"東\"*");
        assert_eq!(fts_term("tokio"), "\"tokio\"");
        assert_eq!(fts_term("say\"hi"), "\"say\"\"hi\"");
    }
}
