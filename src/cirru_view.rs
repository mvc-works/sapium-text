use std::collections::HashSet;
use std::rc::Rc;

use cirru_parser::Cirru;
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::calcit_snapshot::{CalcitSnapshot, SnapshotDef, parse_calcit_snapshot};

// Exact color tokens from calcit-viewer/assets/main.css
struct ViewerPalette {
    bg: Hsla,
    surface: Hsla,
    surface_2: Hsla,
    border: Hsla,
    text: Hsla,
    text_2: Hsla,
    text_3: Hsla,
    accent: Hsla,
    accent_soft: Hsla,
    sidebar_bg: Hsla,
    sidebar_text: Hsla,
    sidebar_text_2: Hsla,
    sidebar_active: Hsla,
    code_plain: Hsla,
    code_head: Hsla,
    code_tag: Hsla,
    code_string: Hsla,
    code_number: Hsla,
    code_literal: Hsla,
    code_guide: Hsla,
}

impl ViewerPalette {
    fn for_theme(is_dark: bool) -> Self {
        if is_dark {
            Self {
                bg: rgb(0x16181d).into(),
                surface: rgb(0x1e2128).into(),
                surface_2: rgb(0x262a33).into(),
                border: rgb(0x2e333d).into(),
                text: rgb(0xd7dbe3).into(),
                text_2: rgb(0x9aa3b2).into(),
                text_3: rgb(0x6e7787).into(),
                accent: rgb(0x6ea0ff).into(),
                accent_soft: Hsla::from(rgb(0x6ea0ff)).opacity(0.14),
                sidebar_bg: rgb(0x12151a).into(),
                sidebar_text: rgb(0xc2c9d4).into(),
                sidebar_text_2: rgb(0x6e7787).into(),
                sidebar_active: Hsla::from(rgb(0x6ea0ff)).opacity(0.22),
                code_plain: rgb(0xa3b1c2).into(),
                code_head: rgb(0xf2b65a).into(),
                code_tag: rgb(0x9d9df0).into(),
                code_string: rgb(0x6fcf7d).into(),
                code_number: rgb(0xf07178).into(),
                code_literal: rgb(0xc792ea).into(),
                code_guide: rgb(0x364152).into(),
            }
        } else {
            Self {
                bg: rgb(0xf6f7f9).into(),
                surface: rgb(0xffffff).into(),
                surface_2: rgb(0xeef1f5).into(),
                border: rgb(0xe2e5ea).into(),
                text: rgb(0x1d2330).into(),
                text_2: rgb(0x5c6575).into(),
                text_3: rgb(0x8a93a3).into(),
                accent: rgb(0x2563eb).into(),
                accent_soft: Hsla::from(rgb(0x2563eb)).opacity(0.10),
                sidebar_bg: rgb(0x1f2733).into(),
                sidebar_text: rgb(0xc9d1dd).into(),
                sidebar_text_2: rgb(0x7f8ba0).into(),
                sidebar_active: Hsla::from(rgb(0x6ea0ff)).opacity(0.22),
                code_plain: rgb(0x475569).into(),
                code_head: rgb(0xb45309).into(),
                code_tag: rgb(0x4f46e5).into(),
                code_string: rgb(0x15803d).into(),
                code_number: rgb(0xbe123c).into(),
                code_literal: rgb(0x9333ea).into(),
                code_guide: rgb(0xcbd5e1).into(),
            }
        }
    }
}

/// Interactive Calcit Snapshot Viewer mirroring `calcit-viewer`.
pub struct CalcitViewerView {
    last_source: String,
    snapshot: Option<CalcitSnapshot>,
    expanded_tree_paths: HashSet<String>,
    expanded_namespaces: HashSet<String>,
    open_panels: Vec<String>,
    folded_panels: HashSet<String>,
    /// Currently selected AST node: `(panel_idx, dot-separated path e.g. "0.2.1")`.
    selected_node: Option<(usize, String)>,
}

impl CalcitViewerView {
    pub fn new(initial_source: &str) -> Self {
        let mut view = Self {
            last_source: String::new(),
            snapshot: None,
            expanded_tree_paths: HashSet::new(),
            expanded_namespaces: HashSet::new(),
            open_panels: Vec::new(),
            folded_panels: HashSet::new(),
            selected_node: None,
        };
        view.sync_source(initial_source);
        view
    }

    pub fn is_snapshot(&self) -> bool {
        self.snapshot.is_some()
    }

