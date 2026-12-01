//! Native GFM Markdown renderer powered by `comrak`.
//!
//! Renders structured AI diagnosis explanations and evidence citations as crisp
//! native GPUI elements (headings, styled inline runs, fenced code blocks with
//! language badges, blockquotes, lists, and GFM tables).

use comrak::{
    Arena, Options,
    nodes::{AstNode, ListType, NodeValue},
    parse_document,
};
use gpui_kit::component::StyledExt;
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::SurfaceTokens;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum MarkdownBlock {
    Heading {
        level: u8,
        inlines: Vec<InlineSpan>,
    },
    Paragraph(Vec<InlineSpan>),
    CodeBlock {
        language: String,
        code: String,
    },
    BlockQuote(Vec<MarkdownBlock>),
    List {
        ordered: bool,
        start: usize,
        items: Vec<Vec<MarkdownBlock>>,
    },
    Table {
        headers: Vec<Vec<InlineSpan>>,
        rows: Vec<Vec<Vec<InlineSpan>>>,
    },
    Rule,
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(crate) struct InlineStyle {
    pub(crate) bold: bool,
    pub(crate) italic: bool,
    pub(crate) code: bool,
    pub(crate) strike: bool,
    pub(crate) link: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct InlineSpan {
    pub(crate) text: String,
    pub(crate) style: InlineStyle,
}

/// Parse a GFM Markdown string into a clean intermediate block AST suitable for
/// deterministic GPUI rendering and unit testing.
pub(crate) fn parse_markdown(input: &str) -> Vec<MarkdownBlock> {
    let arena = Arena::new();
    let mut options = Options::default();
    options.extension.table = true;
    options.extension.strikethrough = true;
    options.extension.tasklist = true;
    let root = parse_document(&arena, input, &options);
    collect_blocks(root)
}

fn collect_blocks<'a>(node: &'a AstNode<'a>) -> Vec<MarkdownBlock> {
    let mut blocks = Vec::new();
    for child in node.children() {
        match &child.data.borrow().value {
            NodeValue::Heading(heading) => {
                blocks.push(MarkdownBlock::Heading {
                    level: heading.level,
                    inlines: collect_inlines(child, InlineStyle::default()),
                });
            }
            NodeValue::Paragraph => {
                let inlines = collect_inlines(child, InlineStyle::default());
                if !inlines.is_empty() {
                    blocks.push(MarkdownBlock::Paragraph(inlines));
                }
            }
            NodeValue::CodeBlock(block) => {
                let language = block
                    .info
                    .split_whitespace()
                    .next()
                    .unwrap_or_default()
                    .to_owned();
                let code = block.literal.trim_end_matches('\n').to_owned();
                blocks.push(MarkdownBlock::CodeBlock { language, code });
            }
            NodeValue::BlockQuote => {
                blocks.push(MarkdownBlock::BlockQuote(collect_blocks(child)));
            }
            NodeValue::List(list) => {
                let ordered = matches!(list.list_type, ListType::Ordered);
                let items = child.children().map(collect_blocks).collect();
                blocks.push(MarkdownBlock::List {
                    ordered,
                    start: list.start,
                    items,
                });
            }
            NodeValue::Table(_) => {
                let mut headers = Vec::new();
                let mut rows = Vec::new();
                for row in child.children() {
                    if let NodeValue::TableRow(is_header) = row.data.borrow().value {
                        let cells: Vec<Vec<InlineSpan>> = row
                            .children()
                            .map(|cell| collect_inlines(cell, InlineStyle::default()))
                            .collect();
                        if is_header {
                            headers = cells;
                        } else {
                            rows.push(cells);
                        }
                    }
                }
                blocks.push(MarkdownBlock::Table { headers, rows });
            }
            NodeValue::ThematicBreak => blocks.push(MarkdownBlock::Rule),
            _ => {
                let nested = collect_blocks(child);
                blocks.extend(nested);
            }
        }
    }
    blocks
}

fn collect_inlines<'a>(node: &'a AstNode<'a>, style: InlineStyle) -> Vec<InlineSpan> {
    let mut out = Vec::new();
    for child in node.children() {
        match &child.data.borrow().value {
            NodeValue::Text(text) => push_span(&mut out, text.as_ref(), style),
            NodeValue::Code(code) => push_span(
                &mut out,
                &code.literal,
                InlineStyle {
                    code: true,
                    ..style
                },
            ),
            NodeValue::SoftBreak => push_span(&mut out, " ", style),
            NodeValue::LineBreak => push_span(&mut out, "\n", style),
            NodeValue::Strong => {
                let next = InlineStyle {
                    bold: true,
                    ..style
                };
                for span in collect_inlines(child, next) {
                    push_span(&mut out, &span.text, span.style);
                }
            }
            NodeValue::Emph => {
                let next = InlineStyle {
                    italic: true,
                    ..style
                };
                for span in collect_inlines(child, next) {
                    push_span(&mut out, &span.text, span.style);
                }
            }
            NodeValue::Strikethrough => {
                let next = InlineStyle {
                    strike: true,
                    ..style
                };
                for span in collect_inlines(child, next) {
                    push_span(&mut out, &span.text, span.style);
                }
            }
            NodeValue::Link(_) => {
                let next = InlineStyle {
                    link: true,
                    ..style
                };
                for span in collect_inlines(child, next) {
                    push_span(&mut out, &span.text, span.style);
                }
            }
            _ => {
                for span in collect_inlines(child, style) {
                    push_span(&mut out, &span.text, span.style);
                }
            }
        }
    }
    out
}

