use crate::{
    Event, Phase, SessionControl,
    settings::{self, CapsulePosition},
};
use gtk::{glib, prelude::*};
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};
use std::{
    cell::{Cell, RefCell},
    env,
    rc::Rc,
    sync::{atomic::Ordering, mpsc::Receiver},
    time::{Duration, Instant},
};

const BAR_COUNT: usize = 7;
const BAR_WEIGHTS: [f64; BAR_COUNT] = [0.48, 0.72, 0.92, 1.0, 0.92, 0.72, 0.48];
const DEFAULT_MARGIN_PX: i32 = 24;
const DRAG_THRESHOLD_PX: f64 = 28.0;
const DRAG_STEP_COOLDOWN: Duration = Duration::from_millis(260);

#[derive(Clone, Copy)]
struct MeterState {
    bars: [f32; BAR_COUNT],
    smoothed: f32,
}

impl Default for MeterState {
    fn default() -> Self {
        Self {
            bars: [0.0; BAR_COUNT],
            smoothed: 0.0,
        }
    }
}

impl MeterState {
    fn push(&mut self, target: f32) {
        // Fast attack so syllables pop immediately, gentle decay so pauses feel calm.
        let alpha = if target > self.smoothed { 0.55 } else { 0.22 };
        self.smoothed += (target - self.smoothed) * alpha;
        // Shift outward from center so the waveform ripples organically.
        let mid = BAR_COUNT / 2;
        for i in 0..mid {
            self.bars[i] = self.bars[i + 1];
        }
        for i in (mid + 1..BAR_COUNT).rev() {
            self.bars[i] = self.bars[i - 1];
        }
        self.bars[mid] = self.smoothed;
    }

    fn reset(&mut self) {
        self.smoothed = 0.0;
        self.bars = [0.0; BAR_COUNT];
    }
}

fn capsule_margin() -> i32 {
    env::var("VELO_CAPSULE_MARGIN")
        .ok()
        .and_then(|v| v.trim().parse::<i32>().ok())
        .map(|m| m.clamp(0, 200))
        .unwrap_or(DEFAULT_MARGIN_PX)
}

fn apply_capsule_position(window: &gtk::ApplicationWindow, pos: CapsulePosition, margin: i32) {
    let (top, bottom, left, right) = match pos {
        CapsulePosition::TopLeft => (true, false, true, false),
        CapsulePosition::TopCenter => (true, false, false, false),
        CapsulePosition::TopRight => (true, false, false, true),
        CapsulePosition::LeftCenter => (false, false, true, false),
        CapsulePosition::RightCenter => (false, false, false, true),
        CapsulePosition::BottomLeft => (false, true, true, false),
        CapsulePosition::BottomCenter => (false, true, false, false),
        CapsulePosition::BottomRight => (false, true, false, true),
    };
    window.set_anchor(Edge::Top, top);
    window.set_anchor(Edge::Bottom, bottom);
    window.set_anchor(Edge::Left, left);
    window.set_anchor(Edge::Right, right);
    window.set_margin(Edge::Top, if top { margin } else { 0 });
    window.set_margin(Edge::Bottom, if bottom { margin } else { 0 });
    window.set_margin(Edge::Left, if left { margin } else { 0 });
    window.set_margin(Edge::Right, if right { margin } else { 0 });
    window.queue_resize();
}

fn configure_layer_shell(
    window: &gtk::ApplicationWindow,
    initial_pos: CapsulePosition,
    margin: i32,
) -> bool {
    if !gtk4_layer_shell::is_supported() {
        return false;
    }
    window.init_layer_shell();
    window.set_namespace(Some("velo-capsule"));
    window.set_layer(Layer::Overlay);
    window.set_keyboard_mode(KeyboardMode::None);
    window.set_exclusive_zone(-1);
    apply_capsule_position(window, initial_pos, margin);
    true
}