    pub fn context_info(
        &self,
        tab_id: u64,
    ) -> (bool, Option<String>, Vec<String>, Option<String>, Option<String>) {
        if let Some(snap) = self.snapshot.as_ref() {
            let pkg = Some(snap.package.clone());
            let panels: Vec<String> = self
                .open_panels
                .iter()
                .map(|id| format!("def:{id}"))
                .collect();
            let (sel_ref, sel_expr) = match &self.selected_node {
                Some((panel_idx, path)) => {
                    if let Some(def_id) = self.open_panels.get(*panel_idx) {
                        let ref_str = if path.is_empty() {
                            format!("buf:{tab_id}#def:{def_id}")
                        } else {
                            format!("buf:{tab_id}#def:{def_id}@{path}")
                        };
                        let expr = snap
                            .lookup_def(def_id)
                            .and_then(|d| lookup_cirru_path(&d.code, path))
                            .map(|n| format_cirru_inline_preview(n, 160));
                        (Some(ref_str), expr)
                    } else {
                        (None, None)
                    }
                }
                None => (None, None),
            };
            (true, pkg, panels, sel_ref, sel_expr)
        } else {
            let (sel_ref, sel_expr) = match &self.selected_node {
                Some((_, path)) if !path.is_empty() => {
                    let ref_str = format!("buf:{tab_id}#expr:{path}");
                    let expr = cirru_parser::parse(&self.last_source).ok().and_then(|nodes| {
                        let mut parts = path.split('.');
                        let root_idx: usize = parts.next()?.parse().ok()?;
                        let mut cur = nodes.get(root_idx)?;
                        for seg in parts {
                            let idx: usize = seg.parse().ok()?;
                            match cur {
                                Cirru::List(xs) => cur = xs.get(idx)?,
                                Cirru::Leaf(_) => return None,
                            }
                        }
                        Some(format_cirru_inline_preview(cur, 160))
                    });
                    (Some(ref_str), expr)
                }
                _ => (None, None),
            };
            (false, None, Vec::new(), sel_ref, sel_expr)
        }
    }

    pub fn sync_source(&mut self, source: &str) {
        if self.last_source == source {
            return;
        }
        self.last_source = source.to_string();
        let parsed = parse_calcit_snapshot(source);
        let was_none = self.snapshot.is_none();
        self.snapshot = parsed;

        if let Some(snap) = self.snapshot.as_ref() {
            // Keep only still-existing open panels; if empty on first load, open the first entry or def.
            self.open_panels.retain(|id| snap.lookup_def(id).is_some());
            if was_none || self.open_panels.is_empty() {
                // Auto-expand entry roots and open the first init-fn (or first def).
                let mut first_def: Option<String> = None;
                for entry in &snap.entries {
                    if let Some(init) = &entry.init_fn {
                        self.expanded_tree_paths
                            .insert(format!("entry:{}:init:{init}", entry.name));
                        if first_def.is_none() && snap.lookup_def(init).is_some() {
                            first_def = Some(init.clone());
                        }
                    }
                    if let Some(reload) = &entry.reload_fn {
                        self.expanded_tree_paths
                            .insert(format!("entry:{}:reload:{reload}", entry.name));
                        if first_def.is_none() && snap.lookup_def(reload).is_some() {
                            first_def = Some(reload.clone());
                        }
                    }
                }
                if first_def.is_none() {
                    if let Some(ns) = snap.namespaces.values().next() {
                        self.expanded_namespaces.insert(ns.name.clone());
                        if let Some(def) = ns.defs.values().next() {
                            first_def = Some(def.id.clone());
                        }
                    }
                }
                if let Some(id) = first_def {
                    self.open_panels.push(id);
                }
            }
        }
    }

    fn open_at(&mut self, panel_idx: usize, def_id: String, cx: &mut Context<Self>) {
        if panel_idx < self.open_panels.len() {
            self.open_panels.truncate(panel_idx);
        }
        if !self.open_panels.contains(&def_id) {
            self.open_panels.push(def_id.clone());
        } else if let Some(pos) = self.open_panels.iter().position(|x| x == &def_id) {
            self.open_panels.truncate(pos + 1);
        }
        self.folded_panels.remove(&def_id);
        cx.notify();
    }

    fn close_from(&mut self, panel_idx: usize, cx: &mut Context<Self>) {
        if panel_idx < self.open_panels.len() {
            self.open_panels.truncate(panel_idx);
            cx.notify();
        }
    }

    fn toggle_fold(&mut self, def_id: String, cx: &mut Context<Self>) {
        if !self.folded_panels.remove(&def_id) {
            self.folded_panels.insert(def_id);
        }
        cx.notify();
    }

    fn toggle_tree_path(&mut self, key: String, cx: &mut Context<Self>) {
        if !self.expanded_tree_paths.remove(&key) {
            self.expanded_tree_paths.insert(key);
        }
        cx.notify();
    }

    fn select_node(&mut self, panel_idx: usize, path: String, cx: &mut Context<Self>) {
        self.selected_node = Some((panel_idx, path));
        cx.notify();
    }

    fn toggle_namespace(&mut self, ns: String, cx: &mut Context<Self>) {
        if !self.expanded_namespaces.remove(&ns) {
            self.expanded_namespaces.insert(ns);
        }
        cx.notify();
    }

    fn render_sidebar(
        &self,
        snap: &CalcitSnapshot,
        p: &ViewerPalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut content = div()
            .id("calcit-sidebar-scroll")
            .flex_1()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_3()
            .p_2p5();

        // 1. ENTRIES multi-level call tree
        if !snap.entries.is_empty() {
            let mut entries_sec = div().flex().flex_col().gap_1().child(
                div()
                    .px_1p5()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.sidebar_text_2)
                    .child("ENTRIES"),
            );

            for entry in &snap.entries {
                let mut entry_block = div().flex().flex_col().gap_0p5().child(
                    div()
                        .px_1p5()
                        .py_0p5()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_xs()
                                .font_family("Menlo")
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.accent)
                                .child(format!(":{}", entry.name)),
                        )
                        .when_some(entry.mode.clone(), |el, mode| {
                            el.child(
                                div()
                                    .text_xs()
                                    .text_color(p.sidebar_text_2)
                                    .child(mode),
                            )
                        }),
                );

