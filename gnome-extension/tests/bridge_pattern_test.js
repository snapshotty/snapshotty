// SPDX-License-Identifier: BSD-3-Clause
//
// Run with:  gjs -m gnome-extension/tests/bridge_pattern_test.js
//
// Exports the extension's real D-Bus interface XML on a throw-away bus name, with handlers written
// the way extension.js writes them (`<Name>Async(params, invocation)` + `_authorize`), and checks
// the calling convention end to end over the real session bus: typed replies, void methods, the
// open `Ping`, and AccessDenied for callers that are not on the allow-list.
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import System from 'system';
import {executableName, senderIsAllowed} from '../snapshotty-shell@snapshotty.app/auth.js';

const extensionSource = new TextDecoder().decode(
    GLib.file_get_contents(GLib.build_filenamev([
        GLib.path_get_dirname(import.meta.url.replace('file://', '')),
        '..', 'snapshotty-shell@snapshotty.app', 'extension.js',
    ]))[1]);
const XML = extensionSource.match(/const DBUS_IFACE_XML = `([\s\S]*?)`;/)[1];

const BUS = `app.snapshotty.ShellBridgeTest${Date.now()}`;
const PATH = '/app/snapshotty/ShellBridgeTest';
const IFACE = 'app.snapshotty.ShellBridge';
const conn = Gio.DBus.session;
const myExe = executableName(Gio.File.new_for_path('/proc/self/exe')
    .query_info('standard::symlink-target', Gio.FileQueryInfoFlags.NOFOLLOW_SYMLINKS, null)
    .get_symlink_target());

let allowList = [myExe];
let maskCalls = 0;

class Bridge {
    Ping() {
        return '1.0.0';
    }

    _authorize(invocation) {
        const ok = senderIsAllowed(conn, invocation.get_sender(), allowList);
        if (!ok)
            invocation.return_dbus_error('org.freedesktop.DBus.Error.AccessDenied', 'denied');
        return ok;
    }

    ListWindowsAsync([includeOffscreen], invocation) {
        if (!this._authorize(invocation))
            return;
        invocation.return_value(new GLib.Variant('(s)', [JSON.stringify({offscreen: includeOffscreen})]));
    }

    GetPointerAsync(_params, invocation) {
        if (!this._authorize(invocation))
            return;
        invocation.return_value(new GLib.Variant('(iiu)', [7, 9, 16]));
    }

    ShowRecordingMaskAsync([x, y, w, h, dim], invocation) {
        if (!this._authorize(invocation))
            return;
        maskCalls += (x === 1 && y === 2 && w === 3 && h === 4 && dim === true) ? 1 : 0;
        invocation.return_value(null);
    }
}

const impl = Gio.DBusExportedObject.wrapJSObject(XML, new Bridge());
impl.export(conn, PATH);
Gio.bus_own_name_on_connection(conn, BUS, Gio.BusNameOwnerFlags.NONE, null, null);

const loop = GLib.MainLoop.new(null, false);
let failures = 0;
function check(name, cond, extra = '') {
    print(`${cond ? 'ok  ' : 'FAIL'} ${name}${cond ? '' : ` ${extra}`}`);
    if (!cond)
        failures++;
}

function call(method, params, replyType) {
    return new Promise(resolve => {
        conn.call(BUS, PATH, IFACE, method, params,
            replyType ? new GLib.VariantType(replyType) : null,
            Gio.DBusCallFlags.NONE, 2000, null, (c, res) => {
                try {
                    resolve({ok: true, value: c.call_finish(res)});
                } catch (e) {
                    resolve({ok: false, error: e});
                }
            });
    });
}

(async () => {
    let r = await call('Ping', null, '(s)');
    check('Ping works for any caller', r.ok && r.value.deepUnpack()[0] === '1.0.0', r.error);

    r = await call('ListWindows', new GLib.Variant('(b)', [true]), '(s)');
    check('ListWindows returns its typed reply when allowed',
        r.ok && JSON.parse(r.value.deepUnpack()[0]).offscreen === true, r.error);

    r = await call('GetPointer', null, '(iiu)');
    check('GetPointer returns (iiu) when allowed', r.ok && r.value.deepUnpack().join() === '7,9,16', r.error);

    r = await call('ShowRecordingMask', new GLib.Variant('(iiiib)', [1, 2, 3, 4, true]), null);
    check('void method returns and receives all arguments', r.ok && maskCalls === 1, r.error);

    allowList = [];
    r = await call('ListWindows', new GLib.Variant('(b)', [false]), '(s)');
    check('ListWindows is denied for other callers',
        !r.ok && String(r.error).includes('AccessDenied'), r.ok ? 'was allowed' : r.error);
    r = await call('GetPointer', null, '(iiu)');
    check('GetPointer is denied for other callers', !r.ok && String(r.error).includes('AccessDenied'));
    r = await call('ShowRecordingMask', new GLib.Variant('(iiiib)', [1, 2, 3, 4, true]), null);
    check('void methods are denied and have no effect', !r.ok && maskCalls === 1);
    r = await call('Ping', null, '(s)');
    check('Ping stays open to everyone', r.ok);

    print(failures === 0 ? '\nALL PASSED' : `\n${failures} FAILED`);
    loop.quit();
})();
loop.run();
System.exit(failures === 0 ? 0 : 1);
