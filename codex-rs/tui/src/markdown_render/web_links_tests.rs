use crate::markdown::render_markdown_agent_with_links_and_cwd;
use crate::markdown::render_streaming_markdown_agent_with_links_and_cwd;
use crate::markdown_render::ListSpacing;
use crate::markdown_render::MarkdownStyles;
use crate::markdown_render::render_markdown_lines_with_width_and_cwd;
use crate::markdown_render::render_markdown_lines_with_width_cwd_and_hidden_link_destinations;
use crate::style::accent_color;
use crate::terminal_hyperlinks::HyperlinkLine;
use crate::terminal_hyperlinks::visible_lines;
use insta::assert_debug_snapshot;
use pretty_assertions::assert_eq;
use ratatui::style::Style;
use ratatui::style::Stylize;
use ratatui::text::Line;
use ratatui::text::Span;
use ratatui::text::Text;
use std::collections::BTreeSet;

#[test]
fn bare_urls_are_styled_without_coloring_surrounding_prose() {
    let text = Text::from(visible_lines(render(
        "界 (https://example.com/a); https://example.com/b! **https://example.com/c**",
        /*width*/ 100,
    )));
    assert_eq!(
        text,
        Text::from(Line::from(vec![
            "界 (".into(),
            Span::styled("https://example.com/a", MarkdownStyles::default().link),
            "); ".into(),
            Span::styled("https://example.com/b", MarkdownStyles::default().link),
            "! ".into(),
            Span::styled("https://example.com/c", MarkdownStyles::default().link).bold(),
        ])),
    );
    assert_debug_snapshot!(text);
}

#[test]
fn bare_link_styling_preserves_tabs_and_unicode() {
    let line = super::style_bare_links(
        "界\t(https://example.com). لا src/a.ts:2-3".bold(),
        Style::new().fg(accent_color()).underlined(),
        &|_| true,
        "",
    );
    assert_eq!(
        line.line,
        Line::from(vec![
            "界\t(".bold(),
            "https://example.com".bold().fg(accent_color()).underlined(),
            "). لا ".bold(),
            "src/a.ts:2-3".bold().fg(accent_color()).underlined(),
        ]),
    );
}

#[test]
fn bare_urls_keep_link_style_when_wrapped_in_tables() {
    let text = crate::terminal_palette::with_test_palette(/*colors*/ None, || {
        Text::from(visible_lines(render(
            "| Resource |\n| --- |\n| https://example.com/docs |",
            /*width*/ 20,
        )))
    });
    assert_debug_snapshot!(text);
}

fn render(markdown: &str, width: usize) -> Vec<HyperlinkLine> {
    render_markdown_lines_with_width_and_cwd(markdown, Some(width), /*cwd*/ None)
}

#[test]
fn web_destinations_are_visible_and_clickable() {
    let target = "https://example.com";
    for (markdown, expected) in [
        ("[docs](https://example.com)", "docs (https://example.com)"),
        ("[https://example.com](https://example.com)", target),
        ("<https://example.com>", target),
    ] {
        let lines = render_markdown_agent_with_links_and_cwd(markdown, Some(80), /*cwd*/ None);
        assert_eq!(lines[0].line.to_string(), expected);
        let column = expected.find(target).unwrap();
        assert!(lines[0].hyperlinks.iter().any(|link| {
            link.columns == (column..column + target.len())
                && link.terminal_destination().as_deref() == Some(target)
        }));
    }
}

#[test]
fn empty_reader_local_links_keep_a_visible_destination() {
    for markdown in [
        "[](empty.md)",
        "[](./empty.md)",
        "[](src/empty.md#L42)",
        "[ ](./empty.md)",
        "[\u{200d}](./empty.md)",
    ] {
        let lines = render_markdown_lines_with_width_cwd_and_hidden_link_destinations(
            markdown,
            Some(80),
            /*cwd*/ None,
            &crate::markdown_render::hide_reader_link_destination,
        );
        assert!(
            lines
                .iter()
                .any(|line| line.line.to_string().contains("empty.md"))
        );
        assert!(
            lines
                .iter()
                .flat_map(|line| &line.hyperlinks)
                .any(|link| link.destination.contains("empty.md"))
        );
    }
}

#[test]
fn web_links_keep_targets_after_prose_and_table_wrapping() {
    let links = "[plain label](https://example.com/plain) [`code label`](https://example.com/code) [<b>](https://example.com/html)";
    for markdown in [
        links.to_string(),
        format!("| Links |\n| --- |\n| {links} |"),
    ] {
        for width in [12, 40] {
            let lines = render(&markdown, width);
            let targets = lines
                .iter()
                .flat_map(|line| &line.hyperlinks)
                .map(|link| link.destination.as_str())
                .collect::<BTreeSet<_>>();
            assert_eq!(
                targets,
                BTreeSet::from([
                    "https://example.com/plain",
                    "https://example.com/code",
                    "https://example.com/html",
                ]),
            );
        }
    }
}

#[test]
fn streaming_and_full_render_agree_with_web_links() {
    let markdown = "See [**label**](https://example.com) and src/f.ts:42-44.\n\n| Resource |\n| --- |\n| [`code`](https://example.com/code) |\n| [source](./src/f.ts#L42-L44) |\n\nTrailing text.";
    for width in [12, 40] {
        for end in 1..=markdown.len() {
            let prefix = &markdown[..end];
            let streamed = render_streaming_markdown_agent_with_links_and_cwd(
                prefix,
                Some(width),
                /*cwd*/ None,
                ListSpacing::AfterMultiline,
            );
            assert_eq!(
                streamed.lines,
                render_markdown_agent_with_links_and_cwd(prefix, Some(width), /*cwd*/ None),
            );
        }
    }
}
