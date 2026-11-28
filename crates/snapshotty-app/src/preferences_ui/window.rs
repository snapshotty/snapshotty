//! The Preferences window: 220 pt sidebar, 14 tabs, `Ctrl+F` fuzzy search with jump + highlight,
//! back/forward navigation, and live theme reinstall.

use super::ui_kit::{
    Kit, SearchEntry, TabEnv, TabId, apply_theme, flash_row, fuzzy_score, muted_label,
};
use super::{tab_ai, tab_automations, tab_cloud, tab_shortcuts, tabs_core, tabs_pro};
use crate::backend::{DisplayBackend, GlobalHotkeyManager};
use crate::state::AppContext;
use gtk4::glib;
use gtk4::prelude::*;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::Duration;

struct TabDef {
    id: TabId,
    title: &'static str,
    icon: &'static str,
    keywords: &'static str,
}

const TABS: [TabDef; 14] = [
    TabDef {
        id: "general",
        title: "General",
        icon: "emblem-system-symbolic",
        keywords: "language appearance theme sounds startup login updates diagnostics export folder",
    },
    TabDef {
        id: "menu-bar",
        title: "Menu Bar",
        icon: "view-list-symbolic",
        keywords: "tray icon status items order menu",
    },
    TabDef {
        id: "capture",
        title: "Capture",
        icon: "camera-photo-symbolic",
        keywords: "screenshot format template magnifier ruler color picker toolbar after capture ocr translate",
    },
    TabDef {
        id: "recording",
        title: "Recording",
        icon: "media-record-symbolic",
        keywords: "video fps audio microphone cursor keystrokes clicks gif quality resolution",
    },
    TabDef {
        id: "annotate",
        title: "Annotate",
        icon: "document-edit-symbolic",
        keywords: "tools stamps colors clipboard measure magnifier editor",
    },
    TabDef {
        id: "ai",
        title: "AI",
        icon: "starred-symbolic",
        keywords: "agent ollama endpoint claude codex opencode model consent provider",
    },
    TabDef {
        id: "quick-access",
        title: "Quick Access",
        icon: "view-grid-symbolic",
        keywords: "cards overlay position dismiss swipe actions slots",
    },
    TabDef {
        id: "history",
        title: "History",
        icon: "document-open-recent-symbolic",
        keywords: "retention panel floating clear captures",
    },
    TabDef {
        id: "shortcuts",
        title: "Shortcuts",
        icon: "input-keyboard-symbolic",
        keywords: "hotkeys keyboard keybindings global record reset conflict",
    },
    TabDef {
        id: "automations",
        title: "Automations",
        icon: "emblem-synchronizing-symbolic",
        keywords: "workflows gallery activity secrets security route app import export recipe",
    },
    TabDef {
        id: "permissions",
        title: "Permissions",
        icon: "security-high-symbolic",
        keywords: "portal screencast pipewire gnome extension health wayland tray",
    },
    TabDef {
        id: "command-line",
        title: "Command Line",
        icon: "utilities-terminal-symbolic",
        keywords: "cli socket approved callers mcp path install",
    },
    TabDef {
        id: "cloud",
        title: "Cloud",
        icon: "weather-overcast-symbolic",
        keywords: "upload s3 r2 google drive imgbb custom uploader sxcu credentials",
    },
    TabDef {
        id: "advanced",
        title: "Advanced & About",
        icon: "help-about-symbolic",
        keywords: "config.toml sync import export reset about version license onboarding diagnostics report",
    },
];

fn normalize(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_lowercase()
}

/// Maps tab slugs/aliases (`menubar`, `cli`, `about`, …) to a canonical tab id.
pub fn resolve_tab_id(raw: &str) -> Option<TabId> {
    let n = normalize(raw);
    if n.is_empty() {
        return None;
    }
    match n.as_str() {
        "cli" | "commandline" => return Some("command-line"),
        "about" | "advancedabout" | "config" | "configtoml" => return Some("advanced"),
        "menubar" | "tray" => return Some("menu-bar"),
        "quickaccess" => return Some("quick-access"),
        "hotkeys" | "keyboard" | "shortcut" => return Some("shortcuts"),
        "automation" | "workflows" => return Some("automations"),
        "settings" | "preferences" => return Some("general"),
        _ => {}
    }
    TABS.iter()
        .find(|t| normalize(t.id) == n || normalize(t.title) == n)
        .map(|t| t.id)
}

