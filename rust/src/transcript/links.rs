use std::ops::Range;
use std::sync::Arc;

use pulldown_cmark::{Event, LinkType, Parser, Tag, TagEnd};
use ratatui::style::Style;
use ratatui::text::Span;

use crate::elicitation::is_safe_http_url;

#[derive(Default)]
pub(super) struct LinkedLine {
    pub text: String,
    pub runs: Vec<Run>,
}

pub(super) struct Run {
    pub bytes: Range<usize>,
    pub style: Style,
    #[cfg(not(target_family = "wasm"))]
    pub link: Option<(usize, Arc<str>)>,
}

impl LinkedLine {
    fn push(&mut self, text: &str, style: Style, link: Option<(usize, Arc<str>)>) {
        #[cfg(target_family = "wasm")]
        let _ = link;
        let start = self.text.len();
        // Markdown entities can introduce controls after transcript sanitization.
        self.text.extend(text.chars().filter(|ch| !ch.is_control()));
        if start != self.text.len() {
            self.runs.push(Run {
                bytes: start..self.text.len(),
                style,
                #[cfg(not(target_family = "wasm"))]
                link,
            });
        }
    }

    pub fn into_spans(self) -> Vec<Span<'static>> {
        self.runs
            .into_iter()
            .map(|run| Span::styled(self.text[run.bytes].to_owned(), run.style))
            .collect()
    }
}

pub(super) fn parse(text: &str) -> Option<LinkedLine> {
    if !text.contains("://") && !text.contains("](") {
        return None;
    }

    // Keep list markers and indentation literal by forcing a paragraph.
    let paragraph = format!("x {text}");
    let mut line = LinkedLine::default();
    let mut style = Style::default();
    // Bound bare URLs by the closing emphasis marker, e.g. **https://example.org**.
    let mut limit = paragraph.len();
    let mut styles = Vec::new();
    let mut link = None;
    let mut consumed = 2; // Skip the synthetic paragraph prefix.
    let mut last_link_end = 0;

    for (event, source) in Parser::new(&paragraph).into_offset_iter() {
        // A bare URL can span several Markdown events, e.g. /_path_?q=1.
        if source.end <= consumed {
            continue;
        }
        match event {
            Event::Start(Tag::Link {
                dest_url,
                link_type,
                ..
            }) => {
                last_link_end = source.end;
                styles.push((style, limit));
                style = style.underlined();
                if link_type == LinkType::Autolink {
                    style = style.blue();
                }
                link = is_safe_http_url(&dest_url)
                    .then(|| (source.start, Arc::from(dest_url.as_ref())));
            }
            Event::Start(Tag::Strong | Tag::Emphasis) => {
                styles.push((style, limit));
                let strong = matches!(event, Event::Start(Tag::Strong));
                style = if strong { style.bold() } else { style.italic() };
                limit = source.end - if strong { 2 } else { 1 };
            }
            Event::End(tag @ (TagEnd::Strong | TagEnd::Emphasis | TagEnd::Link)) => {
                if tag == TagEnd::Link {
                    link = None;
                }
                (style, limit) = styles.pop()?;
            }
            Event::Code(code) => line.push(&code, style.cyan(), link.clone()),
            Event::InlineHtml(html) | Event::Html(html) => line.push(&html, style, None),
            Event::Text(value)
                if source.start >= consumed
                    && (source.start < last_link_end || !value.contains("://")) =>
            {
                line.push(&value, style, link.clone());
            }
            Event::Text(_) => {
                let from = source.start.max(consumed);
                let mut start = from;
                for (offset, _) in paragraph[from..source.end].match_indices(['h', 'H']) {
                    let pos = from + offset;
                    if pos >= start
                        && let Some(url) = bare_url(&paragraph[..limit], pos)
                    {
                        line.push(&paragraph[start..pos], style, None);
                        line.push(url, style.blue().underlined(), Some((pos, Arc::from(url))));
                        start = pos + url.len();
                        last_link_end = start;
                    }
                }
                consumed = start;
                if start < source.end {
                    line.push(&paragraph[start..source.end], style, None);
                }
            }
            _ => {}
        }
    }
    (last_link_end > 0).then_some(line)
}

fn bare_url(text: &str, start: usize) -> Option<&str> {
    let rest = &text[start..];
    if text[..start]
        .chars()
        .next_back()
        .is_some_and(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '/' | '@'))
    {
        return None;
    }
    if !rest
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
        && !rest
            .get(..7)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
    {
        return None;
    }
    let end = rest
        .find(|ch: char| ch.is_whitespace() || matches!(ch, '<' | '>' | '"' | '\x60'))
        .unwrap_or(rest.len());
    let mut url = rest[..end].trim_end_matches(['.', ',', ';', ':', '!', '?', '\'']);
    loop {
        let pair = match url.as_bytes().last() {
            Some(b')') => ('(', ')'),
            Some(b']') => ('[', ']'),
            _ => break,
        };
        if url.matches(pair.1).count() <= url.matches(pair.0).count() {
            break;
        }
        url = &url[..url.len() - 1];
    }
    is_safe_http_url(url).then_some(url)
}
