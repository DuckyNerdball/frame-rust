// Still copies of the wallpaper on the backgrounds the shell paints itself.
//
// The overview shows the frame that was on the desktop when it opened. A live copy would repaint the
// overview with every frame of the wallpaper, which costs more than the desktop itself. The still is
// a copy of the window's texture on the GPU, one per monitor, shared by all previews of that monitor.
// The window's own texture cannot be shared instead: the worker keeps drawing while the overview is
// open, and every repaint would show a part of a newer frame.
//
// The buffer of the copy stays for as long as the monitor has a wallpaper (about 11 MB for 1920x1080).
// A new one for every opening, as `Meta.WindowActor.paint_to_content()` makes, takes several
// milliseconds each time, and JavaScript holds the old ones until its next garbage collection.
//
// Every shell background is a `Meta.BackgroundActor` made by
// `BackgroundManager._createBackgroundActor()`, also when the shell replaces one (new picture, dark
// style, monitor change). That method is the only hook. A mirror is a child of the actor it covers,
// so it is sized, faded and destroyed with it.
//
// Which backgrounds get a mirror is a positive list (`previewOf`). The desktop has the real window,
// the workspace switch clones DESKTOP windows itself, and the lock screen must stay stock.

import Clutter from 'gi://Clutter';
import Cogl from 'gi://Cogl';
import GLib from 'gi://GLib';
import Meta from 'gi://Meta';
import Shell from 'gi://Shell';
import St from 'gi://St';

import * as Background from 'resource:///org/gnome/shell/ui/background.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';

import {WallpaperStill} from './stillPainter.js';

// A wallpaper that starts while the overview is open may begin empty or black (a page that loads, a
// fade-in): its still is taken again this long after its first frame. Up to the last one the window
// is kept drawing, see `_keepDrawing`.
const FRESH_MS = [1000, 3000, 6000];

// The overview workspace preview an actor belongs to, or `null`.
function previewOf(actor) {
    for (let a = actor; a; a = a.get_parent()) {
        if (a instanceof Shell.WorkspaceBackground)
            return a;
    }
    return null;
}

// A picture of a window that can be taken again and again into the same GPU buffer.
class StillBuffer {
    constructor(width, height) {
        const backend = global.stage.context?.get_backend?.() ?? Clutter.get_default_backend();
        const context = backend.get_cogl_context();
        this.width = width;
        this.height = height;
        this.texture = Cogl.Texture2D.new_with_size(context, width, height);
        this._framebuffer = Cogl.Offscreen.new_with_texture(this.texture);
        this._framebuffer.allocate();
        this._framebuffer.orthographic(0, 0, width, height, 0, 1);
        this._pipeline = Cogl.Pipeline.new(context);
        this._pipeline.set_blend('RGBA = ADD(SRC_COLOR, 0)'); // replace the old picture
        this._pipeline.set_layer_filters(0, Cogl.PipelineFilter.NEAREST, Cogl.PipelineFilter.NEAREST);
    }

    take(plane) {
        this._pipeline.set_layer_texture(0, plane);
        this._framebuffer.draw_textured_rectangle(this._pipeline,
            0, 0, this.width, this.height, 0, 0, 1, 1);
        // The worker may draw into the source again as soon as it has shown its next frame.
        this._framebuffer.flush();
        this._pipeline.set_layer_null_texture(0);
    }
}

// The texture with a window's current frame, or `null` if it has none or not in one RGB plane (every
// worker window has). It is there whether or not the window is hidden, mapped or allocated.
function frameOf(source) {
    const texture = source.get_texture()?.get_texture();
    return texture?.is_simple() ? texture.get_plane(0) : null;
}

