import QtQuick
import QtWayland.Compositor
import "bridge"

Item {
    id: root
    property string connector: Screen.name

    // Keep one view per screen. Changes on another screen and temporary
    // visibility changes must not detach a running client's surface.
    WaylandQuickItem {
        anchors.fill: parent
        output: wallpaperOutput
        enabled: false
        inputEventsEnabled: false
        touchEventsEnabled: false
        focusOnClick: false
        surface: {
            const title = "frame-rust-wallpaper@" + root.connector
            const clients = Desktop.clientsByTitle
            let pending = null
            for (let i = clients.length - 1; i >= 0; --i) {
                const client = clients[i]
                if (!client || client.title !== title || !client.xdgSurface) continue
                const candidate = client.xdgSurface.surface
                // Keep showing the previous wallpaper until the new one maps.
                if (candidate && candidate.hasContent) return candidate
                if (!pending) pending = candidate
            }
            return pending
        }
    }

    // QObject deletes children in creation order. The view must release its
    // surface before Qt destroys the output it references.
    WaylandOutput {
        id: wallpaperOutput
        compositor: Desktop
        window: root.Window.window
        manufacturer: "frame-rust-plasma"
        model: root.connector
        sizeFollowsWindow: true
    }
}
