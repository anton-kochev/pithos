import { readFile, writeFile, mkdir, rm } from 'node:fs/promises';
import { WebSocket } from 'ws';
import { validateSettings, sandboxVerified, launchOptions } from './security.mjs';
import { createRpcGateway } from './rpc.mjs';
import { armAuthenticators } from './authenticator.mjs';

delete process.env.DEBUG;
delete process.env.PWDEBUG;
process.umask(0o077);
const { chromium } = await import('playwright');
let browserServer;
let supervisor;
let rpc;
let stopping = false;
let stage = 'configuration';
const readyFile = '/tmp/pithos-browser-ready';
async function stop(code) {
  if (stopping) return;
  stopping = true;
  await rm(readyFile,{force:true}).catch(()=>{});
  const deadline=setTimeout(()=>process.exit(code),5000);
  await rpc?.close();
  await supervisor?.close().catch(()=>{});
  await browserServer?.close().catch(()=>{});
  clearTimeout(deadline);
  process.exit(code);
}
// Unhandled async failures may contain endpoint URLs; never let Node dump them.
for (const event of ['uncaughtException','unhandledRejection']) {
  process.on(event,()=>{console.error('Browser runtime failed; details suppressed');void stop(1);});
}
process.on('SIGINT',()=>void stop(130));
process.on('SIGTERM',()=>void stop(143));
async function rejectsRpc(token,headers={}) {
  return new Promise(resolve=>{
    const ws = new WebSocket(`ws://127.0.0.1:3000/${token}`,{headers,handshakeTimeout:2000});
    ws.on('open',()=>{ws.close();resolve(false);});
    ws.on('unexpected-response',(_req,res)=>{res.resume();resolve(res.statusCode === 400 || res.statusCode === 404 || res.statusCode === 403);ws.terminate();});
    ws.on('error',()=>resolve(false));
  });
}
try {
  if (process.getuid() === 0) throw new Error('Non-root required');
  const settings = validateSettings(JSON.parse(await readFile('/run/pithos-browser/server.json','utf8')));
  await mkdir('/tmp/browser-home',{mode:0o700,recursive:true});
  process.env.HOME='/tmp/browser-home';
  delete process.env.DISPLAY;
  stage='sandbox';
  browserServer=await chromium.launchServer(launchOptions());
  browserServer.on('close',()=>{if(!stopping){console.error('Browser process exited');void stop(1);}});
  rpc=createRpcGateway({capability:settings.capability,upstream:browserServer.wsEndpoint()});
  await new Promise((resolve,reject)=>{rpc.server.once('error',reject);rpc.server.listen(3000,'0.0.0.0',resolve);});
  rpc.server.on('error',()=>void stop(1));
  rpc.server.on('close',()=>{if(!stopping)void stop(1);});
  // Verification uses only an internal diagnostics page, not a public website.
  const browser=await chromium.connect(`ws://127.0.0.1:3000/${settings.capability}`,{timeout:10000});
  const page=await browser.newPage();
  await page.goto('chrome://sandbox',{timeout:10000});
  if(!sandboxVerified(await page.locator('body').innerText({timeout:5000}))) throw new Error('Effective sandbox unavailable');
  await browser.close();
  // Arm every tab with a virtual passkey authenticator; see authenticator.mjs.
  // This connection stays on loopback, behind no capability, for the run.
  stage='authenticator';
  supervisor=await chromium.connect(browserServer.wsEndpoint(),{timeout:10000});
  supervisor.on('disconnected',()=>{if(!stopping){console.error('Browser authenticator connection lost');void stop(1);}});
  await armAuthenticators(await supervisor.newBrowserCDPSession());
  stage='rpc authentication';
  const wrong=(settings.capability === '0'.repeat(64) ? '1' : '0').repeat(64);
  if(!await rejectsRpc(wrong) || !await rejectsRpc(settings.capability,{Origin:'https://invalid.example'})) throw new Error('RPC authentication failed');
  const discovery=await fetch('http://127.0.0.1:3000/json',{signal:AbortSignal.timeout(2000)});
  if(discovery.status !== 404 || await discovery.text() !== '') throw new Error('RPC discovery exposed');
  await writeFile(readyFile,'sandbox-and-rpc-verified\n',{mode:0o600});
  console.log('Browser ready (headless); sandbox and RPC checks passed');
} catch {
  // Playwright launch/connection errors include capability URLs. Never dump them.
  console.error(`Browser startup failed at ${stage}; no privilege or local-browser fallback`);
  await stop(1);
}
