use std::fs;
use std::path::Path;

use cosmic_text::{
    Attrs, Buffer, Color as TextColor, Family, FontSystem, Metrics, Shaping, SwashCache, Weight,
    Wrap,
};
use tiny_skia::{
    Color, FillRule, Paint, PathBuilder, Pixmap, PixmapPaint, Rect, Stroke, Transform,
};

use crate::candidate::{ActionKind, Candidate, Payload};
use crate::jev_client::JevClient;
use crate::model::{InternAction, InternModel};
use crate::ranker::{RankedHit, Ranker};
use crate::scope::SearchScope;
use crate::ui::icons::{file_icon_name, IconCache};

pub const PANEL_WIDTH: f32 = 680.0;
pub const HEADER_HEIGHT: f32 = 72.0;
pub const SCOPE_HEIGHT: f32 = 40.0;
pub const ROW_HEIGHT: f32 = 56.0;
pub const FOOTER_HEIGHT: f32 = 40.0;
pub const MAX_ROWS: usize = 7;
pub const EMPTY_HEIGHT: f32 = 96.0;
pub const FEEDBACK_HEIGHT: f32 = 32.0;
pub const SETTINGS_BODY_HEIGHT: f32 = 388.0;
pub const PREVIEW_BODY_HEIGHT: f32 = 392.0;
pub const CORNER_RADIUS: f32 = 18.0;

pub const EXAMPLES: [&str; 3] = [
    "the pdf I just downloaded",
    "links I visited today",
    "15% of 240",
];

// Intern Theme colors (matching Sources/InternView.swift)
pub mod theme {
    use tiny_skia::Color;

    use crate::candidate::ActionKind;

    pub fn rgba(r: f32, g: f32, b: f32, a: f32) -> Color {
        Color::from_rgba(r, g, b, a).unwrap()
    }

