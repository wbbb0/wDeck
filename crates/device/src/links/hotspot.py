# No NetworkManager "shared" mode, sysctl writes, firewall changes, helper
# elevation or persistent settings. Only serve DHCP on the bound AP.
import secrets

AP_CAPABILITY = 0x40
WIFI = "802-11-wireless"
LEASE_SECONDS = 600
COOKIE = b"\x63\x82\x53\x63"


def upstream_link(flags):
    return bool(flags & IFF_UP and flags & IFF_LOWER_UP and not flags & IFF_LOOPBACK)


def upstream_route(data):
    family, prefix, _, _, _, _, _, kind, _ = struct.unpack_from("=BBBBBBBBI", data)
    if family not in (socket.AF_INET, socket.AF_INET6) or kind != 1:  # RTN_UNICAST
        return False
    # Default routes and gateways, including non-main policy routing tables.
    return prefix == 0 or any(key in (5, 9, 18, 30) for key, _ in attributes(data[12:]))


def isolated(name, index, end):
    if not forwarding_off(name):
        return False
    for data in dump(RTM_GETLINK, end):
        _, _, current, flags = struct.unpack_from("=BxHiI", data)
        if current != index and upstream_link(flags):
            return False
    return not any(upstream_route(data) for data in dump(RTM_GETROUTE, end))


def forwarding_off(name):
    try:
        root = Path("/proc/sys/net")
        keys = [root / "ipv4/ip_forward"]
        for family in ("ipv4", "ipv6"):
            keys.extend(root / family / "conf" / key / "forwarding" for key in ("all", name))
        return all(path.read_text().strip() == "0" for path in keys)
    except OSError:
        return False


def dhcp_socket(name):
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    try:
        sock.setsockopt(socket.SOL_SOCKET, socket.SO_BINDTODEVICE, name.encode() + b"\0")
        sock.setsockopt(socket.SOL_SOCKET, socket.SO_BROADCAST, 1)
        sock.setsockopt(socket.IPPROTO_IP, 8, 1)  # Linux IP_PKTINFO
        sock.bind(("", 67))
        sock.setblocking(False)
        return sock
    except OSError:
        sock.close()
        raise


class Leases:
    """Bounded, direct-client DHCPv4. No relays, DNS or router option."""

    def __init__(self, address):
        self.server = socket.inet_aton(address)
        self.entries = {}

    def reply(self, request, now):
        if (len(request) < 244 or request[:4] != b"\x01\x01\x06\x00"
                or request[24:28] != bytes(4) or request[236:240] != COOKIE):
            return None
        mac = bytes(request[28:34])
        if mac == bytes(6) or mac[0] & 1:
            return None
        opts = {}
        pos = 240
        while pos < len(request):
            key = request[pos]
            pos += 1
            if key == 255:
                break
            if not key:
                continue
            if pos == len(request) or key in opts:
                return None
            size = request[pos]
            pos += 1
            if pos + size > len(request):
                return None
            opts[key] = request[pos:pos + size]
            pos += size
        else:
            return None
        kind = opts.get(53)
        if kind not in (b"\x01", b"\x03") or opts.get(54, self.server) != self.server:
            return None
        self.entries = {client: item for client, item in self.entries.items() if item[1] > now}
        if mac not in self.entries:
            if kind != b"\x01" or len(self.entries) >= 64:
                return None
            taken = {item[0] for item in self.entries.values()}
            ip = next(self.server[:3] + bytes([n]) for n in range(2, 66)
                      if self.server[:3] + bytes([n]) not in taken)
            self.entries[mac] = ip, now + 30
        ip = self.entries[mac][0]
        if kind == b"\x03":
            if opts.get(50, request[12:16]) != ip:
                return None
            self.entries[mac] = ip, now + LEASE_SECONDS
        response = bytearray(236)
        response[:3] = b"\x02\x01\x06"
        response[4:8] = request[4:8]
        response[10] = 0x80
        response[16:20] = ip
        response[28:34] = mac
        response += COOKIE + bytes([53, 1, 2 if kind == b"\x01" else 5, 54, 4]) + self.server
        response += bytes([51, 4]) + struct.pack("!I", LEASE_SECONDS)
        response += bytes([1, 4, 255, 255, 255, 0, 255])
        return bytes(response).ljust(300, b"\0")


