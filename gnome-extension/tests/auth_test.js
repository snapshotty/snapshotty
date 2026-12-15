// SPDX-License-Identifier: BSD-3-Clause
//
// Run with:  gjs -m gnome-extension/tests/auth_test.js
// Uses the real session bus (read-only calls) to check caller identification.
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import System from 'system';
import {
    ALLOWED_EXECUTABLES,
    executableName,
    isAllowedExecutable,
    isSafeCapturePath,
    senderIsAllowed,
} from '../snapshotty-shell@snapshotty.app/auth.js';

let failures = 0;
function check(name, cond) {
    if (cond) {
        print(`ok   ${name}`);
    } else {
        print(`FAIL ${name}`);
        failures++;
    }
}

// Executable allow-list.
check('allows snapshotty-app', isAllowedExecutable('/usr/bin/snapshotty-app'));
check('allows a dev build path', isAllowedExecutable('/home/u/Projects/Snapshotty/target/debug/snapshotty-app'));
check('allows after an in-place update', isAllowedExecutable('/usr/bin/snapshotty-app (deleted)'));
check('allows AppImage mount', isAllowedExecutable('/tmp/.mount_abc123/usr/bin/snapshotty-app'));
check('rejects the CLI', !isAllowedExecutable('/usr/bin/snapshotty'));
check('rejects gdbus', !isAllowedExecutable('/usr/bin/gdbus'));
check('rejects a lookalike', !isAllowedExecutable('/usr/bin/snapshotty-app-evil'));
check('rejects a suffix trick', !isAllowedExecutable('/tmp/evil/snapshotty-app/payload'));
check('rejects empty', !isAllowedExecutable(''));
check('executableName strips deleted marker', executableName('/a/b/snapshotty-app (deleted)') === 'snapshotty-app');
check('allow-list is only the app', ALLOWED_EXECUTABLES.length === 1 && ALLOWED_EXECUTABLES[0] === 'snapshotty-app');

// Capture path validation.
check('accepts a staging png', isSafeCapturePath('/home/u/.local/share/snapshotty/Staging/a.png'));
check('accepts uppercase extension', isSafeCapturePath('/tmp/a.PNG'));
check('rejects relative', !isSafeCapturePath('a.png'));
check('rejects non-png', !isSafeCapturePath('/home/u/.bashrc'));
check('rejects dot-dot', !isSafeCapturePath('/tmp/../etc/x.png'));
check('rejects control characters', !isSafeCapturePath('/tmp/a\n.png'));
check('rejects empty and non-strings', !isSafeCapturePath('') && !isSafeCapturePath(null) && !isSafeCapturePath(42));
check('rejects absurd length', !isSafeCapturePath(`/tmp/${'a'.repeat(5000)}.png`));

// Caller identification against the real bus: this very process is gjs.
const conn = Gio.DBus.session;
const me = conn.get_unique_name();
check('this gjs process is not allowed by default', !senderIsAllowed(conn, me));
const myExe = executableName(Gio.File.new_for_path('/proc/self/exe')
    .query_info('standard::symlink-target', Gio.FileQueryInfoFlags.NOFOLLOW_SYMLINKS, null)
    .get_symlink_target());
check('is allowed when its own executable is on the list', senderIsAllowed(conn, me, [myExe]));
check('unknown bus names are rejected', !senderIsAllowed(conn, ':1.999999', [myExe]));
check('empty sender is rejected', !senderIsAllowed(conn, '', [myExe]));
check('a service that is not a unique name is rejected', !senderIsAllowed(conn, 'not a name', [myExe]));

print(failures === 0 ? '\nALL PASSED' : `\n${failures} FAILED`);
System.exit(failures === 0 ? 0 : 1);