fn build_position_popover(
    parent: &gtk::Box,
    current_pos: Rc<Cell<CapsulePosition>>,
    on_select: Rc<dyn Fn(CapsulePosition)>,
) -> (gtk::Popover, Rc<RefCell<Vec<(CapsulePosition, gtk::Button)>>>) {
    let popover = gtk::Popover::new();
    popover.set_parent(parent);
    popover.set_has_arrow(true);
    popover.set_autohide(true);
    popover.add_css_class("pos-popover");

    let grid = gtk::Grid::new();
    grid.set_row_spacing(4);
    grid.set_column_spacing(4);
    grid.set_margin_top(6);
    grid.set_margin_bottom(6);
    grid.set_margin_start(6);
    grid.set_margin_end(6);

    let items: [(CapsulePosition, &str, &str); 8] = [
        (CapsulePosition::TopLeft, "↖", "Сверху слева"),
        (CapsulePosition::TopCenter, "↑", "Сверху по центру"),
        (CapsulePosition::TopRight, "↗", "Сверху справа"),
        (CapsulePosition::LeftCenter, "←", "Слева по центру"),
        (CapsulePosition::RightCenter, "→", "Справа по центру"),
        (CapsulePosition::BottomLeft, "↙", "Снизу слева"),
        (CapsulePosition::BottomCenter, "↓", "Снизу по центру"),
        (CapsulePosition::BottomRight, "↘", "Снизу справа"),
    ];

    let buttons: Rc<RefCell<Vec<(CapsulePosition, gtk::Button)>>> =
        Rc::new(RefCell::new(Vec::new()));
    for (pos, glyph, tip) in items {
        let (col, row) = pos.grid_coords();
        let btn = gtk::Button::with_label(glyph);
        btn.add_css_class("pos-btn");
        btn.set_tooltip_text(Some(tip));
        btn.set_focusable(false);
        if pos == current_pos.get() {
            btn.add_css_class("active");
        }
        let select_cb = on_select.clone();
        let pop_ref = popover.clone();
        btn.connect_clicked(move |_| {
            select_cb(pos);
            pop_ref.popdown();
        });
        grid.attach(&btn, col, row, 1, 1);
        buttons.borrow_mut().push((pos, btn));
    }

    let center_dot = gtk::Label::new(Some("•"));
    center_dot.add_css_class("pos-center");
    grid.attach(&center_dot, 1, 1, 1, 1);

    popover.set_child(Some(&grid));
    (popover, buttons)
}

