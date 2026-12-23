use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

use gtk4::gdk;
use gtk4::glib;
use gtk4::pango;
use gtk4::prelude::*;
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};

use crate::capture::{MonitorInfo, Rect};
use crate::theme::Theme;

#[derive(Debug, Clone)]
pub struct OverlayCard {
    pub id: usize,
    pub logical_rect: Rect,
    pub avg_line_height: f64,
    pub source_lang: String,
    pub lang_name: String,
    pub original_text: String,
    pub english_text: Option<String>,
    pub nuance_note: Option<String>,
}

#[derive(Debug, Clone)]
pub enum OverlayEvent {
    BeginSession {
        session_id: u64,
        monitor: MonitorInfo,
        png_bytes: Vec<u8>,
    },
    OcrComplete {
        session_id: u64,
        cards: Vec<OverlayCard>,
        cache_hits: usize,
        pending_count: usize,
    },
    TranslationsUpdated {
        session_id: u64,
        cards: Vec<OverlayCard>,
        error: Option<String>,
    },
    SessionError {
        session_id: u64,
        message: String,
    },
    Dismiss,
}

#[derive(Debug, Clone, Copy)]
pub enum UiAction {
    Dismissed,
    Retranslate,
}

pub struct OverlayController {
    window: gtk4::ApplicationWindow,
    css_provider: gtk4::CssProvider,
    picture: gtk4::Picture,
    scrim: gtk4::Box,
    canvas: gtk4::Fixed,
    hud: gtk4::Box,
    hud_label_box: gtk4::Box,
    cards_placed: Rc<RefCell<Vec<gtk4::Widget>>>,
    popovers: Rc<RefCell<Vec<gtk4::Popover>>>,
    peeking: Rc<Cell<bool>>,
    active_session: Rc<Cell<u64>>,
    current_cards: Rc<RefCell<HashMap<usize, OverlayCard>>>,
    current_monitor: Rc<RefCell<Option<MonitorInfo>>>,
    hud_status: Rc<RefCell<String>>,
    toast_gen: Rc<Cell<u64>>,
    visible_flag: Rc<Cell<bool>>,
}

