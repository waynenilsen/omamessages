// SPDX-License-Identifier: GPL-3.0-or-later
//! The car viewport: a second `AdwApplicationWindow` in this process,
//! titled "Messages (Car)", sharing the store and the agent's proxy
//! with the phone window.

use std::cell::{Cell, RefCell};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::time::Duration;

use gtk::{gio, glib, pango};
use gtk4 as gtk;
use libadwaita as adw;
use libadwaita::prelude::*;
use omatel_store::{Conversation, Direction, Message};

use super::Ui;
use crate::car::{self, SpokenLine};
use crate::format;

/// Latest messages shown in the car thread (driving does not scroll far).
const CAR_PAGE: usize = 24;
/// Stacked navigation below this width (800x480); split above (1280x720).
const SPLIT_BREAKPOINT: &str = "max-width: 1000px";

pub struct CarWindow {
    pub window: adw::ApplicationWindow,
    pub toasts: adw::ToastOverlay,
    pub split: adw::NavigationSplitView,
    pub list: gtk::ListBox,
    pub ids: RefCell<Vec<i64>>,
    pub list_stack: gtk::Stack,
    pub content_stack: gtk::Stack,
    pub title: adw::WindowTitle,
    pub messages: gtk::Box,
    pub scroller: gtk::ScrolledWindow,
    pub status: gtk::Label,
    pub read_aloud: gtk::Button,
    pub voice: gtk::Button,
    pub quick: Vec<gtk::Button>,
    pub selected: Cell<Option<i64>>,
    pub tts: RefCell<Option<Child>>,
    pub listening: Cell<bool>,
    pub voice_file: RefCell<Option<PathBuf>>,
}

impl CarWindow {
    pub(super) fn toast(&self, text: &str) {
        self.toasts.add_toast(adw::Toast::new(text));
    }

    fn set_status(&self, text: &str) {
        self.status.set_label(text);
        self.status.set_visible(!text.is_empty());
    }

