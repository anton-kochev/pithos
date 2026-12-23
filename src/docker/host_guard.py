"""Pithos host guard, run inside a guarded container's network namespace.

argv[1] picks the mode:
  discover  As the holder's own user: print what only the container can see,
            as JSON: the addresses Docker gives the host's names, the
            nameservers, and the default gateways.
  apply     As root with only NET_ADMIN: read {"v4": rules, "v6": rules} on
            stdin and load them with iptables-restore / ip6tables-restore,
            skipping a family with no rules.
            Exit 3 when the image has no iptables.
  probe     As the holder's own user, as Pi would be: read
            {"targets": [[host, port], ...]} on stdin and print the targets
            that accepted a TCP connection.
"""
import ipaddress
import json
import os
import shutil
import socket
import subprocess
import sys

NAMES = ('host.docker.internal', 'gateway.docker.internal')


def addresses(name):
    try:
        infos = socket.getaddrinfo(name, None, proto=socket.IPPROTO_TCP)
    except (socket.gaierror, UnicodeError):
        return []
    return sorted({info[4][0].split('%')[0] for info in infos})


def nameservers():
    found = []
    try:
        with open('/etc/resolv.conf') as handle:
            for line in handle:
                parts = line.split()
                if len(parts) >= 2 and parts[0] == 'nameserver':
                    found.append(parts[1].split('%')[0])
    except OSError:
        pass
    return found


def gateways():
    found = []
    try:
        with open('/proc/net/route') as handle:
            next(handle, None)
            for line in handle:
                fields = line.split()
                # Destination 0.0.0.0 with a gateway: a default route.
                if len(fields) > 2 and fields[1] == '00000000' and fields[2] != '00000000':
                    raw = int(fields[2], 16).to_bytes(4, sys.byteorder)
                    found.append(socket.inet_ntoa(raw))
    except (OSError, ValueError):
        pass
    zero = '0' * 32
    try:
        with open('/proc/net/ipv6_route') as handle:
            for line in handle:
                fields = line.split()
                if len(fields) > 4 and fields[0] == zero and fields[1] == '00' and fields[4] != zero:
                    found.append(str(ipaddress.IPv6Address(bytes.fromhex(fields[4]))))
    except (OSError, ValueError):
        pass
    return found


def subnets():
    found = set()
    try:
        with open('/proc/net/route') as handle:
            next(handle, None)
            for line in handle:
                fields = line.split()
                # Directly connected non-default subnet: Gateway 0.0.0.0,
                # non-zero Destination and Mask.
                if (
                    len(fields) > 7
                    and fields[1] != '00000000'
                    and fields[2] == '00000000'
                    and fields[7] != '00000000'
                ):
                    dest = socket.inet_ntoa(int(fields[1], 16).to_bytes(4, sys.byteorder))
                    mask = socket.inet_ntoa(int(fields[7], 16).to_bytes(4, sys.byteorder))
                    network = ipaddress.IPv4Network((dest, mask), strict=False)
                    if not network.is_loopback and not network.is_link_local:
                        found.add(str(network))
    except (OSError, ValueError):
        pass
    zero = '0' * 32
    try:
        with open('/proc/net/ipv6_route') as handle:
            for line in handle:
                fields = line.split()
                if len(fields) > 4 and fields[4] == zero:
                    prefix = int(fields[1], 16)
                    if 0 < prefix < 128:
                        dest = ipaddress.IPv6Address(bytes.fromhex(fields[0]))
                        network = ipaddress.IPv6Network((dest, prefix), strict=False)
                        if (
                            not network.is_loopback
                            and not network.is_link_local
                            and not network.is_multicast
                            and not network.is_unspecified
                        ):
                            found.add(str(network))
    except (OSError, ValueError):
        pass
    return sorted(found)


def discover():
    json.dump({
        'names': {name: addresses(name) for name in NAMES},
        'nameservers': nameservers(),
        'gateways': gateways(),
        'subnets': subnets(),
        'has_ipv6': os.path.exists('/proc/net/if_inet6'),
    }, sys.stdout)


def tool(name):
    found = shutil.which(name)
    if found:
        return found
    for directory in ('/usr/sbin', '/sbin'):
        path = os.path.join(directory, name)
        if os.access(path, os.X_OK):
            return path
    return None


def apply():
    rules = json.load(sys.stdin)
    commands = []
    for family, name in (('v4', 'iptables-restore'), ('v6', 'ip6tables-restore')):
        if not rules[family]:
            continue
        path = tool(name)
        if path is None:
            sys.exit(3)
        commands.append((path, rules[family]))
    for path, text in commands:
        loaded = subprocess.run([path], input=text.encode(), stdout=subprocess.DEVNULL,
                                stderr=subprocess.PIPE)
        if loaded.returncode != 0:
            sys.stderr.write(loaded.stderr.decode(errors='replace')[-2000:])
            sys.exit(4)


def probe():
    request = json.load(sys.stdin)
    reached = []
    for host, port in request['targets']:
        try:
            connection = socket.create_connection((host, port), timeout=2)
        except OSError:
            continue
        connection.close()
        reached.append([host, port])
    unrejected = []
    for host, port in request.get('reject_targets', []):
        try:
            connection = socket.create_connection((host, port), timeout=1)
        except TimeoutError:
            unrejected.append([host, port])
        except OSError:
            pass
        else:
            connection.close()
            unrejected.append([host, port])
    unresolved = [
        name for name in request.get('require_hosts', []) if not addresses(name)
    ]
    json.dump({
        'reached': reached,
        'unrejected': unrejected,
        'unresolved': unresolved,
    }, sys.stdout)


MODES = {'discover': discover, 'apply': apply, 'probe': probe}

if __name__ == '__main__':
    if len(sys.argv) != 2 or sys.argv[1] not in MODES:
        sys.exit(2)
    MODES[sys.argv[1]]()