                if let Some(init_id) = &entry.init_fn {
                    let path_key = format!("entry:{}:init:{init_id}", entry.name);
                    let mut ancestors = HashSet::new();
                    entry_block = entry_block.child(self.render_call_tree_node(
                        snap,
                        init_id,
                        Some("init"),
                        &path_key,
                        0,
                        &mut ancestors,
                        p,
                        cx,
                    ));
                }
                if let Some(reload_id) = &entry.reload_fn {
                    let path_key = format!("entry:{}:reload:{reload_id}", entry.name);
                    let mut ancestors = HashSet::new();
                    entry_block = entry_block.child(self.render_call_tree_node(
                        snap,
                        reload_id,
                        Some("reload"),
                        &path_key,
                        0,
                        &mut ancestors,
                        p,
                        cx,
                    ));
                }

                entries_sec = entries_sec.child(entry_block);
            }

            content = content.child(entries_sec);
        }

        // 2. NAMESPACES expandable list
        let mut ns_sec = div().flex().flex_col().gap_0p5().child(
            div()
                .px_1p5()
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.sidebar_text_2)
                .child(format!("NAMESPACES ({})", snap.namespaces.len())),
        );

        for (ns_idx, (ns_name, ns)) in snap.namespaces.iter().enumerate() {
            let expanded = self.expanded_namespaces.contains(ns_name);
            let ns_toggle = ns_name.clone();
            let def_count = ns.defs.len();

            let mut ns_block = div().flex().flex_col().child(
                div()
                    .id(ElementId::Name(format!("cv-ns-{ns_idx}").into()))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_1()
                    .px_1p5()
                    .py_1()
                    .rounded_sm()
                    .cursor_pointer()
                    .hover(|s| s.bg(rgba(0xffffff0f)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_namespace(ns_toggle.clone(), cx);
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.sidebar_text_2)
                                    .child(if expanded { "▾" } else { "▸" }),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .font_family("Menlo")
                                    .text_color(p.sidebar_text)
                                    .truncate()
                                    .child(ns_name.clone()),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.sidebar_text_2)
                            .child(format!("{def_count}")),
                    ),
            );

            if expanded {
                let mut defs_col = div().flex().flex_col().pl_3().gap_0p5();
                for (d_idx, def) in ns.defs.values().enumerate() {
                    let is_open = self.open_panels.contains(&def.id);
                    let id_click = def.id.clone();
                    defs_col = defs_col.child(
                        div()
                            .id(ElementId::Name(format!("cv-def-{ns_idx}-{d_idx}").into()))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_1()
                            .px_1p5()
                            .py_0p5()
                            .rounded_sm()
                            .cursor_pointer()
                            .bg(if is_open {
                                p.sidebar_active
                            } else {
                                gpui_kit::transparent_black()
                            })
                            .hover(|s| s.bg(rgba(0xffffff12)))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.open_at(0, id_click.clone(), cx);
                            }))
                            .child(
                                div()
                                    .text_xs()
                                    .font_family("Menlo")
                                    .text_color(if is_open { p.accent } else { p.sidebar_text })
                                    .truncate()
                                    .child(def.name.clone()),
                            )
                            .when(!def.head.is_empty(), |el| {
                                el.child(
                                    div()
                                        .text_xs()
                                        .text_color(p.sidebar_text_2)
                                        .child(def.head.clone()),
                                )
                            }),
                    );
                }
                ns_block = ns_block.child(defs_col);
            }

            ns_sec = ns_sec.child(ns_block);
        }

        content = content.child(ns_sec);

        div()
            .w(px(248.0))
            .h_full()
            .bg(p.sidebar_bg)
            .border_r_1()
            .border_color(p.border)
            .flex()
            .flex_col()
            .child(
                div()
                    .px_3()
                    .py_2()
                    .border_b_1()
                    .border_color(p.border)
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.sidebar_text)
                            .truncate()
                            .child(snap.package.clone()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.sidebar_text_2)
                            .child(format!(
                                "{} ns · {} defs",
                                snap.namespaces.len(),
                                snap.total_defs()
                            )),
                    ),
            )
            .child(content)
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_call_tree_node(
        &self,
        snap: &CalcitSnapshot,
        def_id: &str,
        role_tag: Option<&str>,
        path_key: &str,
        depth: usize,
        ancestors: &mut HashSet<String>,
        p: &ViewerPalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let def = snap.lookup_def(def_id);
        let calls: Vec<String> = def.map(|d| d.calls.clone()).unwrap_or_default();
        let is_cycle = ancestors.contains(def_id);
        let has_children = !calls.is_empty() && !is_cycle && depth < 6;
        let expanded = has_children && self.expanded_tree_paths.contains(path_key);
        let is_open = self.open_panels.iter().any(|x| x == def_id);

        let short_name = def_id
            .split_once('/')
            .map(|(_, n)| n)
            .unwrap_or(def_id)
            .to_string();

        let toggle_key = path_key.to_string();
        let open_id = def_id.to_string();
        let indent = px((depth as f32) * 12.0);

        let mut node_el = div().flex().flex_col().child(
            div()
                .id(ElementId::Name(format!("cv-tree-{path_key}").into()))
                .pl(indent)
                .pr_1p5()
                .py_0p5()
                .rounded_sm()
                .flex()
                .flex_row()
                .items_center()
                .gap_1()
                .bg(if is_open {
                    p.sidebar_active
                } else {
                    gpui_kit::transparent_black()
                })
                .hover(|s| s.bg(rgba(0xffffff12)))
                .child(if has_children {
                    div()
                        .id(ElementId::Name(format!("cv-exp-{path_key}").into()))
                        .w(px(14.0))
                        .cursor_pointer()
                        .text_xs()
                        .text_color(p.sidebar_text_2)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.toggle_tree_path(toggle_key.clone(), cx);
                        }))
                        .child(if expanded { "▾" } else { "▸" })
                        .into_any_element()
                } else {
                    div()
                        .w(px(14.0))
                        .text_xs()
                        .text_color(p.sidebar_text_2.opacity(0.4))
                        .child("·")
                        .into_any_element()
                })
                .child(
                    div()
                        .id(ElementId::Name(format!("cv-open-{path_key}").into()))
                        .flex_1()
                        .min_w_0()
                        .cursor_pointer()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.open_at(0, open_id.clone(), cx);
                        }))
                        .when_some(role_tag, |el, tag| {
                            el.child(
                                div()
                                    .px_1()
                                    .rounded_sm()
                                    .bg(p.accent_soft)
                                    .text_xs()
                                    .text_color(p.accent)
                                    .child(tag.to_string()),
                            )
                        })
                        .child(
                            div()
                                .text_xs()
                                .font_family("Menlo")
                                .text_color(if is_open { p.accent } else { p.sidebar_text })
                                .truncate()
                                .child(short_name),
                        )
                        .when(is_cycle, |el| {
                            el.child(
                                div()
                                    .text_xs()
                                    .text_color(p.sidebar_text_2)
                                    .child("(cycle)"),
                            )
                        }),
                ),
        );

        if expanded {
            ancestors.insert(def_id.to_string());
            for child_id in &calls {
                let child_key = format!("{path_key}>{child_id}");
                node_el = node_el.child(self.render_call_tree_node(
                    snap,
                    child_id,
                    None,
                    &child_key,
                    depth + 1,
                    ancestors,
                    p,
                    cx,
                ));
            }
            ancestors.remove(def_id);
        }

        node_el.into_any_element()
    }

    fn render_panel(
        &self,
        snap: &CalcitSnapshot,
        idx: usize,
        def_id: &str,
        p: &ViewerPalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let is_folded = self.folded_panels.contains(def_id);
        let short_name = def_id
            .split_once('/')
            .map(|(_, n)| n)
            .unwrap_or(def_id)
            .to_string();

        if is_folded {
            let id_unfold = def_id.to_string();
            return div()
                .id(ElementId::Name(format!("cv-fold-strip-{idx}").into()))
                .w(px(36.0))
                .h_full()
                .flex_shrink_0()
                .rounded_md()
                .border_1()
                .border_color(p.border)
                .bg(p.surface)
                .cursor_pointer()
                .hover(|s| s.border_color(p.accent))
                .flex()
                .flex_col()
                .items_center()
                .py_3()
                .gap_2()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.toggle_fold(id_unfold.clone(), cx);
                }))
                .child(div().text_xs().text_color(p.text_3).child("⇥"))
                .child(
                    div()
                        .text_xs()
                        .font_family("Menlo")
                        .text_color(p.text_2)
                        .truncate()
                        .child(short_name),
                )
                .into_any_element();
        }

        let Some(def) = snap.lookup_def(def_id) else {
            return div()
                .w(px(380.0))
                .h_full()
                .flex_shrink_0()
                .p_4()
                .rounded_md()
                .border_1()
                .border_color(p.border)
                .bg(p.surface)
                .text_xs()
                .text_color(p.text_2)
                .child(format!("Definition `{def_id}` not found in snapshot."))
                .into_any_element();
        };

        let selected_path_in_panel = self
            .selected_node
            .as_ref()
            .filter(|(pi, _)| *pi == idx)
            .map(|(_, path)| path.clone());

        let fold_id = def.id.clone();
        let header = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_2()
            .px_3()
            .py_2()
            .border_b_1()
            .border_color(p.border)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .font_family("Menlo")
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.text_3)
                            .truncate()
                            .child(format!("{}/", def.ns)),
                    )
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.text)
                            .truncate()
                            .child(def.name.clone()),
                    )
                    .when(!def.head.is_empty(), |el| {
                        el.child(
                            div()
                                .ml_1()
                                .px_1p5()
                                .py_0p5()
                                .rounded_sm()
                                .bg(p.surface_2)
                                .text_xs()
                                .text_color(p.code_head)
                                .child(def.head.clone()),
                        )
                    })
                    .when_some(selected_path_in_panel.clone(), |el, path| {
                        let label = if path.is_empty() {
                            "root".to_string()
                        } else {
                            path
                        };
                        el.child(
                            div()
                                .ml_1()
                                .px_1p5()
                                .py_0p5()
                                .rounded_sm()
                                .bg(p.accent_soft)
                                .text_xs()
                                .text_color(p.accent)
                                .child(format!("@{label}")),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .id(ElementId::Name(format!("cv-pfold-{idx}").into()))
                            .px_1p5()
                            .py_0p5()
                            .rounded_sm()
                            .cursor_pointer()
                            .text_xs()
                            .text_color(p.text_3)
                            .hover(|s| s.text_color(p.text))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.toggle_fold(fold_id.clone(), cx);
                            }))
                            .child("⇤"),
                    )
                    .child(
                        div()
                            .id(ElementId::Name(format!("cv-pclose-{idx}").into()))
                            .px_1p5()
                            .py_0p5()
                            .rounded_sm()
                            .cursor_pointer()
                            .text_xs()
                            .text_color(p.text_3)
                            .hover(|s| s.text_color(p.text))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.close_from(idx, cx);
                            }))
                            .child("×"),
                    ),
            );

        let next_idx = idx + 1;
        let weak = cx.entity().downgrade();
        let weak_sel = weak.clone();
        let on_open_symbol: Rc<dyn Fn(String, &mut Window, &mut App)> =
            Rc::new(move |target_id, _, cx| {
                if let Some(entity) = weak.upgrade() {
                    entity.update(cx, |this, cx| {
                        this.open_at(next_idx, target_id, cx);
                    });
                }
            });
        let on_select_node: Rc<dyn Fn(String, &mut Window, &mut App)> =
            Rc::new(move |path, _, cx| {
                if let Some(entity) = weak_sel.upgrade() {
                    entity.update(cx, |this, cx| {
                        this.select_node(idx, path, cx);
                    });
                }
            });

        let code_ctx = CodeRenderCtx {
            snapshot: Some(snap),
            ns_name: &def.ns,
            self_id: &def.id,
            panel_idx: idx,
            selected_path: selected_path_in_panel.as_deref(),
            on_open: Some(on_open_symbol),
            on_select: Some(on_select_node),
            palette: p,
        };

        let mut body = div()
            .id(ElementId::Name(format!("cv-pbody-{idx}").into()))
            .flex_1()
            .overflow_y_scroll()
            .p_3()
            .flex()
            .flex_col()
            .gap_3();

        if !def.doc.is_empty() {
            body = body.child(
                div()
                    .px_2p5()
                    .py_2()
                    .rounded_sm()
                    .border_l_2()
                    .border_color(p.accent)
                    .bg(p.surface_2.opacity(0.6))
                    .text_xs()
                    .text_color(p.text_2)
                    .child(def.doc.clone()),
            );
        }

        // Main Cirru code block (authentic calcit-viewer layout)
        body = body.child(
            div()
                .font_family("Menlo")
                .child(render_cirru_expr(
                    &code_ctx,
                    &def.code,
                    "",
                    &mut 0,
                    ExprMode::Block,
                )),
        );

        // Calls / Used by reference chips
        if !def.calls.is_empty() {
            body = body.child(self.render_ref_section(
                "Calls",
                &def.calls,
                next_idx,
                format!("calls-{idx}"),
                p,
                cx,
            ));
        }
        if !def.callers.is_empty() {
            body = body.child(self.render_ref_section(
                "Used by",
                &def.callers,
                next_idx,
                format!("callers-{idx}"),
                p,
                cx,
            ));
        }

        div()
            .w(px(540.0))
            .min_w(px(460.0))
            .h_full()
            .flex_shrink_0()
            .rounded_md()
            .border_1()
            .border_color(p.border)
            .bg(p.surface)
            .flex()
            .flex_col()
            .child(header)
            .child(body)
            .into_any_element()
    }

    fn render_ref_section(
        &self,
        title: &str,
        ids: &[String],
        next_idx: usize,
        key_prefix: String,
        p: &ViewerPalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut chips = div().flex().flex_row().flex_wrap().gap_1p5();
        for (i, id) in ids.iter().enumerate() {
            let (ns, name) = id.split_once('/').unwrap_or(("", id.as_str()));
            let target = id.clone();
            chips = chips.child(
                div()
                    .id(ElementId::Name(format!("cv-ref-{key_prefix}-{i}").into()))
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .border_1()
                    .border_color(p.border)
                    .bg(p.surface_2.opacity(0.5))
                    .cursor_pointer()
                    .hover(|s| s.border_color(p.accent).bg(p.accent_soft))
                    .flex()
                    .flex_col()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.open_at(next_idx, target.clone(), cx);
                    }))
                    .child(
                        div()
                            .text_xs()
                            .font_family("Menlo")
                            .text_color(p.text_3)
                            .child(ns.to_string()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .font_family("Menlo")
                            .text_color(p.accent)
                            .child(name.to_string()),
                    ),
            );
        }

        div()
            .pt_2()
            .border_t_1()
            .border_color(p.border)
            .flex()
            .flex_col()
            .gap_1p5()
            .child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.text_2)
                    .child(format!("{title} ({})", ids.len())),
            )
            .child(chips)
            .into_any_element()
    }
}

