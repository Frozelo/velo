//! Unified GTK4 desktop application window for Velo Native:
//! Overview (dashboard & service control), Searchable History, GUI Glossary Editor, and Settings.

use crate::{
    linux, recovery, sessions,
    settings::{self, CapsulePosition, Config, PolishMode, Provider},
    stats,
    text_post::{self, Glossary},
};
use anyhow::Result;
use gtk::{glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    env,
    path::{Path, PathBuf},
    process::Command,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

const IDLE_PRESETS: [(u64, &str); 6] = [
    (0, "Не выгружать (держит ~400 МиБ RAM)"),
    (120, "Через 2 минуты простоя"),
    (300, "Через 5 минут простоя (рекомендуется)"),
    (600, "Через 10 минут простоя"),
    (900, "Через 15 минут простоя"),
    (1800, "Через 30 минут простоя"),
];

const CAPSULE_LABELS: [(CapsulePosition, &str); 8] = [
    (CapsulePosition::BottomCenter, "Снизу по центру"),
    (CapsulePosition::BottomLeft, "Снизу слева"),
    (CapsulePosition::BottomRight, "Снизу справа"),
    (CapsulePosition::TopCenter, "Сверху по центру"),
    (CapsulePosition::TopLeft, "Сверху слева"),
    (CapsulePosition::TopRight, "Сверху справа"),
    (CapsulePosition::LeftCenter, "Слева по центру"),
    (CapsulePosition::RightCenter, "Справа по центру"),
];

fn format_date(id: &str) -> String {
    id.parse::<u128>()
        .ok()
        .and_then(|ns| i64::try_from(ns / 1_000_000_000).ok())
        .and_then(|seconds| glib::DateTime::from_unix_local(seconds).ok())
        .and_then(|date| date.format("%d.%m.%Y  %H:%M:%S").ok())
        .map(|date| date.to_string())
        .unwrap_or_else(|| id.to_owned())
}

fn entry_status(entry: &sessions::Entry) -> &'static str {
    match entry.outcome() {
        "recovered" => "Текст восстановлен",
        "recovery_failed" => "Повторная обработка не удалась",
        "recovery_cancelled" => "Повторная обработка отменена",
        "recovery_started" => "Распознавание не завершено",
        "paste_requested" => "Вставка запрошена",
        "clipboard_only" => "В буфере обмена",
        outcome if outcome.starts_with("cancelled") => {
            if entry.has_result {
                "Отменено · текст сохранён"
            } else {
                "Отменено"
            }
        }
        _ if entry.has_result => "Текст сохранён",
        "failed" => "Ошибка · текст не получен",
        _ if entry.has_audio => "Аудио сохранено",
        _ => "Нет сохранённого текста",
    }
}

fn make_label(text: &str, classes: &[&str]) -> gtk::Label {
    let lbl = gtk::Label::new(Some(text));
    lbl.set_xalign(0.0);
    lbl.set_wrap(true);
    for c in classes {
        lbl.add_css_class(c);
    }
    lbl
}

fn make_card() -> gtk::Box {
    let card = gtk::Box::new(gtk::Orientation::Vertical, 10);
    card.add_css_class("velo-card");
    card
}

