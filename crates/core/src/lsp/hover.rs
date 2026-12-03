use lsp_types::{HoverContents, MarkedString, MarkupKind};

const LIMIT: usize = 8 * 1024;

/// A zero-based line and UTF-8 byte offset in the head document.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HoverPosition {
    pub line: u32,
    pub byte: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HoverInfo {
    pub markdown: String,
    pub plain: bool,
}

pub(super) fn format(contents: HoverContents) -> Option<HoverInfo> {
    let (text, plain) = match contents {
        HoverContents::Markup(markup) => (markup.value, markup.kind == MarkupKind::PlainText),
        HoverContents::Scalar(text) => (marked(text), false),
        HoverContents::Array(items) => (
            items
                .into_iter()
                .map(marked)
                .filter(|item| !item.trim().is_empty())
                .collect::<Vec<_>>()
                .join("\n\n"),
            false,
        ),
    };
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let mut markdown = text[..text.floor_char_boundary(LIMIT)].to_owned();
    if text.len() > LIMIT {
        if !plain {
            let (open, ended_with_close) = fences(&markdown);
            if open.is_some() || ended_with_close {
                if !markdown.ends_with('\n') {
                    markdown.push('\n');
                }
                if let Some(length) = open {
                    markdown.extend(std::iter::repeat_n('`', length));
                    markdown.push('\n');
                }
                markdown.push('\n');
            }
        }
        markdown.push('…');
    }
    Some(HoverInfo { markdown, plain })
}

fn marked(text: MarkedString) -> String {
    match text {
        MarkedString::String(text) => text,
        MarkedString::LanguageString(code) if code.value.trim().is_empty() => String::new(),
        MarkedString::LanguageString(code) => {
            let longest = code
                .value
                .split(|c| c != '`')
                .map(str::len)
                .max()
                .unwrap_or(0);
            let fence = "`".repeat(3.max(longest + 1));
            let language = code
                .language
                .split_whitespace()
                .next()
                .filter(|language| !language.contains('`'))
                .unwrap_or_default();
            format!("{fence}{language}\n{}\n{fence}", code.value)
        }
    }
}

fn fences(text: &str) -> (Option<usize>, bool) {
    let mut open = None;
    let mut ended_with_close = false;
    for line in text.lines() {
        ended_with_close = false;
        let line = line.trim();
        let length = line.bytes().take_while(|&byte| byte == b'`').count();
        match open {
            None if length >= 3 => open = Some(length),
            Some(minimum) if length >= minimum && length == line.len() => {
                open = None;
                ended_with_close = true;
            }
            _ => {}
        }
    }
    (open, ended_with_close)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lsp_types::MarkupContent;

    fn markup(value: String, kind: MarkupKind) -> Option<HoverInfo> {
        format(HoverContents::Markup(MarkupContent { kind, value }))
    }

    #[test]
    fn hover_trims_and_bounds_utf8_at_8_kib() {
        assert_eq!(markup(" \n ".into(), MarkupKind::Markdown), None);
        let exact = format!("{}\u{65e5}", "a".repeat(LIMIT - 3));
        assert_eq!(
            markup(format!(" {exact}\n"), MarkupKind::Markdown)
                .unwrap()
                .markdown,
            exact
        );
        let prefix = "a".repeat(LIMIT - 2);
        assert_eq!(
            markup(format!("{prefix}\u{65e5}\u{672c}"), MarkupKind::Markdown)
                .unwrap()
                .markdown,
            format!("{prefix}…")
        );
    }

    #[test]
    fn hover_closes_truncated_code_fences_but_keeps_plain_text() {
        for marker in ["```", "````"] {
            let text = format!("{marker}ruby\n{}", "x".repeat(LIMIT));
            let prefix = &text[..LIMIT];
            let markdown = markup(text.clone(), MarkupKind::Markdown).unwrap();
            assert_eq!(markdown.markdown, format!("{prefix}\n{marker}\n\n…"));
            let expected = format!("{prefix}…");
            let plain = markup(text, MarkupKind::PlainText).unwrap();
            assert!(plain.plain);
            assert_eq!(plain.markdown, expected);
        }
        let closed = format!("```\n{}\n```", "x".repeat(LIMIT - 8));
        assert_eq!(
            markup(format!("{closed}\nmore"), MarkupKind::Markdown)
                .unwrap()
                .markdown,
            format!("{closed}\n\n…"),
        );
    }

    #[test]
    fn hover_truncation_keeps_tilde_fences_as_text() {
        let text = format!("~~~ruby\n{}", "x".repeat(LIMIT));
        let expected = format!("{}…", &text[..LIMIT]);
        assert_eq!(
            markup(text, MarkupKind::Markdown).unwrap().markdown,
            expected
        );
    }

    #[test]
    fn hover_truncation_closes_fence_after_newline_without_blank_code_line() {
        let prefix = format!("```\n{}\n", "x".repeat(LIMIT - 5));
        let hover = markup(format!("{prefix}more"), MarkupKind::Markdown).unwrap();
        assert_eq!(hover.markdown, format!("{prefix}```\n\n…"));
    }
}
