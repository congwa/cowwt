// 生成 npm 主包与各平台包。
// 用法：node npm/build.mjs <输出目录> <目标平台>=<程序路径>...
import { chmodSync, copyFileSync, mkdirSync, readFileSync, realpathSync, rmSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';

export const TARGETS = {
  'aarch64-apple-darwin': { os: 'darwin', cpu: 'arm64' },
  'x86_64-apple-darwin': { os: 'darwin', cpu: 'x64' },
  'aarch64-unknown-linux-musl': { os: 'linux', cpu: 'arm64' },
  'x86_64-unknown-linux-musl': { os: 'linux', cpu: 'x64' },
  'x86_64-pc-windows-msvc': { os: 'win32', cpu: 'x64' },
};

const root = fileURLToPath(new URL('..', import.meta.url));

export const packageName = ({ os, cpu }) => `cowwt-${os}-${cpu}`;

export function workspaceVersion() {
  const text = readFileSync(join(root, 'Cargo.toml'), 'utf8');
  const version = /^\[workspace\.package\][^[]*?^version = "([^"]+)"/ms.exec(text)?.[1];
  if (!version) throw new Error('Cargo.toml 中没有版本号');
  return version;
}

export function build(out, programs, version = workspaceVersion()) {
  const common = {
    version,
    license: 'PolyForm-Noncommercial-1.0.0',
    homepage: 'https://github.com/congwa/cowwt#readme',
    repository: { type: 'git', url: 'git+https://github.com/congwa/cowwt.git' },
    bugs: 'https://github.com/congwa/cowwt/issues',
  };
  const write = (name, manifest) => {
    const dir = join(out, name);
    rmSync(dir, { recursive: true, force: true });
    mkdirSync(join(dir, 'bin'), { recursive: true });
    copyFileSync(join(root, 'LICENSE'), join(dir, 'LICENSE'));
    writeFileSync(join(dir, 'package.json'), `${JSON.stringify({ name, ...common, ...manifest }, null, 2)}\n`);
    return dir;
  };

  const built = Object.entries(programs).map(([target, program]) => {
    const platform = TARGETS[target];
    if (!platform) throw new Error(`未知的目标平台 ${target}`);
    const name = packageName(platform);
    const dir = write(name, {
      description: `cowwt 的 ${platform.os} ${platform.cpu} 程序，由主包 cowwt 自动安装 / Binary for cowwt, installed by the main package`,
      os: [platform.os],
      cpu: [platform.cpu],
      files: ['bin'],
      preferUnplugged: true,
    });
    const file = join(dir, 'bin', platform.os === 'win32' ? 'cowwt.exe' : 'cowwt');
    copyFileSync(program, file);
    chmodSync(file, 0o755);
    writeFileSync(
      join(dir, 'README.md'),
      `# ${name}\n\n这是 [cowwt](https://www.npmjs.com/package/cowwt) 的平台程序包，请安装 \`cowwt\`。\n\nPlatform binary for [cowwt](https://www.npmjs.com/package/cowwt). Install \`cowwt\` instead.\n`,
    );
    return dir;
  });

  const main = write('cowwt', {
    description: 'Stop git worktrees from eating your disk. Copy-on-write worktrees for macOS, Linux, and Windows.',
    keywords: ['git', 'worktree', 'copy-on-write', 'reflink', 'disk-space', 'cli'],
    bin: { cowwt: 'bin/cowwt.js' },
    files: ['bin'],
    engines: { node: '>=18' },
    optionalDependencies: Object.fromEntries(Object.values(TARGETS).map((t) => [packageName(t), version])),
  });
  copyFileSync(join(root, 'npm', 'cowwt.js'), join(main, 'bin', 'cowwt.js'));
  chmodSync(join(main, 'bin', 'cowwt.js'), 0o755);
  copyFileSync(join(root, 'npm', 'README.md'), join(main, 'README.md'));
  // 主包排在最后：发布时它依赖的平台包必须已经存在。
  return [...built, main];
}

if (realpathSync(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const [out, ...pairs] = process.argv.slice(2);
  if (!out || pairs.length === 0) {
    console.error('用法：node npm/build.mjs <输出目录> <目标平台>=<程序路径>...');
    process.exit(2);
  }
  const programs = Object.fromEntries(pairs.map((p) => [p.slice(0, p.indexOf('=')), p.slice(p.indexOf('=') + 1)]));
  for (const dir of build(out, programs)) console.log(dir);
}
