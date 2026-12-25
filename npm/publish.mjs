// 发布 build.mjs 生成的全部包，可重复执行：已发布的版本会跳过。
// 用法：node npm/publish.mjs <目录> [--dry-run]
import { spawnSync } from 'node:child_process';
import { existsSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';
import { TARGETS, packageName, workspaceVersion } from './build.mjs';

const [out, ...flags] = process.argv.slice(2);
const version = workspaceVersion();
const dirs = [...Object.values(TARGETS).map(packageName), 'cowwt'].map((name) => [name, resolve(out, name)]);

const tag = process.env.GITHUB_REF_TYPE === 'tag' ? process.env.GITHUB_REF_NAME : undefined;
if (tag !== undefined && tag !== `v${version}`) fail(`标签 ${tag} 与 Cargo.toml 中的版本 ${version} 不一致`);
const missing = dirs.filter(([, dir]) => !existsSync(join(dir, 'package.json'))).map(([name]) => name);
if (missing.length > 0) fail(`缺少 ${missing.join('、')}`);

const shell = process.platform === 'win32';
const npm = (args, options) => spawnSync('npm', args, { encoding: 'utf8', shell, ...options });

for (const [name, dir] of dirs) {
  if (published(name)) {
    console.log(`已存在，跳过 ${name}@${version}`);
    continue;
  }
  if (name === 'cowwt' && !flags.includes('--dry-run')) await waitForPlatforms();
  const args = ['publish', dir, '--access', 'public', ...flags];
  if (version.includes('-')) args.push('--tag', 'next');
  if (process.env.GITHUB_ACTIONS && !flags.includes('--dry-run')) args.push('--provenance');
  if (npm(args, { stdio: 'inherit' }).status !== 0) {
    fail(`发布 ${name}@${version} 失败。认证问题请检查 npm 可信发布的设置，见 docs/releasing.md`);
  }
}

function published(name) {
  const found = npm(['view', `${name}@${version}`, 'version', '--json', '--prefer-online']);
  if (found.status === 0) return found.stdout.includes(version);
  if (!`${found.stdout}${found.stderr}`.includes('E404')) fail(`无法查询 ${name}：${found.stderr}`);
  return false;
}

// npm 收到包之后要处理几分钟才能下载。主包先上线的话，这段时间安装会缺少程序。
async function waitForPlatforms() {
  const deadline = Date.now() + 60 * 60 * 1000;
  let waiting = Object.values(TARGETS).map(packageName);
  for (;;) {
    waiting = waiting.filter((name) => !published(name));
    if (waiting.length === 0) return;
    if (Date.now() > deadline) fail(`${waiting.join('、')} 仍未上线，主包尚未发布，请稍后重新运行`);
    console.log(`等待 npm 处理 ${waiting.join('、')}`);
    await sleep(15_000);
  }
}

function fail(message) {
  console.error(message);
  process.exit(1);
}
