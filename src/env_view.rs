use std::collections::HashSet;
use std::path::Path;

use gpui_kit::component::{ActiveTheme as _, Icon, IconName};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

/// Special marker returned to CLI/AI when attempting to inspect protected `.env` values.
pub const ENV_PROTECTED_MARKER: &str =
    "[PROTECTED: .env — secret values are hidden and cannot be read via CLI or AI]";

/// Detect `.env`, `.env.*` (e.g. `.env.local`, `.env.production`), and `*.env` files.
pub fn is_env_file(path: Option<&Path>, title: &str) -> bool {
    let name = path
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or(title);
    let lower = name.to_ascii_lowercase();
    lower == ".env" || lower.starts_with(".env.") || lower.ends_with(".env")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnvRow {
    Comment(String),
    Entry {
        line: usize,
        key: String,
        value: String,
        sensitive: bool,
    },
}

pub fn is_sensitive_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    const PATTERNS: &[&str] = &[
        "KEY",
        "SECRET",
        "TOKEN",
        "PASS",
        "PWD",
        "AUTH",
        "CREDENTIAL",
        "PRIVATE",
        "CERT",
        "DATABASE_URL",
        "DB_URL",
        "REDIS_URL",
        "DSN",
        "COOKIE",
        "SESSION",
        "SIGNING",
        "SALT",
        "HASH",
        "WEBHOOK",
        "CLIENT_ID",
        "ACCESS",
        "BEARER",
        "JWT",
    ];
    PATTERNS.iter().any(|p| upper.contains(p))
}

fn unquote_env_value(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        return trimmed[1..trimmed.len() - 1].to_string();
    }
    // Strip inline `# comment` on unquoted values when preceded by whitespace.
    if let Some(pos) = trimmed.find(" #") {
        return trimmed[..pos].trim_end().to_string();
    }
    trimmed.to_string()
}

pub fn parse_env_document(source: &str) -> Vec<EnvRow> {
    let mut rows = Vec::new();
    for (idx, raw_line) in source.lines().enumerate() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(comment) = trimmed.strip_prefix('#') {
            let text = comment.trim();
            if !text.is_empty() {
                rows.push(EnvRow::Comment(text.to_string()));
            }
            continue;
        }
        let body = trimmed.strip_prefix("export ").unwrap_or(trimmed).trim_start();
        if let Some((k, v)) = body.split_once('=') {
            let key = k.trim();
            if !key.is_empty() {
                let value = unquote_env_value(v);
                rows.push(EnvRow::Entry {
                    line: idx + 1,
                    key: key.to_string(),
                    value,
                    sensitive: is_sensitive_key(key),
                });
            }
        }
    }
    rows
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvMaskMode {
    MaskAll,
    MaskSecrets,
    RevealAll,
}

pub struct EnvPreviewView {
    rows: Vec<EnvRow>,
    mask_mode: EnvMaskMode,
    revealed_keys: HashSet<String>,
    copied_key: Option<String>,
}

impl EnvPreviewView {
    pub fn new(source: &str) -> Self {
        Self {
            rows: parse_env_document(source),
            mask_mode: EnvMaskMode::MaskAll,
            revealed_keys: HashSet::new(),
            copied_key: None,
        }
    }

    pub fn sync_source(&mut self, source: &str) {
        self.rows = parse_env_document(source);
    }

    pub fn mask_mode_str(&self) -> &'static str {
        match self.mask_mode {
            EnvMaskMode::MaskAll => "mask_all",
            EnvMaskMode::MaskSecrets => "mask_secrets",
            EnvMaskMode::RevealAll => "reveal_all",
        }
    }

    /// Return safe `.env` metadata (key names & line numbers only; NEVER values).
    pub fn context_info(&self) -> (&'static str, usize, usize, Vec<crate::ipc::EnvKeyMetaDto>) {
        let mut keys = Vec::new();
        let mut sensitive_count = 0usize;
        for row in &self.rows {
            if let EnvRow::Entry {
                line,
                key,
                sensitive,
                ..
            } = row
            {
                if *sensitive {
                    sensitive_count += 1;
                }
                keys.push(crate::ipc::EnvKeyMetaDto {
                    ref_id: format!("env:{line}:{key}"),
                    line: *line,
                    key: key.clone(),
                    sensitive: *sensitive,
                });
            }
        }
        (self.mask_mode_str(), keys.len(), sensitive_count, keys)
    }

    fn is_entry_revealed(&self, key: &str, sensitive: bool) -> bool {
        let base = match self.mask_mode {
            EnvMaskMode::RevealAll => true,
            EnvMaskMode::MaskSecrets => !sensitive,
            EnvMaskMode::MaskAll => false,
        };
        base ^ self.revealed_keys.contains(key)
    }
}

