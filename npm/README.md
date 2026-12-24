# cowwt

**解决 `git worktree` 越开越占磁盘的问题。**

**Stop `git worktree` from eating your disk.** ([English below](#english))

原生 git 每创建一个工作区，就重新写一份完整的文件。cowwt 用写时复制（Copy-on-Write）让工作区共享相同的数据，只有改动的部分才占空间。实测新增占用从约 157 MB 降到约 8 MB，依赖和构建缓存也一起就位。

```bash
npm install -g cowwt
cowwt setup
```

重新打开终端后，照常使用 `git worktree` 即可。`cowwt setup --dry-run` 可以先预览改动，`cowwt doctor` 随时检查状态。

- **升级**：`npm install -g cowwt@latest`。下次使用 `git worktree` 或 `cowwt` 时自动换成新版本。
- **切换 Node 版本**：不影响已经启用的接管。如果新的 Node 版本里没有 `cowwt` 命令，可以用 `git cow` 代替。
- **卸载**：先运行 `cowwt uninstall`，再运行 `npm uninstall -g cowwt`。如果已经先移除了 npm 包，运行 `git cow uninstall`。

支持 macOS（Apple 芯片与 Intel）、Linux（x64 与 arm64）和 Windows x64。能省多少空间取决于文件系统，详见[完整说明](https://github.com/congwa/cowwt#readme)。

许可证为 [PolyForm Noncommercial 1.0.0](https://polyformproject.org/licenses/noncommercial/1.0.0)，仅限非商业用途。

## English

Every time you create a worktree, plain git writes a full new copy of your files. cowwt uses copy-on-write so that worktrees share the same data and only your changes take up space. In our test, extra disk use fell from about 157 MB to about 8 MB, with dependencies and build caches already in place.

```bash
npm install -g cowwt
cowwt setup
```

Reopen your terminal and keep using `git worktree` as usual. `cowwt setup --dry-run` previews the changes, and `cowwt doctor` checks the current state.

- **Upgrade**: `npm install -g cowwt@latest`. The next `git worktree` or `cowwt` command switches to the new version.
- **Switching Node versions**: git stays taken over. If the other Node version has no `cowwt` command, use `git cow` instead.
- **Uninstall**: run `cowwt uninstall`, then `npm uninstall -g cowwt`. If you already removed the npm package, run `git cow uninstall`.

Supports macOS (Apple silicon and Intel), Linux (x64 and arm64), and Windows x64. Savings depend on your file system. See the [full documentation](https://github.com/congwa/cowwt/blob/main/README.en.md).

Licensed under [PolyForm Noncommercial 1.0.0](https://polyformproject.org/licenses/noncommercial/1.0.0), for noncommercial use only.
