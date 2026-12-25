#!/usr/bin/env fish
set -l project_dir (dirname (status filename))
cd $project_dir

if not type -q pkg-config
    echo "Fehler: pkg-config fehlt. Installiere mit: ./install-deps.fish"
    exit 1
end

if not pkg-config --exists gtk+-3.0
    echo "Fehler: GTK3-Entwicklungsdateien fehlen. Installiere mit: ./install-deps.fish"
    exit 1
end

if not pkg-config --exists webkit2gtk-4.1
    echo "Fehler: WebKitGTK 4.1 fehlt. Installiere mit: ./install-deps.fish"
    exit 1
end

if test "$XDG_SESSION_TYPE" = wayland; and test -n "$DISPLAY"
    echo "NOVA: Wayland-Sitzung erkannt; starte über XWayland für den stabilen CachyOS-Pfad."
    env -u WAYLAND_DISPLAY cargo run --release
else
    cargo run --release
end