    fn stop_tts(&self) {
        if let Some(mut child) = self.tts.borrow_mut().take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Ui {
    pub(super) fn install_app_actions(self: &Rc<Self>) {
        let add = |name: &str, f: fn(&Rc<Ui>)| {
            let a = gio::SimpleAction::new(name, None);
            let weak = Rc::downgrade(self);
            a.connect_activate(move |_, _| {
                if let Some(ui) = weak.upgrade() {
                    f(&ui);
                }
            });
            self.app.add_action(&a);
        };
        add(car::ACTION_OPEN, Ui::open_car_window);
        add(car::ACTION_CLOSE, Ui::close_car_window);
    }

    pub(super) fn present_phone(self: &Rc<Self>) {
        self.surfaces.set(self.surfaces.get().open_phone());
        // Attached only when shown, so `--car` does not map a phone window
        // the compositor would place on the handset.
        self.window.set_application(Some(&self.app));
        self.window.present();
    }

    pub(super) fn open_car_window(self: &Rc<Self>) {
        if self.car.borrow().is_none() {
            self.build_car_window();
        }
        if let Some(c) = self.car.borrow().as_ref() {
            self.surfaces.set(self.surfaces.get().open_car());
            c.window.present();
            self.refresh_car();
        }
    }

    pub(super) fn close_car_window(self: &Rc<Self>) {
        if let Some(c) = self.car.borrow().as_ref() {
            c.stop_tts();
            c.window.set_visible(false);
        }
        self.surfaces.set(self.surfaces.get().close_car());
        self.consider_quit();
    }

    pub(super) fn consider_quit(&self) {
        let set = self.surfaces.get();
        if set.should_quit() {
            debug_assert!(set.surfaces_to_sync().is_empty());
            self.app.quit();
        }
    }

    fn build_car_window(self: &Rc<Self>) {
        let window = adw::ApplicationWindow::builder()
            .application(&self.app)
            .title(car::TITLE)
            .default_width(1280)
            .default_height(720)
            .width_request(800)
            .height_request(480)
            .build();
        window.add_css_class(car::CSS_CLASS);
        window.set_widget_name(car::CSS_CLASS);
        window.set_hide_on_close(true);
        window.connect_title_notify(|w| {
            if w.title().as_deref() != Some(car::TITLE) {
                w.set_title(Some(car::TITLE));
            }
        });

        let toasts = adw::ToastOverlay::new();
        let split = adw::NavigationSplitView::builder()
            .min_sidebar_width(320.0)
            .max_sidebar_width(440.0)
            .sidebar_width_fraction(0.34)
            .show_content(false)
            .build();

        let list = gtk::ListBox::new();
        list.set_selection_mode(gtk::SelectionMode::None);
        list.set_show_separators(true);
        list.add_css_class("car-list");
        let list_scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .child(&list)
            .build();
        let empty = adw::StatusPage::builder()
            .icon_name("mail-unread-symbolic")
            .title("No conversations yet")
            .description("New messages show up here when they arrive.")
            .build();
        empty.add_css_class("car-placeholder");
        let list_stack = gtk::Stack::new();
        list_stack.add_named(&list_scroll, Some("list"));
        list_stack.add_named(&empty, Some("empty"));

        let list_header = adw::HeaderBar::new();
        let list_tv = adw::ToolbarView::new();
        list_tv.add_top_bar(&list_header);
        list_tv.add_top_bar(&self.banner());
        list_tv.set_content(Some(&list_stack));
        let sidebar_page = adw::NavigationPage::builder()
            .title("Messages")
            .child(&list_tv)
            .build();

        let title = adw::WindowTitle::new("Conversation", "");
        let thread_header = adw::HeaderBar::new();
        thread_header.set_title_widget(Some(&title));

        let messages = gtk::Box::new(gtk::Orientation::Vertical, 0);
        messages.add_css_class("thread-box");
        messages.set_valign(gtk::Align::End);
        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .child(&messages)
            .build();
        let adj = scroller.vadjustment();
        adj.connect_changed(|adj| {
            adj.set_value(adj.upper() - adj.page_size());
        });

        let status = gtk::Label::builder()
            .wrap(true)
            .xalign(0.0)
            .css_classes(["car-status"])
            .visible(false)
            .build();

        let read_aloud = action_button("audio-headphones-symbolic", "Read Aloud", "car-action");
        let voice = action_button(
            "audio-input-microphone-symbolic",
            "Voice Reply",
            "car-action",
        );
        let actions_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        actions_row.set_homogeneous(true);
        actions_row.append(&read_aloud);
        actions_row.append(&voice);

        let mut quick = Vec::new();
        let grid = gtk::Grid::builder()
            .column_homogeneous(true)
            .row_homogeneous(true)
            .column_spacing(8)
            .row_spacing(8)
            .build();
        for (i, label) in car::QUICK_REPLIES.iter().enumerate() {
            let b = quick_button(label);
            grid.attach(&b, (i % 2) as i32, (i / 2) as i32, 1, 1);
            quick.push(b);
        }

        let actions = gtk::Box::new(gtk::Orientation::Vertical, 8);
        actions.add_css_class("car-actions");
        actions.append(&status);
        actions.append(&actions_row);
        actions.append(&grid);

        let thread_col = gtk::Box::new(gtk::Orientation::Vertical, 0);
        thread_col.set_hexpand(true);
        thread_col.append(&scroller);
        thread_col.append(&actions);

        let placeholder = adw::StatusPage::builder()
            .icon_name("mail-unread-symbolic")
            .title("Select a conversation")
            .description("Tap a name to read it aloud or send a quick reply.")
            .build();
        placeholder.add_css_class("car-placeholder");
        let content_stack = gtk::Stack::new();
        content_stack.add_named(&placeholder, Some("placeholder"));
        content_stack.add_named(&thread_col, Some("thread"));

        let thread_tv = adw::ToolbarView::new();
        thread_tv.add_top_bar(&thread_header);
        thread_tv.set_content(Some(&content_stack));
        let content_page = adw::NavigationPage::builder()
            .title("Conversation")
            .child(&thread_tv)
            .build();

        split.set_sidebar(Some(&sidebar_page));
        split.set_content(Some(&content_page));

        toasts.set_child(Some(&split));
        window.set_content(Some(&toasts));

        if let Ok(cond) = adw::BreakpointCondition::parse(SPLIT_BREAKPOINT) {
            let bp = adw::Breakpoint::new(cond);
            bp.add_setter(&split, "collapsed", Some(&true.to_value()));
            window.add_breakpoint(bp);
        }

        let car = Rc::new(CarWindow {
            window,
            toasts,
            split,
            list,
            ids: RefCell::new(Vec::new()),
            list_stack,
            content_stack,
            title,
            messages,
            scroller,
            status,
            read_aloud,
            voice,
            quick,
            selected: Cell::new(None),
            tts: RefCell::new(None),
            listening: Cell::new(false),
            voice_file: RefCell::new(None),
        });

        let weak = Rc::downgrade(self);
        car.list.connect_row_activated(move |_, row| {
            let Some(ui) = weak.upgrade() else { return };
            let id = ui
                .car
                .borrow()
                .as_ref()
                .and_then(|c| c.ids.borrow().get(row.index() as usize).copied());
            if let Some(id) = id {
                ui.car_open_thread(id);
            }
        });

        let weak = Rc::downgrade(self);
        car.read_aloud.connect_clicked(move |_| {
            if let Some(ui) = weak.upgrade() {
                ui.car_read_aloud();
            }
        });
        let weak = Rc::downgrade(self);
        car.voice.connect_clicked(move |_| {
            if let Some(ui) = weak.upgrade() {
                ui.car_voice_reply();
            }
        });
        for (i, b) in car.quick.iter().enumerate() {
            let weak = Rc::downgrade(self);
            let text = car::QUICK_REPLIES[i];
            b.connect_clicked(move |_| {
                if let Some(ui) = weak.upgrade() {
                    ui.car_quick_reply(text);
                }
            });
        }

        let weak = Rc::downgrade(self);
        car.window.connect_close_request(move |w| {
            if let Some(ui) = weak.upgrade() {
                if let Some(c) = ui.car.borrow().as_ref() {
                    c.stop_tts();
                    ui.car_stop_voice();
                }
                ui.surfaces.set(ui.surfaces.get().close_car());
                ui.consider_quit();
            }
            w.set_visible(false);
            glib::Propagation::Stop
        });

        *self.car.borrow_mut() = Some(car);
        self.refresh_car();
    }

    pub(super) fn refresh_car(self: &Rc<Self>) {
        let Some(car) = self.car.borrow().clone() else {
            return;
        };
        self.refresh_car_list(&car);
        if car.selected.get().is_some() {
            self.refresh_car_thread(&car);
        }
        let up = self.service.get();
        car.voice.set_sensitive(up && !car.listening.get());
        for b in &car.quick {
            b.set_sensitive(up);
        }
        if !up {
            car.voice
                .set_tooltip_text(Some("The messages service isn't running"));
        } else {
            car.voice.set_tooltip_text(Some("Voice Reply"));
        }
    }

    fn refresh_car_list(self: &Rc<Self>, car: &CarWindow) {
        let conversations = match self.store.conversations(false) {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(error = %e, "listing conversations failed");
                Vec::new()
            }
        };
        let mut shown: Vec<Conversation> = conversations
            .into_iter()
            .filter(|c| !self.is_blocked(c))
            .collect();
        shown.sort_by(|a, b| car::cmp_car_list(a.unread, a.last_at, b.unread, b.last_at));
        while let Some(child) = car.list.first_child() {
            car.list.remove(&child);
        }
        let now = super::local_now();
        let selected = car.selected.get();
        for c in &shown {
            let row = self.car_conversation_row(c, &now);
            if selected == Some(c.id) {
                row.add_css_class("car-selected");
            }
            car.list.append(&row);
        }
        *car.ids.borrow_mut() = shown.iter().map(|c| c.id).collect();
        car.list_stack
            .set_visible_child_name(if shown.is_empty() { "empty" } else { "list" });
        if let Some(id) = selected {
            if !shown.iter().any(|c| c.id == id) {
                car.selected.set(None);
                car.content_stack.set_visible_child_name("placeholder");
                car.split.set_show_content(false);
            }
        }
    }

    fn car_conversation_row(
        self: &Rc<Self>,
        c: &Conversation,
        now: &chrono::DateTime<chrono::Local>,
    ) -> gtk::ListBoxRow {
        let name = self.conversation_name(c);
        let outer = gtk::Box::new(gtk::Orientation::Horizontal, 14);
        outer.add_css_class("car-card");
        let initials = gtk::Label::new(Some(&omatel_theme::initials(&name)));
        initials.add_css_class("initials");
        initials.set_valign(gtk::Align::Center);
        initials.set_size_request(56, 56);
        outer.append(&initials);
        let text = gtk::Box::new(gtk::Orientation::Vertical, 4);
        text.set_hexpand(true);
        text.set_valign(gtk::Align::Center);
        let top = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let name_label = gtk::Label::builder()
            .label(&name)
            .xalign(0.0)
            .ellipsize(pango::EllipsizeMode::End)
            .hexpand(true)
            .css_classes(["car-name"])
            .build();
        if c.unread > 0 {
            name_label.add_css_class("unread-name");
        }
        top.append(&name_label);
        let when = c
            .last
            .as_ref()
            .map(|m| m.at)
            .unwrap_or(c.last_at)
            .max(c.last_at);
        let time = if when > 0 {
            format::list_time(when, now)
        } else {
            String::new()
        };
        let time_l = gtk::Label::builder()
            .label(&time)
            .css_classes(["car-time", "row-meta"])
            .build();
        top.append(&time_l);
        let bottom = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let (_, snip) = format::snippet(c.last.as_ref(), &c.draft, 72);
        let preview = gtk::Label::builder()
            .label(&snip)
            .xalign(0.0)
            .ellipsize(pango::EllipsizeMode::End)
            .hexpand(true)
            .css_classes(["car-preview"])
            .build();
        if c.unread == 0 {
            preview.add_css_class("dim-label");
        }
        bottom.append(&preview);
        if c.unread > 0 {
            let badge = gtk::Label::new(Some(&c.unread.min(99).to_string()));
            badge.add_css_class("unread-badge");
            badge.set_valign(gtk::Align::Center);
            bottom.append(&badge);
        }
        text.append(&top);
        text.append(&bottom);
        outer.append(&text);
        gtk::ListBoxRow::builder()
            .child(&outer)
            .activatable(true)
            .selectable(true)
            .build()
    }

    pub(super) fn car_open_row(self: &Rc<Self>, n: usize) {
        let id = self
            .car
            .borrow()
            .as_ref()
            .and_then(|c| c.ids.borrow().get(n).copied());
        if let Some(id) = id {
            self.car_open_thread(id);
        } else {
            tracing::warn!(row = n, "no such car row");
        }
    }

    pub(super) fn car_open_thread(self: &Rc<Self>, id: i64) {
        let Ok(Some(_)) = self.store.conversation(id) else {
            return;
        };
        let Some(car) = self.car.borrow().clone() else {
            return;
        };
        car.stop_tts();
        car.set_status("");
        car.selected.set(Some(id));
        car.content_stack.set_visible_child_name("thread");
        car.split.set_show_content(true);
        self.refresh_car_thread(&car);
        if car.window.is_active() || self.script_running.get() {
            self.mark_read(id);
        }
    }

    fn refresh_car_thread(self: &Rc<Self>, car: &CarWindow) {
        let Some(id) = car.selected.get() else {
            car.content_stack.set_visible_child_name("placeholder");
            return;
        };
        let Ok(Some(c)) = self.store.conversation(id) else {
            car.selected.set(None);
            car.content_stack.set_visible_child_name("placeholder");
            return;
        };
        let name = self.conversation_name(&c);
        car.title.set_title(&name);
        let number = Self::primary_number(&c);
        let shown = omatel_contacts::number::display(&number, &self.region());
        car.title
            .set_subtitle(if name == shown { "" } else { &shown });
        let msgs = self.store.messages(id, CAR_PAGE, None).unwrap_or_default();
        while let Some(child) = car.messages.first_child() {
            car.messages.remove(&child);
        }
        if msgs.is_empty() {
            let hint = gtk::Label::new(Some("No messages yet."));
            hint.add_css_class("dim-label");
            hint.set_margin_bottom(24);
            car.messages.append(&hint);
        }
        let now = super::local_now();
        let tz = chrono::Local;
        for (i, m) in msgs.iter().enumerate() {
            let prev = i.checked_sub(1).map(|p| &msgs[p]);
            if prev.is_none_or(|p| format::new_day(p.at, m.at, &tz)) {
                let sep = gtk::Label::new(Some(&format::day_separator(m.at, &now)));
                sep.add_css_class("day-separator");
                car.messages.append(&sep);
            }
            car.messages.append(&car_bubble(m, &tz));
        }
        let adj = car.scroller.vadjustment();
        adj.set_value(adj.upper() - adj.page_size());
    }

    pub(super) fn car_back(self: &Rc<Self>) {
        if let Some(car) = self.car.borrow().as_ref() {
            car.split.set_show_content(false);
        }
    }

    fn car_quick_reply(self: &Rc<Self>, text: &'static str) {
        let Some(car) = self.car.borrow().clone() else {
            return;
        };
        let Some(id) = car.selected.get() else {
            car.toast("Select a conversation first");
            return;
        };
        self.send_body(id, text.to_string(), &car.toasts);
    }

    fn car_read_aloud(self: &Rc<Self>) {
        let Some(car) = self.car.borrow().clone() else {
            return;
        };
        if car.tts.borrow().is_some() {
            car.stop_tts();
            car.set_status("");
            return;
        }
        let Some(id) = car.selected.get() else {
            car.toast("Select a conversation first");
            return;
        };
        let Ok(Some(c)) = self.store.conversation(id) else {
            return;
        };
        let name = self.conversation_name(&c);
        let msgs = self.store.messages(id, CAR_PAGE, None).unwrap_or_default();
        let lines: Vec<SpokenLine<'_>> = msgs
            .iter()
            .map(|m| SpokenLine {
                incoming: m.direction == Direction::In,
                unread: !m.read,
                body: m.body.as_str(),
            })
            .collect();
        let bodies = car::bodies_for_read_aloud(&lines);
        let text = car::read_aloud_text(&name, &bodies);
        let Some(engine) = car::detect_tts() else {
            car.toast("No text-to-speech on this phone");
            car.set_status("Install spd-say, espeak-ng or piper to hear messages");
            return;
        };
        let model = car::piper_model_path();
        let spawn = car::tts_spawn(
            engine,
            &text,
            model.as_deref().and_then(|p| p.to_str()),
            car::audio_player(),
        );
        match spawn_with_stdin(&spawn) {
            Ok(child) => {
                car.set_status("Reading aloud…");
                *car.tts.borrow_mut() = Some(child);
                let weak = Rc::downgrade(self);
                glib::timeout_add_local(Duration::from_millis(400), move || {
                    let Some(ui) = weak.upgrade() else {
                        return glib::ControlFlow::Break;
                    };
                    let Some(car) = ui.car.borrow().clone() else {
                        return glib::ControlFlow::Break;
                    };
                    let finished = {
                        let mut slot = car.tts.borrow_mut();
                        match slot.as_mut().map(|c| c.try_wait()) {
                            Some(Ok(Some(_))) => {
                                slot.take();
                                true
                            }
                            Some(Err(_)) => {
                                slot.take();
                                true
                            }
                            Some(Ok(None)) => false,
                            None => true,
                        }
                    };
                    if finished {
                        car.set_status("");
                        glib::ControlFlow::Break
                    } else {
                        glib::ControlFlow::Continue
                    }
                });
            }
            Err(e) => {
                tracing::warn!(error = %e, engine = engine.program(), "text-to-speech failed");
                car.toast("Couldn't read the messages aloud");
            }
        }
    }

    fn car_voice_reply(self: &Rc<Self>) {
        let Some(car) = self.car.borrow().clone() else {
            return;
        };
        if car.listening.get() {
            self.car_finish_voice();
            return;
        }
        if self.proxy().is_none() {
            car.toast("The messages service isn't running");
            return;
        }
        if car.selected.get().is_none() {
            car.toast("Select a conversation first");
            return;
        }
        let Some(_) = car::detect_voice() else {
            car.toast("Voice dictation isn't available");
            car.set_status("Install voxtype for a spoken reply");
            return;
        };
        let path = car::voice_output_path();
        let _ = std::fs::remove_file(&path);
        match Command::new("voxtype")
            .args(car::voice_start_args(&path))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
        {
            Ok(s) if s.success() => {
                car.listening.set(true);
                *car.voice_file.borrow_mut() = Some(path);
                car.set_status("Listening… tap Voice Reply when you are done");
                if let Some(child) = car.voice.child() {
                    if let Some(c) = child.downcast_ref::<adw::ButtonContent>() {
                        c.set_label("Done");
                    }
                }
                car.voice.add_css_class("suggested-action");
            }
            Ok(_) => {
                car.toast("Voice dictation isn't running");
                car.set_status("Start voxtype on the phone, then try again");
            }
            Err(e) => {
                tracing::warn!(error = %e, "voxtype start failed");
                car.toast("Voice dictation isn't available");
            }
        }
    }

    fn car_stop_voice(&self) {
        let Some(car) = self.car.borrow().clone() else {
            return;
        };
        if !car.listening.get() {
            return;
        }
        let _ = Command::new("voxtype")
            .args(car::voice_stop_args())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        car.listening.set(false);
        car.voice_file.borrow_mut().take();
        car.set_status("");
        reset_voice_button(&car);
    }

    fn car_finish_voice(self: &Rc<Self>) {
        let Some(car) = self.car.borrow().clone() else {
            return;
        };
        let path = car.voice_file.borrow().clone();
        let _ = Command::new("voxtype")
            .args(car::voice_stop_args())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        car.listening.set(false);
        reset_voice_button(&car);
        let Some(path) = path else {
            car.set_status("");
            return;
        };
        let text = std::fs::read_to_string(&path)
            .unwrap_or_default()
            .trim()
            .to_string();
        let _ = std::fs::remove_file(&path);
        car.voice_file.borrow_mut().take();
        if text.is_empty() {
            car.set_status("Didn't catch that");
            car.toast("Didn't catch that");
            return;
        }
        let Some(id) = car.selected.get() else {
            car.set_status("");
            return;
        };
        car.set_status("");
        self.send_body(id, text, &car.toasts);
    }
}

fn reset_voice_button(car: &CarWindow) {
    car.voice.remove_css_class("suggested-action");
    if let Some(child) = car.voice.child() {
        if let Some(c) = child.downcast_ref::<adw::ButtonContent>() {
            c.set_label("Voice Reply");
        }
    }
}

fn action_button(icon: &str, label: &str, class: &str) -> gtk::Button {
    let content = adw::ButtonContent::builder()
        .icon_name(icon)
        .label(label)
        .build();
    gtk::Button::builder()
        .child(&content)
        .hexpand(true)
        .css_classes([class])
        .build()
}

fn quick_button(label: &str) -> gtk::Button {
    let l = gtk::Label::builder()
        .label(label)
        .wrap(true)
        .justify(gtk::Justification::Center)
        .build();
    gtk::Button::builder()
        .child(&l)
        .hexpand(true)
        .css_classes(["car-quick"])
        .build()
}

fn car_bubble(m: &Message, tz: &chrono::Local) -> gtk::Widget {
    let out = m.direction == Direction::Out;
    let col = gtk::Box::new(gtk::Orientation::Vertical, 2);
    col.add_css_class("bubble-row");
    col.set_halign(if out {
        gtk::Align::End
    } else {
        gtk::Align::Start
    });
    let text = gtk::Label::builder()
        .label(&m.body)
        .wrap(true)
        .wrap_mode(pango::WrapMode::WordChar)
        .xalign(0.0)
        .selectable(false)
        .max_width_chars(36)
        .css_classes([
            "bubble",
            "car-bubble",
            if out { "outgoing" } else { "incoming" },
        ])
        .build();
    text.set_halign(if out {
        gtk::Align::End
    } else {
        gtk::Align::Start
    });
    col.append(&text);
    let meta = gtk::Label::new(Some(&format::delivery(m, tz)));
    meta.add_css_class("bubble-meta");
    meta.set_halign(if out {
        gtk::Align::End
    } else {
        gtk::Align::Start
    });
    col.append(&meta);
    col.upcast()
}

fn spawn_with_stdin(spawn: &car::TtsSpawn) -> std::io::Result<Child> {
    let mut cmd = Command::new(&spawn.program);
    cmd.args(&spawn.args)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if spawn.stdin_text.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    let mut child = cmd.spawn()?;
    if let (Some(text), Some(mut stdin)) = (spawn.stdin_text.as_ref(), child.stdin.take()) {
        let _ = stdin.write_all(text.as_bytes());
    }
    Ok(child)
}
