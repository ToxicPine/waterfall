import Cairo from 'cairo';
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import Meta from 'gi://Meta';
import Shell from 'gi://Shell';
import St from 'gi://St';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';

const APP_ID = 'io.github.ToxicPine.Waterfall';
const APP_PATH = '/' + APP_ID.replaceAll('.', '/');
const SHORTCUTS = {
    toggle: '<Super><Shift>g',
    mute: '<Super><Shift>m',
    settings: '<Super><Shift>comma',
    show: '<Super><Shift>f',
    stop: '<Super><Shift>x',
};

const DBUS_PATH = '/io/github/ToxicPine/Waterfall/Overlay';
const DBUS_IFACE = `
<node>
  <interface name="io.github.ToxicPine.Waterfall.Overlay">
    <method name="Version">
      <arg type="u" direction="out" name="version"/>
    </method>
    <method name="SetMonitor">
      <arg type="i" direction="in" name="x"/>
      <arg type="i" direction="in" name="y"/>
      <arg type="i" direction="in" name="width"/>
      <arg type="i" direction="in" name="height"/>
    </method>
    <method name="SetPng">
      <arg type="s" direction="in" name="path"/>
    </method>
    <method name="Clear"/>
  </interface>
</node>`;

export default class WaterfallOverlayExtension extends Extension {
    // Mutter owns toplevel placement on Wayland. Limit this to our GTK app,
    // leaving Settings, dialogs and every other application alone.
    _mapped(win) {
        if (!this._windows || win?.get_gtk_unique_bus_name() !== this._owner)
            return;
        const path = win.get_gtk_window_object_path();
        const [controls, editor] = this._windows;
        if (path !== controls && path !== editor)
            return;
        win.make_above();
        if (path === controls) {
            this._followWorkspace(win);
            // Position once on map. Leave the user free to drag the controls.
            const monitor = global.display.get_current_monitor();
            if (Main.layoutManager.monitors[monitor]) {
                const area = Main.layoutManager.getWorkAreaForMonitor(monitor);
                const rect = win.get_frame_rect();
                const offset = Math.max(0, Math.floor((area.width - rect.width) / 2));
                win.move_frame(true, area.x + offset, area.y + 16);
            }
            return;
        }

        // Choose the monitor once per opening. Typing can resize the frame
        // after it maps, even when the pointer is now on another display.
        this._forgetEditor();
        this._editor = win;
        this._monitor = global.display.get_current_monitor();
        this._size = win.connect('size-changed', () => this._placeEditor());
        this._unmanaged = win.connect('unmanaged', () => this._forgetEditor());
        this._placeEditor();
        Main.activateWindow(win);
    }

    _followWorkspace(win) {
        this._forgetControls();
        const manager = global.workspace_manager;
        const follow = () => {
            const active = manager.get_active_workspace();
            if (!win.located_on_workspace(active))
                win.change_workspace(active);
        };
        // Overview can move just the window. Let Mutter finish any accompanying
        // workspace switch before deciding whether the controls need to move back.
        const moved = () => {
            if (this._controls.later || win.located_on_workspace(manager.get_active_workspace()))
                return;
            const laters = global.compositor.get_laters();
            this._controls.later = laters.add(Meta.LaterType.BEFORE_REDRAW, () => {
                this._controls.later = 0;
                follow();
                return GLib.SOURCE_REMOVE;
            });
        };
        // Mutter chooses the destination's focus before workspace-switched.
        // Moving earlier can give the controls focus instead of the user's app.
        this._controls = {
            win,
            later: 0,
            switched: manager.connect('workspace-switched', follow),
            moved: win.connect('workspace-changed', moved),
            unmanaged: win.connect('unmanaged', () => this._forgetControls()),
        };
        follow();
    }

    _forgetControls() {
        if (!this._controls)
            return;
        const {win, switched, moved, unmanaged, later} = this._controls;
        if (later)
            global.compositor.get_laters().remove(later);
        global.workspace_manager.disconnect(switched);
        win.disconnect(moved);
        win.disconnect(unmanaged);
        this._controls = null;
    }

    _forgetEditor() {
        if (this._editor) {
            this._editor.disconnect(this._size);
            this._editor.disconnect(this._unmanaged);
            this._editor = null;
        }
    }

    _placeEditor() {
        const win = this._editor;
        if (!win)
            return;
        if (!Main.layoutManager.monitors[this._monitor])
            this._monitor = Main.layoutManager.primaryIndex;
        if (this._monitor < 0)
            return;
        const area = Main.layoutManager.getWorkAreaForMonitor(this._monitor);
        const rect = win.get_frame_rect();
        const corner = this._actions?.get_action_state('corner')?.deepUnpack() ?? 'bottom-right';
        const x = area.x + Math.max(0, corner.endsWith('left') ? 16 : area.width - rect.width - 16);
        const y = area.y + Math.max(0, corner.startsWith('top') ? 16 : area.height - rect.height - 16);
        if (rect.x !== x || rect.y !== y)
            win.move_frame(true, x, y);
    }

    _syncWindows() {
        if (this._windows || !this._actions.has_action('window-ids'))
            return;
        const ids = this._actions.get_action_state('window-ids').deepUnpack();
        this._windows = ids.map(id => `${APP_PATH}/window/${id}`);
        // On extension startup the controls may be on another workspace.
        // Only adopt the command editor if it is already visible here.
        const [controls] = this._windows;
        for (const actor of global.get_window_actors()) {
            const win = actor.meta_window;
            if ((actor.visible && !win.minimized) || win.get_gtk_window_object_path() === controls)
                this._mapped(win);
        }
    }

