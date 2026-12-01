// Host-mode gateway: the one door from the dedicated host Chrome into the
// run's Docker network. Pithos's egress filter tunnels dotless hosts here
// (localhost, pithos-app, pithos-app-<hash>) and loopback ones (127.0.0.1,
// *.localhost) with CONNECT, so they never reach the Mac's own services;
// public sites leave from the Mac through that filter.
// `localhost` means the Pi container, as in headless mode, so an app keeps its
// own localhost origins (a secure context, CORS, OAuth redirects). Anything
// else is refused: this is not a general proxy.
import http from 'node:http';
import net from 'node:net';
import { pathToFileURL } from 'node:url';

export const PORT = 8080;
export const PI_ALIAS = 'pithos-app';
const APP_HOST = /^pithos-app-[0-9a-f]{32}$/;
const HOP = new Set(['connection', 'keep-alive', 'proxy-connection', 'proxy-authorization', 'te', 'trailer', 'upgrade']);

/** The run-network host for a requested host name, or null. */
export function route(host) {
  if (typeof host !== 'string') return null;
  const name = host.toLowerCase();
  if (name === 'localhost' || name === '[::1]' || name === '::1') return PI_ALIAS;
  if (name === PI_ALIAS || APP_HOST.test(name)) return name;
  return null;
}

/** Parse a CONNECT authority (`host:port`, `[::1]:port`). */
export function authority(value) {
  const match = /^(\[[0-9a-fA-F:]+\]|[A-Za-z0-9.-]+):([0-9]{1,5})$/.exec(String(value));
  if (!match) return null;
  const port = Number(match[2]);
  if (port < 1 || port > 65535) return null;
  return { host: match[1], port };
}

/** The upstream for an absolute-form request URL, or null. */
export function upstream(url) {
  let parsed;
  try { parsed = new URL(url); } catch { return null; }
  if (parsed.protocol !== 'http:' || parsed.username || parsed.password) return null;
  const host = route(parsed.hostname);
  if (!host) return null;
  return { host, port: Number(parsed.port || 80), path: parsed.pathname + parsed.search };
}

function headers(source) {
  const out = {};
  for (const [name, value] of Object.entries(source)) if (!HOP.has(name)) out[name] = value;
  return out;
}

function refuse(res, status, text) {
  res.writeHead(status, { 'content-type': 'text/plain; charset=utf-8', connection: 'close' });
  res.end(`Pithos gateway: ${text}\n`);
}

function unreachable(host, port) {
  return `nothing answered on ${host}:${port} in the run; bind the app to 0.0.0.0, not 127.0.0.1`;
}

const NOT_ROUTED = 'only localhost and pithos-app hosts are routed into the run';

export function createGateway({ connect = net.connect, request = http.request } = {}) {
  const server = http.createServer((req, res) => {
    if (req.url === '/healthz') return refuse(res, 200, 'ready');
    const target = upstream(req.url);
    if (!target) return refuse(res, 403, NOT_ROUTED);
    // The app sees the Host the browser asked for, e.g. localhost:5000.
    const forward = request({ host: target.host, port: target.port, method: req.method, path: target.path, headers: headers(req.headers) }, (reply) => {
      res.writeHead(reply.statusCode ?? 502, headers(reply.headers));
      reply.pipe(res);
    });
    forward.on('error', () => { if (!res.headersSent) refuse(res, 502, unreachable(target.host, target.port)); else res.destroy(); });
    req.pipe(forward);
  });
  // Chrome tunnels https and WebSockets with CONNECT.
  server.on('connect', (req, socket, head) => {
    const target = authority(req.url);
    const host = target && route(target.host);
    if (!target || !host) {
      socket.end(`HTTP/1.1 403 Forbidden\r\nconnection: close\r\n\r\nPithos gateway: ${NOT_ROUTED}\n`);
      return;
    }
    const tunnel = connect(target.port, host, () => {
      socket.write('HTTP/1.1 200 Connection Established\r\n\r\n');
      if (head?.length) tunnel.write(head);
      tunnel.pipe(socket);
      socket.pipe(tunnel);
    });
    tunnel.on('error', () => socket.end(`HTTP/1.1 502 Bad Gateway\r\nconnection: close\r\n\r\nPithos gateway: ${unreachable(host, target.port)}\n`));
    socket.on('error', () => tunnel.destroy());
  });
  // A plain-HTTP upgrade in absolute form (Chrome itself uses CONNECT).
  server.on('upgrade', (req, socket, head) => {
    const target = upstream(req.url);
    if (!target) { socket.end(`HTTP/1.1 403 Forbidden\r\nconnection: close\r\n\r\n`); return; }
    const tunnel = connect(target.port, target.host, () => {
      const lines = [`${req.method} ${target.path} HTTP/1.1`];
      for (let i = 0; i < req.rawHeaders.length; i += 2) {
        if (req.rawHeaders[i].toLowerCase() !== 'proxy-connection' && req.rawHeaders[i].toLowerCase() !== 'proxy-authorization') lines.push(`${req.rawHeaders[i]}: ${req.rawHeaders[i + 1]}`);
      }
      tunnel.write(lines.join('\r\n') + '\r\n\r\n');
      if (head?.length) tunnel.write(head);
      tunnel.pipe(socket);
      socket.pipe(tunnel);
    });
    tunnel.on('error', () => socket.end(`HTTP/1.1 502 Bad Gateway\r\nconnection: close\r\n\r\n`));
    socket.on('error', () => tunnel.destroy());
  });
  server.headersTimeout = 10000;
  server.requestTimeout = 0;
  server.keepAliveTimeout = 5000;
  server.maxConnections = 256;
  return server;
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  process.umask(0o077);
  for (const event of ['uncaughtException', 'unhandledRejection']) {
    process.on(event, () => { console.error('Pithos gateway failed; details suppressed'); process.exit(1); });
  }
  process.on('SIGTERM', () => process.exit(143));
  process.on('SIGINT', () => process.exit(130));
  createGateway().listen(PORT, '0.0.0.0', () => console.log('Pithos gateway ready'));
}