impl OverlayController {
    pub fn new(app: &gtk4::Application, on_action: impl Fn(UiAction) + 'static) -> Self {
        let on_action = Rc::new(on_action);

        let window = gtk4::ApplicationWindow::new(app);
        window.add_css_class("omalate-window");
        window.set_decorated(false);
        window.set_resizable(false);

        // Layer-shell setup MUST happen before the window is realized/presented.
        window.init_layer_shell();
        window.set_layer(Layer::Overlay);
        window.set_namespace(Some("omalate"));
        window.set_anchor(Edge::Top, true);
        window.set_anchor(Edge::Bottom, true);
        window.set_anchor(Edge::Left, true);
        window.set_anchor(Edge::Right, true);
        window.set_exclusive_zone(-1);
        window.set_keyboard_mode(KeyboardMode::Exclusive);

        let css_provider = gtk4::CssProvider::new();
        if let Some(display) = gdk::Display::default() {
            gtk4::style_context_add_provider_for_display(
                &display,
                &css_provider,
                gtk4::STYLE_PROVIDER_PRIORITY_USER + 1,
            );
        }

        let root_overlay = gtk4::Overlay::new();
        root_overlay.set_hexpand(true);
        root_overlay.set_vexpand(true);

        let picture = gtk4::Picture::new();
        picture.set_content_fit(gtk4::ContentFit::Fill);
        picture.set_can_shrink(true);
        picture.set_hexpand(true);
        picture.set_vexpand(true);
        root_overlay.set_child(Some(&picture));

        let scrim = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        scrim.add_css_class("omalate-scrim");
        scrim.set_hexpand(true);
        scrim.set_vexpand(true);
        root_overlay.add_overlay(&scrim);

        let canvas = gtk4::Fixed::new();
        canvas.set_hexpand(true);
        canvas.set_vexpand(true);
        root_overlay.add_overlay(&canvas);

        let hud = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        hud.add_css_class("omalate-hud");
        hud.set_halign(gtk4::Align::Center);
        hud.set_valign(gtk4::Align::Start);
        hud.set_margin_top(14);
        hud.set_can_target(true);

        let hud_label_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        hud_label_box.set_valign(gtk4::Align::Center);
        hud.append(&hud_label_box);
        root_overlay.add_overlay(&hud);

        window.set_child(Some(&root_overlay));

        let peeking = Rc::new(Cell::new(false));
        let active_session = Rc::new(Cell::new(0u64));
        let current_cards: Rc<RefCell<HashMap<usize, OverlayCard>>> =
            Rc::new(RefCell::new(HashMap::new()));
        let current_monitor = Rc::new(RefCell::new(None));
        let hud_status = Rc::new(RefCell::new(String::new()));
        let toast_gen = Rc::new(Cell::new(0u64));
        let visible_flag = Rc::new(Cell::new(false));
        let cards_placed: Rc<RefCell<Vec<gtk4::Widget>>> = Rc::new(RefCell::new(Vec::new()));
        let popovers: Rc<RefCell<Vec<gtk4::Popover>>> = Rc::new(RefCell::new(Vec::new()));

        let controller = Self {
            window: window.clone(),
            css_provider,
            picture,
            scrim: scrim.clone(),
            canvas: canvas.clone(),
            hud: hud.clone(),
            hud_label_box,
            cards_placed,
            popovers,
            peeking: peeking.clone(),
            active_session,
            current_cards,
            current_monitor,
            hud_status,
            toast_gen,
            visible_flag: visible_flag.clone(),
        };

        // Click on empty backdrop dismisses the overlay. Attach to `canvas` (above `scrim`)
        // in Bubble phase so clicks claimed by cards or nuance badges do not dismiss.
        let click_backdrop = gtk4::GestureClick::new();
        click_backdrop.set_propagation_phase(gtk4::PropagationPhase::Bubble);
        {
            let on_action = on_action.clone();
            let window = window.clone();
            let visible_flag = visible_flag.clone();
            let canvas_ref = canvas.clone();
            click_backdrop.connect_released(move |_, _, x, y| {
                if !visible_flag.get() {
                    return;
                }
                if let Some(picked) = canvas_ref.pick(x, y, gtk4::PickFlags::DEFAULT)
                    && picked != canvas_ref.clone().upcast::<gtk4::Widget>()
                {
                    return;
                }
                visible_flag.set(false);
                window.set_visible(false);
                on_action(UiAction::Dismissed);
            });
        }
        canvas.add_controller(click_backdrop);

        // Keyboard controls: Esc / Q dismiss, Space / Tab peek, R retranslate.
        let key_ctrl = gtk4::EventControllerKey::new();
        key_ctrl.set_propagation_phase(gtk4::PropagationPhase::Capture);
        {
            let on_action = on_action.clone();
            let window = window.clone();
            let canvas = canvas.clone();
            let scrim = scrim.clone();
            let hud = hud.clone();
            let peeking = peeking.clone();
            let visible_flag = visible_flag.clone();
            let hud_label_box = controller.hud_label_box.clone();
            let hud_status = controller.hud_status.clone();
            let popovers = controller.popovers.clone();
            key_ctrl.connect_key_pressed(move |_, key, _, _| match key {
                gdk::Key::Escape | gdk::Key::q | gdk::Key::Q => {
                    visible_flag.set(false);
                    window.set_visible(false);
                    on_action(UiAction::Dismissed);
                    glib::Propagation::Stop
                }
                gdk::Key::space | gdk::Key::Tab => {
                    let next = !peeking.get();
                    peeking.set(next);
                    if next {
                        for pop in popovers.borrow().iter() {
                            pop.popdown();
                        }
                    }
                    canvas.set_visible(!next);
                    if next {
                        scrim.add_css_class("omalate-scrim-peeking");
                        hud.add_css_class("omalate-hud-peeking");
                        render_hud_contents(&hud_label_box, "Peeking original", true, false, false);
                    } else {
                        scrim.remove_css_class("omalate-scrim-peeking");
                        hud.remove_css_class("omalate-hud-peeking");
                        render_hud_contents(
                            &hud_label_box,
                            &hud_status.borrow(),
                            false,
                            false,
                            true,
                        );
                    }
                    glib::Propagation::Stop
                }
                gdk::Key::r | gdk::Key::R => {
                    on_action(UiAction::Retranslate);
                    glib::Propagation::Stop
                }
                _ => glib::Propagation::Proceed,
            });
        }
        window.add_controller(key_ctrl);

        controller
    }