impl Render for CalcitViewerView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = ViewerPalette::for_theme(cx.theme().is_dark());

        let Some(snap) = self.snapshot.clone() else {
            let selected_path = self
                .selected_node
                .as_ref()
                .filter(|(pi, _)| *pi == 0)
                .map(|(_, path)| path.clone());
            let weak_sel = cx.entity().downgrade();
            let on_select: Rc<dyn Fn(String, &mut Window, &mut App)> =
                Rc::new(move |path, _, cx| {
                    if let Some(entity) = weak_sel.upgrade() {
                        entity.update(cx, |this, cx| {
                            this.select_node(0, path, cx);
                        });
                    }
                });
            return render_plain_cirru(&self.last_source, selected_path.as_deref(), on_select, &p);
        };

        let sidebar = self.render_sidebar(&snap, &p, cx);

        // Breadcrumb bar of open panels
        let mut breadcrumbs = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_1()
            .px_3()
            .py_1p5()
            .border_b_1()
            .border_color(p.border)
            .bg(p.surface)
            .overflow_x_hidden();

        if self.open_panels.is_empty() {
            breadcrumbs = breadcrumbs.child(
                div()
                    .text_xs()
                    .text_color(p.text_3)
                    .child("Select an entry or definition on the left to inspect"),
            );
        } else {
            for (idx, id) in self.open_panels.iter().enumerate() {
                if idx > 0 {
                    breadcrumbs =
                        breadcrumbs.child(div().text_xs().text_color(p.text_3).child("›"));
                }
                let short = id.split_once('/').map(|(_, n)| n).unwrap_or(id).to_string();
                let is_last = idx + 1 == self.open_panels.len();
                breadcrumbs = breadcrumbs.child(
                    div()
                        .id(ElementId::Name(format!("cv-bc-{idx}").into()))
                        .px_1p5()
                        .py_0p5()
                        .rounded_sm()
                        .cursor_pointer()
                        .font_family("Menlo")
                        .text_xs()
                        .bg(if is_last {
                            p.accent_soft
                        } else {
                            gpui_kit::transparent_black()
                        })
                        .text_color(if is_last { p.accent } else { p.text_2 })
                        .hover(|s| s.text_color(p.text))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.close_from(idx + 1, cx);
                        }))
                        .child(short),
                );
            }
        }

        // Horizontal multi-panel stack
        let mut panels_row = div()
            .id("calcit-panels-scroll")
            .flex_1()
            .h_full()
            .overflow_x_scroll()
            .p_3()
            .flex()
            .flex_row()
            .gap_3();

        for (idx, id) in self.open_panels.iter().enumerate() {
            panels_row = panels_row.child(self.render_panel(&snap, idx, id, &p, cx));
        }

        div()
            .size_full()
            .flex()
            .flex_row()
            .bg(p.bg)
            .text_color(p.text)
            .child(sidebar)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .flex_col()
                    .child(breadcrumbs)
                    .child(panels_row),
            )
            .into_any_element()
    }
}

