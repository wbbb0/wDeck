def endpoints(bus, owner, device, kernel, end, *, ap=False):
    props = all_properties(owner, device, NM_DEVICE, timeout=dbus_timeout(end))
    kind = {1: "802-3-ethernet", 2: "802-11-wireless"}.get(props.get("DeviceType"))
    name = str(props.get("Interface", ""))
    if (not kind or props.get("State") != 100 or not props.get("Managed")
            or props.get("IpInterface") != name or not props.get("Real", True)):
        return []
    index = physical(name)
    config, active = str(props.get("Ip4Config", "/")), str(props.get("ActiveConnection", "/"))
    if not index or config == "/" or active == "/":
        return []
    wireless = props["DeviceType"] == 2
    if wireless and prop(owner, device, NM_WIRELESS, "Mode", timeout=dbus_timeout(end)) != (3 if ap else 2):
        return []
    connection = wifi_active(props, owner, end=end)
    if (connection.get("Vpn", True) or connection.get("Type") != kind
            or connection.get("State") != 2 or connection.get("Devices") != [device]
            or connection.get("Ip4Config") != config or not valid_uuid(connection.get("Uuid"))
            or connection.get("Connection", "/") == "/"):
        return []
    rows = prop(owner, config, NM_IP4, "AddressData", timeout=dbus_timeout(end))
    if len(rows) > 64:
        return []
    result = []
    for row in rows:
        ip, prefix = str(row["address"]), int(row["prefix"])
        if (index, ip, prefix) not in kernel or not usable(row):
            continue
        link = {"interface": name, "index": index, "address": ip, "wireless": wireless,
                "device": str(device), "generation": signature([
                    bus, owner, device, active, connection["Connection"], connection["Uuid"],
                    config, name, index, ip, prefix, wireless, ap])}
        result.append((link, active, config, prefix, connection))
    return result


def lan_list(end):
    bus, owner = bus_id(end), nm_owner(end)
    kernel = addresses(end)
    devices = nm(owner).GetDevices(timeout=dbus_timeout(end))
    if len(devices) > 128:
        fail("unavailable")
    links = []
    for device in devices:
        try:
            links.extend(row[0] for row in endpoints(bus, owner, device, kernel, end))
        except dbus.DBusException as error:
            if dbus_error_name(error) not in NM_NO_OBJECT | NM_DENIED:
                raise
    if bus_id(end) != bus or nm_owner(end) != owner:
        fail("changed")
    return sorted(links, key=lambda item: (item["index"], item["address"]))