    pub fn handle_event(&self, event: OverlayEvent) {
        match event {
            OverlayEvent::BeginSession {
                session_id,
                monitor,
                png_bytes,
            } => {
                self.begin_session(session_id, monitor, png_bytes);
            }
            OverlayEvent::OcrComplete {
                session_id,
                cards,
                cache_hits,
                pending_count,
            } => {
                if session_id != self.active_session.get() {
                    return;
                }
                {
                    let mut map = self.current_cards.borrow_mut();
                    map.clear();
                    for c in &cards {
                        map.insert(c.id, c.clone());
                    }
                }
                self.rebuild_cards(&cards);

                let status = if cards.is_empty() {
                    "No foreign text detected".to_string()
                } else if pending_count > 0 {
                    if cache_hits > 0 {
                        format!("{cache_hits} cached · Translating {pending_count} with GPT-6 Luna…")
                    } else {
                        format!("Translating {pending_count} block(s) with GPT-6 Luna…")
                    }
                } else {
                    format!(
                        "{} translation{} (cached)",
                        cards.len(),
                        if cards.len() == 1 { "" } else { "s" }
                    )
                };
                self.set_hud_status(&status, false, pending_count == 0);
            }
            OverlayEvent::TranslationsUpdated {
                session_id,
                cards,
                error,
            } => {
                if session_id != self.active_session.get() {
                    return;
                }
                {
                    let mut map = self.current_cards.borrow_mut();
                    map.clear();
                    for c in &cards {
                        map.insert(c.id, c.clone());
                    }
                }
                self.rebuild_cards(&cards);

                if let Some(err) = error {
                    self.set_hud_status(&err, true, false);
                } else {
                    let count = cards.iter().filter(|c| c.english_text.is_some()).count();
                    let status = if count == 0 {
                        "No foreign text needed translation".to_string()
                    } else {
                        format!(
                            "{count} translation{}",
                            if count == 1 { "" } else { "s" }
                        )
                    };
                    self.set_hud_status(&status, false, true);
                }
            }
            OverlayEvent::SessionError {
                session_id,
                message,
            } => {
                if session_id != self.active_session.get() {
                    return;
                }
                self.set_hud_status(&message, true, false);
            }
            OverlayEvent::Dismiss => {
                self.dismiss();
            }
        }
    }

    pub fn dismiss(&self) {
        self.visible_flag.set(false);
        self.clear_cards();
        self.window.set_visible(false);
    }

    fn begin_session(&self, session_id: u64, monitor: MonitorInfo, png_bytes: Vec<u8>) {
        // Refresh Omarchy live palette & Hyprland rounding on every trigger.
        let theme = Theme::load_live();
        self.css_provider.load_from_string(&theme.to_gtk_css());

        self.active_session.set(session_id);
        *self.current_monitor.borrow_mut() = Some(monitor.clone());
        self.current_cards.borrow_mut().clear();
        self.clear_cards();

        self.peeking.set(false);
        self.canvas.set_visible(true);
        self.scrim.remove_css_class("omalate-scrim-peeking");
        self.hud.remove_css_class("omalate-hud-peeking");

        // Target the exact GDK monitor matching the captured Hyprland output.
        if let Some(display) = gdk::Display::default() {
            let monitors = display.monitors();
            for i in 0..monitors.n_items() {
                if let Some(obj) = monitors.item(i)
                    && let Ok(gdk_mon) = obj.downcast::<gdk::Monitor>()
                    && gdk_mon.connector().as_deref() == Some(monitor.name.as_str())
                {
                    self.window.set_monitor(Some(&gdk_mon));
                    break;
                }
            }
        }

        let bytes = glib::Bytes::from_owned(png_bytes);
        if let Ok(texture) = gdk::Texture::from_bytes(&bytes) {
            self.picture.set_paintable(Some(&texture));
        }

        self.set_hud_status("Scanning screen with PaddleOCR…", false, false);
        self.visible_flag.set(true);
        self.window.present();
    }