def ap_settings(name, ssid, password, address, identifier):
    settings, _ = trial_settings({"security": "wpa-psk", "raw_ssid": ssid.encode()},
                                 identifier, password, None)
    settings["connection"].update({"id": ssid, "interface-name": name})
    settings[WIFI]["mode"] = "ap"
    settings[WIFI_SECURITY]["proto"] = dbus.Array(["rsn"], signature="s")
    settings["ipv4"] = dbus.Dictionary({
        "method": "manual", "never-default": dbus.Boolean(True),
        "address-data": dbus.Array([dbus.Dictionary(
            {"address": address, "prefix": dbus.UInt32(24)}, signature="sv")], signature="a{sv}"),
    }, signature="sv")
    settings["ipv6"] = dbus.Dictionary({"method": "disabled"}, signature="sv")
    return dbus.Dictionary(settings, signature="sa{sv}")


def radio(owner, end):
    return (prop(owner, NM_ROOT, NM, "WirelessEnabled", timeout=dbus_timeout(end))
            and prop(owner, NM_ROOT, NM, "WirelessHardwareEnabled", timeout=dbus_timeout(end)))


def candidate(bus, owner, device, end):
    state = all_properties(owner, device, NM_DEVICE, timeout=dbus_timeout(end))
    name = str(state.get("Interface", ""))
    index = physical(name)
    if not index or not managed_wifi(state):
        return None, "unsupported"
    caps = prop(owner, device, NM_WIRELESS, "WirelessCapabilities", timeout=dbus_timeout(end))
    if not caps & AP_CAPABILITY or not caps & 0x20:  # AP and RSN
        return None, "unsupported"
    if not isolated(name, index, end):
        return None, "upstream"
    active = state.get("ActiveConnection", "/")
    if state["State"] not in (30, 100) or (state["State"] == 30) != (active == "/"):
        return None, "profile"
    if wifi_device_activating(device, state, owner, end=end):
        return None, "profile"
    target = None
    if active != "/":
        connection = wifi_active(state, owner, end=end)
        record = profile_record(connection.get("Connection", "/"), owner, end=end, stable=True)
        previous = wifi_profile(record, owner, bus)
        if (not previous or previous["mode"] != "infrastructure" or not record["version"]
                or connection.get("Devices") != [device] or connection.get("State") != 2
                or connection.get("Uuid") != previous["id"] or connection.get("Type") != WIFI):
            return None, "profile"
        target = profile_target(previous)
    try:
        dhcp_socket(name).close()
    except OSError:
        return None, "dhcp"
    generation = signature([bus, owner, device, name, index, active, target])
    return ({"interface": name, "device": str(device), "connected": bool(target),
             "generation": generation}, target, index, active), None


def authorize(bus, owner, session, end):
    nm_write_authorized(owner, bus, session, "network-control", "settings.modify.own",
                        end=end, cancelled=lambda: input_closed(sys.stdin.fileno()))


def probe(session, end):
    bus, owner = bus_id(end), nm_owner(end)
    result = {"targets": [], "reason": "unsupported"}
    if not radio(owner, end):
        result["reason"] = "radio"
        return result
    # The query pipe is closed after the one request. Only a live activation
    # uses EOF as a cancellation signal.
    nm_write_authorized(owner, bus, session, "network-control", "settings.modify.own", end=end)
    for device, _ in wifi_devices(owner, end=end):
        entry, reason = candidate(bus, owner, device, end)
        if entry:
            result["targets"].append(entry[0])
        elif reason != "unsupported":
            result["reason"] = reason
    return result


