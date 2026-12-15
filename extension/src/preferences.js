// SPDX-License-Identifier: GPL-3.0-or-later

export const PreferenceKey = Object.freeze({
    SHOW_INDICATOR_DURING_OBSERVER_FAILURE:
        'show-indicator-during-observer-failure',
});

export function readPreferences(settings) {
    return {
        showIndicatorDuringObserverFailure: settings.get_boolean(
            PreferenceKey.SHOW_INDICATOR_DURING_OBSERVER_FAILURE),
    };
}

export function applyPreferencesToViewState(state, preferences = {}) {
    const monitoringUnavailable = state.status === 'observer-unavailable' ||
        state.status === 'service-unavailable';
    if (monitoringUnavailable && preferences.showIndicatorDuringObserverFailure === false)
        return {...state, panelIconVisible: false};

    return state;
}
