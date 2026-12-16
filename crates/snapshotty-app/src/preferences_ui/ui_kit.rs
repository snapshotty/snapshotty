//! Shared widget helpers for the Preferences window: rows that persist into `Preferences`,
//! the searchable row index, dialogs, background execution, and theme helpers.

use crate::design_system::install_liquid_glass_css;
use crate::state::AppContext;
use gtk4::gio;
use gtk4::glib;
use gtk4::prelude::*;
use snapshotty_config::Preferences;
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

pub type TabId = &'static str;

/// One searchable preference row.
#[derive(Clone)]
pub struct SearchEntry {
    pub tab: TabId,
    pub title: String,
    pub keywords: String,
    pub widget: glib::WeakRef<gtk4::Widget>,
}

/// Builder context handed to every tab: knows the context, the tab id (for the search index),
/// how to show a toast, and the parent window for dialogs.
pub type SearchIndex = Rc<RefCell<Vec<SearchEntry>>>;
pub type ToastHandler = Rc<dyn Fn(&str, bool)>;

#[derive(Clone)]
pub struct Kit {
    pub ctx: Arc<AppContext>,
    pub tab: TabId,
    pub index: SearchIndex,
    pub toast: ToastHandler,
    pub parent: Rc<RefCell<Option<gtk4::Window>>>,
}

impl Kit {
    pub fn for_tab(&self, tab: TabId) -> Kit {
        let mut k = self.clone();
        k.tab = tab;
        k
    }

    pub fn parent_window(&self) -> Option<gtk4::Window> {
        self.parent.borrow().clone()
    }

    pub fn toast_ok(&self, text: &str) {
        (self.toast)(text, false);
    }

    pub fn toast_err(&self, text: &str) {
        (self.toast)(text, true);
    }

    /// Persists a preference mutation (JSON store + config.toml sync).
    pub fn save<F: FnOnce(&mut Preferences)>(&self, f: F) {
        self.ctx.update_preferences(f);
    }

    pub fn register(&self, widget: &impl IsA<gtk4::Widget>, title: &str, keywords: &str) {
        self.index.borrow_mut().push(SearchEntry {
            tab: self.tab,
            title: title.to_string(),
            keywords: keywords.to_string(),
            widget: widget.upcast_ref::<gtk4::Widget>().downgrade(),
        });
    }

    // ------------------------------------------------------------------ layout

    pub fn page(&self, title: &str, subtitle: &str) -> gtk4::Box {
        let page = gtk4::Box::new(gtk4::Orientation::Vertical, 14);
        page.set_margin_top(22);
        page.set_margin_bottom(28);
        page.set_margin_start(26);
        page.set_margin_end(26);
        let heading = gtk4::Label::builder()
            .label(title)
            .xalign(0.0)
            .css_classes(["title-1"])
            .build();
        heading.add_css_class("snapshotty-page-title");
        page.append(&heading);
        if !subtitle.is_empty() {
            let sub = muted_label(subtitle);
            page.append(&sub);
        }
        page
    }

    pub fn card(&self, page: &gtk4::Box, heading: Option<&str>) -> gtk4::Box {
        let wrapper = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        if let Some(text) = heading {
            let label = gtk4::Label::builder()
                .label(text)
                .xalign(0.0)
                .css_classes(["heading"])
                .build();
            label.add_css_class("snapshotty-card-heading");
            label.set_margin_start(4);
            wrapper.append(&label);
            self.register(&label, text, "");
        }
        let card = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        card.add_css_class("snapshotty-glass-card");
        wrapper.append(&card);
        page.append(&wrapper);
        card
    }

    /// Generic labelled row; returns the row box (used for search highlighting).
    pub fn row(
        &self,
        card: &gtk4::Box,
        title: &str,
        description: Option<&str>,
        control: &impl IsA<gtk4::Widget>,
    ) -> gtk4::Box {
        self.row_kw(card, title, description, control, "")
    }

