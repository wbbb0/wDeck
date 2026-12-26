"""WS-Discovery for local computers. Embedded alongside avahi.py."""
import http.client
import queue
import re
import selectors
import socket
import subprocess
import threading
import time
import uuid
import xml.etree.ElementTree as xml

ADDRESS = "http://schemas.xmlsoap.org/ws/2004/08/addressing"
DISCOVERY = "http://schemas.xmlsoap.org/ws/2005/04/discovery"
PUBLICATION = "http://schemas.microsoft.com/windows/pub/2005/07"
TRANSFER = "http://schemas.xmlsoap.org/ws/2004/09/transfer"
MULTICAST = ("239.255.255.250", 3702)
MAX_XML = 32768


def envelope(action, to, token, body=""):
    return (f'<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope" '
            f'xmlns:a="{ADDRESS}" xmlns:d="{DISCOVERY}" xmlns:p="{PUBLICATION}">'
            f'<s:Header><a:Action>{action}</a:Action><a:MessageID>{token}</a:MessageID>'
            f'<a:To>{to}</a:To><a:ReplyTo><a:Address>{ADDRESS}/role/anonymous</a:Address>'
            f'</a:ReplyTo></s:Header><s:Body>{body}</s:Body></s:Envelope>').encode()


def response(data, token, action):
    if len(data) > MAX_XML or b"<!" in data or b"\0" in data:
        return None
    try:
        root = xml.fromstring(data.decode("utf-8"))
    except (xml.ParseError, ValueError):
        return None
    if (root.findtext(f"./*/{{{ADDRESS}}}RelatesTo") == token
            and root.findtext(f"./*/{{{ADDRESS}}}Action") == action):
        return root


def computer(data, token, source):
    root = response(data, token, DISCOVERY + "/ProbeMatches")
    if root is None:
        return None
    for match in root.iter(f"{{{DISCOVERY}}}ProbeMatch"):
        types = match.findtext(f"{{{DISCOVERY}}}Types") or ""
        if not any(t.split(":")[-1] == "Computer" for t in types.split()):
            continue
        endpoint = match.findtext(f"{{{ADDRESS}}}EndpointReference/{{{ADDRESS}}}Address") or ""
        if not re.fullmatch(r"urn:uuid:[a-fA-F0-9-]{36}", endpoint):
            continue
        # Never follow an advertised host, port, redirect or arbitrary path.
        for url in (match.findtext(f"{{{DISCOVERY}}}XAddrs") or "").split():
            prefix = f"http://{source}:5357/"
            if url.startswith(prefix) and re.fullmatch(r"[a-fA-F0-9-]{36}/?", url[len(prefix):]):
                return endpoint, "/" + url[len(prefix):]
        return endpoint, None


def computer_name(source, endpoint, path):
    if not path:
        return ""
    token = uuid.uuid4().urn
    client = http.client.HTTPConnection(source, 5357, timeout=0.65)
    try:
        client.request("POST", path, envelope(TRANSFER + "/Get", endpoint, token),
                       {"Content-Type": "application/soap+xml; charset=utf-8"})
        reply = client.getresponse()
        if reply.status == 200:
            root = response(reply.read(MAX_XML + 1), token, TRANSFER + "/GetResponse")
            if root is not None:
                name = root.findtext(f".//{{{PUBLICATION}}}Computer") or ""
                return display_text(name.partition("/")[0])
    except (OSError, http.client.HTTPException, ValueError):
        pass
    finally:
        client.close()
    return ""


def local_links():
    data = subprocess.check_output(["/usr/bin/ip", "-j", "-4", "address", "show", "up"],
                                   timeout=0.6, stderr=subprocess.DEVNULL)
    for link in json.loads(data):
        flags = link["flags"]
        if "MULTICAST" not in flags or "POINTOPOINT" in flags or "LOOPBACK" in flags:
            continue
        for addr in link["addr_info"]:
            if addr["family"] == "inet":
                yield ipaddress.IPv4Interface((addr["local"], addr["prefixlen"]))


