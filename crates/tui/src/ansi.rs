use ansi_to_tui::IntoText;
use ratatui::text::{Line, Text};

/// Render a single transcript line. Use four spaces for each tab so gutter
/// prefixes do not change column alignment.
pub fn ansi_escape_line(s: &str) -> Line<'static> {
    let text = if s.contains('\t') {
        ansi_escape(&s.replace('\t', "    "))
    } else {
        ansi_escape(s)
    };
    if text.lines.len() > 1 {
        tracing::warn!(
            lines = text.lines.len(),
            "expected a single transcript line"
        );
    }
    text.lines.into_iter().next().unwrap_or_default()
}

/// Keep the parser's owned spans, including their styles. Malformed output
/// must not abort transcript rendering or pass raw terminal controls through.
#[must_use]
pub fn ansi_escape(s: &str) -> Text<'static> {
    s.into_text().unwrap_or_else(|_| {
        tracing::warn!("could not parse ANSI output");
        Text::raw(s.escape_debug().to_string())
    })
}

#[cfg(test)]
mod tests {
    use ratatui::style::{Color, Modifier};

    use super::*;

    #[test]
    fn styled_text_survives_tab_expansion_and_reset() {
        let line = ansi_escape_line("\x1b[1;32mok\t42\x1b[0m done");
        assert_eq!(line.to_string(), "ok    42 done");
        assert_eq!(line.spans[0].style.fg, Some(Color::Green));
        assert!(line.spans[0].style.add_modifier.contains(Modifier::BOLD));
        assert_ne!(line.spans.last().unwrap().style.fg, Some(Color::Green));
    }

    #[test]
    fn multiline_text_and_empty_lines_keep_their_contract() {
        assert_eq!(ansi_escape("one\ntwo").lines.len(), 2);
        assert_eq!(ansi_escape_line("one\ntwo").to_string(), "one");
        assert_eq!(ansi_escape_line("").to_string(), "");
    }

    #[test]
    fn truncated_control_sequences_do_not_abort_rendering() {
        for input in [
            "ok\x1b",
            "ok\x1b[31",
            "ok\x1b]8;;",
            "ok\x1b[999999999999999999m",
        ] {
            assert!(ansi_escape_line(input).to_string().contains("ok"));
        }
    }
}
