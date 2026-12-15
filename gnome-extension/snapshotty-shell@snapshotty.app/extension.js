// SPDX-License-Identifier: BSD-3-Clause
import Clutter from 'gi://Clutter';
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import Meta from 'gi://Meta';
import Shell from 'gi://Shell';
import St from 'gi://St';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import * as PanelMenu from 'resource:///org/gnome/shell/ui/panelMenu.js';
import {isSafeCapturePath, senderIsAllowed} from './auth.js';
import {windowClip} from './capture.js';

// Meta.Rectangle became Mtk.Rectangle in GNOME 46; take whichever this Shell has.
let ClipRectangle = null;
try {
    ClipRectangle = (await import('gi://Mtk')).default.Rectangle;
} catch (_e) {
    ClipRectangle = Meta.Rectangle ?? null;
}

Gio._promisify(Shell.Screenshot, 'composite_to_stream');

// `Id` the Snapshotty StatusNotifierItem advertises; used to place the recording controls beside it.
const TRAY_ITEM_ID = 'snapshotty';

const DBUS_IFACE_XML = `
<node>
  <interface name="app.snapshotty.ShellBridge">
    <method name="Ping">
      <arg type="s" direction="out" name="version"/>
    </method>
    <method name="ListWindows">
      <arg type="b" direction="in" name="include_offscreen"/>
      <arg type="s" direction="out" name="windows_json"/>
    </method>
    <method name="GetActiveWindow">
      <arg type="s" direction="out" name="window_json"/>
    </method>
    <method name="GetPointer">
      <arg type="i" direction="out" name="x"/>
      <arg type="i" direction="out" name="y"/>
      <arg type="u" direction="out" name="mods"/>
    </method>
    <method name="CaptureAreaToFile">
      <arg type="i" direction="in" name="x"/>
      <arg type="i" direction="in" name="y"/>
      <arg type="i" direction="in" name="width"/>
      <arg type="i" direction="in" name="height"/>
      <arg type="b" direction="in" name="include_cursor"/>
      <arg type="s" direction="in" name="output_path"/>
      <arg type="b" direction="out" name="ok"/>
    </method>
    <method name="CaptureWindowToFile">
      <arg type="u" direction="in" name="window_id"/>
      <arg type="b" direction="in" name="include_shadow"/>
      <arg type="s" direction="in" name="output_path"/>
      <arg type="b" direction="out" name="ok"/>
    </method>
    <method name="ShowRecordingMask">
      <arg type="i" direction="in" name="x"/>
      <arg type="i" direction="in" name="y"/>
      <arg type="i" direction="in" name="width"/>
      <arg type="i" direction="in" name="height"/>
      <arg type="b" direction="in" name="dim_outside"/>
    </method>
    <method name="HideRecordingMask"/>
    <method name="PromoteWindowAbove">
      <arg type="s" direction="in" name="title_prefix"/>
    </method>
    <method name="SetPointerEvents">
      <arg type="b" direction="in" name="enabled"/>
    </method>
    <method name="ShowRecordingControls">
      <arg type="b" direction="in" name="paused"/>
    </method>
    <method name="HideRecordingControls"/>
    <signal name="RecordingControlActivated">
      <arg type="s" name="action"/>
    </signal>
    <signal name="PointerButtonEvent">
      <arg type="i" name="x"/>
      <arg type="i" name="y"/>
      <arg type="u" name="button"/>
      <arg type="b" name="pressed"/>
    </signal>
  </interface>
</node>
`;

export default class SnapshottyShellExtension extends Extension {
    enable() {
        this._dimActors = [];
        this._windowCreatedId = global.display.connect('window-created', (_d, win) => {
            this._maybePromoteWindow(win);
        });
        // Only the Snapshotty app may use the bridge; the answer is cached per bus connection.
        this._senderCache = new Map();
        // Pointer button events are off until the app asks for them.
        this._pointerEvents = false;

        this._dbusImpl = Gio.DBusExportedObject.wrapJSObject(DBUS_IFACE_XML, this);
        this._dbusImpl.export(Gio.DBus.session, '/app/snapshotty/ShellBridge');
        this._busNameId = Gio.bus_own_name_on_connection(
            Gio.DBus.session,
            'app.snapshotty.ShellBridge',
            Gio.BusNameOwnerFlags.REPLACE,
            null,
            null
        );
    }