pub fn run(receiver: Receiver<Event>, demo: bool) {
    let mut builder = gtk::Application::builder().application_id("org.frozelo.Velo.Native");
    if demo {
        builder = builder.flags(gtk::gio::ApplicationFlags::NON_UNIQUE);
    }
    let app = builder.build();
    let receiver = Rc::new(receiver);
    app.connect_activate(move |app| {
        let window = gtk::ApplicationWindow::builder()
            .application(app)
            .title("Velo Native")
            .decorated(false)
            .resizable(false)
            .build();
        window.add_css_class("velo-native");

        let margin = capsule_margin();
        let current_pos = Rc::new(Cell::new(settings::effective_capsule_position()));
        let layer_active = configure_layer_shell(&window, current_pos.get(), margin);
        if layer_active {
            eprintln!(
                "Velo native UI: Wayland layer-shell overlay active (position={})",
                current_pos.get().as_str()
            );
        } else {
            eprintln!("Velo native UI: layer-shell unavailable; using standard floating window");
        }

        let css = gtk::CssProvider::new();
        css.load_from_data(
            "window.velo-native { background: transparent; }
             .capsule {
                 background: alpha(#141519, .88);
                 border: 1px solid alpha(#ffffff, .13);
                 border-radius: 999px;
                 padding: 5px 8px 5px 11px;
             }
             .capsule.locked {
                 border-color: alpha(#61b8f5, .58);
             }
             .capsule.ready {
                 border-color: alpha(#5cd68d, .45);
             }
             .capsule.error {
                 border-color: alpha(#e66e63, .60);
             }
             .lock-icon {
                 color: #61b8f5;
                 margin-right: 1px;
             }
             button.cancel-btn {
                 background: transparent;
                 border: none;
                 box-shadow: none;
                 color: #8f929b;
                 min-width: 22px;
                 min-height: 22px;
                 padding: 0;
                 border-radius: 999px;
             }
             button.cancel-btn:hover {
                 background: alpha(#ffffff, .12);
                 color: #ffffff;
             }
             popover.pos-popover > contents {
                 background: alpha(#18191e, .95);
                 border: 1px solid alpha(#ffffff, .15);
                 border-radius: 12px;
                 padding: 2px;
             }
             button.pos-btn {
                 background: alpha(#ffffff, .06);
                 border: 1px solid transparent;
                 color: #c8cbd4;
                 min-width: 28px;
                 min-height: 26px;
                 padding: 0;
                 border-radius: 7px;
                 font-size: 13px;
             }
             button.pos-btn:hover {
                 background: alpha(#ffffff, .16);
                 color: #ffffff;
             }
             button.pos-btn.active {
                 background: alpha(#61b8f5, .24);
                 border-color: alpha(#61b8f5, .65);
                 color: #8fd0ff;
             }
             .pos-center {
                 color: alpha(#ffffff, .25);
             }",
        );
        gtk::style_context_add_provider_for_display(
            &gtk::gdk::Display::default().expect("GTK display"),
            &css,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );

        let container = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        container.add_css_class("capsule");

        let lock_icon = gtk::Image::from_icon_name("changes-prevent-symbolic");
        lock_icon.set_pixel_size(12);
        lock_icon.add_css_class("lock-icon");
        lock_icon.set_visible(false);
        container.append(&lock_icon);

        let activity = gtk::DrawingArea::builder()
            .content_width(54)
            .content_height(24)
            .build();
        if layer_active {
            activity.set_cursor_from_name(Some("grab"));
            activity.set_tooltip_text(Some(
                "Перетащи к краю экрана или нажми ПКМ для выбора позиции",
            ));
        }

        let phase = Rc::new(Cell::new(Phase::Idle));
        let meter = Rc::new(RefCell::new(MeterState::default()));
        let draw_phase = phase.clone();
        let draw_meter = meter.clone();
        let started = Instant::now();
        activity.set_draw_func(move |_, cr, width, height| {
            let phase = draw_phase.get();
            let state = *draw_meter.borrow();
            let elapsed = started.elapsed().as_secs_f64();
            let mid_y = f64::from(height) / 2.0;
            let mid_x = f64::from(width) / 2.0;
            let spacing = 6.5;

            match phase {
                Phase::Error => cr.set_source_rgb(0.90, 0.43, 0.39),
                Phase::Locked => cr.set_source_rgb(0.38, 0.72, 0.96),
                Phase::Ready => cr.set_source_rgb(0.36, 0.84, 0.55),
                Phase::Processing => cr.set_source_rgb(0.75, 0.77, 0.82),
                _ => cr.set_source_rgb(0.92, 0.93, 0.96),
            }
            cr.set_line_width(2.4);
            cr.set_line_cap(gtk::cairo::LineCap::Round);

            for i in 0..BAR_COUNT {
                let offset = (i as f64) - ((BAR_COUNT - 1) as f64 / 2.0);
                let x = mid_x + offset * spacing;
                let length = match phase {
                    Phase::Recording | Phase::Locked => {
                        let rms_val = f64::from(state.bars[i]);
                        let breathe = 0.6 * (0.5 + 0.5 * (elapsed * 3.0 + i as f64 * 0.7).sin());
                        2.6 + breathe + rms_val * 15.0 * BAR_WEIGHTS[i]
                    }
                    Phase::Processing => {
                        let wave = 0.5 + 0.5 * (elapsed * 6.5 - i as f64 * 0.8).sin();
                        2.8 + wave * 6.5 * BAR_WEIGHTS[i]
                    }
                    Phase::Ready => 3.5 + 3.0 * BAR_WEIGHTS[i],
                    Phase::Error => 4.0 + 4.0 * ((i % 2) as f64),
                    Phase::Idle => 2.5,
                };
                cr.move_to(x, mid_y - length / 2.0);
                cr.line_to(x, mid_y + length / 2.0);
                let _ = cr.stroke();
            }
        });
        container.append(&activity);

        let button = gtk::Button::from_icon_name("process-stop-symbolic");
        button.add_css_class("cancel-btn");
        button.set_tooltip_text(Some("Отменить диктовку"));
        button.set_focusable(false);
        let active_control: Rc<RefCell<Option<SessionControl>>> = Rc::new(RefCell::new(None));
        let cancel_control = active_control.clone();
        button.connect_clicked(move |_| {
            if let Some(ctrl) = cancel_control.borrow().as_ref() {
                ctrl.cancel.store(true, Ordering::Relaxed);
                ctrl.stop.store(true, Ordering::Relaxed);
            }
        });
        container.append(&button);
        window.set_child(Some(&container));

        // Edge repositioning via drag and right-click 3x3 edge picker.
        let pos_buttons_holder: Rc<RefCell<Option<Rc<RefCell<Vec<(CapsulePosition, gtk::Button)>>>>>> =
            Rc::new(RefCell::new(None));
        let set_position: Rc<dyn Fn(CapsulePosition)> = {
            let win = window.clone();
            let pos_cell = current_pos.clone();
            let btns_holder = pos_buttons_holder.clone();
            Rc::new(move |next: CapsulePosition| {
                if !layer_active || next == pos_cell.get() {
                    return;
                }
                pos_cell.set(next);
                apply_capsule_position(&win, next, margin);
                if let Some(btns) = btns_holder.borrow().as_ref() {
                    for (p, b) in btns.borrow().iter() {
                        if *p == next {
                            b.add_css_class("active");
                        } else {
                            b.remove_css_class("active");
                        }
                    }
                }
                if let Err(err) = settings::save_capsule_position(next) {
                    eprintln!("Velo native UI: could not save capsule position: {err}");
                }
            })
        };

        let (popover, pos_buttons) =
            build_position_popover(&container, current_pos.clone(), set_position.clone());
        *pos_buttons_holder.borrow_mut() = Some(pos_buttons);

        if layer_active {
            // Left-drag on waveform snaps cleanly along the screen perimeter.
            let drag = gtk::GestureDrag::new();
            drag.set_button(1);
            let drag_activity = activity.clone();
            let last_step: Rc<Cell<Option<Instant>>> = Rc::new(Cell::new(None));
            let step_begin = last_step.clone();
            drag.connect_drag_begin(move |_, _, _| {
                step_begin.set(None);
                drag_activity.set_cursor_from_name(Some("grabbing"));
            });
            let step_update = last_step.clone();
            let pos_for_drag = current_pos.clone();
            let set_pos_drag = set_position.clone();
            drag.connect_drag_update(move |_, dx, dy| {
                if (dx * dx + dy * dy).sqrt() < DRAG_THRESHOLD_PX {
                    return;
                }
                if step_update
                    .get()
                    .is_some_and(|t| t.elapsed() < DRAG_STEP_COOLDOWN)
                {
                    return;
                }
                let next = pos_for_drag.get().step_in_direction(dx, dy);
                if next != pos_for_drag.get() {
                    set_pos_drag(next);
                    step_update.set(Some(Instant::now()));
                }
            });
            let end_activity = activity.clone();
            drag.connect_drag_end(move |_, _, _| {
                end_activity.set_cursor_from_name(Some("grab"));
            });
            activity.add_controller(drag);

            // Right-click opens compact 3x3 edge position picker.
            let right_click = gtk::GestureClick::new();
            right_click.set_button(3);
            let pop_open = popover.clone();
            right_click.connect_released(move |_, _, _, _| {
                pop_open.popup();
            });
            container.add_controller(right_click);
        }

        // The application stays alive while the capsule is hidden.
        let guard = app.hold();
        window.connect_close_request(move |_| {
            let _ = &guard;
            glib::Propagation::Stop
        });

        let timer_window = window.clone();
        let timer_container = container.clone();
        let timer_lock = lock_icon.clone();
        let timer_popover = popover.clone();
        let events = receiver.clone();
        let control_ref = active_control.clone();
        let tick_meter = meter.clone();
        let mut latest_id: u64 = 0;
        let mut recording_id: Option<u64> = None;
        let mut hide_at: Option<Instant> = None;
        let demo_started = Instant::now();

        let update_style = |box_: &gtk::Box, lock: &gtk::Image, next: Phase| {
            box_.remove_css_class("locked");
            box_.remove_css_class("ready");
            box_.remove_css_class("error");
            lock.set_visible(next == Phase::Locked);
            match next {
                Phase::Locked => box_.add_css_class("locked"),
                Phase::Ready => box_.add_css_class("ready"),
                Phase::Error => box_.add_css_class("error"),
                _ => {}
            }
        };

        glib::timeout_add_local(Duration::from_millis(33), move || {
            while let Ok(event) = events.try_recv() {
                match event {
                    Event::StartRecording(ctrl) if !demo => {
                        latest_id = ctrl.id;
                        recording_id = Some(ctrl.id);
                        *control_ref.borrow_mut() = Some(ctrl);
                        tick_meter.borrow_mut().reset();
                        phase.set(Phase::Recording);
                        update_style(&timer_container, &timer_lock, Phase::Recording);
                        timer_window.set_tooltip_text(None);
                        timer_window.set_visible(true);
                        hide_at = None;
                    }
                    Event::RecordingStopped { id } if !demo => {
                        if recording_id == Some(id) {
                            recording_id = None;
                        }
                        if id == latest_id {
                            phase.set(Phase::Processing);
                            update_style(&timer_container, &timer_lock, Phase::Processing);
                        }
                    }
                    Event::Phase { id, phase: next } if !demo => {
                        if recording_id.is_some() && recording_id != Some(id) {
                            continue;
                        }
                        if id != latest_id {
                            continue;
                        }
                        phase.set(next);
                        update_style(&timer_container, &timer_lock, next);
                        match next {
                            Phase::Locked => {
                                timer_window.set_tooltip_text(Some(
                                    "Режим свободных рук — нажми Right Cmd ещё раз, чтобы закончить",
                                ));
                            }
                            Phase::Idle => {
                                *control_ref.borrow_mut() = None;
                                tick_meter.borrow_mut().reset();
                                if !timer_popover.is_visible() {
                                    timer_window.set_visible(false);
                                }
                                hide_at = None;
                            }
                            Phase::Ready => {
                                *control_ref.borrow_mut() = None;
                                hide_at = Some(Instant::now() + Duration::from_millis(1200));
                            }
                            Phase::Error => {
                                *control_ref.borrow_mut() = None;
                                hide_at = Some(Instant::now() + Duration::from_secs(6));
                            }
                            _ => {}
                        }
                    }
                    Event::Error { id, message } => {
                        eprintln!("Velo native: {message}");
                        if let Some(session_id) = id
                            && recording_id.is_some()
                            && recording_id != Some(session_id)
                        {
                            continue;
                        }
                        if id.is_none() || id == Some(latest_id) {
                            *control_ref.borrow_mut() = None;
                            timer_window.set_visible(true);
                            phase.set(Phase::Error);
                            update_style(&timer_container, &timer_lock, Phase::Error);
                            timer_window.set_tooltip_text(Some(&message));
                            hide_at = Some(Instant::now() + Duration::from_secs(6));
                        }
                    }
                    _ => {}
                }
            }

            if demo {
                let sec = demo_started.elapsed().as_secs_f64();
                let next = match (sec as u64) % 9 {
                    0..=2 => Phase::Recording,
                    3..=5 => Phase::Locked,
                    6..=7 => Phase::Processing,
                    _ => Phase::Ready,
                };
                phase.set(next);
                update_style(&timer_container, &timer_lock, next);
                let sim_rms = ((sec * 4.5).sin().abs() * (sec * 1.9).cos().abs()) as f32;
                tick_meter.borrow_mut().push(sim_rms);
                timer_window.set_visible(true);
            } else if matches!(phase.get(), Phase::Recording | Phase::Locked) {
                let raw = control_ref
                    .borrow()
                    .as_ref()
                    .map(|ctrl| f32::from_bits(ctrl.level.load(Ordering::Relaxed)))
                    .unwrap_or(0.0);
                tick_meter.borrow_mut().push(raw);
            }

            if !timer_popover.is_visible() && hide_at.is_some_and(|at| Instant::now() >= at) {
                timer_window.set_visible(false);
                hide_at = None;
            }
            let can_cancel = control_ref
                .borrow()
                .as_ref()
                .is_some_and(|ctrl| !ctrl.cancel.load(Ordering::Relaxed));
            button.set_sensitive(can_cancel);
            if timer_window.is_visible() {
                activity.queue_draw();
            }
            glib::ControlFlow::Continue
        });
    });
    // Do not pass CLI commands to GTK's argument parser.
    app.run_with_args::<&str>(&[]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meter_state_smooths_and_propagates_outward_from_center() {
        let mut m = MeterState::default();
        m.push(1.0);
        assert!(m.bars[BAR_COUNT / 2] > 0.5);
        assert_eq!(m.bars[0], 0.0);
        for _ in 0..4 {
            m.push(0.0);
        }
        assert!(m.bars[0] > 0.0, "Wave should ripple outward to edge bars");
        assert!(m.bars[BAR_COUNT - 1] > 0.0);
        m.reset();
        assert_eq!(m.bars, [0.0; BAR_COUNT]);
    }
}
