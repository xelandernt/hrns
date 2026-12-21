#[cfg(not(target_family = "wasm"))]
use std::collections::BTreeMap;
#[cfg(not(target_family = "wasm"))]
use std::sync::Arc;

use pulldown_cmark::{Event, LinkType, Parser, Tag, TagEnd};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;

use crate::elicitation::is_safe_http_url;

pub(super) struct LinkedLine {
    pub spans: Vec<Span<'static>>,
    #[cfg(not(target_family = "wasm"))]
    pub links: BTreeMap<usize, Destination>,
    next_id: usize,
}

#[derive(Clone)]
pub(super) struct Destination {
    #[cfg(not(target_family = "wasm"))]
    pub id: usize,
    #[cfg(not(target_family = "wasm"))]
    pub url: Arc<str>,
}

impl LinkedLine {
    fn destination(&mut self, url: &str) -> Option<Destination> {
        #[cfg(not(target_family = "wasm"))]
        let id = self.next_id;
        self.next_id += 1;
        if !is_safe_http_url(url) {
            return None;
        }
        Some(Destination {
            #[cfg(not(target_family = "wasm"))]
            id,
            #[cfg(not(target_family = "wasm"))]
            url: Arc::from(url),
        })
    }

    fn push(&mut self, text: &str, style: Style, destination: Option<&Destination>) {
        #[cfg(target_family = "wasm")]
        let _ = destination;
        #[cfg(not(target_family = "wasm"))]
        if let Some(destination) = destination {
            self.links.insert(self.spans.len(), destination.clone());
        }
        // Markdown entities can introduce control characters after transcript sanitization.
        let text: String = text.chars().filter(|ch| !ch.is_control()).collect();
        self.spans.push(Span::styled(text, style));
    }

    fn push_text(&mut self, text: &str, style: Style, link: Option<&Option<Destination>>) {
        if text.is_empty() {
            return;
        }
        if let Some(link) = link {
            self.push(
                text,
                style.add_modifier(Modifier::UNDERLINED),
                link.as_ref(),
            );
            return;
        }

        let mut start = 0;
        while let Some((offset, url)) =
            text[start..]
                .match_indices(['h', 'H'])
                .find_map(|(offset, _)| {
                    let offset = start + offset;
                    bare_url(text, offset).map(|url| (offset, url))
                })
        {
            if offset > start {
                self.push(&text[start..offset], style, None);
            }
            let destination = self.destination(url);
            self.push(
                url,
                style.fg(Color::Blue).add_modifier(Modifier::UNDERLINED),
                destination.as_ref(),
            );
            start = offset + url.len();
        }
        if start < text.len() {
            self.push(&text[start..], style, None);
        }
    }
}

pub(super) fn parse(text: &str) -> Option<LinkedLine> {
    if !text.contains("://") && !text.contains("](") {
        return None;
    }

    // Force inline parsing so a reply row's list marker and indentation stay visible.
    let paragraph = protect_bare_urls(format!("x {text}"));
    let mut line = LinkedLine {
        spans: Vec::new(),
        #[cfg(not(target_family = "wasm"))]
        links: BTreeMap::new(),
        next_id: 0,
    };
    let mut style = Style::default();
    let mut styles = Vec::new();
    let mut link = None;
    let mut pending = String::new();
    for (event, source) in Parser::new(&paragraph).into_offset_iter() {
        if let Event::Text(value) = event {
            let text = if source.start == 0 {
                value.strip_prefix("x ").unwrap_or(&value)
            } else {
                &value
            };
            pending.push_str(text);
            continue;
        }
        line.push_text(&pending, style, link.as_ref());
        pending.clear();
        match event {
            Event::Start(Tag::Link {
                dest_url,
                link_type,
                ..
            }) => {
                styles.push(style);
                if link_type == LinkType::Autolink {
                    style = style.fg(Color::Blue);
                }
                link = Some(line.destination(&dest_url));
            }
            Event::End(TagEnd::Link) => {
                link = None;
                style = styles.pop().unwrap_or_default();
            }
            Event::Start(Tag::Strong | Tag::Emphasis) => {
                styles.push(style);
                let modifier = if matches!(event, Event::Start(Tag::Strong)) {
                    Modifier::BOLD
                } else {
                    Modifier::ITALIC
                };
                style = style.add_modifier(modifier);
            }
            Event::End(TagEnd::Strong | TagEnd::Emphasis) => {
                style = styles.pop().unwrap_or_default();
            }
            Event::Code(code) => {
                let code_style = style.fg(Color::Cyan);
                if let Some(link) = &link {
                    line.push(
                        &code,
                        code_style.add_modifier(Modifier::UNDERLINED),
                        link.as_ref(),
                    );
                } else {
                    line.push(&code, code_style, None);
                }
            }
            Event::InlineHtml(html) | Event::Html(html) => line.push(&html, style, None),
            _ => {}
        }
    }
    line.push_text(&pending, style, link.as_ref());
    (line.next_id > 0).then_some(line)
}

/// Keep URL punctuation such as the underscores in `/_path_` from becoming inline markup.
fn protect_bare_urls(paragraph: String) -> String {
    if !paragraph.contains("://") {
        return paragraph;
    }

    let mut delimited = String::new();
    let mut copied = 0;
    let mut emphasis_ends = Vec::new();
    let mut link_depth = 0;

    for (event, source) in Parser::new(&paragraph).into_offset_iter() {
        match event {
            Event::Start(Tag::Link { .. } | Tag::Image { .. }) => link_depth += 1,
            Event::End(TagEnd::Link | TagEnd::Image) => link_depth -= 1,
            Event::Start(Tag::Strong) => emphasis_ends.push(source.end - 2),
            Event::Start(Tag::Emphasis) => emphasis_ends.push(source.end - 1),
            Event::End(TagEnd::Strong | TagEnd::Emphasis) => {
                emphasis_ends.pop();
            }
            Event::Text(_) if link_depth == 0 && copied < source.end => {
                let start = copied.max(source.start);
                let limit = emphasis_ends.last().copied().unwrap_or(paragraph.len());
                let end = source.end.min(limit);
                if start >= end {
                    continue;
                }
                for (offset, _) in paragraph[start..end].match_indices(['h', 'H']) {
                    let start = start + offset;
                    let Some(url) = bare_url(&paragraph[..limit], start) else {
                        continue;
                    };
                    let end = start + url.len();
                    if start >= copied && end > source.end {
                        delimited.push_str(&paragraph[copied..start]);
                        delimited.push('<');
                        delimited.push_str(url);
                        delimited.push('>');
                        copied = end;
                        break;
                    }
                }
            }
            _ => {}
        }
    }

    if copied == 0 {
        return paragraph;
    }
    delimited.push_str(&paragraph[copied..]);
    delimited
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
