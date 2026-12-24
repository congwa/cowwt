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

## 首次发布前

1. 在 npm 上创建细粒度访问令牌，权限为读写（发布），并勾选 “Bypass two-factor authentication”。
2. 把令牌保存为 GitHub 仓库的 Actions 密钥。下面的命令会提示粘贴，令牌不会留在命令历史里：

   ```bash
   gh secret set NPM_TOKEN --repo congwa/cowwt
   ```

首次发布成功后，建议在 npm 上为六个包分别配置可信发布（Trusted Publisher）：仓库 `congwa/cowwt`，工作流 `release.yml`，允许 `npm publish`。确认下一次发布正常后，删除 `NPM_TOKEN` 并在 npm 上撤销令牌。

## 每次发布

```bash
scripts/release.sh 0.1.1
```

它更新版本号、提交、打标签并推送。GitHub Actions 先在各平台跑完全部测试，通过后才编译和发布。标签与 `Cargo.toml` 中的版本不一致时，不会发布到 npm。

用户执行 `npm install -g cowwt@latest` 后，下次使用 `git worktree add / remove / prune` 或 `cowwt` 时自动换成新版本，不需要重新运行 `cowwt setup`。

npm 发布中途失败时，直接重新运行失败的任务即可，已经发布的包会跳过。带有 `-` 的预发布版本使用 `next` 标签，不影响默认安装的版本。

## 本地检查

```bash
cargo build && node npm/test.mjs target/debug/cowwt
```

它在临时目录里用本地仓库源走一遍安装、启用、升级、移除，不访问 npm。`node npm/publish.mjs <目录> --dry-run` 可以预览将要发布的内容。
