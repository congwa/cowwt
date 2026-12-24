#!/usr/bin/env node
'use strict';

// 找到当前平台的程序包并运行其中的程序，参数、输入输出、信号和退出码都原样传递。
const { spawn } = require('node:child_process');

const name = `cowwt-${process.platform}-${process.arch}`;
const file = process.platform === 'win32' ? 'cowwt.exe' : 'cowwt';

let exe;
try {
  exe = require.resolve(`${name}/bin/${file}`);
} catch {
  const { optionalDependencies } = require('../package.json');
  console.error(
    name in optionalDependencies
      ? `cowwt: 缺少程序包 ${name}，请重新安装，并且不要禁用可选依赖（optional dependencies）。\n` +
          `cowwt: Package ${name} is missing. Reinstall without disabling optional dependencies.`
      : `cowwt: 暂不支持 ${process.platform} ${process.arch}。\n` +
          `cowwt: ${process.platform} ${process.arch} is not supported.`,
  );
  process.exit(1);
}

const child = spawn(exe, process.argv.slice(2), {
  stdio: 'inherit',
  // setup 据此记住安装位置，升级后更新独立副本。
  env: { ...process.env, COWWT_NPM_ENTRY: process.argv[1] },
});

const signals = ['SIGINT', 'SIGTERM', 'SIGHUP'];
for (const signal of signals) process.on(signal, () => child.kill(signal));

child.on('error', (error) => {
  console.error(`cowwt: ${error.message}`);
  process.exit(1);
});
child.on('exit', (code, signal) => {
  if (signal === null) process.exit(code);
  for (const s of signals) process.removeAllListeners(s);
  process.kill(process.pid, signal);
});