fn install_css() {
    let css = gtk::CssProvider::new();
    css.load_from_data(
        ".velo-sidebar {
             padding: 16px 10px;
             border-right: 1px solid alpha(@theme_fg_color, .10);
         }
         .velo-brand {
             font-size: 20px;
             font-weight: 700;
         }
         .velo-nav-btn {
             padding: 8px 12px;
             border-radius: 10px;
             background: transparent;
             border: none;
             box-shadow: none;
         }
         .velo-nav-btn:hover {
             background: alpha(@theme_fg_color, .07);
         }
         .velo-nav-btn.active {
             background: alpha(@theme_selected_bg_color, .20);
             color: @theme_selected_bg_color;
             font-weight: 600;
         }
         .velo-card {
             background: alpha(@theme_fg_color, .04);
             border: 1px solid alpha(@theme_fg_color, .09);
             border-radius: 14px;
             padding: 16px 18px;
         }
         .velo-stat-value {
             font-size: 24px;
             font-weight: 700;
         }
         .velo-stat-sub {
             font-size: 12px;
             opacity: 0.72;
         }
         .velo-pill-ok {
             color: #4cc980;
             font-weight: 600;
         }
         .velo-pill-off {
             color: #e66e63;
             font-weight: 600;
         }
         .velo-chip {
             background: alpha(@theme_fg_color, .07);
             border: 1px solid alpha(@theme_fg_color, .12);
             border-radius: 999px;
             padding: 2px 6px 2px 12px;
         }
         .velo-chip-remove {
             background: transparent;
             border: none;
             box-shadow: none;
             min-width: 20px;
             min-height: 20px;
             padding: 0;
             border-radius: 999px;
         }
         .velo-chip-remove:hover {
             background: alpha(@theme_fg_color, .14);
         }
         .velo-arrow {
             opacity: 0.55;
             font-weight: 600;
         }
         .velo-dot {
             min-width: 10px;
             min-height: 10px;
             border-radius: 999px;
             margin-top: 3px;
             margin-bottom: 3px;
         }
         .velo-dot-local {
             background: #4cc980;
         }
         .velo-dot-hybrid {
             background: #4da3ff;
         }
         .velo-dot-cloud {
             background: #f2994a;
         }
         .velo-breakdown-row {
             padding: 4px 0;
             border-bottom: 1px solid alpha(@theme_fg_color, .06);
         }
         .velo-mono {
             font-family: monospace;
             font-size: 12px;
         }",
    );
    if let Some(display) = gtk::gdk::Display::default() {
        gtk::style_context_add_provider_for_display(
            &display,
            &css,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
}

// ---------------------------------------------------------------------------
// Tab 1: Overview / Dashboard
// ---------------------------------------------------------------------------

struct OverviewTab {
    widget: gtk::ScrolledWindow,
    refresh: Rc<dyn Fn()>,
}

fn build_overview_tab(sidebar_status: gtk::Label) -> OverviewTab {
    let page = gtk::Box::new(gtk::Orientation::Vertical, 16);
    page.set_margin_top(22);
    page.set_margin_bottom(22);
    page.set_margin_start(24);
    page.set_margin_end(24);

    let header_row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    let title = make_label("Обзор Velo", &["title-1"]);
    title.set_hexpand(true);
    let refresh_btn = gtk::Button::from_icon_name("view-refresh-symbolic");
    refresh_btn.set_tooltip_text(Some("Обновить статистику и статус"));
    header_row.append(&title);
    header_row.append(&refresh_btn);
    page.append(&header_row);

    // Service & Engine Card
    let svc_card = make_card();
    let svc_top = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    let svc_title = make_label("Служба и локальный движок", &["heading"]);
    svc_title.set_hexpand(true);
    let svc_badge = make_label("", &[]);
    svc_top.append(&svc_title);
    svc_top.append(&svc_badge);
    let svc_details = make_label("", &["dim-label"]);
    let svc_msg = make_label("", &["dim-label"]);

    let svc_actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let toggle_btn = gtk::Button::with_label("Остановить");
    let restart_btn = gtk::Button::with_label("Перезапустить");
    let demo_btn = gtk::Button::with_label("Превью капсулы");
    svc_actions.append(&restart_btn);
    svc_actions.append(&toggle_btn);
    svc_actions.append(&demo_btn);

    svc_card.append(&svc_top);
    svc_card.append(&svc_details);
    svc_card.append(&svc_actions);
    svc_card.append(&svc_msg);
    page.append(&svc_card);

    // 2x2 Metrics Grid
    let grid = gtk::Grid::new();
    grid.set_row_spacing(12);
    grid.set_column_spacing(12);
    grid.set_row_homogeneous(true);
    grid.set_column_homogeneous(true);

    let make_stat_tile = |caption: &str| -> (gtk::Box, gtk::Label, gtk::Label) {
        let card = make_card();
        let cap = make_label(caption, &["dim-label"]);
        let val = make_label("—", &["velo-stat-value"]);
        let sub = make_label("", &["velo-stat-sub"]);
        card.append(&cap);
        card.append(&val);
        card.append(&sub);
        (card, val, sub)
    };

    let (tile_count, val_count, sub_count) = make_stat_tile("Диктовок за 24 ч");
    let (tile_audio, val_audio, sub_audio) = make_stat_tile("Надиктовано аудио");
    let (tile_speed, val_speed, sub_speed) = make_stat_tile("Медиана stop → вставка");
    let (tile_local, val_local, sub_local) = make_stat_tile("Локальный GigaAM v3");

    grid.attach(&tile_count, 0, 0, 1, 1);
    grid.attach(&tile_audio, 1, 0, 1, 1);
    grid.attach(&tile_speed, 0, 1, 1, 1);
    grid.attach(&tile_local, 1, 1, 1, 1);
    page.append(&grid);

    // Shortcuts / Controls Card
    let tips_card = make_card();
    tips_card.append(&make_label("Управление", &["heading"]));
    tips_card.append(&make_label(
        "• Удержание Right Cmd (≥ 0.35 с) — обычная диктовка, отпускание вставляет текст.\n\
         • Двойное нажатие Right Cmd — режим свободных рук (синяя капсула), повторное нажатие завершает.\n\
         • Перетаскивание капсулы ЛКМ или клик ПКМ — перемещение по всем 8 позициям на краях экрана.",
        &["dim-label"],
    ));
    page.append(&tips_card);

    let service_active = Rc::new(RefCell::new(false));
    let refresh: Rc<dyn Fn()> = {
        let svc_badge = svc_badge.clone();
        let svc_details = svc_details.clone();
        let toggle_btn = toggle_btn.clone();
        let sidebar_status = sidebar_status.clone();
        let service_active = service_active.clone();
        let val_count = val_count.clone();
        let sub_count = sub_count.clone();
        let val_audio = val_audio.clone();
        let sub_audio = sub_audio.clone();
        let val_speed = val_speed.clone();
        let sub_speed = sub_speed.clone();
        let val_local = val_local.clone();
        let sub_local = sub_local.clone();
        Rc::new(move || {
            let st = stats::query_service_status();
            *service_active.borrow_mut() = st.active;
            svc_badge.remove_css_class("velo-pill-ok");
            svc_badge.remove_css_class("velo-pill-off");
            if st.active {
                svc_badge.set_text("● Активен");
                svc_badge.add_css_class("velo-pill-ok");
                toggle_btn.set_label("Остановить");
                let rss = st
                    .rss_mib
                    .map(|r| format!("{r:.0} МиБ RAM"))
                    .unwrap_or_else(|| "RAM н/д".into());
                let onnx_state = if !st.onnx_model_cached {
                    "модель не найдена (облачный режим)"
                } else if st.onnx_likely_loaded {
                    "GigaAM v3 загружена в RAM"
                } else {
                    "GigaAM v3 выгружена (режим экономии RAM)"
                };
                let pid_str = st.pid.map(|p| format!("PID {p}")).unwrap_or_default();
                svc_details.set_text(&format!("velo-native.service · {pid_str} · {rss} · {onnx_state}"));
                sidebar_status.set_text(&format!("● Активен · {rss}"));
                sidebar_status.remove_css_class("velo-pill-off");
                sidebar_status.add_css_class("velo-pill-ok");
            } else {
                svc_badge.set_text("○ Остановлен");
                svc_badge.add_css_class("velo-pill-off");
                toggle_btn.set_label("Запустить");
                svc_details.set_text(
                    "Служба velo-native.service не запущена. Нажми «Запустить», чтобы включить диктовку.",
                );
                sidebar_status.set_text("○ Остановлен");
                sidebar_status.remove_css_class("velo-pill-ok");
                sidebar_status.add_css_class("velo-pill-off");
            }

            let t = stats::load_timings();
            val_count.set_text(&t.today_count.to_string());
            sub_count.set_text(&format!(
                "За 7 дней: {} · всего: {}",
                t.week_count, t.total_count
            ));

            val_audio.set_text(&stats::format_duration(t.today_audio_seconds));
            sub_audio.set_text(&format!(
                "За 7 дней: {} · всего: {}",
                stats::format_duration(t.week_audio_seconds),
                stats::format_duration(t.total_audio_seconds)
            ));

            if let Some(ms) = t.median_delivery_ms {
                val_speed.set_text(&format!("{ms} мс"));
                sub_speed.set_text("От отпускания клавиши до вставки");
            } else {
                val_speed.set_text("—");
                sub_speed.set_text("Появится после первой диктовки");
            }

            if t.total_count > 0 {
                val_local.set_text(&format!("{:.0}%", t.local_percent()));
                sub_local.set_text(&format!(
                    "Бесплатно локально · авто-пропуск LLM: {}",
                    t.auto_skipped_count
                ));
            } else {
                val_local.set_text(if st.onnx_model_cached { "Готов" } else { "Нет модели" });
                sub_local.set_text("gigaam-v3-e2e-rnnt (INT8 ONNX CPU)");
            }
        })
    };

    {
        let r = refresh.clone();
        refresh_btn.connect_clicked(move |_| r());
    }
    {
        let r = refresh.clone();
        let msg = svc_msg.clone();
        restart_btn.connect_clicked(move |_| {
            match stats::systemctl_action("restart") {
                Ok(()) => msg.set_text("Служба перезапущена."),
                Err(err) => msg.set_text(&format!("Ошибка: {err}")),
            }
            r();
        });
    }
    {
        let r = refresh.clone();
        let msg = svc_msg.clone();
        let active = service_active.clone();
        toggle_btn.connect_clicked(move |_| {
            let act = if *active.borrow() { "stop" } else { "start" };
            match stats::systemctl_action(act) {
                Ok(()) => msg.set_text(if act == "start" {
                    "Служба запущена."
                } else {
                    "Служба остановлена."
                }),
                Err(err) => msg.set_text(&format!("Ошибка: {err}")),
            }
            r();
        });
    }
    demo_btn.connect_clicked(move |_| {
        if let Ok(exe) = env::current_exe() {
            let _ = Command::new(exe).arg("--demo").spawn();
        }
    });

    let scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vexpand(true)
        .hexpand(true)
        .child(&page)
        .build();
    OverviewTab {
        widget: scroll,
        refresh,
    }
}

// ---------------------------------------------------------------------------
// Tab 2: Detailed Statistics & OpenRouter Cost Charts
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum ChartMode {
    Activity,
    Spend,
}

struct StatsTab {
    widget: gtk::ScrolledWindow,
    refresh: Rc<dyn Fn()>,
}

const COLOR_LOCAL: (f64, f64, f64) = (0.30, 0.79, 0.50); // #4cc980
const COLOR_HYBRID: (f64, f64, f64) = (0.30, 0.64, 1.00); // #4da3ff
const COLOR_CLOUD: (f64, f64, f64) = (0.95, 0.60, 0.29); // #f2994a

fn cairo_rounded_rect(cr: &gtk::cairo::Context, x: f64, y: f64, w: f64, h: f64, r: f64) {
    let r = r.min(w / 2.0).min(h / 2.0).max(0.0);
    let pi = std::f64::consts::PI;
    cr.new_sub_path();
    cr.arc(x + w - r, y + r, r, -pi / 2.0, 0.0);
    cr.arc(x + w - r, y + h - r, r, 0.0, pi / 2.0);
    cr.arc(x + r, y + h - r, r, pi / 2.0, pi);
    cr.arc(x + r, y + r, r, pi, 1.5 * pi);
    cr.close_path();
}

#[allow(deprecated)]
fn widget_fg_rgb(widget: &impl IsA<gtk::Widget>) -> (f64, f64, f64) {
    let c = widget.style_context().color();
    (f64::from(c.red()), f64::from(c.green()), f64::from(c.blue()))
}

fn nice_ceil(max_val: f64) -> f64 {
    if max_val <= 0.0 {
        return 1.0;
    }
    let exp = max_val.log10().floor();
    let mag = 10f64.powf(exp);
    let norm = max_val / mag;
    let nice = if norm <= 1.0 {
        1.0
    } else if norm <= 2.0 {
        2.0
    } else if norm <= 2.5 {
        2.5
    } else if norm <= 5.0 {
        5.0
    } else {
        10.0
    };
    nice * mag
}

fn draw_distribution_bar(
    area: &gtk::DrawingArea,
    cr: &gtk::cairo::Context,
    width: i32,
    height: i32,
    summary: &stats::PeriodSummary,
) {
    let w = f64::from(width);
    let h = f64::from(height);
    if w <= 2.0 || h <= 2.0 {
        return;
    }
    let (fr, fg, fb) = widget_fg_rgb(area);
    let radius = (h / 2.0).min(8.0);
    cairo_rounded_rect(cr, 0.0, 0.0, w, h, radius);
    cr.set_source_rgba(fr, fg, fb, 0.10);
    let _ = cr.fill();

    if summary.total_count == 0 {
        return;
    }
    let total = summary.total_count as f64;
    let segments = [
        (summary.local_only_count, COLOR_LOCAL),
        (summary.hybrid_count, COLOR_HYBRID),
        (summary.cloud_stt_count, COLOR_CLOUD),
    ];

    let _ = cr.save();
    cairo_rounded_rect(cr, 0.0, 0.0, w, h, radius);
    cr.clip();

    let mut x = 0.0;
    for (count, (r, g, b)) in segments {
        if count == 0 {
            continue;
        }
        let seg_w = (count as f64 / total) * w;
        cr.set_source_rgb(r, g, b);
        cr.rectangle(x, 0.0, seg_w + 0.5, h);
        let _ = cr.fill();
        x += seg_w;
    }
    let _ = cr.restore();
}

fn chart_plot_bounds(width: f64, height: f64, mode: ChartMode) -> (f64, f64, f64, f64) {
    let left = match mode {
        ChartMode::Activity => 40.0,
        ChartMode::Spend => 64.0,
    };
    let right = (width - 12.0).max(left + 20.0);
    let top = 14.0;
    let bottom = (height - 26.0).max(top + 20.0);
    (left, top, right, bottom)
}

fn draw_daily_chart(
    area: &gtk::DrawingArea,
    cr: &gtk::cairo::Context,
    width: i32,
    height: i32,
    summary: &stats::PeriodSummary,
    mode: ChartMode,
    hovered_idx: Option<usize>,
) {
    let w = f64::from(width);
    let h = f64::from(height);
    if w < 60.0 || h < 60.0 {
        return;
    }
    let (fr, fg, fb) = widget_fg_rgb(area);
    let (left, top, right, bottom) = chart_plot_bounds(w, h, mode);
    let plot_w = right - left;
    let plot_h = bottom - top;

    cr.select_font_face(
        "Sans",
        gtk::cairo::FontSlant::Normal,
        gtk::cairo::FontWeight::Normal,
    );
    cr.set_font_size(11.0);

    let days = &summary.days;
    let max_raw = match mode {
        ChartMode::Activity => days.iter().map(|d| d.total_count).max().unwrap_or(0) as f64,
        ChartMode::Spend => days
            .iter()
            .map(|d| d.total_cost_usd())
            .fold(0.0_f64, f64::max),
    };

    if days.is_empty() || max_raw <= 0.0 {
        let msg = match mode {
            ChartMode::Activity => "Нет диктовок за выбранный период",
            ChartMode::Spend => "В этом периоде нет зафиксированных расходов OpenRouter",
        };
        cr.set_source_rgba(fr, fg, fb, 0.55);
        cr.set_font_size(13.0);
        if let Ok(ext) = cr.text_extents(msg) {
            cr.move_to((w - ext.width()) / 2.0, h / 2.0);
            let _ = cr.show_text(msg);
        }
        return;
    }

    let y_max = match mode {
        ChartMode::Activity => nice_ceil(max_raw.max(4.0)),
        ChartMode::Spend => nice_ceil(max_raw),
    };
    let grid_steps = 4usize;

    // Horizontal grid lines & Y axis labels
    for step in 0..=grid_steps {
        let frac = step as f64 / grid_steps as f64;
        let y = bottom - frac * plot_h;
        cr.set_source_rgba(fr, fg, fb, if step == 0 { 0.22 } else { 0.09 });
        cr.set_line_width(1.0);
        cr.move_to(left, y.round() + 0.5);
        cr.line_to(right, y.round() + 0.5);
        let _ = cr.stroke();

        let val = y_max * frac;
        let label = match mode {
            ChartMode::Activity => format!("{:.0}", val.round()),
            ChartMode::Spend => {
                if step == 0 {
                    "$0".to_string()
                } else {
                    stats::format_usd(val)
                }
            }
        };
        cr.set_source_rgba(fr, fg, fb, 0.62);
        if let Ok(ext) = cr.text_extents(&label) {
            cr.move_to(left - ext.width() - 8.0, y + ext.height() / 2.0);
            let _ = cr.show_text(&label);
        }
    }

    let n = days.len();
    let slot_w = plot_w / n as f64;
    let bar_w = (slot_w * 0.66).clamp(3.0, 34.0);

    for (idx, bucket) in days.iter().enumerate() {
        let cx = left + (idx as f64 + 0.5) * slot_w;
        let bx = cx - bar_w / 2.0;

        if hovered_idx == Some(idx) {
            cr.set_source_rgba(fr, fg, fb, 0.08);
            cairo_rounded_rect(cr, left + idx as f64 * slot_w + 1.0, top, (slot_w - 2.0).max(2.0), plot_h, 4.0);
            let _ = cr.fill();
        }

        let alpha = if hovered_idx.is_none() || hovered_idx == Some(idx) {
            0.95
        } else {
            0.55
        };

        let stacks: Vec<(f64, (f64, f64, f64))> = match mode {
            ChartMode::Activity => vec![
                (bucket.local_only_count as f64, COLOR_LOCAL),
                (bucket.hybrid_count as f64, COLOR_HYBRID),
                (bucket.cloud_stt_count as f64, COLOR_CLOUD),
            ],
            ChartMode::Spend => vec![
                (bucket.stt_cost_usd, COLOR_CLOUD),
                (bucket.edit_cost_usd, COLOR_HYBRID),
            ],
        };

        let mut cur_y = bottom;
        let non_zero_count = stacks.iter().filter(|(v, _)| *v > 0.0).count();
        let mut drawn_non_zero = 0usize;
        for (val, (r, g, b)) in stacks {
            if val <= 0.0 {
                continue;
            }
            drawn_non_zero += 1;
            let seg_h = ((val / y_max) * plot_h).max(2.0).min(cur_y - top);
            let seg_y = cur_y - seg_h;
            cr.set_source_rgba(r, g, b, alpha);
            if drawn_non_zero == non_zero_count && seg_h >= 4.0 {
                let rad = (bar_w / 3.0).min(4.0).min(seg_h / 2.0);
                cairo_rounded_rect(cr, bx, seg_y, bar_w, seg_h, rad);
                let _ = cr.fill();
                // Square off bottom edge when stacked on top of another segment
                if drawn_non_zero > 1 {
                    cr.rectangle(bx, cur_y - rad, bar_w, rad);
                    let _ = cr.fill();
                }
            } else {
                cr.rectangle(bx, seg_y, bar_w, seg_h);
                let _ = cr.fill();
            }
            cur_y = seg_y;
        }
    }

    // X-axis date labels (auto-spaced so labels never overlap)
    let min_label_px = 46.0;
    let step = ((min_label_px / slot_w).ceil() as usize).max(1);
    cr.set_source_rgba(fr, fg, fb, 0.62);
    for (idx, bucket) in days.iter().enumerate() {
        let is_last = idx + 1 == n;
        let show = idx % step == 0 || (is_last && (n - 1) % step >= step.div_ceil(2));
        if !show {
            continue;
        }
        let cx = left + (idx as f64 + 0.5) * slot_w;
        if let Ok(ext) = cr.text_extents(&bucket.label) {
            let lx = (cx - ext.width() / 2.0).clamp(left, right - ext.width());
            cr.move_to(lx, bottom + 17.0);
            let _ = cr.show_text(&bucket.label);
        }
    }
}

fn format_day_hover_text(bucket: &stats::DayBucket) -> String {
    let mut parts = vec![format!(
        "{:02}.{:02}.{}",
        bucket.day, bucket.month, bucket.year
    )];
    parts.push(format!("Диктовок: {}", bucket.total_count));
    if bucket.total_count > 0 {
        parts.push(format!(
            "лок. {} · STT+LLM {} · облачный STT {}",
            bucket.local_only_count, bucket.hybrid_count, bucket.cloud_stt_count
        ));
    }
    if bucket.total_cost_usd() > 0.0 {
        parts.push(format!(
            "OpenRouter: {} (STT {} · LLM {})",
            stats::format_usd(bucket.total_cost_usd()),
            stats::format_usd(bucket.stt_cost_usd),
            stats::format_usd(bucket.edit_cost_usd),
        ));
    } else {
        parts.push("OpenRouter: $0.00".to_string());
    }
    if bucket.audio_seconds > 0.0 {
        parts.push(format!("аудио: {}", stats::format_duration(bucket.audio_seconds)));
    }
    if bucket.unknown_cost_count > 0 {
        parts.push(format!("без цены: {}", bucket.unknown_cost_count));
    }
    parts.join("  ·  ")
}

fn default_hover_hint(summary: &stats::PeriodSummary) -> String {
    if summary.total_count == 0 {
        return "За выбранный период записей нет.".to_string();
    }
    let active_days = summary.days.iter().filter(|d| d.total_count > 0).count();
    let peak = summary.days.iter().max_by_key(|d| d.total_count);
    match peak {
        Some(p) if p.total_count > 0 => format!(
            "Активных дней: {active_days} · Пик: {} ({} дикт., {}) · Наведи на столбец для деталей",
            p.label,
            p.total_count,
            stats::format_usd(p.total_cost_usd())
        ),
        _ => "Наведи курсор на столбец дня для деталей".to_string(),
    }
}

fn make_legend_item(dot_class: &str, text: &str) -> (gtk::Box, gtk::Label) {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let dot = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    dot.add_css_class("velo-dot");
    dot.add_css_class(dot_class);
    dot.set_valign(gtk::Align::Center);
    let lbl = make_label(text, &["velo-stat-sub"]);
    lbl.set_wrap(false);
    row.append(&dot);
    row.append(&lbl);
    (row, lbl)
}

fn populate_breakdown_box(
    container: &gtk::Box,
    rows: &[stats::BreakdownRow],
    show_tokens: bool,
) {
    while let Some(child) = container.first_child() {
        container.remove(&child);
    }
    if rows.is_empty() {
        container.append(&make_label("Нет данных", &["dim-label"]));
        return;
    }
    for item in rows {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        row.add_css_class("velo-breakdown-row");
        let name = make_label(&item.label, &[]);
        name.set_hexpand(true);
        name.set_ellipsize(gtk::pango::EllipsizeMode::End);
        name.set_wrap(false);

        let mut meta = vec![format!("{}×", item.count)];
        if show_tokens && (item.prompt_tokens > 0 || item.completion_tokens > 0) {
            meta.push(format!(
                "{} ток.",
                stats::format_tokens(item.prompt_tokens + item.completion_tokens)
            ));
        }
        if item.cost_usd > 0.0 {
            meta.push(stats::format_usd(item.cost_usd));
        } else if item.unknown_cost_count > 0 {
            meta.push("цена н/д".to_string());
        } else {
            meta.push("$0.00".to_string());
        }
        let right = gtk::Label::new(Some(&meta.join(" · ")));
        right.set_xalign(1.0);
        right.add_css_class("dim-label");
        right.add_css_class("velo-mono");

        row.append(&name);
        row.append(&right);
        container.append(&row);
    }
}

fn build_stats_tab() -> StatsTab {
    let page = gtk::Box::new(gtk::Orientation::Vertical, 16);
    page.set_margin_top(22);
    page.set_margin_bottom(22);
    page.set_margin_start(24);
    page.set_margin_end(24);

    // Header + Period selector
    let header_row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    let title = make_label("Статистика и расходы", &["title-1"]);
    title.set_hexpand(true);

    let period_box = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    period_box.add_css_class("linked");
    let btn_7d = gtk::ToggleButton::with_label("7 дней");
    let btn_30d = gtk::ToggleButton::with_label("30 дней");
    let btn_all = gtk::ToggleButton::with_label("Всё время");
    btn_30d.set_group(Some(&btn_7d));
    btn_all.set_group(Some(&btn_7d));
    btn_30d.set_active(true);
    period_box.append(&btn_7d);
    period_box.append(&btn_30d);
    period_box.append(&btn_all);

    let refresh_btn = gtk::Button::from_icon_name("view-refresh-symbolic");
    refresh_btn.set_tooltip_text(Some("Перечитать статистику с диска"));

    header_row.append(&title);
    header_row.append(&period_box);
    header_row.append(&refresh_btn);
    page.append(&header_row);

    // 2x2 KPI tiles
    let grid = gtk::Grid::new();
    grid.set_row_spacing(12);
    grid.set_column_spacing(12);
    grid.set_row_homogeneous(true);
    grid.set_column_homogeneous(true);

    let make_stat_tile = |caption: &str| -> (gtk::Box, gtk::Label, gtk::Label) {
        let card = make_card();
        let cap = make_label(caption, &["dim-label"]);
        let val = make_label("—", &["velo-stat-value"]);
        let sub = make_label("", &["velo-stat-sub"]);
        card.append(&cap);
        card.append(&val);
        card.append(&sub);
        (card, val, sub)
    };

    let (tile_cost, val_cost, sub_cost) = make_stat_tile("Потрачено в OpenRouter");
    let (tile_local_only, val_local_only, sub_local_only) = make_stat_tile("Полностью локально");
    let (tile_api, val_api, sub_api) = make_stat_tile("Обращения к API");
    let (tile_volume, val_volume, sub_volume) = make_stat_tile("Диктовки и STT");

    grid.attach(&tile_cost, 0, 0, 1, 1);
    grid.attach(&tile_local_only, 1, 0, 1, 1);
    grid.attach(&tile_api, 0, 1, 1, 1);
    grid.attach(&tile_volume, 1, 1, 1, 1);
    page.append(&grid);

    // Local vs API Distribution Card
    let dist_card = make_card();
    dist_card.append(&make_label("Распределение: локально vs в API", &["heading"]));
    let dist_bar = gtk::DrawingArea::builder()
        .content_height(16)
        .hexpand(true)
        .build();
    dist_card.append(&dist_bar);

    let dist_legend = gtk::Box::new(gtk::Orientation::Horizontal, 16);
    let (leg_loc_box, leg_loc_lbl) = make_legend_item("velo-dot-local", "Полностью локально: 0");
    let (leg_hyb_box, leg_hyb_lbl) = make_legend_item("velo-dot-hybrid", "Локальный STT + LLM: 0");
    let (leg_cld_box, leg_cld_lbl) = make_legend_item("velo-dot-cloud", "Облачный STT: 0");
    dist_legend.append(&leg_loc_box);
    dist_legend.append(&leg_hyb_box);
    dist_legend.append(&leg_cld_box);
    dist_card.append(&dist_legend);
    page.append(&dist_card);

    // Daily Chart Card
    let chart_card = make_card();
    let chart_head = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    let chart_title = make_label("Динамика по дням", &["heading"]);
    chart_title.set_hexpand(true);

    let mode_box = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    mode_box.add_css_class("linked");
    let mode_activity_btn = gtk::ToggleButton::with_label("Локально vs API");
    let mode_spend_btn = gtk::ToggleButton::with_label("Расходы OpenRouter ($)");
    mode_spend_btn.set_group(Some(&mode_activity_btn));
    mode_activity_btn.set_active(true);
    mode_box.append(&mode_activity_btn);
    mode_box.append(&mode_spend_btn);
    chart_head.append(&chart_title);
    chart_head.append(&mode_box);
    chart_card.append(&chart_head);

    let hover_lbl = make_label("", &["velo-stat-sub"]);
    chart_card.append(&hover_lbl);

    let chart_area = gtk::DrawingArea::builder()
        .content_height(220)
        .hexpand(true)
        .build();
    chart_card.append(&chart_area);

    let chart_legend = gtk::Box::new(gtk::Orientation::Horizontal, 16);
    let (cl_a_box, cl_a_lbl) = make_legend_item("velo-dot-local", "Полностью локально");
    let (cl_b_box, cl_b_lbl) = make_legend_item("velo-dot-hybrid", "Локальный STT + LLM");
    let (cl_c_box, cl_c_lbl) = make_legend_item("velo-dot-cloud", "Облачный STT");
    chart_legend.append(&cl_a_box);
    chart_legend.append(&cl_b_box);
    chart_legend.append(&cl_c_box);
    chart_card.append(&chart_legend);
    page.append(&chart_card);

    // Breakdown Card (STT + Editor)
    let breakdown_card = make_card();
    breakdown_card.append(&make_label("Детализация по движкам и редактуре", &["heading"]));
    let cols = gtk::Box::new(gtk::Orientation::Horizontal, 24);
    cols.set_homogeneous(true);

    let stt_col = gtk::Box::new(gtk::Orientation::Vertical, 6);
    stt_col.append(&make_label("Распознавание речи (STT)", &["dim-label"]));
    let stt_list = gtk::Box::new(gtk::Orientation::Vertical, 2);
    stt_col.append(&stt_list);

    let edit_col = gtk::Box::new(gtk::Orientation::Vertical, 6);
    edit_col.append(&make_label("Редактура текста (LLM)", &["dim-label"]));
    let edit_list = gtk::Box::new(gtk::Orientation::Vertical, 2);
    edit_col.append(&edit_list);

    cols.append(&stt_col);
    cols.append(&edit_col);
    breakdown_card.append(&cols);

    let footnote = make_label("", &["velo-stat-sub"]);
    footnote.set_margin_top(6);
    breakdown_card.append(&footnote);
    page.append(&breakdown_card);

    // Reactive state
    let all_records: Rc<RefCell<Vec<stats::DictationRecord>>> = Rc::new(RefCell::new(Vec::new()));
    let current_period = Rc::new(Cell::new(stats::StatsPeriod::Days30));
    let current_mode = Rc::new(Cell::new(ChartMode::Activity));
    let current_summary: Rc<RefCell<stats::PeriodSummary>> =
        Rc::new(RefCell::new(stats::PeriodSummary::default()));
    let hovered_day: Rc<Cell<Option<usize>>> = Rc::new(Cell::new(None));

    // Cairo draw callbacks
    {
        let sum = current_summary.clone();
        dist_bar.set_draw_func(move |area, cr, w, h| {
            draw_distribution_bar(area, cr, w, h, &sum.borrow());
        });
    }
    {
        let sum = current_summary.clone();
        let mode = current_mode.clone();
        let hov = hovered_day.clone();
        chart_area.set_draw_func(move |area, cr, w, h| {
            draw_daily_chart(area, cr, w, h, &sum.borrow(), mode.get(), hov.get());
        });
    }

    // Hover motion controller for the daily chart
    {
        let motion = gtk::EventControllerMotion::new();
        let sum = current_summary.clone();
        let mode = current_mode.clone();
        let hov = hovered_day.clone();
        let area_ref = chart_area.clone();
        let hover_lbl_ref = hover_lbl.clone();
        motion.connect_motion(move |_, x, _| {
            let s = sum.borrow();
            if s.days.is_empty() {
                return;
            }
            let w = f64::from(area_ref.width());
            let h = f64::from(area_ref.height());
            let (left, _, right, _) = chart_plot_bounds(w, h, mode.get());
            let new_idx = if x >= left && x <= right {
                let slot_w = (right - left) / s.days.len() as f64;
                let idx = ((x - left) / slot_w).floor() as usize;
                Some(idx.min(s.days.len() - 1))
            } else {
                None
            };
            if hov.get() != new_idx {
                hov.set(new_idx);
                if let Some(i) = new_idx {
                    hover_lbl_ref.set_text(&format_day_hover_text(&s.days[i]));
                } else {
                    hover_lbl_ref.set_text(&default_hover_hint(&s));
                }
                area_ref.queue_draw();
            }
        });
        let sum_leave = current_summary.clone();
        let hov_leave = hovered_day.clone();
        let area_leave = chart_area.clone();
        let hover_lbl_leave = hover_lbl.clone();
        motion.connect_leave(move |_| {
            if hov_leave.get().is_some() {
                hov_leave.set(None);
                hover_lbl_leave.set_text(&default_hover_hint(&sum_leave.borrow()));
                area_leave.queue_draw();
            }
        });
        chart_area.add_controller(motion);
    }

    let update_chart_legend: Rc<dyn Fn()> = {
        let mode = current_mode.clone();
        let cl_a_box = cl_a_box.clone();
        let cl_a_lbl = cl_a_lbl.clone();
        let cl_b_lbl = cl_b_lbl.clone();
        let cl_c_lbl = cl_c_lbl.clone();
        Rc::new(move || match mode.get() {
            ChartMode::Activity => {
                cl_a_box.set_visible(true);
                cl_a_lbl.set_text("Полностью локально");
                cl_b_lbl.set_text("Локальный STT + LLM");
                cl_c_lbl.set_text("Облачный STT");
            }
            ChartMode::Spend => {
                cl_a_box.set_visible(false);
                cl_b_lbl.set_text("OpenRouter LLM-редактура");
                cl_c_lbl.set_text("OpenRouter STT");
            }
        })
    };

    let render_summary: Rc<dyn Fn()> = {
        let all_records = all_records.clone();
        let current_period = current_period.clone();
        let current_summary = current_summary.clone();
        let hovered_day = hovered_day.clone();
        let val_cost = val_cost.clone();
        let sub_cost = sub_cost.clone();
        let val_local_only = val_local_only.clone();
        let sub_local_only = sub_local_only.clone();
        let val_api = val_api.clone();
        let sub_api = sub_api.clone();
        let val_volume = val_volume.clone();
        let sub_volume = sub_volume.clone();
        let leg_loc_lbl = leg_loc_lbl.clone();
        let leg_hyb_lbl = leg_hyb_lbl.clone();
        let leg_cld_lbl = leg_cld_lbl.clone();
        let hover_lbl = hover_lbl.clone();
        let dist_bar = dist_bar.clone();
        let chart_area = chart_area.clone();
        let stt_list = stt_list.clone();
        let edit_list = edit_list.clone();
        let footnote = footnote.clone();
        let update_chart_legend = update_chart_legend.clone();
        Rc::new(move || {
            let now = stats::now_unix_secs();
            let s = stats::summarize_period(&all_records.borrow(), current_period.get(), now);
            hovered_day.set(None);

            val_cost.set_text(&stats::format_usd(s.total_cost_usd));
            let mut cost_sub = format!(
                "STT: {} · Редактура: {}",
                stats::format_usd(s.stt_cost_usd),
                stats::format_usd(s.edit_cost_usd),
            );
            if s.unknown_cost_count > 0 {
                cost_sub.push_str(&format!(" · {} без цены", s.unknown_cost_count));
            }
            sub_cost.set_text(&cost_sub);

            if s.total_count > 0 {
                val_local_only.set_text(&format!("{:.0}%", s.local_only_percent()));
                sub_local_only.set_text(&format!(
                    "{} из {} диктовок · 0 обращений к API",
                    s.local_only_count, s.total_count
                ));

                val_api.set_text(&format!("{:.0}%", s.api_involved_percent()));
                sub_api.set_text(&format!(
                    "Облачный STT: {} · Лок. STT + LLM: {}",
                    s.cloud_stt_count, s.hybrid_count
                ));

                val_volume.set_text(&s.total_count.to_string());
                let mut vol_parts = vec![format!("Локальный STT: {:.0}%", s.local_stt_percent())];
                if s.audio_entries_count > 0 {
                    vol_parts.push(format!(
                        "аудио: {}",
                        stats::format_duration(s.total_audio_seconds)
                    ));
                }
                if s.edit_prompt_tokens + s.edit_completion_tokens > 0 {
                    vol_parts.push(format!(
                        "LLM: {} ток.",
                        stats::format_tokens(s.edit_prompt_tokens + s.edit_completion_tokens)
                    ));
                }
                sub_volume.set_text(&vol_parts.join(" · "));

                let tot = s.total_count as f64;
                leg_loc_lbl.set_text(&format!(
                    "Полностью локально: {} ({:.0}%)",
                    s.local_only_count,
                    s.local_only_count as f64 / tot * 100.0
                ));
                leg_hyb_lbl.set_text(&format!(
                    "Локальный STT + LLM: {} ({:.0}%)",
                    s.hybrid_count,
                    s.hybrid_count as f64 / tot * 100.0
                ));
                leg_cld_lbl.set_text(&format!(
                    "Облачный STT: {} ({:.0}%)",
                    s.cloud_stt_count,
                    s.cloud_stt_count as f64 / tot * 100.0
                ));
            } else {
                val_local_only.set_text("—");
                sub_local_only.set_text("Нет диктовок за период");
                val_api.set_text("—");
                sub_api.set_text("Нет обращений к API");
                val_volume.set_text("0");
                sub_volume.set_text("Продиктуй фразу, чтобы увидеть статистику");
                leg_loc_lbl.set_text("Полностью локально: 0");
                leg_hyb_lbl.set_text("Локальный STT + LLM: 0");
                leg_cld_lbl.set_text("Облачный STT: 0");
            }

            hover_lbl.set_text(&default_hover_hint(&s));
            populate_breakdown_box(&stt_list, &s.stt_breakdown, false);
            populate_breakdown_box(&edit_list, &s.edit_breakdown, true);

            let mut src_parts = Vec::new();
            if s.native_count > 0 {
                src_parts.push(format!("velo-native: {}", s.native_count));
            }
            if s.legacy_count > 0 {
                src_parts.push(format!("архив costs.jsonl: {}", s.legacy_count));
            }
            let src_text = if src_parts.is_empty() {
                "Источники: timings.jsonl + архив costs.jsonl".to_string()
            } else {
                format!("Источники: {}", src_parts.join(" · "))
            };
            footnote.set_text(&format!(
                "{src_text}. Запросы без usage.cost (например, PlusVibe или сбои сети) отмечены отдельно."
            ));

            *current_summary.borrow_mut() = s;
            update_chart_legend();
            dist_bar.queue_draw();
            chart_area.queue_draw();
        })
    };

    let refresh: Rc<dyn Fn()> = {
        let all_records = all_records.clone();
        let render_summary = render_summary.clone();
        Rc::new(move || {
            *all_records.borrow_mut() = stats::load_all_records();
            render_summary();
        })
    };

    // Period toggle handlers
    for (btn, period) in [
        (&btn_7d, stats::StatsPeriod::Days7),
        (&btn_30d, stats::StatsPeriod::Days30),
        (&btn_all, stats::StatsPeriod::AllTime),
    ] {
        let p_cell = current_period.clone();
        let rs = render_summary.clone();
        btn.connect_toggled(move |b| {
            if b.is_active() {
                p_cell.set(period);
                rs();
            }
        });
    }

    // Chart mode toggle handlers
    for (btn, mode) in [
        (&mode_activity_btn, ChartMode::Activity),
        (&mode_spend_btn, ChartMode::Spend),
    ] {
        let m_cell = current_mode.clone();
        let ca = chart_area.clone();
        let ucl = update_chart_legend.clone();
        btn.connect_toggled(move |b| {
            if b.is_active() {
                m_cell.set(mode);
                ucl();
                ca.queue_draw();
            }
        });
    }

    {
        let r = refresh.clone();
        refresh_btn.connect_clicked(move |_| r());
    }

    let scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vexpand(true)
        .hexpand(true)
        .child(&page)
        .build();
    StatsTab {
        widget: scroll,
        refresh,
    }
}

// ---------------------------------------------------------------------------
// Tab 2: Searchable History + Quick Add to Glossary
// ---------------------------------------------------------------------------

struct HistoryJob {
    cancel: Arc<AtomicBool>,
}

#[derive(Clone)]
struct HistoryItem {
    entry: sessions::Entry,
    preview: String,
    search_blob: String,
}

struct HistoryTab {
    widget: gtk::Box,
    refresh: Rc<dyn Fn()>,
}

fn build_history_tab(
    window: &gtk::ApplicationWindow,
    root: PathBuf,
    on_glossary_changed: Rc<dyn Fn()>,
) -> HistoryTab {
    let outer = gtk::Box::new(gtk::Orientation::Vertical, 0);

    // Top search & action toolbar
    let toolbar = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    toolbar.set_margin_top(14);
    toolbar.set_margin_bottom(10);
    toolbar.set_margin_start(16);
    toolbar.set_margin_end(16);

    let search = gtk::SearchEntry::new();
    search.set_placeholder_text(Some("Поиск по тексту, дате или статусу…"));
    search.set_hexpand(true);
    let refresh_btn = gtk::Button::from_icon_name("view-refresh-symbolic");
    refresh_btn.set_tooltip_text(Some("Обновить историю"));
    toolbar.append(&search);
    toolbar.append(&refresh_btn);
    outer.append(&toolbar);

    let list = gtk::ListBox::new();
    list.set_selection_mode(gtk::SelectionMode::Single);
    list.set_show_separators(true);
    list.add_css_class("navigation-sidebar");
    let placeholder = gtk::Label::new(Some("Нет подходящих диктовок"));
    placeholder.set_margin_top(24);
    placeholder.add_css_class("dim-label");
    list.set_placeholder(Some(&placeholder));
    let sidebar = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .min_content_width(250)
        .vexpand(true)
        .child(&list)
        .build();

    let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
    content.set_margin_start(20);
    content.set_margin_end(20);
    content.set_margin_top(16);
    content.set_margin_bottom(16);

    let title = make_label("История диктовок", &["title-2"]);
    let details = make_label("", &["dim-label"]);
    let raw = gtk::CheckButton::with_label("Показать исходный текст (до редактуры)");
    raw.set_visible(false);

    let text_view = gtk::TextView::builder()
        .editable(false)
        .cursor_visible(false)
        .wrap_mode(gtk::WrapMode::WordChar)
        .left_margin(12)
        .right_margin(12)
        .top_margin(10)
        .bottom_margin(10)
        .build();
    let text_scroll = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .has_frame(true)
        .child(&text_view)
        .build();

    let message = make_label("", &[]);
    message.set_selectable(true);

    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let copy_btn = gtk::Button::with_label("Копировать");
    copy_btn.add_css_class("suggested-action");
    copy_btn.set_sensitive(false);
    let retry_btn = gtk::Button::with_label("Распознать снова");
    retry_btn.set_sensitive(false);
    let cancel_btn = gtk::Button::with_label("Отменить");
    cancel_btn.set_visible(false);
    let delete_btn = gtk::Button::from_icon_name("user-trash-symbolic");
    delete_btn.set_tooltip_text(Some("Удалить эту запись из истории"));
    delete_btn.set_sensitive(false);
    actions.append(&copy_btn);
    actions.append(&retry_btn);
    actions.append(&cancel_btn);
    actions.append(&delete_btn);

    let spinner = gtk::Spinner::new();
    spinner.set_visible(false);
    let activity = make_label("", &["dim-label"]);
    let progress = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    progress.append(&spinner);
    progress.append(&activity);

    // Quick add-to-glossary strip
    let quick_box = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let quick_src = gtk::Entry::new();
    quick_src.set_placeholder_text(Some("Ошибочное слово…"));
    quick_src.set_hexpand(true);
    let arrow = make_label("→", &["velo-arrow"]);
    let quick_dst = gtk::Entry::new();
    quick_dst.set_placeholder_text(Some("Правильный вариант…"));
    quick_dst.set_hexpand(true);
    let quick_add = gtk::Button::with_label("+ В словарь");
    quick_box.append(&quick_src);
    quick_box.append(&arrow);
    quick_box.append(&quick_dst);
    quick_box.append(&quick_add);

    content.append(&title);
    content.append(&details);
    content.append(&raw);
    content.append(&text_scroll);
    content.append(&message);
    content.append(&actions);
    content.append(&progress);
    content.append(&quick_box);

    let panes = gtk::Paned::builder()
        .orientation(gtk::Orientation::Horizontal)
        .start_child(&sidebar)
        .end_child(&content)
        .position(270)
        .shrink_start_child(false)
        .shrink_end_child(false)
        .resize_start_child(false)
        .vexpand(true)
        .build();
    outer.append(&panes);

    let all_items: Rc<RefCell<Vec<HistoryItem>>> = Rc::new(RefCell::new(Vec::new()));
    let visible_items: Rc<RefCell<Vec<HistoryItem>>> = Rc::new(RefCell::new(Vec::new()));
    let selected_text: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
    let active_job: Rc<RefCell<Option<HistoryJob>>> = Rc::new(RefCell::new(None));

    let select_row_idx: Rc<dyn Fn(Option<usize>)> = {
        let visible_items = visible_items.clone();
        let selected_text = selected_text.clone();
        let active_job = active_job.clone();
        let title = title.clone();
        let details = details.clone();
        let raw = raw.clone();
        let buffer = text_view.buffer();
        let message = message.clone();
        let copy_btn = copy_btn.clone();
        let retry_btn = retry_btn.clone();
        let delete_btn = delete_btn.clone();
        Rc::new(move |index: Option<usize>| {
            copy_btn.set_sensitive(false);
            raw.set_visible(false);
            retry_btn.set_sensitive(false);
            delete_btn.set_sensitive(false);
            selected_text.replace(None);
            message.set_text("");

            let items = visible_items.borrow();
            let Some(item) = index.and_then(|i| items.get(i)) else {
                title.set_text("История диктовок");
                details.set_text("Здесь появляются сохранённые диктовки Velo Native.");
                buffer.set_text("");
                return;
            };
            let entry = &item.entry;
            title.set_text(&format_date(&entry.id));
            delete_btn.set_sensitive(active_job.borrow().is_none());
            retry_btn.set_sensitive(
                entry.has_audio && !entry.has_result && active_job.borrow().is_none(),
            );
            let mut info = vec![entry_status(entry).to_owned()];
            for (key, label) in [("provider", "Сервис"), ("model", "Модель")] {
                if let Some(value) = entry
                    .recovery
                    .get(key)
                    .or_else(|| entry.report.get(key))
                    .and_then(|v| v.as_str())
                {
                    info.push(format!("{label}: {value}"));
                }
            }
            for (key, label) in [
                ("audio_seconds", "Запись"),
                ("stop_to_text_seconds", "Текст"),
                ("capture_end_to_result_seconds", "Доставка"),
            ] {
                if let Some(value) = entry
                    .recovery
                    .get(key)
                    .or_else(|| entry.report.get(key))
                    .and_then(|v| v.as_f64())
                {
                    info.push(format!("{label}: {value:.2} с"));
                }
            }
            details.set_text(&info.join(" · "));

            if entry.has_result {
                raw.set_visible(entry.path.join("edited.json").exists());
                let text = if raw.is_active() {
                    sessions::saved_raw_text(&entry.path)
                } else {
                    entry.text()
                };
                match text {
                    Ok(t) => {
                        buffer.set_text(&t);
                        copy_btn.set_sensitive(true);
                        selected_text.replace(Some(t));
                    }
                    Err(_) => {
                        buffer.set_text("");
                        message.set_text("Не удалось прочитать текст сессии.");
                    }
                }
            } else {
                buffer.set_text("");
                message.set_text(if entry.has_audio {
                    "Аудио сохранено. Можно нажать «Распознать снова»."
                } else {
                    "В этой сессии нет текста или аудио."
                });
            }
        })
    };

    let render_list: Rc<dyn Fn()> = {
        let list = list.clone();
        let search = search.clone();
        let all_items = all_items.clone();
        let visible_items = visible_items.clone();
        let select_row_idx = select_row_idx.clone();
        Rc::new(move || {
            let query = search.text().to_string().trim().to_lowercase();
            let selected_id = list.selected_row().and_then(|r| {
                visible_items
                    .borrow()
                    .get(r.index() as usize)
                    .map(|i| i.entry.id.clone())
            });
            list.unselect_all();
            while let Some(row) = list.row_at_index(0) {
                list.remove(&row);
            }
            let filtered: Vec<HistoryItem> = all_items
                .borrow()
                .iter()
                .filter(|item| query.is_empty() || item.search_blob.contains(&query))
                .cloned()
                .collect();
            for item in &filtered {
                let row = gtk::Box::new(gtk::Orientation::Vertical, 3);
                row.set_margin_top(9);
                row.set_margin_bottom(9);
                row.set_margin_start(12);
                row.set_margin_end(12);
                let head = gtk::Label::new(Some(&format_date(&item.entry.id)));
                head.set_xalign(0.0);
                head.set_ellipsize(gtk::pango::EllipsizeMode::End);
                let snippet = if item.preview.is_empty() {
                    entry_status(&item.entry).to_string()
                } else {
                    item.preview.clone()
                };
                let sub = gtk::Label::new(Some(&snippet));
                sub.set_xalign(0.0);
                sub.set_ellipsize(gtk::pango::EllipsizeMode::End);
                sub.add_css_class("dim-label");
                row.append(&head);
                row.append(&sub);
                list.append(&row);
            }
            let idx = selected_id
                .and_then(|id| filtered.iter().position(|i| i.entry.id == id))
                .unwrap_or(0);
            visible_items.replace(filtered);
            if let Some(row) = list.row_at_index(idx as i32) {
                list.select_row(Some(&row));
            } else {
                select_row_idx(None);
            }
        })
    };

    let refresh: Rc<dyn Fn()> = {
        let root = root.clone();
        let all_items = all_items.clone();
        let render_list = render_list.clone();
        let message = message.clone();
        Rc::new(move || {
            match sessions::list(&root, sessions::HISTORY_LIMIT) {
                Ok(entries) => {
                    let items = entries
                        .into_iter()
                        .map(|entry| {
                            let text = if entry.has_result {
                                entry.text().unwrap_or_default()
                            } else {
                                String::new()
                            };
                            let preview: String = text.chars().take(64).collect();
                            let search_blob = format!(
                                "{} {} {}",
                                format_date(&entry.id).to_lowercase(),
                                entry_status(&entry).to_lowercase(),
                                text.to_lowercase()
                            );
                            HistoryItem {
                                entry,
                                preview,
                                search_blob,
                            }
                        })
                        .collect();
                    all_items.replace(items);
                    render_list();
                }
                Err(_) => message.set_text("Не удалось открыть папку сессий."),
            }
        })
    };

    {
        let s = select_row_idx.clone();
        list.connect_row_selected(move |_, row| s(row.map(|r| r.index() as usize)));
    }
    {
        let s = select_row_idx.clone();
        let list = list.clone();
        raw.connect_toggled(move |_| s(list.selected_row().map(|r| r.index() as usize)));
    }
    {
        let rl = render_list.clone();
        search.connect_search_changed(move |_| rl());
    }
    {
        let r = refresh.clone();
        refresh_btn.connect_clicked(move |_| r());
    }
    {
        let selected_text = selected_text.clone();
        let message = message.clone();
        copy_btn.connect_clicked(move |_| {
            if let Some(text) = selected_text.borrow().as_ref() {
                message.set_text(if linux::copy_text(text).is_ok() {
                    "Текст скопирован в буфер обмена."
                } else {
                    "Не удалось скопировать текст. Проверь wl-copy."
                });
            }
        });
    }
    {
        let list = list.clone();
        let visible_items = visible_items.clone();
        let refresh = refresh.clone();
        let message = message.clone();
        delete_btn.connect_clicked(move |_| {
            let entry = list
                .selected_row()
                .and_then(|r| visible_items.borrow().get(r.index() as usize).cloned());
            if let Some(item) = entry {
                match sessions::delete_session(&item.entry.path) {
                    Ok(()) => refresh(),
                    Err(err) => message.set_text(&format!("Не удалось удалить: {err}")),
                }
            }
        });
    }
    {
        let quick_src = quick_src.clone();
        let quick_dst = quick_dst.clone();
        let message = message.clone();
        let on_glossary_changed = on_glossary_changed.clone();
        quick_add.connect_clicked(move |_| {
            let src = quick_src.text().to_string();
            let dst = quick_dst.text().to_string();
            let src = src.trim();
            let dst = dst.trim();
            if src.is_empty() || dst.is_empty() {
                message.set_text("Укажи оба поля: как распозналось и как правильно.");
                return;
            }
            let mut g = text_post::load_glossary(None);
            g.replacements.retain(|(s, _)| !s.eq_ignore_ascii_case(src));
            g.replacements.push((src.to_string(), dst.to_string()));
            match text_post::save_glossary(None, &g) {
                Ok(()) => {
                    quick_src.set_text("");
                    quick_dst.set_text("");
                    message.set_text(&format!("Добавлено в словарь: «{src}» → «{dst}»."));
                    on_glossary_changed();
                }
                Err(err) => message.set_text(&format!("Ошибка сохранения словаря: {err}")),
            }
        });
    }
    {
        let list = list.clone();
        let visible_items = visible_items.clone();
        let active_job = active_job.clone();
        let cancel_btn = cancel_btn.clone();
        let spinner = spinner.clone();
        let activity = activity.clone();
        let message = message.clone();
        let refresh = refresh.clone();
        let window_weak = window.downgrade();
        retry_btn.connect_clicked(move |btn| {
            if active_job.borrow().is_some() {
                return;
            }
            let Some(item) = list
                .selected_row()
                .and_then(|r| visible_items.borrow().get(r.index() as usize).cloned())
                .filter(|i| i.entry.has_audio && !i.entry.has_result)
            else {
                return;
            };
            let cancel = Arc::new(AtomicBool::new(false));
            active_job.replace(Some(HistoryJob {
                cancel: cancel.clone(),
            }));
            btn.set_sensitive(false);
            cancel_btn.set_visible(true);
            cancel_btn.set_sensitive(true);
            spinner.set_visible(true);
            spinner.start();
            activity.set_text("Распознаю сохранённое аудио…");
            message.set_text("");

            let (tx, rx) = mpsc::channel();
            let path = item.entry.path.clone();
            thread::spawn(move || {
                let res = recovery::run(&path, &cancel).map_err(|e| format!("{e:#}"));
                let _ = tx.send(res);
            });

            let active_job_cb = active_job.clone();
            let spinner_cb = spinner.clone();
            let cancel_btn_cb = cancel_btn.clone();
            let activity_cb = activity.clone();
            let message_cb = message.clone();
            let refresh_cb = refresh.clone();
            let win_cb = window_weak.clone();
            glib::timeout_add_local(Duration::from_millis(100), move || {
                let res = match rx.try_recv() {
                    Ok(r) => r,
                    Err(mpsc::TryRecvError::Empty) => return glib::ControlFlow::Continue,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        Err("Обработка прервалась.".into())
                    }
                };
                let _job = active_job_cb.take();
                spinner_cb.stop();
                if win_cb.upgrade().is_some_and(|w| w.is_visible()) {
                    spinner_cb.set_visible(false);
                    cancel_btn_cb.set_visible(false);
                    activity_cb.set_text("");
                    refresh_cb();
                    message_cb.set_text(match &res {
                        Ok(recovery::Outcome::Recovered) => "Текст восстановлен.",
                        Ok(recovery::Outcome::Cached) => "Использован сохранённый текст.",
                        Ok(recovery::Outcome::Cancelled) => "Обработка отменена.",
                        Err(e) => e,
                    });
                }
                glib::ControlFlow::Break
            });
        });
    }
    {
        let active_job = active_job.clone();
        let activity = activity.clone();
        cancel_btn.connect_clicked(move |btn| {
            if let Some(job) = active_job.borrow().as_ref() {
                job.cancel.store(true, Ordering::Relaxed);
                btn.set_sensitive(false);
                activity.set_text("Отмена запрошена…");
            }
        });
    }

    HistoryTab {
        widget: outer,
        refresh,
    }
}

