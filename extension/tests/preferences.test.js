// SPDX-License-Identifier: GPL-3.0-or-later

import {
    PreferenceKey,
    applyPreferencesToViewState,
    readPreferences,
} from '../src/preferences.js';
import {createViewState} from '../src/sessionModel.js';

function assert(condition, message) {
    if (!condition)
        throw new Error(message);
}

function assertEqual(actual, expected, message) {
    if (actual !== expected)
        throw new Error(`${message}: expected ${expected}, got ${actual}`);
}

const observerFailure = createViewState({
    serviceAvailable: true,
    observerAvailable: false,
    sessions: [],
});

const defaults = applyPreferencesToViewState(observerFailure);
assert(defaults.panelIconVisible, 'failure indicator defaults to visible');
assertEqual(defaults.panelIconName, 'dialog-warning-symbolic',
    'default failure icon is a warning');

const warningsOff = {showIndicatorDuringObserverFailure: false};
const hiddenFailure = applyPreferencesToViewState(observerFailure, warningsOff);
assert(!hiddenFailure.panelIconVisible, 'turning warnings off hides the failure icon');
assertEqual(hiddenFailure.tooltip, observerFailure.tooltip,
    'turning warnings off preserves the monitoring status');

const serviceFailure = createViewState({serviceAvailable: false});
assert(!applyPreferencesToViewState(serviceFailure, warningsOff).panelIconVisible,
    'turning warnings off also hides the missing-service icon');

const active = createViewState({
    observerAvailable: true,
    sessions: [{
        sessionId: 'camera',
        applicationName: 'Camera',
        cameraName: 'Integrated Camera',
    }],
});
assert(active.panelIconVisible, 'camera use shows the icon');
assert(applyPreferencesToViewState(active, warningsOff) === active,
    'turning warnings off leaves the camera icon visible');

const loaded = readPreferences({
    get_boolean(key) {
        assertEqual(key, PreferenceKey.SHOW_INDICATOR_DURING_OBSERVER_FAILURE,
            'the existing warning visibility setting is reused');
        return false;
    },
});
assertEqual(loaded.showIndicatorDuringObserverFailure, false,
    'the saved warning preference is read');

print('Preference-to-view-model tests passed.');
