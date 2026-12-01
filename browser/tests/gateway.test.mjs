import test from 'node:test';
import assert from 'node:assert/strict';
import http from 'node:http';
import net from 'node:net';
import { once } from 'node:events';
import { route, authority, upstream, createGateway, PI_ALIAS } from '../runtime/gateway.mjs';

test('only localhost and run hosts are routed; localhost means the Pi container', () => {
  for (const host of ['localhost', 'LOCALHOST', '[::1]', '::1']) assert.equal(route(host), PI_ALIAS, host);
  assert.equal(route('pithos-app'), 'pithos-app');
  const app = 'pithos-app-' + 'a1'.repeat(16);
  assert.equal(route(app), app);
  for (const host of ['example.com', 'router', 'pithos-postgres', 'pithos-app-xyz', 'pithos-app-' + 'a'.repeat(31),
    '127.0.0.1', '10.0.0.1', 'host.docker.internal', 'browser', '', undefined, null, 7]) {
    assert.equal(route(host), null, String(host));
  }
});

test('CONNECT authorities and absolute URLs are parsed strictly', () => {
  assert.deepEqual(authority('localhost:5001'), { host: 'localhost', port: 5001 });
  assert.deepEqual(authority('[::1]:443'), { host: '[::1]', port: 443 });
  for (const bad of ['localhost', 'localhost:0', 'localhost:65536', 'local host:80', 'a:b', ':80', 'x:80\r\n']) assert.equal(authority(bad), null, bad);
  assert.deepEqual(upstream('http://localhost:5000/a?b=1'), { host: PI_ALIAS, port: 5000, path: '/a?b=1' });
  assert.deepEqual(upstream('http://pithos-app/'), { host: 'pithos-app', port: 80, path: '/' });
  for (const bad of ['/relative', 'https://localhost/', 'http://user:pw@localhost/', 'http://example.com/', 'ftp://localhost/', 'not a url']) assert.equal(upstream(bad), null, bad);
});

async function listen(server) {
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  return server.address().port;
}

// The gateway's upstream DNS (pithos-app) is replaced by a loopback app.
function gatewayTo(appPort) {
  const seen = [];
  const gateway = createGateway({
    connect: (port, host, cb) => { seen.push(['connect', host, port]); return net.connect(appPort, '127.0.0.1', cb); },
    request: (options, cb) => { seen.push(['request', options.host, options.port]); return http.request({ ...options, host: '127.0.0.1', port: appPort }, cb); },
  });
  return { gateway, seen };
}

function proxied(proxyPort, path, headers = {}) {
  return new Promise((resolve, reject) => {
    const req = http.request({ host: '127.0.0.1', port: proxyPort, path, headers }, (res) => {
      let body = '';
      res.setEncoding('utf8');
      res.on('data', (d) => { body += d; });
      res.on('end', () => resolve({ status: res.statusCode, body, headers: res.headers }));
    });
    req.on('error', reject);
    req.end();
  });
}

test('absolute-form requests reach the app with the Host the browser asked for', async (t) => {
  const app = http.createServer((req, res) => res.end(`host=${req.headers.host} path=${req.url} proxy=${req.headers['proxy-connection'] ?? 'none'}`));
  const appPort = await listen(app);
  const { gateway, seen } = gatewayTo(appPort);
  const port = await listen(gateway);
  t.after(() => { app.close(); gateway.close(); });
  const ok = await proxied(port, 'http://localhost:5000/x?y=1', { host: 'localhost:5000', 'proxy-connection': 'keep-alive' });
  assert.equal(ok.status, 200);
  assert.equal(ok.body, 'host=localhost:5000 path=/x?y=1 proxy=none');
  assert.deepEqual(seen, [['request', PI_ALIAS, 5000]]);
  const refused = await proxied(port, 'http://example.com/');
  assert.equal(refused.status, 403);
  assert.match(refused.body, /only localhost and pithos-app/);
  assert.equal((await proxied(port, '/healthz')).status, 200);
  assert.equal((await proxied(port, '/other')).status, 403);
});

test('a missing app is explained, not hung', async (t) => {
  const gateway = createGateway({
    request: (options, cb) => http.request({ ...options, host: '127.0.0.1', port: 1 }, cb),
  });
  const port = await listen(gateway);
  t.after(() => gateway.close());
  const reply = await proxied(port, 'http://localhost:5999/');
  assert.equal(reply.status, 502);
  assert.match(reply.body, /bind the app to 0\.0\.0\.0/);
});

test('CONNECT tunnels to run hosts only', async (t) => {
  const echo = net.createServer((socket) => socket.pipe(socket));
  const appPort = await listen(echo);
  const { gateway, seen } = gatewayTo(appPort);
  const port = await listen(gateway);
  t.after(() => { echo.close(); gateway.close(); });
  const tunnel = async (target) => {
    const socket = net.connect(port, '127.0.0.1');
    await once(socket, 'connect');
    socket.write(`CONNECT ${target} HTTP/1.1\r\nHost: ${target}\r\n\r\n`);
    const [first] = await once(socket, 'data');
    return { socket, head: first.toString() };
  };
  const ok = await tunnel('localhost:5001');
  assert.match(ok.head, /^HTTP\/1\.1 200 /);
  ok.socket.write('ping');
  const [echoed] = await once(ok.socket, 'data');
  assert.equal(echoed.toString(), 'ping');
  ok.socket.destroy();
  assert.deepEqual(seen, [['connect', PI_ALIAS, 5001]]);
  for (const target of ['example.com:443', '127.0.0.1:22', 'host.docker.internal:2375']) {
    const refused = await tunnel(target);
    assert.match(refused.head, /^HTTP\/1\.1 403 /, target);
    refused.socket.destroy();
  }
});
