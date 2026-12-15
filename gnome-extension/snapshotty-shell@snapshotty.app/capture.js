// SPDX-License-Identifier: BSD-3-Clause
//
// Geometry for capturing a single window. Kept free of Shell imports so it can be tested with
// plain gjs (gnome-extension/tests/capture_test.js).

/**
 * Where to clip a window actor's picture so it shows the window itself.
 *
 * @param {{x: number, y: number, width: number, height: number}} frame - the visible window frame
 *   in stage coordinates (`Meta.Window.get_frame_rect()`).
 * @param {[number, number]} actorPosition - the window actor's top-left in stage coordinates. The
 *   actor also covers the client-side shadow, so it starts above and left of the frame.
 * @param {boolean} includeShadow - keep the shadow around the window.
 * @returns {null|{x: number, y: number, width: number, height: number}} `null` paints everything the
 *   actor covers (frame and shadow); otherwise a rectangle relative to the actor.
 */
export function windowClip(frame, actorPosition, includeShadow) {
    if (includeShadow)
        return null;
    return {
        x: Math.max(0, Math.round(frame.x - actorPosition[0])),
        y: Math.max(0, Math.round(frame.y - actorPosition[1])),
        width: Math.max(1, Math.round(frame.width)),
        height: Math.max(1, Math.round(frame.height)),
    };
}
