//! Passage chunking for retrieval.

/// Stored with every vector: bump it when [`chunk`] or the way passages are fed to the embedder
/// changes, so vectors made from the old cut are treated as stale and re-embedded.
pub const CHUNKER_VERSION: i64 = 1;
/// Preferred passage length in words.
pub const TARGET_WORDS: usize = 150;
/// Hard cap on passage length in words.
pub const MAX_WORDS: usize = 300;
/// Hard cap on any single whitespace-delimited token, in characters. Text without spaces (CJK)
/// is split into pieces of at most this many characters.
pub const MAX_CHARS: usize = 1_200;

/// Split `text` into non-overlapping passages of at most [`MAX_WORDS`] words,
/// preferring paragraph boundaries up to [`TARGET_WORDS`], then sentence
/// boundaries, then a hard split. Every word is kept, in order.
pub fn chunk(text: &str) -> Vec<String> {
    let mut passages = Vec::new();
    let mut current = String::new();
    let mut current_words = 0;

    for paragraph in paragraphs(text) {
        for (piece, fragment) in paragraph_pieces(&paragraph) {
            let words = if fragment {
                TARGET_WORDS
            } else {
                piece.split_whitespace().count()
            };
            if current_words > 0 && current_words + words > TARGET_WORDS {
                passages.push(std::mem::take(&mut current));
                current_words = 0;
            }
            if !current.is_empty() {
                current.push(' ');
            }
            current.push_str(&piece);
            current_words += words;
        }
    }
    if !current.is_empty() {
        passages.push(current);
    }
    passages
}

/// Paragraphs are runs of non-blank lines; a blank (or whitespace-only) line
/// ends a paragraph. Line breaks inside a paragraph become single spaces.
fn paragraphs(text: &str) -> Vec<String> {
    let mut paragraphs = Vec::new();
    let mut lines: Vec<&str> = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            push_paragraph(&mut paragraphs, &mut lines);
        } else {
            lines.push(line.trim());
        }
    }
    push_paragraph(&mut paragraphs, &mut lines);
    paragraphs
}

/// Pieces of one paragraph, each flagged when it is a fragment of a token longer than
/// [`MAX_CHARS`] characters. Fragments are cut on char boundaries and get a passage to themselves.
fn paragraph_pieces(paragraph: &str) -> Vec<(String, bool)> {
    let mut pieces = Vec::new();
    let mut run: Vec<&str> = Vec::new();
    let flush = |run: &mut Vec<&str>, pieces: &mut Vec<(String, bool)>| {
        if !run.is_empty() {
            let text = run.join(" ");
            pieces.extend(split_long_paragraph(&text).into_iter().map(|p| (p, false)));
            run.clear();
        }
    };
    if paragraph
        .split_whitespace()
        .all(|t| t.chars().count() <= MAX_CHARS)
    {
        return split_long_paragraph(paragraph)
            .into_iter()
            .map(|p| (p, false))
            .collect();
    }
    for token in paragraph.split_whitespace() {
        if token.chars().count() <= MAX_CHARS {
            run.push(token);
            continue;
        }
        flush(&mut run, &mut pieces);
        let chars: Vec<char> = token.chars().collect();
        pieces.extend(
            chars
                .chunks(MAX_CHARS)
                .map(|part| (part.iter().collect::<String>(), true)),
        );
    }
    flush(&mut run, &mut pieces);
    pieces
}

fn push_paragraph(paragraphs: &mut Vec<String>, lines: &mut Vec<&str>) {
    if !lines.is_empty() {
        paragraphs.push(lines.join(" "));
        lines.clear();
    }
}

fn split_long_paragraph(paragraph: &str) -> Vec<String> {
    let tokens: Vec<&str> = paragraph.split_whitespace().collect();
    if tokens.len() <= MAX_WORDS {
        return vec![paragraph.to_owned()];
    }

    let mut sentences: Vec<Vec<&str>> = Vec::new();
    let mut sentence: Vec<&str> = Vec::new();
    for token in tokens {
        sentence.push(token);
        if ends_sentence(token) {
            sentences.push(std::mem::take(&mut sentence));
        }
    }
    if !sentence.is_empty() {
        sentences.push(sentence);
    }

    let mut pieces = Vec::new();
    let mut piece: Vec<&str> = Vec::new();
    for sentence in sentences {
        if sentence.len() > MAX_WORDS {
            push_piece(&mut pieces, &mut piece);
            pieces.extend(sentence.chunks(MAX_WORDS).map(|part| part.join(" ")));
            continue;
        }
        if !piece.is_empty() && piece.len() + sentence.len() > TARGET_WORDS {
            push_piece(&mut pieces, &mut piece);
        }
        piece.extend(sentence);
    }
    push_piece(&mut pieces, &mut piece);
    pieces
}