// ---------------------------------------------------------------------------
// Tab 3: GUI Glossary Editor (~/.config/velo/glossary.json)
// ---------------------------------------------------------------------------

struct DictionaryTab {
    widget: gtk::ScrolledWindow,
    refresh: Rc<dyn Fn()>,
}

fn build_dictionary_tab() -> DictionaryTab {
    let page = gtk::Box::new(gtk::Orientation::Vertical, 16);
    page.set_margin_top(22);
    page.set_margin_bottom(22);
    page.set_margin_start(24);
    page.set_margin_end(24);

    page.append(&make_label("Словарь и автозамены", &["title-1"]));
    let path_str = text_post::default_glossary_path()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "~/.config/velo/glossary.json".into());
    page.append(&make_label(
        &format!("Изменения сохраняются в {path_str} и действуют со следующей диктовки без перезапуска."),
        &["dim-label"],
    ));

    let status_msg = make_label("", &["dim-label"]);

    // Replacements card
    let repl_card = make_card();
    repl_card.append(&make_label("Автозамены (работают локально и мгновенно)", &["heading"]));
    let repl_form = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let src_entry = gtk::Entry::new();
    src_entry.set_placeholder_text(Some("Как распозналось (напр. «на раст»)"));
    src_entry.set_hexpand(true);
    let dst_entry = gtk::Entry::new();
    dst_entry.set_placeholder_text(Some("Правильно (напр. «на Rust»)"));
    dst_entry.set_hexpand(true);
    let add_repl_btn = gtk::Button::with_label("Добавить");
    add_repl_btn.add_css_class("suggested-action");
    repl_form.append(&src_entry);
    repl_form.append(&make_label("→", &["velo-arrow"]));
    repl_form.append(&dst_entry);
    repl_form.append(&add_repl_btn);
    repl_card.append(&repl_form);

    let repl_list = gtk::ListBox::new();
    repl_list.set_selection_mode(gtk::SelectionMode::None);
    repl_list.set_show_separators(true);
    let repl_empty = make_label("Пока нет правил автозамены", &["dim-label"]);
    repl_empty.set_margin_top(12);
    repl_empty.set_margin_bottom(12);
    repl_list.set_placeholder(Some(&repl_empty));
    let repl_scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .min_content_height(180)
        .max_content_height(260)
        .has_frame(true)
        .child(&repl_list)
        .build();
    repl_card.append(&repl_scroll);
    page.append(&repl_card);

    // Terms card
    let terms_card = make_card();
    terms_card.append(&make_label(
        "Термины (подсказки для редактора и белый список латиницы в режиме «Авто»)",
        &["heading"],
    ));
    let term_form = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let term_entry = gtk::Entry::new();
    term_entry.set_placeholder_text(Some("Термин (напр. Antigravity, Wayland, Niri)"));
    term_entry.set_hexpand(true);
    let add_term_btn = gtk::Button::with_label("Добавить");
    term_form.append(&term_entry);
    term_form.append(&add_term_btn);
    terms_card.append(&term_form);

    let terms_flow = gtk::FlowBox::new();
    terms_flow.set_selection_mode(gtk::SelectionMode::None);
    terms_flow.set_row_spacing(6);
    terms_flow.set_column_spacing(6);
    terms_flow.set_max_children_per_line(8);
    terms_card.append(&terms_flow);
    page.append(&terms_card);
    page.append(&status_msg);

    let glossary_state: Rc<RefCell<Glossary>> = Rc::new(RefCell::new(Glossary::default()));
    let render_ref: Rc<RefCell<Option<Rc<dyn Fn()>>>> = Rc::new(RefCell::new(None));

    let persist_and_render = {
        let glossary_state = glossary_state.clone();
        let status_msg = status_msg.clone();
        let render_ref = render_ref.clone();
        Rc::new(move |msg: &str| {
            match text_post::save_glossary(None, &glossary_state.borrow()) {
                Ok(()) => status_msg.set_text(msg),
                Err(err) => status_msg.set_text(&format!("Ошибка сохранения словаря: {err}")),
            }
            if let Some(render) = render_ref.borrow().as_ref() {
                render();
            }
        })
    };

    let render: Rc<dyn Fn()> = {
        let glossary_state = glossary_state.clone();
        let repl_list = repl_list.clone();
        let terms_flow = terms_flow.clone();
        let persist_and_render = persist_and_render.clone();
        Rc::new(move || {
            while let Some(row) = repl_list.row_at_index(0) {
                repl_list.remove(&row);
            }
            while let Some(child) = terms_flow.first_child() {
                terms_flow.remove(&child);
            }

            let data = glossary_state.borrow().clone();
            let mut sorted_repl = data.replacements.clone();
            sorted_repl.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));
            for (src, dst) in sorted_repl {
                let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
                row.set_margin_top(6);
                row.set_margin_bottom(6);
                row.set_margin_start(10);
                row.set_margin_end(8);
                let lbl = gtk::Label::new(Some(&format!("{src}  →  {dst}")));
                lbl.set_xalign(0.0);
                lbl.set_hexpand(true);
                lbl.set_selectable(true);
                let del = gtk::Button::from_icon_name("user-trash-symbolic");
                del.add_css_class("flat");
                del.set_tooltip_text(Some("Удалить правило"));
                let st = glossary_state.clone();
                let pr = persist_and_render.clone();
                let src_key = src.clone();
                del.connect_clicked(move |_| {
                    st.borrow_mut().replacements.retain(|(s, _)| s != &src_key);
                    pr("Правило удалено и словарь сохранён.");
                });
                row.append(&lbl);
                row.append(&del);
                repl_list.append(&row);
            }

            for term in data.terms {
                let chip = gtk::Box::new(gtk::Orientation::Horizontal, 4);
                chip.add_css_class("velo-chip");
                let lbl = gtk::Label::new(Some(&term));
                let del = gtk::Button::with_label("×");
                del.add_css_class("velo-chip-remove");
                del.set_tooltip_text(Some("Удалить термин"));
                let st = glossary_state.clone();
                let pr = persist_and_render.clone();
                let term_key = term.clone();
                del.connect_clicked(move |_| {
                    st.borrow_mut().terms.retain(|t| t != &term_key);
                    pr("Термин удалён и словарь сохранён.");
                });
                chip.append(&lbl);
                chip.append(&del);
                terms_flow.insert(&chip, -1);
            }
        })
    };
    *render_ref.borrow_mut() = Some(render.clone());

    let refresh: Rc<dyn Fn()> = {
        let glossary_state = glossary_state.clone();
        let render = render.clone();
        Rc::new(move || {
            *glossary_state.borrow_mut() = text_post::load_glossary(None);
            render();
        })
    };

    {
        let src_entry = src_entry.clone();
        let dst_entry = dst_entry.clone();
        let st = glossary_state.clone();
        let pr = persist_and_render.clone();
        let status_msg = status_msg.clone();
        add_repl_btn.connect_clicked(move |_| {
            let s = src_entry.text().to_string();
            let d = dst_entry.text().to_string();
            let s = s.trim();
            let d = d.trim();
            if s.is_empty() || d.is_empty() {
                status_msg.set_text("Заполни оба поля для автозамены.");
                return;
            }
            {
                let mut g = st.borrow_mut();
                g.replacements.retain(|(k, _)| !k.eq_ignore_ascii_case(s));
                g.replacements.push((s.to_string(), d.to_string()));
            }
            src_entry.set_text("");
            dst_entry.set_text("");
            pr("Автозамена добавлена и сохранена.");
        });
    }
    {
        let term_entry = term_entry.clone();
        let st = glossary_state.clone();
        let pr = persist_and_render.clone();
        let status_msg = status_msg.clone();
        add_term_btn.connect_clicked(move |_| {
            let t = term_entry.text().to_string();
            let t = t.trim();
            if t.is_empty() {
                status_msg.set_text("Введи термин.");
                return;
            }
            {
                let mut g = st.borrow_mut();
                if !g.terms.iter().any(|x| x.eq_ignore_ascii_case(t)) {
                    g.terms.push(t.to_string());
                }
            }
            term_entry.set_text("");
            pr("Термин добавлен и сохранён.");
        });
    }

    let scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vexpand(true)
        .hexpand(true)
        .child(&page)
        .build();

    DictionaryTab {
        widget: scroll,
        refresh,
    }
}

