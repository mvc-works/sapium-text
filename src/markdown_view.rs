use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::input::EditorState;
use gpui_kit::component::text::TextView;
use gpui_kit::*;

#[derive(Debug, Clone)]
pub struct MarkdownHeading {
    pub level: usize,
    pub text: String,
    pub line: usize,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy)]
pub struct DocumentStats {
    pub words: usize,
    pub chars: usize,
    pub lines: usize,
}

pub fn compute_stats(source: &str) -> DocumentStats {
    let lines = source.lines().count().max(1);
    let chars = source.chars().count();
    // Count ASCII/Unicode whitespace-delimited words plus CJK characters for accurate Chinese+English counts.
    let mut words = 0usize;
    let mut in_word = false;
    for ch in source.chars() {
        if is_cjk(ch) {
            words += 1;
            in_word = false;
        } else if ch.is_alphanumeric() || ch == '_' {
            if !in_word {
                words += 1;
                in_word = true;
            }
        } else {
            in_word = false;
        }
    }
    DocumentStats {
        words,
        chars,
        lines,
    }
}

fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0xF900..=0xFAFF | 0x3040..=0x30FF | 0xAC00..=0xD7AF
    )
}

/// Extract ATX headings (`#`..`######`) while skipping fenced code blocks.
pub fn extract_headings(source: &str) -> Vec<MarkdownHeading> {
    let mut headings = Vec::new();
    let mut in_fence = false;

    for (idx, line) in source.lines().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
        if (1..=6).contains(&hashes) {
            let rest = &trimmed[hashes..];
            if rest.starts_with(' ') || rest.starts_with('\t') {
                let text = rest.trim().trim_end_matches('#').trim();
                if !text.is_empty() {
                    headings.push(MarkdownHeading {
                        level: hashes,
                        text: text.to_string(),
                        line: idx + 1,
                    });
                }
            }
        }
    }
    headings
}

/// Render Markdown preview with clickable task checkboxes and external links.
pub fn render_markdown_preview(
    id: impl Into<ElementId>,
    source: &str,
    editor: Entity<EditorState>,
    centered: bool,
    show_outline: bool,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    if source.trim().is_empty() {
        return div()
            .p_6()
            .text_sm()
            .text_color(theme.muted_foreground)
            .child("Empty Markdown buffer — start writing to preview.")
            .into_any_element();
    }

    let weak_editor = editor.downgrade();
    let view = TextView::markdown(id, source.to_string())
        .selectable(true)
        .on_task_toggle(move |event, window, cx| {
            let replacement = if event.checked() { "[x]" } else { "[ ]" };
            let range = event.marker_range();
            if let Some(ed) = weak_editor.upgrade() {
                ed.update(cx, |state, cx| {
                    state.replace_ranges([(range, replacement)], window, cx);
                });
            }
        })
        .on_link_click(|url, _, _, cx| {
            if url.starts_with("http://") || url.starts_with("https://") {
                cx.open_url(url);
            }
        });

    let outline_el = if show_outline {
        let headings = extract_headings(source);
        if headings.is_empty() {
            None
        } else {
            let mut list = div()
                .mb_5()
                .p_3()
                .rounded_md()
                .border_1()
                .border_color(theme.border)
                .bg(theme.muted.opacity(0.35))
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.muted_foreground)
                        .mb_1()
                        .child("OUTLINE"),
                );

            for h in headings {
                let indent = px(((h.level.saturating_sub(1)) as f32) * 12.0);
                list = list.child(
                    div()
                        .pl(indent)
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .text_xs()
                        .text_color(if h.level == 1 {
                            theme.foreground
                        } else {
                            theme.muted_foreground
                        })
                        .child(h.text)
                        .child(
                            div()
                                .text_color(theme.muted_foreground.opacity(0.6))
                                .child(format!("L{}", h.line)),
                        ),
                );
            }
            Some(list)
        }
    } else {
        None
    };

    let mut article = div().w_full().max_w(px(760.0)).p_6();
    if let Some(outline) = outline_el {
        article = article.child(outline);
    }
    article = article.child(view);

    if centered {
        div()
            .w_full()
            .flex()
            .justify_center()
            .child(article)
            .into_any_element()
    } else {
        article.into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{compute_stats, extract_headings};

    #[::core::prelude::v1::test]
    fn extracts_headings_skipping_code_fences() {
        let md = "# Title\n\n```bash\n# not a heading\n```\n\n## Section 1\n### Sub\n";
        let headings = extract_headings(md);
        assert_eq!(headings.len(), 3);
        assert_eq!(headings[0].level, 1);
        assert_eq!(headings[0].text, "Title");
        assert_eq!(headings[1].level, 2);
        assert_eq!(headings[1].text, "Section 1");
        assert_eq!(headings[2].level, 3);
        assert_eq!(headings[2].text, "Sub");
    }

    #[::core::prelude::v1::test]
    fn computes_mixed_cjk_and_latin_word_counts() {
        let stats = compute_stats("你好 world 123");
        assert_eq!(stats.words, 4); // 你, 好, world, 123
        assert_eq!(stats.lines, 1);
    }
}
