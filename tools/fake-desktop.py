#!/usr/bin/env python3
"""The parts of a desktop Tannoy watches, faked for tools/e2e.sh.

    fake-desktop.py hyprland <socket path>   # Hyprland's .socket2.sock
    fake-desktop.py swaync                   # swaync's do not disturb

Both take commands on stdin. hyprland sends each line to whoever is
connected (`\\xNN` escapes make any byte). swaync takes `on`, `off`, `hang`
(stop answering) and `answer`.
"""

import os
import socket
import sys
import threading


def hyprland(path):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    if os.path.exists(path):
        os.remove(path)
    server = socket.socket(socket.AF_UNIX)
    server.bind(path)
    server.listen()
    clients = []

    def accept():
        while True:
            conn, _ = server.accept()
            clients.append(conn)
            print("connected", flush=True)

    threading.Thread(target=accept, daemon=True).start()
    for line in sys.stdin:
        data = line.rstrip("\n").encode().decode("unicode_escape").encode("latin-1") + b"\n"
        for c in clients[:]:
            try:
                c.sendall(data)
            except OSError:
                clients.remove(c)
    os.remove(path)


def swaync():
    from gi.repository import Gio, GLib

    name, path = "org.erikreider.swaync.cc", "/org/erikreider/swaync/cc"
    node = Gio.DBusNodeInfo.new_for_xml(
        f'<node><interface name="{name}"><method name="GetDnd">'
        '<arg direction="out" type="b"/></method></interface></node>'
    )
    state = {"dnd": False, "hang": False, "conn": None}

    def call(conn, sender, p, iface, method, params, inv):
        if not state["hang"]:
            inv.return_value(GLib.Variant("(b)", (state["dnd"],)))

    def on_bus(conn, _):
        state["conn"] = conn
        conn.register_object(path, node.interfaces[0], call, None, None)

    def command(cmd):
        if cmd in ("on", "off"):
            state["dnd"] = cmd == "on"
            state["conn"].emit_signal(
                None, path, name, "SubscribeV2",
                GLib.Variant("(ubbb)", (0, state["dnd"], False, False)),
            )
        else:
            state["hang"] = cmd == "hang"

    def read():
        for line in sys.stdin:
            GLib.idle_add(command, line.strip())
        os._exit(0)

    threading.Thread(target=read, daemon=True).start()
    Gio.bus_own_name(Gio.BusType.SESSION, name, Gio.BusNameOwnerFlags.NONE, on_bus, None, None)
    GLib.MainLoop().run()


if __name__ == "__main__":
    if sys.argv[1:2] == ["hyprland"]:
        hyprland(sys.argv[2])
    elif sys.argv[1:] == ["swaync"]:
        swaync()
    else:
        sys.exit(__doc__)