    fn set_hud_status(&self, status: &str, is_error: bool, show_hints: bool) {
        *self.hud_status.borrow_mut() = status.to_string();
        if !self.peeking.get() {
            render_hud_contents(&self.hud_label_box, status, false, is_error, show_hints);
        }
    }

    fn clear_cards(&self) {
        for pop in self.popovers.borrow_mut().drain(..) {
            pop.popdown();
            pop.unparent();
        }
        for widget in self.cards_placed.borrow_mut().drain(..) {
            self.canvas.remove(&widget);
        }
    }

    fn rebuild_cards(&self, cards: &[OverlayCard]) {
        self.clear_cards();

        let (vp_w, vp_h) = self
            .current_monitor
            .borrow()
            .as_ref()
            .map(|m| (m.logical_w, m.logical_h))
            .unwrap_or((1560.0, 1040.0));

        // Estimate rendered card rects for vertical collision avoidance.
        let mut drafts: Vec<CardPlacement> = cards
            .iter()
            .map(|c| {
                let target_w = c.logical_rect.w.clamp(96.0, (vp_w * 0.45).max(320.0));
                let has_nuance = c.nuance_note.is_some();
                let font_px = card_font_size(c.avg_line_height);
                let est_h = if let Some(eng) = c.english_text.as_deref() {
                    let chars_per_line = ((target_w - 16.0) / (font_px * 0.56)).max(12.0);
                    let est_lines = (eng.chars().count() as f64 / chars_per_line).ceil().max(1.0);
                    (est_lines * font_px * 1.32 + 12.0).max(c.logical_rect.h.min(font_px * 2.0))
                } else {
                    c.logical_rect.h.max(18.0)
                };
                CardPlacement {
                    id: c.id,
                    rect: Rect::new(
                        c.logical_rect.x,
                        c.logical_rect.y,
                        reserved_card_width(target_w, has_nuance),
                        est_h,
                    ),
                }
            })
            .collect();

        resolve_layout_collisions(&mut drafts, vp_w, vp_h);
        let placed_map: HashMap<usize, Rect> = drafts.into_iter().map(|d| (d.id, d.rect)).collect();

        for card in cards {
            let placement = placed_map.get(&card.id).copied().unwrap_or(card.logical_rect);
            let widget = self.build_card_widget(card, placement);
            self.canvas.put(&widget, placement.x, placement.y);
            self.cards_placed.borrow_mut().push(widget);
        }
    }