class Hotspot:
    def __init__(self, bus, owner, session, entry):
        target, self.previous, self.index, self.original = entry
        self.bus, self.owner, self.session = bus, owner, session
        self.device, self.name = target["device"], target["interface"]
        self.identifier = str(uuid.uuid4())
        self.address = f"10.{secrets.randbelow(256)}.{secrets.randbelow(256)}.1"
        self.leases = Leases(self.address)
        self.binding = None

    def owned(self, end):
        if (not radio(self.owner, end) or physical(self.name) != self.index
                or nm_owner(end) != self.owner or bus_id(end) != self.bus):
            fail("changed")
        record = profile_record(self.profile, self.owner, end=end, stable=True)
        if (not record or record["id"] != self.identifier or record["kind"] != "temporary"
                or not record["props"]["Flags"] & 4 or record["info"][WIFI]["mode"] != "ap"
                or bytes(record["info"][WIFI]["ssid"]) != self.ssid
                or record["info"][WIFI_SECURITY]["key-mgmt"] != "wpa-psk"
                or record["info"]["ipv4"]["method"] != "manual"
                or not record["info"]["ipv4"].get("never-default")
                or record["info"]["ipv6"]["method"] != "disabled"
                or record["info"]["connection"].get("autoconnect", True)
                or record["info"]["connection"]["permissions"] != session_permissions()
                or (self.binding and self.binding != record["binding"])):
            fail("changed")
        state = all_properties(self.owner, self.device, NM_DEVICE, timeout=dbus_timeout(end))
        connection = wifi_active(state, self.owner, end=end)
        if (not managed_wifi(state) or state.get("State") != 100
                or state.get("ActiveConnection") != self.active
                or connection.get("Connection") != self.profile
                or connection.get("Uuid") != self.identifier or connection.get("State") != 2
                or connection.get("Devices") != [self.device] or connection.get("Type") != WIFI):
            fail("changed")
        self.binding = record["binding"]

    def activate(self, ssid, password, end):
        self.ssid = ssid.encode()
        settings = ap_settings(self.name, ssid, password, self.address, self.identifier)
        options = dbus.Dictionary({"persist": "volatile", "bind-activation": "dbus-client"},
                                  signature="sv")
        authorize(self.bus, self.owner, self.session, end)
        ensure_wifi_idle(self.device, self.owner, end=end)
        if (not isolated(self.name, self.index, end) or not radio(self.owner, end)
                or prop(self.owner, self.device, NM_DEVICE, "ActiveConnection",
                        timeout=dbus_timeout(end)) != self.original
                or input_closed(sys.stdin.fileno())):
            fail("changed")
        self.profile, self.active, _ = nm(self.owner).AddAndActivateConnection2(
            settings, dbus.ObjectPath(self.device), dbus.ObjectPath("/"), options,
            timeout=dbus_timeout(end))
        while True:
            if input_closed(sys.stdin.fileno()):
                fail("cancelled")
            state = prop(self.owner, self.active, NM_ACTIVE, "State", timeout=dbus_timeout(end))
            if state == 2:
                break
            if state != 1:
                fail("connect_failed")
            time.sleep(0.1)
        self.owned(end)
        authorize(self.bus, self.owner, self.session, end)
        rows = endpoints(self.bus, self.owner, self.device, addresses(end), end, ap=True)
        if (len(rows) != 1 or rows[0][0]["address"] != self.address or rows[0][1] != self.active
                or rows[0][3] != 24 or not isolated(self.name, self.index, end)):
            fail("changed")
        return rows[0][0]

    def attach(self, observer):
        self.sock = dhcp_socket(self.name)
        self.observer = observer
        observer.listen(self.sock.fileno(), self.offer)
        BUS.add_signal_receiver(observer.revoke, signal_name="Updated", dbus_interface=NM_PROFILE,
                                bus_name=self.owner, path=self.profile)
        self.owned(time.monotonic() + 3)
        if not isolated(self.name, self.index, time.monotonic() + 2):
            fail("changed")
        GLib.timeout_add(500, self.check_forwarding)

    def changed(self, observer, path, name, changed, invalid):
        if name == NM and path == NM_ROOT and any(
                key in invalid or not changed.get(key, True)
                for key in ("WirelessEnabled", "WirelessHardwareEnabled")):
            observer.revoke()

    def check_forwarding(self):
        if not forwarding_off(self.name):
            self.observer.revoke()
            return False
        return True

    def offer(self):
        data, control, flags, peer = self.sock.recvmsg(1500, socket.CMSG_SPACE(12))
        if peer[1] != 68 or flags & (socket.MSG_TRUNC | socket.MSG_CTRUNC):
            return
        if not any(level == socket.IPPROTO_IP and kind == 8
                   and struct.unpack_from("=i4s", info) == (self.index, self.leases.server)
                   for level, kind, info in control):
            return
        response = self.leases.reply(data, time.monotonic())
        if response and self.check_forwarding():
            self.sock.sendmsg([response], [(socket.IPPROTO_IP, 8, struct.pack(
                "=i4s4x", self.index, self.leases.server))], 0, ("255.255.255.255", 68))

    def stop(self):
        self.sock.close()
        end = time.monotonic() + 15
        authorize(self.bus, self.owner, self.session, end)
        self.owned(end)
        ensure_wifi_idle(self.device, self.owner, end=end)
        nm(self.owner).DeactivateConnection(dbus.ObjectPath(self.active), timeout=dbus_timeout(end))
        if not self.previous:
            return
        # Restore only after observing our own deactivation. Neither user
        # changes nor failed/uncertain shutdown grant another activation.
        while True:
            state = all_properties(self.owner, self.device, NM_DEVICE, timeout=dbus_timeout(end))
            if (not managed_wifi(state) or state.get("Interface") != self.name
                    or not radio(self.owner, end) or physical(self.name) != self.index):
                fail("changed")
            if state.get("ActiveConnection") == "/" and state["State"] == 30:
                break
            if state.get("ActiveConnection") not in ("/", self.active) or state["State"] not in (100, 110):
                fail("changed")
            time.sleep(0.1)
        check_profile(self.previous, self.owner, self.bus, end=end)
        authorize(self.bus, self.owner, self.session, end)
        ensure_wifi_idle(self.device, self.owner, end=end)
        if (not radio(self.owner, end) or input_closed(sys.stdin.fileno())
                or prop(self.owner, self.device, NM_DEVICE, "ActiveConnection",
                        timeout=dbus_timeout(end)) != "/"):
            fail("changed")
        active = nm(self.owner).ActivateConnection(
            dbus.ObjectPath(self.previous["path"]), dbus.ObjectPath(self.device),
            dbus.ObjectPath("/"), timeout=dbus_timeout(end))
        while True:
            current = wifi_active({"ActiveConnection": active}, self.owner, end=end)
            if current.get("State") == 2:
                if (current.get("Connection") != self.previous["path"]
                        or current.get("Uuid") != self.previous["id"]
                        or current.get("Devices") != [self.device]):
                    fail("changed")
                return
            if current.get("State") != 1:
                fail("connect_failed")
            time.sleep(0.1)


def start_hotspot(request, end):
    session, target = request["session"], request["target"]
    bus, owner = bus_id(end), nm_owner(end)
    authorize(bus, owner, session, end)
    if not radio(owner, end):
        fail("changed")
    entry, _ = candidate(bus, owner, target["device"], end)
    if not entry or entry[0] != target:
        fail("changed")
    hotspot = Hotspot(bus, owner, session, entry)
    ssid, password = "wDeck-" + secrets.token_hex(4), secrets.token_urlsafe(18)
    link = hotspot.activate(ssid, password, end)
    Observer(bus, owner, link, end, hotspot=hotspot).run(
        {"link": link, "ssid": ssid, "password": password})
