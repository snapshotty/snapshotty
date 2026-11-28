// SPDX-License-Identifier: BSD-3-Clause
import Clutter from 'gi://Clutter';
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import Meta from 'gi://Meta';
import Shell from 'gi://Shell';
import St from 'gi://St';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';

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
        this._capturedEventId = global.stage.connect('captured-event', (_actor, event) => {
            const type = event.type();
            if (type === Clutter.EventType.BUTTON_PRESS || type === Clutter.EventType.BUTTON_RELEASE) {
                const [x, y] = event.get_coords();
                const button = event.get_button();
                const pressed = type === Clutter.EventType.BUTTON_PRESS;
                if (this._dbusImpl) {
                    this._dbusImpl.emit_signal(
                        'PointerButtonEvent',
                        new GLib.Variant('(iiub)', [Math.round(x), Math.round(y), button, pressed])
                    );
                }
            }
            return Clutter.EVENT_PROPAGATE;
        });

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
        this.HideRecordingMask();
        if (this._windowCreatedId) {
            global.display.disconnect(this._windowCreatedId);
            this._windowCreatedId = null;
        }
        if (this._capturedEventId) {
            global.stage.disconnect(this._capturedEventId);
            this._capturedEventId = null;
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

    Ping() {
        return '1.0.0';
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

    ListWindows(includeOffscreen) {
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

    GetActiveWindow() {
        const win = global.display.get_focus_window();
        if (!win)
            return 'null';
        return JSON.stringify(this._serializeWindow(win));
    }

    GetPointer() {
        const [x, y, mods] = global.get_pointer();
        return [Math.round(x), Math.round(y), mods >>> 0];
    }

    async CaptureAreaToFileAsync([x, y, width, height, includeCursor, outputPath], invocation) {
        try {
            const screenshot = new Shell.Screenshot();
            const file = Gio.File.new_for_path(outputPath);
            const stream = file.replace(null, false, Gio.FileCreateFlags.NONE, null);
            await screenshot.screenshot_area(x, y, width, height, stream);
            stream.close(null);
            invocation.return_value(new GLib.Variant('(b)', [true]));
        } catch (_e) {
            invocation.return_value(new GLib.Variant('(b)', [false]));
        }
    }

    async CaptureWindowToFileAsync([windowId, includeShadow, outputPath], invocation) {
        try {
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
            const rect = targetWin.get_frame_rect();
            const pad = includeShadow ? 24 : 0;
            const sx = Math.max(0, rect.x - pad);
            const sy = Math.max(0, rect.y - pad);
            const sw = Math.max(1, rect.width + pad * 2);
            const sh = Math.max(1, rect.height + pad * 2);
            const screenshot = new Shell.Screenshot();
            const file = Gio.File.new_for_path(outputPath);
            const stream = file.replace(null, false, Gio.FileCreateFlags.NONE, null);
            await screenshot.screenshot_area(sx, sy, sw, sh, stream);
            stream.close(null);
            invocation.return_value(new GLib.Variant('(b)', [true]));
        } catch (_e) {
            invocation.return_value(new GLib.Variant('(b)', [false]));
        }
    }

    ShowRecordingMask(x, y, width, height, dimOutside) {
        this.HideRecordingMask();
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

    HideRecordingMask() {
        for (const actor of this._dimActors || []) {
            Main.layoutManager.removeChrome(actor);
            actor.destroy();
        }
        this._dimActors = [];
    }

    PromoteWindowAbove(titlePrefix) {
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