    fn build_card_widget(&self, card: &OverlayCard, placement: Rect) -> gtk4::Widget {
        let Some(english) = card.english_text.as_deref() else {
            let pending = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
            pending.add_css_class("omalate-card-pending");
            pending.set_size_request(
                card.logical_rect.w.max(24.0).round() as i32,
                card.logical_rect.h.max(18.0).round() as i32,
            );
            pending.set_tooltip_text(Some(&format!(
                "Translating {}…",
                card.lang_name
            )));
            return pending.upcast();
        };

        let has_nuance = card.nuance_note.is_some();
        let text_box_w = card_box_width_for_placement(placement.w, has_nuance);

        let wrapper = gtk4::Box::new(gtk4::Orientation::Horizontal, 4);
        wrapper.set_valign(gtk4::Align::Start);

        let card_box = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
        card_box.add_css_class("omalate-card");
        card_box.set_size_request(text_box_w.round() as i32, -1);

        let label = gtk4::Label::new(Some(english));
        label.add_css_class("omalate-card-text");
        label.set_wrap(true);
        label.set_wrap_mode(pango::WrapMode::WordChar);
        label.set_xalign(0.0);
        label.set_max_width_chars(((text_box_w / 7.0).round() as i32).clamp(16, 80));

        let font_px = card_font_size(card.avg_line_height);
        let attrs = pango::AttrList::new();
        attrs.insert(pango::AttrSize::new_size_absolute((font_px * pango::SCALE as f64) as i32));
        label.set_attributes(Some(&attrs));
        card_box.append(&label);

        wrapper.append(&card_box);

        // Build detail popover for hover/badge/right-click inspection.
        let popover = self.build_detail_popover(card, english);
        popover.set_parent(&wrapper);
        self.popovers.borrow_mut().push(popover.clone());

        // Left-click copies translation and shows toast.
        let left_click = gtk4::GestureClick::new();
        left_click.set_button(1);
        {
            let text_to_copy = english.to_string();
            let toast_gen = self.toast_gen.clone();
            let hud_label_box = self.hud_label_box.clone();
            let hud_status = self.hud_status.clone();
            let peeking = self.peeking.clone();
            left_click.connect_released(move |gesture, _, _, _| {
                gesture.set_state(gtk4::EventSequenceState::Claimed);
                copy_to_clipboard(&text_to_copy);
                flash_toast_standalone(
                    "Copied English translation",
                    &toast_gen,
                    &hud_label_box,
                    &hud_status,
                    &peeking,
                );
            });
        }
        card_box.add_controller(left_click);

        // Track hover state across both the card row and the non-modal popover so
        // moving between them keeps it open, while leaving both hides it smoothly.
        let card_hovered = Rc::new(Cell::new(false));
        let popover_hovered = Rc::new(Cell::new(false));
        let show_timer: Rc<RefCell<Option<glib::SourceId>>> = Rc::new(RefCell::new(None));
        let hide_timer: Rc<RefCell<Option<glib::SourceId>>> = Rc::new(RefCell::new(None));
        let all_popovers = self.popovers.clone();

        // Right-click toggles detail popover.
        let right_click = gtk4::GestureClick::new();
        right_click.set_button(3);
        {
            let popover = popover.clone();
            let show_timer = show_timer.clone();
            let hide_timer = hide_timer.clone();
            let all_popovers = all_popovers.clone();
            right_click.connect_released(move |gesture, _, _, _| {
                gesture.set_state(gtk4::EventSequenceState::Claimed);
                cancel_timer(&show_timer);
                cancel_timer(&hide_timer);
                if popover.is_visible() {
                    popover.popdown();
                } else {
                    open_exclusive(&popover, &all_popovers);
                }
            });
        }
        card_box.add_controller(right_click);

        // External nuance badge (✦) placed beside the card so it never covers translated text.
        if has_nuance {
            let badge = gtk4::Button::with_label("✦");
            badge.add_css_class("omalate-nuance-badge");
            badge.set_halign(gtk4::Align::Start);
            badge.set_valign(gtk4::Align::Start);
            badge.set_margin_top(2);
            badge.set_tooltip_text(Some("Cultural / idiom note"));
            badge.set_focusable(false);
            let popover_btn = popover.clone();
            let show_timer = show_timer.clone();
            let hide_timer = hide_timer.clone();
            let all_popovers = all_popovers.clone();
            badge.connect_clicked(move |_| {
                cancel_timer(&show_timer);
                cancel_timer(&hide_timer);
                if popover_btn.is_visible() {
                    popover_btn.popdown();
                } else {
                    open_exclusive(&popover_btn, &all_popovers);
                }
            });
            wrapper.append(&badge);
        }

        // Hover controller on the card + badge row.
        let motion = gtk4::EventControllerMotion::new();
        {
            let card_hovered = card_hovered.clone();
            let show_timer = show_timer.clone();
            let hide_timer = hide_timer.clone();
            let popover = popover.clone();
            let all_popovers = all_popovers.clone();
            motion.connect_enter(move |_, _, _| {
                card_hovered.set(true);
                cancel_timer(&hide_timer);
                if !has_nuance || popover.is_visible() {
                    return;
                }
                cancel_timer(&show_timer);
                let popover_c = popover.clone();
                let card_hovered_c = card_hovered.clone();
                let show_timer_c = show_timer.clone();
                let all_popovers_c = all_popovers.clone();
                let id = glib::timeout_add_local_once(Duration::from_millis(300), move || {
                    show_timer_c.borrow_mut().take();
                    if card_hovered_c.get() && popover_c.parent().is_some() {
                        open_exclusive(&popover_c, &all_popovers_c);
                    }
                });
                *show_timer.borrow_mut() = Some(id);
            });
        }
        {
            let card_hovered = card_hovered.clone();
            let popover_hovered = popover_hovered.clone();
            let show_timer = show_timer.clone();
            let hide_timer = hide_timer.clone();
            let popover = popover.clone();
            motion.connect_leave(move |_| {
                card_hovered.set(false);
                cancel_timer(&show_timer);
                schedule_hide(&popover, &card_hovered, &popover_hovered, &hide_timer);
            });
        }
        wrapper.add_controller(motion);

        // Hover controller on the popover content so moving onto Copy buttons keeps it open.
        if let Some(pop_child) = popover.child() {
            let pop_motion = gtk4::EventControllerMotion::new();
            {
                let popover_hovered = popover_hovered.clone();
                let hide_timer = hide_timer.clone();
                pop_motion.connect_enter(move |_, _, _| {
                    popover_hovered.set(true);
                    cancel_timer(&hide_timer);
                });
            }
            {
                let card_hovered = card_hovered.clone();
                let popover_hovered = popover_hovered.clone();
                let hide_timer = hide_timer.clone();
                let popover = popover.clone();
                pop_motion.connect_leave(move |_| {
                    popover_hovered.set(false);
                    schedule_hide(&popover, &card_hovered, &popover_hovered, &hide_timer);
                });
            }
            pop_child.add_controller(pop_motion);
        }

        wrapper.upcast()
    }