    _syncShortcuts() {
        const enabled = name => this._actions?.has_action(name) &&
            this._actions.get_action_enabled(name);
        const wanted = new Map();
        if (enabled('settings')) {
            for (const [action, key] of Object.entries(SHORTCUTS)) {
                if (enabled(action))
                    wanted.set(action, key);
            }
            if (enabled('command') && this._actions.has_action('command-key')) {
                const key = this._actions.get_action_state('command-key')?.deepUnpack();
                if (['<Super><Shift>k', '<Super><Shift>Return', '<Control><Alt>k'].includes(key))
                    wanted.set('command', key);
            }
        }

        // A session transition changes several actions. Keep unchanged grabs.
        for (const [id, {action, key}] of this._bindings) {
            if (wanted.get(action) === key) {
                wanted.delete(action);
                continue;
            }
            Main.wm.allowKeybinding(Meta.external_binding_name_for_action(id), Shell.ActionMode.NONE);
            global.display.ungrab_accelerator(id);
            this._bindings.delete(id);
        }
        for (const [action, key] of wanted)
            this._bind(action, key);
    }

    _release() {
        this._forgetControls();
        this._forgetEditor();
        this._windows = null;
        this._owner = null;
        for (const id of this._signals ?? [])
            this._actions.disconnect(id);
        this._signals = [];
        this._actions = null;
        this._syncShortcuts();
    }

    _bind(action, key) {
        const id = global.display.grab_accelerator(key, Meta.KeyBindingFlags.NONE);
        if (!id) {
            console.warn('Waterfall shortcut unavailable: ' + key);
            return;
        }
        Main.wm.allowKeybinding(Meta.external_binding_name_for_action(id), Shell.ActionMode.NORMAL);
        this._bindings.set(id, {action, key});
    }

    _watchApp() {
        this._bindings = new Map();
        this._areas = global.display.connect('workareas-changed', () => this._placeEditor());
        this._mappedId = global.window_manager.connect('map', (_wm, actor) =>
            this._mapped(actor.meta_window));
        this._pressed = global.display.connect('accelerator-activated', (_display, id) => {
            const action = this._bindings.get(id)?.action;
            if (action && this._actions?.has_action(action))
                this._actions.activate_action(action, null);
        });
        this._watch = Gio.bus_watch_name(Gio.BusType.SESSION, APP_ID, Gio.BusNameWatcherFlags.NONE,
            (bus, _name, owner) => {
                this._release();
                this._owner = owner;
                this._actions = Gio.DBusActionGroup.get(bus, owner, APP_PATH);
                const shortcuts = () => this._syncShortcuts();
                this._signals = [
                    this._actions.connect('action-added::window-ids', () => this._syncWindows()),
                    this._actions.connect('action-added', shortcuts),
                    this._actions.connect('action-removed', shortcuts),
                    this._actions.connect('action-enabled-changed', shortcuts),
                    this._actions.connect('action-state-changed::command-key', shortcuts),
                    this._actions.connect('action-state-changed::corner', () => this._placeEditor()),
                ];
                this._actions.list_actions();
                this._syncWindows();
                this._syncShortcuts();
            }, () => this._release());
    }

    enable() {
        this._watchApp();
        this._surface = null;
        this._area = new St.DrawingArea({
            reactive: false,
            visible: false,
        });
        this._area.connect('repaint', area => {
            const cr = area.get_context();
            try {
                cr.setOperator(Cairo.Operator.CLEAR);
                cr.paint();
                if (this._surface) {
                    const [aw, ah] = area.get_surface_size();
                    const sw = this._surface.getWidth();
                    const sh = this._surface.getHeight();
                    if (sw > 0 && sh > 0 && aw > 0 && ah > 0) {
                        cr.setOperator(Cairo.Operator.OVER);
                        cr.scale(aw / sw, ah / sh);
                        cr.setSourceSurface(this._surface, 0, 0);
                        cr.paint();
                    }
                }
            } finally {
                cr.$dispose();
            }
        });
        this._applyPrimaryGeometry();
        Main.uiGroup.add_child(this._area);

        this._dbus = Gio.DBusExportedObject.wrapJSObject(DBUS_IFACE, this);
        this._dbus.export(Gio.DBus.session, DBUS_PATH);
    }

    disable() {
        global.display.disconnect(this._areas);
        Gio.bus_unwatch_name(this._watch);
        global.window_manager.disconnect(this._mappedId);
        global.display.disconnect(this._pressed);
        this._release();
        if (this._dbus) {
            this._dbus.flush();
            this._dbus.unexport();
            this._dbus = null;
        }
        this._surface = null;
        if (this._area) {
            Main.uiGroup.remove_child(this._area);
            this._area.destroy();
            this._area = null;
        }
    }

    _applyPrimaryGeometry() {
        const monitor = Main.layoutManager.primaryMonitor;
        if (monitor && this._area) {
            this._area.set_position(monitor.x, monitor.y);
            this._area.set_size(monitor.width, monitor.height);
        }
    }

    Version() {
        return 1;
    }

    SetMonitor(x, y, width, height) {
        if (!this._area)
            return;
        if (width > 0 && height > 0) {
            this._area.set_position(x, y);
            this._area.set_size(width, height);
        } else {
            this._applyPrimaryGeometry();
        }
    }

    SetPng(path) {
        if (!this._area)
            return;
        // GJS throws on load errors and does not expose cairo_surface_status().
        this._surface = Cairo.ImageSurface.createFromPNG(path);
        this._area.show();
        this._area.queue_repaint();
    }

    Clear() {
        this._surface = null;
        if (this._area) {
            this._area.hide();
            this._area.queue_repaint();
        }
    }
}
