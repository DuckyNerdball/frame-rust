// Paints a still picture of the wallpaper into a workspace preview of the overview, with the corners
// of the stock background.
//
// The still is drawn with a `Cogl.Pipeline` of our own in one pass, without an offscreen buffer.
// Nothing runs while the overview stands still; `vfunc_paint_node` runs only when the shell repaints
// the preview. All API used here is the same in GNOME 46 to 51. `Shell.GLSLEffect` is not: GNOME 51
// removed it.

import Clutter from 'gi://Clutter';
import Cogl from 'gi://Cogl';
import GLib from 'gi://GLib';
import GObject from 'gi://GObject';
import Shell from 'gi://Shell';

// The coverage is computed in physical pixels of the monitor at full size, the unit in which the
// shell gives the radius and the visible part of its own workspace background, so both have the same
// outline and the same soft edge at every zoom.
const DECLARATIONS = `
uniform vec4 frame_window;  // position and size of the window on the monitor
uniform vec4 frame_visible; // left, top, right, bottom of the visible part
uniform float frame_radius;
float frame_coverage(vec2 at) {
    vec2 centre = clamp(at, frame_visible.xy + frame_radius, frame_visible.zw - frame_radius);
    vec2 offset = at - centre;
    // Only the corner squares are rounded. The straight edges are cut by the clip of the parent.
    // Below half a pixel there is no corner, and the soft edge would make the picture translucent.
    if (frame_radius < 0.5 || offset.x == 0.0 || offset.y == 0.0)
        return 1.0;
    return clamp(frame_radius + 0.5 - length(offset), 0.0, 1.0);
}`;
const CODE =
    'cogl_color_out *= frame_coverage(frame_window.xy + cogl_tex_coord0_in.xy * frame_window.zw);';

let template = null; // one Cogl pipeline whose copies share the compiled shader

function newPipeline() {
    if (!template) {
        const backend = global.stage.context?.get_backend?.() ?? Clutter.get_default_backend();
        const pipeline = Cogl.Pipeline.new(backend.get_cogl_context());
        const hook = (Cogl.SnippetHook ?? Shell.SnippetHook).FRAGMENT; // in Shell up to GNOME 47
        pipeline.add_snippet(Cogl.Snippet.new(hook, DECLARATIONS, CODE));
        // Like the stock background.
        pipeline.set_layer_filters(0, Cogl.PipelineFilter.LINEAR_MIPMAP_NEAREST, Cogl.PipelineFilter.LINEAR);
        pipeline.set_layer_wrap_mode(0, Cogl.PipelineWrapMode.CLAMP_TO_EDGE);
        template = pipeline;
    }
    return template.copy();
}

export const WallpaperStill = GObject.registerClass(
class FrameRustWallpaperStill extends Clutter.Actor {
    // `shape()` returns {monitor, visible, radius, scale} or `null`: the size of the monitor, the
    // visible [left, top, right, bottom] on it and the corner radius, all in logical pixels, and the
    // physical pixels per logical one. `onError(e)` is called at most once, outside of painting.
    constructor(shape, onError) {
        super({x_expand: true, y_expand: true, visible: false});
        this._shape = shape;
        this._onError = onError;
        this._window = null;
        this._pipeline = newPipeline();
        this._locations = ['frame_window', 'frame_visible', 'frame_radius']
            .map(name => this._pipeline.get_uniform_location(name));
    }

    // `texture` is a `Cogl.Texture` or `null`, `window` its [x, y, width, height] on the monitor.
    setStill(texture, window) {
        this._window = texture ? window : null;
        if (texture) {
            // Mutter turns this off for its window copies; without it the app grid shows jagged edges.
            if (texture.set_auto_mipmap)
                texture.set_auto_mipmap(true);
            else // the name on GNOME 46
                Cogl.Primitive.texture_set_auto_mipmap?.(texture, true);
            this._pipeline.set_layer_texture(0, texture);
        } else {
            this._pipeline.set_layer_null_texture(0); // or it holds the texture until it is collected
        }
        this.visible = texture !== null;
        this.queue_redraw();
    }

    // Asks for no size: the shell sizes the workspace preview after its children.
    vfunc_get_preferred_width() {
        return [0, 0];
    }

    vfunc_get_preferred_height() {
        return [0, 0];
    }

    vfunc_get_paint_volume(volume) {
        return volume.set_from_allocation(this);
    }

    vfunc_paint_node(root) {
        if (!this._window || !this._onError)
            return;
        try {
            this._paintStill(root);
        } catch (e) {
            // An exception here would repeat with every paint.
            const onError = this._onError;
            this._onError = null;
            GLib.idle_add(GLib.PRIORITY_DEFAULT, () => {
                onError(e);
                return GLib.SOURCE_REMOVE;
            });
        }
    }

    _paintStill(root) {
        const shape = this._shape();
        if (!shape)
            return;
        const {monitor, visible, scale, radius} = shape;
        const pipeline = this._pipeline;
        const px = v => v * scale;
        pipeline.set_uniform_float(this._locations[0], 4, 1, this._window.map(px));
        pipeline.set_uniform_float(this._locations[1], 4, 1, visible.map(px));
        pipeline.set_uniform_1f(this._locations[2], radius * scale);
        const color = new Cogl.Color();
        const opacity = this.get_paint_opacity() / 255; // the shell fades out replaced backgrounds
        color.init_from_4f(opacity, opacity, opacity, opacity);
        pipeline.set_color(color);

        const [x, y, width, height] = this._window;
        const sx = this.width / monitor.width;
        const sy = this.height / monitor.height;
        const node = Clutter.PipelineNode.new(pipeline);
        node.add_texture_rectangle(new Clutter.ActorBox({
            x1: x * sx, y1: y * sy, x2: (x + width) * sx, y2: (y + height) * sy,
        }), 0, 0, 1, 1);
        root.add_child(node);
    }
});