    pub fn row_kw(
        &self,
        card: &gtk4::Box,
        title: &str,
        description: Option<&str>,
        control: &impl IsA<gtk4::Widget>,
        keywords: &str,
    ) -> gtk4::Box {
        if card.first_child().is_some() {
            let sep = gtk4::Separator::new(gtk4::Orientation::Horizontal);
            sep.add_css_class("snapshotty-row-sep");
            card.append(&sep);
        }
        let row = gtk4::Box::new(gtk4::Orientation::Horizontal, 14);
        row.add_css_class("snapshotty-pref-row");
        row.set_margin_top(9);
        row.set_margin_bottom(9);
        row.set_margin_start(14);
        row.set_margin_end(14);
        let text = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
        text.set_hexpand(true);
        text.set_valign(gtk4::Align::Center);
        let t = gtk4::Label::builder()
            .label(title)
            .xalign(0.0)
            .wrap(true)
            .build();
        text.append(&t);
        if let Some(desc) = description
            && !desc.is_empty()
        {
            let d = muted_label(desc);
            d.set_wrap(true);
            d.set_max_width_chars(60);
            text.append(&d);
        }
        row.append(&text);
        control.set_valign(gtk4::Align::Center);
        row.append(control);
        card.append(&row);
        let mut kw = keywords.to_string();
        if let Some(d) = description {
            kw.push(' ');
            kw.push_str(d);
        }
        self.register(&row, title, &kw);
        row
    }

    /// A full-width custom block inside a card (no label column).
    pub fn block(
        &self,
        card: &gtk4::Box,
        title: &str,
        content: &impl IsA<gtk4::Widget>,
    ) -> gtk4::Box {
        if card.first_child().is_some() {
            let sep = gtk4::Separator::new(gtk4::Orientation::Horizontal);
            sep.add_css_class("snapshotty-row-sep");
            card.append(&sep);
        }
        let holder = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        holder.set_margin_top(10);
        holder.set_margin_bottom(10);
        holder.set_margin_start(14);
        holder.set_margin_end(14);
        holder.append(content);
        card.append(&holder);
        if !title.is_empty() {
            self.register(&holder, title, "");
        }
        holder
    }

    pub fn note(&self, card: &gtk4::Box, text: &str) {
        let label = muted_label(text);
        label.set_wrap(true);
        label.set_margin_top(8);
        label.set_margin_bottom(8);
        label.set_margin_start(14);
        label.set_margin_end(14);
        card.append(&label);
    }

    // ------------------------------------------------------------------ typed rows

    pub fn switch_row(
        &self,
        card: &gtk4::Box,
        title: &str,
        description: Option<&str>,
        get: impl Fn(&Preferences) -> bool + 'static,
        set: impl Fn(&mut Preferences, bool) + 'static,
    ) -> gtk4::Switch {
        let sw = gtk4::Switch::builder()
            .active(get(&self.ctx.prefs()))
            .valign(gtk4::Align::Center)
            .build();
        let kit = self.clone();
        let set = Rc::new(set);
        sw.connect_active_notify(move |s| {
            let on = s.is_active();
            let set = set.clone();
            kit.save(move |p| set(p, on));
        });
        self.row(card, title, description, &sw);
        sw
    }

    /// Like `switch_row` but runs `after` once the value was persisted.
    pub fn switch_row_then(
        &self,
        card: &gtk4::Box,
        title: &str,
        description: Option<&str>,
        get: impl Fn(&Preferences) -> bool + 'static,
        set: impl Fn(&mut Preferences, bool) + 'static,
        after: impl Fn(bool) + 'static,
    ) -> gtk4::Switch {
        let sw = gtk4::Switch::builder()
            .active(get(&self.ctx.prefs()))
            .valign(gtk4::Align::Center)
            .build();
        let kit = self.clone();
        let set = Rc::new(set);
        sw.connect_active_notify(move |s| {
            let on = s.is_active();
            let set = set.clone();
            kit.save(move |p| set(p, on));
            after(on);
        });
        self.row(card, title, description, &sw);
        sw
    }