// =============================================================================
// Authentic `calcit-viewer` Cirru Code Layout (`app.comp.code.mjs`)
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExprMode {
    Inline,
    InlineBlock,
    Block,
}

struct CodeRenderCtx<'a> {
    snapshot: Option<&'a CalcitSnapshot>,
    ns_name: &'a str,
    self_id: &'a str,
    panel_idx: usize,
    selected_path: Option<&'a str>,
    on_open: Option<Rc<dyn Fn(String, &mut Window, &mut App)>>,
    on_select: Option<Rc<dyn Fn(String, &mut Window, &mut App)>>,
    palette: &'a ViewerPalette,
}

fn child_path(parent: &str, idx: usize) -> String {
    if parent.is_empty() {
        idx.to_string()
    } else {
        format!("{parent}.{idx}")
    }
}

fn many_expr(node: &Cirru, size: usize) -> bool {
    match node {
        Cirru::Leaf(_) => false,
        Cirru::List(xs) => {
            xs.len() > size || xs.iter().any(|y| matches!(y, Cirru::List(_)))
        }
    }
}

/// Exact port of `app.comp.code/child-modes` from `calcit-viewer`.
fn child_modes(items: &[Cirru]) -> Vec<ExprMode> {
    let mut modes = Vec::with_capacity(items.len());
    let mut prev = ExprMode::Inline;
    for child in items {
        let mode = match child {
            Cirru::Leaf(_) => ExprMode::Inline,
            Cirru::List(_) => {
                if many_expr(child, 6) {
                    ExprMode::Block
                } else if prev == ExprMode::Inline {
                    ExprMode::InlineBlock
                } else if prev == ExprMode::InlineBlock {
                    if many_expr(child, 2) {
                        ExprMode::Block
                    } else {
                        ExprMode::InlineBlock
                    }
                } else {
                    ExprMode::Block
                }
            }
        };
        modes.push(mode);
        prev = mode;
    }
    modes
}

