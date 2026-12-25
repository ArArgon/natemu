#!/bin/bash
# de-bench.service (root, its output on the console): waits for the session, gives the desktop one plain colour, and opens gl.html in Chromium.
# Lines: KDE-RENDERER (what KWin draws with), WEB (the page's own), KDE-END, or KDE-FAIL why. The screen then stays as it is.
[ -n "$BASH_VERSION" ] || exec /bin/bash "$0" "$@"     # the unit starts it with /bin/sh
R=/run/user/1000
as() { runuser -u de -- env HOME=/home/de XDG_RUNTIME_DIR=$R DBUS_SESSION_BUS_ADDRESS=unix:path=$R/bus WAYLAND_DISPLAY=wayland-0 QT_QPA_PLATFORM=wayland XDG_SESSION_TYPE=wayland \
    XDG_CURRENT_DESKTOP=KDE $(cat /etc/environment) "$@"; }
call() { as timeout 20 dbus-send --session --print-reply=literal "$@" 2> /tmp/dbus.err; }
fail() { echo; echo "KDE-FAIL $*"
    { tail -n 30 /tmp/session.log /tmp/chromium.log /tmp/dbus.err; ps -eo pid,stat,etimes,wchan:20,args --sort=pid | grep -v ' \['
      journalctl -b --no-pager -o short-monotonic _UID=1000 | tail -n 80; dmesg | grep -iE 'drm|virtio|segfault' | tail -n 20; } 2>&1 | sed 's/^/KDE-LOG /'; echo KDE-FAILED; exec sleep infinity; }
wait_for() { local n=$1 i=0; shift; until "$@"; do sleep 1; i=$((i + 1)); [ $i -lt "$n" ] || return 1; done; }
kwin() { [ -S $R/wayland-0 ] && call --dest=org.kde.KWin /KWin org.kde.KWin.supportInformation > /tmp/kwin.txt && grep -q '^OpenGL renderer string' /tmp/kwin.txt; }
colour() { call --dest=org.kde.plasmashell /PlasmaShell org.kde.PlasmaShell.evaluateScript 'string:var d = desktops(); if (!d.length) throw "none";
    for (var i in d) { d[i].wallpaperPlugin = "org.kde.color"; d[i].currentConfigGroup = ["Wallpaper", "org.kde.color", "General"]; d[i].writeConfig("Color", "51,102,153"); }
    print("coloured " + d.length);' | grep -q coloured; }
wait_for 90 kwin || fail 'KWin did not answer'
echo; sed -n 's/^OpenGL renderer string: */KDE-RENDERER /p' /tmp/kwin.txt
wait_for 90 colour || fail 'plasmashell did not answer'
[ -e /run/de-harness/mesa.tar.zst ] || { echo KDE-END; exec sleep infinity; }      # Debian's own Mesa: only the desktop
cp /run/de-harness/gl.html /home/de/gl.html
as chromium --no-first-run --enable-logging=stderr --user-data-dir=/tmp/chromium --window-size=760,700 --app=file:///home/de/gl.html > /tmp/chromium.log 2>&1 &
wait_for 90 grep -q 'WEB end' /tmp/chromium.log || fail 'the page did not finish'
echo; grep -o 'WEB [^"]*' /tmp/chromium.log
echo KDE-END; exec sleep infinity      # the service's end would end Chromium