    disable() {
        this._hideRecordingMask();
        this._hideRecordingControls();
        this._setPointerEvents(false);
        this._senderCache = null;
        if (this._windowCreatedId) {
            global.display.disconnect(this._windowCreatedId);
            this._windowCreatedId = null;
        }
        if (this._busNameId) {
            Gio.bus_unown_name(this._busNameId);
            this._busNameId = null;
        }
        if (this._dbusImpl) {
            this._dbusImpl.unexport();
            this._dbusImpl = null;
        }
    }

    // Version probe; the only method open to every caller.
    Ping() {
        return '1.2.0';
    }

    // Answers an unauthorised caller with an error and returns false.
    _authorize(invocation) {
        const sender = invocation.get_sender();
        let allowed = this._senderCache?.get(sender);
        if (allowed === undefined) {
            allowed = senderIsAllowed(Gio.DBus.session, sender);
            if (this._senderCache) {
                if (this._senderCache.size > 64)
                    this._senderCache.clear();
                this._senderCache.set(sender, allowed);
            }
        }
        if (!allowed) {
            invocation.return_dbus_error(
                'org.freedesktop.DBus.Error.AccessDenied',
                'Only the Snapshotty app may use this interface.'
            );
        }
        return allowed;
    }

    SetPointerEventsAsync([enabled], invocation) {
        if (!this._authorize(invocation))
            return;
        this._setPointerEvents(enabled);
        invocation.return_value(null);
    }

    // Emits PointerButtonEvent for desktop clicks, but only while the app asked for it.
    _setPointerEvents(enabled) {
        if (enabled === (this._capturedEventId !== undefined && this._capturedEventId !== null))
            return;
        if (enabled) {
            this._capturedEventId = global.stage.connect('captured-event', (_actor, event) => {
                const type = event.type();
                if (type === Clutter.EventType.BUTTON_PRESS || type === Clutter.EventType.BUTTON_RELEASE) {
                    const [x, y] = event.get_coords();
                    this._dbusImpl?.emit_signal(
                        'PointerButtonEvent',
                        new GLib.Variant('(iiub)', [
                            Math.round(x),
                            Math.round(y),
                            event.get_button(),
                            type === Clutter.EventType.BUTTON_PRESS,
                        ])
                    );
                }
                return Clutter.EVENT_PROPAGATE;
            });
        } else {
            global.stage.disconnect(this._capturedEventId);
            this._capturedEventId = null;
        }
    }

    _serializeWindow(win) {
        const rect = win.get_frame_rect();
        const tracker = Shell.WindowTracker.get_default();
        const app = tracker.get_window_app(win);
        const appName = app ? app.get_name() : (win.get_wm_class() || 'Application');
        const appId = app ? app.get_id() : (win.get_gtk_application_id() || null);
        return {
            id: win.get_id(),
            title: win.get_title() || null,
            app: {
                name: appName,
                bundleId: appId,
                pid: win.get_pid(),
            },
            frame: {
                x: rect.x,
                y: rect.y,
                width: rect.width,
                height: rect.height,
            },
            displayId: win.get_monitor(),
            isOnScreen: !win.minimized && win.showing_on_its_workspace(),
            isActive: win.has_focus(),
        };
    }

    ListWindowsAsync([includeOffscreen], invocation) {
        if (!this._authorize(invocation))
            return;
        invocation.return_value(new GLib.Variant('(s)', [this._listWindows(includeOffscreen)]));
    }

    _listWindows(includeOffscreen) {
        const actors = global.get_window_actors();
        const out = [];
        for (let i = actors.length - 1; i >= 0; i--) {
            const win = actors[i].get_meta_window();
            if (!win || win.get_window_type() !== Meta.WindowType.NORMAL)
                continue;
            const info = this._serializeWindow(win);
            if (!includeOffscreen && !info.isOnScreen)
                continue;
            out.push(info);
        }
        return JSON.stringify(out);
    }

    GetActiveWindowAsync(_params, invocation) {
        if (!this._authorize(invocation))
            return;
        invocation.return_value(new GLib.Variant('(s)', [this._getActiveWindow()]));
    }