    fn build_detail_popover(&self, card: &OverlayCard, english: &str) -> gtk4::Popover {
        let popover = gtk4::Popover::new();
        popover.add_css_class("omalate-popover");
        popover.set_autohide(false);
        popover.set_has_arrow(true);

        let body = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        body.set_size_request(280, -1);

        let lang_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        let lang_pill = gtk4::Label::new(Some(&card.lang_name));
        lang_pill.add_css_class("omalate-popover-lang");
        lang_row.append(&lang_pill);
        body.append(&lang_row);

        let trans_label = gtk4::Label::new(Some(english));
        trans_label.add_css_class("omalate-popover-translation");
        trans_label.set_wrap(true);
        trans_label.set_xalign(0.0);
        trans_label.set_max_width_chars(46);
        body.append(&trans_label);

        if let Some(nuance) = card.nuance_note.as_deref() {
            let nuance_label = gtk4::Label::new(Some(nuance));
            nuance_label.add_css_class("omalate-popover-nuance");
            nuance_label.set_wrap(true);
            nuance_label.set_xalign(0.0);
            nuance_label.set_max_width_chars(46);
            body.append(&nuance_label);
        }

        let orig_label = gtk4::Label::new(Some(&card.original_text));
        orig_label.add_css_class("omalate-popover-original");
        orig_label.set_wrap(true);
        orig_label.set_xalign(0.0);
        orig_label.set_max_width_chars(46);
        body.append(&orig_label);

        let btn_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        btn_row.set_margin_top(2);

        let copy_en = gtk4::Button::with_label("Copy English");
        copy_en.add_css_class("omalate-popover-btn");
        {
            let text = english.to_string();
            let popover_c = popover.clone();
            let toast_gen = self.toast_gen.clone();
            let hud_label_box = self.hud_label_box.clone();
            let hud_status = self.hud_status.clone();
            let peeking = self.peeking.clone();
            copy_en.connect_clicked(move |_| {
                copy_to_clipboard(&text);
                popover_c.popdown();
                flash_toast_standalone(
                    "Copied English translation",
                    &toast_gen,
                    &hud_label_box,
                    &hud_status,
                    &peeking,
                );
            });
        }
        btn_row.append(&copy_en);

        let copy_orig = gtk4::Button::with_label("Copy Original");
        copy_orig.add_css_class("omalate-popover-btn");
        {
            let text = card.original_text.clone();
            let popover_c = popover.clone();
            let toast_gen = self.toast_gen.clone();
            let hud_label_box = self.hud_label_box.clone();
            let hud_status = self.hud_status.clone();
            let peeking = self.peeking.clone();
            copy_orig.connect_clicked(move |_| {
                copy_to_clipboard(&text);
                popover_c.popdown();
                flash_toast_standalone(
                    "Copied original text",
                    &toast_gen,
                    &hud_label_box,
                    &hud_status,
                    &peeking,
                );
            });
        }
        btn_row.append(&copy_orig);

        body.append(&btn_row);
        popover.set_child(Some(&body));
        popover
    }
}

