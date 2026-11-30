// Probe the installed bundle or install the browser pinned by Puppeteer.
const fs = require('node:fs');
const path = require('node:path');
const { createRequire } = require('node:module');
const manifest = require('./package.json');

switch (process.argv[2]) {
  case 'packages':
    for (const dependency of Object.keys(manifest.dependencies)) {
      fs.statSync(path.join(__dirname, 'node_modules', dependency));
      require(dependency);
    }
    break;
  case 'browser': {
    const executable = require('puppeteer').executablePath();
    try {
      fs.accessSync(executable, fs.constants.X_OK);
      console.log(JSON.stringify(fs.statSync(executable).isFile() ? executable : null));
    } catch (error) {
      if (error.code !== 'ENOENT' && error.code !== 'EACCES' && error.code !== 'ENOTDIR') throw error;
      console.log('null');
    }
    break;
  }
  case 'install-browser': {
    const fromPuppeteer = createRequire(require.resolve('puppeteer/package.json'));
    const { Browser, install } = fromPuppeteer('@puppeteer/browsers');
    const puppeteer = require('puppeteer').default;
    install({
      browser: Browser.CHROME,
      buildId: puppeteer.browserVersion,
      cacheDir: puppeteer.configuration.cacheDirectory,
    }).then(
      (browser) => console.log(JSON.stringify(browser.executablePath)),
      (error) => {
        console.error(error);
        process.exitCode = 1;
      },
    );
    break;
  }
  default:
    throw new Error('unknown litehtml runtime action');
}