    pub fn dropdown_row<T: Copy + PartialEq + 'static>(
        &self,
        card: &gtk4::Box,
        title: &str,
        description: Option<&str>,
        options: Vec<(T, String)>,
        get: impl Fn(&Preferences) -> T + 'static,
        set: impl Fn(&mut Preferences, T) + 'static,
    ) -> gtk4::DropDown {
        let dd = make_dropdown(&options, get(&self.ctx.prefs()));
        let kit = self.clone();
        let set = Rc::new(set);
        let values: Vec<T> = options.iter().map(|(v, _)| *v).collect();
        dd.connect_selected_notify(move |d| {
            if let Some(value) = values.get(d.selected() as usize).copied() {
                let set = set.clone();
                kit.save(move |p| set(p, value));
            }
        });
        let kw: String = options
            .iter()
            .map(|(_, l)| l.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        self.row_kw(card, title, description, &dd, &kw);
        dd
    }

    #[allow(clippy::too_many_arguments)]
    pub fn spin_row(
        &self,
        card: &gtk4::Box,
        title: &str,
        description: Option<&str>,
        min: f64,
        max: f64,
        step: f64,
        digits: u32,
        get: impl Fn(&Preferences) -> f64 + 'static,
        set: impl Fn(&mut Preferences, f64) + 'static,
    ) -> gtk4::SpinButton {
        let spin = gtk4::SpinButton::with_range(min, max, step);
        spin.set_digits(digits);
        spin.set_value(get(&self.ctx.prefs()));
        spin.set_width_chars(7);
        let kit = self.clone();
        let set = Rc::new(set);
        let debounced = debounce(300, move |value: f64| {
            let set = set.clone();
            kit.save(move |p| set(p, value));
        });
        spin.connect_value_changed(move |s| debounced(s.value()));
        self.row(card, title, description, &spin);
        spin
    }

    pub fn entry_row(
        &self,
        card: &gtk4::Box,
        title: &str,
        description: Option<&str>,
        placeholder: &str,
        get: impl Fn(&Preferences) -> String + 'static,
        set: impl Fn(&mut Preferences, String) + 'static,
    ) -> gtk4::Entry {
        let entry = gtk4::Entry::builder()
            .text(get(&self.ctx.prefs()))
            .placeholder_text(placeholder)
            .width_chars(28)
            .build();
        let kit = self.clone();
        let set = Rc::new(set);
        let debounced = debounce(450, move |value: String| {
            let set = set.clone();
            kit.save(move |p| set(p, value));
        });
        entry.connect_changed(move |e| debounced(e.text().to_string()));
        self.row(card, title, description, &entry);
        entry
    }

    pub fn button_row(
        &self,
        card: &gtk4::Box,
        title: &str,
        description: Option<&str>,
        button_label: &str,
        on_click: impl Fn(&gtk4::Button) + 'static,
    ) -> gtk4::Button {
        let btn = pill_button(button_label);
        btn.connect_clicked(move |b| on_click(b));
        self.row(card, title, description, &btn);
        btn
    }

    /// Folder chooser row bound to a `String` preference path.
    pub fn folder_row(
        &self,
        card: &gtk4::Box,
        title: &str,
        description: Option<&str>,
        get: impl Fn(&Preferences) -> String + 'static,
        set: impl Fn(&mut Preferences, String) + 'static,
    ) {
        let label = gtk4::Label::builder()
            .label(shorten_path(&get(&self.ctx.prefs())))
            .ellipsize(gtk4::pango::EllipsizeMode::Middle)
            .max_width_chars(30)
            .xalign(1.0)
            .build();
        label.add_css_class("snapshotty-muted");
        let btn = pill_button("Choose…");
        let holder = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        holder.append(&label);
        holder.append(&btn);
        let kit = self.clone();
        let set = Rc::new(set);
        let label2 = label.clone();
        btn.connect_clicked(move |_| {
            let kit = kit.clone();
            let set = set.clone();
            let label = label2.clone();
            choose_folder(kit.parent_window().as_ref(), "Choose Folder", move |path| {
                let text = path.to_string_lossy().into_owned();
                label.set_text(&shorten_path(&text));
                let set = set.clone();
                kit.save(move |p| set(p, text));
            });
        });
        self.row(card, title, description, &holder);
    }
}

// ---------------------------------------------------------------------- free helpers

pub fn muted_label(text: &str) -> gtk4::Label {
    let l = gtk4::Label::builder()
        .label(text)
        .xalign(0.0)
        .wrap(true)
        .build();
    l.add_css_class("snapshotty-muted");
    l
}

pub fn pill_button(label: &str) -> gtk4::Button {
    let b = gtk4::Button::with_label(label);
    b.add_css_class("snapshotty-pill");
    b
}