fn cancel_timer(slot: &Rc<RefCell<Option<glib::SourceId>>>) {
    if let Some(id) = slot.borrow_mut().take() {
        id.remove();
    }
}

fn open_exclusive(target: &gtk4::Popover, all_popovers: &Rc<RefCell<Vec<gtk4::Popover>>>) {
    for other in all_popovers.borrow().iter() {
        if other != target {
            other.popdown();
        }
    }
    target.popup();
}

fn schedule_hide(
    popover: &gtk4::Popover,
    card_hovered: &Rc<Cell<bool>>,
    popover_hovered: &Rc<Cell<bool>>,
    hide_timer: &Rc<RefCell<Option<glib::SourceId>>>,
) {
    cancel_timer(hide_timer);
    let popover_c = popover.clone();
    let card_hovered_c = card_hovered.clone();
    let popover_hovered_c = popover_hovered.clone();
    let hide_timer_c = hide_timer.clone();
    let id = glib::timeout_add_local_once(Duration::from_millis(180), move || {
        hide_timer_c.borrow_mut().take();
        if !card_hovered_c.get() && !popover_hovered_c.get() && popover_c.parent().is_some() {
            popover_c.popdown();
        }
    });
    *hide_timer.borrow_mut() = Some(id);
}

fn card_font_size(avg_line_height: f64) -> f64 {
    (avg_line_height * 0.72).clamp(11.0, 22.0)
}

fn copy_to_clipboard(text: &str) {
    if let Some(display) = gdk::Display::default() {
        display.clipboard().set_text(text);
    }
}

fn flash_toast_standalone(
    msg: &str,
    toast_gen: &Rc<Cell<u64>>,
    hud_label_box: &gtk4::Box,
    hud_status: &Rc<RefCell<String>>,
    peeking: &Rc<Cell<bool>>,
) {
    let next_gen = toast_gen.get().wrapping_add(1);
    toast_gen.set(next_gen);

    clear_box(hud_label_box);
    let label = gtk4::Label::new(Some(msg));
    label.add_css_class("omalate-hud-toast");
    hud_label_box.append(&label);

    let toast_gen = toast_gen.clone();
    let hud_label_box = hud_label_box.clone();
    let hud_status = hud_status.clone();
    let peeking = peeking.clone();
    glib::timeout_add_local_once(Duration::from_millis(1400), move || {
        if toast_gen.get() != next_gen {
            return;
        }
        if peeking.get() {
            render_hud_contents(&hud_label_box, "Peeking original", true, false, false);
        } else {
            render_hud_contents(&hud_label_box, &hud_status.borrow(), false, false, true);
        }
    });
}

fn clear_box(b: &gtk4::Box) {
    while let Some(child) = b.first_child() {
        b.remove(&child);
    }
}

fn render_hud_contents(
    hud_label_box: &gtk4::Box,
    status: &str,
    peeking: bool,
    is_error: bool,
    show_hints: bool,
) {
    clear_box(hud_label_box);

    let title = gtk4::Label::new(Some(status));
    if is_error {
        title.add_css_class("omalate-hud-error");
    } else {
        title.add_css_class("omalate-hud-title");
    }
    hud_label_box.append(&title);

    if peeking {
        append_hint(hud_label_box, "Space", "Restore");
        append_hint(hud_label_box, "Esc", "Close");
    } else if show_hints {
        append_hint(hud_label_box, "Space", "Peek");
        append_hint(hud_label_box, "R", "Retranslate");
        append_hint(hud_label_box, "Esc", "Close");
    }
}