export class WallpaperMirrors {
    // `sourceFor(monitorIndex)` returns the wallpaper's window actor on that monitor or `null`.
    constructor(injections, sourceFor) {
        this._sourceFor = sourceFor;
        this._mirrors = new Map(); // Meta.BackgroundActor -> {actor, monitor, painter, failed, destroyId}
        // Monitor index -> {source, window, opaque, texture}, only while the monitor has previews.
        this._stills = new Map();
        this._buffers = new Map(); // monitor index -> StillBuffer, while the monitor has a wallpaper
        this._waiting = new Map(); // monitor index -> {texture, id}: a window without a frame yet
        this._freshSources = new Set();
        this._drawing = []; // clones that keep new windows drawing
        this._warned = false;
        const prototype = Background.BackgroundManager?.prototype;
        if (typeof prototype?._createBackgroundActor !== 'function' || !Shell.WorkspaceBackground) {
            console.warn('frame-rust: unknown shell backgrounds, the overview keeps the stock one');
            return;
        }
        const mirrors = this;
        injections.overrideMethod(prototype, '_createBackgroundActor', original => function (...args) {
            const actor = original.apply(this, args);
            mirrors._attach(actor);
            return actor;
        });
        // The overview may be open already.
        this._scan(Main.layoutManager.overviewGroup);
    }

    // Idempotent: call after every change of the wallpaper windows or the monitors.
    sync() {
        for (const index of this._buffers.keys()) {
            if (!this._sourceFor(index))
                this._buffers.delete(index);
        }
        const before = new Map(this._stills);
        this._updateAll();
        if ([...this._stills].some(([index, still]) => still !== before.get(index)))
            this._refreshLater();
    }

    destroy() {
        this._cancelRefresh();
        this._stopWaiting();
        for (const [actor, mirror] of [...this._mirrors]) {
            actor.disconnect(mirror.destroyId);
            mirror.painter.setStill(null);
            mirror.painter.destroy();
            darken(actor.content, false);
        }
        this._mirrors.clear();
        this._stills.clear();
        this._buffers.clear();
    }

    _scan(actor) {
        if (actor instanceof Meta.BackgroundActor)
            this._attach(actor);
        else
            actor.get_children().forEach(child => this._scan(child));
    }

    _attach(actor) {
        try {
            const preview = previewOf(actor);
            if (!preview || this._mirrors.has(actor))
                return;
            const mirror = this._create(actor, preview.monitor_index);
            mirror.destroyId = actor.connect('destroy', () => this._detach(actor));
            this._mirrors.set(actor, mirror);
            this._update(mirror);
        } catch (e) {
            this._warn(e);
        }
    }

    // Once per session of the extension: a fault would repeat for every preview at every opening.
    _warn(e) {
        if (!this._warned)
            console.warn(`frame-rust: overview wallpaper failed: ${e.message}`);
        this._warned = true;
    }

    // The shell destroys all previews when the overview closes; the stills go with them.
    _detach(actor) {
        const {monitor, painter} = this._mirrors.get(actor);
        painter.setStill(null);
        this._mirrors.delete(actor);
        if (![...this._mirrors.values()].some(mirror => mirror.monitor === monitor))
            this._stills.delete(monitor);
        if (this._mirrors.size === 0) {
            this._cancelRefresh();
            this._stopWaiting();
        }
    }

    // Runs in signal handlers of the windows, which a failed copy must not break.
    _updateAll() {
        for (const mirror of this._mirrors.values()) {
            try {
                this._update(mirror);
            } catch (e) {
                this._warn(e);
                mirror.painter.setStill(null); // rather the stock background than an old picture
                darken(mirror.actor.content, false);
            }
        }
    }

    _update({actor, monitor, painter, failed}) {
        // The shell is about to replace the previews of a monitor that has gone. Until then Mutter
        // must not set up their background again: it has no picture for that monitor any more.
        if (monitor >= global.display.get_n_monitors())
            return;
        const still = failed ? null : this._stillFor(monitor);
        painter.setStill(still?.texture ?? null, still?.window);
        darken(actor.content, still !== null && covers(still, shapeOf(actor, monitor)));
    }

    // The still of a monitor, taken when its first preview appears or its wallpaper window changes.
    _stillFor(index) {
        const source = this._sourceFor(index);
        const monitor = Main.layoutManager.monitors[index];
        if (!source || !monitor) {
            this._stills.delete(index);
            return null;
        }
        const {x, y, width, height} = source.meta_window.get_buffer_rect();
        const window = [x - monitor.x, y - monitor.y, width, height];
        const known = this._stills.get(index);
        if (known?.source === source && `${known.window}` === `${window}`)
            return known;
        this._stills.delete(index);
        const frame = frameOf(source);
        if (!frame) {
            this._waitForFrame(index, source.get_texture());
            return null;
        }
        const still = {
            source, window,
            opaque: frame.get_components() === Cogl.TextureComponents.RGB,
            texture: this._copy(index, frame),
        };
        this._stills.set(index, still);
        return still;
    }