pub fn primary_button(label: &str) -> gtk4::Button {
    let b = gtk4::Button::with_label(label);
    b.add_css_class("snapshotty-pill-primary");
    b
}

pub fn destructive_button(label: &str) -> gtk4::Button {
    let b = gtk4::Button::with_label(label);
    b.add_css_class("snapshotty-pill-destructive");
    b
}

pub fn icon_button(icon: &str, tooltip: &str) -> gtk4::Button {
    let b = gtk4::Button::from_icon_name(icon);
    b.add_css_class("snapshotty-squircle");
    b.set_tooltip_text(Some(tooltip));
    b
}

pub fn make_dropdown<T: Copy + PartialEq>(options: &[(T, String)], current: T) -> gtk4::DropDown {
    let labels: Vec<&str> = options.iter().map(|(_, l)| l.as_str()).collect();
    let dd = gtk4::DropDown::from_strings(&labels);
    if let Some(idx) = options.iter().position(|(v, _)| *v == current) {
        dd.set_selected(idx as u32);
    }
    dd.set_valign(gtk4::Align::Center);
    dd
}

pub fn opts<T: Copy>(items: &[(T, &str)]) -> Vec<(T, String)> {
    items.iter().map(|(v, l)| (*v, (*l).to_string())).collect()
}

pub fn shorten_path(path: &str) -> String {
    if let Ok(home) = std::env::var("HOME")
        && let Some(rest) = path.strip_prefix(&home)
    {
        return format!("~{rest}");
    }
    path.to_string()
}

pub fn keycap_box(parts: &[String]) -> gtk4::Box {
    let b = gtk4::Box::new(gtk4::Orientation::Horizontal, 4);
    for part in parts {
        let l = gtk4::Label::new(Some(part));
        l.add_css_class("snapshotty-keycap");
        b.append(&l);
    }
    b
}

pub fn copy_text(text: &str) {
    if let Some(display) = gtk4::gdk::Display::default() {
        display.clipboard().set_text(text);
    }
}

/// Debounces rapid-fire UI events (spin buttons, entries) before persisting.
pub fn debounce<A: 'static>(delay_ms: u64, f: impl Fn(A) + 'static) -> impl Fn(A) + 'static {
    let f = Rc::new(f);
    let pending: Rc<RefCell<Option<glib::SourceId>>> = Rc::new(RefCell::new(None));
    move |arg: A| {
        if let Some(id) = pending.borrow_mut().take() {
            id.remove();
        }
        let f = f.clone();
        let pending2 = pending.clone();
        let cell = Rc::new(RefCell::new(Some(arg)));
        let id = glib::timeout_add_local_once(Duration::from_millis(delay_ms), move || {
            pending2.borrow_mut().take();
            if let Some(a) = cell.borrow_mut().take() {
                f(a);
            }
        });
        *pending.borrow_mut() = Some(id);
    }
}

/// Runs blocking work on a worker thread and delivers the result on the GTK main loop.
pub fn run_bg<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
    done: impl FnOnce(T) + 'static,
) {
    glib::spawn_future_local(async move {
        if let Ok(value) = gio::spawn_blocking(work).await {
            done(value);
        }
    });
}

/// Case-insensitive subsequence fuzzy score (higher is better); `None` if not matching.
pub fn fuzzy_score(query: &str, text: &str) -> Option<i32> {
    let trimmed = query.trim().to_lowercase();
    let q: Vec<char> = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    if q.is_empty() {
        return Some(0);
    }
    let lowered = text.to_lowercase();
    let t: Vec<char> = lowered.chars().collect();
    let mut score = 0i32;
    if let Some(pos) = lowered.find(&trimmed) {
        score += 100 - (pos.min(60) as i32);
    }
    let mut ti = 0usize;
    let mut last: Option<usize> = None;
    for &qc in &q {
        let mut found = None;
        while ti < t.len() {
            if t[ti] == qc {
                found = Some(ti);
                ti += 1;
                break;
            }
            ti += 1;
        }
        let idx = found?;
        score += 4;
        if let Some(l) = last
            && idx == l + 1
        {
            score += 6;
        }
        if idx == 0 || !t[idx - 1].is_alphanumeric() {
            score += 5;
        }
        last = Some(idx);
    }
    Some(score)
}

