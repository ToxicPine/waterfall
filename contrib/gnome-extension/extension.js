import Cairo from 'cairo';
import Gio from 'gi://Gio';
import Meta from 'gi://Meta';
import Shell from 'gi://Shell';
import St from 'gi://St';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';

const APP_ID = 'io.github.ToxicPine.Waterfall';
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
        if (win?.get_gtk_application_id() !== APP_ID)
            return;
        const title = win.get_title();
        const editorTitle = this._actions?.get_action_state('editor-title')?.deepUnpack() ?? 'Waterfall Command';
        if (title !== editorTitle && title !== 'Waterfall')
            return;
        win.make_above();
        if (title !== editorTitle)
            return;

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

    _unbind() {
        for (const id of this._bindings.keys()) {
            Main.wm.allowKeybinding(Meta.external_binding_name_for_action(id), Shell.ActionMode.NONE);
            global.display.ungrab_accelerator(id);
        }
        this._bindings.clear();
    }

    _release() {
        this._unbind();
        for (const id of this._signals ?? [])
            this._actions.disconnect(id);
        this._signals = [];
        this._actions = null;
    }

    _bind(action, key) {
        const id = global.display.grab_accelerator(key, Meta.KeyBindingFlags.NONE);
        if (!id) {
            console.warn('Waterfall shortcut unavailable: ' + key);
            return;
        }
        Main.wm.allowKeybinding(Meta.external_binding_name_for_action(id), Shell.ActionMode.NORMAL);
        this._bindings.set(id, action);
    }

    _watchApp() {
        this._bindings = new Map();
        this._areas = global.display.connect('workareas-changed', () => this._placeEditor());
        this._mappedId = global.window_manager.connect('map', (_wm, actor) =>
            this._mapped(actor.meta_window));
        this._pressed = global.display.connect('accelerator-activated', (_display, id) => {
            const action = this._bindings.get(id);
            if (action && this._actions?.has_action(action))
                this._actions.activate_action(action, null);
        });
        this._watch = Gio.bus_watch_name(Gio.BusType.SESSION, APP_ID, Gio.BusNameWatcherFlags.NONE,
            (bus, _name, owner) => {
                this._release();
                this._actions = Gio.DBusActionGroup.get(bus, owner, '/' + APP_ID.replaceAll('.', '/'));
                const setup = () => {
                    this._unbind();
                    if (!this._actions.has_action('settings') || !this._actions.get_action_enabled('settings'))
                        return;
                    // Denied desktop access disables connecting and submitting.
                    // Keep Show and Settings reachable so the user can retry.
                    for (const [action, key] of Object.entries(SHORTCUTS)) {
                        if (this._actions.has_action(action) && this._actions.get_action_enabled(action))
                            this._bind(action, key);
                    }
                    if (!this._actions.has_action('command-key') || !this._actions.has_action('command') ||
                        !this._actions.get_action_enabled('command'))
                        return;
                    const key = this._actions.get_action_state('command-key')?.deepUnpack();
                    if (['<Super><Shift>k', '<Super><Shift>Return', '<Control><Alt>k'].includes(key))
                        this._bind('command', key);
                };
                this._signals = [
                    this._actions.connect('action-added', setup),
                    this._actions.connect('action-enabled-changed', setup),
                    this._actions.connect('action-state-changed::command-key', setup),
                    this._actions.connect('action-state-changed::corner', () => this._placeEditor()),
                ];
                this._actions.list_actions();
                setup();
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
        this._forgetEditor();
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