fn append_hint(container: &gtk4::Box, key: &str, action: &str) {
    let sep = gtk4::Label::new(Some("·"));
    sep.add_css_class("omalate-hud-meta");
    container.append(&sep);

    let keycap = gtk4::Label::new(Some(key));
    keycap.add_css_class("omalate-keycap");
    container.append(&keycap);

    let label = gtk4::Label::new(Some(action));
    label.add_css_class("omalate-hud-meta");
    container.append(&label);
}

const NUANCE_BADGE_RESERVE_W: f64 = 28.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CardPlacement {
    pub id: usize,
    pub rect: Rect,
}

fn card_box_width_for_placement(placement_w: f64, has_nuance: bool) -> f64 {
    if has_nuance {
        (placement_w - NUANCE_BADGE_RESERVE_W).max(40.0)
    } else {
        placement_w
    }
}

fn reserved_card_width(base_w: f64, has_nuance: bool) -> f64 {
    if has_nuance {
        base_w + NUANCE_BADGE_RESERVE_W
    } else {
        base_w
    }
}

/// Clamp cards inside the logical viewport and nudge vertically colliding cards downward.
pub fn resolve_layout_collisions(cards: &mut [CardPlacement], vp_w: f64, vp_h: f64) {
    const PAD: f64 = 6.0;
    const GAP: f64 = 4.0;

    for c in cards.iter_mut() {
        c.rect.w = c.rect.w.min((vp_w - PAD * 2.0).max(40.0));
        c.rect.x = c.rect.x.clamp(PAD, (vp_w - c.rect.w - PAD).max(PAD));
        c.rect.y = c.rect.y.clamp(PAD, (vp_h - c.rect.h - PAD).max(PAD));
    }

    cards.sort_by(|a, b| {
        a.rect
            .y
            .total_cmp(&b.rect.y)
            .then_with(|| a.rect.x.total_cmp(&b.rect.x))
    });

    for i in 0..cards.len() {
        for j in 0..i {
            let a = cards[j].rect;
            let b = cards[i].rect;
            let h_overlap = a.x < b.right() && b.x < a.right();
            let v_overlap = a.y < b.bottom() && b.y < a.bottom();
            if h_overlap && v_overlap {
                let pushed_y = a.bottom() + GAP;
                cards[i].rect.y = pushed_y.min((vp_h - b.h - PAD).max(PAD));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamps_cards_within_viewport() {
        let mut cards = vec![CardPlacement {
            id: 0,
            rect: Rect::new(1500.0, 1020.0, 200.0, 50.0),
        }];
        resolve_layout_collisions(&mut cards, 1560.0, 1040.0);
        assert!(cards[0].rect.right() <= 1554.0 + 1e-6);
        assert!(cards[0].rect.bottom() <= 1034.0 + 1e-6);
    }

    #[test]
    fn nudges_vertically_overlapping_cards() {
        let mut cards = vec![
            CardPlacement {
                id: 0,
                rect: Rect::new(100.0, 100.0, 200.0, 40.0),
            },
            CardPlacement {
                id: 1,
                rect: Rect::new(110.0, 120.0, 200.0, 40.0),
            },
        ];
        resolve_layout_collisions(&mut cards, 1560.0, 1040.0);
        assert!(cards[1].rect.y >= cards[0].rect.bottom() + 4.0 - 1e-6);
    }

    #[test]
    fn reserves_external_badge_width_within_viewport() {
        let base_w = 240.0;
        let reserved = reserved_card_width(base_w, true);
        assert_eq!(reserved, base_w + NUANCE_BADGE_RESERVE_W);
        assert_eq!(card_box_width_for_placement(reserved, true), base_w);
        assert_eq!(reserved_card_width(base_w, false), base_w);

        let mut cards = vec![CardPlacement {
            id: 0,
            rect: Rect::new(1320.0, 100.0, reserved, 40.0),
        }];
        resolve_layout_collisions(&mut cards, 1560.0, 1040.0);
        assert!(cards[0].rect.right() <= 1554.0 + 1e-6);
        assert_eq!(card_box_width_for_placement(cards[0].rect.w, true), base_w);
    }
}