    _getActiveWindow() {
        const win = global.display.get_focus_window();
        if (!win)
            return 'null';
        return JSON.stringify(this._serializeWindow(win));
    }

    GetPointerAsync(_params, invocation) {
        if (!this._authorize(invocation))
            return;
        invocation.return_value(new GLib.Variant('(iiu)', this._getPointer()));
    }

    _getPointer() {
        const [x, y, mods] = global.get_pointer();
        return [Math.round(x), Math.round(y), mods >>> 0];
    }

    async CaptureAreaToFileAsync([x, y, width, height, includeCursor, outputPath], invocation) {
        if (!this._authorize(invocation))
            return;
        try {
            if (!isSafeCapturePath(outputPath))
                throw new Error('unsafe output path');
            const screenshot = new Shell.Screenshot();
            const file = Gio.File.new_for_path(outputPath);
            // create() fails when the file exists, so a capture can never overwrite anything.
            const stream = file.create(Gio.FileCreateFlags.NONE, null);
            await screenshot.screenshot_area(x, y, width, height, stream);
            stream.close(null);
            invocation.return_value(new GLib.Variant('(b)', [true]));
        } catch (_e) {
            invocation.return_value(new GLib.Variant('(b)', [false]));
        }
    }

    async CaptureWindowToFileAsync([windowId, includeShadow, outputPath], invocation) {
        if (!this._authorize(invocation))
            return;
        try {
            if (!isSafeCapturePath(outputPath))
                throw new Error('unsafe output path');
            const actors = global.get_window_actors();
            let targetWin = null;
            for (const actor of actors) {
                const win = actor.get_meta_window();
                if (win && win.get_id() === windowId) {
                    targetWin = win;
                    break;
                }
            }
            if (!targetWin) {
                invocation.return_value(new GLib.Variant('(b)', [false]));
                return;
            }
            // Paint the window's own actor: other windows and popups in front of it do not show up,
            // and the corners and shadow keep their transparency. Falls back to grabbing the
            // screen area below when the actor cannot be painted (for example a minimized window).
            try {
                await this._captureWindowActor(targetWin, includeShadow, outputPath);
                invocation.return_value(new GLib.Variant('(b)', [true]));
                return;
            } catch (e) {
                log(`snapshotty: window actor capture failed (${e}); grabbing the screen area instead`);
                try {
                    Gio.File.new_for_path(outputPath).delete(null);
                } catch (_e) {
                    // Nothing was written.
                }
            }

            const rect = targetWin.get_frame_rect();
            const pad = includeShadow ? 24 : 0;
            const sx = Math.max(0, rect.x - pad);
            const sy = Math.max(0, rect.y - pad);
            const sw = Math.max(1, rect.width + pad * 2);
            const sh = Math.max(1, rect.height + pad * 2);
            const screenshot = new Shell.Screenshot();
            const file = Gio.File.new_for_path(outputPath);
            const stream = file.create(Gio.FileCreateFlags.NONE, null);
            await screenshot.screenshot_area(sx, sy, sw, sh, stream);
            stream.close(null);
            invocation.return_value(new GLib.Variant('(b)', [true]));
        } catch (_e) {
            invocation.return_value(new GLib.Variant('(b)', [false]));
        }
    }

    async _captureWindowActor(win, includeShadow, outputPath) {
        const actor = win.get_compositor_private();
        if (!actor)
            throw new Error('the window has no actor');
        const clip = windowClip(win.get_frame_rect(), actor.get_position(), includeShadow);
        let rectangle = null;
        if (clip) {
            if (!ClipRectangle)
                throw new Error('no rectangle type to clip with');
            rectangle = new ClipRectangle(clip);
        }
        const content = actor.paint_to_content(rectangle);
        if (!content)
            throw new Error('the window could not be painted');
        const texture = content.get_texture();
        const stream = Gio.File.new_for_path(outputPath).create(Gio.FileCreateFlags.NONE, null);
        try {
            await Shell.Screenshot.composite_to_stream(texture, 0, 0, -1, -1, 1, null, 0, 0, 1, stream);
        } finally {
            stream.close(null);
        }
    }

    ShowRecordingMaskAsync([x, y, width, height, dimOutside], invocation) {
        if (!this._authorize(invocation))
            return;
        this._showRecordingMask(x, y, width, height, dimOutside);
        invocation.return_value(null);
    }

