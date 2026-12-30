# Loaded after platform.py in one isolated interpreter and D-Bus connection.
import ipaddress
import socket
import struct

from gi.repository import GLib

NM_IP4 = NM + ".IP4Config"
RTM_NEWLINK, RTM_DELLINK, RTM_GETLINK = 16, 17, 18
RTM_NEWADDR, RTM_DELADDR, RTM_GETADDR = 20, 21, 22
RTM_NEWROUTE, RTM_GETROUTE = 24, 26
RTMGRP_LINK, RTMGRP_IPV4_IFADDR = 1, 0x10
RTMGRP_ROUTES = 0x40 | 0x400
IFF_UP, IFF_LOOPBACK, IFF_LOWER_UP = 1, 8, 0x10000


def netlink_messages(sock):
    packet, _, flags, peer = sock.recvmsg(65536)
    if flags & socket.MSG_TRUNC or peer[0] != 0 or not packet:
        fail("changed")
    offset = 0
    while offset < len(packet):
        length, kind, flags, _, _ = struct.unpack_from("=IHHII", packet, offset)
        if length < 16 or offset + length > len(packet) or flags & 0x10 or kind in (2, 4):
            fail("changed")  # interrupted dump, error or overrun
        yield kind, packet[offset + 16:offset + length]
        offset += (length + 3) & ~3


def attributes(data):
    offset = 0
    while offset < len(data):
        length, key = struct.unpack_from("=HH", data, offset)
        if length < 4 or offset + length > len(data):
            fail("changed")
        yield key, data[offset + 4:offset + length]
        offset += (length + 3) & ~3


def dump(request, end):
    with socket.socket(socket.AF_NETLINK, socket.SOCK_RAW, socket.NETLINK_ROUTE) as sock:
        # NLM_F_REQUEST | NLM_F_DUMP, AF_UNSPEC with the request's full
        # ifinfomsg, ifaddrmsg, rtmsg or ndmsg header.
        size = {RTM_GETLINK: 16, RTM_GETADDR: 8}.get(request, 12)
        sock.sendto(struct.pack("=IHHII", 16 + size, request, 0x301, 1, 0) + bytes(size), (0, 0))
        for _ in range(64):
            sock.settimeout(dbus_timeout(end))
            for kind, data in netlink_messages(sock):
                if kind == 3:  # NLMSG_DONE
                    if data and struct.unpack_from("=i", data)[0] != 0:
                        fail("changed")
                    return
                if kind == request - 2:
                    yield data
    fail("unavailable")


def kernel_address(data):
    family, prefix, flags, _, index = struct.unpack_from("=BBBBI", data)
    if family != socket.AF_INET:
        return None
    attrs = dict(attributes(data[8:]))
    raw = attrs.get(2, attrs.get(1))  # IFA_LOCAL, IFA_ADDRESS
    if raw is None:
        fail("changed")
    return index, str(ipaddress.IPv4Address(raw)), prefix, flags


def addresses(end):
    result = set()
    for data in dump(RTM_GETADDR, end):
        item = kernel_address(data)
        if item and not item[3] & 0x48:  # tentative or DAD failed
            result.add(item[:3])
    return result


def physical(name):
    if not re.fullmatch(r"[A-Za-z0-9_][A-Za-z0-9_.-]{0,14}", name):
        return None
    try:
        index = socket.if_nametoindex(name)
        path = SYSFS / "class/net" / name
        if (path / "device").exists() and int((path / "ifindex").read_text()) == index:
            return index
    except (OSError, ValueError):
        pass
    return None


def usable(entry):
    ip = ipaddress.IPv4Address(entry["address"])
    prefix = int(entry["prefix"])
    if ip.is_loopback or ip.is_multicast or ip.is_reserved or ip.is_unspecified:
        return False
    network = ipaddress.IPv4Network((ip, prefix), strict=False)
    return prefix >= 31 or ip not in (network.network_address, network.broadcast_address)
