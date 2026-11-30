// Bundled Chrome reference writer. Brokkr supervises the whole Node child.
const puppeteer = require('puppeteer');
const path = require('path');
const fs = require('fs');
const { spawn } = require('child_process');
const { once } = require('events');
const { pathToFileURL } = require('url');
const policy = require('./capture-policy.json');

const htmlPath = process.argv[2];
const pngPath = process.argv[3];
const jsonPath = process.argv[4];
const viewportWidth = parseInt(process.argv[5], 10);
const maxLayoutBytes = Number(process.argv[6]);

if (
  !htmlPath ||
  !pngPath ||
  !jsonPath ||
  !Number.isInteger(viewportWidth) ||
  viewportWidth < 1 ||
  !Number.isSafeInteger(maxLayoutBytes) ||
  maxLayoutBytes < 2
) {
  console.error('Usage: node capture.js <html> <png> <json> <width> <layout-byte-limit>');
  process.exit(1);
}

// A private stderr marker. Brokkr reads the last marker for a wall timeout
// and omits these lines from ordinary diagnostics.
function capturePhase(phase) {
  console.error(`brokkr capture phase: ${phase}`);
}

async function capture(browser) {
  capturePhase('setting up the page');
  const page = await browser.newPage();
  await page.setViewport({ width: viewportWidth, height: policy.VIEWPORT_HEIGHT.default });
  // Fixtures can depend on scripts and subresources to produce the layout.
  // Changing either requires a fixture policy and deliberate recaptures.
  capturePhase('navigating');
  // 30s: multi-MB data-URI emails get close to the old 10s budget.
  await page.goto(pathToFileURL(htmlPath).href, { waitUntil: 'networkidle0', timeout: policy.NAVIGATION_TIMEOUT.default });
  // networkidle0 does not cover data-URI @font-face decoding; without
  // this the measurement pass can run against fallback-font geometry.
  capturePhase('waiting for fonts');
  await page.evaluate(() => document.fonts.ready.then(() => true));

  capturePhase('reading layout');
  const layout = await page.evaluate((maxBytes) => {
    const results = [];
    const encoder = new TextEncoder();
    let bytes = 2; // The opening and closing brackets.
    const stack = [{ next: document.documentElement, parentPath: '', counts: new Map() }];
    while (stack.length) {
      const frame = stack[stack.length - 1];
      const node = frame.next;
      if (!node) {
        stack.pop();
        continue;
      }
      frame.next = node.nextElementSibling;
      // Even hidden siblings occupy a path index.
      const sibIdx = frame.counts.get(node.tagName) || 0;
      frame.counts.set(node.tagName, sibIdx + 1);
      const cs = window.getComputedStyle(node);
      const tag = node.tagName.toLowerCase();
      if (cs.display === 'none') continue;

      const nodePath = frame.parentPath ? `${frame.parentPath}>${tag}[${sibIdx}]` : tag;
      const rect = node.getBoundingClientRect();

      const row = JSON.stringify({
        path: nodePath,
        tag,
        x: Math.round(rect.left * 10) / 10,
        y: Math.round(rect.top * 10) / 10,
        w: Math.round(rect.width * 10) / 10,
        h: Math.round(rect.height * 10) / 10,
      });
      bytes += encoder.encode(row).length + (results.length ? 1 : 0);
      if (bytes > maxBytes) throw new Error(`Chrome layout exceeds the ${maxBytes}-byte limit`);
      results.push(row);

      if (node.firstElementChild) {
        stack.push({ next: node.firstElementChild, parentPath: nodePath, counts: new Map() });
      }
    }
    return {
      json: `[${results.join(',')}]`,
      count: results.length,
      bodyHeight: document.body.scrollHeight,
    };
  }, maxLayoutBytes);

  // Request the pixels immediately after the layout. These browser
  // operations still allow fixture animation or script work between them.
  // A shared frame needs a policy for animations and script work that
  // also preserves the full-page screenshot at the measurement viewport.
  capturePhase('taking the screenshot');
  const png = await page.screenshot({ type: 'png', fullPage: true });

  // Record the browser build and viewport so changes can be attributed.
  // Exact input provenance needs the resources and fonts Chrome used.
  capturePhase('reading browser metadata');
  const meta = {
    browser: await browser.version(),
    puppeteer: require('puppeteer/package.json').version,
    viewport: page.viewport(),
    timestamp: new Date().toISOString(),
  };
  return { layout, png, meta };
}

async function main() {
  capturePhase('launching Chrome');
  const executable = puppeteer.executablePath();
  const args = puppeteer.defaultArgs({
    headless: 'new',
    userDataDir: path.resolve(path.dirname(jsonPath), 'chrome-profile'),
    // Preserve capture on hosts without a usable Chrome sandbox. Use only
    // trusted fixture HTML here, since page scripts and network stay enabled.
    args: ['--no-sandbox', '--disable-setuid-sandbox'],
  });
  args.push('--remote-debugging-pipe');
  // Puppeteer's high-level launch detaches Chrome into another group. Keep
  // the same launch flags and DevTools pipe inside brokkr's supervised group.
  const chrome = spawn(executable, args, {
    detached: false,
    stdio: ['ignore', 'ignore', 'ignore', 'pipe', 'pipe'],
  });
  try {
    await once(chrome, 'spawn');
  } catch (error) {
    if (error.code === 'ENOENT') {
      throw new Error(`Could not find Chrome at ${executable}`, { cause: error });
    }
    throw error;
  }
  const exited = once(chrome, 'exit');
  const [, , , pipeWrite, pipeRead] = chrome.stdio;
  let browser;
  let captured;
  try {
    // PipeTransport is exported by the bundled, pinned Puppeteer package.
    const transport = new puppeteer.PipeTransport(pipeWrite, pipeRead);
    browser = await puppeteer.connect({ transport });
    await browser.waitForTarget((target) => target.type() === 'page', { timeout: policy.TARGET_TIMEOUT.default });
    captured = await capture(browser);
  } finally {
    capturePhase('closing Chrome');
    try {
      if (browser) await browser.close();
      else chrome.kill('SIGKILL');
    } catch (error) {
      chrome.kill('SIGKILL');
      if (captured) throw error;
      console.error('Closing Chrome after capture failure:', error);
    } finally {
      try {
        await exited;
      } finally {
        pipeWrite.destroy();
        pipeRead.destroy();
      }
    }
  }

  // Reap Chrome before writing the capture files.
  capturePhase('writing capture artifacts');
  const { layout, png, meta } = captured;
  fs.mkdirSync(path.dirname(jsonPath), { recursive: true });
  fs.writeFileSync(jsonPath, layout.json);
  fs.mkdirSync(path.dirname(pngPath), { recursive: true });
  fs.writeFileSync(pngPath, png);
  const metaPath = path.join(path.dirname(jsonPath), 'chrome.meta.json');
  fs.writeFileSync(metaPath, JSON.stringify(meta, null, 2) + '\n');
  console.error(`Extracted ${layout.count} elements`);
  console.error(`Screenshot: ${layout.bodyHeight}px`);
}

main().catch((error) => {
  console.error(error);
  process.exitCode = 1;
});