    _copy(index, frame) {
        const [width, height] = [frame.get_width(), frame.get_height()];
        let buffer = this._buffers.get(index);
        if (buffer?.width !== width || buffer.height !== height) {
            buffer = new StillBuffer(width, height);
            this._buffers.set(index, buffer);
        }
        buffer.take(frame);
        return buffer.texture;
    }

    // The size of a window's texture changes with its first frame.
    _waitForFrame(index, texture) {
        if (!texture || this._waiting.get(index)?.texture === texture)
            return;
        this._stopWaiting(index);
        const id = texture.connect('size-changed', () => {
            this._stopWaiting(index);
            this.sync();
        });
        this._waiting.set(index, {texture, id});
    }

    _stopWaiting(index = null) {
        for (const [key, {texture, id}] of [...this._waiting]) {
            if (index === null || key === index) {
                texture.disconnect(id);
                this._waiting.delete(key);
            }
        }
    }

    _refreshLater() {
        this._cancelRefresh();
        this._keepDrawing();
        for (const delay of FRESH_MS) {
            const id = GLib.timeout_add(GLib.PRIORITY_DEFAULT, delay, () => {
                this._freshSources.delete(id);
                this._stills.clear();
                this._updateAll();
                if (this._freshSources.size === 0)
                    this._cancelRefresh();
                return GLib.SOURCE_REMOVE;
            });
            this._freshSources.add(id);
        }
    }

    // Mutter tells a window to draw its next frame only while it is visible somewhere. Behind the open
    // overview it is not, and a web page would stop after its first, empty frame. A clone in the
    // overview counts as visible, even a transparent one.
    _keepDrawing() {
        for (const {source} of this._stills.values()) {
            const clone = new Clutter.Clone({source, width: 1, height: 1, opacity: 0});
            Main.layoutManager.overviewGroup.insert_child_at_index(clone, 0);
            this._drawing.push(clone);
        }
    }

    _cancelRefresh() {
        for (const id of this._freshSources)
            GLib.source_remove(id);
        this._freshSources.clear();
        this._drawing.forEach(clone => clone.destroy());
        this._drawing = [];
    }

    _create(actor, monitor) {
        const painter = new WallpaperStill(() => shapeOf(actor, monitor), e => {
            this._warn(e);
            // The background may be gone by now.
            const mirror = this._mirrors.get(actor);
            if (mirror) {
                mirror.failed = true;
                this._update(mirror);
            }
        });
        actor.layout_manager = new Clutter.BinLayout();
        actor.add_child(painter);
        return {actor, monitor, painter, failed: false};
    }
}

// Whether nothing of the stock background can be seen under the still, apart from the soft edge.
function covers({window: [x, y, width, height], opaque}, shape) {
    if (!shape || !opaque)
        return false;
    const [left, top, right, bottom] = shape.visible;
    return x <= left && y <= top && x + width >= right && y + height >= bottom;
}

// The soft edge of the mirror lies on the soft edge of the stock background, whose picture would
// shine through there as a thin line. While covered, the stock background is painted black.
function darken(content, on) {
    content.vignette = on;
    content.brightness = on ? 0 : 0.5;
}

// What `WallpaperStill` needs to know, in logical pixels relative to the monitor.
function shapeOf(actor, index) {
    const monitor = Main.layoutManager.monitors[index];
    if (!monitor)
        return null;
    const area = Main.layoutManager.getWorkAreaForMonitor(index);
    const left = area.x - monitor.x;
    const top = area.y - monitor.y;
    // Without scaled stage views (physical layout) the units are pixels already.
    const physical = St.ThemeContext.get_for_stage(global.stage).scale_factor > 1;
    return {
        monitor,
        radius: actor.content.rounded_clip_radius,
        scale: physical ? 1 : global.display.get_monitor_scale(index),
        visible: [left, top, left + area.width, top + area.height],
    };
}
