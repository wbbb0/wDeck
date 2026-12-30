# Appended to the device adapter and common rtnetlink reader. Do not start
# DNS-SD, reverse DNS, ARP requests or a remote filesystem browse here.
RTM_NEWNEIGH, RTM_DELNEIGH, RTM_GETNEIGH = 28, 29, 30
RTMGRP_NEIGH = 4
MAX_NEIGHBORS = 256


def host_names():
    names = {}
    try:
        with open("/etc/hosts", "rb") as hosts:
            for line in hosts.read(65536).decode("utf-8", "replace").splitlines():
                fields = line.split("#", 1)[0].split()
                if len(fields) > 1:
                    names.setdefault(fields[0], clean(fields[1], 64))
    except OSError:
        pass
    return names


def neighbor(data, selected):
    family, index, state, flags, kind = struct.unpack_from("=BxxxiHBB", data)
    if family != socket.AF_INET or index != selected or kind != 1 or flags & 8:
        return None
    attrs = dict(attributes(data[12:]))
    dest = ipaddress.IPv4Address(attrs[1])
    if dest.is_unspecified or dest.is_multicast or dest.is_reserved or dest.is_loopback:
        return None
    raw = attrs.get(2, b"")
    mac = raw.hex(":").upper() if len(raw) == 6 and any(raw) and not raw[0] & 1 else None
    # Only NUD_REACHABLE and NUD_PERMANENT are positive evidence. Reading
    # NUD_STALE never initiates a probe or reuses a previous address.
    return str(dest), mac, state in (2, 128)


def cache(index, networks, gateway, end):
    names = host_names()
    kernel = addresses(end)
    owned = {item[1] for item in kernel}
    if gateway in owned or not all((index, str(network.ip), network.network.prefixlen) in kernel
                                   for network in networks):
        fail("changed")
    own_macs = set()
    for data in dump(RTM_GETLINK, end):
        raw = dict(attributes(data[16:])).get(1)
        if raw:
            own_macs.add(raw.hex(":").upper())
    rows = {}
    for data in dump(RTM_GETNEIGH, end):
        item = neighbor(data, index)
        if not item:
            continue
        ip, mac, fresh = item
        if ip in owned or mac in own_macs:
            continue
        addr = ipaddress.IPv4Address(ip)
        if ip != gateway and not any(addr in subnet and (subnet.prefixlen >= 31 or
                   addr not in (subnet.network_address, subnet.broadcast_address))
                   for subnet in (item.network for item in networks)):
            continue
        if ip in rows or len(rows) >= MAX_NEIGHBORS:
            # A partial cache is never sufficient to prove uniqueness.
            return None
        rows[ip] = {"ip": ip, "name": names.get(ip, ""), "mac": mac, "valid": fresh}
    if gateway and gateway not in rows and gateway not in owned:
        rows[gateway] = {"ip": gateway, "name": names.get(gateway, ""), "mac": None, "valid": True}
    return [rows[key] for key in sorted(rows)]


def local_details(owner, path, active, end):
    devices, config = active.get("Devices", []), active.get("Ip4Config", "/")
    if len(devices) != 1 or "Ip4Config" not in active:
        return None
    device = devices[0]
    try:
        def read():
            props = all_properties(owner, device, NM_DEVICE, timeout=dbus_timeout(end))
            name = str(props.get("IpInterface", ""))
            index = physical(name)
            if (not index or props.get("State") != 100 or props.get("ActiveConnection") != path
                    or props.get("Ip4Config") != config or props.get("Interface") != name):
                fail("changed")
            if config == "/":
                return name, index, [], None
            ipv4 = all_properties(owner, config, NM_IP4, timeout=dbus_timeout(end))
            if "Gateway" not in ipv4 or len(ipv4.get("AddressData", [])) > 64:
                fail("changed")
            addresses = sorted((str(row["address"]), int(row["prefix"]))
                               for row in ipv4["AddressData"] if usable(row))
            if not addresses:
                fail("changed")
            gateway = str(ipv4["Gateway"])
            if not gateway or gateway == "0.0.0.0":
                gateway = None
            elif (not usable({"address": gateway, "prefix": 32})
                  or gateway in (ip for ip, _ in addresses)):
                fail("changed")
            return name, index, addresses, gateway

        proof = read()
        name, index, local, gateway = proof
        networks = [ipaddress.IPv4Interface(item) for item in local]
        try:
            rows = cache(index, networks, gateway, end) if local else []
        except (OSError, ValueError, KeyError, struct.error):
            rows = None
        current = wifi_active({"ActiveConnection": path}, owner, end=end)
        if (proof != read() or any(current.get(k) != active.get(k) for k in (
                "Devices", "Ip4Config", "State", "Uuid", "Connection", "Type", "Vpn"))):
            return None
        return {"index": index, "interface": name, "gateway": gateway,
                "addresses": [ip for ip, _ in local], "neighbors": rows}
    except (OSError, ValueError, KeyError, DeviceError, dbus.DBusException):
        return None


def watch_neighbors(loop, changed, initial):
    sock = source = target = None
    pending = bytearray()

    def event(_fd, condition):
        try:
            if condition != GLib.IO_IN:
                fail("changed")
            mac, index, ip = target
            for kind, data in netlink_messages(sock):
                if kind not in (RTM_NEWNEIGH, RTM_DELNEIGH):
                    continue
                row = neighbor(data, index)
                if not row:
                    continue
                address, current, fresh = row
                if ((current == mac or address == ip)
                        and (address != ip or current != mac or not fresh or kind == RTM_DELNEIGH)):
                    changed()
        except (OSError, ValueError, KeyError, DeviceError, struct.error):
            # Lost events require a new subscription and an identity re-read.
            loop.quit()
            return False
        return True

    def set_target(value):
        nonlocal sock, source, target
        if target == value:
            return
        target = value
        if target is None:
            if sock:
                GLib.source_remove(source)
                sock.close()
                sock = source = None
            return
        if not sock:
            sock = socket.socket(socket.AF_NETLINK, socket.SOCK_RAW, socket.NETLINK_ROUTE)
            sock.bind((0, RTMGRP_NEIGH))
            sock.setblocking(False)
            source = GLib.io_add_watch(sock.fileno(), GLib.PRIORITY_DEFAULT,
                                       GLib.IO_IN | GLib.IO_HUP | GLib.IO_ERR, event)
        # Close the sampling gap without invalidating unrelated downloads.
        mac, index, ip = target
        fresh = set()
        for data in dump(RTM_GETNEIGH, time.monotonic() + 1):
            row = neighbor(data, index)
            if row and row[1] == mac and row[2]:
                fresh.add(row[0])
        if (next(iter(fresh)) if len(fresh) == 1 else None) != ip:
            changed()

    def control(fd, condition):
        try:
            chunk = os.read(fd, 4096) if condition == GLib.IO_IN else b""
            if chunk:
                pending.extend(chunk)
                while b"\n" in pending:
                    line, _, rest = pending.partition(b"\n")
                    pending[:] = rest
                    set_target(json.loads(line))
                if len(pending) <= 256:
                    return True
        except (OSError, ValueError):
            pass
        loop.quit()
        return False

    set_target(initial)
    return control


def dispatch(request):
    if request["op"] == "network.read":
        return network_read(request.get("uuid"), local=local_details)
    if request["op"] == "network.watch":
        network_watch(subscribe=lambda loop, changed: watch_neighbors(loop, changed, request.get("follow")))
        return None
    fail("invalid")
