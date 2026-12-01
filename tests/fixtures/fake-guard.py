#!/usr/bin/python3
"""Answer the Pithos host guard's Docker calls for a fake Docker engine.

A fake `docker` shell script runs this first with its own arguments and
handles the call itself only on exit status 100 (not a guard call); a Python
fake calls `handle` in-process instead. Holder liveness is a marker
file next to this script, so `container inspect` sees the holder until Pithos
closes its stdin. The probe never reaches anything: the fake engine has no
network.
"""
import hashlib
import json
import os
import sys


def handle(argv):
    """The exit status for a guard call, or None when it is not one."""
    args = argv[1:]
    # The broker passes its engine selection first.
    while len(args) >= 2 and args[0] in ('--host', '--config'):
        args = args[2:]
    state = os.path.join(os.path.dirname(os.path.realpath(argv[0])), 'fake-guard-state')
    os.makedirs(state, exist_ok=True)

    def holder(name):
        return name.startswith('pithos-guard-') or name.endswith('-net')

    def marker(name):
        return os.path.join(state, name)

    def option(flag):
        return args[args.index(flag) + 1] if flag in args[:-1] else None

    if args[:1] == ['run'] and option('--entrypoint') == '/bin/cat':
        name = option('--name')
        with open(marker(name), 'w') as handle_file:
            handle_file.write(json.dumps(args))
        # A record that outlives the holder, for tests that check its options.
        holders = os.path.join(os.path.dirname(state), 'fake-guard-holders')
        os.makedirs(holders, exist_ok=True)
        with open(os.path.join(holders, name), 'w') as record:
            record.write(json.dumps(args))
        try:
            sys.stdin.read()
        finally:
            os.unlink(marker(name))
        return 0
    if args[:1] == ['run'] and '--cap-add=NET_ADMIN' in args:
        rules = sys.stdin.read()
        # The rules a holder got, for tests that check which ports it allows.
        target = option('--network') or ''
        records = os.path.join(os.path.dirname(state), 'fake-guard-rules')
        os.makedirs(records, exist_ok=True)
        with open(os.path.join(records, target[len('container:'):]), 'w') as record:
            record.write(rules)
        return 0
    if (args[:3] == ['container', 'inspect', '--format'] and len(args) == 5
            and args[3] in ('{{.Id}} {{.State.Running}}', '{{.Id}}') and holder(args[4])):
        if not os.path.exists(marker(args[4])):
            return 1
        ident = hashlib.sha256(args[4].encode()).hexdigest()
        print(ident + (' true' if 'Running' in args[3] else ''))
        return 0
    if args[:2] == ['exec', '-i'] and len(args) > 3 and holder(args[2]):
        if args[-1] == 'discover':
            print(json.dumps({
                'names': {'host.docker.internal': ['192.0.2.254'], 'gateway.docker.internal': []},
                'nameservers': [],
                'gateways': [],
            }))
        elif args[-1] == 'probe':
            sys.stdin.read()
            print(json.dumps({'reached': []}))
        return 0
    if args[:2] == ['rm', '-f'] and len(args) == 3 and holder(args[2]):
        return 0
    return None


if __name__ == '__main__':
    code = handle(sys.argv)
    sys.exit(100 if code is None else code)