impl Render for EnvPreviewView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let bg = theme.background;
        let tab_bar = theme.tab_bar;
        let border = theme.border;
        let fg = theme.foreground;
        let muted_fg = theme.muted_foreground;
        let secondary = theme.secondary;
        let muted = theme.muted;
        let accent = theme.primary;

        let total_vars = self
            .rows
            .iter()
            .filter(|r| matches!(r, EnvRow::Entry { .. }))
            .count();
        let secret_vars = self
            .rows
            .iter()
            .filter(|r| matches!(r, EnvRow::Entry { sensitive: true, .. }))
            .count();

        let mode_btn = |id: &'static str,
                        label: &'static str,
                        mode: EnvMaskMode,
                        active: bool,
                        cx: &mut Context<Self>| {
            div()
                .id(id)
                .px_2()
                .py_1()
                .rounded_sm()
                .cursor_pointer()
                .text_xs()
                .bg(if active {
                    secondary
                } else {
                    gpui_kit::transparent_black()
                })
                .border_1()
                .border_color(if active {
                    border
                } else {
                    gpui_kit::transparent_black()
                })
                .text_color(if active { fg } else { muted_fg })
                .hover(move |s| s.bg(muted.opacity(0.5)).text_color(fg))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.mask_mode = mode;
                    this.revealed_keys.clear();
                    cx.notify();
                }))
                .child(label)
        };

        let toolbar = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_3()
            .px_4()
            .py_2p5()
            .border_b_1()
            .border_color(border.opacity(0.75))
            .bg(tab_bar.opacity(0.65))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .child(mode_btn(
                        "env-mode-mask-all",
                        "Mask All",
                        EnvMaskMode::MaskAll,
                        self.mask_mode == EnvMaskMode::MaskAll,
                        cx,
                    ))
                    .child(mode_btn(
                        "env-mode-mask-secrets",
                        "Mask Secrets",
                        EnvMaskMode::MaskSecrets,
                        self.mask_mode == EnvMaskMode::MaskSecrets,
                        cx,
                    ))
                    .child(mode_btn(
                        "env-mode-reveal-all",
                        "Reveal All",
                        EnvMaskMode::RevealAll,
                        self.mask_mode == EnvMaskMode::RevealAll,
                        cx,
                    )),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_3()
                    .pr(px(96.0)) // Leave breathing room for center floating Preview/Buffer pill
                    .text_xs()
                    .text_color(muted_fg)
                    .child(format!("{total_vars} vars · {secret_vars} secrets"))
                    .child(
                        div()
                            .px_2()
                            .py_0p5()
                            .rounded_sm()
                            .bg(secondary)
                            .border_1()
                            .border_color(border.opacity(0.8))
                            .text_color(muted_fg)
                            .child("Protected from AI / CLI"),
                    ),
            );

        let mut table = div()
            .flex()
            .flex_col()
            .w_full()
            .max_w(px(960.0))
            .mx_auto()
            .my_4()
            .rounded_md()
            .border_1()
            .border_color(border.opacity(0.8))
            .overflow_hidden();

        // Table header row
        table = table.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .px_3()
                .py_2()
                .bg(tab_bar)
                .border_b_1()
                .border_color(border.opacity(0.8))
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(muted_fg)
                .child(div().w(px(260.0)).flex_shrink_0().child("KEY"))
                .child(div().flex_1().min_w_0().child("VALUE"))
                .child(div().w(px(72.0)).flex_shrink_0().text_right().child("ACTIONS")),
        );

        if self.rows.is_empty() {
            table = table.child(
                div()
                    .px_4()
                    .py_6()
                    .text_xs()
                    .text_color(muted_fg)
                    .child("No environment variables found (format: KEY=VALUE)."),
            );
        } else {
            for (idx, row) in self.rows.iter().enumerate() {
                match row {
                    EnvRow::Comment(text) => {
                        table = table.child(
                            div()
                                .px_3()
                                .py_1p5()
                                .bg(tab_bar.opacity(0.45))
                                .border_b_1()
                                .border_color(border.opacity(0.45))
                                .text_xs()
                                .text_color(muted_fg.opacity(0.8))
                                .child(format!("# {text}")),
                        );
                    }
                    EnvRow::Entry {
                        line,
                        key,
                        value,
                        sensitive,
                    } => {
                        let revealed = self.is_entry_revealed(key, *sensitive);
                        let key_for_peek = key.clone();
                        let key_for_copy = key.clone();
                        let val_for_copy = value.clone();
                        let is_copied = self.copied_key.as_deref() == Some(key.as_str());
                        let display_val = if value.is_empty() {
                            "(empty)".to_string()
                        } else if revealed {
                            value.clone()
                        } else {
                            "••••••••••••".to_string()
                        };

                        table = table.child(
                            div()
                                .id(ElementId::Name(format!("env-row-{idx}").into()))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .px_3()
                                .py_2()
                                .border_b_1()
                                .border_color(border.opacity(0.4))
                                .hover(|s| s.bg(muted.opacity(0.22)))
                                .child(
                                    div()
                                        .w(px(260.0))
                                        .flex_shrink_0()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap_1p5()
                                        .min_w_0()
                                        .child(
                                            div()
                                                .w(px(24.0))
                                                .text_size(px(10.0))
                                                .font_family("Menlo")
                                                .text_color(muted_fg.opacity(0.45))
                                                .child(format!("{line}")),
                                        )
                                        .child(
                                            div()
                                                .font_family("Menlo")
                                                .text_xs()
                                                .text_color(fg)
                                                .truncate()
                                                .child(key.clone()),
                                        )
                                        .when(*sensitive, |el| {
                                            el.child(
                                                div()
                                                    .px_1()
                                                    .rounded_sm()
                                                    .bg(secondary)
                                                    .text_size(px(9.5))
                                                    .text_color(muted_fg.opacity(0.75))
                                                    .child("secret"),
                                            )
                                        }),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .font_family("Menlo")
                                        .text_xs()
                                        .text_color(if value.is_empty() {
                                            muted_fg.opacity(0.5)
                                        } else if revealed {
                                            fg.opacity(0.92)
                                        } else {
                                            muted_fg.opacity(0.7)
                                        })
                                        .truncate()
                                        .child(display_val),
                                )
                                .child(
                                    div()
                                        .w(px(72.0))
                                        .flex_shrink_0()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .justify_end()
                                        .gap_1()
                                        .child(
                                            div()
                                                .id(ElementId::Name(
                                                    format!("env-peek-{idx}").into(),
                                                ))
                                                .p_1()
                                                .rounded_sm()
                                                .cursor_pointer()
                                                .text_color(if revealed {
                                                    accent
                                                } else {
                                                    muted_fg
                                                })
                                                .hover(|s| {
                                                    s.bg(muted.opacity(0.5)).text_color(fg)
                                                })
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    if !this.revealed_keys.remove(&key_for_peek) {
                                                        this.revealed_keys
                                                            .insert(key_for_peek.clone());
                                                    }
                                                    cx.notify();
                                                }))
                                                .child(
                                                    Icon::new(if revealed {
                                                        IconName::EyeOff
                                                    } else {
                                                        IconName::Eye
                                                    })
                                                    .size(px(12.0)),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .id(ElementId::Name(
                                                    format!("env-copy-{idx}").into(),
                                                ))
                                                .px_1p5()
                                                .py_0p5()
                                                .rounded_sm()
                                                .cursor_pointer()
                                                .text_size(px(11.0))
                                                .text_color(if is_copied {
                                                    accent
                                                } else {
                                                    muted_fg
                                                })
                                                .hover(|s| {
                                                    s.bg(muted.opacity(0.5)).text_color(fg)
                                                })
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    cx.write_to_clipboard(
                                                        ClipboardItem::new_string(
                                                            val_for_copy.clone(),
                                                        ),
                                                    );
                                                    this.copied_key = Some(key_for_copy.clone());
                                                    cx.notify();
                                                }))
                                                .child(if is_copied { "✓" } else { "Copy" }),
                                        ),
                                ),
                        );
                    }
                }
            }
        }

        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(bg)
            .child(toolbar)
            .child(
                div()
                    .id("env-preview-scroll")
                    .flex_1()
                    .overflow_y_scroll()
                    .px_4()
                    .child(table),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[::core::prelude::v1::test]
    fn detects_env_filenames() {
        assert!(is_env_file(Some(Path::new("/app/.env")), ".env"));
        assert!(is_env_file(Some(Path::new("/app/.env.local")), ".env.local"));
        assert!(is_env_file(Some(Path::new("/app/.env.production")), ".env.production"));
        assert!(is_env_file(Some(Path::new("/app/prod.env")), "prod.env"));
        assert!(is_env_file(None, ".env"));
        assert!(!is_env_file(Some(Path::new("/app/README.md")), "README.md"));
        assert!(!is_env_file(Some(Path::new("/app/env.rs")), "env.rs"));
    }

    #[::core::prelude::v1::test]
    fn parses_env_entries_comments_and_sensitivity() {
        let src = r#"
# Database
DATABASE_URL="postgres://user:pass@localhost/db"
export API_KEY='sk-123456'
PORT=3000 # local port
NODE_ENV=development
"#;
        let rows = parse_env_document(src);
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[0], EnvRow::Comment("Database".into()));
        assert_eq!(
            rows[1],
            EnvRow::Entry {
                line: 3,
                key: "DATABASE_URL".into(),
                value: "postgres://user:pass@localhost/db".into(),
                sensitive: true,
            }
        );
        assert_eq!(
            rows[2],
            EnvRow::Entry {
                line: 4,
                key: "API_KEY".into(),
                value: "sk-123456".into(),
                sensitive: true,
            }
        );
        assert_eq!(
            rows[3],
            EnvRow::Entry {
                line: 5,
                key: "PORT".into(),
                value: "3000".into(),
                sensitive: false,
            }
        );
        assert_eq!(
            rows[4],
            EnvRow::Entry {
                line: 6,
                key: "NODE_ENV".into(),
                value: "development".into(),
                sensitive: false,
            }
        );
    }
}