/// Temporarily highlights a row (used by Ctrl+F jump).
pub fn flash_row(widget: &gtk4::Widget) {
    widget.add_css_class("snapshotty-highlight-row");
    let weak = widget.downgrade();
    glib::timeout_add_local_once(Duration::from_millis(2400), move || {
        if let Some(w) = weak.upgrade() {
            w.remove_css_class("snapshotty-highlight-row");
        }
    });
}

// ---------------------------------------------------------------------- theme

pub fn system_prefers_dark() -> bool {
    std::process::Command::new("gsettings")
        .args(["get", "org.gnome.desktop.interface", "color-scheme"])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).contains("dark"))
        .unwrap_or(true)
}

/// Re-installs the Liquid Glass stylesheet + preferences extras for the current appearance.
pub fn apply_theme(ctx: &AppContext) {
    apply_theme_with(ctx, ctx.prefs().general.use_liquid_glass);
}

/// [`apply_theme`] with the "Liquid Glass surfaces" value given, for use inside the settings
/// mutation that is about to store it.
pub fn apply_theme_with(ctx: &AppContext, glass: bool) {
    use snapshotty_config::AppearanceMode;
    let mode = ctx.prefs().general.appearance;
    let dark = match mode {
        AppearanceMode::Dark => true,
        AppearanceMode::Light => false,
        AppearanceMode::System => system_prefers_dark(),
    };
    if let Some(settings) = gtk4::Settings::default() {
        settings.set_gtk_application_prefer_dark_theme(dark);
    }
    install_liquid_glass_css(dark, glass);
    install_prefs_css(dark);
}