fn push_piece(pieces: &mut Vec<String>, piece: &mut Vec<&str>) {
    if !piece.is_empty() {
        pieces.push(std::mem::take(piece).join(" "));
    }
}

fn ends_sentence(token: &str) -> bool {
    let trimmed = token.trim_end_matches(|c: char| "\"'”’)]".contains(c));
    matches!(trimmed.chars().next_back(), Some('.' | '?' | '!'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn numbered_words(count: usize, start: usize) -> String {
        (start..start + count)
            .map(|i| format!("w{i}"))
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn word_count(text: &str) -> usize {
        text.split_whitespace().count()
    }

    #[test]
    fn short_text_is_one_passage() {
        assert_eq!(chunk("one two three"), ["one two three"]);
    }

    #[test]
    fn empty_text_is_no_passages() {
        assert!(chunk("").is_empty());
        assert!(chunk("  \n\n ").is_empty());
    }

    #[test]
    fn keeps_paragraphs_together_up_to_target() {
        let text = (0..3)
            .map(|i| numbered_words(40, i * 40))
            .collect::<Vec<_>>()
            .join("\n\n");
        let chunks = chunk(&text);
        assert_eq!(chunks.len(), 1);
        assert_eq!(word_count(&chunks[0]), 120);
    }

    #[test]
    fn splits_long_paragraph_at_sentence_boundary() {
        let terminators = ['.', '?', '!'];
        let text = (0..70)
            .map(|s| format!("{}{}", numbered_words(10, s * 10), terminators[s % 3]))
            .collect::<Vec<_>>()
            .join(" ");
        let chunks = chunk(&text);
        assert!(chunks.len() > 1);
        for passage in &chunks {
            assert!(word_count(passage) <= MAX_WORDS);
            assert!(
                matches!(passage.chars().next_back(), Some('.' | '?' | '!')),
                "passage does not end at a sentence boundary: {passage}"
            );
        }
        assert_eq!(chunks.iter().map(|p| word_count(p)).sum::<usize>(), 700);
    }

    #[test]
    fn no_passage_exceeds_max_words() {
        let text = numbered_words(2000, 0);
        let chunks = chunk(&text);
        assert!(chunks.len() > 1);
        assert!(chunks.iter().all(|p| word_count(p) <= MAX_WORDS));
        assert_eq!(chunks.iter().map(|p| word_count(p)).sum::<usize>(), 2000);
    }

    #[test]
    fn unspaced_text_is_capped_by_characters() {
        let text = "漢".repeat(10_000);
        let chunks = chunk(&text);
        assert!(chunks.len() > 1);
        assert!(chunks.iter().all(|p| p.chars().count() <= MAX_CHARS));
        assert_eq!(chunks.concat(), text);
    }

    #[test]
    fn mixed_emoji_text_is_safe() {
        let text = "a😀é漢".repeat(3_000);
        let chunks = chunk(&text);
        assert!(chunks.iter().all(|p| p.chars().count() <= MAX_CHARS));
        assert_eq!(chunks.concat(), text);
    }

    #[test]
    fn preserves_all_words_in_order() {
        let text = [
            numbered_words(40, 0),
            numbered_words(40, 40),
            numbered_words(40, 80),
            numbered_words(700, 120),
            numbered_words(2000, 820),
        ]
        .join("\n\n");

        let chunks = chunk(&text);
        let expected: Vec<&str> = text.split_whitespace().collect();
        let actual: Vec<&str> = chunks
            .iter()
            .flat_map(|passage| passage.split_whitespace())
            .collect();
        assert_eq!(actual, expected);
        assert!(chunks.len() > 1);
        assert!(chunks.iter().all(|p| word_count(p) <= MAX_WORDS));
    }
}
