// 发布 build.mjs 生成的全部包，可重复执行：已发布的版本会跳过。
// 用法：node npm/publish.mjs <目录> [--dry-run]
import { spawnSync } from 'node:child_process';
import { existsSync } from 'node:fs';
import { join, resolve } from 'node:path';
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
  const found = npm(['view', `${name}@${version}`, 'version', '--json']);
  if (found.status === 0 && found.stdout.includes(version)) {
    console.log(`已存在，跳过 ${name}@${version}`);
    continue;
  }
  if (found.status !== 0 && !`${found.stdout}${found.stderr}`.includes('E404')) {
    fail(`无法查询 ${name}：${found.stderr}`);
  }
  const args = ['publish', dir, '--access', 'public', ...flags];
  if (version.includes('-')) args.push('--tag', 'next');
  if (process.env.GITHUB_ACTIONS && !flags.includes('--dry-run')) args.push('--provenance');
  if (npm(args, { stdio: 'inherit' }).status !== 0) fail(`发布 ${name}@${version} 失败`);
}

function fail(message) {
  console.error(message);
  process.exit(1);
}