    _showRecordingMask(x, y, width, height, dimOutside) {
        this._hideRecordingMask();
        const [sw, sh] = global.display.get_size();
        const border = 2;
        const bx = x - border;
        const by = y - border;
        const bw = width + border * 2;
        const bh = height + border * 2;

        // Always draw a thin frame strictly outside the captured area so it never appears in ScreencastArea.
        const frameStrips = [
            [bx, by, bw, border],
            [bx, y + height, bw, border],
            [bx, y, border, height],
            [x + width, y, border, height],
        ];
        for (const [fx, fy, fw, fh] of frameStrips) {
            if (fw <= 0 || fh <= 0)
                continue;
            const strip = new St.Widget({
                style_class: 'snapshotty-region-frame-edge',
                reactive: false,
                x: fx,
                y: fy,
                width: fw,
                height: fh,
            });
            Main.layoutManager.addTopChrome(strip, {trackFullscreen: true});
            this._dimActors.push(strip);
        }

        if (!dimOutside)
            return;
        const rects = [
            [0, 0, sw, Math.max(0, by)],
            [0, by + bh, sw, Math.max(0, sh - (by + bh))],
            [0, by, Math.max(0, bx), bh],
            [bx + bw, by, Math.max(0, sw - (bx + bw)), bh],
        ];
        for (const [rx, ry, rw, rh] of rects) {
            if (rw <= 0 || rh <= 0)
                continue;
            const box = new St.Widget({
                style_class: 'snapshotty-dim-mask',
                reactive: false,
                x: rx,
                y: ry,
                width: rw,
                height: rh,
            });
            Main.layoutManager.addTopChrome(box, {trackFullscreen: true});
            this._dimActors.push(box);
        }
    }

    HideRecordingMaskAsync(_params, invocation) {
        if (!this._authorize(invocation))
            return;
        this._hideRecordingMask();
        invocation.return_value(null);
    }

    _hideRecordingMask() {
        for (const actor of this._dimActors || []) {
            Main.layoutManager.removeChrome(actor);
            actor.destroy();
        }
        this._dimActors = [];
    }

    // ---- recording controls (pause/resume + stop & save) beside the Snapshotty tray icon ----------

    // Async form only to learn the caller: the controls are removed if that client vanishes, so a crashed
    // app never leaves stale buttons in the panel.
    ShowRecordingControlsAsync([paused], invocation) {
        if (!this._authorize(invocation))
            return;
        this._watchControlsOwner(invocation.get_sender());
        this._showRecordingControls(paused);
        invocation.return_value(null);
    }

    _watchControlsOwner(sender) {
        if (!sender || this._controlsOwner === sender)
            return;
        this._unwatchControlsOwner();
        this._controlsOwner = sender;
        this._controlsOwnerWatchId = Gio.bus_watch_name_on_connection(
            Gio.DBus.session,
            sender,
            Gio.BusNameWatcherFlags.NONE,
            null,
            () => this._hideRecordingControls()
        );
    }

    _unwatchControlsOwner() {
        if (this._controlsOwnerWatchId) {
            Gio.bus_unwatch_name(this._controlsOwnerWatchId);
            this._controlsOwnerWatchId = 0;
        }
        this._controlsOwner = null;
    }

    _showRecordingControls(paused) {
        if (!this._recControls) {
            const pause = this._makeControlButton('snapshotty-rec-pause', () =>
                this._recControls.paused ? 'resume' : 'pause');
            const stop = this._makeControlButton('snapshotty-rec-stop', () => 'stop');
            stop.icon.icon_name = 'media-playback-stop-symbolic';
            stop.set_accessible_name('Stop and save recording');
            this._recControls = {pause, stop, paused: null};
            this._placeRecordingControls();
        }
        this._setControlsPaused(paused);
    }

    HideRecordingControlsAsync(_params, invocation) {
        if (!this._authorize(invocation))
            return;
        this._hideRecordingControls();
        invocation.return_value(null);
    }

    _hideRecordingControls() {
        this._unwatchControlsOwner();
        if (!this._recControls)
            return;
        const {pause, stop} = this._recControls;
        this._recControls = null;
        pause.destroy();
        stop.destroy();
    }

