// 用本地临时仓库源走一遍真实的安装、启用、升级、移除流程，不访问 npm，也不触碰真实用户环境。
// 用法：node npm/test.mjs <cowwt 程序路径>
// 注意：Windows 的 setup 会修改当前用户注册表里的 PATH，脚本结束前会撤销。
import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, renameSync, rmSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import { basename, delimiter, join, resolve } from 'node:path';
import { TARGETS, build, packageName, workspaceVersion } from './build.mjs';

const windows = process.platform === 'win32';
const program = resolve(process.argv[2]);
const [target, host] = Object.entries(TARGETS).find(
  ([, t]) => t.os === process.platform && t.cpu === process.arch,
);
const oldVersion = workspaceVersion();
const newVersion = oldVersion.replace(/\d$/, (d) => String((Number(d) + 1) % 10));

const root = realpathSync(mkdtempSync(join(process.env.COWWT_TEST_DIR ?? tmpdir(), 'cowwt-npm-')));
const home = join(root, 'home');
const data = join(home, '.cowwt');
const prefix = join(root, 'node-a');
const bin = (dir) => (windows ? dir : join(dir, 'bin'));
const exe = (name) => (windows ? `${name}.exe` : name);
mkdirSync(home);
for (const dir of ['node-a', 'node-b']) mkdirSync(bin(join(root, dir)), { recursive: true });

const env = Object.fromEntries(
  Object.entries(process.env).filter(([k]) => !/^(npm_|GIT_|COWWT_|CLAUDE_CONFIG_DIR|ZDOTDIR|XDG_CONFIG_HOME)/i.test(k)),
);
const pathKey = Object.keys(env).find((k) => k.toUpperCase() === 'PATH');
Object.assign(env, {
  HOME: home,
  USERPROFILE: home,
  COWWT_HOME: data,
  GIT_CONFIG_NOSYSTEM: '1',
  COWWT_LANG: 'zh',
  [pathKey]: [join(data, 'shims'), join(data, 'bin'), bin(prefix), env[pathKey]].join(delimiter),
});
writeFileSync(join(home, '.gitconfig'), '[user]\n\tname = t\n\temail = t@example.com\n[init]\n\tdefaultBranch = main\n');

/** 执行命令并返回合并后的输出；默认要求成功。 */
function run(command, args, { cwd = root, status = 0, extra = {} } = {}) {
  const shell = windows && !command.endsWith('.exe');
  const r = spawnSync(command, args, { cwd, encoding: 'utf8', env: { ...env, ...extra }, shell });
  const text = `${r.stdout}${r.stderr}`;
  assert.equal(r.status, status, `${command} ${args.join(' ')} 退出码 ${r.status}\n${text}${r.error ?? ''}`);
  return text;
}

/** 异步执行：本地仓库源在同一进程里，不能阻塞事件循环。 */
function npm(args) {
  return new Promise((done, reject) => {
    const all = [...args, '--no-audit', '--no-fund', '--no-update-notifier', '--cache', join(root, 'cache')];
    const child = spawn('npm', [...all, '--registry', registry], { cwd: root, env, shell: windows });
    let text = '';
    for (const s of [child.stdout, child.stderr]) s.on('data', (d) => (text += d));
    child.on('close', (code) => (code === 0 ? done(text) : reject(new Error(`npm ${args.join(' ')}\n${text}`))));
  });
}

/** 改写程序里的版本号，得到一个“新版本”。 */
function bumped(source) {
  const bytes = readFileSync(source);
  let found = 0;
  for (let at = bytes.indexOf(oldVersion); at >= 0; at = bytes.indexOf(oldVersion, at + 1)) {
    bytes.write(newVersion, at, 'latin1');
    found += 1;
  }
  assert.ok(found > 0, '程序里没有版本号');
  const file = join(root, exe('bumped'));
  writeFileSync(file, bytes, { mode: 0o755 });
  if (process.platform === 'darwin') run('codesign', ['--force', '--sign', '-', file]);
  return file;
}

// 最小的 npm 仓库源：只提供包信息和压缩包。
const packages = new Map();
const files = new Map();
const server = createServer((request, response) => {
  const path = decodeURIComponent(new URL(request.url, 'http://localhost').pathname).slice(1);
  const body = files.get(path) ?? (packages.has(path) ? JSON.stringify(packages.get(path)) : undefined);
  response.statusCode = body === undefined ? 404 : 200;
  response.end(body ?? '{}');
});
await new Promise((done) => server.listen(0, '127.0.0.1', done));
const registry = `http://127.0.0.1:${server.address().port}/`;

async function publish(version, source) {
  for (const dir of build(join(root, `dist-${version}`), { [target]: source }, version)) {
    const out = join(root, 'tarballs');
    mkdirSync(out, { recursive: true });
    await npm(['pack', dir, '--pack-destination', out]);
    const manifest = JSON.parse(readFileSync(join(dir, 'package.json'), 'utf8'));
    const file = `${manifest.name}-${version}.tgz`;
    const bytes = readFileSync(join(out, file));
    files.set(file, bytes);
    const entry = packages.get(manifest.name) ?? { name: manifest.name, 'dist-tags': {}, versions: {} };
    const integrity = `sha512-${createHash('sha512').update(bytes).digest('base64')}`;
    entry.versions[version] = { ...manifest, dist: { tarball: registry + file, integrity } };
    entry['dist-tags'].latest = version;
    packages.set(manifest.name, entry);
  }
}

