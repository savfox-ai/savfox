use crate::protocol::{ReviewFinding, ReviewOutputEvent};

// Note: We keep this module UI-agnostic. It returns plain strings that
// higher layers (e.g., TUI) may style as needed.

fn format_location(item: &ReviewFinding) -> String {
    let path = item.code_location.absolute_file_path.display();
    let start = item.code_location.line_range.start;
    let end = item.code_location.line_range.end;
    format!("{path}:{start}-{end}")
}

const REVIEW_FALLBACK_MESSAGE: &str = "Reviewer failed to output a response.";

/// Format a full review findings block as plain text lines.
///
/// - When `selection` is `Some`, each item line includes a checkbox marker: "[x]" for selected
///   items and "[ ]" for unselected. Missing indices default to selected.
/// - When `selection` is `None`, the marker is omitted and a simple bullet is rendered ("- Title —
///   path:start-end").
#[must_use]
pub fn format_review_findings_block(
    findings: &[ReviewFinding],
    selection: Option<&[bool]>,
) -> String {
    let mut lines: Vec<String> = Vec::new();
    lines.push(String::new());

    // Header
    if findings.len() > 1 {
        lines.push("Full review comments:".to_owned());
    } else {
        lines.push("Review comment:".to_owned());
    }

    for (idx, item) in findings.iter().enumerate() {
        lines.push(String::new());

        let title = &item.title;
        let location = format_location(item);

        if let Some(flags) = selection {
            // Default to selected if index is out of bounds.
            let checked = flags.get(idx).copied().unwrap_or(true);
            let marker = if checked { "[x]" } else { "[ ]" };
            lines.push(format!("- {marker} {title} — {location}"));
        } else {
            lines.push(format!("- {title} — {location}"));
        }

        for body_line in item.body.lines() {
            lines.push(format!("  {body_line}"));
        }
    }

    lines.join("\n")
}

/// Render a human-readable review summary suitable for a user-facing message.
///
/// Returns either the explanation, the formatted findings block, or both
/// separated by a blank line. If neither is present, emits a fallback message.
#[must_use]
pub fn render_review_output_text(output: &ReviewOutputEvent) -> String {
    let mut sections = Vec::new();
    let explanation = output.overall_explanation.trim();
    if !explanation.is_empty() {
        sections.push(explanation.to_owned());
    }
    if !output.findings.is_empty() {
        let findings = format_review_findings_block(&output.findings, None);
        let trimmed = findings.trim();
        if !trimmed.is_empty() {
            sections.push(trimmed.to_owned());
        }
    }
    if sections.is_empty() {
        REVIEW_FALLBACK_MESSAGE.to_owned()
    } else {
        sections.join("\n\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{ReviewCodeLocation, ReviewLineRange};

    #[test]
    fn empty_explanation_and_multiple_findings_share_one_renderer() {
        let mut output = ReviewOutputEvent::default();
        assert_eq!(render_review_output_text(&output), REVIEW_FALLBACK_MESSAGE);
        output.overall_explanation = "  summary  ".into();
        assert_eq!(render_review_output_text(&output), "summary");
        output.findings = ["first", "second"]
            .map(|title| ReviewFinding {
                title: title.into(),
                body: "details".into(),
                confidence_score: 1.0,
                priority: 1,
                code_location: ReviewCodeLocation {
                    absolute_file_path: "file.rs".into(),
                    line_range: ReviewLineRange { start: 1, end: 2 },
                },
            })
            .to_vec();
        let rendered = render_review_output_text(&output);
        assert!(rendered.starts_with("summary\n\nFull review comments:"));
        assert!(rendered.contains("first") && rendered.contains("second"));
    }
}