pub struct PreferencesWindow {
    win: gtk4::ApplicationWindow,
    ctx: Arc<AppContext>,
    display: Arc<DisplayBackend>,
    hotkeys: Arc<GlobalHotkeyManager>,
    manager: std::rc::Weak<super::PreferencesWindowManager>,
    stack: gtk4::Stack,
    nav: gtk4::ListBox,
    scrolls: RefCell<HashMap<TabId, gtk4::ScrolledWindow>>,
    index: Rc<RefCell<Vec<SearchEntry>>>,
    parent_slot: Rc<RefCell<Option<gtk4::Window>>>,
    toast_label: gtk4::Label,
    toast_revealer: gtk4::Revealer,
    toast_gen: Rc<Cell<u32>>,
    current: RefCell<TabId>,
    history: RefCell<Vec<TabId>>,
    history_pos: Cell<usize>,
    back_btn: gtk4::Button,
    fwd_btn: gtk4::Button,
    suppress_nav: Cell<bool>,
    search_bar: gtk4::SearchBar,
    search_entry: gtk4::SearchEntry,
    results_list: gtk4::ListBox,
    results_popover: gtk4::Popover,
    results: RefCell<Vec<(TabId, glib::WeakRef<gtk4::Widget>)>>,
    alive: Cell<bool>,
    closed_cb: RefCell<Option<Box<dyn Fn()>>>,
    weak_self: RefCell<Weak<PreferencesWindow>>,
}

impl PreferencesWindow {
    pub fn new(
        app: &gtk4::Application,
        ctx: Arc<AppContext>,
        display: Arc<DisplayBackend>,
        hotkeys: Arc<GlobalHotkeyManager>,
        manager: std::rc::Weak<super::PreferencesWindowManager>,
    ) -> Rc<Self> {
        apply_theme(&ctx);

        let win = gtk4::ApplicationWindow::builder()
            .application(app)
            .title("Snapshotty Preferences")
            .default_width(980)
            .default_height(680)
            .build();
        win.add_css_class("snapshotty-window");

        // ---- header bar
        let header = gtk4::HeaderBar::new();
        let back_btn = gtk4::Button::from_icon_name("go-previous-symbolic");
        back_btn.set_tooltip_text(Some("Back (Alt+Left)"));
        back_btn.add_css_class("snapshotty-squircle");
        let fwd_btn = gtk4::Button::from_icon_name("go-next-symbolic");
        fwd_btn.set_tooltip_text(Some("Forward (Alt+Right)"));
        fwd_btn.add_css_class("snapshotty-squircle");
        header.pack_start(&back_btn);
        header.pack_start(&fwd_btn);
        let search_toggle = gtk4::ToggleButton::new();
        search_toggle.set_icon_name("system-search-symbolic");
        search_toggle.set_tooltip_text(Some("Search preferences (Ctrl+F)"));
        search_toggle.add_css_class("snapshotty-squircle");
        header.pack_end(&search_toggle);
        win.set_titlebar(Some(&header));

        // ---- sidebar
        let nav = gtk4::ListBox::new();
        nav.add_css_class("snapshotty-nav");
        nav.set_selection_mode(gtk4::SelectionMode::Single);
        for tab in TABS.iter() {
            let row_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 10);
            let icon = gtk4::Image::from_icon_name(tab.icon);
            icon.set_pixel_size(16);
            let label = gtk4::Label::builder().label(tab.title).xalign(0.0).build();
            row_box.append(&icon);
            row_box.append(&label);
            nav.append(&row_box);
        }
        let nav_scroll = gtk4::ScrolledWindow::builder()
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .vexpand(true)
            .child(&nav)
            .build();
        let brand = gtk4::Label::builder()
            .label("Snapshotty")
            .xalign(0.0)
            .margin_start(20)
            .margin_top(16)
            .margin_bottom(10)
            .build();
        brand.add_css_class("title-3");
        let sidebar = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        sidebar.add_css_class("snapshotty-sidebar");
        sidebar.set_width_request(220);
        sidebar.append(&brand);
        sidebar.append(&nav_scroll);

