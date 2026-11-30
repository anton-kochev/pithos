"""A minimal Chrome on the --remote-debugging-pipe protocol, for bridge tests.

Reads NUL-terminated CDP JSON on fd 3, writes on fd 4, and appends every
message it receives to the log file named by argv[1]. One human tab, HUMAN,
exists from the start; tabs created over CDP are PI-1, PI-2, ... Like Chrome,
it announces a created tab before the reply that names it.
"""
import json
import os
import sys

log = open(sys.argv[1], 'a', buffering=1)
auto_attach = False
created = []


def send(message):
    os.write(4, json.dumps(message).encode() + b'\0')


def reply(request, result):
    message = {'id': request['id'], 'result': result}
    if 'sessionId' in request:
        message['sessionId'] = request['sessionId']
    send(message)


def attached(target, url, waiting):
    send({'method': 'Target.attachedToTarget', 'params': {
        'sessionId': 'S-' + target,
        'targetInfo': {'targetId': target, 'type': 'page', 'url': url, 'attached': True},
        'waitingForDebugger': waiting,
    }})


def handle(request):
    global auto_attach
    method = request.get('method')
    params = request.get('params', {})
    if method == 'Browser.getVersion':
        return reply(request, {'product': 'FakeChrome/1'})
    if method == 'Browser.close':
        reply(request, {})
        sys.exit(0)
    if method == 'Runtime.evaluate' and params.get('expression') == 'fake:quit':
        sys.exit(0)
    if method == 'Target.setAutoAttach' and 'sessionId' not in request:
        auto_attach = bool(params.get('autoAttach'))
        if auto_attach:
            attached('HUMAN', 'https://bank.example/', True)
        return reply(request, {})
    if method == 'Target.createTarget':
        target = 'PI-%d' % (len(created) + 1)
        created.append(target)
        if auto_attach:
            attached(target, params.get('url', 'about:blank'), True)
        return reply(request, {'targetId': target})
    if method == 'Target.getTargets':
        infos = [{'targetId': 'HUMAN', 'type': 'page', 'url': 'https://bank.example/', 'attached': False}]
        infos += [{'targetId': t, 'type': 'page', 'url': 'about:blank', 'attached': True} for t in created]
        infos.append({'targetId': 'BROWSER', 'type': 'browser', 'url': '', 'attached': True})
        return reply(request, {'targetInfos': infos})
    return reply(request, {})


buffer = b''
while True:
    chunk = os.read(3, 65536)
    if not chunk:
        sys.exit(0)
    buffer += chunk
    while b'\0' in buffer:
        frame, buffer = buffer.split(b'\0', 1)
        request = json.loads(frame)
        log.write(json.dumps(request) + '\n')
        handle(request)