// ---------------------------------------------------------------------------
// Tab 4: Full Settings
// ---------------------------------------------------------------------------

struct SettingsTab {
    widget: gtk::ScrolledWindow,
    refresh: Rc<dyn Fn()>,
}

fn build_settings_tab(settings_path: PathBuf, on_service_changed: Rc<dyn Fn()>) -> SettingsTab {
    let page = gtk::Box::new(gtk::Orientation::Vertical, 16);
    page.set_margin_top(22);
    page.set_margin_bottom(22);
    page.set_margin_start(24);
    page.set_margin_end(24);

    page.append(&make_label("Настройки Velo", &["title-1"]));

    // Card 1: Provider & Polish
    let stt_card = make_card();
    stt_card.append(&make_label("Распознавание и редактура", &["heading"]));
    let provider_dd = gtk::DropDown::from_strings(&[
        "Автоматически (GigaAM → облако)",
        "Только локально (GigaAM v3)",
        "Только OpenRouter",
        "Только PlusVibe",
    ]);
    let provider_desc = make_label("", &["dim-label"]);
    let polish_dd = gtk::DropDown::from_strings(&[
        "Редактура: выключена",
        "Редактура: Авто (длинные или сложные фразы)",
        "Редактура: всегда",
    ]);
    stt_card.append(&provider_dd);
    stt_card.append(&provider_desc);
    stt_card.append(&polish_dd);
    page.append(&stt_card);

    // Card 2: Capsule & Hotkey
    let ui_card = make_card();
    ui_card.append(&make_label("Капсула и двойное нажатие", &["heading"]));
    let pos_labels: Vec<&str> = CAPSULE_LABELS.iter().map(|(_, l)| *l).collect();
    let pos_dd = gtk::DropDown::from_strings(&pos_labels);
    let pos_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    pos_dd.set_hexpand(true);
    let preview_btn = gtk::Button::with_label("Превью капсулы");
    pos_row.append(&pos_dd);
    pos_row.append(&preview_btn);
    ui_card.append(&make_label("Позиция капсулы на краю экрана", &["dim-label"]));
    ui_card.append(&pos_row);

    let timing_grid = gtk::Grid::new();
    timing_grid.set_row_spacing(8);
    timing_grid.set_column_spacing(12);
    let tap_spin = gtk::SpinButton::with_range(100.0, 1500.0, 25.0);
    let dbl_spin = gtk::SpinButton::with_range(0.0, 1500.0, 25.0);
    timing_grid.attach(&make_label("Макс. короткий тап (мс)", &[]), 0, 0, 1, 1);
    timing_grid.attach(&tap_spin, 1, 0, 1, 1);
    timing_grid.attach(
        &make_label("Окно двойного нажатия (мс, 0 = выкл)", &[]),
        0,
        1,
        1,
        1,
    );
    timing_grid.attach(&dbl_spin, 1, 1, 1, 1);
    ui_card.append(&timing_grid);
    page.append(&ui_card);

    // Card 3: Local ONNX memory
    let mem_card = make_card();
    mem_card.append(&make_label("Память локальной модели (GigaAM v3 ONNX)", &["heading"]));
    let idle_labels: Vec<&str> = IDLE_PRESETS.iter().map(|(_, l)| *l).collect();
    let idle_dd = gtk::DropDown::from_strings(&idle_labels);
    mem_card.append(&idle_dd);
    page.append(&mem_card);

    let msg_lbl = make_label("", &[]);
    msg_lbl.set_selectable(true);
    let env_lbl = make_label("", &["dim-label"]);

    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    actions.set_halign(gtk::Align::End);
    let save_btn = gtk::Button::with_label("Сохранить");
    let save_restart_btn = gtk::Button::with_label("Сохранить и перезапустить сервис");
    save_restart_btn.add_css_class("suggested-action");
    actions.append(&save_btn);
    actions.append(&save_restart_btn);

    let path_lbl = make_label(&settings_path.to_string_lossy(), &["dim-label"]);
    path_lbl.set_selectable(true);

    page.append(&env_lbl);
    page.append(&msg_lbl);
    page.append(&actions);
    page.append(&path_lbl);

    let refresh: Rc<dyn Fn()> = {
        let settings_path = settings_path.clone();
        let provider_dd = provider_dd.clone();
        let provider_desc = provider_desc.clone();
        let polish_dd = polish_dd.clone();
        let pos_dd = pos_dd.clone();
        let tap_spin = tap_spin.clone();
        let dbl_spin = dbl_spin.clone();
        let idle_dd = idle_dd.clone();
        let env_lbl = env_lbl.clone();
        Rc::new(move || {
            let cfg = Config::load(&settings_path).unwrap_or_default();
            if let Some(i) = Provider::ALL.iter().position(|&p| p == cfg.provider) {
                provider_dd.set_selected(i as u32);
            }
            provider_desc.set_text(cfg.provider.description());
            if let Some(i) = PolishMode::ALL.iter().position(|&p| p == cfg.polish) {
                polish_dd.set_selected(i as u32);
            }
            if let Some(i) = CAPSULE_LABELS
                .iter()
                .position(|(p, _)| *p == cfg.capsule_position)
            {
                pos_dd.set_selected(i as u32);
            }
            tap_spin.set_value(cfg.tap_max_ms as f64);
            dbl_spin.set_value(cfg.double_tap_ms as f64);
            let idle_idx = IDLE_PRESETS
                .iter()
                .position(|(s, _)| *s == cfg.idle_unload_seconds)
                .unwrap_or(2);
            idle_dd.set_selected(idle_idx as u32);

            let mut notices = Vec::new();
            if settings::environment_override().ok().flatten().is_some() {
                notices.push("VELO_PROVIDER задан в окружении и имеет приоритет над файлом.");
            }
            if settings::environment_value("VELO_POLISH")
                .ok()
                .flatten()
                .is_some()
            {
                notices.push("VELO_POLISH задан в окружении и имеет приоритет над файлом.");
            }
            env_lbl.set_text(&notices.join("\n"));
        })
    };

    {
        let provider_desc = provider_desc.clone();
        provider_dd.connect_selected_notify(move |dd| {
            let p = Provider::ALL
                .get(dd.selected() as usize)
                .copied()
                .unwrap_or_default();
            provider_desc.set_text(p.description());
        });
    }

    let collect_and_save = {
        let settings_path = settings_path.clone();
        let provider_dd = provider_dd.clone();
        let polish_dd = polish_dd.clone();
        let pos_dd = pos_dd.clone();
        let tap_spin = tap_spin.clone();
        let dbl_spin = dbl_spin.clone();
        let idle_dd = idle_dd.clone();
        Rc::new(move || -> Result<()> {
            let cfg = Config {
                provider: Provider::ALL
                    .get(provider_dd.selected() as usize)
                    .copied()
                    .unwrap_or_default(),
                polish: PolishMode::ALL
                    .get(polish_dd.selected() as usize)
                    .copied()
                    .unwrap_or_default(),
                capsule_position: CAPSULE_LABELS
                    .get(pos_dd.selected() as usize)
                    .map(|(p, _)| *p)
                    .unwrap_or_default(),
                tap_max_ms: tap_spin.value().round() as u64,
                double_tap_ms: dbl_spin.value().round() as u64,
                idle_unload_seconds: IDLE_PRESETS
                    .get(idle_dd.selected() as usize)
                    .map(|(s, _)| *s)
                    .unwrap_or(300),
            };
            cfg.save(&settings_path)
        })
    };

    {
        let save = collect_and_save.clone();
        let msg_lbl = msg_lbl.clone();
        save_btn.connect_clicked(move |_| match save() {
            Ok(()) => msg_lbl.set_text(
                "Сохранено. Провайдер и редактура действуют сразу; для капсулы/таймеров нажми «Перезапустить сервис».",
            ),
            Err(err) => msg_lbl.set_text(&format!("Ошибка сохранения: {err}")),
        });
    }
    {
        let save = collect_and_save.clone();
        let msg_lbl = msg_lbl.clone();
        let on_service_changed = on_service_changed.clone();
        save_restart_btn.connect_clicked(move |_| match save() {
            Ok(()) => match stats::systemctl_action("restart") {
                Ok(()) => {
                    msg_lbl.set_text("Настройки сохранены, служба velo-native.service перезапущена.");
                    on_service_changed();
                }
                Err(err) => msg_lbl.set_text(&format!(
                    "Настройки сохранены, но перезапуск не удался: {err}"
                )),
            },
            Err(err) => msg_lbl.set_text(&format!("Ошибка сохранения: {err}")),
        });
    }
    preview_btn.connect_clicked(move |_| {
        if let Ok(exe) = env::current_exe() {
            let _ = Command::new(exe).arg("--demo").spawn();
        }
    });

    let scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vexpand(true)
        .hexpand(true)
        .child(&page)
        .build();

    SettingsTab {
        widget: scroll,
        refresh,
    }
}