        // ---- content: search bar + stack + toast overlay
        let stack = gtk4::Stack::new();
        stack.set_transition_type(gtk4::StackTransitionType::Crossfade);
        stack.set_transition_duration(120);
        stack.set_hexpand(true);
        stack.set_vexpand(true);

        let search_entry = gtk4::SearchEntry::new();
        search_entry.set_placeholder_text(Some("Search all preferences…"));
        search_entry.set_width_request(420);
        let search_bar = gtk4::SearchBar::new();
        search_bar.set_child(Some(&search_entry));
        search_bar.set_key_capture_widget(None::<&gtk4::Widget>);
        search_toggle
            .bind_property("active", &search_bar, "search-mode-enabled")
            .bidirectional()
            .sync_create()
            .build();

        let results_list = gtk4::ListBox::new();
        results_list.set_selection_mode(gtk4::SelectionMode::Single);
        let results_scroll = gtk4::ScrolledWindow::builder()
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .min_content_width(440)
            .max_content_height(320)
            .propagate_natural_height(true)
            .child(&results_list)
            .build();
        let results_popover = gtk4::Popover::new();
        results_popover.set_child(Some(&results_scroll));
        results_popover.set_autohide(false);
        results_popover.set_has_arrow(false);
        results_popover.set_position(gtk4::PositionType::Bottom);
        results_popover.set_parent(&search_entry);

        let toast_label = gtk4::Label::new(None);
        toast_label.add_css_class("snapshotty-toast");
        let toast_revealer = gtk4::Revealer::new();
        toast_revealer.set_transition_type(gtk4::RevealerTransitionType::SlideUp);
        toast_revealer.set_halign(gtk4::Align::Center);
        toast_revealer.set_valign(gtk4::Align::End);
        toast_revealer.set_margin_bottom(20);
        toast_revealer.set_child(Some(&toast_label));
        toast_revealer.set_can_target(false);

        let overlay = gtk4::Overlay::new();
        overlay.set_child(Some(&stack));
        overlay.add_overlay(&toast_revealer);

        let content = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        content.set_hexpand(true);
        content.append(&search_bar);
        content.append(&overlay);

        let root = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        root.append(&sidebar);
        root.append(&content);
        win.set_child(Some(&root));

        let this = Rc::new(Self {
            win: win.clone(),
            ctx,
            display,
            hotkeys,
            manager,
            stack,
            nav,
            scrolls: RefCell::new(HashMap::new()),
            index: Rc::new(RefCell::new(Vec::new())),
            parent_slot: Rc::new(RefCell::new(Some(win.clone().upcast()))),
            toast_label,
            toast_revealer,
            toast_gen: Rc::new(Cell::new(0)),
            current: RefCell::new("general"),
            history: RefCell::new(vec!["general"]),
            history_pos: Cell::new(0),
            back_btn,
            fwd_btn,
            suppress_nav: Cell::new(false),
            search_bar,
            search_entry,
            results_list,
            results_popover,
            results: RefCell::new(Vec::new()),
            alive: Cell::new(true),
            closed_cb: RefCell::new(None),
            weak_self: RefCell::new(Weak::new()),
        });
        *this.weak_self.borrow_mut() = Rc::downgrade(&this);

        this.rebuild_pages();
        this.wire_navigation();
        this.wire_search();
        this.wire_keys();
        this.update_history_buttons();

