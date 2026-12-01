//! Lightweight syntax-highlighted Kubernetes YAML viewer with a line-number
//! gutter and theme-derived token colors.

use std::ops::Range;

use gpui_kit::prelude::*;
use gpui_kit::*;

use super::SurfaceTokens;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum YamlTokenKind {
    Key,
    Punctuation,
    String,
    Number,
    BoolOrNull,
    Comment,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct YamlToken {
    pub(crate) range: Range<usize>,
    pub(crate) kind: YamlTokenKind,
}

/// Tokenize a single YAML line into non-overlapping byte-range tokens for
/// syntax highlighting.
pub(crate) fn tokenize_yaml_line(line: &str) -> Vec<YamlToken> {
    if line.is_empty() {
        return Vec::new();
    }
    let trimmed = line.trim_start();
    let indent = line.len() - trimmed.len();
    if trimmed.starts_with('#') {
        return vec![YamlToken {
            range: indent..line.len(),
            kind: YamlTokenKind::Comment,
        }];
    }
    if trimmed == "---" || trimmed == "..." {
        return vec![YamlToken {
            range: indent..line.len(),
            kind: YamlTokenKind::Punctuation,
        }];
    }

    let mut tokens = Vec::new();
    let mut cursor = indent;

    // Optional sequence marker `- `
    if trimmed.starts_with("- ") || trimmed == "-" {
        tokens.push(YamlToken {
            range: cursor..cursor + 1,
            kind: YamlTokenKind::Punctuation,
        });
        cursor += 1;
        while cursor < line.len() && line.as_bytes()[cursor] == b' ' {
            cursor += 1;
        }
    }

    let rest = &line[cursor..];
    if let Some(colon_rel) = find_mapping_colon(rest) {
        let key_end = cursor + colon_rel;
        if key_end > cursor {
            tokens.push(YamlToken {
                range: cursor..key_end,
                kind: YamlTokenKind::Key,
            });
        }
        tokens.push(YamlToken {
            range: key_end..key_end + 1,
            kind: YamlTokenKind::Punctuation,
        });
        let mut val_start = key_end + 1;
        while val_start < line.len() && line.as_bytes()[val_start] == b' ' {
            val_start += 1;
        }
        if val_start < line.len() {
            tokenize_value(line, val_start, &mut tokens);
        }
    } else if cursor < line.len() {
        tokenize_value(line, cursor, &mut tokens);
    }

    tokens
}

fn find_mapping_colon(slice: &str) -> Option<usize> {
    let bytes = slice.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    for (idx, &b) in bytes.iter().enumerate() {
        match b {
            b'\'' if !in_double => in_single = !in_single,
            b'"' if !in_single => in_double = !in_double,
            b'#' if !in_single && !in_double => return None,
            b':' if !in_single && !in_double => {
                let next = bytes.get(idx + 1).copied();
                if next.is_none() || next == Some(b' ') || next == Some(b'\t') {
                    return Some(idx);
                }
            }
            _ => {}
        }
    }
    None
}

fn tokenize_value(line: &str, start: usize, out: &mut Vec<YamlToken>) {
    let rest = &line[start..];
    // Split inline comment outside quotes.
    let comment_rel = find_inline_comment(rest);
    let value_end = comment_rel.map_or(line.len(), |rel| start + rel);
    let raw_val = line[start..value_end].trim_end();
    let trimmed_end = start + raw_val.len();

    if !raw_val.is_empty() {
        let kind = classify_scalar(raw_val);
        out.push(YamlToken {
            range: start..trimmed_end,
            kind,
        });
    }
    if let Some(rel) = comment_rel {
        out.push(YamlToken {
            range: (start + rel)..line.len(),
            kind: YamlTokenKind::Comment,
        });
    }
}

fn find_inline_comment(slice: &str) -> Option<usize> {
    let bytes = slice.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    for (idx, &b) in bytes.iter().enumerate() {
        match b {
            b'\'' if !in_double => in_single = !in_single,
            b'"' if !in_single => in_double = !in_double,
            b'#' if !in_single && !in_double && (idx == 0 || bytes[idx - 1] == b' ') => {
                return Some(idx);
            }
            _ => {}
        }
    }
    None
}

fn classify_scalar(value: &str) -> YamlTokenKind {
    if (value.starts_with('"') && value.ends_with('"') && value.len() >= 2)
        || (value.starts_with('\'') && value.ends_with('\'') && value.len() >= 2)
    {
        return YamlTokenKind::String;
    }
    if matches!(
        value,
        "true" | "false" | "True" | "False" | "null" | "Null" | "~"
    ) {
        return YamlTokenKind::BoolOrNull;
    }
    if value == "|"
        || value == ">"
        || value == "|-"
        || value == ">-"
        || value == "{}"
        || value == "[]"
    {
        return YamlTokenKind::Punctuation;
    }
    if value
        .strip_prefix('-')
        .unwrap_or(value)
        .chars()
        .all(|c| c.is_ascii_digit() || c == '.')
        && value.chars().any(|c| c.is_ascii_digit())
    {
        return YamlTokenKind::Number;
    }
    YamlTokenKind::String
}

/// Render syntax-highlighted YAML with a monospace line-number gutter inside a
/// native scrollable Recur-styled surface.
pub(crate) fn render_yaml_viewer(
    id: impl Into<ElementId>,
    yaml: &str,
    scroll: &ScrollHandle,
    cx: &App,
) -> AnyElement {
    let tokens = SurfaceTokens::from_app(cx);
    let lines: Vec<&str> = yaml.lines().collect();
    let gutter_width = px((lines.len().max(1).to_string().len() as f32 * 8.5).max(32.) + 12.);

    div()
        .id(id)
        .size_full()
        .overflow_scroll()
        .track_scroll(scroll)
        .rounded_lg()
        .bg(tokens.canvas)
        .border_1()
        .border_color(tokens.hairline)
        .py_2()
        .font_family("monospace")
        .text_xs()
        .children(lines.into_iter().enumerate().map(|(index, line)| {
            let highlights = tokenize_yaml_line(line)
                .into_iter()
                .map(|tok| {
                    let style = match tok.kind {
                        YamlTokenKind::Key => HighlightStyle {
                            color: Some(tokens.info),
                            font_weight: Some(FontWeight::MEDIUM),
                            ..Default::default()
                        },
                        YamlTokenKind::String => HighlightStyle {
                            color: Some(tokens.success),
                            ..Default::default()
                        },
                        YamlTokenKind::Number => HighlightStyle {
                            color: Some(tokens.warning),
                            ..Default::default()
                        },
                        YamlTokenKind::BoolOrNull => HighlightStyle {
                            color: Some(tokens.accent),
                            font_weight: Some(FontWeight::MEDIUM),
                            ..Default::default()
                        },
                        YamlTokenKind::Comment => HighlightStyle {
                            color: Some(tokens.muted),
                            font_style: Some(FontStyle::Italic),
                            ..Default::default()
                        },
                        YamlTokenKind::Punctuation => HighlightStyle {
                            color: Some(tokens.muted),
                            ..Default::default()
                        },
                    };
                    (tok.range, style)
                })
                .collect::<Vec<_>>();

            div()
                .h(px(19.))
                .px_2()
                .flex()
                .items_center()
                .gap_3()
                .whitespace_nowrap()
                .hover(|s| s.bg(tokens.pane.opacity(0.65)))
                .child(
                    div()
                        .w(gutter_width)
                        .flex_shrink_0()
                        .text_right()
                        .text_color(tokens.muted.opacity(0.55))
                        .child(format!("{}", index + 1)),
                )
                .child(
                    StyledText::new(if line.is_empty() {
                        " ".to_owned()
                    } else {
                        line.to_owned()
                    })
                    .with_highlights(highlights),
                )
        }))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::{YamlTokenKind, tokenize_yaml_line};

    #[test]
    fn classifies_keys_values_numbers_booleans_and_comments() {
        let line = "  replicas: 3 # desired";
        let tokens = tokenize_yaml_line(line);
        assert_eq!(tokens.len(), 4);
        assert_eq!(&line[tokens[0].range.clone()], "replicas");
        assert_eq!(tokens[0].kind, YamlTokenKind::Key);
        assert_eq!(tokens[1].kind, YamlTokenKind::Punctuation);
        assert_eq!(&line[tokens[2].range.clone()], "3");
        assert_eq!(tokens[2].kind, YamlTokenKind::Number);
        assert_eq!(&line[tokens[3].range.clone()], "# desired");
        assert_eq!(tokens[3].kind, YamlTokenKind::Comment);

        let flag = "  ready: true";
        let flag_tokens = tokenize_yaml_line(flag);
        assert_eq!(flag_tokens[2].kind, YamlTokenKind::BoolOrNull);

        let list_key = "  - name: api";
        let list_tokens = tokenize_yaml_line(list_key);
        assert_eq!(list_tokens[0].kind, YamlTokenKind::Punctuation);
        assert_eq!(&list_key[list_tokens[1].range.clone()], "name");
        assert_eq!(list_tokens[1].kind, YamlTokenKind::Key);
        assert_eq!(&list_key[list_tokens[3].range.clone()], "api");
        assert_eq!(list_tokens[3].kind, YamlTokenKind::String);
    }
}
