import test from 'node:test';
import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';

// The bridge's CDP policy must keep pace with the pinned Playwright: every
// method its Chromium driver sends is allowed, or refused on purpose below.
const REFUSED_ON_PURPOSE = new Set([
  'Browser.grantPermissions', // camera, microphone, location: the human decides
  'Browser.setDockTile', // launchApp only
  'DOM.setFileInputFiles', // host files into a page
  'Target.attachToBrowserTarget', // a browser-wide session past tab ownership
  'Target.createBrowserContext', // contexts would escape the download policy
  'Target.disposeBrowserContext',
]);

const policy = JSON.parse(await readFile(new URL('../host/cdp-policy.json', import.meta.url), 'utf8'));
// Mirrors policy.rs: listed methods, or a page-scoped domain minus denials.
const allowed = (method) => {
  const [domain] = method.split('.');
  return !policy.deny.includes(method) && (policy.methods.includes(method)
    || (policy.domains.includes(domain) && !['Browser', 'Target'].includes(domain)));
};

async function chromiumMethods() {
  // Not an exported subpath; read the pinned file directly.
  const bundle = await readFile(new URL('../node_modules/playwright-core/lib/coreBundle.js', import.meta.url), 'utf8');
  const parts = bundle.split(/\n\/\/ (packages\/[^\n]+)\n/);
  const methods = new Set();
  for (let i = 1; i < parts.length; i += 2) {
    if (!parts[i].includes('/server/chromium/')) continue;
    for (const match of parts[i + 1].matchAll(/\.(?:send|_sendMayFail|sendMayFail)\(\s*["']([A-Z][A-Za-z]+\.[a-zA-Z]+)["']/g)) methods.add(match[1]);
  }
  return methods;
}

test('every CDP method the pinned Playwright sends is allowed or refused on purpose', async () => {
  const methods = await chromiumMethods();
  assert.ok(methods.size > 80, `scanner found only ${methods.size} methods; bundle layout changed?`);
  const unexpected = [...methods].filter((method) => !allowed(method) && !REFUSED_ON_PURPOSE.has(method)).sort();
  assert.deepEqual(unexpected, []);
  for (const method of REFUSED_ON_PURPOSE) assert.equal(allowed(method), false, method);
});

test('the policy file is sorted, unique and limited to real domains', () => {
  for (const list of [policy.domains, policy.methods, policy.sessionless, policy.deny]) {
    assert.deepEqual(list, [...new Set(list)].sort());
  }
  for (const method of [...policy.methods, ...policy.sessionless, ...policy.deny]) assert.match(method, /^[A-Z][A-Za-z]+\.[a-z][A-Za-z]+$/);
  // Session-less page-domain methods must be allowed at all, and few.
  for (const method of policy.sessionless) assert.ok(allowed(method) && !['Browser', 'Target'].includes(method.split('.')[0]), method);
  assert.ok(!policy.domains.includes('Browser') && !policy.domains.includes('Target'));
});