pub fn install_prefs_css(dark: bool) {
    let (accent_bg, row_sep, field_bg) = if dark {
        (
            "rgba(99, 102, 241, 0.30)",
            "rgba(255,255,255,0.08)",
            "rgba(255,255,255,0.06)",
        )
    } else {
        (
            "rgba(79, 70, 229, 0.18)",
            "rgba(0,0,0,0.08)",
            "rgba(0,0,0,0.04)",
        )
    };
    let css = format!(
        r#"
        listbox.snapshotty-nav {{ background: transparent; }}
        listbox.snapshotty-nav row {{
            border-radius: 10px; padding: 7px 10px; margin: 2px 10px;
        }}
        listbox.snapshotty-nav row:selected {{ background-color: {accent_bg}; }}
        .snapshotty-row-sep {{ background-color: {row_sep}; min-height: 1px; margin: 0 14px; }}
        .snapshotty-page-title {{ font-size: 24px; font-weight: 700; }}
        .snapshotty-card-heading {{ font-size: 13px; font-weight: 700; opacity: 0.8; }}
        .snapshotty-toast {{
            background-color: rgba(20, 22, 30, 0.92); color: #fff; border-radius: 999px;
            padding: 8px 18px; border: 1px solid rgba(255,255,255,0.18);
        }}
        .snapshotty-toast-error {{ background-color: rgba(185, 28, 28, 0.94); }}
        .snapshotty-field {{ background-color: {field_bg}; border-radius: 10px; padding: 6px 10px; }}
        .snapshotty-badge {{
            border-radius: 999px; padding: 1px 9px; font-size: 11px; font-weight: 700;
            background-color: rgba(128,134,150,0.25);
        }}
        .snapshotty-badge-ok {{ background-color: rgba(34,197,94,0.28); color: #86efac; }}
        .snapshotty-badge-warn {{ background-color: rgba(245,158,11,0.28); color: #fcd34d; }}
        .snapshotty-badge-bad {{ background-color: rgba(239,68,68,0.28); color: #fca5a5; }}
        .snapshotty-recording-keycap {{ min-width: 120px; }}
        .snapshotty-recording-keycap.recording {{
            background-color: rgba(99,102,241,0.35); border-color: #818cf8;
        }}
        "#
    );
    let provider = gtk4::CssProvider::new();
    provider.load_from_data(&css);
    if let Some(display) = gtk4::gdk::Display::default() {
        gtk4::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION + 1,
        );
    }
}

// ---------------------------------------------------------------------- dialogs

pub fn confirm(
    parent: Option<&gtk4::Window>,
    title: &str,
    detail: &str,
    confirm_label: &str,
    on_confirm: impl FnOnce() + 'static,
) {
    let dialog = gtk4::AlertDialog::builder()
        .modal(true)
        .message(title)
        .detail(detail)
        .buttons(["Cancel", confirm_label])
        .cancel_button(0)
        .default_button(0)
        .build();
    dialog.choose(parent, gio::Cancellable::NONE, move |res| {
        if matches!(res, Ok(1)) {
            on_confirm();
        }
    });
}

pub fn message(parent: Option<&gtk4::Window>, title: &str, detail: &str) {
    let dialog = gtk4::AlertDialog::builder()
        .modal(true)
        .message(title)
        .detail(detail)
        .buttons(["OK"])
        .default_button(0)
        .build();
    dialog.show(parent);
}

pub fn choose_folder(
    parent: Option<&gtk4::Window>,
    title: &str,
    on_pick: impl FnOnce(PathBuf) + 'static,
) {
    let dialog = gtk4::FileDialog::builder().title(title).modal(true).build();
    dialog.select_folder(parent, gio::Cancellable::NONE, move |res| {
        if let Ok(file) = res
            && let Some(path) = file.path()
        {
            on_pick(path);
        }
    });
}

fn filters_for(filters: &[(&str, &[&str])]) -> gio::ListStore {
    let store = gio::ListStore::new::<gtk4::FileFilter>();
    for (name, patterns) in filters {
        let f = gtk4::FileFilter::new();
        f.set_name(Some(name));
        for p in *patterns {
            f.add_pattern(p);
        }
        store.append(&f);
    }
    store
}

pub fn choose_file_open(
    parent: Option<&gtk4::Window>,
    title: &str,
    filters: &[(&str, &[&str])],
    on_pick: impl FnOnce(PathBuf) + 'static,
) {
    let mut builder = gtk4::FileDialog::builder().title(title).modal(true);
    if !filters.is_empty() {
        builder = builder.filters(&filters_for(filters));
    }
    let dialog = builder.build();
    dialog.open(parent, gio::Cancellable::NONE, move |res| {
        if let Ok(file) = res
            && let Some(path) = file.path()
        {
            on_pick(path);
        }
    });
}

pub fn choose_file_save(
    parent: Option<&gtk4::Window>,
    title: &str,
    initial_name: &str,
    filters: &[(&str, &[&str])],
    on_pick: impl FnOnce(PathBuf) + 'static,
) {
    let mut builder = gtk4::FileDialog::builder()
        .title(title)
        .modal(true)
        .initial_name(initial_name);
    if !filters.is_empty() {
        builder = builder.filters(&filters_for(filters));
    }
    let dialog = builder.build();
    dialog.save(parent, gio::Cancellable::NONE, move |res| {
        if let Ok(file) = res
            && let Some(path) = file.path()
        {
            on_pick(path);
        }
    });
}

/// One input in a `prompt_fields` dialog.
pub struct PromptField {
    pub label: String,
    pub initial: String,
    pub secret: bool,
}

impl PromptField {
    pub fn text(label: &str, initial: &str) -> Self {
        Self {
            label: label.into(),
            initial: initial.into(),
            secret: false,
        }
    }

    pub fn secret(label: &str) -> Self {
        Self {
            label: label.into(),
            initial: String::new(),
            secret: true,
        }
    }
}

/// Modal form dialog with one entry per field; calls `on_ok(values)` when confirmed.
pub fn prompt_fields(
    parent: Option<&gtk4::Window>,
    title: &str,
    message_text: &str,
    fields: Vec<PromptField>,
    ok_label: &str,
    on_ok: impl Fn(Vec<String>) -> Result<(), String> + 'static,
) {
    let win = gtk4::Window::builder()
        .title(title)
        .modal(true)
        .default_width(420)
        .resizable(false)
        .build();
    win.add_css_class("snapshotty-window");
    if let Some(p) = parent {
        win.set_transient_for(Some(p));
    }
    let root = gtk4::Box::new(gtk4::Orientation::Vertical, 10);
    root.set_margin_top(18);
    root.set_margin_bottom(18);
    root.set_margin_start(20);
    root.set_margin_end(20);
    if !message_text.is_empty() {
        root.append(&muted_label(message_text));
    }
    let mut widgets: Vec<gtk4::Editable> = Vec::new();
    for f in &fields {
        let l = gtk4::Label::builder().label(&f.label).xalign(0.0).build();
        root.append(&l);
        if f.secret {
            let e = gtk4::PasswordEntry::builder().show_peek_icon(true).build();
            e.set_text(&f.initial);
            root.append(&e);
            widgets.push(e.upcast());
        } else {
            let e = gtk4::Entry::builder().text(&f.initial).build();
            e.set_activates_default(true);
            root.append(&e);
            widgets.push(e.upcast());
        }
    }
    let error = gtk4::Label::builder().xalign(0.0).wrap(true).build();
    error.add_css_class("error");
    root.append(&error);
    let buttons = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    buttons.set_halign(gtk4::Align::End);
    let cancel = pill_button("Cancel");
    let ok = primary_button(ok_label);
    buttons.append(&cancel);
    buttons.append(&ok);
    root.append(&buttons);
    win.set_child(Some(&root));
    win.set_default_widget(Some(&ok));
    let win_c = win.clone();
    cancel.connect_clicked(move |_| win_c.close());
    let win_o = win.clone();
    ok.connect_clicked(move |_| {
        let values: Vec<String> = widgets.iter().map(|w| w.text().to_string()).collect();
        match on_ok(values) {
            Ok(()) => win_o.close(),
            Err(msg) => error.set_text(&msg),
        }
    });
    win.present();
}

/// Returns the first existing candidate path.
pub fn first_existing(candidates: &[PathBuf]) -> Option<PathBuf> {
    candidates.iter().find(|p| p.exists()).cloned()
}

/// Locates a brand/icon/wallpaper/sound asset (`assets/...`) relative to the workspace, XDG data
/// directory, or installed system share directory.
pub fn asset_path(relative: &str) -> Option<PathBuf> {
    let alt_relative = relative
        .strip_prefix("wallpapers/")
        .map(|rest| format!("Wallpapers/{rest}"))
        .or_else(|| {
            relative
                .strip_prefix("sounds/")
                .map(|rest| format!("Sounds/{rest}"))
        });

    let mut roots = vec![
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../assets"),
        snapshotty_core::SnapshottyPaths::resolve().data_dir,
        PathBuf::from("/usr/share/snapshotty"),
        PathBuf::from("/usr/local/share/snapshotty"),
    ];
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        roots.push(dir.join("../share/snapshotty"));
    }

    let mut candidates = Vec::with_capacity(roots.len() * 2);
    for root in roots {
        candidates.push(root.join(relative));
        if let Some(alt) = &alt_relative {
            candidates.push(root.join(alt));
        }
    }
    first_existing(&candidates)
}

/// Badge label (`ok`/`warn`/`bad`/neutral) for status chips.
pub fn badge(text: &str, kind: &str) -> gtk4::Label {
    let l = gtk4::Label::new(Some(text));
    l.add_css_class("snapshotty-badge");
    match kind {
        "ok" => l.add_css_class("snapshotty-badge-ok"),
        "warn" => l.add_css_class("snapshotty-badge-warn"),
        "bad" => l.add_css_class("snapshotty-badge-bad"),
        _ => {}
    }
    l.set_valign(gtk4::Align::Center);
    l
}

// ---------------------------------------------------------------------- tab environment

/// Everything a tab builder needs: the row kit plus window-level services.
#[derive(Clone)]
pub struct TabEnv {
    pub kit: Kit,
    pub display: Arc<crate::backend::DisplayBackend>,
    pub hotkeys: Arc<crate::backend::GlobalHotkeyManager>,
    pub manager: std::rc::Weak<super::PreferencesWindowManager>,
    /// Rebuilds every tab (after reset/import) keeping the current tab selected.
    pub reload: Rc<dyn Fn()>,
    /// Switches to another tab by id (`shortcuts`, `cloud`, …).
    pub goto_tab: Rc<dyn Fn(&str)>,
}

impl TabEnv {
    pub fn kit_for(&self, tab: TabId) -> Kit {
        self.kit.for_tab(tab)
    }

    pub fn open_canvas(&self, id: Option<uuid::Uuid>) {
        if let Some(mgr) = self.manager.upgrade() {
            mgr.open_automation_canvas(id);
        }
    }
}
