# 更新记录 / Changelog

## 未发布 / Unreleased

**行为变化**

- `.env` 等单个文件改为取自主工作区，不再取自缓存最多的工作区。设置 `[copy_ignored] local_from = "current"` 可改为取自执行命令时所在的工作区。
- 创建失败或中断时，如果目标目录里有其他程序放进来的文件，会保留目录和登记并逐个列出，不再删除。
- `compact` 的退出码：0 正常（包括有文件被跳过），1 出错，3 有文件出现两个版本，另一个版本可用 `cowwt recover` 取回。

**修复**

- 创建工作区期间源文件被修改时，不再出现内容错误而 `git status` 显示干净的情况。
- `compact` 不再覆盖处理期间保存的内容，并保留目标文件的扩展属性、ACL、权限与时间。
- 不再删除其他程序在创建期间放进目标目录的文件；回滚不再改动已被其他进程更新的分支，也不再注销其他工作区。
- 修改换行设置或过滤器后创建的工作区，与原生 git 一致。

**新增**

- `cowwt recover`、`cowwt add --verify`、`cowwt compact --fast` 与 `--dry-run`、`cowwt doctor --verify-content`。
- 配置项 `verify`、`jobs`、`[copy_ignored] local_from`。
- `compact` 的处理器占用大幅降低，默认以后台优先级运行。

**Behavior changes**

- Single files such as `.env` now come from the main worktree instead of the worktree with the most caches. Set `[copy_ignored] local_from = "current"` to take them from the worktree you run the command in.
- When creation fails or is interrupted and other programs have put files in the target directory, the directory and its registration are kept and the files are listed. They are no longer deleted.
- `compact` exit codes: 0 for success (including skipped files), 1 for an error, 3 when a file ended up with two versions; get the other one back with `cowwt recover`.

**Fixes**

- Changing a source file while a worktree is being created no longer leads to wrong content that `git status` reports as clean.
- `compact` no longer overwrites content saved while it runs, and it keeps the target's extended attributes, ACLs, permissions and times.
- Files that other programs put in the target directory during creation are no longer deleted. Rolling back no longer touches a branch that another process has updated, or unregisters other worktrees.
- Worktrees created after changing line-ending settings or filters match plain git.

**Additions**

- `cowwt recover`, `cowwt add --verify`, `cowwt compact --fast` and `--dry-run`, `cowwt doctor --verify-content`.
- Settings `verify`, `jobs` and `[copy_ignored] local_from`.
- `compact` uses far less CPU time and runs at background priority by default.
