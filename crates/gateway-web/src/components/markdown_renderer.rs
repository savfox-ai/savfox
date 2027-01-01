use std::borrow::Cow;

const MAX_MARKDOWN_INPUT_CHARS: usize = 140_000;
const TRUNCATION_NOTICE: &str = "\n\n> _Message truncated at 140000 chars._";

pub fn markdown(content: &str) -> Box<dyn glory::Widget> {
    super::semantic_markdown::render(&truncate_markdown_input(content))
}

fn truncate_markdown_input(content: &str) -> Cow<'_, str> {
    // A UTF-8 byte length below the limit also bounds the character count.
    if content.len() <= MAX_MARKDOWN_INPUT_CHARS {
        return Cow::Borrowed(content);
    }
    let Some((end, _)) = content.char_indices().nth(MAX_MARKDOWN_INPUT_CHARS) else {
        return Cow::Borrowed(content);
    };
    let mut truncated = String::with_capacity(end + TRUNCATION_NOTICE.len());
    truncated.push_str(&content[..end]);
    truncated.push_str(TRUNCATION_NOTICE);
    Cow::Owned(truncated)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn borrows_messages_within_the_character_limit() {
        let exact = "界".repeat(MAX_MARKDOWN_INPUT_CHARS);
        for input in ["", "short", exact.as_str()] {
            assert!(matches!(truncate_markdown_input(input), Cow::Borrowed(_)));
        }
    }

    #[test]
    fn truncates_at_a_unicode_boundary() {
        let prefix = "界".repeat(MAX_MARKDOWN_INPUT_CHARS);
        let long = format!("{prefix}discard");
        let truncated = truncate_markdown_input(&long);
        assert_eq!(
            truncated.strip_suffix(TRUNCATION_NOTICE),
            Some(prefix.as_str())
        );
    }

    #[test]
    fn chat_uses_semantic_widgets_and_escapes_raw_html() {
        let html = glory::ssr::render_with(|_| {
            markdown(
                "| A | B |\n|---|---|\n| 1 | 2 |\n\n<script>alert(1)</script>\n\n<img onload='x'>",
            )
        })
        .unwrap();
        assert!(html.contains("<table"));
        assert!(!html.contains("<script"));
        assert!(!html.contains("<img"));
    }
}
