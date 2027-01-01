#!/usr/bin/env bash
# Installs the .rpm on a clean Fedora system, checks what it installed and removes it again.
# It changes the system it runs on, so it refuses to run outside a container: use
# test-rpm-in-containers.sh.
#
#   test-rpm.sh /absolute/path/frame-rust-<version>-1.<dist>.x86_64.rpm
#
# Exits 0 when everything passed, 1 on a failed check, 2 outside a container.

set -euo pipefail
rpm_file="${1:?usage: test-rpm.sh PACKAGE.rpm}"
[[ -f /.dockerenv || -f /run/.containerenv ]] || { echo "refusing: not in a container" >&2; exit 2; }
UUID="frame-rust@zamiul-rashid.github.io"
APP_ID="io.github.frame_rust.Manager"
PLASMA="/usr/share/plasma/wallpapers/io.github.frame_rust.wallpaper"
EXT="/usr/share/gnome-shell/extensions/$UUID"
DOC="/usr/share/doc/frame-rust"
# Container images skip documentation; a desktop installation does not.
dnf_install=(dnf5 install -y -q --setopt=tsflags=)
fail() { echo "FAIL: $*" >&2; exit 1; }

# Prints nothing and succeeds when none of the package's paths exist.
leftovers() {
    find /usr -iname '*frame?rust*'
}

echo "-- metadata"
requires="$(rpm -qp --requires "$rpm_file")"
recommends="$(rpm -qp --recommends "$rpm_file")"
for dep in 'libmpv.so.2()(64bit)' bubblewrap xdg-dbus-proxy; do
    grep -qxF "$dep" <<<"$requires" || fail "missing Requires: $dep"
done
! grep -Eq '^(gnome-shell|plasma)' <<<"$requires" || fail "a desktop is a hard dependency"
[[ -z "$(rpm -qp --scripts --triggers "$rpm_file")" ]] || fail "the package has scriptlets"

# Without weak dependencies, so that the declared Requires alone have to be enough.
echo "-- install"
"${dnf_install[@]}" --setopt=install_weak_deps=False "$rpm_file"
installed="$(rpm -ql frame-rust)"
verify="$(rpm -V frame-rust)" || fail "rpm -V: $verify"

echo "-- files"
for file in /usr/lib/frame-rust/{frame-rust,frame-tools} \
    "/usr/share/applications/$APP_ID.desktop" \
    /usr/share/applications/io.github.frame_rust.Wallpaper.desktop \
    "/usr/share/metainfo/$APP_ID.metainfo.xml" \
    /usr/share/icons/hicolor/{32x32,48x48,64x64,128x128,256x256}/apps/"$APP_ID.png" \
    "$EXT"/{extension.js,mirrors.js,stillPainter.js,metadata.json,LICENSE} \
    "$PLASMA"/metadata.json "$PLASMA"/contents/ui/{main,Display,config}.qml \
    "$PLASMA"/contents/ui/bridge/{Desktop.qml,qmldir} \
    /usr/share/licenses/frame-rust/LICENSE "$DOC"/{copyright,THIRD_PARTY_NOTICES.txt.gz}; do
    [[ -s "$file" ]] || fail "missing: $file"
done
for program in frame-rust frame-tools; do
    [[ "$(readlink "/usr/bin/$program")" == "../lib/frame-rust/$program" ]] ||
        fail "symlink: /usr/bin/$program"
done

echo "-- programs"
frame-tools --help >/dev/null || fail "frame-tools --help"
frame-rust --help >/dev/null || fail "frame-rust --help"
for bin in /usr/lib/frame-rust/*; do
    linked="$(ldd "$bin")"
    ! grep -q 'not found' <<<"$linked" || fail "missing libraries for $bin: $linked"
done
# The application's own loader, so that the library it would use is the one tested.
frame-tools probe-libmpv || fail "frame-tools probe-libmpv"

# Installed only now, so that they cannot hide a missing dependency above.
"${dnf_install[@]}" --setopt=install_weak_deps=False desktop-file-utils appstream python3

# Loaded with dlopen, so ldd does not list them.
python3 -I -c 'import ctypes, sys
for name in sys.argv[1:]:
    ctypes.CDLL(name)' \
    libmpv.so.2 libvulkan.so.1 libEGL.so.1 libwayland-client.so.0 libwayland-egl.so.1 ||
    fail "a library loaded at run time does not load"

echo "-- desktop files, metainfo and GNOME extension"
for file in "/usr/share/applications/$APP_ID.desktop" \
    /usr/share/applications/io.github.frame_rust.Wallpaper.desktop; do
    desktop-file-validate "$file" || fail "$file"
done
appstreamcli validate --no-net "/usr/share/metainfo/$APP_ID.metainfo.xml"
python3 -I -c 'import json, sys
meta = json.load(open(sys.argv[1]))
assert meta["uuid"] == sys.argv[2] and meta["shell-version"]' "$EXT/metadata.json" "$UUID" ||
    fail "metadata.json"

echo "-- software rendering of a scene"
"${dnf_install[@]}" mesa-vulkan-drivers
scratch="$(mktemp -d)"
trap 'rm -rf -- "$scratch"' EXIT
cat >"$scratch/scene.json" <<'JSON'
{"general":{"orthogonalprojection":{"width":64,"height":64},"clearcolor":"0.1 0.2 0.3"},"objects":[]}
JSON
icd="$(find /usr/share/vulkan/icd.d -name 'lvp_icd*.json' -print -quit)"
[[ -n "$icd" ]] || fail "no software Vulkan driver"
VK_DRIVER_FILES="$icd" frame-tools render-scene "$scratch" --out "$scratch/frame.png" --size 64x64 ||
    fail "render-scene"
[[ -s "$scratch/frame.png" ]] || fail "the renderer did not write a PNG"

echo "-- removal"
dnf5 remove -y -q frame-rust
while IFS= read -r path; do
    [[ ! -e "$path" && ! -L "$path" ]] && continue
    # Directories shared with a package that is still installed may stay.
    [[ -d "$path" ]] && rpm -qf "$path" >/dev/null 2>&1 && continue
    fail "left behind: $path"
done <<<"$installed"
left="$(leftovers)"
[[ -z "$left" ]] || fail "left behind: $left"

# With the defaults of a desktop: the recommended packages must exist and resolve.
echo "-- install with weak dependencies"
"${dnf_install[@]}" --setopt=install_weak_deps=True "$rpm_file"
while IFS= read -r dep; do
    # The rich dependency applies only where GNOME Shell is installed.
    [[ "$dep" == \(* ]] && continue
    rpm -q --whatprovides "$dep" >/dev/null || fail "recommended but not installed: $dep"
done <<<"$recommends"
dnf5 remove -y -q frame-rust
[[ -z "$(leftovers)" ]] || fail "left behind after the second removal"
echo "ok"