fn leaf_color(leaf: &str, is_head: bool, is_linked: bool, p: &ViewerPalette) -> Hsla {
    if leaf.starts_with('|') || leaf.starts_with('"') {
        p.code_string
    } else if leaf.starts_with(':') {
        p.code_tag
    } else if matches!(leaf, "true" | "false" | "nil" | "&unit") {
        p.code_literal
    } else if leaf
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_digit())
        || (leaf.starts_with('-')
            && leaf
                .chars()
                .nth(1)
                .is_some_and(|c| c.is_ascii_digit()))
    {
        p.code_number
    } else if is_head {
        p.code_head
    } else if is_linked {
        p.accent
    } else {
        p.code_plain
    }
}

fn is_text_block(leaf: &str) -> bool {
    (leaf.starts_with('|') || leaf.starts_with('"'))
        && (leaf.contains('\n') || leaf.chars().count() > 48)
}

fn render_cirru_leaf(
    ctx: &CodeRenderCtx<'_>,
    leaf: &str,
    path: &str,
    is_head: bool,
    seq: &mut usize,
) -> AnyElement {
    let p = ctx.palette;
    let is_selected = ctx.selected_path == Some(path);
    *seq += 1;
    let el_id = ElementId::Name(format!("cv-leaf-{}-{}", ctx.panel_idx, *seq).into());

    if is_text_block(leaf) {
        let text = leaf.strip_prefix('|').unwrap_or(leaf);
        let lines = text.split('\n').count();
        let chars = text.chars().count();
        let meta = format!(
            "text · {} {} · {} chars",
            lines,
            if lines == 1 { "line" } else { "lines" },
            chars
        );
        let path_owned = path.to_string();
        let on_select = ctx.on_select.clone();
        return div()
            .id(el_id)
            .my_1()
            .pl_2p5()
            .pr_2()
            .py_1()
            .border_l_2()
            .border_color(if is_selected { p.accent } else { p.code_string })
            .bg(if is_selected {
                p.accent_soft
            } else {
                p.code_string.opacity(0.08)
            })
            .rounded_r_sm()
            .cursor_pointer()
            .flex()
            .flex_col()
            .gap_0p5()
            .on_click(move |_, window, cx| {
                cx.stop_propagation();
                if let Some(cb) = on_select.as_ref() {
                    cb(path_owned.clone(), window, cx);
                }
            })
            .child(div().text_xs().text_color(p.text_2).child(meta))
            .child(
                div()
                    .text_xs()
                    .font_family("Menlo")
                    .text_color(p.code_string)
                    .child(text.to_string()),
            )
            .into_any_element();
    }

    let target = ctx
        .snapshot
        .and_then(|s| s.resolve_symbol(ctx.ns_name, leaf))
        .filter(|id| id != ctx.self_id);
    let is_linked = target.is_some();
    let color = leaf_color(leaf, is_head, is_linked, p);
    let path_owned = path.to_string();
    let on_select = ctx.on_select.clone();
    let on_open = ctx.on_open.clone();

    let label_el = div()
        .border_b_1()
        .border_dashed()
        .border_color(if is_linked {
            p.accent.opacity(0.65)
        } else {
            gpui_kit::transparent_black()
        })
        .line_height(px(19.0))
        .child(leaf.to_string());

    div()
        .id(el_id)
        .px_1()
        .rounded_sm()
        .border_1()
        .border_color(if is_selected {
            p.accent
        } else {
            gpui_kit::transparent_black()
        })
        .text_xs()
        .text_color(color)
        .cursor_pointer()
        .when(is_selected, |el| el.bg(p.accent.opacity(0.24)))
        .when(!is_selected, |el| el.hover(|s| s.bg(p.surface_2)))
        .on_click(move |_, window, cx| {
            cx.stop_propagation();
            if let Some(cb) = on_select.as_ref() {
                cb(path_owned.clone(), window, cx);
            }
            if let (Some(target_id), Some(open_cb)) = (target.as_ref(), on_open.as_ref()) {
                open_cb(target_id.clone(), window, cx);
            }
        })
        .child(label_el)
        .into_any_element()
}

