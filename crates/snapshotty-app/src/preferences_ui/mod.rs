//! Snapshotty Preferences window (980×680, 14 tabs) and the automation canvas editor.

pub mod automation_canvas_window;
pub mod sys_integration;
pub mod tab_ai;
pub mod tab_automations;
pub mod tab_cloud;
pub mod tab_shortcuts;
pub mod tabs_core;
pub mod tabs_pro;
pub mod ui_kit;
pub mod window;

use crate::backend::{DisplayBackend, GlobalHotkeyManager};
use crate::state::AppContext;
use automation_canvas_window::AutomationCanvasWindow;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use uuid::Uuid;
use window::PreferencesWindow;

/// Owns the (lazily built) Preferences window and automation canvas editor.
pub struct PreferencesWindowManager {
    app: gtk4::Application,
    ctx: Arc<AppContext>,
    display: Arc<DisplayBackend>,
    hotkeys: Arc<GlobalHotkeyManager>,
    window: RefCell<Option<Rc<PreferencesWindow>>>,
    canvas: RefCell<Option<Rc<AutomationCanvasWindow>>>,
    me: RefCell<std::rc::Weak<PreferencesWindowManager>>,
}

impl PreferencesWindowManager {
    pub fn new(
        app: &gtk4::Application,
        ctx: Arc<AppContext>,
        display: Arc<DisplayBackend>,
        hotkeys: Arc<GlobalHotkeyManager>,
    ) -> Rc<Self> {
        let mgr = Rc::new(Self {
            app: app.clone(),
            ctx,
            display,
            hotkeys,
            window: RefCell::new(None),
            canvas: RefCell::new(None),
            me: RefCell::new(std::rc::Weak::new()),
        });
        *mgr.me.borrow_mut() = Rc::downgrade(&mgr);
        mgr
    }

    /// Shows Preferences, optionally jumping to a tab (`general`, `menu-bar`, `capture`, `recording`,
    /// `annotate`, `ai`, `quick-access`, `history`, `shortcuts`, `automations`, `permissions`,
    /// `command-line`, `cloud`, `advanced`, `about`).
    pub fn present(&self, tab: Option<&str>) {
        let existing = self.window.borrow().clone();
        if let Some(win) = existing
            && win.is_alive()
        {
            win.present(tab);
            return;
        }
        let manager = self.me.borrow().clone();
        let win = PreferencesWindow::new(
            &self.app,
            self.ctx.clone(),
            self.display.clone(),
            self.hotkeys.clone(),
            manager,
        );
        let slot_owner = self.me.borrow().clone();
        win.on_closed(move || {
            if let Some(mgr) = slot_owner.upgrade() {
                mgr.window.borrow_mut().take();
            }
        });
        win.present(tab);
        *self.window.borrow_mut() = Some(win);
    }

    /// Opens the n8n-style automation canvas editor for an existing automation or a new one.
    pub fn open_automation_canvas(&self, automation_id: Option<Uuid>) {
        let existing = self.canvas.borrow().clone();
        let canvas = match existing {
            Some(c) => c,
            None => {
                let c = AutomationCanvasWindow::new(&self.app, self.ctx.clone());
                *self.canvas.borrow_mut() = Some(c.clone());
                c
            }
        };
        canvas.present(automation_id);
    }
}
