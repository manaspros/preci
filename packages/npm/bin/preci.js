#!/usr/bin/env node
'use strict';

const { spawn } = require('node:child_process');
const fs = require('node:fs');
const os = require('node:os');

const { binaryPath, install, report } = require('../install.js');

async function main() {
  if (!fs.existsSync(binaryPath)) {
    try {
      await install();
    } catch (error) {
      report(error);
      return 1;
    }
  }
  return run();
}

// Runs preci and answers with its exit code, or 128 plus the signal that ended it.
function run() {
  return new Promise((resolve) => {
    let child;
    // A signal sent to this process alone has to reach preci. Listen before
    // starting it, or an early signal ends this process and leaves preci running.
    const handlers = { SIGTERM: () => child.kill('SIGTERM'), SIGHUP: () => child.kill('SIGHUP') };
    // Ctrl+C already reaches preci; wait for it to finish.
    handlers.SIGINT = () => {};
    for (const [signal, handler] of Object.entries(handlers)) process.on(signal, handler);
    child = spawn(binaryPath, process.argv.slice(2), { stdio: 'inherit', windowsHide: true });
    const done = (code) => {
      for (const [signal, handler] of Object.entries(handlers)) process.off(signal, handler);
      resolve(code);
    };
    child.on('error', (error) => {
      process.stderr.write(`preci: could not start ${binaryPath} (${error.message}).\nNext: npm rebuild preci\n`);
      done(1);
    });
    child.on('exit', (code, signal) => done(signal ? 128 + os.constants.signals[signal] : code));
  });
}

main().then((code) => {
  process.exitCode = code;
});