fn render_cirru_expr(
    ctx: &CodeRenderCtx<'_>,
    node: &Cirru,
    path: &str,
    seq: &mut usize,
    mode: ExprMode,
) -> AnyElement {
    let p = ctx.palette;
    match node {
        Cirru::Leaf(s) => render_cirru_leaf(ctx, s, path, false, seq),
        Cirru::List(items) => {
            let is_selected = ctx.selected_path == Some(path);
            *seq += 1;
            let el_id = ElementId::Name(format!("cv-expr-{}-{}", ctx.panel_idx, *seq).into());
            let path_owned = path.to_string();
            let on_select = ctx.on_select.clone();

            if items.is_empty() {
                // `style-expr-void`
                return div()
                    .id(el_id)
                    .w(px(18.0))
                    .h(px(16.0))
                    .mx_1()
                    .mt(px(3.0))
                    .cursor_pointer()
                    .border_b_1()
                    .border_color(if is_selected { p.accent } else { p.code_guide })
                    .when(is_selected, |el| el.bg(p.accent_soft))
                    .rounded_md()
                    .on_click(move |_, window, cx| {
                        cx.stop_propagation();
                        if let Some(cb) = on_select.as_ref() {
                            cb(path_owned.clone(), window, cx);
                        }
                    })
                    .into_any_element();
            }

            let modes = child_modes(items);
            let is_simple = mode != ExprMode::Block;

            if is_simple {
                // `style-simple`: inline-block with subtle bottom guide border & 6px radius
                let mut row = div()
                    .id(el_id)
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .px_1p5()
                    .ml_1p5()
                    .mr_0p5()
                    .mb_0p5()
                    .min_w(px(28.0))
                    .cursor_pointer()
                    .border_b_1()
                    .border_color(if is_selected { p.accent } else { p.code_guide })
                    .when(is_selected, |el| el.bg(p.accent_soft))
                    .rounded_md()
                    .on_click(move |_, window, cx| {
                        cx.stop_propagation();
                        if let Some(cb) = on_select.as_ref() {
                            cb(path_owned.clone(), window, cx);
                        }
                    });
                for (i, child) in items.iter().enumerate() {
                    let cp = child_path(path, i);
                    let el = match child {
                        Cirru::Leaf(s) => render_cirru_leaf(ctx, s, &cp, i == 0, seq),
                        Cirru::List(_) => render_cirru_expr(ctx, child, &cp, seq, modes[i]),
                    };
                    row = row.child(el);
                }
                return row.into_any_element();
            }

            // `style-expr` (Block): left 1px guide border, 8px radius, pl 10px, ml 8px
            let mut container = div()
                .id(el_id)
                .flex()
                .flex_col()
                .min_h(px(22.0))
                .ml_2()
                .mb_0p5()
                .pl_2p5()
                .cursor_pointer()
                .border_l_1()
                .border_color(if is_selected { p.accent } else { p.code_guide })
                .when(is_selected, |el| el.bg(p.accent_soft))
                .rounded_lg()
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    if let Some(cb) = on_select.as_ref() {
                        cb(path_owned.clone(), window, cx);
                    }
                });

            let mut current_row: Option<Div> = None;

            for (i, child) in items.iter().enumerate() {
                let cp = child_path(path, i);
                let child_mode = modes[i];
                let is_text_blk = matches!(child, Cirru::Leaf(s) if is_text_block(s));

                if child_mode == ExprMode::Block || is_text_blk {
                    if let Some(row) = current_row.take() {
                        container = container.child(row);
                    }
                    let el = match child {
                        Cirru::Leaf(s) => render_cirru_leaf(ctx, s, &cp, i == 0, seq),
                        Cirru::List(_) => render_cirru_expr(ctx, child, &cp, seq, ExprMode::Block),
                    };
                    container = container.child(el);
                } else {
                    let el = match child {
                        Cirru::Leaf(s) => render_cirru_leaf(ctx, s, &cp, i == 0, seq),
                        Cirru::List(_) => render_cirru_expr(ctx, child, &cp, seq, child_mode),
                    };
                    let row = current_row.take().unwrap_or_else(|| {
                        div().flex().flex_row().flex_wrap().items_start()
                    });
                    current_row = Some(row.child(el));
                }
            }

            if let Some(row) = current_row.take() {
                container = container.child(row);
            }

            container.into_any_element()
        }
    }
}