fn push_span(out: &mut Vec<InlineSpan>, text: &str, style: InlineStyle) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = out.last_mut()
        && last.style == style
    {
        last.text.push_str(text);
    } else {
        out.push(InlineSpan {
            text: text.to_owned(),
            style,
        });
    }
}

/// Render Markdown source into a native GPUI element tree using the active theme.
pub(crate) fn render_markdown(source: &str, cx: &App) -> AnyElement {
    let tokens = SurfaceTokens::from_app(cx);
    let blocks = parse_markdown(source);
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap_2p5()
        .text_sm()
        .text_color(tokens.text)
        .children(blocks.iter().map(|block| render_block(block, &tokens)))
        .into_any_element()
}

fn render_block(block: &MarkdownBlock, tokens: &SurfaceTokens) -> AnyElement {
    match block {
        MarkdownBlock::Heading { level, inlines } => {
            let styled = render_inlines(inlines, tokens, true);
            let mut el = div().w_full().font_semibold().text_color(tokens.text);
            el = match level {
                1 => el.text_base().pt_1(),
                2 => el
                    .text_sm()
                    .pt_1()
                    .border_b_1()
                    .border_color(tokens.hairline)
                    .pb_1(),
                _ => el.text_xs().text_color(tokens.muted),
            };
            el.child(styled).into_any_element()
        }
        MarkdownBlock::Paragraph(inlines) => div()
            .w_full()
            .line_height(px(20.))
            .child(render_inlines(inlines, tokens, false))
            .into_any_element(),
        MarkdownBlock::CodeBlock { language, code } => div()
            .w_full()
            .rounded_md()
            .bg(tokens.canvas)
            .border_1()
            .border_color(tokens.hairline)
            .overflow_hidden()
            .when(!language.is_empty(), |card| {
                card.child(
                    div()
                        .px_2p5()
                        .py_1()
                        .bg(tokens.pane)
                        .border_b_1()
                        .border_color(tokens.hairline)
                        .text_xs()
                        .font_family("monospace")
                        .text_color(tokens.muted)
                        .child(language.clone()),
                )
            })
            .child(
                div()
                    .p_2p5()
                    .font_family("monospace")
                    .text_xs()
                    .line_height(px(18.))
                    .text_color(tokens.text)
                    .child(code.clone()),
            )
            .into_any_element(),
        MarkdownBlock::BlockQuote(children) => div()
            .w_full()
            .pl_3()
            .py_1()
            .border_l_2()
            .border_color(tokens.accent.opacity(0.6))
            .bg(tokens.pane.opacity(0.6))
            .rounded_r_md()
            .flex()
            .flex_col()
            .gap_1p5()
            .text_color(tokens.muted)
            .children(children.iter().map(|child| render_block(child, tokens)))
            .into_any_element(),
        MarkdownBlock::List {
            ordered,
            start,
            items,
        } => div()
            .w_full()
            .flex()
            .flex_col()
            .gap_1p5()
            .children(items.iter().enumerate().map(|(idx, item_blocks)| {
                let marker = if *ordered {
                    format!("{}.", start + idx)
                } else {
                    "•".to_owned()
                };
                div()
                    .w_full()
                    .flex()
                    .items_start()
                    .gap_2()
                    .child(
                        div()
                            .w(px(18.))
                            .flex_shrink_0()
                            .text_color(tokens.accent)
                            .font_medium()
                            .child(marker),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .children(item_blocks.iter().map(|b| render_block(b, tokens))),
                    )
            }))
            .into_any_element(),
        MarkdownBlock::Table { headers, rows } => div()
            .w_full()
            .rounded_md()
            .border_1()
            .border_color(tokens.hairline)
            .overflow_hidden()
            .flex()
            .flex_col()
            .when(!headers.is_empty(), |table| {
                table.child(
                    div()
                        .w_full()
                        .flex()
                        .bg(tokens.pane)
                        .border_b_1()
                        .border_color(tokens.hairline)
                        .children(headers.iter().map(|cell| {
                            div()
                                .flex_1()
                                .min_w_0()
                                .px_2()
                                .py_1p5()
                                .text_xs()
                                .font_semibold()
                                .text_color(tokens.muted)
                                .child(render_inlines(cell, tokens, true))
                        })),
                )
            })
            .children(rows.iter().map(|row| {
                div()
                    .w_full()
                    .flex()
                    .border_b_1()
                    .border_color(tokens.hairline.opacity(0.6))
                    .children(row.iter().map(|cell| {
                        div()
                            .flex_1()
                            .min_w_0()
                            .px_2()
                            .py_1()
                            .text_xs()
                            .child(render_inlines(cell, tokens, false))
                    }))
            }))
            .into_any_element(),
        MarkdownBlock::Rule => div()
            .w_full()
            .h(px(1.))
            .my_1()
            .bg(tokens.hairline)
            .into_any_element(),
    }
}

