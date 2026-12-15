// SPDX-License-Identifier: BSD-3-Clause
//
// Caller and path checks for the ShellBridge D-Bus interface.
//
// The bridge can take screenshots, list windows and draw over the desktop, so it must only answer
// the Snapshotty app, not any other process on the session bus.
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';

/** Executable names that may use the bridge. */
export const ALLOWED_EXECUTABLES = ['snapshotty-app'];

/** Base name of an executable path as the kernel reports it (strips " (deleted)" after updates). */
export function executableName(path) {
    return GLib.path_get_basename(String(path).replace(/ \(deleted\)$/, ''));
}

export function isAllowedExecutable(path, allowed = ALLOWED_EXECUTABLES) {
    return !!path && allowed.includes(executableName(path));
}

/**
 * True when the bus connection `sender` belongs to an allowed executable. The process ID comes from
 * the bus daemon itself, so it cannot be spoofed by the caller, and the executable from
 * /proc/<pid>/exe. Unique bus names are never reused, so the answer may be cached per sender.
 */
export function senderIsAllowed(connection, sender, allowed = ALLOWED_EXECUTABLES) {
    if (!sender)
        return false;
    try {
        const reply = connection.call_sync(
            'org.freedesktop.DBus',
            '/org/freedesktop/DBus',
            'org.freedesktop.DBus',
            'GetConnectionUnixProcessID',
            new GLib.Variant('(s)', [sender]),
            new GLib.VariantType('(u)'),
            Gio.DBusCallFlags.NONE,
            1000,
            null
        );
        const [pid] = reply.deepUnpack();
        const info = Gio.File.new_for_path(`/proc/${pid}/exe`)
            .query_info('standard::symlink-target', Gio.FileQueryInfoFlags.NOFOLLOW_SYMLINKS, null);
        // Unreadable for processes we may not inspect: treat as not allowed, without log noise.
        if (!info.has_attribute('standard::symlink-target'))
            return false;
        return isAllowedExecutable(info.get_symlink_target(), allowed);
    } catch (_e) {
        return false;
    }
}

/** Screenshot targets must be absolute `.png` paths without `..` segments or control characters. */
export function isSafeCapturePath(path) {
    if (typeof path !== 'string' || path.length === 0 || path.length > 4096)
        return false;
    // eslint-disable-next-line no-control-regex
    if (/[\u0000-\u001f]/.test(path))
        return false;
    if (!GLib.path_is_absolute(path))
        return false;
    if (path.split('/').includes('..'))
        return false;
    return path.toLowerCase().endsWith('.png');
}