    pub fn bg() -> Color {
        rgba(0.07, 0.075, 0.09, 0.93)
    }
    pub fn surface() -> Color {
        rgba(1.0, 1.0, 1.0, 0.08)
    }
    pub fn surface_hover() -> Color {
        rgba(1.0, 1.0, 1.0, 0.045)
    }
    pub fn border() -> Color {
        rgba(1.0, 1.0, 1.0, 0.11)
    }
    pub fn text() -> Color {
        rgba(0.94, 0.945, 0.96, 1.0)
    }
    pub fn dim() -> Color {
        rgba(0.56, 0.58, 0.64, 1.0)
    }
    pub fn faint() -> Color {
        rgba(0.38, 0.40, 0.46, 1.0)
    }
    pub fn accent() -> Color {
        rgba(0.42, 0.78, 1.0, 1.0)
    }
    pub fn ready() -> Color {
        rgba(0.45, 0.92, 0.58, 1.0)
    }
    pub fn warn() -> Color {
        rgba(1.0, 0.72, 0.36, 1.0)
    }
    pub fn danger() -> Color {
        rgba(1.0, 0.46, 0.46, 1.0)
    }
    pub fn kind_tint(kind: ActionKind) -> Color {
        match kind {
            ActionKind::Calculate => rgba(0.95, 0.55, 0.25, 1.0),
            ActionKind::WebSearch => rgba(0.30, 0.55, 0.95, 1.0),
            ActionKind::OpenUrl => rgba(0.25, 0.62, 0.85, 1.0),
            ActionKind::SystemToggle => rgba(0.50, 0.52, 0.60, 1.0),
            ActionKind::RunShortcut => rgba(0.62, 0.40, 0.95, 1.0),
            _ => faint(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bounds {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Bounds {
    pub fn contains(self, px: f32, py: f32) -> bool {
        px >= self.x && px <= self.x + self.w && py >= self.y && py <= self.y + self.h
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum HitTarget {
    Scope(SearchScope),
    ToggleActions,
    OpenSettingsLink,
    Row(usize),
    MemberCheck(usize),
    ExampleChip(String),
    ActionRow(InternAction),
    ConfirmCancel,
    ConfirmEmptyTrash,
    WorkspaceCancel,
    WorkspaceSave,
    SettingsSaveKey,
    SettingsToggleDeepSearch,
    SettingsToggleBrowserHistory,
    SettingsToggleLocalOnly,
    SettingsDebounceDown,
    SettingsDebounceUp,
    SettingsRecordHotkey,
    SettingsApplyHotkey,
    SettingsClearHistory,
    SettingsClose,
    PreviewClose,
    FooterStats,
}

#[derive(Debug, Clone)]
pub struct HitRegion {
    pub bounds: Bounds,
    pub target: HitTarget,
}

pub fn panel_height(model: &InternModel) -> f32 {
    let has_feedback =
        model.last_error.is_some() || model.status.is_some() || model.is_executing;
    let feedback = if has_feedback && !model.settings_visible && model.preview_path.is_none() {
        FEEDBACK_HEIGHT
    } else {
        0.0
    };
    let body = if model.settings_visible {
        SETTINGS_BODY_HEIGHT
    } else if model.preview_path.is_some() {
        PREVIEW_BODY_HEIGHT
    } else if model.confirmation.is_some() || model.saving_workspace {
        ROW_HEIGHT * 3.0 + 12.0
    } else if model.actions_visible {
        ROW_HEIGHT * 6.0 + 12.0
    } else if model.hits.is_empty() {
        EMPTY_HEIGHT
    } else {
        ROW_HEIGHT * (model.hits.len().clamp(1, MAX_ROWS) as f32) + 12.0
    };
    HEADER_HEIGHT + SCOPE_HEIGHT + feedback + body + FOOTER_HEIGHT
}

pub struct Renderer {
    font_system: FontSystem,
    swash_cache: SwashCache,
    icons: IconCache,
    cached_preview: Option<(std::path::PathBuf, PreviewContent)>,
}

enum PreviewContent {
    Image(Pixmap),
    Text(Vec<String>),
    Metadata(Vec<(String, String)>),
}

impl Renderer {
    pub fn new() -> Self {
        Self {
            font_system: FontSystem::new(),
            swash_cache: SwashCache::new(),
            icons: IconCache::new(),
            cached_preview: None,
        }
    }

    pub fn render(
        &mut self,
        model: &InternModel,
        logical_w: f32,
        logical_h: f32,
        scale: f32,
        scroll_offset: f32,
        hover_pos: Option<(f32, f32)>,
        caret_visible: bool,
    ) -> (Pixmap, Vec<HitRegion>) {
        let phys_w = (logical_w * scale).round().max(1.0) as u32;
        let phys_h = (logical_h * scale).round().max(1.0) as u32;
        let mut pixmap = Pixmap::new(phys_w, phys_h).expect("valid pixmap");
        let mut regions = Vec::new();

        // Background rounded HUD panel
        fill_rounded_rect(
            &mut pixmap,
            0.5,
            0.5,
            logical_w - 1.0,
            logical_h - 1.0,
            CORNER_RADIUS,
            theme::bg(),
            scale,
        );
        stroke_rounded_rect(
            &mut pixmap,
            0.5,
            0.5,
            logical_w - 1.0,
            logical_h - 1.0,
            CORNER_RADIUS,
            1.0,
            theme::border(),
            scale,
        );

        let mut y = 0.0;
        self.draw_header(&mut pixmap, model, logical_w, scale, caret_visible);
        y += HEADER_HEIGHT;

        self.draw_scope_bar(&mut pixmap, model, y, logical_w, scale, hover_pos, &mut regions);
        y += SCOPE_HEIGHT;

        let has_feedback = !model.settings_visible
            && model.preview_path.is_none()
            && (model.last_error.is_some() || model.status.is_some() || model.is_executing);
        if has_feedback {
            self.draw_feedback(&mut pixmap, model, y, logical_w, scale, &mut regions);
            y += FEEDBACK_HEIGHT;
        }

        // Top divider
        fill_rect(&mut pixmap, 1.0, y, logical_w - 2.0, 1.0, theme::border(), scale);

        let body_h = (logical_h - y - FOOTER_HEIGHT).max(0.0);
        if model.settings_visible {
            self.draw_settings(
                &mut pixmap,
                model,
                y,
                logical_w,
                body_h,
                scale,
                hover_pos,
                caret_visible,
                &mut regions,
            );
        } else if let Some(ref path) = model.preview_path {
            self.draw_preview(
                &mut pixmap,
                path,
                y,
                logical_w,
                body_h,
                scale,
                scroll_offset,
                hover_pos,
                &mut regions,
            );
        } else if let Some(ref conf) = model.confirmation {
            self.draw_confirmation(&mut pixmap, conf, y, logical_w, scale, hover_pos, &mut regions);
        } else if model.saving_workspace {
            self.draw_workspace_editor(
                &mut pixmap,
                model,
                y,
                logical_w,
                scale,
                hover_pos,
                caret_visible,
                &mut regions,
            );
        } else if model.actions_visible {
            self.draw_actions(&mut pixmap, model, y, logical_w, body_h, scale, hover_pos, &mut regions);
        } else if model.is_empty_query() && model.hits.is_empty() {
            self.draw_empty_hint(&mut pixmap, model, y, logical_w, body_h, scale, hover_pos, &mut regions);
        } else if model.hits.is_empty() {
            self.draw_no_results(&mut pixmap, model, y, logical_w, body_h, scale);
        } else {
            self.draw_hits(
                &mut pixmap,
                model,
                y,
                logical_w,
                body_h,
                scale,
                scroll_offset,
                hover_pos,
                &mut regions,
            );
        }

        let footer_y = logical_h - FOOTER_HEIGHT;
        fill_rect(
            &mut pixmap,
            1.0,
            footer_y,
            logical_w - 2.0,
            1.0,
            theme::border(),
            scale,
        );
        self.draw_footer(&mut pixmap, model, footer_y, logical_w, scale, hover_pos, &mut regions);

        (pixmap, regions)
    }

    fn draw_header(
        &mut self,
        pixmap: &mut Pixmap,
        model: &InternModel,
        w: f32,
        scale: f32,
        caret_visible: bool,
    ) {
        let bolt_color = if model.is_ready() {
            theme::ready()
        } else {
            theme::faint()
        };
        draw_bolt(pixmap, 24.0, 24.0, 22.0, bolt_color, scale);

        let text_x = 58.0;
        let max_text_w = w - 120.0;
        if model.query.is_empty() {
            self.draw_text(
                pixmap,
                "Say what you mean…",
                text_x,
                21.0,
                max_text_w,
                23.0,
                Weight::NORMAL,
                Family::SansSerif,
                theme::faint(),
                scale,
            );
            if caret_visible && !model.saving_workspace && !model.settings_visible && model.confirmation.is_none() {
                fill_rect(pixmap, text_x, 22.0, 2.0, 27.0, theme::accent(), scale);
            }
        } else {
            let tw = self.draw_text(
                pixmap,
                &model.query,
                text_x,
                21.0,
                max_text_w,
                23.0,
                Weight::NORMAL,
                Family::SansSerif,
                theme::text(),
                scale,
            );
            if caret_visible && !model.saving_workspace && !model.settings_visible && model.confirmation.is_none() {
                let cx = (text_x + tw + 1.0).min(text_x + max_text_w);
                fill_rect(pixmap, cx, 22.0, 2.0, 27.0, theme::accent(), scale);
            }
        }

        // Right-side status badges & activity dot
        let mut right_x = w - 24.0;
        if model.in_flight > 0 || model.is_indexing || model.is_executing {
            fill_circle(pixmap, right_x - 3.0, HEADER_HEIGHT / 2.0, 3.5, theme::accent(), scale);
            right_x -= 18.0;
        }
        if model.last_error.is_some() {
            self.draw_text(
                pixmap,
                "!",
                right_x - 14.0,
                24.0,
                16.0,
                16.0,
                Weight::BOLD,
                Family::SansSerif,
                theme::warn(),
                scale,
            );
        } else if model.status.is_some() {
            self.draw_text(
                pixmap,
                "✓",
                right_x - 14.0,
                24.0,
                16.0,
                16.0,
                Weight::BOLD,
                Family::SansSerif,
                theme::ready(),
                scale,
            );
        } else if model.is_local_only() {
            fill_rounded_rect(
                pixmap,
                right_x - 46.0,
                25.0,
                46.0,
                22.0,
                6.0,
                theme::surface(),
                scale,
            );
            self.draw_text(
                pixmap,
                "Local",
                right_x - 38.0,
                28.5,
                40.0,
                11.0,
                Weight::MEDIUM,
                Family::SansSerif,
                theme::dim(),
                scale,
            );
        }
    }

    fn draw_scope_bar(
        &mut self,
        pixmap: &mut Pixmap,
        model: &InternModel,
        y: f32,
        w: f32,
        scale: f32,
        hover_pos: Option<(f32, f32)>,
        regions: &mut Vec<HitRegion>,
    ) {
        let mut x = 18.0;
        let disabled = model.saving_workspace || model.confirmation.is_some() || model.settings_visible;
        for scope in SearchScope::ALL {
            let label = scope.label();
            let text_w = self.measure_text(label, 12.0, Weight::MEDIUM, Family::SansSerif);
            let pill_w = text_w + 20.0;
            let pill_h = 26.0;
            let pill_y = y + 3.0;
            let bounds = Bounds {
                x,
                y: pill_y,
                w: pill_w,
                h: pill_h,
            };
            let active = model.scope == scope;
            let hovered = hover_pos.is_some_and(|(hx, hy)| bounds.contains(hx, hy));
            if active {
                fill_rounded_rect(pixmap, x, pill_y, pill_w, pill_h, 6.0, theme::surface(), scale);
            } else if hovered && !disabled {
                fill_rounded_rect(
                    pixmap,
                    x,
                    pill_y,
                    pill_w,
                    pill_h,
                    6.0,
                    theme::surface_hover(),
                    scale,
                );
            }
            self.draw_text(
                pixmap,
                label,
                x + 10.0,
                pill_y + 5.0,
                text_w + 4.0,
                12.0,
                Weight::MEDIUM,
                Family::SansSerif,
                if active { theme::text() } else { theme::dim() },
                scale,
            );
            if !disabled {
                regions.push(HitRegion {
                    bounds,
                    target: HitTarget::Scope(scope),
                });
            }
            x += pill_w + 4.0;
        }

        // Right-side "Actions Ctrl+K" or "Settings" button
        if !disabled && model.top_hit().is_some() {
            let label_w = 104.0;
            let bx = w - 18.0 - label_w;
            let by = y + 4.0;
            let bounds = Bounds {
                x: bx,
                y: by,
                w: label_w,
                h: 24.0,
            };
            if hover_pos.is_some_and(|(hx, hy)| bounds.contains(hx, hy)) {
                fill_rounded_rect(pixmap, bx, by, label_w, 24.0, 6.0, theme::surface_hover(), scale);
            }
            self.draw_text(
                pixmap,
                "Actions",
                bx + 8.0,
                by + 5.0,
                52.0,
                11.5,
                Weight::MEDIUM,
                Family::SansSerif,
                theme::dim(),
                scale,
            );
            self.draw_text(
                pixmap,
                "Ctrl+K",
                bx + 58.0,
                by + 5.0,
                44.0,
                11.5,
                Weight::MEDIUM,
                Family::SansSerif,
                theme::faint(),
                scale,
            );
            regions.push(HitRegion {
                bounds,
                target: HitTarget::ToggleActions,
            });
        }
    }

    fn draw_feedback(
        &mut self,
        pixmap: &mut Pixmap,
        model: &InternModel,
        y: f32,
        w: f32,
        scale: f32,
        regions: &mut Vec<HitRegion>,
    ) {
        let message = if model.is_executing {
            "Running action…".to_string()
        } else if let Some(ref err) = model.last_error {
            err.clone()
        } else {
            model.status.clone().unwrap_or_default()
        };
        let color = if model.last_error.is_some() && !model.is_executing {
            theme::warn()
        } else {
            theme::dim()
        };
        let icon = if model.is_executing {
            "…"
        } else if model.last_error.is_some() {
            "⚠"
        } else {
            "ⓘ"
        };
        self.draw_text(
            pixmap,
            icon,
            22.0,
            y + 7.0,
            16.0,
            12.0,
            Weight::MEDIUM,
            Family::SansSerif,
            color,
            scale,
        );
        self.draw_text(
            pixmap,
            &message,
            40.0,
            y + 7.0,
            w - 130.0,
            12.0,
            Weight::NORMAL,
            Family::SansSerif,
            color,
            scale,
        );
        if !model.is_executing && model.needs_api_key() {
            let btn_w = 88.0;
            let bx = w - 22.0 - btn_w;
            let by = y + 4.0;
            fill_rounded_rect(pixmap, bx, by, btn_w, 22.0, 5.0, theme::surface(), scale);
            self.draw_text(
                pixmap,
                "Open Settings",
                bx + 7.0,
                by + 4.0,
                btn_w - 10.0,
                11.0,
                Weight::MEDIUM,
                Family::SansSerif,
                theme::accent(),
                scale,
            );
            regions.push(HitRegion {
                bounds: Bounds {
                    x: bx,
                    y: by,
                    w: btn_w,
                    h: 22.0,
                },
                target: HitTarget::OpenSettingsLink,
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_hits(
        &mut self,
        pixmap: &mut Pixmap,
        model: &InternModel,
        top_y: f32,
        w: f32,
        body_h: f32,
        scale: f32,
        scroll_offset: f32,
        hover_pos: Option<(f32, f32)>,
        regions: &mut Vec<HitRegion>,
    ) {
        let has_editable_group = model.has_editable_group();
        let pad_x = 8.0;
        let pad_y = 6.0;
        let visible_start = top_y;
        let visible_end = top_y + body_h;

        for (index, hit) in model.hits.iter().enumerate() {
            let row_y = top_y + pad_y + (index as f32) * ROW_HEIGHT - scroll_offset;
            if row_y + ROW_HEIGHT < visible_start + 1.0 || row_y > visible_end - 1.0 {
                continue;
            }
            let selected = index == model.selection;
            let ready = model.is_ready() && index == 0;
            let stale = !model.judgment_is_fresh && hit.jev_probability.is_some();
            let pinned = model.library.is_pinned(&hit.candidate);

            let mut row_x = pad_x;
            if has_editable_group && hit.candidate.is_openable() {
                let cb_bounds = Bounds {
                    x: row_x,
                    y: row_y,
                    w: 30.0,
                    h: ROW_HEIGHT,
                };
                let cx = row_x + 15.0;
                let cy = row_y + ROW_HEIGHT / 2.0;
                if hit.in_set {
                    fill_circle(pixmap, cx, cy, 8.5, theme::accent(), scale);
                    self.draw_text(
                        pixmap,
                        "✓",
                        cx - 4.5,
                        cy - 7.5,
                        12.0,
                        11.5,
                        Weight::BOLD,
                        Family::SansSerif,
                        theme::bg(),
                        scale,
                    );
                } else {
                    stroke_circle(pixmap, cx, cy, 8.0, 1.5, theme::faint(), scale);
                }
                regions.push(HitRegion {
                    bounds: cb_bounds,
                    target: HitTarget::MemberCheck(index),
                });
                row_x += 30.0;
            }

            let row_w = w - row_x - pad_x;
            let row_bounds = Bounds {
                x: row_x,
                y: row_y + 2.0,
                w: row_w,
                h: ROW_HEIGHT - 4.0,
            };
            let hovered = hover_pos.is_some_and(|(hx, hy)| row_bounds.contains(hx, hy));
            if selected {
                fill_rounded_rect(
                    pixmap,
                    row_bounds.x,
                    row_bounds.y,
                    row_bounds.w,
                    row_bounds.h,
                    10.0,
                    theme::surface(),
                    scale,
                );
            } else if hovered {
                fill_rounded_rect(
                    pixmap,
                    row_bounds.x,
                    row_bounds.y,
                    row_bounds.w,
                    row_bounds.h,
                    10.0,
                    theme::surface_hover(),
                    scale,
                );
            }

            // Icon (32x32)
            let icon_x = row_bounds.x + 12.0;
            let icon_y = row_y + (ROW_HEIGHT - 32.0) / 2.0;
            self.draw_candidate_icon(pixmap, &hit.candidate, icon_x, icon_y, scale);

            // Right-side indicators: ready badge, confidence bar + %, pin
            let mut right_edge = row_bounds.x + row_bounds.w - 12.0;
            if ready {
                let bw = 24.0;
                let bh = 22.0;
                let bx = right_edge - bw;
                let by = row_y + (ROW_HEIGHT - bh) / 2.0;
                fill_rounded_rect(
                    pixmap,
                    bx,
                    by,
                    bw,
                    bh,
                    6.0,
                    theme::rgba(0.45, 0.92, 0.58, 0.18),
                    scale,
                );
                self.draw_text(
                    pixmap,
                    "↵",
                    bx + 7.0,
                    by + 3.0,
                    16.0,
                    12.5,
                    Weight::BOLD,
                    Family::SansSerif,
                    theme::ready(),
                    scale,
                );
                right_edge = bx - 10.0;
            }

            if let Some(prob) = hit.jev_probability {
                let clamped = prob.clamp(0.0, 1.0);
                let pct = (clamped * 100.0).round() as i32;
                let alpha = if stale { 0.45 } else { 1.0 };
                let pct_w = 36.0;
                let pct_x = right_edge - pct_w;
                let pct_color = if selected {
                    with_alpha(theme::text(), alpha)
                } else {
                    with_alpha(theme::faint(), alpha)
                };
                self.draw_text(
                    pixmap,
                    &format!("{pct:>3}%"),
                    pct_x,
                    row_y + 20.0,
                    pct_w,
                    12.0,
                    Weight::MEDIUM,
                    Family::Monospace,
                    pct_color,
                    scale,
                );
                let bar_w = 40.0;
                let bar_x = pct_x - 8.0 - bar_w;
                let bar_y = row_y + ROW_HEIGHT / 2.0 - 1.5;
                fill_rounded_rect(
                    pixmap,
                    bar_x,
                    bar_y,
                    bar_w,
                    3.0,
                    1.5,
                    with_alpha(theme::faint(), 0.35 * alpha),
                    scale,
                );
                let fill_w = (bar_w * clamped as f32).max(2.0);
                let bar_color = if selected {
                    with_alpha(theme::accent(), alpha)
                } else {
                    with_alpha(theme::faint(), alpha)
                };
                fill_rounded_rect(pixmap, bar_x, bar_y, fill_w, 3.0, 1.5, bar_color, scale);
                right_edge = bar_x - 10.0;
            }

            if pinned {
                self.draw_text(
                    pixmap,
                    "★",
                    right_edge - 14.0,
                    row_y + 20.0,
                    14.0,
                    12.0,
                    Weight::NORMAL,
                    Family::SansSerif,
                    with_alpha(theme::accent(), 0.8),
                    scale,
                );
                right_edge -= 20.0;
            }

            // Title & subtitle
            let text_x = icon_x + 46.0;
            let text_max_w = (right_edge - text_x - 8.0).max(60.0);
            self.draw_text(
                pixmap,
                &hit.candidate.title,
                text_x,
                row_y + 10.0,
                text_max_w,
                15.0,
                Weight::MEDIUM,
                Family::SansSerif,
                theme::text(),
                scale,
            );
            self.draw_text(
                pixmap,
                &hit.candidate.subtitle,
                text_x,
                row_y + 30.0,
                text_max_w,
                12.0,
                Weight::NORMAL,
                Family::SansSerif,
                theme::dim(),
                scale,
            );

            regions.push(HitRegion {
                bounds: row_bounds,
                target: HitTarget::Row(index),
            });
        }
    }

    fn draw_candidate_icon(
        &mut self,
        pixmap: &mut Pixmap,
        candidate: &Candidate,
        x: f32,
        y: f32,
        scale: f32,
    ) {
        let icon_px = (32.0 * scale).round().max(1.0) as u32;
        match &candidate.payload {
            Payload::App { .. } => {
                if let Some(ref icon_name) = candidate.icon {
                    if let Some(icon_pm) = self.icons.get(icon_name, icon_px) {
                        draw_pixmap_at(pixmap, icon_pm, x, y, 32.0, 32.0, scale);
                        return;
                    }
                }
            }
            Payload::File { path } => {
                let icon_name = file_icon_name(path);
                if let Some(icon_pm) = self.icons.get(icon_name, icon_px) {
                    draw_pixmap_at(pixmap, icon_pm, x, y, 32.0, 32.0, scale);
                    return;
                }
            }
            Payload::Group { members } => {
                fill_rounded_rect(
                    pixmap,
                    x,
                    y,
                    32.0,
                    32.0,
                    8.0,
                    theme::kind_tint(candidate.kind),
                    scale,
                );
                self.draw_text(
                    pixmap,
                    "⧉",
                    x + 9.0,
                    y + 7.0,
                    18.0,
                    15.0,
                    Weight::BOLD,
                    Family::SansSerif,
                    theme::text(),
                    scale,
                );
                let badge_text = format!("{}", members.len());
                let bw = if members.len() >= 10 { 20.0 } else { 15.0 };
                fill_rounded_rect(pixmap, x + 22.0, y - 3.0, bw, 14.0, 7.0, theme::accent(), scale);
                self.draw_text(
                    pixmap,
                    &badge_text,
                    x + 26.0,
                    y - 2.0,
                    bw,
                    9.5,
                    Weight::BOLD,
                    Family::SansSerif,
                    theme::bg(),
                    scale,
                );
                return;
            }
            _ => {}
        }

        // Tinted glyph fallback for synthetic items & missing icons
        fill_rounded_rect(
            pixmap,
            x,
            y,
            32.0,
            32.0,
            8.0,
            theme::kind_tint(candidate.kind),
            scale,
        );
        let glyph = match candidate.kind {
            ActionKind::OpenApp => "⌘",
            ActionKind::OpenFile => "▤",
            ActionKind::OpenUrl => "↗",
            ActionKind::WebSearch => "◎",
            ActionKind::Calculate => "=",
            ActionKind::SystemToggle => "⚙",
            ActionKind::RunShortcut => "▸",
            ActionKind::Unclear => "?",
        };
        self.draw_text(
            pixmap,
            glyph,
            x + 9.5,
            y + 7.0,
            18.0,
            15.0,
            Weight::BOLD,
            Family::SansSerif,
            theme::text(),
            scale,
        );
    }

    fn draw_empty_hint(
        &mut self,
        pixmap: &mut Pixmap,
        model: &InternModel,
        top_y: f32,
        w: f32,
        body_h: f32,
        scale: f32,
        hover_pos: Option<(f32, f32)>,
        regions: &mut Vec<HitRegion>,
    ) {
        if model.scope == SearchScope::Workspaces {
            let msg = "Save a group from Actions to reopen it by name.";
            let tw = self.measure_text(msg, 13.0, Weight::NORMAL, Family::SansSerif);
            self.draw_text(
                pixmap,
                msg,
                (w - tw) / 2.0,
                top_y + body_h / 2.0 - 8.0,
                tw + 8.0,
                13.0,
                Weight::NORMAL,
                Family::SansSerif,
                theme::dim(),
                scale,
            );
            return;
        }
        let mut widths = Vec::new();
        for ex in EXAMPLES {
            widths.push(self.measure_text(ex, 11.5, Weight::MEDIUM, Family::SansSerif) + 22.0);
        }
        let total_w: f32 = widths.iter().sum::<f32>() + 8.0 * (EXAMPLES.len() - 1) as f32;
        let mut x = (w - total_w) / 2.0;
        let cy = top_y + (body_h - 28.0) / 2.0;
        for (ex, cw) in EXAMPLES.iter().zip(widths) {
            let bounds = Bounds {
                x,
                y: cy,
                w: cw,
                h: 28.0,
            };
            let hovered = hover_pos.is_some_and(|(hx, hy)| bounds.contains(hx, hy));
            fill_rounded_rect(
                pixmap,
                x,
                cy,
                cw,
                28.0,
                14.0,
                if hovered {
                    theme::rgba(1.0, 1.0, 1.0, 0.13)
                } else {
                    theme::surface()
                },
                scale,
            );
            self.draw_text(
                pixmap,
                ex,
                x + 11.0,
                cy + 6.5,
                cw - 16.0,
                11.5,
                Weight::MEDIUM,
                Family::SansSerif,
                theme::dim(),
                scale,
            );
            regions.push(HitRegion {
                bounds,
                target: HitTarget::ExampleChip((*ex).to_string()),
            });
            x += cw + 8.0;
        }
    }

    fn draw_no_results(
        &mut self,
        pixmap: &mut Pixmap,
        model: &InternModel,
        top_y: f32,
        w: f32,
        body_h: f32,
        scale: f32,
    ) {
        let line1 = format!("No {} results", model.scope.label().to_lowercase());
        let line2 = "Try a name, a file type, or another filter.";
        let w1 = self.measure_text(&line1, 14.0, Weight::MEDIUM, Family::SansSerif);
        let w2 = self.measure_text(line2, 12.0, Weight::NORMAL, Family::SansSerif);
        let mid = top_y + body_h / 2.0;
        self.draw_text(
            pixmap,
            &line1,
            (w - w1) / 2.0,
            mid - 18.0,
            w1 + 8.0,
            14.0,
            Weight::MEDIUM,
            Family::SansSerif,
            theme::dim(),
            scale,
        );
        self.draw_text(
            pixmap,
            line2,
            (w - w2) / 2.0,
            mid + 4.0,
            w2 + 8.0,
            12.0,
            Weight::NORMAL,
            Family::SansSerif,
            theme::faint(),
            scale,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_actions(
        &mut self,
        pixmap: &mut Pixmap,
        model: &InternModel,
        top_y: f32,
        w: f32,
        _body_h: f32,
        scale: f32,
        hover_pos: Option<(f32, f32)>,
        regions: &mut Vec<HitRegion>,
    ) {
        let Some(cand) = model.top_hit().map(|h| &h.candidate) else {
            return;
        };
        let pinned = model.library.is_pinned(cand);
        self.draw_text(
            pixmap,
            &cand.title,
            20.0,
            top_y + 16.0,
            w - 40.0,
            12.0,
            Weight::MEDIUM,
            Family::SansSerif,
            theme::dim(),
            scale,
        );
        let actions = model.available_actions();
        let mut y = top_y + 42.0;
        for (idx, action) in actions.into_iter().enumerate() {
            let bounds = Bounds {
                x: 16.0,
                y,
                w: w - 32.0,
                h: 34.0,
            };
            let selected = idx == model.action_selection;
            let hovered = hover_pos.is_some_and(|(hx, hy)| bounds.contains(hx, hy));
            if selected {
                fill_rounded_rect(pixmap, bounds.x, bounds.y, bounds.w, bounds.h, 7.0, theme::surface(), scale);
            } else if hovered {
                fill_rounded_rect(
                    pixmap,
                    bounds.x,
                    bounds.y,
                    bounds.w,
                    bounds.h,
                    7.0,
                    theme::surface_hover(),
                    scale,
                );
            }
            self.draw_text(
                pixmap,
                action.title(pinned),
                bounds.x + 12.0,
                y + 8.5,
                bounds.w - 140.0,
                13.0,
                Weight::NORMAL,
                Family::SansSerif,
                theme::text(),
                scale,
            );
            let keys = action.keys();
            if !keys.is_empty() {
                let kw = self.measure_text(keys, 12.0, Weight::NORMAL, Family::Monospace);
                self.draw_text(
                    pixmap,
                    keys,
                    bounds.x + bounds.w - kw - 12.0,
                    y + 9.0,
                    kw + 4.0,
                    12.0,
                    Weight::NORMAL,
                    Family::Monospace,
                    theme::faint(),
                    scale,
                );
            }
            regions.push(HitRegion {
                bounds,
                target: HitTarget::ActionRow(action),
            });
            y += 37.0;
        }
    }

    fn draw_confirmation(
        &mut self,
        pixmap: &mut Pixmap,
        candidate: &Candidate,
        top_y: f32,
        w: f32,
        scale: f32,
        hover_pos: Option<(f32, f32)>,
        regions: &mut Vec<HitRegion>,
    ) {
        self.draw_text(
            pixmap,
            &format!("⚠  {}", candidate.title),
            24.0,
            top_y + 24.0,
            w - 48.0,
            18.0,
            Weight::SEMIBOLD,
            Family::SansSerif,
            theme::warn(),
            scale,
        );
        self.draw_text(
            pixmap,
            "This permanently deletes everything in the Trash. Press Enter to confirm or Esc to cancel.",
            24.0,
            top_y + 58.0,
            w - 48.0,
            13.0,
            Weight::NORMAL,
            Family::SansSerif,
            theme::dim(),
            scale,
        );
        let cancel_bounds = Bounds {
            x: 24.0,
            y: top_y + 112.0,
            w: 88.0,
            h: 34.0,
        };
        let confirm_bounds = Bounds {
            x: w - 24.0 - 118.0,
            y: top_y + 112.0,
            w: 118.0,
            h: 34.0,
        };
        self.draw_button(pixmap, cancel_bounds, "Cancel", theme::surface(), theme::text(), hover_pos, scale);
        self.draw_button(
            pixmap,
            confirm_bounds,
            "Empty Trash",
            theme::rgba(1.0, 0.35, 0.35, 0.25),
            theme::danger(),
            hover_pos,
            scale,
        );
        regions.push(HitRegion {
            bounds: cancel_bounds,
            target: HitTarget::ConfirmCancel,
        });
        regions.push(HitRegion {
            bounds: confirm_bounds,
            target: HitTarget::ConfirmEmptyTrash,
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_workspace_editor(
        &mut self,
        pixmap: &mut Pixmap,
        model: &InternModel,
        top_y: f32,
        w: f32,
        scale: f32,
        hover_pos: Option<(f32, f32)>,
        caret_visible: bool,
        regions: &mut Vec<HitRegion>,
    ) {
        let count = model.selected_members().len();
        self.draw_text(
            pixmap,
            &format!("Save {count} items as a workspace"),
            24.0,
            top_y + 22.0,
            w - 48.0,
            15.0,
            Weight::MEDIUM,
            Family::SansSerif,
            theme::text(),
            scale,
        );
        let field_x = 24.0;
        let field_y = top_y + 56.0;
        let field_w = w - 48.0;
        let field_h = 38.0;
        fill_rounded_rect(pixmap, field_x, field_y, field_w, field_h, 8.0, theme::surface(), scale);
        stroke_rounded_rect(
            pixmap,
            field_x,
            field_y,
            field_w,
            field_h,
            8.0,
            1.0,
            theme::accent(),
            scale,
        );
        if model.workspace_name.is_empty() {
            self.draw_text(
                pixmap,
                "Name this workspace",
                field_x + 12.0,
                field_y + 10.0,
                field_w - 24.0,
                14.0,
                Weight::NORMAL,
                Family::SansSerif,
                theme::faint(),
                scale,
            );
            if caret_visible {
                fill_rect(pixmap, field_x + 12.0, field_y + 10.0, 1.5, 18.0, theme::accent(), scale);
            }
        } else {
            let tw = self.draw_text(
                pixmap,
                &model.workspace_name,
                field_x + 12.0,
                field_y + 10.0,
                field_w - 24.0,
                14.0,
                Weight::NORMAL,
                Family::SansSerif,
                theme::text(),
                scale,
            );
            if caret_visible {
                fill_rect(
                    pixmap,
                    (field_x + 13.0 + tw).min(field_x + field_w - 12.0),
                    field_y + 10.0,
                    1.5,
                    18.0,
                    theme::accent(),
                    scale,
                );
            }
        }

        let cancel_bounds = Bounds {
            x: 24.0,
            y: top_y + 114.0,
            w: 88.0,
            h: 34.0,
        };
        let save_bounds = Bounds {
            x: w - 24.0 - 134.0,
            y: top_y + 114.0,
            w: 134.0,
            h: 34.0,
        };
        let can_save =
            !model.workspace_name.trim().is_empty() && (2..=Ranker::MAXIMUM_SET_SIZE).contains(&count);
        self.draw_button(pixmap, cancel_bounds, "Cancel", theme::surface(), theme::text(), hover_pos, scale);
        self.draw_button(
            pixmap,
            save_bounds,
            "Save workspace",
            if can_save {
                theme::rgba(0.42, 0.78, 1.0, 0.22)
            } else {
                theme::surface()
            },
            if can_save { theme::accent() } else { theme::faint() },
            hover_pos,
            scale,
        );
        regions.push(HitRegion {
            bounds: cancel_bounds,
            target: HitTarget::WorkspaceCancel,
        });
        if can_save {
            regions.push(HitRegion {
                bounds: save_bounds,
                target: HitTarget::WorkspaceSave,
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_settings(
        &mut self,
        pixmap: &mut Pixmap,
        model: &InternModel,
        top_y: f32,
        w: f32,
        _body_h: f32,
        scale: f32,
        hover_pos: Option<(f32, f32)>,
        caret_visible: bool,
        regions: &mut Vec<HitRegion>,
    ) {
        let mut y = top_y + 16.0;
        self.draw_text(
            pixmap,
            "Settings",
            24.0,
            y,
            200.0,
            16.0,
            Weight::SEMIBOLD,
            Family::SansSerif,
            theme::text(),
            scale,
        );
        let close_bounds = Bounds {
            x: w - 24.0 - 76.0,
            y: y - 4.0,
            w: 76.0,
            h: 26.0,
        };
        self.draw_button(pixmap, close_bounds, "Done  Esc", theme::surface(), theme::dim(), hover_pos, scale);
        regions.push(HitRegion {
            bounds: close_bounds,
            target: HitTarget::SettingsClose,
        });

        y += 32.0;
        self.draw_text(
            pixmap,
            "TypeSafe API key",
            24.0,
            y,
            200.0,
            12.0,
            Weight::MEDIUM,
            Family::SansSerif,
            theme::dim(),
            scale,
        );
        y += 20.0;

        let field_w = w - 24.0 - 24.0 - 82.0;
        fill_rounded_rect(pixmap, 24.0, y, field_w, 34.0, 7.0, theme::surface(), scale);
        stroke_rounded_rect(pixmap, 24.0, y, field_w, 34.0, 7.0, 1.0, theme::accent(), scale);
        let masked: String = "•".repeat(model.settings_api_key_draft.chars().count().min(42));
        if masked.is_empty() {
            self.draw_text(
                pixmap,
                "Paste TypeSafe API key (Ctrl+V) · Ctrl+S or Enter to save",
                34.0,
                y + 9.0,
                field_w - 20.0,
                12.0,
                Weight::NORMAL,
                Family::SansSerif,
                theme::faint(),
                scale,
            );
            if caret_visible {
                fill_rect(pixmap, 34.0, y + 8.0, 1.5, 18.0, theme::accent(), scale);
            }
        } else {
            let tw = self.draw_text(
                pixmap,
                &masked,
                34.0,
                y + 9.0,
                field_w - 20.0,
                13.0,
                Weight::NORMAL,
                Family::Monospace,
                theme::text(),
                scale,
            );
            if caret_visible {
                fill_rect(
                    pixmap,
                    (35.0 + tw).min(24.0 + field_w - 10.0),
                    y + 8.0,
                    1.5,
                    18.0,
                    theme::accent(),
                    scale,
                );
            }
        }

        let save_bounds = Bounds {
            x: 24.0 + field_w + 10.0,
            y,
            w: 72.0,
            h: 34.0,
        };
        let unsaved = model.has_unsaved_api_key();
        self.draw_button(
            pixmap,
            save_bounds,
            "Save",
            if unsaved {
                theme::rgba(0.42, 0.78, 1.0, 0.22)
            } else {
                theme::surface()
            },
            if unsaved { theme::accent() } else { theme::faint() },
            hover_pos,
            scale,
        );
        if unsaved {
            regions.push(HitRegion {
                bounds: save_bounds,
                target: HitTarget::SettingsSaveKey,
            });
        }

        y += 40.0;
        let (key_status, key_color) = if unsaved {
            ("Unsaved changes — press Enter or Save", theme::warn())
        } else if !model.settings.typesafe_api_key.trim().is_empty() {
            ("✓ API key saved", theme::ready())
        } else {
            ("No API key saved", theme::faint())
        };
        self.draw_text(
            pixmap,
            key_status,
            24.0,
            y,
            w - 48.0,
            11.5,
            Weight::NORMAL,
            Family::SansSerif,
            key_color,
            scale,
        );
        y += 18.0;
        if JevClient::env_api_key_present() {
            self.draw_text(
                pixmap,
                "TYPESAFE_API_KEY is set in the environment and takes precedence over the saved key.",
                24.0,
                y,
                w - 48.0,
                11.0,
                Weight::NORMAL,
                Family::SansSerif,
                theme::dim(),
                scale,
            );
            y += 20.0;
        } else {
            y += 6.0;
        }

        // Privacy & source toggles
        let toggles = [
            (
                "Search files across home folder",
                model.settings.include_deep_search,
                HitTarget::SettingsToggleDeepSearch,
            ),
            (
                "Include browser history (Chrome, Chromium, Brave, Firefox)",
                model.settings.include_browser_history,
                HitTarget::SettingsToggleBrowserHistory,
            ),
            (
                "Keep searches on this machine (local only)",
                model.settings.local_only,
                HitTarget::SettingsToggleLocalOnly,
            ),
        ];
        for (label, on, target) in toggles {
            let bounds = Bounds {
                x: 24.0,
                y,
                w: w - 48.0,
                h: 32.0,
            };
            if hover_pos.is_some_and(|(hx, hy)| bounds.contains(hx, hy)) {
                fill_rounded_rect(pixmap, bounds.x, bounds.y, bounds.w, bounds.h, 6.0, theme::surface_hover(), scale);
            }
            self.draw_text(
                pixmap,
                label,
                32.0,
                y + 8.0,
                w - 120.0,
                13.0,
                Weight::NORMAL,
                Family::SansSerif,
                theme::text(),
                scale,
            );
            // Toggle pill
            let tx = w - 24.0 - 42.0;
            let ty = y + 6.0;
            fill_rounded_rect(
                pixmap,
                tx,
                ty,
                38.0,
                20.0,
                10.0,
                if on { theme::accent() } else { theme::surface() },
                scale,
            );
            fill_circle(
                pixmap,
                if on { tx + 28.0 } else { tx + 10.0 },
                ty + 10.0,
                7.5,
                theme::text(),
                scale,
            );
            regions.push(HitRegion { bounds, target });
            y += 36.0;
        }

        y += 6.0;
        // Keystroke delay stepper
        self.draw_text(
            pixmap,
            "Keystroke delay (online ranking debounce)",
            32.0,
            y + 7.0,
            w - 220.0,
            13.0,
            Weight::NORMAL,
            Family::SansSerif,
            theme::text(),
            scale,
        );
        let plus_bounds = Bounds {
            x: w - 24.0 - 30.0,
            y: y + 2.0,
            w: 30.0,
            h: 26.0,
        };
        let val_w = 68.0;
        let val_x = plus_bounds.x - val_w - 6.0;
        let minus_bounds = Bounds {
            x: val_x - 36.0,
            y: y + 2.0,
            w: 30.0,
            h: 26.0,
        };
        self.draw_button(pixmap, minus_bounds, "−", theme::surface(), theme::text(), hover_pos, scale);
        let delay_label = format!("{} ms", model.settings.clamped_debounce_ms());
        let dlw = self.measure_text(&delay_label, 12.0, Weight::MEDIUM, Family::Monospace);
        self.draw_text(
            pixmap,
            &delay_label,
            val_x + ((val_w - dlw) / 2.0).max(0.0),
            y + 7.5,
            val_w,
            12.0,
            Weight::MEDIUM,
            Family::Monospace,
            theme::accent(),
            scale,
        );
        self.draw_button(pixmap, plus_bounds, "+", theme::surface(), theme::text(), hover_pos, scale);
        regions.push(HitRegion {
            bounds: minus_bounds,
            target: HitTarget::SettingsDebounceDown,
        });
        regions.push(HitRegion {
            bounds: plus_bounds,
            target: HitTarget::SettingsDebounceUp,
        });

        y += 38.0;
        // Global keybinding recorder & compositor sync
        self.draw_text(
            pixmap,
            "Global shortcut",
            32.0,
            y + 7.0,
            160.0,
            13.0,
            Weight::NORMAL,
            Family::SansSerif,
            theme::text(),
            scale,
        );
        let apply_bounds = Bounds {
            x: w - 24.0 - 64.0,
            y: y + 2.0,
            w: 64.0,
            h: 26.0,
        };
        let record_w = 144.0;
        let record_bounds = Bounds {
            x: apply_bounds.x - record_w - 8.0,
            y: y + 2.0,
            w: record_w,
            h: 26.0,
        };
        let record_label = if model.settings_recording_hotkey {
            "Press shortcut…".to_string()
        } else {
            model.settings.hotkey.clone()
        };
        self.draw_button(
            pixmap,
            record_bounds,
            &record_label,
            if model.settings_recording_hotkey {
                theme::rgba(0.42, 0.78, 1.0, 0.22)
            } else {
                theme::surface()
            },
            if model.settings_recording_hotkey {
                theme::accent()
            } else {
                theme::text()
            },
            hover_pos,
            scale,
        );
        self.draw_button(
            pixmap,
            apply_bounds,
            "Apply",
            theme::surface(),
            theme::accent(),
            hover_pos,
            scale,
        );
        regions.push(HitRegion {
            bounds: record_bounds,
            target: HitTarget::SettingsRecordHotkey,
        });
        regions.push(HitRegion {
            bounds: apply_bounds,
            target: HitTarget::SettingsApplyHotkey,
        });

        y += 36.0;
        let clear_bounds = Bounds {
            x: 24.0,
            y,
            w: 176.0,
            h: 30.0,
        };
        self.draw_button(
            pixmap,
            clear_bounds,
            if model.settings_history_cleared {
                "Launch history cleared"
            } else {
                "Clear launch history"
            },
            theme::surface(),
            theme::text(),
            hover_pos,
            scale,
        );
        regions.push(HitRegion {
            bounds: clear_bounds,
            target: HitTarget::SettingsClearHistory,
        });

        let hint_text = model
            .settings_hotkey_status
            .as_deref()
            .unwrap_or("Click shortcut to record · Apply updates Niri / Hyprland / Sway config.");
        self.draw_text(
            pixmap,
            hint_text,
            212.0,
            y + 8.0,
            w - 236.0,
            11.0,
            Weight::NORMAL,
            Family::SansSerif,
            if model.settings_hotkey_status.is_some() {
                theme::ready()
            } else {
                theme::faint()
            },
            scale,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_preview(
        &mut self,
        pixmap: &mut Pixmap,
        path: &Path,
        top_y: f32,
        w: f32,
        body_h: f32,
        scale: f32,
        scroll_offset: f32,
        hover_pos: Option<(f32, f32)>,
        regions: &mut Vec<HitRegion>,
    ) {
        let title = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("Preview");
        self.draw_text(
            pixmap,
            title,
            22.0,
            top_y + 14.0,
            w - 130.0,
            14.0,
            Weight::SEMIBOLD,
            Family::SansSerif,
            theme::text(),
            scale,
        );
        let close_bounds = Bounds {
            x: w - 22.0 - 82.0,
            y: top_y + 10.0,
            w: 82.0,
            h: 26.0,
        };
        self.draw_button(pixmap, close_bounds, "Close  Esc", theme::surface(), theme::dim(), hover_pos, scale);
        regions.push(HitRegion {
            bounds: close_bounds,
            target: HitTarget::PreviewClose,
        });

        let needs_load = self
            .cached_preview
            .as_ref()
            .is_none_or(|(cached_path, _)| cached_path != path);
        if needs_load {
            let max_w = ((w - 44.0) * scale).round() as u32;
            let max_h = ((body_h - 60.0) * scale).round() as u32;
            let content = load_preview_content(path, max_w, max_h);
            self.cached_preview = Some((path.to_path_buf(), content));
        }

        let content_y = top_y + 46.0;
        let content_h = (body_h - 56.0).max(40.0);
        if let Some((_, ref content)) = self.cached_preview {
            match content {
                PreviewContent::Image(img_pm) => {
                    let logical_iw = img_pm.width() as f32 / scale;
                    let logical_ih = img_pm.height() as f32 / scale;
                    let ix = (w - logical_iw) / 2.0;
                    let iy = content_y + (content_h - logical_ih) / 2.0;
                    draw_pixmap_at(pixmap, img_pm, ix, iy, logical_iw, logical_ih, scale);
                }
                PreviewContent::Text(lines) => {
                    let lines_clone = lines.clone();
                    fill_rounded_rect(
                        pixmap,
                        20.0,
                        content_y,
                        w - 40.0,
                        content_h,
                        8.0,
                        theme::rgba(0.0, 0.0, 0.0, 0.28),
                        scale,
                    );
                    let line_h = 17.0;
                    let start_line = (scroll_offset / line_h).floor().max(0.0) as usize;
                    let max_lines = ((content_h - 16.0) / line_h).floor().max(1.0) as usize;
                    for (i, line) in lines_clone.iter().skip(start_line).take(max_lines).enumerate() {
                        self.draw_text(
                            pixmap,
                            line,
                            30.0,
                            content_y + 10.0 + (i as f32) * line_h,
                            w - 60.0,
                            12.0,
                            Weight::NORMAL,
                            Family::Monospace,
                            theme::text(),
                            scale,
                        );
                    }
                }
                PreviewContent::Metadata(pairs) => {
                    let pairs_clone = pairs.clone();
                    let mut y = content_y + 12.0;
                    for (k, v) in pairs_clone {
                        self.draw_text(
                            pixmap,
                            &k,
                            24.0,
                            y,
                            130.0,
                            12.5,
                            Weight::MEDIUM,
                            Family::SansSerif,
                            theme::dim(),
                            scale,
                        );
                        self.draw_text(
                            pixmap,
                            &v,
                            160.0,
                            y,
                            w - 184.0,
                            12.5,
                            Weight::NORMAL,
                            Family::Monospace,
                            theme::text(),
                            scale,
                        );
                        y += 26.0;
                    }
                }
            }
        }
    }

    fn draw_footer(
        &mut self,
        pixmap: &mut Pixmap,
        model: &InternModel,
        y: f32,
        w: f32,
        scale: f32,
        hover_pos: Option<(f32, f32)>,
        regions: &mut Vec<HitRegion>,
    ) {
        let stats = &model.stats;
        let footer_bounds = Bounds {
            x: 0.0,
            y,
            w,
            h: FOOTER_HEIGHT,
        };
        let hovered = hover_pos.is_some_and(|(hx, hy)| footer_bounds.contains(hx, hy));

        let (lat_text, lat_color) = if let Some(last) = stats.last_ms() {
            let color = if last < 250.0 {
                theme::ready()
            } else if last < 600.0 {
                theme::warn()
            } else {
                theme::danger()
            };
            (format!("{last:.0} ms"), color)
        } else {
            ("– ms".to_string(), theme::faint())
        };
        self.draw_text(
            pixmap,
            &lat_text,
            22.0,
            y + 12.0,
            100.0,
            12.0,
            Weight::SEMIBOLD,
            Family::Monospace,
            lat_color,
            scale,
        );

        if hovered {
            let p50 = stats
                .p50_ms()
                .map(|v| format!("{v:.0}"))
                .unwrap_or_else(|| "—".to_string());
            let p95 = stats
                .p95_ms()
                .map(|v| format!("{v:.0}"))
                .unwrap_or_else(|| "—".to_string());
            let detail = format!(
                "p50 {p50} ms · p95 {p95} ms · {} decisions · {:.0} tok/dec",
                stats.requests,
                stats.tokens_per_decision()
            );
            let dw = self.measure_text(&detail, 11.0, Weight::NORMAL, Family::Monospace);
            self.draw_text(
                pixmap,
                &detail,
                (w - dw) / 2.0,
                y + 13.0,
                dw + 8.0,
                11.0,
                Weight::NORMAL,
                Family::Monospace,
                theme::dim(),
                scale,
            );
        }

        let cost_text = format!("${:.4}", stats.estimated_cost_usd());
        let cw = self.measure_text(&cost_text, 12.0, Weight::NORMAL, Family::Monospace);
        self.draw_text(
            pixmap,
            &cost_text,
            w - 22.0 - cw,
            y + 12.0,
            cw + 6.0,
            12.0,
            Weight::NORMAL,
            Family::Monospace,
            if stats.requests > 0 {
                theme::dim()
            } else {
                theme::faint()
            },
            scale,
        );
        regions.push(HitRegion {
            bounds: footer_bounds,
            target: HitTarget::FooterStats,
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_button(
        &mut self,
        pixmap: &mut Pixmap,
        bounds: Bounds,
        label: &str,
        bg: Color,
        fg: Color,
        hover_pos: Option<(f32, f32)>,
        scale: f32,
    ) {
        let hovered = hover_pos.is_some_and(|(hx, hy)| bounds.contains(hx, hy));
        let fill = if hovered {
            theme::rgba(
                (bg.red() + 0.06).min(1.0),
                (bg.green() + 0.06).min(1.0),
                (bg.blue() + 0.06).min(1.0),
                (bg.alpha() + 0.08).min(1.0),
            )
        } else {
            bg
        };
        fill_rounded_rect(pixmap, bounds.x, bounds.y, bounds.w, bounds.h, 7.0, fill, scale);
        let tw = self.measure_text(label, 12.5, Weight::MEDIUM, Family::SansSerif);
        let tx = bounds.x + ((bounds.w - tw) / 2.0).max(4.0);
        let ty = bounds.y + (bounds.h - 16.0) / 2.0;
        self.draw_text(
            pixmap,
            label,
            tx,
            ty,
            bounds.w - 8.0,
            12.5,
            Weight::MEDIUM,
            Family::SansSerif,
            fg,
            scale,
        );
    }

    fn measure_text(&mut self, text: &str, size: f32, weight: Weight, family: Family<'_>) -> f32 {
        let mut buffer = Buffer::new(&mut self.font_system, Metrics::new(size, size * 1.3));
        buffer.set_wrap(Wrap::None);
        buffer.set_text(
            text,
            &Attrs::new().family(family).weight(weight),
            Shaping::Advanced,
            None,
        );
        buffer.shape_until_scroll(&mut self.font_system, false);
        buffer
            .layout_runs()
            .next()
            .map(|r| r.line_w)
            .unwrap_or(0.0)
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_text(
        &mut self,
        pixmap: &mut Pixmap,
        text: &str,
        x: f32,
        y: f32,
        max_w: f32,
        size: f32,
        weight: Weight,
        family: Family<'_>,
        color: Color,
        scale: f32,
    ) -> f32 {
        let phys_size = size * scale;
        let phys_max_w = (max_w * scale).max(1.0);
        let mut buffer = Buffer::new(
            &mut self.font_system,
            Metrics::new(phys_size, phys_size * 1.3),
        );
        buffer.set_wrap(Wrap::None);
        buffer.set_size(Some(phys_max_w), Some(phys_size * 1.5));
        buffer.set_text(
            text,
            &Attrs::new().family(family).weight(weight),
            Shaping::Advanced,
            None,
        );
        buffer.shape_until_scroll(&mut self.font_system, false);

        let cr = (color.red() * 255.0).round() as u8;
        let cg = (color.green() * 255.0).round() as u8;
        let cb = (color.blue() * 255.0).round() as u8;
        let ca = (color.alpha() * 255.0).round() as u8;
        let text_color = TextColor::rgba(cr, cg, cb, ca);

        let ox = (x * scale).round() as i32;
        let oy = (y * scale).round() as i32;
        let clip_right = ox + phys_max_w.round() as i32;
        let pw = pixmap.width() as i32;
        let ph = pixmap.height() as i32;
        let data = pixmap.data_mut();

        let line_w = buffer
            .layout_runs()
            .next()
            .map(|r| r.line_w / scale)
            .unwrap_or(0.0);

        buffer.draw(
            &mut self.font_system,
            &mut self.swash_cache,
            text_color,
            |gx, gy, gw, gh, c| {
                let a = c.a();
                if a == 0 {
                    return;
                }
                let px0 = ox + gx;
                let py0 = oy + gy;
                let sr = c.r() as u32;
                let sg = c.g() as u32;
                let sb = c.b() as u32;
                let sa = a as u32;
                for dy in 0..gh as i32 {
                    let py = py0 + dy;
                    if py < 0 || py >= ph {
                        continue;
                    }
                    for dx in 0..gw as i32 {
                        let px = px0 + dx;
                        if px < 0 || px >= pw || px >= clip_right {
                            continue;
                        }
                        let idx = ((py * pw + px) * 4) as usize;
                        // Premultiplied source-over blend
                        let inv_a = 255 - sa;
                        let pr = (sr * sa + 127) / 255;
                        let pg = (sg * sa + 127) / 255;
                        let pb = (sb * sa + 127) / 255;
                        data[idx] = (pr + (data[idx] as u32 * inv_a + 127) / 255).min(255) as u8;
                        data[idx + 1] =
                            (pg + (data[idx + 1] as u32 * inv_a + 127) / 255).min(255) as u8;
                        data[idx + 2] =
                            (pb + (data[idx + 2] as u32 * inv_a + 127) / 255).min(255) as u8;
                        data[idx + 3] =
                            (sa + (data[idx + 3] as u32 * inv_a + 127) / 255).min(255) as u8;
                    }
                }
            },
        );
        line_w
    }
}

impl Default for Renderer {
    fn default() -> Self {
        Self::new()
    }
}

fn load_preview_content(path: &Path, max_w: u32, max_h: u32) -> PreviewContent {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_lowercase)
        .unwrap_or_default();
    if matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg") {
        if let Some(pm) = IconCache::load_preview_image(path, max_w, max_h) {
            return PreviewContent::Image(pm);
        }
    }
    if path.is_file() {
        if let Ok(bytes) = fs::read(path) {
            let sample = &bytes[..bytes.len().min(65_536)];
            if !sample.contains(&0) {
                if let Ok(text) = std::str::from_utf8(sample) {
                    let lines: Vec<String> = text
                        .lines()
                        .take(300)
                        .map(|l| l.replace('\t', "    "))
                        .collect();
                    return PreviewContent::Text(lines);
                }
            }
        }
    }
    let mut pairs = vec![("Path".to_string(), path.to_string_lossy().into_owned())];
    if let Ok(meta) = fs::metadata(path) {
        pairs.push((
            "Kind".to_string(),
            if meta.is_dir() {
                "Folder".to_string()
            } else if ext.is_empty() {
                "File".to_string()
            } else {
                format!("{} file", ext.to_uppercase())
            },
        ));
        if meta.is_file() {
            pairs.push(("Size".to_string(), format_bytes(meta.len())));
        }
        if let Ok(modified) = meta.modified() {
            let dt: chrono::DateTime<chrono::Local> = modified.into();
            pairs.push((
                "Modified".to_string(),
                dt.format("%Y-%m-%d %H:%M:%S").to_string(),
            ));
        }
        if let Ok(created) = meta.created() {
            let dt: chrono::DateTime<chrono::Local> = created.into();
            pairs.push((
                "Created".to_string(),
                dt.format("%Y-%m-%d %H:%M:%S").to_string(),
            ));
        }
    }
    PreviewContent::Metadata(pairs)
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut val = bytes as f64;
    let mut idx = 0;
    while val >= 1024.0 && idx + 1 < UNITS.len() {
        val /= 1024.0;
        idx += 1;
    }
    if idx == 0 {
        format!("{bytes} B")
    } else {
        format!("{val:.1} {}", UNITS[idx])
    }
}

fn with_alpha(c: Color, factor: f32) -> Color {
    Color::from_rgba(c.red(), c.green(), c.blue(), (c.alpha() * factor).clamp(0.0, 1.0)).unwrap()
}

fn fill_rect(pixmap: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, color: Color, scale: f32) {
    let Some(rect) = Rect::from_xywh(x * scale, y * scale, w * scale, h * scale) else {
        return;
    };
    let mut paint = Paint::default();
    paint.set_color(color);
    pixmap.fill_rect(rect, &paint, Transform::identity(), None);
}

fn rounded_rect_path(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<tiny_skia::Path> {
    let r = r.min(w / 2.0).min(h / 2.0).max(0.0);
    let k = 0.552_284_8 * r;
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();
    pb.finish()
}

#[allow(clippy::too_many_arguments)]
fn fill_rounded_rect(
    pixmap: &mut Pixmap,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    r: f32,
    color: Color,
    scale: f32,
) {
    let Some(path) = rounded_rect_path(x * scale, y * scale, w * scale, h * scale, r * scale) else {
        return;
    };
    let mut paint = Paint::default();
    paint.set_color(color);
    paint.anti_alias = true;
    pixmap.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
}

#[allow(clippy::too_many_arguments)]
fn stroke_rounded_rect(
    pixmap: &mut Pixmap,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    r: f32,
    width: f32,
    color: Color,
    scale: f32,
) {
    let Some(path) = rounded_rect_path(x * scale, y * scale, w * scale, h * scale, r * scale) else {
        return;
    };
    let mut paint = Paint::default();
    paint.set_color(color);
    paint.anti_alias = true;
    let stroke = Stroke {
        width: width * scale,
        ..Stroke::default()
    };
    pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
}

fn fill_circle(pixmap: &mut Pixmap, cx: f32, cy: f32, r: f32, color: Color, scale: f32) {
    let Some(path) = PathBuilder::from_circle(cx * scale, cy * scale, r * scale) else {
        return;
    };
    let mut paint = Paint::default();
    paint.set_color(color);
    paint.anti_alias = true;
    pixmap.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
}

fn stroke_circle(
    pixmap: &mut Pixmap,
    cx: f32,
    cy: f32,
    r: f32,
    width: f32,
    color: Color,
    scale: f32,
) {
    let Some(path) = PathBuilder::from_circle(cx * scale, cy * scale, r * scale) else {
        return;
    };
    let mut paint = Paint::default();
    paint.set_color(color);
    paint.anti_alias = true;
    let stroke = Stroke {
        width: width * scale,
        ..Stroke::default()
    };
    pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
}

fn draw_bolt(pixmap: &mut Pixmap, x: f32, y: f32, size: f32, color: Color, scale: f32) {
    let s = size * scale / 24.0;
    let ox = x * scale;
    let oy = y * scale;
    let mut pb = PathBuilder::new();
    pb.move_to(ox + 13.5 * s, oy + 1.5 * s);
    pb.line_to(ox + 5.0 * s, oy + 13.0 * s);
    pb.line_to(ox + 11.5 * s, oy + 13.0 * s);
    pb.line_to(ox + 10.5 * s, oy + 22.5 * s);
    pb.line_to(ox + 19.0 * s, oy + 11.0 * s);
    pb.line_to(ox + 12.5 * s, oy + 11.0 * s);
    pb.close();
    if let Some(path) = pb.finish() {
        let mut paint = Paint::default();
        paint.set_color(color);
        paint.anti_alias = true;
        pixmap.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
    }
}

fn draw_pixmap_at(
    dst: &mut Pixmap,
    src: &Pixmap,
    x: f32,
    y: f32,
    logical_w: f32,
    logical_h: f32,
    scale: f32,
) {
    let sx = (logical_w * scale) / (src.width() as f32);
    let sy = (logical_h * scale) / (src.height() as f32);
    let transform = Transform::from_scale(sx, sy).post_translate(x * scale, y * scale);
    dst.draw_pixmap(0, 0, src.as_ref(), &PixmapPaint::default(), transform, None);
}

/// Convert premultiplied RGBA8888 (tiny-skia) to premultiplied ARGB8888 little-endian (BGRA bytes)
/// for Wayland `wl_shm::Format::Argb8888`.
pub fn rgba_to_wl_argb8888(pixmap: &Pixmap, dst: &mut [u8]) {
    let src = pixmap.data();
    for (s, d) in src.chunks_exact(4).zip(dst.chunks_exact_mut(4)) {
        d[0] = s[2]; // B
        d[1] = s[1]; // G
        d[2] = s[0]; // R
        d[3] = s[3]; // A
    }
}

#[allow(dead_code)]
fn _keep_ranked_hit_used(_: &RankedHit) {}
