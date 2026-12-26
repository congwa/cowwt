# 发布流程

**简体中文** | [English](releasing.en.md)

推送 `v*` 标签后，[release.yml](../.github/workflows/release.yml) 依次运行测试、编译五个平台、创建 GitHub Release、发布 npm 包。同一个版本号在 npm 上只能使用一次，无法覆盖。

## npm 包的结构

| 包 | 内容 |
| --- | --- |
| `cowwt` | 启动脚本，通过可选依赖引用下面五个包 |
| `cowwt-darwin-arm64`、`cowwt-darwin-x64` | macOS 程序 |
| `cowwt-linux-arm64`、`cowwt-linux-x64` | Linux 程序（静态链接，适用于各发行版） |
| `cowwt-win32-x64` | Windows 程序 |

安装时只下载当前平台的包，不运行安装脚本。

## 首次设置

GitHub Actions 通过 npm 的可信发布（Trusted Publishing）认证，仓库里不保存令牌。在本机设置一次即可，需要 npm 11.15 或更高版本，并且 npm 账号已开启两步验证：

```bash
npm login
node npm/trust.mjs
```

它允许 `congwa/cowwt` 的 `release.yml` 发布全部六个包。第一次会打开浏览器要求两步验证，勾选“5 分钟内不再询问”，后面几个包就不用重复验证。

**设置后两天内要成功发布一次，否则设置会失效**，所以请在准备发布新版本时再运行。成功发布一次后长期有效。

npm 只允许为已经存在的包设置可信发布。以后增加平台时，先用 `npm/build.mjs` 生成新包，在本机 `npm login` 后用 `npm publish <目录> --access public` 发布第一次，再设置。

## 每次发布

```bash
scripts/release.sh 0.1.1
```

它更新版本号，把 [CHANGELOG.md](../CHANGELOG.md) 中“未发布”一节改成这个版本，然后提交、打标签并推送。这一节会出现在 GitHub Release 的开头。GitHub Actions 先在各平台跑完全部测试，通过后才编译和发布。标签与 `Cargo.toml` 中的版本不一致时，不会发布到 npm。

用户执行 `npm install -g cowwt@latest` 后，下次使用 `git worktree add / remove / prune` 或 `cowwt` 时自动换成新版本，不需要重新运行 `cowwt setup`。

npm 发布中途失败时，等几分钟再重新运行失败的任务，已经发布的包会跳过。主包 `cowwt` 最后发布，并且会等五个平台包都能下载之后才发。GitHub 没有空闲机器时，任务排队约 15 分钟就会被取消。[rerun.yml](../.github/workflows/rerun.yml) 会自动重跑，最多 19 次，连同第一次合计可等待约 5 小时；测试或编译真正失败时不会重跑。

带有 `-` 的预发布版本使用 `next` 标签，不影响默认安装的版本。

## 本地检查

```bash
cargo build && node npm/test.mjs target/debug/cowwt
```

它在临时目录里用本地仓库源走一遍安装、启用、升级、移除，不访问 npm。`node npm/publish.mjs <目录> --dry-run` 可以预览将要发布的内容。