class Observer:
    def __init__(self, bus, owner, link, end, *, hotspot=None, input_session=None):
        self.loop = GLib.MainLoop()
        self.invalid = False
        self.stop_requested = False
        self.link = link
        self.hotspot = hotspot
        self.sock = socket.socket(socket.AF_NETLINK, socket.SOCK_RAW, socket.NETLINK_ROUTE)
        groups = RTMGRP_LINK | RTMGRP_IPV4_IFADDR
        self.sock.bind((0, groups | RTMGRP_ROUTES if hotspot else groups))
        self.sock.setblocking(False)
        device = link["device"]
        BUS.call_on_disconnection(self.revoke)
        BUS.add_signal_receiver(self.revoke, signal_name="NameOwnerChanged",
                                dbus_interface=dbus.BUS_DAEMON_IFACE, bus_name=dbus.BUS_DAEMON_NAME,
                                path=dbus.BUS_DAEMON_PATH, arg0=NM)
        BUS.add_signal_receiver(self.properties, signal_name="PropertiesChanged",
                                dbus_interface=PROPERTIES, bus_name=owner, path_keyword="path")
        BUS.add_signal_receiver(self.removed, signal_name="DeviceRemoved",
                                dbus_interface=NM, bus_name=owner, path=NM_ROOT)
        # Match rules precede the identity re-read. Deliver queued losses
        # before reporting readiness, including an address removed and re-added.
        if nm_owner(end) != owner or bus_id(end) != bus:
            fail("changed")
        rows = endpoints(bus, owner, device, addresses(end), end, ap=bool(hotspot))
        match = next((row for row in rows if row[0] == link), None)
        if not match:
            fail("changed")
        _, self.active, self.config, self.prefix, connection = match
        self.fields = {
            (device, NM_DEVICE): {"ActiveConnection": self.active, "Ip4Config": self.config,
                                  "State": 100, "Managed": True, "Real": True,
                                  "DeviceType": 2 if link["wireless"] else 1,
                                  "Interface": link["interface"], "IpInterface": link["interface"]},
            (self.active, NM_ACTIVE): {key: connection[key] for key in (
                "State", "Type", "Uuid", "Connection", "Devices", "Vpn", "Ip4Config")},
        }
        if link["wireless"]:
            self.fields[device, NM_WIRELESS] = {"Mode": 3 if hotspot else 2}
        self.listen(self.sock.fileno(), self.kernel_event)
        self.listen(sys.stdin.fileno(), self.control)
        if hotspot:
            hotspot.attach(self)
        if input_session is not None:
            self.watch_login(input_session, end)
        if nm_owner(end) != owner or bus_id(end) != bus:
            fail("changed")
        context = GLib.MainContext.default()
        for _ in range(256):
            if not context.pending():
                break
            context.iteration(False)
        else:
            fail("unavailable")
        if self.invalid or self.stop_requested:
            fail("changed")

    def watch_login(self, session, end):
        if not session or session != os.getenv("WDECK_SESSION_ID"):
            fail("inactive")
        manager, login, seat = LOGIN + ".Manager", LOGIN + ".Session", LOGIN + ".Seat"
        BUS.add_signal_receiver(self.revoke, signal_name="NameOwnerChanged",
                                dbus_interface=dbus.BUS_DAEMON_IFACE, bus_name=dbus.BUS_DAEMON_NAME,
                                path=dbus.BUS_DAEMON_PATH, arg0=LOGIN)
        owner = str(bus_call("GetNameOwner", "s", (LOGIN,), end=end))
        BUS.add_signal_receiver(self.revoke, signal_name="PrepareForSleep",
                                dbus_interface=manager, bus_name=owner, path=LOGIN_ROOT)
        BUS.add_signal_receiver(self.revoke, signal_name="SessionRemoved",
                                dbus_interface=manager, bus_name=owner, path=LOGIN_ROOT, arg0=session)
        BUS.add_signal_receiver(self.properties, signal_name="PropertiesChanged",
                                dbus_interface=PROPERTIES, bus_name=owner, path_keyword="path")
        # verify_session includes the platform-specific managed Ally check.
        # Re-read through the pinned owner after subscribing to Lock too.
        path, name = verify_session(session)
        BUS.add_signal_receiver(self.revoke, signal_name="Lock",
                                dbus_interface=login, bus_name=owner, path=path)
        BUS.add_signal_receiver(self.revoke, signal_name="SeatRemoved",
                                dbus_interface=manager, bus_name=owner, path=LOGIN_ROOT, arg0=name)
        info = all_properties(owner, path, login, timeout=dbus_timeout(end))
        seat_name, seat_path = info["Seat"]
        expected = {"Id": session, "Active": True, "State": "active",
                    "LockedHint": False, "Remote": False}
        if (any(info.get(key) != value for key, value in expected.items())
                or seat_name != name or name != "seat0" or int(info["User"][0]) != os.geteuid()
                or info["Type"] not in ("wayland", "x11")
                or prop(owner, LOGIN_ROOT, manager, "PreparingForSleep", timeout=dbus_timeout(end))
                or tuple(prop(owner, seat_path, seat, "ActiveSession",
                              timeout=dbus_timeout(end))) != (session, path)
                or bus_call("GetNameOwner", "s", (LOGIN,), end=end) != owner):
            fail("inactive")
        self.fields[path, login] = expected | {key: info[key] for key in ("Seat", "User", "Type")}
        self.fields[seat_path, seat] = {"ActiveSession": (session, path)}
        self.fields[LOGIN_ROOT, manager] = {"PreparingForSleep": False}

    def listen(self, fd, callback):
        def receive(_fd, condition):
            try:
                if condition == GLib.IO_IN:
                    callback()
                else:
                    self.revoke()
            except Exception:
                self.revoke()
            return not self.invalid and not self.stop_requested

        GLib.io_add_watch(fd, GLib.PRIORITY_DEFAULT,
                          GLib.IO_IN | GLib.IO_HUP | GLib.IO_ERR | GLib.IO_NVAL, receive)

    def revoke(self, *_args):
        self.invalid = True
        self.loop.quit()

    def removed(self, device):
        if device == self.link["device"]:
            self.revoke()

    def properties(self, name, changed, invalid, path=None):
        expected = self.fields.get((path, name), {})
        if any(key in expected for key in invalid) or any(
                key in expected and expected[key] != value for key, value in changed.items()):
            self.revoke()
        if path == self.config and name == NM_IP4:
            if "AddressData" in invalid or ("AddressData" in changed and not any(
                    row.get("address") == self.link["address"] and row.get("prefix") == self.prefix
                    for row in changed["AddressData"])):
                self.revoke()
        if self.hotspot:
            self.hotspot.changed(self, path, name, changed, invalid)

    def kernel_event(self):
        for kind, data in netlink_messages(self.sock):
            if kind in (RTM_DELLINK, RTM_NEWLINK):
                _, _, index, flags = struct.unpack_from("=BxHiI", data)
                if index == self.link["index"]:
                    name = dict(attributes(data[16:])).get(3, b"").rstrip(b"\0")
                    if (kind == RTM_DELLINK or name != self.link["interface"].encode()
                            or not flags & IFF_UP or not flags & IFF_LOWER_UP):
                        self.revoke()
                elif self.hotspot and kind == RTM_NEWLINK and upstream_link(flags):
                    self.revoke()
            elif kind in (RTM_DELADDR, RTM_NEWADDR):
                item = kernel_address(data)
                if (item and item[:2] == (self.link["index"], self.link["address"])
                        and (kind == RTM_DELADDR or item[2] != self.prefix or item[3] & 0x48)):
                    self.revoke()
            elif self.hotspot and kind == RTM_NEWROUTE and upstream_route(data):
                self.revoke()

    def control(self):
        if self.hotspot and os.read(sys.stdin.fileno(), 5) == b"stop\n":
            self.stop_requested = True
            self.loop.quit()
        else:
            self.revoke()

    def run(self, ready):
        emit({"ok": ready})
        self.loop.run()
        self.sock.close()
        if self.hotspot and self.stop_requested and not self.invalid:
            self.hotspot.stop()
            emit({"ok": None})
        else:
            fail("changed")


def dispatch(request):
    end = time.monotonic() + 6
    op = request["op"]
    if op == "list":
        return lan_list(end)
    if op == "watch":
        Observer(bus_id(end), nm_owner(end), request["link"], end).run(None)
        return None
    if op == "watch_input":
        Observer(bus_id(end), nm_owner(end), request["link"], end,
                 input_session=request["session"] or "").run(None)
        return None
    if op == "hotspots":
        return probe(request["session"], end)
    if op == "start":
        start_hotspot(request, time.monotonic() + 30)
        return None
    fail("invalid")
