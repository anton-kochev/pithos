import { open } from 'node:fs/promises';
import { isAbsolute } from 'node:path';

const METADATA = new URL('./browser.json', import.meta.url);
const MAX_BYTES = 64 * 1024;

async function readMetadata(file) {
  const handle = await open(file, 'r');
  try {
    const stat = await handle.stat();
    if (!stat.isFile() || stat.size > MAX_BYTES) throw new Error('invalid metadata');
    // Bound the actual read as well as the size check: the file may grow after stat.
    const buffer = Buffer.alloc(MAX_BYTES);
    let length = 0;
    while (length < MAX_BYTES) {
      const { bytesRead } = await handle.read(buffer, length, MAX_BYTES - length, null);
      if (bytesRead === 0) break;
      length += bytesRead;
    }
    if ((await handle.stat()).size > MAX_BYTES) throw new Error('invalid metadata');
    const json = new TextDecoder('utf-8', { fatal: true }).decode(buffer.subarray(0, length));
    return validate(JSON.parse(json));
  } finally {
    await handle.close();
  }
}

function validate(metadata) {
  if (!metadata || typeof metadata !== 'object' || Array.isArray(metadata) || metadata.version !== 2) {
    throw new Error('invalid metadata');
  }
  const fields = metadata.mode === 'host' ? 'mode,profile,version' : 'mode,version';
  if (Object.keys(metadata).sort().join() !== fields
    || !['headless', 'host'].includes(metadata.mode)
    || (metadata.mode === 'host' && (typeof metadata.profile !== 'string' || !isAbsolute(metadata.profile)))) {
    throw new Error('invalid metadata');
  }
  return metadata;
}

function displayPath(value) {
  // Host filenames may contain terminal escape sequences, newlines and C1 controls.
  return value.replace(/[\u0000-\u001f\u007f-\u009f]/g,
    (char) => '\\u' + char.charCodeAt(0).toString(16).padStart(4, '0'));
}

// The override is a test seam; normal launches use this run's sibling metadata.
export function createExtension({ metadataPath = METADATA } = {}) {
  return function register(pi) {
    pi.registerCommand('browser', {
      description: 'Show which browser this run gives Pi',
      async handler(args, ctx) {
        if (!ctx.hasUI) return;
        if (args.trim()) {
          ctx.ui.notify('Usage: /browser (no arguments)', 'info');
          return;
        }
        let metadata;
        try {
          metadata = await readMetadata(metadataPath);
        } catch {
          ctx.ui.notify('Browser information is unavailable for this run.', 'error');
          return;
        }
        if (metadata.mode === 'headless') {
          ctx.ui.notify('This run gives Pi headless Chromium in a sandboxed container; there is no window to watch.\nRestart with pithos --browser=host to have Pi drive a Chrome window on this Mac.', 'info');
          return;
        }
        ctx.ui.notify(`Pi drives a separate Chrome window on this Mac.\nProfile: ${displayPath(metadata.profile)}\nSign-ins there persist across runs; your everyday Chrome is untouched.`, 'info');
      },
    });
  };
}

export default createExtension();