fn render_inlines(inlines: &[InlineSpan], tokens: &SurfaceTokens, force_bold: bool) -> AnyElement {
    let mut full_text = String::new();
    let mut highlights: Vec<(std::ops::Range<usize>, HighlightStyle)> = Vec::new();
    for span in inlines {
        let start = full_text.len();
        full_text.push_str(&span.text);
        let end = full_text.len();
        let mut style = HighlightStyle::default();
        let mut has_style = false;
        if span.style.bold || force_bold {
            style.font_weight = Some(FontWeight::SEMIBOLD);
            has_style = true;
        }
        if span.style.italic {
            style.font_style = Some(FontStyle::Italic);
            has_style = true;
        }
        if span.style.strike {
            style.strikethrough = Some(StrikethroughStyle {
                thickness: px(1.),
                color: Some(tokens.muted),
            });
            has_style = true;
        }
        if span.style.code {
            style.color = Some(tokens.info);
            style.background_color = Some(tokens.pane_elevated);
            has_style = true;
        } else if span.style.link {
            style.color = Some(tokens.accent);
            style.underline = Some(UnderlineStyle {
                thickness: px(1.),
                color: Some(tokens.accent.opacity(0.7)),
                wavy: false,
            });
            has_style = true;
        }
        if has_style {
            highlights.push((start..end, style));
        }
    }
    StyledText::new(full_text)
        .with_highlights(highlights)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::{InlineStyle, MarkdownBlock, parse_markdown};

    #[test]
    fn parses_headings_lists_code_blocks_and_inline_styles() {
        let md = "\
## Diagnosis

The container hit **OOMKilled** (`exit 137`).

- Check `resources.limits.memory`
- Inspect *previous* logs

```yaml
limits:
  memory: 256Mi
```
";
        let blocks = parse_markdown(md);
        assert_eq!(blocks.len(), 4);
        assert!(matches!(blocks[0], MarkdownBlock::Heading { level: 2, .. }));
        match &blocks[1] {
            MarkdownBlock::Paragraph(spans) => {
                assert!(spans.iter().any(|s| s.text == "OOMKilled" && s.style.bold));
                assert!(spans.iter().any(|s| s.text == "exit 137"
                    && s.style
                        == InlineStyle {
                            code: true,
                            ..Default::default()
                        }));
            }
            other => panic!("expected paragraph, got {other:?}"),
        }
        assert!(matches!(
            blocks[2],
            MarkdownBlock::List { ordered: false, .. }
        ));
        match &blocks[3] {
            MarkdownBlock::CodeBlock { language, code } => {
                assert_eq!(language, "yaml");
                assert!(code.contains("memory: 256Mi"));
            }
            other => panic!("expected code block, got {other:?}"),
        }
    }
}