def probe_computers(jobs, deadline):
    token = uuid.uuid4().urn
    probe = envelope(DISCOVERY + "/Probe", "urn:schemas-xmlsoap-org:ws:2005:04:discovery",
                     token, "<d:Probe><d:Types>p:Computer</d:Types></d:Probe>")
    seen = set()
    with selectors.DefaultSelector() as poll:
        for link in local_links():
            sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
            try:
                sock.bind((str(link.ip), 0))
                sock.setsockopt(socket.IPPROTO_IP, socket.IP_MULTICAST_TTL, 1)
                sock.setsockopt(socket.IPPROTO_IP, socket.IP_MULTICAST_IF, link.ip.packed)
                sock.setblocking(False)
                sock.sendto(probe, MULTICAST)
                poll.register(sock, selectors.EVENT_READ, link)
            except OSError:
                sock.close()
            if len(poll.get_map()) == 8:
                break
        if not poll.get_map():
            return False
        retry = time.monotonic() + 0.55
        remaining = 4 * LIMIT
        while remaining and len(seen) < LIMIT and time.monotonic() < deadline:
            if time.monotonic() >= retry:
                retry = float("inf")
                for key in poll.get_map().values():
                    try:
                        key.fileobj.sendto(probe, MULTICAST)
                    except OSError:
                        pass
            for key, _ in poll.select(max(0, min(retry, deadline) - time.monotonic())):
                if remaining <= 0:
                    break
                remaining -= 1
                try:
                    data, (source, _) = key.fileobj.recvfrom(MAX_XML + 1)
                except OSError:
                    continue
                ip = ipaddress.IPv4Address(source)
                link = key.data
                if (ip in seen or ip not in link.network or ip.is_loopback or ip.is_multicast
                        or ip in (link.ip, link.network.broadcast_address, link.network.network_address)):
                    continue
                device = computer(data, token, source)
                if device and len(seen) < LIMIT:
                    seen.add(ip)
                    jobs.put_nowait((source, *device))
        for key in poll.get_map().values():
            key.fileobj.close()
        return True


def merge_services(advertised, computers):
    services = {(row[0], row[1]): row for row in advertised}
    for ip, name in computers.items():
        key = (ip, 445)
        if key in services:
            _, _, original, details = services[key]
            services[key] = (ip, 445, original or name, details)
        elif len(services) < LIMIT:
            services[key] = (ip, 445, name, "")
    return list(services.values())[:LIMIT]


def discover():
    # Keep both providers within one deadline. The one-shot helper owns all
    # sockets and workers, including stalled metadata requests on cancellation.
    deadline = time.monotonic() + 4.35
    jobs = queue.Queue(LIMIT)
    results = queue.Queue(LIMIT)
    available = threading.Event()

    def browse():
        try:
            if probe_computers(jobs, deadline - 0.85):
                available.set()
        except (OSError, ValueError, subprocess.SubprocessError):
            pass

    def verify():
        while time.monotonic() < deadline:
            source, endpoint, path = jobs.get()
            try:
                # A WSD computer may not offer file sharing. No SMB login.
                with socket.create_connection((source, 445), timeout=0.4):
                    pass
            except OSError:
                continue
            results.put_nowait((source, computer_name(source, endpoint, path)))

    threading.Thread(target=browse, daemon=True).start()
    for _ in range(4):
        threading.Thread(target=verify, daemon=True).start()
    try:
        import dbus
        try:
            services = dns_sd()
            available.set()
        except dbus.DBusException:
            services = []
    except (ImportError, OSError, ValueError):
        services = []
    time.sleep(max(0, deadline - time.monotonic()))
    computers = {}
    while not results.empty():
        ip, name = results.get_nowait()
        computers[ip] = name
    if not available.is_set() and not computers:
        raise SystemExit(1)
    return merge_services(services, computers)


if __name__ == "__main__":
    print(json.dumps(discover(), ensure_ascii=False, separators=(",", ":")))
