// 让 GitHub Actions 的 release.yml 可以直接发布全部 npm 包，不需要令牌。只需设置一次。
// 用法：先 npm login，再运行 node npm/trust.mjs [--dry-run]，并在两天内完成一次发布。
import { spawnSync } from 'node:child_process';
import { setTimeout as sleep } from 'node:timers/promises';
import { TARGETS, packageName } from './build.mjs';

const flags = process.argv.slice(2);
const failed = [];
for (const name of [...Object.values(TARGETS).map(packageName), 'cowwt']) {
  const args = ['trust', 'github', name, '--file', 'release.yml', '--repo', 'congwa/cowwt', '--allow-publish', '--yes'];
  const { status, signal } = spawnSync('npm', [...args, ...flags], {
    stdio: 'inherit',
    shell: process.platform === 'win32',
  });
  if (signal) process.exit(1);
  if (status !== 0) failed.push(name);
  // npm 建议每次间隔两秒，避免触发限流。
  await sleep(2000);
}
if (failed.length > 0) {
  console.error(`未设置成功：${failed.join('、')}`);
  console.error('每个包只能有一条配置。已有配置时用 npm trust list <包名> 查看，用 npm trust revoke <包名> --id=<编号> 删除后重试。');
  process.exit(1);
}
