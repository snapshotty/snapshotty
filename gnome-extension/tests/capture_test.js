// SPDX-License-Identifier: BSD-3-Clause
//
// Run with:  gjs -m gnome-extension/tests/capture_test.js
import System from 'system';
import {windowClip} from '../snapshotty-shell@snapshotty.app/capture.js';

let failures = 0;
function check(name, cond) {
    if (cond) {
        print(`ok   ${name}`);
    } else {
        print(`FAIL ${name}`);
        failures++;
    }
}
const same = (a, b) => JSON.stringify(a) === JSON.stringify(b);

const frame = {x: 300, y: 200, width: 800, height: 600};

check('with the shadow the whole actor is painted', windowClip(frame, [276, 176], true) === null);
check(
    'without the shadow the clip is the frame, relative to the actor',
    same(windowClip(frame, [276, 176], false), {x: 24, y: 24, width: 800, height: 600}),
);
check(
    'a window without a shadow has its frame at the actor origin',
    same(windowClip(frame, [300, 200], false), {x: 0, y: 0, width: 800, height: 600}),
);
check(
    'an actor that starts after the frame never gives a negative offset',
    same(windowClip(frame, [310, 205], false), {x: 0, y: 0, width: 800, height: 600}),
);
check(
    'fractional frames are rounded and empty ones keep one pixel',
    same(windowClip({x: 10.4, y: 10.6, width: 0, height: 99.5}, [0, 0], false), {x: 10, y: 11, width: 1, height: 100}),
);

if (failures > 0) {
    print(`${failures} check(s) failed`);
    System.exit(1);
}
print('ALL PASSED');