        let weak = Rc::downgrade(&this);
        win.connect_close_request(move |_| {
            if let Some(w) = weak.upgrade() {
                w.alive.set(false);
                w.results_popover.unparent();
                if let Some(cb) = w.closed_cb.borrow().as_ref() {
                    cb();
                }
            }
            glib::Propagation::Proceed
        });
        this
    }

    pub fn is_alive(&self) -> bool {
        self.alive.get()
    }

    pub fn on_closed(&self, f: impl Fn() + 'static) {
        *self.closed_cb.borrow_mut() = Some(Box::new(f));
    }

    pub fn present(&self, tab: Option<&str>) {
        if let Some(id) = tab.and_then(resolve_tab_id) {
            self.select_tab(id, true);
            if tab.map(normalize).as_deref() == Some("about") {
                self.scroll_to_text("About Snapshotty");
            }
        }
        self.win.present();
    }

    fn kit(&self) -> Kit {
        let weak = self.weak_self.borrow().clone();
        Kit {
            ctx: self.ctx.clone(),
            tab: "general",
            index: self.index.clone(),
            toast: Rc::new(move |text, is_error| {
                if let Some(w) = weak.upgrade() {
                    w.show_toast(text, is_error);
                }
            }),
            parent: self.parent_slot.clone(),
        }
    }

    fn rebuild_pages(self: &Rc<Self>) {
        // Remove existing pages.
        while let Some(child) = self.stack.first_child() {
            self.stack.remove(&child);
        }
        self.scrolls.borrow_mut().clear();
        self.index.borrow_mut().clear();

        let weak_reload = Rc::downgrade(self);
        let weak_goto = Rc::downgrade(self);
        let env = TabEnv {
            kit: self.kit(),
            display: self.display.clone(),
            hotkeys: self.hotkeys.clone(),
            manager: self.manager.clone(),
            reload: Rc::new(move || {
                if let Some(w) = weak_reload.upgrade() {
                    // Defer so the triggering widget is not destroyed mid-callback.
                    glib::idle_add_local_once(move || {
                        w.rebuild_pages();
                        let current = *w.current.borrow();
                        w.stack.set_visible_child_name(current);
                    });
                }
            }),
            goto_tab: Rc::new(move |id| {
                if let Some(w) = weak_goto.upgrade()
                    && let Some(tab) = resolve_tab_id(id)
                {
                    w.select_tab(tab, true);
                }
            }),
        };

        for tab in TABS.iter() {
            let page = match tab.id {
                "general" => tabs_core::general(&env),
                "menu-bar" => tabs_core::menu_bar(&env),
                "capture" => tabs_core::capture(&env),
                "recording" => tabs_core::recording(&env),
                "annotate" => tabs_core::annotate(&env),
                "ai" => tab_ai::ai(&env),
                "quick-access" => tabs_core::quick_access(&env),
                "history" => tabs_core::history(&env),
                "shortcuts" => tab_shortcuts::shortcuts(&env),
                "automations" => tab_automations::automations(&env),
                "permissions" => tabs_pro::permissions(&env),
                "command-line" => tabs_pro::command_line(&env),
                "cloud" => tab_cloud::cloud(&env),
                _ => tabs_pro::advanced(&env),
            };
            // Make the tab title itself searchable.
            env.kit
                .for_tab(tab.id)
                .register(&page, tab.title, tab.keywords);
            let scroll = gtk4::ScrolledWindow::builder()
                .hscrollbar_policy(gtk4::PolicyType::Never)
                .vexpand(true)
                .hexpand(true)
                .child(&page)
                .build();
            self.stack.add_named(&scroll, Some(tab.id));
            self.scrolls.borrow_mut().insert(tab.id, scroll);
        }
        let current = *self.current.borrow();
        self.stack.set_visible_child_name(current);
        self.sync_nav(current);
    }

    fn sync_nav(&self, tab: TabId) {
        if let Some(idx) = TABS.iter().position(|t| t.id == tab) {
            self.suppress_nav.set(true);
            if let Some(row) = self.nav.row_at_index(idx as i32) {
                self.nav.select_row(Some(&row));
            }
            self.suppress_nav.set(false);
        }
    }

    fn select_tab(&self, tab: TabId, record_history: bool) {
        if *self.current.borrow() != tab {
            if record_history {
                let mut hist = self.history.borrow_mut();
                let pos = self.history_pos.get();
                hist.truncate(pos + 1);
                hist.push(tab);
                self.history_pos.set(hist.len() - 1);
            }
            *self.current.borrow_mut() = tab;
        }
        self.stack.set_visible_child_name(tab);
        self.sync_nav(tab);
        self.update_history_buttons();
    }

    fn update_history_buttons(&self) {
        let pos = self.history_pos.get();
        let len = self.history.borrow().len();
        self.back_btn.set_sensitive(pos > 0);
        self.fwd_btn.set_sensitive(pos + 1 < len);
    }

    fn go_history(&self, delta: isize) {
        let pos = self.history_pos.get() as isize + delta;
        let tab = {
            let hist = self.history.borrow();
            if pos < 0 || pos as usize >= hist.len() {
                return;
            }
            hist[pos as usize]
        };
        self.history_pos.set(pos as usize);
        *self.current.borrow_mut() = tab;
        self.stack.set_visible_child_name(tab);
        self.sync_nav(tab);
        self.update_history_buttons();
    }

    fn wire_navigation(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.nav.connect_row_selected(move |_, row| {
            let Some(w) = weak.upgrade() else { return };
            if w.suppress_nav.get() {
                return;
            }
            if let Some(row) = row
                && let Some(tab) = TABS.get(row.index() as usize)
            {
                w.select_tab(tab.id, true);
            }
        });
        let weak = Rc::downgrade(self);
        self.back_btn.connect_clicked(move |_| {
            if let Some(w) = weak.upgrade() {
                w.go_history(-1);
            }
        });
        let weak = Rc::downgrade(self);
        self.fwd_btn.connect_clicked(move |_| {
            if let Some(w) = weak.upgrade() {
                w.go_history(1);
            }
        });
    }

    fn wire_keys(self: &Rc<Self>) {
        let key = gtk4::EventControllerKey::new();
        key.set_propagation_phase(gtk4::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        key.connect_key_pressed(move |_, keyval, _, state| {
            let Some(w) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            let ctrl = state.contains(gtk4::gdk::ModifierType::CONTROL_MASK);
            let alt = state.contains(gtk4::gdk::ModifierType::ALT_MASK);
            if ctrl && (keyval == gtk4::gdk::Key::f || keyval == gtk4::gdk::Key::F) {
                w.search_bar.set_search_mode(true);
                w.search_entry.grab_focus();
                return glib::Propagation::Stop;
            }
            if alt && keyval == gtk4::gdk::Key::Left {
                w.go_history(-1);
                return glib::Propagation::Stop;
            }
            if alt && keyval == gtk4::gdk::Key::Right {
                w.go_history(1);
                return glib::Propagation::Stop;
            }
            if keyval == gtk4::gdk::Key::Escape && w.search_bar.is_search_mode() {
                w.search_bar.set_search_mode(false);
                w.results_popover.popdown();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        self.win.add_controller(key);
    }

    fn wire_search(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.search_entry.connect_search_changed(move |entry| {
            if let Some(w) = weak.upgrade() {
                w.run_search(entry.text().as_str());
            }
        });
        let weak = Rc::downgrade(self);
        self.search_entry.connect_activate(move |_| {
            if let Some(w) = weak.upgrade() {
                w.jump_to_result(0);
            }
        });
        let weak = Rc::downgrade(self);
        self.search_entry.connect_stop_search(move |_| {
            if let Some(w) = weak.upgrade() {
                w.search_bar.set_search_mode(false);
                w.results_popover.popdown();
            }
        });
        let weak = Rc::downgrade(self);
        self.results_list.connect_row_activated(move |_, row| {
            if let Some(w) = weak.upgrade() {
                w.jump_to_result(row.index().max(0) as usize);
            }
        });
        let weak = Rc::downgrade(self);
        self.search_bar
            .connect_search_mode_enabled_notify(move |bar| {
                if !bar.is_search_mode()
                    && let Some(w) = weak.upgrade()
                {
                    w.results_popover.popdown();
                }
            });
    }

    fn run_search(&self, query: &str) {
        while let Some(child) = self.results_list.first_child() {
            self.results_list.remove(&child);
        }
        self.results.borrow_mut().clear();
        if query.trim().is_empty() {
            self.results_popover.popdown();
            return;
        }
        let mut scored: Vec<(i32, SearchEntry)> = Vec::new();
        for entry in self.index.borrow().iter() {
            let tab_title = TABS
                .iter()
                .find(|t| t.id == entry.tab)
                .map(|t| t.title)
                .unwrap_or("");
            let title_score = fuzzy_score(query, &entry.title).map(|s| s * 3);
            let kw_score =
                fuzzy_score(query, &format!("{} {}", entry.keywords, tab_title)).map(|s| s / 2);
            let best = match (title_score, kw_score) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            };
            if let Some(score) = best
                && entry.widget.upgrade().is_some()
            {
                scored.push((score, entry.clone()));
            }
        }
        scored.sort_by_key(|b| std::cmp::Reverse(b.0));
        scored.truncate(9);
        if scored.is_empty() {
            let l = muted_label("No matching preferences");
            l.set_margin_top(10);
            l.set_margin_bottom(10);
            l.set_margin_start(14);
            self.results_list.append(&l);
            self.results_popover.popup();
            return;
        }
        for (_, entry) in scored {
            let row = gtk4::Box::new(gtk4::Orientation::Horizontal, 10);
            row.set_margin_top(6);
            row.set_margin_bottom(6);
            row.set_margin_start(10);
            row.set_margin_end(10);
            let title = gtk4::Label::builder()
                .label(&entry.title)
                .xalign(0.0)
                .hexpand(true)
                .ellipsize(gtk4::pango::EllipsizeMode::End)
                .max_width_chars(42)
                .build();
            let tab_title = TABS
                .iter()
                .find(|t| t.id == entry.tab)
                .map(|t| t.title)
                .unwrap_or("");
            let tab = muted_label(tab_title);
            row.append(&title);
            row.append(&tab);
            self.results_list.append(&row);
            self.results
                .borrow_mut()
                .push((entry.tab, entry.widget.clone()));
        }
        if let Some(first) = self.results_list.row_at_index(0) {
            self.results_list.select_row(Some(&first));
        }
        self.results_popover.popup();
    }

    fn jump_to_result(&self, idx: usize) {
        let target = self.results.borrow().get(idx).cloned();
        let Some((tab, widget)) = target else { return };
        self.results_popover.popdown();
        self.select_tab(tab, true);
        let scrolls = self.scrolls.borrow().get(tab).cloned();
        glib::timeout_add_local_once(Duration::from_millis(140), move || {
            let (Some(widget), Some(scroll)) = (widget.upgrade(), scrolls) else {
                return;
            };
            Self::scroll_widget_into_view(&scroll, &widget);
            flash_row(&widget);
        });
    }

    fn scroll_widget_into_view(scroll: &gtk4::ScrolledWindow, widget: &gtk4::Widget) {
        let Some(viewport) = scroll.child() else {
            return;
        };
        let content = viewport
            .downcast_ref::<gtk4::Viewport>()
            .and_then(|v| v.child())
            .unwrap_or(viewport);
        if let Some((_, y)) = widget.translate_coordinates(&content, 0.0, 0.0) {
            let adj = scroll.vadjustment();
            let target = (y - 70.0).clamp(0.0, (adj.upper() - adj.page_size()).max(0.0));
            adj.set_value(target);
        }
    }

    fn scroll_to_text(&self, text: &str) {
        let tab = *self.current.borrow();
        let found = self
            .index
            .borrow()
            .iter()
            .find(|e| e.tab == tab && e.title == text)
            .and_then(|e| e.widget.upgrade());
        let scroll = self.scrolls.borrow().get(tab).cloned();
        if let (Some(widget), Some(scroll)) = (found, scroll) {
            glib::timeout_add_local_once(Duration::from_millis(160), move || {
                Self::scroll_widget_into_view(&scroll, &widget);
            });
        }
    }

    pub fn show_toast(&self, text: &str, is_error: bool) {
        self.toast_label.set_text(text);
        if is_error {
            self.toast_label.add_css_class("snapshotty-toast-error");
        } else {
            self.toast_label.remove_css_class("snapshotty-toast-error");
        }
        self.toast_revealer.set_reveal_child(true);
        let generation = self.toast_gen.get().wrapping_add(1);
        self.toast_gen.set(generation);
        let gen_cell = self.toast_gen.clone();
        let revealer = self.toast_revealer.clone();
        glib::timeout_add_local_once(
            Duration::from_millis(if is_error { 4200 } else { 2400 }),
            move || {
                if gen_cell.get() == generation {
                    revealer.set_reveal_child(false);
                }
            },
        );
    }
}