// ---------------------------------------------------------------------------
// Main Unified Window Entrypoint
// ---------------------------------------------------------------------------

fn build_window(
    app: &gtk::Application,
    sessions_root: &Path,
    settings_path: &Path,
    initial_tab: &str,
) -> gtk::ApplicationWindow {
    install_css();
    let window = gtk::ApplicationWindow::builder()
        .application(app)
        .title("Velo")
        .default_width(980)
        .default_height(650)
        .icon_name("velo")
        .build();

    let header = gtk::HeaderBar::new();
    let header_title = gtk::Label::new(Some("Velo"));
    header_title.add_css_class("heading");
    header.set_title_widget(Some(&header_title));
    window.set_titlebar(Some(&header));

    let root_box = gtk::Box::new(gtk::Orientation::Horizontal, 0);

    // Left navigation rail
    let nav = gtk::Box::new(gtk::Orientation::Vertical, 6);
    nav.add_css_class("velo-sidebar");
    nav.set_size_request(205, -1);

    let brand = make_label("Velo", &["velo-brand"]);
    brand.set_margin_start(8);
    let sub = make_label("Нативный голосовой ввод", &["dim-label"]);
    sub.set_margin_start(8);
    sub.set_margin_bottom(14);
    nav.append(&brand);
    nav.append(&sub);

    let nav_items: [(&str, &str, &str); 5] = [
        ("overview", "go-home-symbolic", "Обзор"),
        ("stats", "utilities-system-monitor-symbolic", "Статистика"),
        ("history", "document-open-recent-symbolic", "История"),
        ("dictionary", "accessories-dictionary-symbolic", "Словарь"),
        ("settings", "preferences-system-symbolic", "Настройки"),
    ];

    let mut nav_buttons: Vec<(&'static str, gtk::Button)> = Vec::new();
    for (id, icon, label) in nav_items {
        let btn_content = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        let img = gtk::Image::from_icon_name(icon);
        let lbl = gtk::Label::new(Some(label));
        lbl.set_xalign(0.0);
        btn_content.append(&img);
        btn_content.append(&lbl);
        let btn = gtk::Button::builder().child(&btn_content).build();
        btn.add_css_class("velo-nav-btn");
        nav.append(&btn);
        nav_buttons.push((id, btn));
    }

    let spacer = gtk::Box::new(gtk::Orientation::Vertical, 0);
    spacer.set_vexpand(true);
    nav.append(&spacer);

    let sidebar_status = make_label("", &["velo-stat-sub"]);
    sidebar_status.set_margin_start(8);
    nav.append(&sidebar_status);

    // Right Stack with all 5 views
    let stack = gtk::Stack::new();
    stack.set_transition_type(gtk::StackTransitionType::Crossfade);
    stack.set_transition_duration(120);
    stack.set_hexpand(true);
    stack.set_vexpand(true);

    let overview = build_overview_tab(sidebar_status.clone());
    let stats_tab = build_stats_tab();
    let dictionary = build_dictionary_tab();
    let history = build_history_tab(&window, sessions_root.to_path_buf(), dictionary.refresh.clone());
    let settings_tab = build_settings_tab(settings_path.to_path_buf(), overview.refresh.clone());

    stack.add_named(&overview.widget, Some("overview"));
    stack.add_named(&stats_tab.widget, Some("stats"));
    stack.add_named(&history.widget, Some("history"));
    stack.add_named(&dictionary.widget, Some("dictionary"));
    stack.add_named(&settings_tab.widget, Some("settings"));

    let nav_buttons_rc = Rc::new(nav_buttons);
    let switch_tab: Rc<dyn Fn(&str)> = {
        let stack = stack.clone();
        let nav_buttons = nav_buttons_rc.clone();
        let r_over = overview.refresh.clone();
        let r_stat = stats_tab.refresh.clone();
        let r_hist = history.refresh.clone();
        let r_dict = dictionary.refresh.clone();
        let r_sett = settings_tab.refresh.clone();
        Rc::new(move |tab: &str| {
            stack.set_visible_child_name(tab);
            for (id, btn) in nav_buttons.iter() {
                if *id == tab {
                    btn.add_css_class("active");
                } else {
                    btn.remove_css_class("active");
                }
            }
            match tab {
                "overview" => r_over(),
                "stats" => r_stat(),
                "history" => r_hist(),
                "dictionary" => r_dict(),
                "settings" => r_sett(),
                _ => {}
            }
        })
    };

    for (id, btn) in nav_buttons_rc.iter() {
        let sw = switch_tab.clone();
        let target = *id;
        btn.connect_clicked(move |_| sw(target));
    }

    root_box.append(&nav);
    root_box.append(&stack);
    window.set_child(Some(&root_box));

    // Initial populate
    (overview.refresh)();
    (stats_tab.refresh)();
    (dictionary.refresh)();
    (settings_tab.refresh)();
    (history.refresh)();
    switch_tab(initial_tab);

    window.present();
    window
}

pub fn run(initial_tab: Option<&str>) -> Result<()> {
    let sessions_root = sessions::root()?;
    let settings_path = settings::path()?;
    let tab = initial_tab.unwrap_or("overview").to_string();
    let app = gtk::Application::builder()
        .application_id("org.frozelo.Velo.App")
        .build();
    app.connect_activate(move |app| {
        if let Some(window) = app.active_window() {
            window.present();
        } else {
            build_window(app, &sessions_root, &settings_path, &tab);
        }
    });
    app.run_with_args::<&str>(&[]);
    Ok(())
}