    _setControlsPaused(paused) {
        const controls = this._recControls;
        if (!controls || controls.paused === paused)
            return;
        controls.paused = paused;
        controls.pause.icon.icon_name = paused
            ? 'media-playback-start-symbolic'
            : 'media-playback-pause-symbolic';
        controls.pause.set_accessible_name(paused ? 'Resume recording' : 'Pause recording');
    }

    _makeControlButton(styleClass, actionFor) {
        const button = new PanelMenu.Button(0.5, styleClass, true);
        button.add_style_class_name(styleClass);
        button.icon = new St.Icon({style_class: 'system-status-icon'});
        button.add_child(button.icon);
        const fire = () => {
            const action = actionFor();
            // Flip pause <-> resume right away; the app confirms the real state shortly after.
            if (action === 'pause')
                this._setControlsPaused(true);
            else if (action === 'resume')
                this._setControlsPaused(false);
            this._dbusImpl?.emit_signal(
                'RecordingControlActivated',
                new GLib.Variant('(s)', [action])
            );
        };
        button.connect('button-release-event', (_actor, event) => {
            if (event.get_button() !== Clutter.BUTTON_PRIMARY)
                return Clutter.EVENT_PROPAGATE;
            fire();
            return Clutter.EVENT_STOP;
        });
        button.connect('touch-event', (_actor, event) => {
            if (event.type() !== Clutter.EventType.TOUCH_END)
                return Clutter.EVENT_PROPAGATE;
            fire();
            return Clutter.EVENT_STOP;
        });
        button.connect('key-release-event', (_actor, event) => {
            const key = event.get_key_symbol();
            if (key !== Clutter.KEY_space && key !== Clutter.KEY_Return && key !== Clutter.KEY_KP_Enter)
                return Clutter.EVENT_PROPAGATE;
            fire();
            return Clutter.EVENT_STOP;
        });
        return button;
    }

    // The panel actor of the Snapshotty AppIndicator icon, when the AppIndicator extension shows it.
    _findTrayIcon() {
        for (const [role, indicator] of Object.entries(Main.panel.statusArea)) {
            if (!role.startsWith('appindicator-') || !indicator)
                continue;
            try {
                if (indicator._indicator?.id === TRAY_ITEM_ID)
                    return indicator;
            } catch (_e) {}
        }
        return null;
    }

    // Inserts the buttons directly after the Snapshotty tray icon (in whatever box holds it, which also
    // covers panels re-parented by other extensions), falling back to the start of the right box.
    _placeRecordingControls() {
        const {pause, stop} = this._recControls;
        const trayIcon = this._findTrayIcon();
        const anchor = trayIcon?.container;
        const box = anchor?.get_parent();
        if (box) {
            const index = box.get_children().indexOf(anchor);
            box.insert_child_at_index(pause.container, index + 1);
            box.insert_child_at_index(stop.container, index + 2);
            return;
        }
        Main.panel.addToStatusArea('snapshotty-rec-stop', stop, 0, 'right');
        Main.panel.addToStatusArea('snapshotty-rec-pause', pause, 0, 'right');
    }

    PromoteWindowAboveAsync([titlePrefix], invocation) {
        if (!this._authorize(invocation))
            return;
        this._promoteWindowAbove(titlePrefix);
        invocation.return_value(null);
    }

    _promoteWindowAbove(titlePrefix) {
        for (const actor of global.get_window_actors()) {
            const win = actor.get_meta_window();
            if (win && win.get_title()?.startsWith(titlePrefix)) {
                win.make_above();
            }
        }
    }

    _maybePromoteWindow(win) {
        const check = () => {
            const title = win.get_title() || '';
            if (
                title.startsWith('Snapshotty Quick Access') ||
                title.startsWith('Snapshotty Pin') ||
                title.startsWith('Snapshotty Overlay') ||
                title.startsWith('Snapshotty Recording') ||
                title.startsWith('Snapshotty History')
            ) {
                win.make_above();
                win.stick();
            }
        };
        check();
        const sig = win.connect('notify::title', () => {
            check();
        });
        GLib.timeout_add(GLib.PRIORITY_DEFAULT, 2500, () => {
            try {
                win.disconnect(sig);
            } catch (_e) {}
            return GLib.SOURCE_REMOVE;
        });
    }
}