fn render_plain_cirru(
    source: &str,
    selected_path: Option<&str>,
    on_select: Rc<dyn Fn(String, &mut Window, &mut App)>,
    p: &ViewerPalette,
) -> AnyElement {
    if source.trim().is_empty() {
        return div()
            .p_6()
            .text_sm()
            .text_color(p.text_2)
            .child("Empty Cirru buffer.")
            .into_any_element();
    }
    match cirru_parser::parse(source) {
        Ok(nodes) => {
            let ctx = CodeRenderCtx {
                snapshot: None,
                ns_name: "",
                self_id: "",
                panel_idx: 0,
                selected_path,
                on_open: None,
                on_select: Some(on_select),
                palette: p,
            };
            let mut seq = 0;
            let mut root = div()
                .id("plain-cirru-scroll")
                .size_full()
                .overflow_y_scroll()
                .p_4()
                .bg(p.bg)
                .font_family("Menlo")
                .flex()
                .flex_col()
                .gap_2();
            for (idx, node) in nodes.iter().enumerate() {
                let path = idx.to_string();
                root = root.child(render_cirru_expr(&ctx, node, &path, &mut seq, ExprMode::Block));
            }
            root.into_any_element()
        }
        Err(err) => div()
            .p_4()
            .bg(p.bg)
            .size_full()
            .child(
                div()
                    .p_3()
                    .rounded_md()
                    .border_1()
                    .border_color(rgb(0xff6b6b))
                    .text_xs()
                    .font_family("Menlo")
                    .text_color(p.text)
                    .child(err.format_detailed(Some(source))),
            )
            .into_any_element(),
    }
}

fn lookup_cirru_path<'a>(root: &'a Cirru, dot_path: &str) -> Option<&'a Cirru> {
    if dot_path.is_empty() {
        return Some(root);
    }
    let mut cur = root;
    for seg in dot_path.split('.') {
        let idx: usize = seg.parse().ok()?;
        match cur {
            Cirru::List(xs) => cur = xs.get(idx)?,
            Cirru::Leaf(_) => return None,
        }
    }
    Some(cur)
}

fn format_cirru_inline_inner(node: &Cirru, out: &mut String, max_len: usize) {
    if out.len() >= max_len {
        return;
    }
    match node {
        Cirru::Leaf(s) => out.push_str(s.as_ref()),
        Cirru::List(xs) => {
            out.push('(');
            for (i, child) in xs.iter().enumerate() {
                if i > 0 {
                    out.push(' ');
                }
                format_cirru_inline_inner(child, out, max_len);
                if out.len() >= max_len {
                    break;
                }
            }
            out.push(')');
        }
    }
}

fn format_cirru_inline_preview(node: &Cirru, max_len: usize) -> String {
    let mut out = String::new();
    format_cirru_inline_inner(node, &mut out, max_len);
    if out.len() > max_len {
        let truncated: String = out.chars().take(max_len.saturating_sub(1)).collect();
        format!("{truncated}…")
    } else {
        out
    }
}

#[allow(dead_code)]
fn _unused_def(_: &SnapshotDef) {}
