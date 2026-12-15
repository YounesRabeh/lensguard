// SPDX-License-Identifier: GPL-3.0-or-later

import Adw from 'gi://Adw';
import Gio from 'gi://Gio';

import {ExtensionPreferences} from
    'resource:///org/gnome/Shell/Extensions/js/extensions/prefs.js';

import {PreferenceKey} from './src/preferences.js';

export default class LensGuardPreferences extends ExtensionPreferences {
    fillPreferencesWindow(window) {
        const page = new Adw.PreferencesPage({
            title: 'Monitoring',
            icon_name: 'camera-web-symbolic',
        });
        const group = new Adw.PreferencesGroup({title: 'Top-bar icon'});
        const warningRow = new Adw.SwitchRow({
            title: 'Show a warning when monitoring is unavailable',
            subtitle: 'The camera icon always appears when LensGuard detects camera use.',
        });

        group.add(warningRow);
        page.add(group);
        window.add(page);

        window._settings = this.getSettings();
        window._settings.bind(
            PreferenceKey.SHOW_INDICATOR_DURING_OBSERVER_FAILURE,
            warningRow, 'active', Gio.SettingsBindFlags.DEFAULT);
    }
}