const step = (text) => console.log(`- ${text}`);
const git = (args, options) => run('git', args, { cwd: repo, ...options });
const copyVersion = () => run(join(data, 'bin', exe('git-cow')), ['--version']).trim();
const repo = join(root, 'repo');

try {
  await publish(oldVersion, program);
  run('git', ['init', '-q', repo]);
  writeFileSync(join(repo, 'a.txt'), 'a\n');
  writeFileSync(join(repo, '.gitignore'), '.env\n');
  writeFileSync(join(repo, '.env'), 'S=1\n');
  git(['add', '-A']);
  git(['commit', '-qm', 'init']);

  step('安装');
  await npm(['install', '-g', 'cowwt', '--prefix', prefix]);
  const cowwt = (args, options) => run(join(bin(prefix), 'cowwt'), args, options);
  assert.equal(cowwt(['--version']).trim(), `cowwt ${oldVersion}`);
  cowwt(['no-such-command'], { status: 2 });
  assert.ok(!existsSync(data), '安装本身不应改动用户环境');

  step('启用');
  cowwt(['setup', '--dry-run']);
  assert.ok(!existsSync(data), '预览不应产生改动');
  const first = cowwt(['setup']);
  const again = cowwt(['setup']);
  assert.ok(!again.includes('已更新'), `重复执行应当不变\n${first}\n${again}`);
  assert.ok(!readFileSync(join(home, '.gitconfig'), 'utf8').includes('node_modules'));
  git(['worktree', 'add', '../wt1']);
  assert.ok(existsSync(join(root, 'wt1', '.env')), '应当由 cowwt 创建');
  assert.match(git(['cow', 'doctor']), /\[正常\] 透明接管/);
  assert.match(cowwt(['doctor']), /随 npm 包自动更新/);

  step('升级后，下一次 git worktree 换成新版本');
  await publish(newVersion, bumped(program));
  await npm(['install', '-g', 'cowwt@latest', '--prefix', prefix]);
  assert.equal(copyVersion(), `cowwt ${oldVersion}`);
  git(['status']);
  assert.equal(copyVersion(), `cowwt ${oldVersion}`, '其他 git 命令不应检查更新');
  git(['worktree', 'add', '../wt2']);
  assert.ok(existsSync(join(root, 'wt2', '.env')));
  assert.equal(copyVersion(), `cowwt ${newVersion}`);
  git(['worktree', 'add', '../wt3']);
  assert.ok(existsSync(join(root, 'wt3', '.env')));

  step('降级后，运行 cowwt 时同步');
  await npm(['install', '-g', `cowwt@${oldVersion}`, '--prefix', prefix]);
  cowwt(['doctor']);
  assert.equal(copyVersion(), `cowwt ${oldVersion}`);

  step('程序包损坏时继续使用原来的版本');
  const packageDir = [
    join(prefix, windows ? '' : 'lib', 'node_modules', 'cowwt', 'node_modules', packageName(host)),
    join(prefix, windows ? '' : 'lib', 'node_modules', packageName(host)),
  ].find(existsSync);
  const manifest = join(packageDir, 'package.json');
  const original = readFileSync(manifest, 'utf8');
  writeFileSync(manifest, original.replace(`"version": "${oldVersion}"`, '"version": "99.0.0"'));
  // 命令照常用原来的版本完成，不为此打扰用户；原因只在详细模式下给出。
  assert.doesNotMatch(git(['worktree', 'add', '../wt4']), /cowwt:/);
  assert.ok(existsSync(join(root, 'wt4', '.env')));
  assert.equal(copyVersion(), `cowwt ${oldVersion}`);
  const verbose = { extra: { COWWT_VERBOSE: '1' } };
  assert.match(git(['worktree', 'add', '../wt4v'], verbose), /未能更新到 npm 包中的版本 99\.0\.0/);
  assert.equal(copyVersion(), `cowwt ${oldVersion}`);
  writeFileSync(manifest, original);

  step('移除 npm 包后接管仍然有效');
  await npm(['uninstall', '-g', 'cowwt', '--prefix', prefix]);
  git(['worktree', 'add', '../wt5']);
  assert.ok(existsSync(join(root, 'wt5', '.env')));
  assert.match(git(['cow', 'doctor']), /npm 包已不在/);
  git(['cow', 'setup']);
  git(['worktree', 'add', '../wt6']);
  assert.ok(existsSync(join(root, 'wt6', '.env')), '用副本重新启用后仍应有效');

  step('换到另一个 Node 目录安装新版本后自动跟随');
  const other = join(root, 'node-b');
  await npm(['install', '-g', 'cowwt@latest', '--prefix', other]);
  run(join(bin(other), 'cowwt'), ['doctor']);
  assert.equal(copyVersion(), `cowwt ${newVersion}`);

  step('撤销');
  run(join(bin(other), 'cowwt'), ['uninstall']);
  if (!windows) assert.ok(!existsSync(data));
  git(['worktree', 'add', '../wt7']);
  assert.ok(!existsSync(join(root, 'wt7', '.env')), '应当恢复为原生 git');

  step('缺少平台包时给出说明');
  const main = join(other, windows ? '' : 'lib', 'node_modules', 'cowwt');
  const nested = [join(main, 'node_modules'), join(main, '..', packageName(host))].find(existsSync);
  renameSync(nested, join(root, basename(nested) + '-gone'));
  assert.match(run(join(bin(other), 'cowwt'), ['--version'], { status: 1 }), /缺少程序包/);
  console.log('通过');
} finally {
  server.close();
  server.closeAllConnections();
  rmSync(root, { recursive: true, force: true, maxRetries: 5 });
}
